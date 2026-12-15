# 片头片尾检测分支第十二轮审查修复方案

> 执行时可选用 `superpowers:executing-plans` 或 `superpowers:subagent-driven-development`。每项从公开入口写出失败测试，完成实现并跑通对照用例后，在当前分支单独提交。

**目标**　保护 Boost 未拥有的任务和文件，使订阅投递在重启、重放后与下载器一致，并保证声纹诊断、人工标记与实际播放的文件版本相符。

**受审版本**　`feat/marker-detection` 的 `ae84fc6bedb2de11e6befbdd7654b0ea18c666a9`，比较基点及 `origin/main` 均为 `92eab65fba45ef0ff3a158dab955796bee93e4b0`。

**架构与技术栈**　Rust 的 Downloader 适配器给出远端实例和文件信息，Store 在 SQLite 内保存下载操作、订阅占位、Boost 占用及文件版本。Axum 和 React 传递管理员操作针对的文件版本。marker 使用有界 HTTP 读取、FFprobe 与 FFmpeg 生成能与本地源比较的 PCM。

**设计依据**　下载提交和 Boost 清理见 [插件设计 §9](../specs/2026-11-03-plugin-system-design.md)。文件版本、声纹和采样证据见[标记设计](../../design/marker-optimization.md)，远端源行为见[远程媒体探测](../../design/remote-media-probing.md)，控制接口见[探测设置契约](../../api-contracts/probe-settings.md)。

## 执行约束

- 使用真实路由、下载服务或采集入口断言行为。下载器与媒体 HTTP 使用回环桩，文件放在测试临时目录。每项写完测试先用文末对应套件及测试名过滤运行，记录预期断言失败，再改生产代码。
- 下载状态和占位共用 subscribe.db 的单次写事务。Library、App 和 Subscribe 之间使用现有读快照及按版本复查。释放读写锁之后再等待网络、文件 IO；任务所有权可通过登记的令牌跨请求维持。见[仓库规则](../../../AGENTS.md)。
- 远程读取默认并发 1、间隔 500 ms。保留既有取消、绝对截止和容量限制。涉及 AAC 的夹具应允许 Linux CI 在没有 Apple 编码器时运行相同断言。

## P1 · Boost 的删除对象

### 1. 重试删除时重新检查仍存在的任务

- [x] 在 `crates/api/tests/boost_cleanup_safety/round11_safety.rs` 用 `FaultyBoostDownloader` 让首次 `downloader.delete-task` 在删除前失败。保留同一远端实例，设置 `claimed_by_app=true`，用新命令重试。临时用例实得 `succeeded` 且远端任务消失。断言重试被拒、任务保留、占用未结算。
- [x] 修改 `crates/api/src/download_service/plugin_command_delete.rs` 的 `resume_pending_delete_intent`。确认原实例已消失时用持久清单完成记账；原实例仍在时，复用首次删除的 `load_delete_protections`、`check_protection_eligible` 和 `resolve_and_verify_delete_task_files`。若目录已从未完成目录移到成品目录，只有在新清单通过检查并以当前 revision 写入意图后才调用删除 RPC。
- [x] 在相同实例上分别验证新增认领、活跃 Subscribe 和文件位置改变。对照远端已消失、实例被替换、无法查询三种恢复路径，检查下载器实际状态、保留路径及 `retained_bytes`。运行 Boost 套件。

### 2. 从 qBittorrent 的可清理清单排除跳过的文件

- [x] 扩展 `crates/downloader/tests/qbit.rs` 的回环 Web API。A 为 `priority=1, progress=1`，B 自始为 `priority=0, progress=0`。当前只有 A 在磁盘时，公开的 `task_files_by_hash` 仍返回 A、B。用 `crates/api/tests/boost_cleanup_safety/round11_identity.rs` 的实际适配器再遍历删除任务、准备、确认、删除文件，分别覆盖 B 缺失与 B 路径上已有一份独立文件，后者最终内容必须原样保留。
- [x] 在 `crates/downloader/src/qbit/boost_ops.rs` 的 `qbit_task_files_by_hash` 中，以可归属于任务的数据构造 `TaskFileSet.files`。结合 qBittorrent 的选择、进度和现有目录映射，只把有证据的文件送入宿主可删除清单。若文件取消选择前已有数据、共享分片或位置不明，显式标记需人工核实并保留无法核实的占用。路径上碰巧存在文件不能建立归属。
- [x] 核对清单、实际文件内容与最终预算。增加已完成、独立下载目录、未完成后缀、选择发生变化的对照。运行 qBit 和 Boost 套件。

## P1 · 订阅下载的恢复与重放

### 3. 恢复尚未发出 add 请求的下载意图

- [x] 在 `crates/api/tests/download_service_remediation.rs` 已有的幂等用例旁增加重启用例。阻塞种子读取，等待操作可见为 `Intent` 后停止 API，以同一目录重启，再发送相同请求和幂等键。当前 HTTP 返回 200、结果为 `Unknown`，远端始终没有任务，原占位没有 hash。验证原键最终得到一条真实投递，确认时间为正。
- [x] 在 `crates/api/src/download_service/reconcile.rs` 为确定已经失去执行者的 `Intent` 增加启动恢复。优先在请求准入前收回上一进程的意图；线上周期恢复若共用此路径，则需能证明旧执行者已失效。现有 `accept_intent_op` 和 `enter_download_op_in_flight` 之间有时间窗，单凭瞬时集合为空不足以判断崩溃。
- [x] 在 `crates/store/src/download_operations/operations.rs` 按预期 state/revision 回收该操作和它自己的未确认占位，让原摘要沿现有失败重试路径继续。核实实际状态流转后对任何持久化的前置预留使用同样的所有者检查。并发发送同键只产生一条远端任务，活跃的种子读取继续，异摘要保持冲突。已进入 `Submitting` 的操作仍需查下载器。

### 4. 同一 operation 的重放应等待活跃回滚结束

- [x] 扩展 `crates/api/tests/plugin_core_slice_c_remediation/rollback_recovery/round11_intent.rs`。在远端接受 add 后变更 Subscribe，阻塞回滚的 remove 在真正删除前执行；此时发起相同幂等键的第二个请求。当前第二请求返回 200 并确认 pending，放行后第一请求返回 409、远端为零，而 pending 仍带 hash。
- [x] 修改 `crates/api/src/http/downloaders/submission_idempotency.rs`、`crates/api/src/download_service/rollback.rs` 与 `crates/api/src/download_service/rollback_replay.rs`。把按 operation 登记的在途资格从提交延续至订阅占位确认或回滚完成，重放进入核验前先检查/取得同一资格。原执行者仍活跃时返回可重试状态，或在锁外等其完成。独立进程恢复才能按已有的端点、会话和实例证据处理未知结果。
- [x] 为「已发布 Submitted、尚未登记回滚」与「已登记 Unproven、RPC 尚未生效」各设一道屏障。断言任一屏障期间都不会确认将被删除的任务；随后重放只关联实际存在的任务。保留进程中断、端点不可用及替换实例的用例，状态写入按当前 revision 比较更新。

### 5. Unknown 对账时同步结算订阅占位

- [x] 扩展 `crates/api/tests/download_service_remediation/rpc16_reconcile.rs` 或其已注册的同级用例。模拟 add 响应丢失，分别让原任务存在或确定不存在，再重启。当前存在时 operation 变为 `Submitted` 且 hash 正确，但 pending 仍是 `(submitted_at=0, info_hash=NULL)`；不存在时 operation 变为 `Failed/reconciled_not_found`，pending 仍为 active，原键重试报 `409 subscribe.slot_taken`。
- [x] 修改 `crates/store/src/download_operations/operations.rs` 的 `reconcile_download_operation_with_outbox`。在同一 subscribe.db 事务里提交 operation、归属、关联的 pending、Boost 预留和 outbox。复用 `crates/store/src/subscribes/connection.rs` 的确认/撤销语义，在 `crates/store/src/schema/v1/subscribe.sql` 给预占行记录所属 operation 或等效的不可混淆令牌；按拥有者和未确认状态更新。
- [x] 验收两个终态。成功时 pending 使用同一 Downloader、真实 hash 和正数提交时间；确认无任务时释放原占位并能用原键重试。不确定时继续持有；替代操作已取得同一订阅槽位时保留新行；没有 Subscribe 的操作不创建 pending。重复对账应只产生一次终态事件。

第 3、5 项共用占位与操作的关联，宜先实现第 5 项的事务，再让启动恢复复用其中的条件更新。第 4 项单独控制活跃请求的执行资格。重启和并发用例的断言如下。

| 观察到的状态 | 远端状态 | 允许的占位变化 |
|---|---|---|
| 当前进程仍持有提交或回滚资格 | add/remove 尚在执行 | 重放保留未确认状态 |
| 上一进程遗留 Intent | 从未发出 add | 收回旧操作自己的未确认占位，允许原键再投递 |
| Unknown 已核实原实例 | 存在且有相符归属 | 确认拥有者相符的 pending，写入 hash 和时间 |
| Unknown 已确认失败 | 原任务不存在 | 释放拥有者相符的未确认占位 |
| 查询下载器失败 | 未知 | 保留占位与待对账状态 |

## P2 · 中断的 Boost 文件清理

### 6. 过期后允许重新授权清理剩余文件

- [x] 扩展 `crates/api/tests/boost_cleanup_safety/round11_identity.rs` 的部分完成用例。准备包含 A、B 的短期计划，模拟中断前已删除 A，等待过期，再重新准备。临时用例设置 TTL 为 1 秒，重建计划返回 `manual-cleanup-required`，B 仍存在，账上仍占 8 字节。增加同一 SQLite 目录重启后的对照。
- [x] 在 `crates/api/src/download_service/plugin_command_cleanup.rs`、`crates/api/src/download_service/plugin_command_cleanup_identity.rs` 和 `crates/store/src/download_operations/boost_facts.rs` 保留上一计划已核实的每项身份及删除进度。执行前记录本次删除意图，重试时区分同一已核实对象的缺失、首次遇到的缺失，以及同路径出现的新文件。
- [x] 重建授权时复查保护、根目录和剩余原件，生成新的 handle、revision、到期时间与确认令牌；原令牌应过期。手动确认和 `crates/api/src/plugins/boost/cycle_submit.rs` 的自动路径均应能最终清理 B、只结算一次。验证原件已全部消失、部分被同名新文件替换和未经预览的缺失三种情况。

## P2 · 当前文件版本与管理员操作

### 7. 人工编辑和删除使用页面读到的文件版本

- [x] 在 `crates/api/tests/marker_standalone_control/manual_async_obs.rs` 先 GET 旧版本，调用公开的 `Store::replace_file_source` 换版，再 PUT 原草稿。实测旧版的 1000–5000 ms 收到 HTTP 200，SQLite 把 `locked=true` 的旧范围写到新版。另给新版创建一条人工标记，验证旧页面的 DELETE 得到 409，新版记录仍在。
- [x] 在 `crates/api/src/http/marker_control/render.rs` 返回绑定当前 FileVersion 的编辑版本值，`crates/api/src/http/marker_control.rs` 的 PUT/DELETE 请求必须携带相同值。建议用包含 revision 和 source_version 的不透明字符串 `file_version`，DELETE 按普通查询参数编码。让 `crates/api/src/http/marker_control/manual.rs` 在现有物理观测及写事务中使用同一预期版本，发生冲突时复用 `409 chapters.source_changed`。
- [x] 更新 `web/lib/api/libraries/chapters.ts`、`web/components/library-item/marker-control-helpers.ts` 和 `web/components/library-item/marker-control-panel.tsx`。打开表单时把行版本保存到 EditDraft，轮询时保留草稿原版本；列表删除带上当时展示的行版本。409 保留时间草稿并提示重新核对剪辑，避免自动套用至新版。更新 `docs/api-contracts/probe-settings.md` 与 `web/test/marker-standalone-control.test.mjs`，验证同版编辑、解锁、删除及换版冲突。

### 8. 当前条目诊断按源版本选择声纹结论

- [x] 在 `crates/api/tests/marker_standalone_control.rs` 的已注册子模块中，给 A 版写入带 `source_revision` 及 `source_version` 的终态 `no_match`，完成任务后将文件替换为 B 版。实测新版 GET 季诊断仍返回旧 job 的「无匹配片段」，而正式 marker 已清空。用 `verified` 再做一次。
- [x] 修正 `crates/api/src/http/marker_control/render.rs` 的 `build_file_entry` 及 `crates/store/src/probe_tasks/fingerprint_control.rs` 的候选选择。从同一 Library 读快照取得行版本，只有结论的两个字段均匹配时，才对该行输出 Intro/Outro 决策。避免先按 `file_id` 取一条旧结果再过滤，漏掉新版活动单元；缺少版本证据的结果可保留任务状态和历史。
- [x] 验证同版原结论可见、新版未检测时没有旧标签、新版正在检测时返回新 job、新版检测完成后返回新结果。历史任务查询仍应能取得旧结果，电影及 TV 季页面均经过 `build_file_entry`。

## P2 · 远端声纹采集

### 9. AAC 预卷按实际初始填充样本数计算

- [x] 在新建的 `crates/marker/tests/fixtures/aac-lc-delay-2112.mkv` 保存短小、可复现的测试音视频，注明使用 FFmpeg 的 `aac_at` 及生成参数，在 `crates/marker/tests/capture_quantized/remote_laced_round11.rs` 加入公开采集入口的对照。48 kHz 双声道样本的 FFprobe 流信息和首包均报告 2112 个填充样本。窗口 [511, 8000) ms 在基点两端及本版本地均有 119824 个样本，当前 STRM 报 `insufficient measured AAC overlap preroll`。
- [x] 修改 `crates/marker/src/fingerprint/quantized/matroska_remote.rs` 的 `BlockCollector::push` 与切片组装。由实际 CodecDelay、原生采样率、每块帧数和起点处的重叠确定应保留的连续前置样本；在局部重组时确保填充仅被消费一次。核对 `crates/marker/src/fingerprint/quantized/ledger.rs` 对首包跳样及帧对应的现有证明，保留时间连续性校验。
- [x] 至少覆盖起点 511、533、554、1000 ms，以及普通 1024 样本初始填充和带 lace 的对照。断言 `remote.metrics.sample_count == local.metrics.sample_count` 且 `remote.metrics.pcm_sha256 == local.metrics.pcm_sha256`。超出预算和真正缺包应维持失败，不能以放宽时钟容差使测试通过。

对 48 kHz 夹具的 [511, 8000) ms 用例，在两次 `capture_window` 返回成功后保留以下断言。其中 119824 是输出 PCM 的样本数。

```rust
assert_eq!(local.metrics.sample_count, Some(119_824));
assert_eq!(remote.metrics.sample_count, local.metrics.sample_count);
assert!(local.metrics.pcm_sha256.is_some());
assert_eq!(remote.metrics.pcm_sha256, local.metrics.pcm_sha256);
```

### 10. 给整段 HTTP 200 响应保留有界顺序读取路径

- [x] 为 `crates/marker/tests/capture_quantized/remote_laced_round11.rs` 的回环服务器添加固定返回 `200 OK`、`Accept-Ranges: none` 的模式。普通 44.1 kHz AAC 在 [1000, 8000) ms 的基点 STRM、基点本地与本版本地均产生相同的 112000 个样本；本版 STRM 查询非零 Cues 偏移时返回 `remote range request returned HTTP 200`。
- [x] 修改 `crates/marker/src/fingerprint/quantized/remote_http.rs`、`crates/marker/src/fingerprint/quantized/matroska_headers.rs` 与 `crates/marker/src/fingerprint/quantized/matroska_remote.rs`。首次从零读取媒体正文收到 200 时保留同一响应，回放已读头部并顺序读取 Cluster 至窗口末尾，跳过需要反向读取的 Cues。206 仍使用分段与定位逻辑。保留原文件位置映射，保证两种输入生成的 PCM 可直接比较。
- [x] 读取过程中对包括跳过的字节在内的正文累计计费。沿用同一绝对截止、取消信号、512 MiB 顺序扫描上限及更小的证据上限。以 112000 样本及本地 PCM 哈希验收成功路径，另测无 Content-Length、正文截断、取消、目标超预算、206 分段，确认不发生第二次全文件下载。

## 验证与交付

以下为实现阶段的验收命令。普通测试每次使用构建包装器。新增测试先加模块/函数名过滤，修复后跑对应整组；全部修复完成后再运行一次 workspace。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 boost_cleanup_safety -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p downloader --test qbit -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 download_service_remediation -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 plugin_core_slice_c_remediation -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 marker_standalone_control -- --test-threads=4
python3 scripts/with-build-lock.py pnpm --dir web exec node --test test/marker-standalone-control.test.mjs
python3 scripts/with-build-lock.py pnpm --dir web typecheck
python3 scripts/with-build-lock.py cargo test -j4 -p marker --test capture_quantized -- --test-threads=4
python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast
```

**本轮审查结果**　已有定向测试共 148 项通过，分别为 marker 控制 API 44 项、Web 25 项、量化采集 28 项、Boost 清理 16 项、下载服务 16 项、订阅投递回滚 18 项、qBittorrent 目录与后缀专项 1 项。这次审查未执行全量 workspace 或真实 115 验收。

10 项触发条件另以临时测试或独立本地进程核验。第 2 项实测到适配器错误列出跳过路径，同名文件进入清理的后果由后续生产调用链确认。第 3–5 项用健康端点确认服务版本后，经过实际 HTTP、进程重启或并发重放，并查核 SQLite。第 6 项用移除一个已预览的文件模拟进程中断后的磁盘状态。第 7 项实际执行了旧版 PUT，旧版 DELETE 经过同样的版本读取路径。第 9、10 项使用同一测试程序、同一文件和回环源分别运行两版采集。
