# 单集标记采集与无音轨阶段重试 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 补齐单集采集所需的时长，并使无音轨文件不再持续占用到期调度。

**Architecture:** 单集与整季使用相同的元数据有效性判定。区分确认无音轨、指定轨道暂不可用和存储读取失败，分别结束或延期处理，保留真实采集预算。

**Tech Stack:** Rust 2024、Tokio、Axum、SQLite、Cargo 集成测试。

**Spec:** [0011-probe-stage-retry.md](../../../docs/adr/0011-probe-stage-retry.md)、[marker-optimization.md](../../../docs/design/marker-optimization.md)、[self.md:47](../../../docs/api-contracts/self.md#L47)。

## Global Constraints

- 审查范围为 `origin/main@92eab65f...feat/marker-detection@976d2a35`。以下为待实施方案。项目未上线，直接调整初始结构和全部调用方，无旧版本兼容、数据迁移或过渡接口。
- 读走对应的只读池，写使用单库唯一 writer。事务内复核版本、租约与准入。不得嵌套 writer，不持锁跨异步等待、网络或文件 IO，不依赖跨库原子提交。
- 插件不使用密钥。保留包及资产 SHA-256、管理员鉴权、按包授权、权限和宿主管理的 Site 凭据隔离。
- 媒体信息 worker 和远程读取并发默认各 1，范围 1–8。间隔默认 500 ms，范围 0–60000 ms。生产 Rust 文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。
- 下文的代码片段说明关键判定或接口。末尾附录为完整测试补丁，使用独立副本与目标提交的 Cargo 产物通过 `rustc --test` 验证。命令在仓库根目录运行，普通测试最多同时执行两组，允许本机进程和回环监听，使用本地夹具。

## 复现准备

- [ ] 执行一次下列命令，提取并加入此方案的 2 个回归用例。若已加入则跳过。实现前只运行对应测试，先确认失败与描述一致。

```sh
plan="docs/superpowers/plans/2026-12-26-marker-detection-review-976d2a35-markers.md"
extract_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_review_tests | git apply --check --whitespace=error - &&
    extract_review_tests | git apply --whitespace=error -
```

### Task 1 · P2 · 缓存缺少时长时单集重新采集漏掉片尾

**Files:** [detect.rs:307](../../../crates/api/src/http/marker_control/detect.rs#L307)、[fingerprint_control.rs:269](../../../crates/api/src/probe_manager/fingerprint_control.rs#L269)、[tracks.rs:35](../../../crates/api/src/probe_manager/tracks.rs#L35)、[capture.rs:412](../../../crates/api/src/probe_manager/analysis/capture.rs#L412)、[policy.rs:76](../../../crates/api/src/probe_manager/policy.rs#L76)。测试见 [episode_admission.rs](../../../crates/api/tests/marker_standalone_control/review_round2/episode_admission.rs)。

**Interfaces:** 复用 `reusable_media_duration(store: &Store, ledger_id: &str, source_version: &str) -> Option<i64>` 的有效性判定，保留 `enqueue_episode_marker_batch` 的错误返回语义。

**实测**　已缓存同源视频轨和音轨，时长为 NULL。夹具可返回 1500 秒。单集 `mode=recapture` 返回成功，实际建立 `fingerprint_probe`，时长仍缺失、无片尾尝试。仅将缓存时长改为 1500000 ms，同一用例通过。这里需要一次补探，补探后仍未知时应继续跳过片尾。

- [ ] 从附录加入 `review_976_missing_duration`，先执行下方命令。预期命中 1 项，在上述行为断言失败。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_976_missing_duration --test-threads=4
```

- [ ] 在 `tracks.rs` 提取可返回 StoreError 的内部读取函数，让现有复用函数包装它。读池中同时查版本和轨道，要求来源与当前文件、台账一致，时长为正，已有音轨具有来源信息。存储错误沿用单集准入失败语义，避免将读池繁忙误判成需要物理读取。

```rust
let duration = if actual_version == unit.row.file.version.source_version {
    match super::tracks::try_reusable_media_duration(&self.store, &ledger_id, &actual_version) {
        Ok(value) => value,
        Err(err) => return MarkerDetectEnqueue::Failed(err),
    }
} else {
    None
};
let job_kind = if duration.is_some() { "fingerprint_probe" } else { "media_probe" };
```

- [ ] 将 `duration` 同步传给 `PreparedEpisodeMarkerTarget.media_duration_ms`。沿用已有冷缓存路径、条件写入与任务交接，保留 force_fingerprint 和显式重新采集语义。单集与批量不得提前覆盖已更新的来源或人工锁定标记。
- [ ] 增加 NULL、零、负值、完整时长、部分音轨缺采集来源及重新探测仍无时长的对照。能取得时长时检查尾窗终点等于实际时长。未知时不编造时长或无限补探。关闭自动声纹时用户主动检测仍应工作，正常热缓存不得重复读取。
- [ ] 复跑本节命令并确认 1 项通过，按下方验收命令跑对照。单独检查本任务的实现与测试差异。

### Task 2 · P2 · 无音轨视频使到期阶段反复被认领

**Files:** [fingerprint.rs:117](../../../crates/marker/src/fingerprint.rs#L117)、[capture.rs:571](../../../crates/api/src/probe_manager/analysis/capture.rs#L571)、[policy.rs:241](../../../crates/api/src/probe_manager/policy.rs#L241)、[retry.rs:101](../../../crates/api/src/probe_manager/retry.rs#L101)、[retry.rs:497](../../../crates/api/src/probe_manager/retry.rs#L497)、[connection.rs:467](../../../crates/store/src/probe_state/connection.rs#L467)、[lease.rs:214](../../../crates/store/src/probe_state/lease.rs#L214)。测试见 [review_1d_outro.rs](../../../crates/api/tests/marker_late_intro_capture/review_1d_outro.rs)。

**Interfaces:** 用内部枚举表示音轨事实。已确认无音轨的当前文件阶段使用 `ProbeStageCompletion::NotApplicable`，暂时无法确认的目标保留 retry_target 并延后检查。

**实测**　同源正时长视频有视频轨、音轨列表为空。生产 Chromaprint 捕获入口返回 `audio_source_facts_unavailable`。时钟推进到 1061000 ms 后，连续两次调度均为 0，仍能立即认领同一 Intro，failure_count 为 1，next_retry_at_ms 仍为 1060000。未开始物理采集，后台却可不断重复认领与释放。

- [ ] 从附录加入 `review_976_silent_video`，先执行下方命令。预期命中 1 项，在上述行为断言失败。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test marker_late_intro_capture -- review_976_silent_video --test-threads=4
```

- [ ] 在现有元数据读取阶段区分以下情况。仅当同源、已成功探测、轨道列表完整且音轨确认为空时才判定无音轨。指定轨道缺失、轨道事实不齐全、读失败或正在重扫均不能冒充无音轨。若现有存储无法区分完整列表和未知列表，应在初始模型中增加探测完成标志。

```rust
enum AudioAvailability {
    Ready(marker::CaptureSourceFacts),
    ConfirmedSilent,
    TemporarilyUnavailable,
}
```

- [ ] 将此状态传入首次采集和到期重试的决策。ConfirmedSilent 在调用采集引擎前以 NotApplicable 结束所需的 Intro 和 Outro，记录稳定原因并清空对应的到期时间，保留有效标记。相同上下文的后台请求不再自动排队。来源或已确认的音轨事实变化后重新评估。
- [ ] 将暂不可用分支从普通 Skip 中分离。给 Store 新增条件延期方法，使用现有阶段键、lease_until、retry_fingerprint、claim_token 和无活动任务条件更新记录。原子释放租约并把下一次检查移到未来，保留原音轨、窗口、attempts 和失败次数。若条件更新失败，禁止旧 worker 覆盖新任务。
- [ ] 补测文件重开、缺少选中轨后恢复、读池暂忙、暂停、取消、重新选轨及旧租约失效。对真实 IO 失败保留既有 60、300、900、3600 秒退避与最多四次自动重试。检查同一时刻连续 dispatch 不再产生立即可认领的同一阶段，并验证后续有声文件不受阻。
- [ ] 复跑本节命令并确认 1 项通过，按下方验收命令跑对照。单独检查本任务的实现与测试差异。

## 验收

- [ ] 运行以下回归。新旧用例均须通过，确认过滤条件命中对应模块。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- marker_standalone_control::review_round2::episode_admission:: --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test marker_late_intro_capture -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test library_media_info_refresh -- playback_deadline --test-threads=4
```

- [ ] 所有方案实施完成后执行以下检查。全量套件统一跑一次。通过后按任务分别提交实现和测试，开发文档保留本地，不提交、不推送。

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
diff --git a/crates/api/tests/marker_standalone_control/review_round2/episode_admission.rs b/crates/api/tests/marker_standalone_control/review_round2/episode_admission.rs
--- a/crates/api/tests/marker_standalone_control/review_round2/episode_admission.rs
+++ b/crates/api/tests/marker_standalone_control/review_round2/episode_admission.rs
@@ -694,3 +694,97 @@
     assert!(store.get_probe_job(job_id).unwrap().unwrap().is_active());
     assert!(!store.is_probe_queued(&second.to_string()).unwrap());
 }
+
+#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
+async fn review_976_missing_duration() {
+    let dir = tempfile::tempdir().unwrap();
+    let fp = ControllableFingerprint::fast();
+    let state = test_state(dir.path(), fp.clone());
+    let app = api::router(state.clone());
+
+    let tv_root = dir.path().join("tv-disabled");
+    std::fs::create_dir_all(&tv_root).unwrap();
+    let lib = state
+        .store()
+        .create_library(
+            MediaKind::Tv,
+            "Disabled Auto FP",
+            &[tv_root.to_str().unwrap()],
+            "everyone",
+            true,
+            &[],
+        )
+        .unwrap();
+    state
+        .store()
+        .set_library_intro_settings(&lib.id, true, false)
+        .unwrap();
+    let media_id = domain::MediaId::new();
+    state
+        .store()
+        .insert_media(&domain::Media {
+            id: media_id,
+            kind: MediaKind::Tv,
+            title: "Explicit Single Ep".into(),
+            year: Some(2025),
+            original_title: None,
+            aliases: Vec::new(),
+            tmdb_id: None,
+            douban_id: None,
+            tvdb_id: None,
+            bangumi_id: None,
+            anilist_id: None,
+        })
+        .unwrap();
+
+    let (hot_fid, hot_path) = insert_file_in_root(
+        &state.store(),
+        &tv_root,
+        "Show.S01E01.mkv",
+        media_id,
+        UnitKey::new(1, 1),
+        true,
+    );
+    let source = api::fingerprint_job::current_source_version(&hot_path);
+    let (mut tracks, _) = api::probe_manager::TracksProbe::probe(
+        &super::super::StubTracks,
+        &hot_path,
+        &library::WorkControl::default(),
+    )
+    .unwrap();
+    tracks.video.as_mut().unwrap().duration_secs = None;
+    let ledger = hot_fid.to_string();
+    state
+        .store()
+        .put_file_meta_versioned(&ledger, &tracks, Some(&source), None)
+        .unwrap();
+    state.probe.try_start_workers();
+    let (st, rec) = post_json(
+        &app,
+        &format!(
+            "/api/v1/libraries/{}/items/{media_id}/markers/detect",
+            lib.id
+        ),
+        json!({"season":1,"episode":1,"file_id":ledger,"mode":"recapture"}),
+    )
+    .await;
+    assert_eq!(st, StatusCode::OK, "{rec}");
+    let job_id = rec["job"]["id"].as_str().unwrap();
+    let job = wait_job_terminal(&state.store(), job_id).await;
+    let info = state
+        .store()
+        .get_media_info_cache_version(&ledger)
+        .unwrap()
+        .unwrap();
+    let attempts = state
+        .store()
+        .list_fingerprint_attempts_for_job(job_id)
+        .unwrap();
+    let outro = attempts.iter().any(|a| a.kind == "outro");
+    state.probe.shutdown_workers().await.unwrap();
+    assert_eq!(
+        (info.format_duration_ms, outro),
+        (Some(1_500_000), true),
+        "{job:?}"
+    );
+}
diff --git a/crates/api/tests/marker_late_intro_capture/review_1d_outro.rs b/crates/api/tests/marker_late_intro_capture/review_1d_outro.rs
--- a/crates/api/tests/marker_late_intro_capture/review_1d_outro.rs
+++ b/crates/api/tests/marker_late_intro_capture/review_1d_outro.rs
@@ -667,3 +667,48 @@
     s.manager.shutdown_workers().await.unwrap();
     assert_eq!((n, reads), (1, vec![(2_320_000, 2_500_000)]));
 }
+
+#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
+async fn review_976_silent_video() {
+    use api::probe_manager::ProbeManager;
+    use std::sync::Arc;
+    let (mut s, engine) = scenario(1, -1, 0, None).await;
+    s.manager.shutdown_workers().await.unwrap();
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
+    let job = run(&s).await;
+    let now = s.clock.now_ms() + 61_000;
+    s.set_time_ms(now);
+    let n = s.dispatch_due();
+    s.drain().await;
+    let again = s.dispatch_due();
+    s.drain().await;
+    let overdue = s.store.claim_due_probe_stages(now, 1, 20).unwrap();
+    s.manager.shutdown_workers().await.unwrap();
+    assert!(
+        overdue.is_empty(),
+        "job={:?} dispatch={n}/{again}, still due={:?}",
+        job.status,
+        overdue
+            .iter()
+            .map(|s| (&s.key.stage, s.failure_count, s.next_retry_at_ms, &s.error))
+            .collect::<Vec<_>>()
+    );
+}
```

</details>
