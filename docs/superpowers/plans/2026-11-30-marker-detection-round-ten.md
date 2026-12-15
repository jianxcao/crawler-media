# 片头片尾检测分支第十轮审查修复方案

> 供执行者逐项使用 `superpowers:executing-plans` 或 `superpowers:subagent-driven-development`。完成一项的回归验证后再勾选。

**目标**　避免 Boost 操作已换主的下载，恢复可验证的 Transmission 任务，并修复远程片头采集与队列设置的可复现错误。

**受审版本**　`origin/main` 的 `92eab65f` 至 `feat/marker-detection` 的 `0e9ffbcf`。任务 2、4、5、6、7、8 已用临时公开入口用例复现。任务 1、3 已追踪到实际命令及 HTTP 错误映射。

**架构与技术栈**　Rust 下载适配器核验远端标签、会话和任务实例。SQLite 保存 operation、ownership 和 Boost 事实。Matroska 解析器为 FFprobe 选择包含所需 AAC 包的起读位置。React 设置卡分别处理后台状态、用户操作和可编辑草稿。

**契约**　下载归属和清理见 `docs/superpowers/specs/2026-11-03-plugin-system-design.md` 的下载与刷流章节。采集和设置见 `docs/design/marker-optimization.md`、`docs/api-contracts/probe-settings.md`。

## 执行约束

每项先在列出的公开入口添加失败用例，记录实际输出，再修改生产实现并复跑正反例。普通构建和测试使用 `python3 scripts/with-build-lock.py`，Cargo 使用 `-j4`，测试使用 `-- --test-threads=4`。通过本地回环桩验证远端状态。保持远程读默认并发 1、间隔 500 ms。数据库锁外执行 RPC。每个通过验收的任务可在当前分支独立提交。

### 1. P1　Boost 控制和删除前验证远端任务

- [x] 在 `crates/api/tests/boost_cleanup_safety.rs` 用 `seed_boost_task` 留下一条可清理的 `Seeding` 事实及原 `Owned` 记录。在假下载器上把它换成同 hash、无原标签的任务。使用已有 `run_boost_cmd` 分别请求 `downloader.control` 和 `downloader.delete-task`。断言替换任务仍存在、暂停状态和标签保持原值，原事实仍为 `Seeding`，没有新增待清理的文件清单。补一例保留 `downloader_id`、切换实际端点。
- [x] 修改 `crates/api/src/download_service/plugin_command_ops.rs` 的 `execute_control`、`execute_delete_task`。保留现有 grant、revision、HR 和路径检查，从实际 ownership 行取端点及创建证据。在解析出的同一个客户端上核对端点，并用 `query_task_status(hash, ownership_tag)` 验证具体远端任务。有标签时检查该事实的归属标签，无标签时要求端点、会话、实例均匹配。
- [x] 将验证所得的目标用于随后读取文件清单和修改任务。Transmission 删除复用 `delete_task_instance` 和已验证的会话；对支持实例寻址的控制也固定实例。连接失败应当返回可重试失败，身份不符应拒绝。只有已验证任务成功删除才能调用 `persist_retained_task`。
- [x] 验收同一未替换任务仍可控制、仍可执行保留文件的删除。对被替换任务同时检查远端和数据库，例如 `assert!(dl.task_files_by_hash(hash).unwrap().is_some())`。运行 `cargo test -j4 -p api --test api_suite_2 boost_cleanup_safety -- --test-threads=4`，加上述包装器。

### 2. P1　让同 hash 的新建实例能够完成 SQLite 提交

- [x] 扩展 `crates/api/tests/download_service_remediation/rpc15_identity.rs`。在 RPC 桩预置外部任务 H，用 `ApiDownloadService::submit` 得到 `existing_foreign`。从桩移除 H，用新的 operation 再次提交相同内容。本轮实测为远端已新建 ID 1、服务返回 `Conflict`、operation 留在 `Submitting`。
- [x] 在 `crates/api/src/download_service/outcome.rs` 的 `settle_added_outcome` 区分适配器返回的实际新建证明与历史任务复用。在 `crates/store/src/download_operations/ownership.rs` 的 `upsert_ownership_in_tx` 将跨标签冲突约束限定到无法证明新实例的情况。可信来源须来自适配器的创建回执或本次操作在远端的唯一标签；仅将输入的 `provenance_kind` 改成 `CreatedFresh` 不构成证据。
- [x] 验收 `matches!(outcome, DownloadOutcome::Submitted { already_owned: false, .. })`。旧操作仍为 `Foreign`，新操作和新 `Owned` 行使用新标签、端点和实例。对历史 `Broken` 行重复测试。相同标签上的 Foreign 升级、仅凭 hash 的跨标签升级仍须拒绝。分别跑 `rpc15_identity` 和 `crates/store/tests/download_operations/main.rs` 所属的归属测试。

### 3. P2　RPC 15 回滚结果未确认时，重放应使用持久化回执

- [x] 在 `crates/api/tests/plugin_core_slice_c_remediation/rollback_recovery/round8.rs` 组合现有的实例回执和查询暂时失败夹具。让远端添加成功，随后本地订阅变更触发回滚，首次核实时 RPC 不可达。确认 ownership 为 `Unproven`。恢复原订阅与连接，使用相同 `Idempotency-Key` 重发 `POST /api/v1/downloaders/submit`。
- [x] 修改 `crates/api/src/download_service/rollback.rs` 的 `verify_uncertain_rollback_on_replay`。在已查询到任务且标签不可用的分支，通过 `helpers::compare_receipt_against_live` 对比持久化端点、会话和实例。完全吻合时继续现有的 `Owned` 或 `Broken` 结算。已确认换实例时拒绝复用；证据缺失或会话轮换时保留可重试结果。
- [x] 断言 HTTP 200、复用原 operation、只有一个远端任务和一条 pending。增加端点切换、会话轮换及同会话替换 ID 的对照，再跑 `cargo test -j4 -p api --test api_suite_2 rollback_recovery -- --test-threads=4`。

### 4. P2　RPC 15 复用暂停任务时执行恢复动作

- [x] 在 `rpc15_identity.rs` 的本地桩中保存 `status`，让 `torrent-start` 改变该状态。先创建任务，手动暂停，再以 `paused=false`、新 operation 提交。当前返回 `Submitted { already_owned: true }` 时，远端 `status` 仍为 0。
- [x] 将最终 `paused` 请求值从 `crates/api/src/download_service/outcome.rs` 传入 `helpers.rs` 的 `apply_rpc_below16_owned_fallback`。在回执完全匹配、`query.broken == false`、`query.paused && !requested_paused` 时，通过适配器对已核实实例执行恢复。可复用 `transmission_boost.rs` 的 `rpc_pinned_session`，发送 `torrent-start` 时使用该会话和数字 ID。恢复 RPC 的结果未确认时保留可对账状态。
- [x] 通过 `query_task_status` 断言远端已运行、任务数仍为 1。重复 `paused=true` 应继续暂停；实例替换后应拒绝操作。执行 `cargo test -j4 -p api --test api_suite_2 rpc15_identity -- --test-threads=4`。

### 5. P2　RPC 16 补齐归属标签后再结束对账

- [x] 在 `crates/api/tests/download_service_remediation/` 复用真实 Transmission 适配器和可保存标签的本地 RPC 桩。让 `torrent-add` 成功、首次 `torrent-set` 标签失败，断言 `Unknown` 的创建回执已保存。恢复桩的标签写入能力，调用 `recover_plugin_startup_for_test`，再用新 operation 重复提交。当前数据库已是 `Submitted`、远端标签为空，重复提交返回 `existing_foreign`。
- [x] 在 `crates/api/src/download_service/reconcile.rs` 的 `classify_reconciled_outcome` 前处理这种可修复的标签缺失。只有完整回执与当前任务匹配时，才允许适配器在该会话和数字 ID 上合并本次 operation 标签、系统任务标签及可恢复的必要标签。复用 `crates/downloader/src/transmission_boost.rs` 的固定会话写入与读回核验；保留现有用户标签。必要的提交参数若无法从 operation 重建，在进入 `Submitting` 时与 operation 一起保存。
- [x] 断言恢复后远端 `owned_by_tag` 为真，再次提交返回 `already_owned: true`。持续写失败时保持 `Unknown` 和预算占用；会话或 ID 被替换时停止补写。重复恢复两次，断言只产生一次成功终态事件。运行 API 的 `download_service_remediation` 组和 downloader 的 `transmission` 测试。

### 6. P2　远程 AAC 窗口早于第一条 Cue 时从首个 Cluster 读取

- [x] 在 `crates/marker/tests/capture_quantized/remote_laced.rs` 复用 `container.rs`，生成 24 秒、44.1 kHz 的双 Cluster 文件，第二个 Cluster 从 8,916 ms 开始。仅为第二个 Cluster 写一条有效 Cue。对同一文件和回环 HTTP Range 的 STRM 分别请求 `[2000, 14000)`。本地返回 192,000 个样本，当前远程失败原因为 `insufficient measured AAC overlap preroll`。
- [x] 修改 `crates/marker/src/fingerprint/quantized/matroska_headers.rs` 的 `choose_cluster_start`。存在不晚于回溯目标的 Cue 才取其 Cluster；否则使用物理 `first_cluster_offset`。在 `load_headers` 确保需要回退时可通过现有有界顶层遍历找到首个 Cluster，即使头部已有 Cues 或 SeekHead 且首个 Cluster 落在 64 KiB 以外。
- [x] 比较 `assert_eq!(remote.metrics.pcm_sha256, local.metrics.pcm_sha256)` 和两端 `Some(192_000)`。再测目标晚于有效 Cue，以及首 Cluster 前有大段 Void 的情况，确保后段仍可定位、填充仍被跳过。运行 `cargo test -j4 -p marker --test capture_quantized -- --test-threads=4`。

### 7. P2　暂停或恢复期间的轮询不能丢弃操作回执

- [x] 在 `web/test/marker-standalone-control.test.mjs` 使用 `deferred()` 和假时钟。初始 `paused=false`，点击暂停，让 POST 等待；推进 10 秒，让空闲轮询读到旧值；再让 POST 成功并返回 `paused=true`。在下次轮询前断言按钮为“恢复声纹队列”。本轮复现显示“暂停声纹队列”。
- [x] 修改 `web/components/fingerprint-settings-card.tsx`。开始用户操作时同步递增版本以作废旧状态读，并用 ref 标记正在修改。操作及失败后的确认 GET 尚未结束时，定时和 `visibilitychange` 入口都跳过刷新。清除标记后恢复轮询，继续防止卸载后的回执更新状态。
- [x] 交换轮询与操作的完成顺序，验证旧响应、失败轮询和页面恢复可见这三种情况。成功回执立即更新按钮，失败回执仍能通过设置 GET 确认，随后轮询能展示其他终端的变更。

### 8. P2　同步其他标签页保存的并发数，并保留本页草稿

- [x] 在同一前端测试文件中挂载干净的设置卡。把模拟后端的 `workers` 从 1 改为 3，推进 10 秒。断言输入框为 3、保存按钮禁用。再将输入设为 1，断言保存可用。本轮复现中状态栏已为 3，输入仍为 1，管理员无法直接保存回 1。
- [x] 修改 `FingerprintSettingsCard.applyQueueStatus`。更新 `saved.workers` 和 `saved.paused`。用同一份表单状态计算 `wasDirty = draftWorkers !== saved.workers`，原表单干净时采用远端并发，原表单有未保存编辑时保留输入，并按新的已保存值重算 `dirty`。
- [x] 增加正在编辑的对照。旧基准 1、本页草稿 2、远端更新为 3 时保留 2 并允许保存；远端也更新为 2 时清除 `dirty`；用户清空输入时保持原校验。任务 7、8 均用 `python3 scripts/with-build-lock.py pnpm --dir web exec node --test test/marker-standalone-control.test.mjs` 验证。

## 合并前验收

完成对应修复后，在回环端口可用的环境执行 `python3 scripts/with-build-lock.py pnpm --dir web typecheck`、`python3 scripts/with-build-lock.py pnpm --dir web test`，最后执行一次 `python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast`。
