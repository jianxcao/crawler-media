# 片头片尾检测第五轮审查修复方案

> 执行时可使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans` 逐项实施。每个复选框对应一个可验证步骤。

**目标**　保护重新识别后的标记，保证暂停、限流和任务终态可观察，并让声纹窗口规划消费真实的近期采集历史。

**架构**　Library 写事务负责校验目标，Store 读接口负责选取任务与尝试记录。API 使用同一个可注入时钟处理云端冷却。前端分别跟踪管理员的操作回执、后台查询和当前展示的文件。

**技术栈**　Rust、axum、rusqlite、Tokio、React、TypeScript、Node 测试运行器。

**依据**　审查范围为 `92eab65f..25ca609d`。接口语义见 `docs/api-contracts/self.md` 的章节与标记端点，以及 `docs/api-contracts/probe-settings.md`。采集成本语义见 `docs/design/marker-optimization.md` 和 `docs/testing/marker-accuracy-runbook.md`。

## 执行约束

- 先在公开入口得到失败断言，再修复。单项定向测试通过后，在当前分支按任务提交实现及回归用例。
- 文件观察放在 `fs_work`，获取 Library writer 后只读登记事实并执行写入。测试使用临时 Library 和本机 HTTP 桩。
- 下列命令均在仓库根目录运行。远程读取沿用默认并发 1、间隔 500ms。八项合入后集中执行末尾的全量验收。

## 1. 人工删除必须复查请求中的 Media 归属

**文件**　`crates/api/src/http/marker_control/manual.rs`、`crates/store/src/library/markers.rs`、`crates/store/src/library/markers/connection.rs`。回归放在 `crates/api/tests/marker_standalone_control/manual_async_obs.rs`。

- [x] 新增 `manual_delete_preserves_reidentified_file_marker`。用 `seed_strm_episode` 创建 A 的 S01E01 和同类型 Media B。用 `replace_with_fifo`、`spawn_fifo_writer_once` 挂起对 A 的 HTTP DELETE。读端进入 FIFO 后调用 `Store::reassign_files` 将文件移至 B，保留版本及集号。将 FIFO 路径替换成内容相同的普通 STRM，通过 B 的 HTTP PUT 写入 `20000..50000`、`locked=true`。释放旧 FIFO 后读取 DELETE 响应和 B 的标记。
- [x] 运行下方命令。审查复现得到 `200 {"ok":true,"data":{"deleted":true}}`，随后 `get_file_marker` 返回 `None`。固定以下断言，另保留已有同归属的正常删除用例。

```rust
assert_eq!(status, StatusCode::CONFLICT);
assert_eq!(body["error"]["code"], "chapters.source_changed");
let kept = store.get_file_marker(fid, UnitKey::new(1, 1)).unwrap().unwrap();
assert_eq!((kept.intro_start_ms, kept.intro_end_ms, kept.locked),
           (Some(20_000), Some(50_000), true));
```

- [x] 将读阶段获得的 `domain::FileCoverage` 带到 `delete_file_marker_checked`。把现有 `ensure_expected_marker_binding` 中与 `StoredFileMarker` 无关的归属校验拆给 PUT、直接云同步和 DELETE 共用。DELETE 从 `expected.file.file_id` 取目标，在同一事务内比较当前 `library_id`、`media_id`、`FileVersion` 和单元，继续验证在位、发布及写入许可。归属变化先返回 `marker_source_changed`，成功才删除并更新章节截图任务。保留多单元文件已有的 `422` 语义。
- [x] 复跑新增测试及同模块的源变更、资源忙、正常删除对照。验收后提交这一项。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 manual_async_obs:: -- --test-threads=4
```

## 2. 队列暂停成功后丢弃更早的状态查询

**文件**　`web/components/fingerprint-settings-card.tsx`、`web/test/marker-standalone-control.test.mjs`。现有完整设置 PUT 会同时持久化 `workers` 和 `paused`。

- [x] 在 `FingerprintSettingsCard` 组件用例里用 `deferred()` 挂起一次轮询。先点击“暂停声纹队列”，收到 `paused:true` 后再让旧 GET 返回 `paused:false`。将并发改成 2、点击“保存声纹设置”。修复前可观察到按钮恢复为“暂停声纹队列”，并发送 `{workers:2, paused:false}`。
- [x] 将以下断言加入用例，再覆盖相反方向的恢复操作。

```js
await act(async () => oldPoll.resolve({ ...initialStatus, paused: false }));
assert.match(collectText(renderer.toJSON()), /恢复声纹队列/);
// 在既有组件夹具中编辑并发、点击保存后检查发出的完整设置。
assert.deepEqual(calls.find(([name]) => name === "saveSettings"),
                 ["saveSettings", { workers: 2, paused: true }]);
```

- [x] 给状态读取附上请求序号。暂停或恢复成功时使所有更早发起的 GET 失效，再应用操作响应。轮询、初次加载及取消后的补读仅能发布仍有效的响应。有效状态读取或变更成功时，同步用于设置 PUT 的已确认暂停值。组件卸载时使在途请求失效。
- [x] 验收暂停后保存仍是暂停、恢复后保存仍是恢复、变更后的新轮询仍更新计数。用下方命令验证并提交。

```sh
python3 scripts/with-build-lock.py node --test --test-name-pattern=FingerprintSettingsCard web/test/marker-standalone-control.test.mjs
```

## 3. 快速完成的检测也要刷新章节

**文件**　`web/components/library-item/marker-control-panel.tsx`、`web/test/marker-standalone-control.test.mjs`。父组件通过 `onChanged` 重载当前播放文件的章节。

- [x] 让首次诊断为 idle，点击“检测”后返回 `queued:true` 及任务 J，随后首次 GET 直接返回 `job.id=J`、`status=succeeded`、`active=false`。当前面板显示“已完成”，章节刷新次数仍为 0。
- [x] 在现有异步检测用例中固定首次终态的断言，再用 `already_running:true` 跑一次相同时序。

```js
assert.match(collectText(renderer.toJSON()), /已完成/);
assert.equal(changedCount, 1);
await act(async () => { t.mock.timers.tick(10_000); });
assert.equal(changedCount, 1);
```

- [x] 在 `runDetect` 确认 `queued || already_running` 时记录当前作用域已有检测待完成，随后发起 `load(gen)`。简单实现可复用 `prevActiveRef`，将肯定的入队回执视作已观察到活动；本次或后续最新诊断首次确认该季无活动时，消费待完成状态并刷新章节一次。切季、切条目及卸载沿用现有作用域清理。无任务回执保持原行为。
- [x] 验收快任务、先运行后完成的慢任务、同季手动刷新抢占、跨季迟到响应。下方命令通过后提交。

```sh
python3 scripts/with-build-lock.py node --test --test-name-pattern=MarkerControlPanel web/test/marker-standalone-control.test.mjs
```

## 4. 同集或同电影的多个文件应能辨认

**文件**　`crates/api/src/http/marker_control/render.rs`、`web/lib/api/libraries/chapters.ts`、`web/components/library-item/marker-control-panel.tsx`、`docs/api-contracts/self.md`。API 与组件回归分别放在现有 `marker_standalone_control` 和 `web/test/marker-standalone-control.test.mjs`。

- [x] 创建 S01E01 的 1080p、2160p 两个文件，给两份标记设置相同的时间与来源，当前选中 2160p。打开面板，按可见文本找到 2160p 的行，再点击“清除”。目前两行均只显示 `E01`，无法据此选中目标。用电影的两个 `WHOLE` 文件重复测试。
- [x] 在 `build_file_entry` 从登记的 `row.file.path.file_name()` 提取文件名，增加 `file_name` 响应字段，同步 `SeasonEpisodeMarkerRow` 和 API 契约。在同一显示单元有多个文件时展示文件名，并为 `row.file_id === selectedFileId` 标明“当前文件”。同名时增加能消除重名的文件 ID，编辑表单可复用所选行的显示名。沿用 `row.file_id` 作为写请求的目标。
- [x] 给组件用例增加以下断言，`requests` 保存实际发出的删除参数。将夹具顺序倒置，再检查选中的目标。

```js
const row = renderer.root.findAllByType("tr")
  .find((item) => collectText(item).includes("S01E01.2160p.mkv"));
assert.ok(row);
assert.match(collectText(row), /当前文件/);
await act(async () => row.findAllByType("button")
  .find((button) => collectText(button) === "清除").props.onClick());
assert.equal(requests.at(-1).file_id, "file-b");
```

- [x] 验收 API 返回文件名、单文件情况、同名文件和两种媒体类型。运行组件及标记 API 模块，通过后提交。

```sh
python3 scripts/with-build-lock.py node --test web/test/marker-standalone-control.test.mjs
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 marker_standalone_control:: -- --test-threads=4
```

## 5. 诊断应保留在媒体信息阶段取消或失败的显式检测

**文件**　`crates/store/src/probe_tasks/fingerprint_control.rs`、`crates/api/tests/marker_standalone_control/review_round2/episode_admission.rs`。

- [x] 用现有受控媒体信息 worker 让冷缓存 E01 的显式 `recapture` 停在排队阶段。记录 POST 回执的 `job.id`，按该 `file_id` 取消，再请求该季 `GET .../markers?season=1`。当前顶层 `job=null`，单集 `detection` 却已经包含同一 ID、`cancelled` 和 `manual_cancel`。
- [x] 在 `get_markers_json` 返回的完整响应上检查顶层与单集状态。加入同季旧成功记录的对照，并用会失败的 `TracksProbe` 验证媒体信息失败、没有后续声纹任务的路径。

```rust
assert_eq!(diag["data"]["active"], false);
assert_eq!(diag["data"]["job"]["id"], submitted_id);
assert_eq!(diag["data"]["job"]["status"], "cancelled");
assert_eq!(diag["data"]["episodes"][0]["detection"]["job_id"], submitted_id);
```

- [x] 在 `active_or_latest_marker_job_for_season` 中接纳带 `force_fingerprint != 0 AND overwrite_markers != 0` 单元、已在媒体信息阶段终止的显式任务。对于已成功交接的媒体信息任务，保留后继声纹任务作为诊断来源。维持当前 Library 隔离和活动任务优先排序；普通自动媒体信息任务结束后不应挤掉显式检测的终态。
- [x] 运行新增用例、热缓存和冷缓存成功交接、普通媒体信息任务对照，通过后提交。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 episode_admission:: -- --test-threads=4
```

## 6. TheIntroDB 从收到 429 时开始冷却

**文件**　`crates/api/src/theintrodb_lookup.rs`、`crates/api/src/http/marker_control/cloud.rs`、`crates/api/src/marker_resolver.rs`。回归放在 `crates/api/tests/marker_standalone_control/review_fixes/cloud_sync.rs`。

- [x] 用 `scripted_gated` 暂停上游响应，`StepClock` 前进 2000ms 后发回突发限流 `429`、`Retry-After: 1`。下一条桩响应预置为有效标记。第一次收到 `429/1` 后立即重复同步。本轮复现得到 `200` 并写入了标记。
- [x] 使用 `post_cloud_sync_raw` 验证第二次仍是 `429` 且返回剩余秒数。在模拟时钟前进 1000ms 后请求才应消费有效标记。单条目限流再用 `Retry-After: 120` 验证相同的起算点及其他条目可用。

```rust
assert_eq!((retry_status, retry_header.as_deref()),
           (StatusCode::TOO_MANY_REQUESTS, Some("1")));
assert_eq!(retry_body["error"]["code"], "markers.theintrodb_rate_limited");
clock.advance(1_000);
let (status, _, body) = post_cloud_sync_raw(&app, &url, payload).await;
assert_eq!(status, StatusCode::OK);
assert_eq!(body["data"]["updated_episodes"], 1);
```

- [x] 将可注入的 `PlaybackClock` 引用传给 `CloudLookupRequest`。同步入口传 `state.playback_clock`，自动章节解析用 `ResolveSnapshot` 持有该时钟的 `Arc`。准入时读取一次，在 HTTP 完成后再取当前时间作为 `record_lookup_error` 的起点。限流缓存命中时按到期点与本次准入时间计算剩余秒数。按既有行为区分条目与全局范围。
- [x] 同时运行慢响应、既有即时响应、条目隔离和到期后成功用例。通过后提交。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 review_fixes::cloud_sync:: -- --test-threads=4
```

## 7. 声纹窗口规划应使用生产采集已记录的耗时

**文件**　`crates/api/src/probe_manager/analysis/capture.rs`、`crates/marker/src/adaptive/types.rs`。端到端调度用例放在 `crates/api/tests/adaptive_fingerprint_season.rs` 对应的子模块，规划器对照放在 `crates/marker/tests/step4_efficiency.rs`。

- [x] 在已有稳定模板的季里，通过 `Store::begin_fingerprint_attempt`、`complete_fingerprint_attempt` 写入三条成功尝试，使记录具有生产 Chromaprint 的字段组合。选明显受启动成本影响的数值，例如 60000ms 窗口、总耗时 10000ms、首 PCM 耗时 9990ms。`input_bytes=None`、`measurement_complete=false`，流量保持未知。提交下一集检测并读取实际选择的窗口/采样计划。旧实现把三条成功都过滤掉，继续按窗口长度判断收益。
- [x] 将以下条件作为公开规划验收。三条历史应使计划器按实测成本选择全窗。在窗口长度相同但首 PCM 很早的对照里，可选择窄窗。再准备五次窄窗其中三次回退，验证回退决策包含真实的成功记录。

```rust
assert!(matches!(decision, WindowDecision::Full { ref reason, .. }
    if reason == "cost_saving_below_threshold"));
// 五次短窗中三次回退的独立场景。
assert!(matches!(unstable_decision, WindowDecision::Full { ref reason, .. }
    if reason == "fast_path_disabled_unstable"));
```

- [x] `observations_to_cost_summary` 独立记录窗口、成功状态和补采阶段。用有效的 `elapsed_ms`、`time_to_first_pcm_ms` 与正窗口时长来计算速度及启动成本。`SourceCostSummary::from_observations` 仅将时间可用且合理的成功样本计入 `measured_samples`。缺首 PCM 或测速无效的尝试仍可贡献快窗成功及回退历史。`measurement_complete` 继续表示网络流量的完整性。调整现有以该布尔值强制排除耗时的断言。
- [x] 运行生产形状数据的调度回归和规划器对照，通过后提交。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test adaptive_fingerprint_season -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p marker --test step4_efficiency -- --test-threads=4
```

## 8. 按整季尝试时间选取最近的采集历史

**文件**　`crates/store/src/fingerprint_attempts/connection.rs`、`crates/store/tests/fingerprint_attempts.rs`。`load_source_cost_summary` 请求最近 48 条，`Store::list_season_fingerprint_attempts` 的调用者使用时间升序的结果。

- [x] 发布 S01E01 至 S01E65。先只给 E01 写入一条近期失败尝试，通过 Store 公共接口查询 `limit=48`，断言返回这条尝试。当前 SQL 先按集号截出 E02 至 E65，得到空结果。再插入 49 条不同时间的成功/失败尝试，另加属于其他季和同一文件的多单元覆盖对照。

```rust
let rows = store.list_season_fingerprint_attempts(media_id, 1, 48).unwrap();
assert_eq!(rows.len(), 1);
assert_eq!(rows[0].attempt_id, "latest-e01");
```

- [x] 将成员过滤与截取放进同一条 SQL。可从该季唯一文件集合连接 `fingerprint_attempts`，仅选终态成功或失败的尝试，再执行 `ORDER BY a.started_at_ms DESC, a.attempt_id DESC LIMIT ?3`。只物化 SQL 已限制的行，返回前 `reverse()`，使相同时间时的 ID 排序也稳定。沿用 `with_library_read` 和已有的文件索引。
- [x] 验收 `limit=0`、最新 48 条、其他季隔离、一个文件的多条覆盖不会产生重复、低集号的最新记录在结果中。通过后提交。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p store --test store_suite_4 fingerprint_attempts:: -- --test-threads=4
```

## 集成验收

- [x] 运行下列命令，记录失败用例、断言和受测提交。`cargo fmt --all -- --check`、`cargo clippy --all-targets -- -D warnings`、`pnpm --dir web lint/typecheck/test/build` 全部通过；全量 `--workspace` `nextest` 6009/6013 通过、28 skipped，其中 3 个 8 线程争抢超时/瞬态失败（`api_suite_3::jobs_cleanup_recovery::postcommit_cleanup_reader_busy_reports_success_then_recovers`、`media_poster_delivery::admission::direct_media_poster_get_obeys_the_same_unique_admission_window`、`marker_boundary_publication::pair_cache::fullwindow_cache_on_and_off_publish_identical_file_results`）单独复跑均已通过（分别 10.23s、0.41s、0.13s）；FFmpeg 9.1 下的既有基线 `marker::capture_quantized::aac48::variable_laced_aac48_floor_and_nearest_preserve_payload_pcm_and_bounds` 仍为实际 144219、预期 144224 个样本。

```sh
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py pnpm --dir web typecheck
python3 scripts/with-build-lock.py pnpm --dir web test
python3 scripts/with-build-lock.py --exclusive cargo nextest run --workspace --no-fail-fast --build-jobs 8 --test-threads 8 --show-progress=none --status-level=slow --final-status-level=fail
```
