# 片头片尾检测分支第十一轮审查修复方案

> 执行者可使用 `superpowers:executing-plans` 或 `superpowers:subagent-driven-development`。每项按复现、修复、验收三步推进，通过后单独提交。

**目标**　避免误删文件，保证下载器与 SQLite 能在中断后收敛，并让远程声纹采集和队列控制正确反映实际结果。

**受审版本**　基点 `92eab65fba45ef0ff3a158dab955796bee93e4b0`，分支 `feat/marker-detection`，受审提交 `78e96a28dbb691c699b7a8c2039015a57e0a35ac`。四项重启实验使用 `9276f741` 的 API 二进制，至受审提交仅有文档改动。

**架构与技术栈**　Rust 适配器读取 Transmission 和 qBittorrent 的实时状态。Store 在 SQLite 中持久化下载操作、任务归属与 Boost 文件账本。marker 用 HTTP Range、FFprobe 和 FFmpeg 采集音频。React 设置卡消费独立的操作回执、设置和队列统计。

**契约**　下载归属与文件清理见 `docs/superpowers/specs/2026-11-03-plugin-system-design.md` 第 9 节。声纹采集预算见 `docs/design/marker-optimization.md`，单元取消与回执见 `docs/api-contracts/probe-settings.md`。

## 执行与验证约束

- 先从公开入口写出失败断言并单独运行，再修实现。下文代码片段是各用例要保留的断言或判定条件。文件清理用临时目录，下载器和媒体服务器用回环桩。读写 SQLite 的事务应在发起文件 IO、网络请求和等待前释放。
- 保留远程读取默认并发 1、间隔 500 ms，以及采集已有的字节和时间上限。严格墙钟用例按根 `AGENTS.md` 的 nextest 隔离规则运行。普通测试用下文包装器。新增 API 测试可挂在相应已注册的子模块下；单个 Rust 文件上限 800 行。
- 本轮在临时用例中复现了第 2、4、5、6、7、8、9、14、15 项。其余条目来自生产调用链、状态写入及协议核对，执行时先补出该项的失败用例。

## P1　文件清理和下载恢复

### 1. 将 Boost 清理确认绑定到预览时的文件

- [x] 在 `crates/api/tests/boost_cleanup_safety.rs` 已有的命令夹具下新增子模块。用宿主临时目录放入 A，执行 `downloader.prepare-cleanup`，取得管理员确认；在计划有效期内把同一路径替换成等长的 B，提交原确认。断言 B 的内容仍在、计划未成功完成、`retained_bytes` 没有释放。当前计划只绑定路径、任务 revision 和字节总数。
- [x] 修改 `crates/api/src/download_service/plugin_command_cleanup.rs` 的准备与执行步骤。锁外观察每个实际目录项，把路径键、文件类型和可重验的磁盘身份随计划持久化并纳入已有摘要。参照 `crates/store/src/pending_file_deletions.rs` 的精确路径与设备、inode、大小、修改时间记录；有关联账本时同时校验 FileVersion。确认时先验证整份清单，再按文件意图核验并删除。身份变化或无法确认时要求重新预览。
- [x] 对照验证原文件仍可正常清理，同一计划部分完成后重试仅结算匹配的项；多个文件中有一个已替换时，首次预检即报告冲突。分别断言磁盘内容、任务状态和预算，再运行末尾的 Boost 清理套件。

### 2. 在订阅投递回滚前持久化删除意图

- [x] 扩展 `crates/api/tests/plugin_core_slice_c_remediation/rollback_recovery.rs` 的远端已删除用例。让回环 Transmission 完成删除，在应答前停止测试 API 进程，用同一数据目录重启并重放原幂等键。当前得到 HTTP 200 和一条带 hash 的 pending，远端任务数为 0。验收条件是该 pending 对应实际存在的任务，且只有一次有效投递。
- [x] 在 `crates/api/src/download_service/rollback.rs` 的 `rollback_untracked_delivery` 内，针对确由本次 operation 创建且需要回滚的任务，先用 SQLite 短事务登记待核实的回滚状态、原端点和实例证据，再调用下载器。复用能区分不确定回滚的持久状态；准备写入失败时保留错误并跳过远端删除。得到确定结果以后按原 operation/revision 完成。
- [x] 重放沿用 `verify_uncertain_rollback_on_replay` 的身份核验。远端确认缺失时允许新的回滚后尝试；仍为原任务时按现有复用语义处理；端点不可用时保留待核验。分别在 RPC 前、RPC 成功后、SQLite 完成后重启，核对实际远端任务和 pending。原来已归属其他 operation 的复用任务仍应保留。

### 3. 在 Boost 删除下载器任务前保存保留文件清单

- [x] 用 `crates/api/tests/boost_cleanup_safety.rs` 的 `run_boost_cmd` 驱动 `downloader.delete-task`，让假下载器保留文件、删除任务，然后丢失响应。重启后核对远端缺失、宿主文件存在及 `retained_bytes`。当前重试在 `downloader-task-missing` 停止，清单尚未落库。
- [x] 在 `crates/api/src/download_service/plugin_command_ops.rs` 中把已核实的任务归属、规范化文件路径、允许根和预计保留字节传给 `crates/store/src/download_operations/boost_facts.rs`。用 revision 先持久化待删除任务及其清单，再删除远端任务。把最终转为 `RetainedOnly` 做成同一意图的幂等完成操作。周期同步更新状态时应识别这项在途意图。
- [x] 同一意图恢复时重新查询原实例。原实例确认已消失则从已存清单完成保留记账；仍存在则按原身份继续；遇到替换任务或查询失败，保留清单和占用。验证响应丢失、前后台 revision 竞争、正常删除和重复完成。保留账本应能继续走准备与确认清理。

### 4. RPC 16 恢复时接纳已写入远端的本次创建证明

- [x] 扩展 `crates/api/tests/download_service_remediation/rpc16_reconcile.rs`。先留下另一 operation 的同 hash `Foreign`，外部任务消失后新建合法实例。让 `torrent-set` 成功、紧随其后的读回掉线，再启动恢复。当前远端已有新标签和匹配回执，SQLite 反复冲突并停在 `Unknown`。
- [x] 修改 `crates/api/src/download_service/reconcile.rs` 中标签修复与证明构造的关系。对本次 operation 的唯一标签和已持久化的创建回执，用实时端点、会话、任务 ID 验证后生成 `FreshCreationProof`；事先已有标签、刚补写标签两条路径共用这一判断。匹配历史已拥有任务时继续复用其原始归属。保留 `crates/store/src/download_operations/ownership.rs` 对同一标签被判 Foreign/Broken 的限制。
- [x] 恢复两次，断言本次 operation 为 `Submitted`，仅一条成功事件；旧归属的状态和 operation 均保持原值。以不同会话或不同 ID、只有 hash、旧任务标签三种输入验证不会错误认领。

## P2　远程片头片尾采集

### 5. 保留带 CodecDelay 的连续 AAC 预卷

- [x] 在 `crates/marker/tests/capture_quantized/remote_laced.rs` 增加普通 FFmpeg 双声道 AAC-LC 的本地与 STRM 对照，44.1 kHz，初始填充 1024 个样本。用 `[1092,8500)` 毫秒断言 `assert_eq!(remote.metrics.sample_count, Some(118_528))` 且 `pcm_sha256` 与本地相等。本轮本地成功，STRM 报 `source_block_clock_discontinuity`，起点 1093 ms 的对照成功。
- [x] 在 `crates/marker/src/fingerprint/quantized/matroska_remote.rs` 的 `BlockCollector::push` 从最靠近窗口的 block 判断跨界。最后一个预卷 block 跨越起点时保留它及紧邻的前一块；结束于起点或更早时保留紧邻窗口的 priming block。沿用原始顺序、包数和字节限额。
- [x] 覆盖起点 883、976、1092、1093 ms，并用已有真缺口和重叠夹具验证仍会拒绝不连续的音频。比较最终样本数、PCM 哈希和窗口边界。

### 6. 继续读取未覆盖整个窗口的 HTTP 206 响应

- [x] 用同一测试入口提供 196,222 字节 MKV，回环服务每次最多返回 64 KiB，并准确声明 `Content-Range`。请求 `[1000,8500)` 毫秒，本地应有 120,000 个样本。当前开放范围 `bytes=529-` 收到 `529-66064/196222`，随后误报 EOF。
- [x] 修改 `crates/marker/src/fingerprint/quantized/remote_http.rs` 的 `open_stream` 和 `fetch_range`。解析响应中的起点、终点和总长，区分本段结束与文件结束；需要更多字节时，从已收到的连续区间末尾加一继续。所有分片共用原绝对截止时间、WorkControl 和累计读取上限。遇到区间跳跃、零进展或响应体短于它声明的区间时返回读取错误。
- [x] 验证分片落在 EBML 头内和音频块中间时均得到与本地相同的样本数及 PCM 哈希；同时覆盖真正截断的响应、读到真实文件末尾、第二段等待中取消。范围响应语义见 [RFC 9110 §15.3.7](https://www.rfc-editor.org/rfc/rfc9110.html#section-15.3.7)。

### 7. 首窗重定向使用本次采集的截止与取消信号

- [x] 在 `crates/marker/tests/capture_quantized/head_controls.rs` 用冷缓存回环 URL，暂停响应首个 `bytes=0-0` 请求 1.25 秒。分别以 150 ms 截止和请求开始后 100 ms 取消驱动公开 `capture_from_source`。当前分别约 1.27 秒和 1.34 秒才退出。用请求到达屏障与独立超时判断采集应在服务器放行前结束，分别检查 Timeout、Cancelled。
- [x] 将 `crates/marker/src/fingerprint/quantized.rs` 已计算的 `deadline_at`、`control` 传给首窗的远端目标准备步骤。在 `crates/marker/src/target.rs` 使用 `crates/marker/src/redirect.rs` 已有的 `resolve_remote_controlled`；把已解析的 URL 交给 FFprobe 参数构造，避免再次触发同步解析。沿用后续子进程的同一绝对截止。
- [x] 验证冷缓存成功、缓存命中、等待期间取消和截止耗尽；超时或取消退出后，下一项任务可取得原远程读槽位。

## P2　下载恢复和 Boost 账本

### 8. RPC 15 恢复暂停下载时完成原始启动意图

- [x] 扩展 `crates/api/tests/download_service_remediation/rpc15_identity.rs` 的重复投递暂停任务用例。让首次 `torrent-start` 失败并得到 `Unknown`，随后恢复服务。当前 operation 变为 `Submitted`，Transmission 仍为 `status=0`。
- [x] 在 `crates/api/src/download_service/mod.rs` 进入 `Submitting` 时持久化经过 Hook 的实际启动要求，以及足以区分待完成启动的阶段。更新 `crates/store/src/schema/v1/subscribe.sql` 与 `crates/store/src/download_operations/{types,operations,boost}.rs` 对应的普通与 Boost 写入路径。在 `crates/api/src/download_service/reconcile.rs` 核实原会话与实例，确有未完成启动且仍暂停时调用 `resume_task_instance` 并确认状态，再结算成功。
- [x] 检查持续 RPC 失败时保持可恢复，启动生效但丢响应时只需读回，实际要求暂停时保留暂停，以及原实例已被替换时停止修改。已成功终结的 operation 重放不应干预用户后续手动暂停。

### 9. RPC 15 回滚重放时传递已核实的创建回执

- [x] 在 `crates/api/tests/plugin_core_slice_c_remediation/rollback_recovery/round8/round10.rs` 给现有回滚用例加同 hash 的旧 Foreign 或 Broken 记录。新建后让首次回滚查询失联并留下 `Unproven`，恢复原端点后按原键重放。当前即使会话和 ID 匹配也返回 HTTP 500，pending 数为 0。
- [x] 在 `crates/api/src/download_service/rollback.rs` 的 `verify_uncertain_rollback_on_replay` 保存证据核对结果。新建归属行确属于本 operation、保存的回执与实际端点/会话/ID 全部匹配时，将 `CreatedFresh` 与相符的 `FreshCreationProof::CreationReceipt` 传给 `record_ownership_with_context`。缺证据、已替换及复用历史任务继续执行各自原有分支。
- [x] 断言已核实的新归属为 Owned、只复用一次，旧行仍是 Foreign/Broken；替换 ID 仍被拒绝，服务无响应时仍可重试。与任务 4 共用 Store 证明校验，但分别验证后台恢复和前台原键重放。

### 10. qBittorrent 的保留清单使用实际未完成目录

- [x] 扩展 `crates/downloader/tests/qbit.rs`。回环 Web API 提供独立的 `save_path` 和 `download_path`，`progress=0.5`，普通部分文件只存在于后者。通过 `task_files_by_hash` 检查映射后的路径；再用 Boost 删除、准备、确认流程检查真实文件和预算。当前清单指向最终目录，清理可在实际文件仍存在时结算。
- [x] 在 `crates/downloader/src/qbit.rs` 读入下载器报告的实际目录资料，在 `crates/downloader/src/qbit/boost_ops.rs` 根据任务完成状态、文件实际位置和路径映射生成一致的 `TaskFileSet`。对独立未完成目录、未完成文件名后缀或移动中无法确定的路径，保留占用并返回需要核实的结果。不要把预估路径不存在当作该文件已清理的证明。
- [x] 对照普通同目录、完成后已移动至最终目录、多文件和部分文件名带后缀的任务。确认前后分别检查主机上的文件与 Boost 快照的 `retained_bytes`。

### 11. 到期的 hold_days 应允许普通任务恢复管理

- [x] 在 `crates/api/tests/builtin_boost_cycle.rs` 用 `hr=false` 和 `hold_days=1` 提交任务，按事实中的 `hold_until` 控制检查时间。到期前暂停被拒绝，到期后预览允许，实际暂停或删除成功。当前非 H&R 任务会一直因 `protection-denied:state` 被拒绝。
- [x] 核对 `crates/api/src/download_service/outcome.rs` 的初始事实和 `crates/api/src/download_service/reconcile.rs` 的恢复事实。使 `hold_until > now` 独立表达限时保护，H&R 的 true、false、未知各自保留。将基于时间与保护原因的有效资格用于 `plugin_command_ops.rs`、`crates/api/src/plugins/boost/preview.rs` 和 Store 的 `boost_facts.rs` 准备清理检查。已有事实写着 `hold-active` 的普通任务也应在到期后恢复。
- [x] 在到期前一秒、等于到期时间、到期后一秒分别检查预览和执行。H&R 活动、H&R 未知、Library 引用与 Transfer 活动仍应独立阻止相应操作。周期同步和重启后再次运行同一组断言。

### 12. 区分 Transmission tracker 告警与本地任务错误

- [x] 在 `crates/downloader/tests/transmission.rs` 让归属明确的任务返回 `status=4,error=1`，分别调用 `submit_verified` 和 `query_task_status`。当前可下载的任务被判 `ExistingBroken`。再覆盖 tracker error 2 和 local error 3，以及无标签 RPC 15 的已核实回执。
- [x] 在 `crates/downloader/src/transmission.rs` 统一查询与重复投递两处的错误分类。Transmission 将 1、2、3 分别定义为 tracker warning、tracker error、local error。对可继续下载的 tracker 状态保留任务，避免给 `crates/subscribe/src/add.rs` 返回永久换源的 broken 结果；本地错误沿用现有处理。保留归属核验顺序。[Transmission 4.0.6 错误枚举](https://github.com/transmission/transmission/blob/4.0.6/libtransmission/transmission.h)
- [x] 断言 `error=1,status=4` 的任务保持原归属且 `broken == false`；本地缺文件仍返回原 broken 结果；foreign 任务不能被认领。用 Subscribe 的成功与换源输出验证适配器映射的下游效果。

## P2 / P3　声纹控制

### 13. P2　只中止取消事务命中的任务单元

- [x] 扩展 `crates/api/tests/marker_standalone_control/review_round2/mixed_batch_cancel.rs`。让旧排队任务 A 处于暂停且未派发状态，提交对它的取消；在事务完成、发送活动取消信号之前，经显式检测入口为同一 `file_id` 创建 B，并用 fake capture 屏障确认 B 在运行，再放行取消收尾。断言 A 已取消、B 能完成、回执 `aborted_running == 0`。用受控屏障固定交错顺序。
- [x] 修改 `crates/store/src/probe_tasks/fingerprint_control.rs`，把实际被更新的声纹单元以 `(job_id, file_id)` 成对返回；包括同一事务内连带取消的单元。元数据 handoff 和原有统计保持各自含义。在 `crates/api/src/http/fingerprint_settings.rs` 将配对结果传入 `crates/api/src/probe_manager/fingerprint_control.rs`，按活动注册表的完整键选取 WorkControl。
- [x] 覆盖旧任务确实运行时应中止、另一 job 同一文件应保留、同 job 中另一文件应保留，以及 `include_running=false`。同时检查任务最终状态与回执。沿用事务外发信号的设计，无需持有数据库 writer 等待进程结束。

### 14. P2　取消成功后正确报告统计刷新失败

- [x] 在 `web/test/marker-standalone-control.test.mjs` 挂载设置卡，取消 POST 返回 `{cancelled_units:2, aborted_running:1}`，紧随的统计 GET 返回 503。当前成功状态旁同时出现“终止声纹任务失败”。断言 `role=status` 保留数量，`role=alert` 仅说明统计读取失败。
- [x] 在 `web/components/fingerprint-settings-card.tsx` 的 `handleCancel` 分别处理 POST 与后续 GET。取得回执即显示操作结果，统计失败时提示队列数据需要刷新，并允许重新读取统计。按钮和定时轮询都应能恢复；统计重试只发 GET。
- [x] 检查 POST 自身失败时保留取消失败提示，GET 随后成功时清理统计错误。用 React `act` 验证重试刷新不会发起第二次取消。

### 15. P3　重读暂停状态时保留未保存的并发草稿

- [x] 在同一 React 测试文件把已保存的 1 编辑成 4。使暂停 POST 和确认设置 GET 均失败，点击“重试”并让设置及统计读取成功。当前输入从 4 变回 1。断言 `assert.equal(input.props.value, 4)` 且保存仍可用。
- [x] 编辑设置卡的 `load`。首次加载用服务器值创建表单；已有表单时使用函数式更新，依据之前的 `saved.workers` 和 `draftWorkers` 判断是否有待保存内容，再合并服务器状态。复用 `syncSavedSettings` 的草稿判断，避免两条刷新路径分化。
- [x] 验证未编辑表单随远端更新、数值草稿与清空输入均被保留、远端值恰好等于本地草稿后保存按钮禁用；卸载后的重试响应不可更新页面。

## 验收命令

执行每项时先按新增测试名过滤以确认预期失败。修复后运行对应的整组用例。以下均从仓库根目录执行。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 boost_cleanup_safety -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 download_service_remediation -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 plugin_core_slice_c_remediation::rollback_recovery -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 builtin_boost_cycle -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 marker_standalone_control -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p marker --test capture_quantized -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p downloader --test qbit --test transmission --test boost_downloader_ops -- --test-threads=4
python3 scripts/with-build-lock.py pnpm --dir web exec node --test test/marker-standalone-control.test.mjs
```

全部修复完成后运行一次工作区验收，并复查涉及的前端类型。

```sh
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast
python3 scripts/with-build-lock.py pnpm --dir web typecheck
python3 scripts/with-build-lock.py pnpm --dir web test
```
