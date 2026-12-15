# 下载器删除恢复与投递幂等键修复方案

**审查范围**　`feat/marker-detection` 的 `864c6a7c`，相对 `origin/main` 的合并基点 `92eab65fba45ef0ff3a158dab955796bee93e4b0`。以下两项都已通过 axum 路由和本地下载器夹具复现。

**实施顺序**　先修复可能留下持久化归属记录的删除流程，再修复回滚重试。可用 Superpowers `executing-plans` 逐项执行，每项先将复现写成失败测试。

## 1. 下载器删除后，允许重试完成跨库清理

**复现**　通过 `/api/v1/downloaders/submit` 成功投递一个 Torrent，确认其归属为 `Owned`。用 `WriterHold` 占用 Subscribe writer，再 `DELETE /api/v1/downloaders/{id}`。接口返回 `503 runtime.busy`，此时 `get_downloader` 已查不到该 ID。释放 writer 后再次删除，得到 `404 downloader.missing`，归属仍为 `Owned`。同一夹具在 writer 空闲时首次删除返回 200，`orphaned_pending` 为 1，归属变为 `Deleted`。

**原因**　`crates/api/src/http/downloaders/instances.rs` 的 `delete_downloader` 先提交 app.db 的删除，仅在删除行数大于零时才调用 `retire_deleted_downloader_records`。Subscribe 写入失败后，app.db 的删除已经提交，下一次请求随即走 404 分支。两个库各有一个 writer，跨库没有原子提交保证。见 [AGENTS.md 的每库单写者约定](../../../AGENTS.md#关键位置)。

- [x] **先写 HTTP 回归。** 在 `crates/api/tests/download_service_remediation/` 添加模块并在 `crates/api/tests/download_service_remediation.rs` 登记。沿用 `round16_wanted_fixture.rs` 和 `tests/support/writer_hold.rs`，把上述操作写成 `delete_downloader_resumes_after_subscribe_writer_busy`。释放 writer 后重试应完成清理，断言归属为 `Deleted`、该 pending 成为 `orphan`、下载器仍不可见。另以从未存在的有效 ID 请求 DELETE，断言 404。
- [x] **在 app.db 原子登记待办。** 在 `crates/store/src/schema/v1/app.sql` 增加按下载器 ID 唯一的待清理记录。在 `crates/store/src/downloaders.rs` 删除下载器的同一事务里登记该 ID，并清理 API key、验证状态及最后错误。Store 向 HTTP 返回可区分的结果，包括首次删除、已有待办和 ID 不存在。首次删除及已有待办都继续清理。
- [x] **在 subscribe.db 原子完成清理。** 把 `crates/store/src/download_operations/retire.rs` 的退役操作和 `crates/store/src/subscribes/connection.rs` 的 `mark_pending_orphaned` 放在同一写事务内，返回本次转为 `orphan` 的条数。保留 `retained_only` 和 `cleanup_planned` 的归属及字节数。该事务提交后，再单独获取 app writer 删除待办。HTTP 将写入繁忙映射为可重试的 503，其他数据库错误保留真实原因。成功响应和通知使用已提交的清理结果。
- [x] **覆盖进程中断与并发。** 在 `crates/api/src/job_loop.rs` 的启动恢复和已有周期恢复路径中，按批读取待办并复用同一清理操作。分别在 app 删除已提交、Subscribe 清理已提交两个断点重开 Store。再并发重试同一 ID，验证最终归属、pending 和活动额度一致，已经退役的记录不会再次递增 revision，其他下载器与保留文件不受影响。

## 2. 分开存储客户端幂等键与内部尝试编号

**复现**　同一用户以 `Idempotency-Key: review#rb:1` 投递 A，得到 200。再用 `review` 投递 B，在下载器接单后修改订阅配置，让 B 走正常回滚路径。确认 B 的归属为 `Deleted`，随后原样重发 B。接口返回 `400 downloader.add_failed`，报错为 `idempotency key reused for a different plugin request`。只把 A 的键改成与 `review` 无关的值，B 的原样重试即返回 200。

**原因**　`replay_http_manual_if_present`、`find_active_admit_op` 和 `accept_intent_op` 都向外部键追加 `#rb:{attempt}`。因此 B 的第一次回滚重试会读到 A，随后 A 的请求摘要触发冲突。Store 用 `(subject, idempotency_key)` 做唯一约束，同样通过改写字符串为已取代的失败操作腾出键。

- [x] **先写两个独立请求的 HTTP 测试。** 在 `crates/api/tests/download_service_remediation/` 复用 `submit_with_config_change_rollback`，添加 `client_key_with_rollback_suffix_is_independent`。让 A、B 使用不同链接和标题。断言重试 B 成功、重放 A 仍返回 A 的结果、下载器上每个链接各有一项任务。交换次序，让 B 先完成回滚重试，再投递 A。在 `crates/api/tests/subscribe_hooks_and_admit/idempotency_retry/admit_presearch.rs` 对 `/search/admit` 覆盖同样两组键。
- [x] **让 Store 负责尝试编号。** 在 `crates/store/src/schema/v1/subscribe.sql` 和 `crates/store/src/download_operations/operations.rs` 中保留完整的原始逻辑键，将 `attempt` 单列持久化，并以 `(subject, idempotency_key, attempt)` 约束每次尝试。按逻辑键取最近一次操作。首次请求使用 0，合法重试在一个 Subscribe 写事务内核对上一次操作 ID 和可重试状态，再分配下一编号。并发请求看到已创建的新尝试时复用它。保留同键不同摘要的冲突检查；失败或延期的历史操作也保留原键、编号和操作 ID。
- [x] **统一两个重放入口和实际投递。** 调整 `crates/api/src/http/downloaders/submission_idempotency.rs`、`crates/api/src/admit/replay.rs` 和 `crates/api/src/download_service/mod.rs`，按同一个逻辑键查询、确认回滚、申请新尝试。沿用现有手动提交及准入入口的键前缀。远端归属检查在事务外完成，写入时复核操作 ID。同步更新按字符串后缀断言的测试夹具，使用操作 ID、归属和远端任务验证行为。
- [x] **验收重放边界。** 用原键改动 B 的有效载荷仍应返回原有冲突错误。回滚后重开 Store、并发重发完全相同的 B、使用包含 `#superseded:` 的独立客户端键，均需核对各自操作和远端任务数。Store 的 `download_operations` 套件继续覆盖已失败、延期、仍在提交和已成功各状态。

## 验证

审查时已有的 `download_service_remediation` 32 项、`subscribe_hooks_and_admit` 34 项和前端标记控制 31 项全部通过。另行执行的四个 HTTP 用例中，两个故障用例在预期断言处失败，两个仅改变触发条件的对照用例通过。

实施时，先在 `api_suite_2` 分别按上述新增用例名运行，确认修复前可以复现，修复后通过。再执行以下回归命令，最后由独占构建槽运行一次工作区全量测试。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 download_service_remediation -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 subscribe_hooks_and_admit -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p store --test download_operations -- --test-threads=4
python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast
```
