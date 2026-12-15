# 下载器删除、对账与幂等重放修复方案

> 使用 Superpowers `executing-plans` 按下面四项实施。每项先在现有 HTTP 集成套件中复现失败，再改生产代码，最后运行对照用例。

**目标**　防止同一投递在两个下载器各创建一次，保证已撤销的投递可以重试、已成功的投递可以取回原回执，并让只读模式覆盖对账写入。

**审查版本**　`feat/marker-detection` 的 `2b4ee8bc`，比较基点 `92eab65fba45ef0ff3a158dab955796bee93e4b0`。下文 A、B 是两个独立的本地 Transmission 夹具，K 是相同的 HTTP 幂等键。验收同时读取两个下载器的任务数、Store 中的操作与活动 pending。

## 1. 删除下载器前结算所有可能已接单的投递 · P1

**复现**　A 已创建 Torrent。进程在落库前退出，重开后操作为 `Submitting`，此时让 A 的查询暂回 503。另一条路径让 A 的接单回执丢失，操作变为 `Unknown`，删除时 A 已恢复正常。两条路径下 DELETE A 均返回 200，Store 将原操作记为 `Failed/downloader_deleted`。原样重放 K 会创建尝试 1，A、B 各有一个任务。对照中让 `Submitting` 正常查到远端任务，重放后 A 有一个任务、B 为零，尝试编号仍为 0。

- [x] 在 `crates/api/tests/download_service_remediation/round21_downloader_retirement.rs` 增加这两条 HTTP 时序。用本地 RPC 同步点和 Store 重开建立初始条件。暂时查不到时断言 DELETE 返回可重试的 503、A 的配置仍在，原操作仍可对账。在远端恢复后再次删除，断言 K 只重放原回执。`Unknown` 已可查的情形应在同一次 DELETE 完成对账。
- [x] 修改 `crates/api/src/download_service/reconcile.rs` 的 `reconcile_submitting_operations_for_downloader`。按下载器分页处理 `Submitting` 与 `Unknown`，保留端点、归属与版本检查。给调用方返回可区分的结果，包括已结算、仍不确定、Store 错误。并发版本冲突后重读操作，只有已经有可靠终态的操作才算完成。读取候选或核实归属失败时同样保留未决事实。
- [x] 在 `crates/api/src/http/downloaders/instances.rs` 的 `delete_downloader` 消费结果。配置尚在且仍有不确定操作时结束本次删除，保留配置、重试依据与已有待办语义。只有全部结算后才调用 `delete_downloader` 写 app.db。配置已经删除且存在持久清理待办时，继续现有跨库恢复。区分 `get_downloader` 的读取错误与确实不存在。
- [x] 加一组分页边界用例，让未决操作位于第二页；再覆盖远端明确无任务和已有清理待办的重启路径。检查重试 K 后不会因曾经查询失败就改投 B。复用已有每下载器删除准入，网络查询在 SQLite writer 之外执行。[仓库写入约定](../../../AGENTS.md#关键位置)

## 2. 删除前对账服从前台写入准入 · P2

**复现**　让删除请求在 A 的 `torrent-get` 等待时切换实例为只读，再放行 RPC。DELETE 返回 `409 instance.read_only`，配置仍在，但操作已从 `Submitting` 变为 `Submitted`，且新增一行 `Owned` 归属。`instances.rs` 在裸 `http_work.run_to_completion` 中调用了会写 Subscribe 的对账过程，配置删除自身稍后才检查准入。

- [x] 复用第 1 项的两端夹具，增加只读切换用例。记录操作 revision、状态、归属和 pending，等收到查询后再切换。断言拒绝响应返回后这些记录保持调用前的值。用维护写入闸门关闭替换只读切换，再验证一次。重新放开准入后 DELETE 应完成。
- [x] 在 `instances.rs` 和 `reconcile.rs` 中让 DELETE 发起的对账走现有 `http/store_wait.rs` 的前台写入准入。开始工作前检查实例状态，每次获得实际 Subscribe writer 后复查。将准入拒绝或 writer 超时传回 HTTP 层。涉及操作结算、归属、outbox 以及后续清理的写入均使用该作用域。远端查询和 SQLite 写事务分别执行。
- [x] 验收只读返回 409、维护或 writer 繁忙返回现有相应错误，并检查配置以及实际写入的数据库行。让另一个下载器在 A 等远端时正常完成写入，验证锁的范围。[仓库写入与锁纪律](../../../AGENTS.md#硬性规则)

## 3. 退役配置时保留已确认的回滚和远端删除 · P2

**复现**　自动路由向 A 投递，回执返回前把订阅改为 B，首次 POST 返回 409 且 A 已成功撤销任务。删除 A 后重放 K 返回 200，但 A、B 均无任务，活动 pending 为零，尝试编号仍为 0。仅省略删除 A 的步骤，重放就会在 B 创建一个任务、一条活动 pending 和尝试 1。先通过任务 API 明确删除 Torrent，再删除下载器配置，也能复现错误成功。

- [x] 在 `round21_downloader_retirement.rs` 加入回滚后删配置、显式删除任务后删配置，以及远端任务仍在时仅删配置三个对照。覆盖首次创建键与复用任务的 `existing_owned` 键。核对每个键自己的操作 ID、尝试编号、远端任务数和 pending。
- [x] 修改 `crates/store/src/download_operations/retire.rs` 内的 Subscribe 事务。在批量改写归属前，按下载器、归属标签和操作 ID 检查本次操作已有的删除或回滚证据。只给应重放历史成功的操作登记 `downloader_retired_at`。保留 `existing_owned` 的已确认撤销记录。遇到仍为 `Unproven` 的回滚，先在配置可用时核对远端，无法证明时沿用第 1 项的可重试结果。
- [x] 核对 `crates/api/src/download_service/rollback_replay.rs` 对 `Retired` 和 `RolledBack` 的分支。从已撤销的 K 重投时使用当前可用的路由，并通过当前投递校验；历史成功只取回回执。再次执行退役恢复和重开 Store，结果应一致。运行既有 `/search/admit` 和手动提交重放用例。

## 4. 拆开订阅访问检查与新投递的范围校验 · P2

**复现**　用 K 成功投递 S01E01，通过 `PATCH /api/v1/subscriptions/{id}` 将起集改为 E02。远端仍有一个任务，活动 pending 为一条。原请求重放却得到 `400 subscribe.torrent_mismatch`，因为 `submit_blocking` 在查找历史操作前执行了当前范围校验。

- [x] 在 `crates/api/tests/subscribe_hooks_and_admit/idempotency_retry/auto_route_replay.rs` 通过真实 POST、PATCH、POST 重现。断言相同 K 与原有效载荷返回首次响应，同一操作和远端任务的数量保持一致。新键投 E01 应返回 400。用同键改变请求摘要应返回已有幂等冲突，使用无访问权限的账户应得到原授权错误。
- [x] 在 `crates/api/src/http/downloaders/submission.rs` 拆开 `resolve_subscribe_and_check_owner` 中的职责。请求格式、身份和订阅访问权限先检查，再通过 `submission_idempotency.rs` 的原始请求摘要查历史。`candidate_matches_subscribe` 用于首次投递、已确认可重新投递的操作，以及可能创建新 pending 的决策。
- [x] 在 `submission_idempotency.rs` 检查 `apply_replayed_outcome` 与 `ensure_replayed_pending`。对仍有访问权、已成功且超出现时范围的操作返回原回执。在现有 pending 和已清理 pending 两种初始状态下重放，后者应继续为零。对仍在范围内的操作验证现有 pending 恢复行为。

## 验收命令

写入回归用例后，可在相应测试模块名后追加 `::测试函数名` 运行单例。实现后运行以下整组测试，并与诊断方案共用一次最终 workspace 回归。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 download_service_remediation -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 subscribe_hooks_and_admit -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p store --test download_operations -- --test-threads=4
```
