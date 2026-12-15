# 片头片尾检测分支第七轮审查修复方案

> 实施时使用 `superpowers:executing-plans` 逐项完成复选框。审查基点为 `92eab65f`，受审提交为 `fad89af4`。

**目标**　让下载补偿只作用于原任务，让管理员看到已落盘的章节与实际生效的采样设置。让远程采集保留源音频时间轴并遵守单次时限，让按文件取消和重试产生符合回执的结果。

**架构**　下载服务负责固定远端任务身份，SQLite 保存能重复使用的归属判定。React 从标记诊断 API 核实实际结果。采集管道在开始时确定统一截止时刻，各阶段消费剩余预算。

**技术栈**　Rust、axum、SQLite、FFmpeg、React、TypeScript。行为契约见 `docs/adr/0013-wasm-plugin-runtime.md`、`docs/api-contracts/self.md` 和 `docs/design/marker-optimization.md`。

**执行约定**　每项先在公开入口运行失败测试，再修改实现、复跑同组用例并独立提交。Rust 测试通过 `scripts/with-build-lock.py` 执行，普通任务 `-j4`、`--test-threads=4`。远程媒体夹具使用本机回环服务。

## 1. 将下载回滚绑定到实际接收任务的客户端（P1）

**复现。** 下载器 A 接收 HTTP 种子；下载器 B 已有另一位用户提交的相同 info hash。提交后订阅发生变化，同时默认路由切到 B。`/downloaders/submit` 返回 `409 subscription.changed`，A 上的原任务仍在，B 上的任务被删除，`delete_files=false`。

- [x] 在 `crates/api/tests/plugin_core_slice_c_remediation/rollback_recovery.rs` 增加双下载器测试。用实现 `snapshot_client` 的路由替身返回 A，在 A 接收任务后切换为 B。向 B 预置同 hash、不同 ownership tag 的任务。沿用已有在投递后修改订阅季号的夹具。通过 `query_task_status` 检查两个实例的任务和 SQLite 归属。

```rust
assert_eq!(status, StatusCode::CONFLICT);
assert!(b.query_task_status(&hash, "other-user").unwrap().owned_by_tag);
// 已保留原连接并成功补偿时，才能确认原任务消失。
assert!(!a.inner.query_task_status(&hash, &op.ownership_tag).unwrap().exists);
assert_eq!(ownership_for_op(&store, &op).ownership_state, store::DownloadOwnershipState::Deleted);
```

- [x] 在 `crates/api/src/download_service/mod.rs` 从实际调用 `submit_verified` 的客户端保留本次投递凭据，包括当前进程内的具体连接、operation、hash 和 ownership tag。让 `/downloaders/submit` 与 `/search/admit` 的提交后补偿都能取得该凭据。涉及 `crates/api/src/http/downloaders/submission.rs`、`crates/api/src/http/downloaders/submission_idempotency.rs` 和 `crates/api/src/admit.rs`。
- [x] 修改 `crates/api/src/download_service/rollback.rs`。优先在原连接上核实身份并删除；重启后重放需要重建连接时，先核对实际端点与持久化的原端点身份。在支持标签的实例上，删除前也要确认任务仍属该 operation。端点或归属无法核实时保留可恢复状态。保持下载器调用在数据库锁外。
- [x] 验收两个实例同 hash、提交后端点更换、同端点原标签仍匹配，以及同端点任务被替换四种情形。对无法联系原端点的分支，断言 B 任务完好、原 operation 可重试、SQLite 没有提前记录 `Deleted`。两个 HTTP 入口共用一次修复。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 rollback -- --test-threads=4
```

## 2. 已判定 Foreign 或 Broken 的下载在后续重放中继续拒绝（P2）

**复现。** 触发补偿时让删除和状态查询暂时失败，待远端恢复后让同 hash 任务报告属于其他人。同一个幂等键首次重放返回 `400 downloader.add_failed`，SQLite 已记 `Foreign`，pending 为 0。再次重放返回 `200` 并新增一条 pending。

- [x] 在 `crates/api/tests/plugin_core_slice_c_remediation/rollback_recovery.rs` 的 `FailKeepingTask` 夹具中，恢复原订阅后调用 `inject_foreign_hash`。用相同请求体和幂等键重放两次，逐次检查响应与 pending。给 `crates/api/tests/plugin_core_slice_c_r2/rollback_recovery.rs` 的搜索接收入口增加对照。另用带原 tag 且 `broken=true` 的响应覆盖已损坏任务。

```rust
assert_eq!(first_status, StatusCode::BAD_REQUEST);
assert_eq!(second_status, first_status);
assert_eq!(second_body["error"]["code"], first_body["error"]["code"]);
assert!(store.load_pending(sub_id).unwrap().is_empty());
```

- [x] 在 `crates/api/src/download_service/rollback.rs` 的 `resolve_replay_rollback_state` 中，把持久化的 `Foreign`、`Broken` 分别映射到相应的 `Rejected`。与 `verify_uncertain_rollback_on_replay` 共用拒绝原因。`Owned` 才能沿用原成功提交，`Deleted` 继续走重新提交分支；`Unproven` 继续向原下载器核实。
- [x] 覆盖两种来源：删除失败后立即查明归属，以及稍后在重放时才查明归属。两种情形都不得恢复 pending。复跑原有 `Owned` 重放和 `Deleted` 后再次投递用例。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 rollback -- --test-threads=4
```

## 3. 整季云同步部分成功后刷新已写入的标记（P2）

**复现。** 同步一季两集时，E01 的 `10000..40000ms` 已落盘，E02 的 TheIntroDB 请求返回 503。面板只显示提交失败。组件复现中，诊断只在挂载时读取一次，章节刷新回调为零。后端已有 `explicit_cloud_sync_reports_upstream_failure` 覆盖这一写入顺序。

- [x] 在 `web/test/marker-standalone-control.test.mjs` 挂载 `MarkerControlPanel`。让第一次 GET 返回 E01 无标记，批量 POST 先改变模拟服务端的 E01，再以 503 结束。断言错误仍可见，E01 的新边界已展示，当前播放文件的 `onChanged` 调用一次。
- [x] 修改 `web/components/library-item/marker-control-panel.tsx` 的 `runDetect`。对可能逐集提交的云同步失败，在当前 scope 内回读诊断并通知父组件重读章节。将操作错误与诊断回读结果分别显示，或在有效回读后恢复原错误。回读失败时保留能够重试的入口。
- [x] 在等待 POST 或诊断期间切换季、卸载组件，断言新页面不接收旧回调。再验证普通声纹入队失败仍保留原错误，成功云同步只触发一次刷新。

```js
assert.equal(changedCount, 1);
assert.match(collectText(renderer.toJSON()), /503/);
```

```sh
python3 scripts/with-build-lock.py node --test --test-name-pattern=MarkerControlPanel web/test/marker-standalone-control.test.mjs
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 explicit_cloud_sync_reports_upstream_failure -- --test-threads=4
```

## 4. 在采样设置中标明自定义时长的适用模式（P2）

**复现。** 在“跟随默认”下，管理员按 STRM 提示输入并保存 90 秒，前端发送 `{fingerprint_sampling_mode:null, fingerprint_duration_secs:90}`。后端默认走 adaptive，该模式的全窗基准固定为 180 秒；已有模板还可能选取其他长度的验证窗。

- [x] 在 `web/test/marker-standalone-control.test.mjs` 的刮削设置组件用例中覆盖 `null`、`adaptive`、`full_window` 三种模式。前两种应说明 180 秒全窗基准和窗口可能变化。切到 `full_window` 后应能输入 90 秒并保存。切回后不再提示输入时长可以限制 adaptive 的流量。
- [x] 在 `web/components/scrape-settings-section.tsx` 按表单实际模式渲染时长输入、校验及 STRM 建议。仅在 `full_window` 使用数值输入；模式切换可保留上次自定义值供再次选择。现有只保存过时长的用户应能看清当前使用的模式，以及怎样启用该时长。
- [x] 用 `crates/api/tests/management/scrape_settings.rs` 和 `crates/api/tests/adaptive_fingerprint_season/cost_history.rs` 核对设置值与实际窗口；对冷启动的足够长剧集，默认 adaptive 的初窗为 180 秒，显式固定模式且配置 90 秒时为 90 秒。帮助文案与实际策略一致。

```sh
python3 scripts/with-build-lock.py node --test web/test/marker-standalone-control.test.mjs
python3 scripts/with-build-lock.py cargo test -j4 -p api --test adaptive_fingerprint_season cost_history:: -- --test-threads=4
```

## 5. 用原始 Matroska Block 验证远程 AAC 窗口（P2）

**复现。** 同一份 24 秒、44.1 kHz 的 AAC-LC 文件，每个 Matroska Block 交替容纳 3、5、8 个音频包。分别通过本地路径与回环 HTTP Range 采集 `[2000, 14000)` 毫秒，两次都返回 192000 个 PCM 样本，但摘要不同。在向下取整的时间戳夹具中，本地起点范围为 `[1999436, 2000453]` 微秒，远程为 `[1999909, 1999971]` 微秒。后者排除了请求起点，完整窗口校验失败。

- [x] 在 `crates/marker/tests/capture_quantized.rs` 复用 `crates/marker/tests/capture_quantized/container.rs` 的真实 Xiph lacing 夹具，以及 `crates/marker/tests/real_stream_regressions.rs` 的 Range 服务。先覆盖 44.1 kHz、向下取整和就近取整两种时间戳。通过公开 `capture_window` 比较 PCM 摘要、样本数、起点范围能否证明请求边界，以及 `complete_pcm` 的结果。保留 48 kHz 对照。
- [x] 修改 `crates/marker/src/fingerprint/quantized.rs` 的远程非零起点路径。通过源容器索引定位并有界读取覆盖预卷和窗口的原始 Cluster 数据，让同一次源读取同时提供原始 Block 位置、PTS、包有效载荷和解码所需信息。若在本地重组可解析的容器，必须保留原 Block 的分组与时间戳，并能把本地位置映射回原位置。
- [x] 在 `crates/marker/src/fingerprint/quantized/ledger.rs` 按原 Block 的首包约束相位，同一 lace 内的后续包按 native sample count 推进。用已有缺口、重叠和截断夹具验证拒绝路径。原位置无法证明时返回明确的诊断。
- [x] 复跑有 Cues 索引的大文件片尾用例，同时断言 Range 读取字节数和 PCM。保留已有证据容量上限，在这一次源采集取得的字节上完成解码。设计依据见 `docs/design/marker-optimization.md` 第 37–45 行。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p marker --test capture_quantized -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p marker --test real_stream_regressions remote_strm_v4_outro -- --test-threads=4
```

## 6. 让远程切片、本地探测与解码共享截止时间（P2）

**复现。** 通过公开采集入口设置 `process_deadline_ms=650`，令切片与本地探测子进程分别工作 350 和 366 毫秒。两者都正常退出，接口在 828 毫秒后才返回 `Decode: audio inventory changed`。慢切片把第二阶段可用时间耗尽时，读取许可和声纹 worker 仍会继续被占用。

- [x] 在 `crates/marker/tests/capture_diagnostics.rs` 增加独立进程夹具，通过当前公开采集入口运行可控的切片和探测程序。让第二阶段需要的时间超过第一阶段之后的余额，并在其正常完成时写入哨兵。期望接口返回 `CaptureFailureKind::Timeout`，第二阶段尚未正常完成，后续作业可取得许可。让子进程独享测试环境中的命令路径。若加入严格墙钟断言，按 `.config/nextest.toml` 的既有约定隔离测试。
- [x] 在 `crates/marker/src/fingerprint/quantized.rs` 取得读取许可时确定绝对截止时刻。调用每个子进程前求剩余时长，余额为零时立即返回 `Timeout`。在处理探测输出、启动 PCM 解码的边界复查。`crates/marker/src/fingerprint/bounded_output.rs` 应按余额终止子进程、回收管道和子进程后再释放许可。
- [x] 增加三项对照：单阶段超时、总用时在预算内、调用方主动取消。分别断言 `Timeout`、有效采集、`Cancelled`。闸门排队时长仍单独计量。若任务 5 改变子进程数量，使用实际剩余阶段复验同一个总预算。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p marker --test capture_diagnostics -- --test-threads=4
```

## 7. 限定取消范围，保留混合批次中其他 Library 的工作（P2）

**复现。** 两个 Library 各有一个文件指向同一部剧。调用条目 `/probe` 后，两个文件进入同一个 `marker_refresh`。在 A 库取消时传入 `library_id`、`media_id`、`season`、A 的 `file_id` 和 `include_running:true`。接口返回 `cancelled_units=2`，SQLite 中 A、B 两个单元都变为 `cancelled`。已有跨库测试把两个文件加入了不同任务。

- [x] 在 `crates/api/tests/marker_standalone_control/review_round2.rs` 使用 `seed_two_libraries_shared_tv`，通过条目 `/probe` 建立共同的任务，确认两个文件的 job ID 相同。发出上述取消请求，断言计数为 1、A 已取消、B 仍有执行资格。启动 worker，核对 B 的实际执行或采集结果，并覆盖重复取消计数为零。
- [x] 修改 `crates/store/src/probe_tasks/fingerprint_control.rs`。初选已按请求范围匹配单元，后续 `reconcile_fingerprint_cancelled_job` 应按同一范围处理遗留工作。只在整个批次都属于取消目标或管理员选择全局取消时，才允许按 job ID 取消剩余单元。保留运行中元数据写回和批次计数的一致性。
- [x] 如果整季分析需要完整批次，先持久保存范围外单元的后续执行义务，再结束原批次。`crates/api/src/probe_manager/fingerprint_control.rs` 只向本次已取消文件发送中断信号。覆盖另一库单元已运行、同库按文件选择、以及明确取消整批三种情形。接口范围见 `docs/api-contracts/probe-settings.md` 第 40 行。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 library_scoped_cancel -- --test-threads=4
```

## 8. 避免复用已经取消声纹交接的元数据任务（P2）

**复现。** 向无缓存的单集提交 `recapture`，等它进入 `metadata/running` 后取消声纹并立即用相同参数重试。第二次请求得到 `200 already_running:true` 和原 job ID。放行元数据后，原任务终态为 `cancelled`，该文件没有进行声纹采集。

- [x] 在 `crates/api/tests/marker_standalone_control/review_round2/episode_admission/handoff_cancel.rs` 复用阻塞元数据的夹具，按上述顺序发出三个请求。选用现有 `409 markers.conflict` 表达元数据收尾期间无法创建新任务。断言元数据落库，原请求没有派生声纹。在旧任务结束后再次提交，断言新任务有独立 ID 并实际采集。
- [x] 在 `crates/store/src/probe_tasks.rs` 为持久单元提供“还能满足显式声纹请求”的判定，复用 Store 已有的交接取消标记。修改 `crates/api/src/probe_manager/fingerprint_control.rs` 的 `persist_single_episode_marker_job`，在现有 Library 写事务内按单元、阶段和取消意图做去重。普通活跃的同文件检测仍可复用。
- [x] 保留 `crates/store/src/probe_tasks/connection.rs` 对元数据完成与声纹交接的原子判断。覆盖第一次取消早于交接、晚于交接、普通运行中重复提交、旧任务结束后重试四种顺序。分别核对 HTTP 回执、返回的 job ID 和实际采集次数。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 episode_admission -- --test-threads=4
```

## 合并前验收

- [x] 先处理任务 1 与 2，覆盖误删和错误认领。任务 7 与 8 共用取消夹具，但分别验证取消作用域与再次准入。任务 5 与 6 合并验证一次远程采集的源时钟、读取字节数及整个采集过程的耗时。
- [x] 完成每节定向测试后运行前端类型检查与测试，再按仓库资源约定独占运行一次 Rust 全量套件。记录测试命令、通过数及仍失败的用例。

```sh
python3 scripts/with-build-lock.py pnpm --dir web typecheck
python3 scripts/with-build-lock.py pnpm --dir web test
python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast
```
