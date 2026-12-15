# 片头片尾检测分支第六轮审查修复方案

> 可使用 `superpowers:executing-plans` 按下列复选框执行。审查基点为 `92eab65f`，受审代码为 `29136a74`。

**目标**　让下载归属能正确重放，让管理员的暂停、停止操作持续生效，并让标记诊断与自适应采集反映实际执行情况。

**涉及模块**　Rust、axum、SQLite、React 和 TypeScript。任务 1–3 修复会改变后台行为的操作。任务 4–5 修复进度跟踪。任务 6–7 共用采集历史测试，应依次实施。任务 8–9 修复对管理员显示的数据。

## 1. 下载补偿失败时保留可恢复的任务归属（P2）

**复现**　在下载器接收种子后改变订阅季号，让提交后复查返回 `409 subscription.changed`。此时下载器删除失败且任务仍在，SQLite 却记录 `Deleted`。恢复原订阅并用相同幂等键重试，产生第二个 operation，返回 `400 downloader.add_failed`，原因为 `existing_foreign`。

- [x] **先写失败测试。** 扩展 `crates/api/tests/plugin_core_slice_c_remediation.rs` 和 `crates/api/tests/plugin_core_slice_c_r2.rs` 中已有的下载器替身，对 `/downloaders/submit` 和 `/search/admit` 分别注入删除失败。通过 Store 和下载器读取归属、operation、任务和 pending。恢复订阅并重放后应得到 `200`、同一笔 operation、一个远端任务以及一条 pending。
- [x] **修复。** 让 `crates/api/src/http/downloaders/submission_idempotency.rs` 的 `rollback_untracked_delivery` 和 `crates/api/src/admit.rs` 的 `rollback_admit_after_race` 共享补偿结果处理。按现有 info hash 删除，适配器明确不支持该操作时沿用 `remove_owned`。只有确认已删除或不存在时才写 `Deleted`。删除结果不明时保留原 operation、归属标签与 hash，可据此在重放时核实远端状态。远端仍在且归属匹配时复用原任务。下载器暂时无法查询时返回可重试错误。记录 SQLite 更新失败时带上 operation、下载器和 hash。下载器调用放在 writer 之外。
- [x] **验收。** 对照已有“删除成功 → 重新投递 → 恢复 pending”路径，再覆盖“删除超时但远端实际已删除”和“删除失败且远端仍在”。已经归属的旧任务应保留。两个入口各自的 HTTP 回执和 SQLite 归属都要成立。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 rollback -- --test-threads=4
```

## 2. 停止显式检测时取消运行中元数据任务的后续声纹采集（P2）

**复现**　关闭 Library 自动声纹，为冷缓存的 S01E01 提交 `recapture`。在 `ffprobe` 已开始、尚未返回时按文件取消，得到 `cancelled_units=0, aborted_running=0`。随后媒体信息写入，新建的 `fingerprint_probe` 仍完成了分析。

- [x] **先写失败测试。** 在 `crates/api/tests/marker_standalone_control/review_round2/episode_admission.rs` 复用现有可阻塞的元数据探测夹具。收到 `metadata/running` 后调用 `/probe/fingerprint/cancel`，传入 `file_id` 和 `include_running:true`。断言受影响单元为 1、中断的声纹进程为 0，重复取消受影响数为 0。释放探测后，断言媒体信息已保存，当前请求的声纹采集尝试为零。
- [x] **修复。** 在 `crates/store/src/probe_tasks/fingerprint_control.rs` 将“运行中的元数据有一项显式声纹工作待交接”作为单独情形。在同一 Library 写事务内记录该文件的声纹取消意图并计数，让元数据继续写回。在 `crates/store/src/probe_tasks/connection.rs` 的 `complete_media_probe_and_enqueue_fingerprint` 和已有任务转阶段的路径中消费该意图，原子决定结束单元或派生声纹工作。`crates/api/src/probe_manager/dispatch.rs` 根据实际交接结果清理派发状态。取消若晚于交接，则沿用对已入队声纹单元的取消。
- [x] **验收。** 增加交接前后两种顺序，并在同一任务组保留另一集完成采集的对照。保持普通自动 `media_probe` 的既有取消语义。在 `web/components/library-item/marker-control-panel.tsx` 让零项回执显示“当前没有可停止的检测”或刷新后的实际状态。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 episode_admission:: -- --test-threads=4
```

## 3. 保存并发数时保留另一个管理员刚写入的暂停状态（P2）

**复现**　两个页面同时打开空闲队列。A 暂停后，B 仅将并发改为 3，B 的完整 PUT 仍发送 `{workers:3, paused:false}`，队列被恢复。空闲页面不会定时刷新，单页面请求序号也无法解决跨页面覆盖。

- [x] **先写失败测试。** 在 `web/test/marker-standalone-control.test.mjs` 挂载两个 `FingerprintSettingsCard`，共用同一份模拟服务端状态。让 A 暂停、B 保存并发，断言状态为 `{workers:3, paused:true}`。再从暂停状态让 A 恢复、B 保存，断言最终为运行中。HTTP 用例放在 `crates/api/tests/marker_standalone_control/followup_round3.rs`，确认下一次 GET 与派发准入采用同一设置。
- [x] **修复。** 在 `crates/api/src/http/routes/admin.rs` 给 `/settings/probe/fingerprint` 增加仅接收 `{workers}` 的管理员 PATCH。`crates/api/src/http/fingerprint_settings.rs` 复用 `persist_and_publish_settings`，在 app writer 内读取当前完整设置、校验 1–8、合并并发数、持久化并发布。完整 PUT 继续处理显式提交两个字段的调用。同步 `docs/api-contracts/probe-settings.md` 和 `web/lib/api/probe.ts`。
- [x] **验收。** `web/components/fingerprint-settings-card.tsx` 的保存操作仅发送 `workers`。用响应更新页内保存值、暂停按钮和 `活动 x/y` 的分母，并丢弃更早发起的状态 GET。暂停期间队列继续等待，恢复后新任务采用并发 3。对 PATCH 的 0、9 和多余字段断言 `400 probe.invalid`。

```sh
python3 scripts/with-build-lock.py node --test --test-name-pattern=FingerprintSettingsCard web/test/marker-standalone-control.test.mjs
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 marker_standalone_control:: -- --test-threads=4
```

## 4. 按实际参与文件查找跨季标记任务（P2）

**复现**　同一 Library 内两季各有一集。整条目 `/probe` 创建 `season=NULL` 的 `marker_refresh`。两季 `/probe-status` 均显示活动任务 J，但两季 `/markers` 均返回 `active=false, job=null`，各自的 `episodes[0].detection.job_id` 却是 J。

- [x] **先写失败测试。** 在 `crates/api/tests/marker_standalone_control/followup_round3.rs` 用实际 HTTP 入队，阻塞探测。逐季调用 `/markers?season=N`，断言两季都返回 `active=true`、`job.id=J`，并与该季文件诊断一致。另设同 Media 的其他 Library 和未参与的季作对照。
- [x] **修复。** 在 `crates/store/src/probe_tasks/fingerprint_control.rs` 的 `active_or_latest_marker_job_for_season` 保留显式季号的选择。对缺少季号的任务，用 `probe_job_units.file_id` 联结 `library_files` 和 `library_file_units`，要求存在目标 Library、Media 和季的参与文件。沿用当前 Library 可见性、整片映射和活动任务优先顺序。只凭 `j.season IS NULL` 无法确定任务是否涉及请求季。
- [x] **验收。** 释放探测后，两季都能显示该任务终态。加入同时存在旧终态与新活动任务的对照；未参与的季及其他 Library 不应获得 J。验证现有按季和按文件取消仍只影响所选作用域。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 followup_round3:: -- --test-threads=4
```

## 5. 检测入队后遇到首次诊断 503 仍跟踪到终态（P2）

**复现**　面板初始空闲，POST 回执 `queued:true`，首次回读诊断返回 503。推进模拟时间 20 秒后，GET 总数仍为 2（初读和失败的回读），章节刷新回调为 0。

- [x] **先写失败测试。** 在 `web/test/marker-standalone-control.test.mjs` 依次返回空闲、503、运行中、已完成。使用现有模拟时钟推进两个轮询周期，断言错误在成功读取时清除，最终显示已完成并且 `onChanged` 恰好触发一次。对 `already_running:true` 和“重试首次成功即获得终态”重复断言。
- [x] **修复。** 在 `web/components/library-item/marker-control-panel.tsx` 以 React 状态记录当前作用域已收到入队或复用回执，使这个状态也能启动现有 `startSingleFlightPoll`。立即回读和后续轮询共用在途请求控制。可重试的诊断错误继续跟踪；有效终态消费待完成状态，刷新章节并结束轮询。离开作品、切季或卸载时取消旧作用域的请求和计时器。
- [x] **验收。** 任务已结束后再推进 10 秒，回调次数仍为 1。切季后才完成的旧请求不能刷新新季章节。保留原有慢响应和手动刷新覆盖在途轮询的用例。

```sh
python3 scripts/with-build-lock.py node --test --test-name-pattern=MarkerControlPanel web/test/marker-standalone-control.test.mjs
```

## 6. 根据规划器的实际决定统计验证和回退（P2）

**复现**　晚片头 `[240s,390s]` 产生 170 秒验证窗。五次验证三次回退，历史计数为 `0/0`。另有 130 秒的整集全窗，五次中失败三次，被计作五次验证三次回退，下集误触发 `fast_path_disabled_unstable`。

- [x] **先写失败测试。** 在 `crates/api/tests/adaptive_fingerprint_season/cost_history.rs` 构造上述两组历史，经过公开规划和持久化路径，断言实际 attempt 阶段、最近验证次数、回退次数与下一集窗口。长验证组预期 `5/3` 并触发不稳定保护；短全窗组预期 `0/0`。用不同 job、文件和 intro/outro 的交错记录验证归属。
- [x] **修复。** `crates/api/src/probe_manager/analysis/capture.rs` 在 `initialize_searches` 收到 `WindowDecision` 时，把所选阶段连同窗口写进 `crates/api/src/probe_manager/analysis/intro_search.rs` 的待采集计划。生成补采时设置相应阶段。`crates/api/src/fingerprint_job/adaptive/capture.rs` 将该阶段写入已有 attempt 的 `phase`。在 `crates/marker/src/adaptive/types.rs` 以及 API 的历史聚合中移除 `160_000` 的阈值。将回退关联到同一 job、文件和 kind 的验证。未携带明确阶段的历史记录仍可提供有效耗时。
- [x] **验收。** 对上述两组数据分别验证 `plan_episode_window` 的决定。再覆盖进程恢复后继续待采集窗口，以及缓存命中时不会新增物理采集次数。将本来以 `scheduled_capture` 和窗口长度模拟验证的旧夹具改为使用真实规划阶段。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test adaptive_fingerprint_season cost_history:: -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p store --test store_suite_4 fingerprint_attempts:: -- --test-threads=4
```

## 7. 用同一计时起点估算流式解码速率（P2）

**复现**　同一段 10 秒 WAV，在 FFmpeg 启动前增加 600ms 等待。实际观测为总耗时 654ms、进程 41ms、首个 PCM 38ms。当前 `elapsed_ms - first_pcm` 得到 616ms，进程内首个 PCM 之后的耗时只有 3ms。

- [x] **先写失败测试。** 在 `crates/marker/tests/adaptive_windows.rs` 通过公开成本汇总与规划器传入确定值。用三份 180 秒音频的记录，设进程耗时 610ms、首 PCM 10ms。分别设置准入前等待为 0ms 和 10000ms，断言两组流式速率均为 `180000 / (610 - 10) = 300`。固定成本应反映第二组每次请求额外付出的 10 秒。
- [x] **修复。** `crates/api/src/probe_manager/analysis/capture.rs` 从存储的 `CaptureMetrics` 向 `AttemptCostObservation` 传入 `capture_process_ms` 和同起点的 `time_to_first_pcm_ms`。在 `crates/marker/src/adaptive/types.rs` 用两者的正差计算速率。将每次采集的固定开销单独用于 `crates/marker/src/adaptive/planner.rs` 的成本公式，例如完整计时的固定项可取 `elapsed_ms - (capture_process_ms - first_pcm)`。在采集实现中核对各来源的计时起点。缺少可比较字段或差值为零的条目不参与速率估算，仍可按实际阶段提供回退统计。
- [x] **验收。** 对 180 秒全窗和 150 秒候选验证窗、零回退概率，10 秒排队时两次成本约为 10.61s 和 10.51s，应选择全窗；移除排队则选择验证。更新 `crates/api/tests/adaptive_fingerprint_season/cost_history.rs` 的生产指标夹具，明确写入进程时间，保留 `input_bytes=None, measurement_complete=false` 的对照。使用确定性耗时断言，真实 FFmpeg 运行留作计时来源佐证。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p marker --test adaptive_windows -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test adaptive_fingerprint_season cost_history:: -- --test-threads=4
```

## 8. 声纹设置页分别统计采集和分析阶段（P3）

**复现**　仅有一个单元从采集移交 `analysis/queued` 时，`GET /probe/fingerprint/status` 同时返回 `queued_fingerprint=1` 和 `queued_analysis=1`，设置页显示“排队采集 1 · 待整季分析 1”。

- [x] **先写失败测试。** 在 `crates/api/tests/marker_standalone_control.rs` 的现有子模块中，将一个文件通过 Store 的交接入口转入分析，查询专用状态 API，断言排队采集 0、运行采集 0、待分析 1。再加入一个真正排队采集的文件，预期为 `1/0/1`。领取分析单元后，“正在提取”仍应是 0。
- [x] **修复。** 为 `crates/api/src/http/fingerprint_settings.rs` 的专用状态接口，在 `crates/store/src/probe_tasks/fingerprint_control.rs` 增设按 `(stage,status)` 聚合的单次 Library 快照查询，沿用现有生命周期和活动任务过滤。`queued_fingerprint`、`running_fingerprint` 只统计 `stage='fingerprint'`，`queued_analysis` 统计 `analysis/queued`。通用 `/probe/status` 有自己的全队列汇总契约。检查 `web/components/fingerprint-settings-card.tsx` 的轮询条件，让仅剩分析运行时也能刷新到终态；如需 `running_analysis`，同步类型、显示和契约。
- [x] **验收。** 检查仅采集、仅分析、两个阶段同时有任务以及空队列的计数和前端文案。对应字段与计数单位记入 `docs/api-contracts/probe-settings.md`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 marker_standalone_control:: -- --test-threads=4
python3 scripts/with-build-lock.py node --test --test-name-pattern=FingerprintSettingsCard web/test/marker-standalone-control.test.mjs
```

## 9. 在 TheIntroDB 冷却期保留上游认证错误码（P3）

**复现**　让本机上游返回一次 403，使用同一 API key 连续两次执行 `theintrodb_only`。两次 API 都返回 `502 markers.theintrodb_auth_failed`，第一次消息显示上游 403，第二次在没有重新访问上游的情况下改报 401。

- [x] **先写失败测试。** 在 `crates/api/tests/marker_standalone_control/review_fixes/cloud_sync/cooldown.rs` 复用已有本机 HTTP 桩与可注入时钟。分别对 401 和 403 执行两次显式同步。断言两次响应都有对应上游码，推进时钟后的 `Retry-After` 反映剩余冷却时间。
- [x] **修复。** 在 `crates/api/src/theintrodb_lookup.rs` 让 `CloudCooldownReason::Unauthorized` 携带上游 `status`。`record_lookup_error` 从 `LookupError::Unauthorized(status)` 保存该值，`cooldown_error` 从缓存原因恢复它，沿用现有按凭据隔离和冷却时间计算。
- [x] **验收。** 冷却期内第二次调用无需访问上游。推进时钟跨过截止点后允许重新查询并更新错误原因。与现有 429 响应到达时起算的回归用例一起执行。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 cloud_sync:: -- --test-threads=4
```

## 实施后的整体验收

- [x] 逐项保留公开入口的失败用例和修复后的断言。按项在当前 feature 分支提交，相关测试与实现放在同一提交。
- [x] 在允许回环端口监听的环境从仓库根目录运行以下命令。Rust 全量验收独占两槽只运行一次。（注：本机 Homebrew `ffmpeg 9.1` 存在基线 `92eab65f` 已复现的无关用例 `marker::capture_quantized aac48::variable_laced_aac48_floor_and_nearest_preserve_payload_pcm_and_bounds` 差异；其余 6027/6027 用例全部通过。）

```sh
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py pnpm --dir web typecheck
python3 scripts/with-build-lock.py pnpm --dir web lint
python3 scripts/with-build-lock.py pnpm --dir web test
python3 scripts/with-build-lock.py pnpm --dir web build
python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast --show-progress=none --status-level=slow --final-status-level=fail
```
