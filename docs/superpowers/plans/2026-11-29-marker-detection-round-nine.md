# 片头片尾检测分支第九轮审查修复方案

> 执行者使用 `superpowers:executing-plans` 或 `superpowers:subagent-driven-development`，逐项完成下面的回归测试和修复。

**目标**　让下载任务归属可以验证，让远程声纹采集覆盖请求窗口，并让管理界面准确展示已经提交的操作和检测结果。

**受审范围**　`origin/main` 的 `92eab65f` 至 `feat/marker-detection` 的 `c026e181`。本文件记录 14 项发现。任务 1–7 涉及下载，8–11 涉及媒体采集，12–14 涉及队列与诊断。

**架构与契约**　下载服务在 SQLite 记录投递事实，适配器验证远端实例。媒体读取在同一 `SampleWindow` 下对照本地和 HTTP Range 得到的 PCM。管理端分别读取已提交设置、队列统计和任务历史。见 `docs/adr/0013-wasm-plugin-runtime.md`、`docs/design/marker-optimization.md`、`docs/api-contracts/probe-settings.md`。技术栈为 Rust、SQLite、Transmission RPC、FFmpeg、React。

**执行约束**　每项先通过公开入口跑出失败，再修改实现并复跑同组对照，通过后在当前分支独立提交。网络使用回环服务。构建使用 `scripts/with-build-lock.py`，普通 Cargo 使用 `-j4` 和 `--test-threads=4`。远程读取保持生产默认并发 1、间隔 500 毫秒。共享下载身份的改动按 1、2、3、4 的顺序集成，任务 6 复用任务 5 的会话约束。

## 下载提交、恢复与回滚

### 1. P1　重复投递时核实旧版 Transmission 上的远端实例

- [x] 复用 `crates/api/tests/download_service_remediation/extra.rs` 的 RPC 15 桩。第一次成功添加 H 并返回 ID 1，随后通过桩删除它、用 ID 2 添加相同 H，再以新 operation 提交。断言本次没有得到 `Submitted { already_owned: true }`，外部任务仍在，订阅没有新增 pending。
- [x] 修改 `crates/api/src/download_service/outcome.rs` 的 `apply_rpc_below16_owned_fallback`。用创建回执记录可核对的端点、会话和实例标识；在 `crates/downloader/src/client.rs` 与 `transmission.rs` 让适配器把创建证据随成功结果交给服务。在 `crates/store/src/download_operations/` 保存归属证据。旧 `Owned` 行的 hash 只用于找候选。当前任务身份相符才返回复用，明确不符时保留 `ForeignDuplicate`，证据缺失时保留未证实结果。
- [x] 用同一未替换实例作正例，再用同一下载器 ID 改指另一端点作反例。比较公开结果、远端任务、SQLite 归属。

### 2. P1　恢复尚未发出添加请求的 `Submitting` 操作

- [x] 在 `crates/api/tests/plugin_core_slice_c_remediation/rollback_recovery/round8.rs` 使用现有 `Submitting` 夹具，在同端点预置外部 H，本次操作仅持久化提交意图。调用 `recover_plugin_startup_for_test`，断言操作仍待核实，新增 `Owned` 和 Boost task fact 的数量均为零。
- [x] 在 `crates/api/src/download_service/reconcile.rs` 的 `classify_reconciled_outcome` 给“端点可达且 hash 存在，但没有正面归属证据”单独返回未决结果；调用者跳过终态写入、outbox 和预算释放。若有可核对的创建回执则走任务 1 的比对。对于请求已发出但应答丢失的情形，同样要验证证据。
- [x] 更新 `transmission_rpc_below_16_reconciles_unknown_and_repeat_owned`，分别覆盖有效回执、应答丢失、发送前崩溃，以及来源明确的外来任务。运行两次恢复，断言未决记录不会重复创建事件。

### 3. P2　同一 hash 重新创建时给新任务写本次操作标签

- [x] 在 `crates/api/tests/plugin_core_slice_c_remediation/rollback_recovery.rs` 先创建 H、删除远端任务并保留历史 `Owned`，再提交 H。第二次返回新增成功后使订阅发生变化。断言接口返回 `409 subscription.changed`，第二次创建的任务已被移除，本次归属为 `Deleted`。
- [x] 修改 `crates/api/src/download_service/mod.rs` 的 `submit_prepared_to_client` 及 `outcome.rs` 的 `settle_submit_result`。把“创建时写入的本次 operation 标签”和“查重时可验证的历史标签”分别传入适配器。远端新建成功时，用实际写入的标签生成归属和 `DeliveryRollbackContext`。已证实复用原任务时才采用历史标签。
- [x] 在有标签客户端和 RPC 15 桩上分别测试。正常重新创建时应返回 `already_owned: false`，可从本次 operation 找到新建证据；在原任务仍存在的对照中保持原归属。

### 4. P1　按 Transmission RPC 版本处理新任务标签

- [x] 在 `crates/downloader/tests/transmission.rs` 建 RPC 16 桩，`torrent-add` 忽略 `labels`，`torrent-set` 支持修改标签。通过 `submit_verified` 添加后，断言 `query_task_status(hash, operation_tag).owned_by_tag` 为真。当前实现返回新增成功，但查询不到标签。
- [x] 在 `crates/downloader/src/transmission.rs` 保留 `session-get` 返回的 RPC 版本。版本 16 在取得 `torrent-added` 的实例身份后对该实例写入并复核标签，再报告带归属的成功。补写失败时保留未决状态和创建证据以供恢复。版本 17 及以上可在添加时设置标签。
- [x] 覆盖 RPC 15、16、17，增加 RPC 16 返回 `torrent-duplicate` 的场景，断言已有外部任务的标签集合不变。协议依据见 [Transmission RPC 变更表](https://github.com/transmission/transmission/blob/4.0.6/docs/rpc-spec.md#5-protocol-versions)。

### 5. P1　阻止 Transmission 在新会话重发旧数字 ID 的删除请求

- [x] 在 `crates/downloader/tests/transmission.rs` 让会话 A 的 H 使用 ID 7。删除前切换到会话 B，令另一个 hash 使用 ID 7。第一次删除收到携带新 token 的 409。检查 B 上的具体任务仍在，补偿结果没有确认删除。
- [x] 修改 `crates/downloader/src/transmission_boost.rs` 的 `tr_delete_task_instance` 以及 `transmission.rs` 的发送逻辑。让查询结果和创建回执带上当次使用的会话证据；删除请求固定使用经核实的 token。会话不匹配或收到新会话挑战时终止该次实例删除，将不确定结果交回服务。即使另一请求刚更新共享客户端的 token，同样检查当次证据。
- [x] 对照同一会话、同一实例的正常删除，保留 `delete-local-data=false`。Transmission 明确说明数字 ID 只在一次会话内有效。见 [Transmission 2.94 接口说明](https://github.com/transmission/transmission/blob/2.94/libtransmission/transmission.h#L1153-L1159)。

### 6. P1　把有标签 Transmission 的删除绑定到已校验的实例

- [x] 扩展 `crates/api/tests/plugin_core_slice_c_remediation/rollback_recovery/round8.rs`。让查询先返回带正确标签的 H/ID 1，查询返回之后、删除执行之前，移除 ID 1 并创建同 hash 的外部 ID 2。断言 ID 2 仍在远端队列。
- [x] 修改 `crates/api/src/download_service/rollback.rs` 的 `verify_ownership_before_delete` 和 `attempt_remote_delete`。验证标签成功且适配器具备实例删除能力时，传递查询得到的实例和会话证据，调用任务 5 的条件删除路径。实例已消失时只结算原操作。
- [x] 保留有标签且未替换的成功补偿对照，并检查归属结算针对本次 operation，外部任务标签和文件均保持原值。

### 7. P2　Boost 进入 `Submitting` 时持久化实际端点

- [x] 在 `round8.rs` 用环境变量默认下载器对应的空 UUID 建立 Boost 操作，由实际客户端提供端点 A，仅执行到 `Submitting`。模拟重启后连接空的 B。断言 A 的指纹已入库，B 的查询结果不会让操作进入 `Failed` 或释放 reservation。切回 A 后再核实结果。
- [x] 修改 `crates/api/src/download_service/mod.rs` 的 `prepare_boost_reservation`，将已有的 `resolved_endpoint` 加入 `crates/store/src/download_operations/types.rs` 的 `CommitBoostFinalInput`。在 `crates/store/src/download_operations/boost.rs` 当前进入 `submitting` 的同一事务内写入端点。
- [x] 同时覆盖有数据库配置行的下载器和默认下载器，检查操作、reservation、outbox 三种可观察状态。事务完成后再调用远端。

## 媒体采集

### 8. P1　用部署镜像的 FFprobe 采集远程 AAC 片头

- [x] 用 `Dockerfile` 对应的 Bookworm FFprobe 在回环 Range 服务读取一段已知可解码的 48 kHz AAC/Matroska，窗口从 0 开始。当前 `apply_ffprobe_input_known_stream` 新增的 `-reconnect_max_retries`、`-reconnect_delay_total_max` 在实际编译的 FFprobe 5.1.9 上均以退出码 1 和 `Option not found` 结束。
- [x] 修改 `crates/marker/src/target.rs` 的已知音轨 FFprobe 参数，使用部署版本支持的选项；保留外层 `output_with_input_until` 的有限截止时间。通过 `crates/marker/tests/capture_diagnostics.rs` 的实际采集入口覆盖远程起始窗口、UA 与代理配置。
- [x] 分别在 5.1.9 和开发机版本运行同一测试，断言产生非空指纹、样本数与本地对照一致，并覆盖主动取消。部署版本来源见 [Debian Bookworm 软件包](https://packages.debian.org/bookworm/ffmpeg)。

### 9. P2　给远程 AAC 窗口留足末尾取包余量

- [x] 在 `crates/marker/tests/capture_quantized/remote_laced.rs` 复用 24 秒 48 kHz 夹具。最近舍入的 `[1013,9963)` 毫秒窗口，本地 143200 个样本、远程 143195；向下取整的 `[1013,9280)` 本地 132272、远程 132266。两种远程结果的 `complete_pcm` 均为假。
- [x] 将 `crates/marker/src/fingerprint/quantized.rs` 的两帧 AAC 加时钟精度余量提到本地与远程共用的位置，把带余量的取包终点传给 `matroska_remote.rs` 的 `BlockCollector`。最终解码按原 `SampleWindow` 裁剪，真正的 EOF 由实际样本数决定。
- [x] 对每个窗口执行下面的公开结果断言，同时复跑实际文件尾和已有带缺口、重叠的反例。

```rust
assert_eq!(remote.metrics.sample_count, local.metrics.sample_count);
assert_eq!(remote.metrics.pcm_sha256, local.metrics.pcm_sha256);
assert!(marker::boundary::evidence::complete_pcm(&remote));
```

### 10. P2　允许 Info、Tracks 位于初始读取范围以外

- [x] 在无 SeekHead 的同一媒体的 Info 前加入 96 KiB 合法 Void。在 `remote_laced.rs` 中采集 `[2000,14000)`；本地得到 192000 个样本，远程目前报 `Matroska Info element not found`。再测填充位于 Info 和 Tracks 之间。
- [x] 修改 `crates/marker/src/fingerprint/quantized/matroska_remote.rs` 的 `load_headers` 及顶层遍历。在 `resolve_element` 报缺失之前，从 `next_top_level_offset` 按头中记录的长度跳转；记录遇到的 Info、Tracks、SeekHead、Cluster 的实际位置，发现所需元数据后复用现有有界读取。
- [x] 验收本地与远程的样本数、PCM 摘要一致。用现有 Range 日志确认跳过填充正文；超大元数据、截断和未知长度仍在扫描预算内结束。

### 11. P2　继续读取 Tags 或 Cues 之后的 Cluster

- [x] 在 `crates/marker/tests/capture_quantized/container.rs` 把 24 秒夹具分成两个 Cluster，在约 9 秒的位置插入合法 Tags。在 `[2000,14000)` 的实测中，本地为 192000 个样本，远程在 112726 个样本处返回。增加相同位置的 Cues 对照。
- [x] 修改 `matroska_remote.rs` 的 `extract_remote_window`。遇到已知长度的顶层 Tags/Cues 时按长度跳过并处理后续 Cluster。停止条件使用覆盖取包窗口、Segment 结束、真实 EOF 及既有资源限额。
- [x] 在 `remote_laced.rs` 断言两个 Cluster 均对窗口有贡献，本地和远程 PCM 摘要与样本数一致。文件真实结束于第一个 Cluster 的对照只报告实际覆盖。

## 队列与诊断

### 12. P2　空闲页面也能发现新任务，并能取消显式检测的待执行声纹

- [x] 在 `web/test/marker-standalone-control.test.mjs` 挂载 `FingerprintSettingsCard`，首次状态返回四项计数均为 0。另一页面发起检测，先进入显式 metadata，再进入 fingerprint。当前组件时钟前进 24 秒仍只读过一次状态，终止按钮始终禁用。
- [x] 修改 `web/components/fingerprint-settings-card.tsx`。页面可见时，空闲状态也定期刷新，活动时沿用 3 秒轮询。将终止按钮与四项计数解耦，使用户可以发出已有的幂等全局取消请求。`fingerprint_control.rs` 已能取消显式 metadata 的后续声纹交接。
- [x] 断言尽管四项计数全零，取消仍有可观察效果；当前 metadata 能继续且不再派发声纹。另测页面保持打开、其他入口创建和完成任务后计数自行更新，以及卸载后停止刷新。

### 13. P2　暂停或恢复已提交后，从设置接口确认实际状态

- [x] 在前端测试中让暂停调用先提交 `paused=true` 再返回 503，设置 GET 成功、统计 GET 暂时失败。当前页面仍显示“暂停声纹队列”。真实服务临时库故障注入时也观察到暂停 POST 返回 500，单独读取设置同时返回 200 和 `paused:true`。
- [x] 修改 `FingerprintSettingsCard.handleTogglePause`。回执失败后独立调用 `getFingerprintSettings()`，以同一请求顺序保护更新已确认的 `paused` 和按钮，同时提示队列统计读取失败。若设置也无法读取，显示状态待确认并提供重读入口。后端写入与状态组装分别在 `crates/api/src/http/fingerprint_settings.rs` 的 `update_paused`、`build_status_response`。
- [x] 测试暂停生效时显示“恢复声纹队列”、恢复生效时显示“暂停声纹队列”，以及写入本身失败时沿用服务端实际值。挂起较早的轮询后再返回旧响应，断言它不会覆盖本次确认。

### 14. P2　季诊断保留成功和部分成功的显式单集检测

- [x] 在 `crates/api/tests/marker_standalone_control.rs` 通过单集检测入口处理无媒体流缓存的文件，让产生的显式 `media_probe` 走到 `succeeded`。读取季标记接口时检查 `job.id`、`job.status`。增加较早的失败任务，覆盖当前查询回退到旧失败记录的场景。
- [x] 修改 `crates/store/src/probe_tasks/fingerprint_control.rs` 的 `active_or_latest_marker_job_for_season`，将同时设置 `force_fingerprint`、`overwrite_markers` 的显式任务纳入 `succeeded`、`partial` 终态的查询。沿用现有 Library、Media 和季的筛选条件，以及活动任务优先的排序。
- [x] 以部分成功的检测、普通后台 metadata、另一 Library 的任务作对照，确认重新打开面板仍展示该季正确的最近一次显式检测。通过 HTTP 结果断言，不绑定 SQL 文本。

## 回归与提交

按任务选择下列命令。把每个新增反例在 `c026e181` 和修复后的观察值记入对应提交说明。前端和 Rust 的完整验证在全部修复合入后各执行一次。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p downloader --test transmission -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p marker --test capture_quantized --test capture_diagnostics -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 marker_standalone_control -- --test-threads=4
python3 scripts/with-build-lock.py node --test web/test/marker-standalone-control.test.mjs
python3 scripts/with-build-lock.py pnpm --dir web typecheck
python3 scripts/with-build-lock.py pnpm --dir web test
python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast
```

本轮审查实际运行了 23 项 Rust 定向回归、19 项前端已有回归，均通过。额外媒体诊断对同一媒体执行了四组本地/远程对照。下载恢复和删除时序依据分支代码、适配器协议及现有测试夹具追踪，未对真实 Transmission 守护进程注入重启。
