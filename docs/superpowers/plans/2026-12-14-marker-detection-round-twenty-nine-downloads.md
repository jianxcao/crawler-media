# 第 29 轮 · 下载投递、收集和删除的归属校验修复方案

> **For agentic workers** — 使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans` 逐项执行，以 `- [ ]` 跟踪进度。

**目标**　同一 Subscribe 的同一链接发生并发投递或替换时，每次操作只能改变自己取得的待处理记录和远端任务。

**架构**　由 subscribe.db 的 Submitting 事务决定哪次投递可发送。读取待处理记录时一并取出 operation_id，后续条件写入使用这个原值。Transmission 写请求还需绑定远端会话和数字任务 ID。

**技术栈**　Rust 2024、rusqlite、axum、现有 Downloader trait 和本地协议桩。

**依据**　静态审查 `92eab65f...fd7f5b8f`。[SQLite 约束](../../adr/0008-sqlite-system-of-record.md)、[现有按操作结算](../../../crates/store/src/subscribes.rs#L123-L142)、[选择性下载用例](../../../crates/api/tests/subscription_e2e/f1_selective_files.rs#L172-L183)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。读走同一 subscribe 快照，禁止写者嵌套或持锁等待 RPC、文件 IO。每个用例使用两个本地 Downloader、同一 Subscribe 和同一 enclosure，以屏障控制先后顺序。Transmission 用例单独使用可切换会话的本地协议桩。断言 HTTP 响应、客户端任务和可收集状态，禁止用 SQL 文本或调用次数替代。每项写测试后运行对应命令，确认失败，再实施并重跑。

## 复核重点

1. A 尚未确认时强制投递 B，B 要在发送前得到冲突，见任务 1。
2. A 明确失败后允许重试，A 结果不明时保留原占位，见任务 1。
3. A 收集结束时 B 已确认，B 的状态与探测次数不变，见任务 2。
4. A 删除结束时 B 已确认，B 仍可收集，见任务 3。
5. 同哈希重新添加或服务重启复用数字 ID，新任务保持原下载选择，见任务 4。

## 任务 1　P1 拒绝无法取得归属的手动投递

[抢占逻辑](../../../crates/store/src/download_operations/pending_settlement.rs#L156-L194)遇到另一操作占有且 submitted_at 为 0 时直接落到成功返回。B 可发往另一 Downloader，[补记逻辑](../../../crates/store/src/subscribes/replay_pending.rs#L114-L153)又返回 AlreadyActive。若 A 失败释放占位，B 在远端存在却无法 Transfer。

- [ ] 在 `crates/api/tests/subscription_e2e/subscribe_pending.rs` 增加 `round29_unconfirmed_owner_blocks_force`。阻塞自动投递 A，向 `POST /api/v1/downloaders/submit` 发送 force=true 和 B 的 Downloader ID。断言 `assert_eq!(response.status(), StatusCode::CONFLICT)`，B 的任务列表为空。分别释放 A 为失败、Unknown 和确认，验证失败后新请求可以发送，Unknown 继续占位，确认后保留既有替换能力。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test subscription_e2e round29_unconfirmed -- --test-threads=4`，预期当前 B 可成功发送。
- [ ] 改 `crates/store/src/download_operations/pending_settlement.rs` 的 `seed_submitting_pending_in_tx`。在 active 分支先处理 `submitted_at == 0 && existing_op.as_deref().is_some_and(|id| id != operation_id)`，返回 `Err(StoreError::PendingAlreadyClaimed)`，回滚本事务的 wanted 占用。保留相同 operation 幂等和已确认替换的 staging。
- [ ] 核对 `crates/api/src/download_service/mod.rs` 的 AlreadyPending 映射，在 `crates/api/src/http/downloaders/submission.rs` 将该错误映射到 409，并提示等待当前投递完成。禁止在发送后把新操作的 AlreadyActive 当成取得归属的证明。重跑定向用例及既有强制替换用例。
- [ ] 提交 `fix(download): reject competing unconfirmed pending owners before send`。

## 任务 2　P1 后台 Transfer 不能结算替换任务

[收集输入](../../../crates/api/src/worker/transfer/run.rs#L285-L297)没有携带投递身份，[收尾](../../../crates/api/src/worker/transfer/run.rs#L138-L160)仅按链接标记 imported 或 rejected。与手动运行的结算方式不同，A 的结果能提前结束 B。

- [ ] 在 `crates/api/tests/download_service_remediation.rs` 登记新模块 `crates/api/tests/download_service_remediation/round29_owner.rs`。复用同目录 `round15_replay_routing.rs` 的路由夹具，新增 `round29_transfer_preserves_replacement`。A 已确认，后台 completed_files 暂停，强制投递 B 并等其确认，然后放行 A。分别给出可入库、拒绝和等待探测的结果。断言 `assert_eq!(store.pending_operation_owners(sub_id, "active").unwrap().get(&enc), Some(&op_b))`，让 B 在下一轮正常收集。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 round29_transfer -- --test-threads=4`，预期 A 接受或拒绝时 B 不再 active。
- [ ] 改 `crates/api/src/worker/transfer/run.rs`，在同一次 `with_read_snapshot` 中取得 `load_pending` 和 `pending_operation_owners(id, "active")`，让原始 owner 跟随选中的行经过对账和收集。结算调用 `Store::settle_pending_collection(id, enc, owner, rejected)`。缺失归属时跳过写入并记录原因，禁止结束时重读当前 owner 代替原值。
- [ ] 修改 `crates/api/src/probe_wait.rs` 和 `crates/store/src/pending_progress.rs`、`crates/store/src/pending_progress/connection.rs`，探测等待计数同样携带原 owner，更新条件包含 operation_id，未命中返回 None，避免触发 B 的耗尽通知。重跑三类结果及正常收集。
- [ ] 提交 `fix(transfer): settle collections against the observed operation`。

## 任务 3　P1 删除旧任务后不能移除新待处理记录

[删除收尾](../../../crates/api/src/http/downloaders/tasks.rs#L478-L508)先核对归属快照，随后按 Subscribe 和链接无条件删除 pending。两次投递分属不同 Downloader 时，远端删除 A 成功也会使 B 丢失。

- [ ] 在任务 2 的 `round29_owner.rs` 增加 `round29_remove_preserves_replacement`。阻塞 `POST /api/v1/downloaders/tasks/remove` 的 remove_owned，确认 B 后再释放 A。复用任务 2 的 active 断言并验证 A 远端已删除，B 保留。补无替换对照。
- [ ] 使用任务 2 的完整命令将过滤词改为 `round29_remove`，预期替换场景 active 查询为空。
- [ ] 改 `crates/api/src/http/downloaders/tasks.rs`，解析目标时在同一读快照取得 owner 和 Downloader，随删除请求传到收尾。改 `crates/store/src/subscribes.rs` 与 `crates/store/src/subscribes/connection.rs`，新增 `delete_confirmed_pending_if_owned(id: SubscribeId, enc: &str, owner: &str) -> Result<bool, StoreError>`，仅删除匹配的已确认 active 行。未命中保留替换者，不调用会恢复旧快照的投递回滚方法。
- [ ] 重跑两个场景，另验证 RPC 失败保留原记录。提交 `fix(download): preserve replacement pending on late task removal`。

## 任务 4　P1 Transmission 文件选择应绑定任务实例

[读取文件及写入](../../../crates/downloader/src/transmission.rs#L376-L429)都用哈希。主线曾使用数字 ID 写入。删除旧任务后重新添加同哈希任务，本地 [still_current](../../../crates/api/src/selective_files.rs#L267-L283) 仍能通过，files-unwanted 会改到新任务。

- [ ] 在 `crates/api/tests/subscription_e2e/mock_transmission.rs` 用受控桩模拟读取文件后替换为同哈希新 ID，以及重启后同 ID 新会话。在 `crates/api/tests/subscription_e2e/f1_selective_files.rs` 增加 `round29_transmission_instance`，覆盖立即与延迟选择。断言替换任务所有文件仍 wanted，正常任务只下载缺集。将原先断言写请求使用哈希的测试改为验证最终文件选择。
- [ ] 使用任务 1 命令过滤 `round29_transmission`，预期新任务有文件被设为 unwanted。
- [ ] 在 `crates/store/src/pending_progress.rs` 和 `crates/store/src/pending_progress/connection.rs` 同快照读取已确认 operation 对应的归属证据。改 `crates/api/src/selective_files.rs`、`crates/api/src/dynamic_downloader.rs`、`crates/downloader/src/client.rs`、`crates/downloader/src/qbit/downloader.rs` 与 `crates/downloader/src/transmission.rs`，将 select_files 的 hash 参数改为借用的 `SelectionTarget<'a>`，包含 `hash: &'a str` 和可选的 `session_id`、`task_instance_id`、`ownership_tag` 字符串引用。同步更新 `crates/downloader/src/lib.rs` 的导出、`crates/subscribe/tests/test_submitter/mod.rs`、`crates/api/tests/download_service.rs` 及本项的选择性下载测试桩，保留 qBittorrent 既有选择语义。
- [ ] Transmission 复用 `crates/downloader/src/transmission_instance.rs` 的会话绑定模式，核对读取到的 ID、hash 和原始回执，只有唯一归属标签时先验证标签再固定当前会话和 ID。复查本地条件后用 `rpc_pinned_session("torrent-set", json!({"ids":[id],"files-unwanted":skipped}), session)`。证据缺失、会话变更或归属不符时停止并记录原因，只有元数据未到时返回待重试。保留整包防误删判断。
- [ ] 重跑整个 `subscription_e2e` 和 `python3 scripts/with-build-lock.py cargo test -j4 -p downloader -- --test-threads=4`。提交 `fix(transmission): pin file selection to the confirmed task instance`。
