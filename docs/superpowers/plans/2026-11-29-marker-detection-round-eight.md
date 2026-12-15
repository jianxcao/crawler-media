# 片头片尾检测分支第八轮审查修复方案

> 按 `superpowers:executing-plans` 逐项执行。受审提交为 `f330716f`，`origin/main` 合并基点为 `92eab65f`。

**目标**　防止下载补偿误删、对账写错终态，让远程 AAC 采集遵守超时和取消请求，支持首个 Cluster 较晚出现的文件，并让采样设置能在模式切换后保存。

**架构**　下载服务分别验证端点和任务身份，SQLite 保存归属及未决状态。远程媒体读取从取得许可起使用一个截止时刻，让正在等待网络的操作响应取消。Matroska 解析器按顶层元素定位 Cluster。React 表单负责生成服务端可接受的设置值。

**技术栈与契约**　Rust、SQLite、axum、ureq、FFmpeg、React。下载归属见 `docs/adr/0013-wasm-plugin-runtime.md` 第 17 行，采集证据见 `docs/design/marker-optimization.md` 第 35–45 行，取消行为见 `docs/api-contracts/probe-settings.md` 第 40 行。

**执行约束**　每项从公开入口增加失败测试，复现后修改实现，复跑相邻回归并独立提交。使用构建锁，普通 Rust 测试 `-j4`、`--test-threads=4`。网络夹具仅监听回环地址。保留生产默认的远程并发 1 和间隔 500 毫秒。

## 1. 给无标签下载器的回滚建立任务身份校验（P1）

**触发条件**　Transmission RPC 版本小于 16 时，适配器报告 `supports_labels() == false`。在同一端点上，本次新任务被移除、另一用户重新添加相同 info hash，随后订阅变化触发回滚。当前代码直接返回 `ConfirmedOwned`，按 hash 删除替换后的任务。

- [x] 在 `crates/api/tests/plugin_core_slice_c_remediation/rollback_recovery.rs` 使用已有“同端点任务被替换”的 HTTP 测试。增加无标签分支，其行为与旧版 Transmission 一致。在提交后回调中用同 hash 的另一任务替换原任务，再触发 `409 subscription.changed`。断言替换任务仍在，SQLite 没有写入 `Deleted`。增加 `crates/downloader/tests/transmission.rs` 的适配器对照。
- [x] 修改 `verify_ownership_before_delete` 和 `verify_uncertain_rollback_on_replay`（`crates/api/src/download_service/rollback.rs`）。若适配器能从创建结果和复查结果提供可比较的任务实例身份，则用它确认删除对象，并让删除操作绑定这个身份。若只能取得端点与 hash，将归属保留为 `Unproven` 并返回可重试结果。远端确实缺少该任务时可以确认缺失。
- [x] 覆盖即时回滚及恢复后重放。断言不确定时 `pending` 仍为空，从同一端点重新添加另一用户的任务也无法触发认领。保留有标签下载器在标签匹配时正常补偿的用例。网络查询与删除均在 writer 锁外执行。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 rollback -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p downloader --test transmission -- --test-threads=4
```

## 2. 按原始端点对账 `Unknown` 和 `Submitting` 下载（P2）

**复现**　通过 `/api/v1/downloaders/submit` 建立带 A 端点指纹的 `Unknown` 操作。让 A 出现带原 operation 标签的任务，默认客户端切到空的 B，再运行 `reconcile_pending`。A 的任务仍在，SQLite 却记录 `Failed/reconciled_not_found`。后台扫描只选择未决状态，切回 A 后这条记录也不会再由该扫描处理。

- [x] 在 `crates/api/tests/plugin_core_slice_c_remediation/rollback_recovery.rs` 复用 `SwitchingRouterDownloader`。断言操作保存了 A 的指纹，切 B 对账后仍是 `Unknown`，恢复 A 并再次对账后才是 `Submitted`。给 `Submitting` 的启动恢复增加同样的端点切换用例。
- [x] 在 `crates/api/src/download_service/reconcile.rs` 的 `reconcile_operation_record` 取得具体客户端后、首次查询 hash 前复核端点。与 `crates/api/src/download_service/rollback.rs` 共用端点匹配逻辑。已知原端点但当前端点不同或无法确认时保留未决状态，允许下一轮重新核实。
- [x] 让 B 分别返回不存在、同 hash 外来任务两种结果，断言都不会产生属于 A 的终态事件、归属变更或刷流预算释放。用真正的 A 返回不存在作对照，此时才可按原规则终结。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 unknown_on_changed_endpoint -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_3 plugin_core_slice_c_r7 -- --test-threads=4
```

## 3. 把首次 STRM 重定向解析计入采集截止时间（P2）

**复现**　使用公开 `capture_from_source`，传入有效 AAC 源信息、非零窗口及 150 毫秒期限。在冷缓存下，回环服务接受 `Range: bytes=0-0` 后延迟 850 毫秒响应。返回类型为 `Timeout`，但 `capture_process_ms` 达到 853 毫秒。`RemoteHttpClient::new` 先调用使用固定 10 秒超时的解析器。

- [x] 在 `crates/marker/tests/capture_diagnostics.rs` 的独立进程夹具中增加冷缓存情形。让服务端报告已经收到首个请求，并通过通道控制响应时间。断言调用在服务端放行之前就能以 `Timeout` 返回。覆盖预解析命中缓存和上游返回 `Cache-Control: no-store` 的对照。
- [x] 在 `crates/marker/src/fingerprint/quantized/remote_http.rs` 创建客户端时带入采集截止时刻与 `WorkControl`。在 `crates/marker/src/redirect.rs` 的缓存未命中路径中，给本次 HTTP 请求施加“剩余预算与原解析上限的较小值”。预算耗尽时向上返回 `Timeout`，避免在同一作业中再次请求源地址。
- [x] 核对本地耗时包含预解析和后续 Range 请求，闸门排队时间仍单列。重定向缓存继续遵循上游 TTL。确认已有普通重定向调用和跨阶段截止时间测试均通过。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p marker --test capture_diagnostics --test redirect_cache -- --test-threads=4
```

## 4. 在 HTTP Range 请求阻塞时及时取消采集（P2）

**复现**　先让 `bytes=0-0` 预解析成功，再在媒体头 Range 请求已到达服务端时调用 `WorkControl::cancel()`。本次期限为 5 秒，服务端等待 850 毫秒才返回。调用在取消后约 854 毫秒才退出，期间持续持有远程读取许可。

- [x] 在 `crates/marker/tests/capture_diagnostics.rs` 给响应头和响应体分别设置可控阻塞点。在收到请求或首块数据后触发取消，让第二项使用同一远程读取许可的工作排队。验收顺序为取消返回、下一项获准、测试服务端放行。使用独立进程或通道保护测试的清理路径。
- [x] 修改 `crates/marker/src/fingerprint/quantized/remote_http.rs` 的请求和流读取，令取消可唤醒正在等待响应头或正文的 I/O。把同一控制信号传至预解析、头部短 Range 和 Cluster 流。消费端在传输结束并清理后释放许可。若使用可取消的异步 HTTP，请复用仓库依赖并在现有同步采集边界接入。
- [x] 检查 `crates/marker/src/fingerprint/quantized/ebml.rs` 的 `read_exact` 对取消的传播。即使取消发生在多字节头中间，也必须结束读取。对照断言调用者主动取消得到 `Cancelled`，单纯超时得到 `Timeout`，正常服务器即使分多次返回数据也能完成采集。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p marker --test capture_diagnostics --test media_read -- --test-threads=4
```

## 5. 跳过合法填充以定位首个 Matroska Cluster（P2）

**复现**　在原有 44.1 kHz AAC 夹具的 Tracks 后、首个 Cluster 前写入一个 64 KiB EBML `Void` 元素，保留原音轨、原始 Block 和时间戳，文件无 Cues。本地采集 `[2000, 14000)` 毫秒得到 192000 个样本并通过完整窗口检查。相同文件走 HTTP Range 则返回 `Matroska Cluster start offset not found`。

- [x] 在 `crates/marker/tests/capture_quantized/remote_laced.rs` 增加带上述填充的合法 MKV。通过公开 `capture_window` 比较本地和远程结果，断言样本数、PCM 摘要与完整窗口判定相同。沿用 `crates/marker/tests/capture_quantized/container.rs` 的 lacing 夹具。
- [x] 在 `crates/marker/src/fingerprint/quantized/matroska_remote.rs` 的 `scan_initial_segment_head` 和 `load_headers` 中保存下一个顶层元素的绝对偏移。64 KiB 首读耗尽、索引缺失时，读取下一个元素头，按已验证的长度跳过 `Void` 或附件；记录第一个 Cluster 的实际偏移后进入原提取路径。对未知长度、溢出和截断给出明确诊断。
- [x] 使用大于首读窗口的填充做性能对照，记录 HTTP 请求范围，检查定位过程跳过填充正文。保留元数据、包数、远程扫描和总时限的上界。复跑带 Cues 的大文件片尾与无填充的小文件用例。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p marker --test capture_quantized --test real_stream_regressions -- --test-threads=4
```

## 6. 切回自适应模式时处理无效的固定时长草稿（P2）

**复现**　固定整窗模式输入 29 秒后切换 `adaptive`。输入框隐藏，保存键启用，组件仍发送 `{fingerprint_sampling_mode:"adaptive", fingerprint_duration_secs:29}`。后端对所有模式校验可选时长，返回 `400 scrape.invalid`。

- [x] 在 `web/test/marker-standalone-control.test.mjs` 的 `ScrapeSettingsSection` 用例加入这个操作顺序。模拟保存端遵循真实 API 的整数及范围校验。分别覆盖尚无已保存时长，以及已有合法值 90 秒的情形。
- [x] 修改 `web/components/scrape-settings-section.tsx` 的模式切换与保存。离开固定模式时若草稿值无效，恢复 `config.setting.fingerprint_duration_secs` 或 `null`；合法的自定义值可继续保留。让“已保存自定义时长”提示反映真实已保存值。
- [x] 断言切换后第一次保存成功，重新打开页面显示所选模式，回到固定模式显示可编辑的合法值。分别以 29、3601 和 90.5 验证恢复行为。合法的 90 秒和清空时长仍按现有语义保存。

```sh
python3 scripts/with-build-lock.py node --test --test-name-pattern=ScrapeSettingsSection web/test/marker-standalone-control.test.mjs
python3 scripts/with-build-lock.py pnpm --dir web typecheck
```

## 7. 为量化 AAC 内部窗口取得完整的末尾访问单元（P2）

**复现**　仓库既有的 `variable_laced_aac48_floor_and_nearest_preserve_payload_pcm_and_bounds` 在正常套件和单独运行时均失败。12 秒的 48 kHz AAC 文件采集 `[1013, 10027)` 毫秒时，预期 144224 个 16 kHz 样本，实际得到 144219 个。在诊断对照中，仅把传给 FFprobe 的取包终点从 10.027 改为 10.077 秒，保留原请求窗口、解码和原断言，测试通过。

- [x] 先运行下列第一个命令确认失败。保留 `crates/marker/tests/capture_quantized/aac48.rs` 的精确样本数、起点区间和 PCM 检查。补一例窗口真正抵达文件尾的对照，验证实际媒体不足时只报告已有样本。
- [x] 在 `crates/marker/src/fingerprint/quantized.rs` 构建直接 FFprobe 的 `-read_intervals` 时，按 AAC 访问单元长度和源时钟精度给结尾留出有界余量，取得跨越请求右边界所需的源包。请求的 `SampleWindow`、持久采样预算和 proof 容量仍按原约定处理。
- [x] 让 `crates/marker/src/fingerprint/quantized/pcm.rs` 继续从实测可用样本裁到原请求长度；只有证据覆盖完整窗口才返回对应样本数。复跑 44.1/48 kHz、真实 EOF、缺口与截断对照。验收包括原始失败用例以及整组 `capture_quantized` 全绿。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p marker --test capture_quantized variable_laced_aac48_floor_and_nearest_preserve_payload_pcm_and_bounds -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p marker --test capture_quantized -- --test-threads=4
```

## 完成条件

- [x] 每项先确认新行为测试在 `f330716f` 失败，再提交对应实现及回归测试。下载测试检查具体远端任务与 SQLite 终态；采集测试检查公开结果、许可释放和实际请求；表单测试检查提交负载和保存后的状态。
- [x] 各项定向验证通过后运行前端全量测试，再独占构建槽运行一次 Rust workspace 套件。

```sh
python3 scripts/with-build-lock.py pnpm --dir web test
python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast
```
