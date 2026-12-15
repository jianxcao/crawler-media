# 下载器删除与幂等重放修复方案

> 使用 Superpowers `executing-plans` 逐项实施。每项先运行失败测试，再修改生产代码，并单独提交。

**目标**　下载器已接单时如实结算。用户删除或停用下载器后，相同请求仍能取回首次投递的结果。

**范围与依据**　`feat/marker-detection` 的 `45ce92d3` 相对 `origin/main` 的 `92eab65f`。使用 Rust、axum、SQLite 和两台本地 Transmission 夹具。删除配置后远端任务仍保留，这也是设置界面向管理员说明的行为。app.db 与 subscribe.db 各自提交；网络请求在数据库事务和互斥锁外执行。见 [删除确认文案](../../../web/components/settings/downloaders/downloader-row.tsx) 与 [仓库锁纪律](../../../AGENTS.md#硬性规则)。

## 1. 删除配置与在途投递互斥准入

**已复现**　订阅使用下载器 A，并有备用下载器 B。向 `/api/v1/downloaders/submit` 投递，让 Transmission A 创建 Torrent 后暂缓返回。此时 DELETE A 返回 `200` 和 `orphaned_pending=1`。放行回执后，原 POST 返回 `400 downloader.add_failed`，操作是 `Failed/downloader_deleted`，A 上却已有任务。使用相同键及请求体重试后，A、B 各有一份相同 Torrent。仅将 DELETE 移到回执完成之后，首次 POST 就能返回 200，历史操作为 `Submitted`。

- [x] 在 `crates/api/tests/download_service_remediation/round20_downloader_delete_recovery.rs` 增加 `deletion_waits_for_accepted_delivery_to_settle`。复用 `round16_wanted_fixture.rs` 的 `pause_after_add`、`add_entered`、`release_add` 三个同步点。先等 A 接单，再 DELETE，断言返回 `503 runtime.busy` 且配置仍存在。放行后的 POST 应返回 200，Store 应能查到 `Submitted` 和 `Owned`。下一次 DELETE 应成功。
- [x] 在 `crates/api/src/management/state/download_ops.rs` 扩展现有在途登记。按最终确定的下载器 ID 登记投递和删除。投递在进入可能产生副作用的阶段前取得名额，并在取得后复查下载器仍然可用；删除仅在此 ID 已无在途操作时取得独占准入。登记和释放在短临界区完成。下载器 RPC 及 Store 调用期间只持有登记凭证。删除先取得准入的时序也要测，预期 A 收到零次新增任务。
- [x] 将凭证接入 `crates/api/src/download_service/mod.rs` 的投递流程与 `crates/api/src/http/downloaders/instances.rs` 的 `delete_downloader`。让投递凭证覆盖回执结算、pending 登记和可能的回滚。删除从获得准入至持久化待清理记录受保护。沿用上轮已有待办与恢复路径。进程重启时单独覆盖已持久化的 `Submitting`，在下载器配置仍可用时先根据远端实况对账，再允许删除。
- [x] 用两台下载器并行验证准入范围。A 在途时 B 可以正常删除。释放 A 后，按顺序核对一条远端任务、一条已结算操作、删除后一个 `orphan`。再次运行现有 writer 繁忙和两阶段重启测试。

## 2. 让配置退役有独立的持久化语义

**已复现**　首次投递已返回 200，随后删除 A，A 的任务仍存在。原样重试也返回 200，同时在 B 创建了第二份 Torrent。`retire_deleted_downloader_records` 把本地归属设成 `Deleted`，`resolve_replay_rollback_state` 将这个值解释成允许重新投递的回滚证据。同一任务若被另一个键以 `existing_owned` 复用，该操作没有自己的归属行。在同样的删除和重放流程中，重放复用键在 B 上产生零个任务，重放创建键则产生一个。

- [x] 在 `crates/api/tests/download_service_remediation/round20_idempotency_attempt.rs` 增加 `replay_after_downloader_retirement_preserves_original_delivery`。让键 K1 创建任务，K2 复用相同哈希。两者都完成后删除 A，再分别重放 K1、K2。断言两者都能取回各自已受理的结果，A 有一个任务、B 为零、pending 保持 `orphan`，两个逻辑键的 attempt 都为 0。然后以新键明确投向 B，断言 B 可接单。
- [x] 在 `crates/store/src/download_operations/retire.rs` 的 Subscribe 事务内持久化“下载器已退役”的结果。可在 `crates/store/src/schema/v1/subscribe.sql` 的 `download_operations` 记录该处置，按下载器 ID 覆盖已结算的创建与复用操作。保留已有 `outcome_code`、哈希和操作 ID，供审计及原回执读取。保留 `retained_only`、`cleanup_planned` 现有文件清理能力。重复恢复时只更新尚未标记的操作。
- [x] 在 `crates/api/src/download_service/rollback_replay.rs` 和 `crates/store/src/download_operations/operations.rs` 区分已退役的成功操作和已确认撤销的远端任务。前者直接重放历史结果，跳过投递和活动 pending 补建；后者沿用已验证的回滚重试。手动提交与 `/search/admit` 共用这个判定。把 `finalize_deleted_task_by_hash` 的显式远端删除作为对照，确认该场景仍可重新投递。
- [x] 分别在退役事务提交前、提交后重开 Store 并重复用例。验收任务数量时同时读取两台 Transmission。只检查 HTTP 200 无法发现重复投递。

## 3. 自动路由失效后仍可重放成功回执

**已复现**　省略 `downloader_id`，带 `auto_route=true` 和 `/media/movies` 成功投递。随后停用所有可选下载器，原操作为 `Submitted`，归属为 `Owned`，活动 pending 为 1。完全相同的 POST 返回 `400 downloader.missing`。`submit_blocking` 先解析当前路由，之后才到 `SubmissionDelivery::run` 查历史键。

- [x] 在 `crates/api/tests/subscribe_hooks_and_admit/idempotency_retry/target_prefs.rs` 增加 `auto_route_replay_after_last_downloader_is_disabled`。在上述夹具中记录首次响应、任务数和目标偏好。重放应返回首次的 `save_path` 和 `units`，任务数及偏好时间戳均保持原值。使用新键时应返回 `400 downloader.missing`。同键改动有效载荷仍应报告幂等冲突。
- [x] 在 `crates/api/src/http/downloaders/submission.rs` 的写入准入、请求格式及订阅归属检查之后，将历史查找提前至 `resolve_downloader_and_save_path` 之前。在 `submission_idempotency.rs` 中使用原请求的显式下载器、原始保存路径及 `auto_route` 建立摘要；这些输入已经由 `compute_manual_request_digest` 定义。命中已受理操作时使用原回执。仅在首次投递或已确认可重试时解析当前目标及路径映射。
- [x] 分别运行有订阅、无订阅、重开 Store 三个场景。用其他用户请求该订阅时仍应拒绝访问。另运行已有路径尾空格、目标偏好、同键改动 Torrent 大小的用例，核对预期回执和错误码。

## 验收命令

以下命令可先在对应套件名之后附上新增测试名执行单个失败用例。实现完成后运行整组定向回归。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 download_service_remediation -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 subscribe_hooks_and_admit -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p store --test download_operations -- --test-threads=4
```
