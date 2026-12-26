# 无音轨视频的采集终态与自动回填 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让没有音轨且已完成元数据探测的视频正确结束显式检测，避免自动回填反复排队。

**Architecture:** 共用同源轨道事实判定。采集结果单独表示不适用，只有取得分析所需的证据才进入分析步骤。

**Tech Stack:** Rust 2024、Tokio、SQLite、Cargo 集成测试。

**Spec:** [`docs/adr/0011-probe-stage-retry.md`](../../../docs/adr/0011-probe-stage-retry.md)、[`docs/design/marker-optimization.md`](../../../docs/design/marker-optimization.md)、[`docs/api-contracts/self.md:47`](../../../docs/api-contracts/self.md#L47)。

## Global Constraints

- 基线 `origin/main@92eab65f`，目标 `feat/marker-detection@5ea1e7d1`。以下为待实施方案。项目尚未上线，直接修改初始定义和所有调用点，不做升级迁移或兼容层。
- 读走对应读池。每库唯一 writer，写事务内复核准入和版本，禁止嵌套 writer、跨库原子性假设及持锁跨异步等待、网络或文件 IO。
- 插件不使用密钥。保留包和资产 SHA-256、管理员鉴权、按包授权、权限检查和 Site 凭据隔离。
- 媒体信息 worker 和远程读并发默认各 1，可调 1–8。间隔默认 500 ms，可调 0–60000 ms。生产 Rust 文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。
- 使用本机夹具。普通测试最多同时执行两组，须支持本机进程和回环监听。下列测试仅在独立副本中运行，未更改仓库测试文件。

## Review Focus

1. 未缓存任何声纹时，两种采样模式均应保留无音轨原因。
2. 同季静音和有声剧集混合时，有声剧集仍能进入分析。
3. 已确认静音的文件多次回填不应创建任务。
4. 音轨事实暂时不可用时，仍可在数据恢复后继续原任务。
5. 来源或选轨变化后，旧的无音轨结论不可永久阻止重新评估。

---

## 复现准备

- [ ] 在仓库根目录提取附录测试并加入 [`crates/api/tests/marker_late_intro_capture/review_1d_outro.rs`](../../../crates/api/tests/marker_late_intro_capture/review_1d_outro.rs)。只执行一次。审查时以当前提交的 Cargo 产物编译独立 `rustc --test` 入口，两轮都在下文的行为断言失败。实施时使用已登记的 Cargo 入口。

```sh
plan="docs/superpowers/plans/2026-12-26-marker-detection-review-5ea1e7d1-markers.md"
extract_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_review_tests | git apply --check --whitespace=error - &&
    extract_review_tests | git apply --whitespace=error -
```

### Task 1 · P2 · 静音文件完成采集后错误进入分析并取消

**Files:** [`crates/api/src/probe_manager/analysis/capture.rs:79`](../../../crates/api/src/probe_manager/analysis/capture.rs#L79)、[`crates/api/src/probe_manager/analysis/capture.rs:182`](../../../crates/api/src/probe_manager/analysis/capture.rs#L182)、[`crates/api/src/probe_manager/probe_full_dual.rs:110`](../../../crates/api/src/probe_manager/probe_full_dual.rs#L110)、[`crates/api/src/probe_manager/stages.rs:233`](../../../crates/api/src/probe_manager/stages.rs#L233)、[`crates/api/src/probe_manager/worker/fingerprint.rs:324`](../../../crates/api/src/probe_manager/worker/fingerprint.rs#L324)、[`crates/api/src/probe_manager/analysis.rs:209`](../../../crates/api/src/probe_manager/analysis.rs#L209)、[`crates/store/src/probe_analysis/evidence.rs:137`](../../../crates/store/src/probe_analysis/evidence.rs#L137)。测试见 [`crates/api/tests/marker_late_intro_capture/review_1d_outro.rs`](../../../crates/api/tests/marker_late_intro_capture/review_1d_outro.rs)。

**Interfaces:** 在 `FingerprintRunOutcome` 增加 `NotApplicable { reason: String }`。保持 `mark_stages_not_applicable` 的阶段写入，`finish_fingerprint_outcome` 单独结束任务单元。建议使用已有 succeeded 单元终态并保留 `no_audio_track` 原因，阶段仍为 NotApplicable。

**实测**　保留视频轨、2400 秒正时长和同源版本，清空音轨及声纹缓存。在 adaptive 和 full_window 中显式执行检测，两个任务均为 cancelled，单元错误分别为 `missing analysis samples missing` 和 `missing analysis capture missing`。上轮已消除到期空转，原用例只断言没有逾期记录。

- [ ] 确认附录中的 `review_5ea_silent_outcome` 已加入上述测试模块。执行下列命令，预期命中 1 个测试，并在上文所述断言失败。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test marker_late_intro_capture -- review_5ea_silent_outcome --test-threads=4
```

- [ ] 保留附录共享的 `silent_review_scenario`。在采集层给正常完成和无音轨两个分支不同的成功返回值。建议使用内部 `CaptureCompletion::{Captured, ConfirmedSilent}`，让 `capture_target` 仅把 Captured 映射成 Complete。全窗路径在 `maybe_finish_silent_full_window` 返回相同的 NotApplicable 结果。
- [ ] 在 worker 中直接结束不适用的单元，沿用现有持久化终态、释放许可和任务聚合路径。不要构造空样本、写分析证据或调 `analysis::handoff`。保持真正的来源丢失与取消路径不变。同步更新所有枚举匹配、日志和阶段映射，防止再次覆盖已落库的不适用原因。
- [ ] 覆盖重点 1、2。为两种模式补测无分析任务、无真实采集、无到期记录，原有人工锁定标记仍在。再跑静音与有声混合剧集，确认有声集正常分析，静音集不会伪造匹配或使整季显示用户取消。
- [ ] 复跑本节测试，确认命中 1 项并通过。再跑下方对照，单独核查本任务的实现和测试差异。按任务暂存，避免把下一任务仍失败的测试带入提交。

### Task 2 · P2 · 自动回填为已确认静音的视频重复创建任务

**Files:** [`crates/api/src/probe_manager/admission_auto.rs:179`](../../../crates/api/src/probe_manager/admission_auto.rs#L179)、[`crates/api/src/probe_manager/admission_auto.rs:251`](../../../crates/api/src/probe_manager/admission_auto.rs#L251)、[`crates/api/src/probe_manager/admission_auto.rs:323`](../../../crates/api/src/probe_manager/admission_auto.rs#L323)、[`crates/api/src/probe_manager/policy.rs:86`](../../../crates/api/src/probe_manager/policy.rs#L86)、[`crates/api/src/probe_manager/policy.rs:249`](../../../crates/api/src/probe_manager/policy.rs#L249)、[`crates/api/src/probe_manager/policy.rs:703`](../../../crates/api/src/probe_manager/policy.rs#L703)。测试见 [`crates/api/tests/marker_late_intro_capture/review_1d_outro.rs`](../../../crates/api/tests/marker_late_intro_capture/review_1d_outro.rs)。

**Interfaces:** 保持 `enqueue_auto_fingerprint_for_file(&self, row: &domain::FileCoverage) -> Result<AutoFingerprintAdmission, store::StoreError>`。提取 `classify_audio(tracks: Option<&library::Tracks>, selected_audio: Option<u32>) -> AudioAvailability`，调用前校验来源和时长。

**实测**　启用 Library 自动声纹，连续两次执行回填，第一次完成后再执行第二次，实际为 `Queued, Queued`。自动入口把轨道选择失败统一转成 None，继续计算默认采集配置。已有阶段的 no_audio_track 也未阻止后续入队。

- [ ] 确认附录中的 `review_5ea_silent_backfill` 已加入上述测试模块。执行下列命令，预期命中 1 个测试，并在上文所述断言失败。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test marker_late_intro_capture -- review_5ea_silent_backfill --test-threads=4
```

- [ ] 在 `snapshot_auto_fingerprint_state` 的现有 Library 快照中读取轨道，和详情、显式检测入口共用纯判定。不要在快照里另借读连接。仅当同源、正时长、视频轨存在且完整音轨列表为空时返回 `AutoSnapshot::Done(Assessment::Covered)`。避免进入缓存与任务创建分支。
- [ ] Ready 沿用真实轨道与 profile，TemporarilyUnavailable 保留现有补探或延期语义。读取失败返回 StoreError，保留回填义务。不得将历史 no_audio_track 作为永不失效的全局屏障。确保真实网络失败仍按 60、300、900、3600 秒退避，最多四次自动重试。
- [ ] 覆盖重点 3、4、5。用真实自动回填入口复跑并检查没有新增 job，再补重开数据库、补齐音轨来源、替换有声文件及指定轨暂缺的场景。恢复有效事实后允许正常入队，并保留已记录的窗口与音轨选择。
- [ ] 复跑本节测试，确认命中 1 项并通过。再跑下方对照，单独核查本任务的实现和测试差异。按任务暂存，避免把下一任务仍失败的测试带入提交。

## 验收

- [ ] 运行对照并核对实际测试名和数量，新增回归与原有行为都要通过。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test marker_late_intro_capture -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test library_media_info_refresh --test api_suite_4 -- review_925_probes episode_admission:: playback_deadline --test-threads=4
```

- [ ] 所有修复方案实施完毕后统一执行以下检查，全量套件只跑一次。通过后在当前分支分任务提交业务代码和测试，开发方案仅保留本地，不提交、不推送。

```sh
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py cargo clippy -j4 --all-targets -- -D warnings
python3 scripts/with-build-lock.py --exclusive cargo test -j8 --workspace --no-fail-fast -- --test-threads=8
git diff --check
git diff --cached --check
```

## 附录 · 复现测试

<details>
<summary>展开仅含测试的补丁</summary>

```diff
diff --git a/crates/api/tests/marker_late_intro_capture/review_1d_outro.rs b/crates/api/tests/marker_late_intro_capture/review_1d_outro.rs
--- a/crates/api/tests/marker_late_intro_capture/review_1d_outro.rs
+++ b/crates/api/tests/marker_late_intro_capture/review_1d_outro.rs
@@ -751,3 +751,71 @@
     assert_eq!(deferred.failure_count, 1);
     assert!(deferred.retry_target.is_some());
 }
+
+async fn silent_review_scenario(mode: &str) -> support::ProbeScenario {
+    use api::probe_manager::ProbeManager;
+    use std::sync::Arc;
+    let (mut s, engine) = scenario(1, -1, 0, None).await;
+    s.manager.shutdown_workers().await.unwrap();
+    use api::ScrapeStoreExt;
+    let mut cfg = s.store.get_scrape_config().unwrap().setting;
+    cfg.fingerprint_sampling_mode = Some(mode.to_string());
+    s.store.save_scrape_config(&cfg).unwrap();
+    let file = &s.ledgers[0].file;
+    let id = file.file_id.to_string();
+    let mut tracks = s.store.get_file_meta(&id).unwrap().unwrap();
+    tracks.audio.clear();
+    s.store
+        .put_file_meta_versioned(
+            &id,
+            &tracks,
+            Some(&file.version.source_version),
+            Some(2_400_000),
+        )
+        .unwrap();
+    s.store.delete_fingerprint_cache(&id).unwrap();
+    s.manager = Arc::new(
+        ProbeManager::with_engines(s.store.clone(), engine, Arc::new(marker::ChromaprintEngine))
+            .unwrap(),
+    );
+    s.manager.set_clock(s.clock.clone());
+    assert!(s.manager.try_start_workers());
+    s
+}
+#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
+async fn review_5ea_silent_outcome() {
+    let mut outcomes = Vec::new();
+    for mode in ["adaptive", "full_window"] {
+        let s = silent_review_scenario(mode).await;
+        let job = run(&s).await;
+        s.manager.shutdown_workers().await.unwrap();
+        let units = s.store.probe_job_units(&job.id).unwrap();
+        eprintln!("{mode}: {units:?}");
+        outcomes.push(job.status);
+    }
+    assert_eq!(outcomes, ["succeeded", "succeeded"]);
+}
+#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
+async fn review_5ea_silent_backfill() {
+    use api::probe_manager::AutoFingerprintAdmission;
+    let s = silent_review_scenario("adaptive").await;
+    s.set_intro_settings(true, true);
+    let first = s
+        .manager
+        .enqueue_auto_fingerprint_for_file(&s.ledgers[0])
+        .unwrap();
+    s.drain().await;
+    let again = s
+        .manager
+        .enqueue_auto_fingerprint_for_file(&s.ledgers[0])
+        .unwrap();
+    s.drain().await;
+    s.manager.shutdown_workers().await.unwrap();
+    assert_eq!(
+        (first, again),
+        (
+            AutoFingerprintAdmission::Covered,
+            AutoFingerprintAdmission::Covered
+        )
+    );
+}
```

</details>
