# 整季标记检测与片尾重试窗口 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让整季强制重采的请求得到真实执行或明确冲突，确保时长校正后重试覆盖当前片尾。

**Architecture:** 整季检测沿用单集的采集策略判断，在同一 Library 写事务内决定是否复用活动批次。到期重试先按当前时长校正待执行窗口，随后用同一个目标做缓存覆盖检查、持久化和采集。

**Tech Stack:** Rust 2024、Tokio、Axum、SQLite、marker 自适应指纹采集、持久化 ProbeStage。

**Spec:** [ADR-0011 探测阶段与退避](../../adr/0011-probe-stage-retry.md#L9)、[有界采样](../../design/marker-optimization.md#L71)、[缓存身份](../../design/marker-optimization.md#L85)、[探测设置](../../api-contracts/probe-settings.md)。

## Global Constraints

- 基线为 `origin/main@92eab65f`，审查目标为 `feat/marker-detection@f462ef02`。本文只记录发现与后续实施步骤，不改变运行代码。项目尚未上线，直接调整当前模型和初始化 DDL，无升级、迁移、双读或兼容层。
- Rust 2024。SQLite 是唯一事实来源。读走目标库读池，写走该库唯一 writer。事务内复核版本，禁止嵌套 writer。锁不跨 `.await`、网络或文件 IO。跨库步骤按可重试方式设计。
- 在公开行为上先复现再改。生产 Rust 文件最多 800 行，单函数最多 120 行，测试文件最多 3000 行。复用已登记的测试模块。错误保留上下文并脱敏。
- 不引入插件签名、验签、密钥、信任库、配置 secrets 或端点委托密钥。保留包与资产 SHA-256、管理员鉴权、按包授权、权限检查和宿主管理的 Site 凭据隔离。
- 通过仓库构建锁运行命令，普通构建最多两组，每组 `-j4`，测试 `--test-threads=4`。在允许回环监听和子进程的本机执行，使用临时 Library、本机夹具和注入的服务，不连接真实网盘或下载器。
- 媒体信息 worker、声纹 worker、远程并发默认值均为 1，可配置 1–8。远程间隔默认 500 ms，可配置 0–60000 ms。保持动态生效、暂停、取消和现有优先级。
- 阶段退避为 60、300、900、3600 秒，最多 4 次自动重试。自适应采集每类最多 4 次尝试，沿用现有窗口预算。单窗最多 300 秒，片头不超过起点后 600 秒，片尾位于最后 300 秒内。不可因重排窗口重置预算。
- 继续核对 Library、文件版本、音轨、采集 profile、实际窗口与时间映射。不得把旧 PCM 改标为新窗口，不改用户锁定标记，不改 Jellyfin 播放元数据等待策略。

## Review Focus

1. 任务 1。使用缓存的整季任务尚在执行时，用户要求强制重采不能被静默合并。
2. 任务 1。反向请求与同模式请求可以复用足够严格的任务，部分完成和暂停期间不能覆盖既有显式任务。
3. 任务 2。时长增加 100 秒，旧窗口仍在最后 300 秒内，却没有覆盖实际结尾。
4. 任务 2。新尾窗已经有完整缓存时不应重新读取，窄验证窗口保持原几何。
5. 任务 2。预算耗尽、缓存读取失败或另一类采集已完成时，重排不得放大读取量或丢失另一个阶段。

---

## 文件职责和执行顺序

| 任务 | 文件职责 | 观察位置 |
| --- | --- | --- |
| 1 · P2 | `refresh.rs` 负责整季准入，`detect.rs` 映射结果 | HTTP 状态、任务 ID 和冲突码 |
| 2 · P2 | `plan_reconcile.rs` 负责窗口，`retry.rs` 判定是否覆盖，`admission_retry.rs` 负责条件提交 | 重启后派发、真实请求时间范围和阶段终态 |

两项可独立实施。前者不改变缓存内容，后者不改变手动检测的请求语义。

## 复现准备

以下命令供实施时在干净的审查提交根目录运行一次。先核验再应用文末的测试补丁。若已应用，直接执行对应任务的测试命令。

```sh
plan="docs/superpowers/plans/2026-12-26-marker-detection-review-f462ef02-markers.md"
extract_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_review_tests | git apply --check --whitespace=error -
extract_review_tests | git apply --whitespace=error -
```

测试补丁修改以下文件。

- [`crates/api/tests/marker_standalone_control/review_round2/episode_admission/handoff_cancel.rs:1`](../../../crates/api/tests/marker_standalone_control/review_round2/episode_admission/handoff_cancel.rs#L1)
- [`crates/api/tests/marker_late_intro_capture/review_1d_outro.rs:1`](../../../crates/api/tests/marker_late_intro_capture/review_1d_outro.rs#L1)

### Task 1 · P2 · 整季 recapture 被正在运行的 reuse_valid 任务吞掉

**Files:**
- 修改 [`crates/api/src/probe_manager/refresh.rs:221`](../../../crates/api/src/probe_manager/refresh.rs#L221) 和 [活动任务判定](../../../crates/api/src/probe_manager/refresh.rs#L524)。对齐 [`crates/api/src/probe_manager/fingerprint_control.rs:567`](../../../crates/api/src/probe_manager/fingerprint_control.rs#L567) 的单集语义。
- 沿用 [`crates/api/src/http/marker_control/detect.rs:293`](../../../crates/api/src/http/marker_control/detect.rs#L293) 的 HTTP 映射。测试 [`crates/api/tests/marker_standalone_control/review_round2/episode_admission/handoff_cancel.rs:329`](../../../crates/api/tests/marker_standalone_control/review_round2/episode_admission/handoff_cancel.rs#L329)。

**Interfaces:** 将私有函数改为 `reusable_season_refresh_job(store: &store::LibraryConnection<'_>, scope: &str, requested_ledgers: &[String], reuse: bool) -> Result<Option<String>, store::StoreError>`。参数来自 `persist_marker_refresh_job` 已接收的 `reuse`。策略不匹配时保留原任务，调用侧返回现有 `RefreshPersistErr::Conflict`。

**实测与原因**

在元数据阶段用夹具阻塞整季 `reuse_valid`，第二次同模式请求正确返回相同 ID。随后请求 `recapture` 仍返回 HTTP 200、`already_running=true` 和原 ID。现有整季判定核对了文件集合、版本与状态，却没有检查每个单元的 `reuse_fingerprint_cache`。因此强制重采可能只走缓存。已实测的是错误合并，未对真实远程读取量作推断。

- [ ] 运行 `review_f462_season_recapture_during_reuse`。同模式重复请求必须保持 200，强制重采应获得 HTTP 409 与 `markers.conflict`。当前第二个条件得到 200。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_f462_season --test-threads=4
```

- [ ] 增加 `season_policy_reuse_matrix`，采用下表逐行断言 HTTP 结果、ID、`already_running` 和活动任务数量。增加 `season_partial_or_paused_does_not_drop_recapture`，用两集制造首集已完成、另一集正在运行或暂停的窗口。冲突后原任务能继续，结束后下一次强制重采得到新 ID。

| 执行中的策略 | 新请求 | 期望 |
| --- | --- | --- |
| reuse_valid | reuse_valid | 200，原 ID |
| reuse_valid | recapture | 409，不取消原任务 |
| recapture | recapture | 200，原 ID |
| recapture | reuse_valid | 200，原 ID |

- [ ] 在同一事务内把 `reuse` 传给复用函数。将策略条件应用于所有当前单元，包括 `succeeded` 分支。保持文件集合、批次数量、版本及取消状态检查。元数据缓存字段不能代替指纹缓存字段。

```rust
requested.contains(unit.ledger_id.as_str())
    && (reuse || !unit.reuse_fingerprint_cache)
    && (unit.can_satisfy_explicit_marker_request()
        || (unit.is_explicit_marker_detection() && unit.status == "succeeded"))
```

- [ ] 策略不相容且存在匹配作用域的活动显式批次时，在暂停任务替换逻辑之前返回冲突。不要把它当成没有活动批次。没有活动批次才允许正常创建。复用成功时保留原 ID 和暂停豁免唤醒逻辑。无需新增路由或响应字段。
- [ ] 复跑以下命令，确认同季、跨库、多集、取消和单集对照都通过。全绿后归入 `fix(markers): honor recapture when deduplicating season refreshes`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- handoff_cancel:: season_policy_reuse_matrix season_partial_or_paused --test-threads=4
```

### Task 2 · P2 · 时长修正后用旧片尾缓存结清了新窗口的重试

**Files:**
- 修改 [`crates/api/src/probe_manager/retry.rs:494`](../../../crates/api/src/probe_manager/retry.rs#L494)、[`crates/api/src/probe_manager/analysis/plan_reconcile.rs:41`](../../../crates/api/src/probe_manager/analysis/plan_reconcile.rs#L41) 和 [片尾重排](../../../crates/api/src/probe_manager/analysis/plan_reconcile.rs#L250)、[`crates/api/src/probe_manager/admission_retry.rs:381`](../../../crates/api/src/probe_manager/admission_retry.rs#L381)。
- 复用 [`crates/api/src/fingerprint_job/profile.rs:79`](../../../crates/api/src/fingerprint_job/profile.rs#L79) 的尾窗计算、[`crates/api/src/probe_manager/policy.rs:302`](../../../crates/api/src/probe_manager/policy.rs#L302) 的覆盖校验与 [目标重建](../../../crates/api/src/probe_manager/analysis/plan_reconcile.rs#L210)。
- 读 [`crates/api/src/fingerprint_job/cache_key.rs:23`](../../../crates/api/src/fingerprint_job/cache_key.rs#L23) 和 [`crates/api/src/fingerprint_job/adaptive.rs:26`](../../../crates/api/src/fingerprint_job/adaptive.rs#L26)，保留现有 profile 身份和几何上限。测试 [`crates/api/tests/marker_late_intro_capture/review_1d_outro.rs:113`](../../../crates/api/tests/marker_late_intro_capture/review_1d_outro.rs#L113)。

**Interfaces:** 在 `plan_reconcile.rs` 增加私有 `fn full_tail_moved(search: &KindSearch, duration_ms: i64, policy: &SamplingPolicy) -> bool`。继续由 `reconcile_plan_for_duration` 和 `reconciled_retry_target` 生成目标。让 `evaluate_due_stage` 与 `prepare_retry_sampling_plan` 使用同一个校正结果，覆盖检查继续调用 `target_window_covered`。

**实测与原因**

同一文件按 2400 秒生成缓存，显式重采片尾发生 IO 错误，持久失败目标是 adaptive 模式下 `full_window` 阶段的 2220–2400 秒。更新同源时长为 2500 秒，重启后到期调度返回 0，实际没有采集请求，阶段记录已消失。旧窗口仍落在新的最后 300 秒范围内，但未覆盖最后 100 秒。重试先拿旧窗口查询缓存，提前按已覆盖结算。即使走到计划修正，旧窗仍能通过几何校验并提前返回。

- [ ] 运行 `review_f462_corrected_outro_window`。用例先检查原目标起止和采样模式，随后断言派发数与实际采集窗口。当前 `(0, [])`，目标 `(1, [(2320000, 2500000)])`。保持片头零次重读。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test marker_late_intro_capture -- review_f462_corrected_outro --test-threads=4
```

- [ ] 增加 `corrected_tail_existing_capture_avoids_io`，预埋恰好覆盖新尾窗的真实样本，断言零次远程读且阶段正确结清。增加 `duration_shift_preserves_fast_verify_and_intro`，当前仍合法的窄验证和已完成的片头不移动。增加 `corrected_tail_budget_or_busy`，分别验证耗尽时有限终止、缓存读忙可重试、恢复后只派发剩余工作。
- [ ] 将完整尾窗是否移动纳入计划提前返回条件和 `pending_valid` 判断。只调整自适应模式中以结尾为基准的两个阶段。使用已有 `expected_outro_window` 计算完整目标，时长缩短到无需片尾时走既有终止分支。

```rust
if search.kind != SegmentKind::Outro
    || !matches!(search.pending_phase.as_deref(), Some("full_window" | "fallback_full_window"))
{
    return false;
}
let expected = crate::fingerprint_job::expected_outro_window(
    Some(duration_ms), policy.full_window_duration_secs,
);
search.pending.as_ref().is_some_and(|window| Some(window) != expected.as_ref())
```

- [ ] 在实际源、配置、音轨和有效媒体信息均已确认之后，先校正 adaptive 计划，再检查覆盖。保留原始阶段和租约用于条件写入，将校正的计划与目标作为独立值交给覆盖判断和准入。不要按 `outro_missing` 一项全局跳过精确目标检查，窄验证的目标可能与完整窗口不同。
- [ ] 对移动后的完整窗复用现有重排与每类预算分支。旧窗口仍是历史证据，不能修改它的时间或 sample ID。保留 `prior_attempts`、`consumed_windows`、`origin_job_id` 和选中音轨。只有足够的剩余预算才允许采集。仅更新当前未完成的片尾，不要求 profile key 加入媒体总时长。
- [ ] 复用 `RetryPlanPrep::OutsideDuration`、`BudgetExhausted` 和既有损坏计划处理。暂时缺媒体信息、缓存读取错误或读池繁忙时不得清掉阶段。写事务必须核对 claim token、到期租约和原来版本，失配时不提交旧任务。补测 `tail_reconcile_reopen_is_idempotent`，二次重启不再读取已完成的新窗口。
- [ ] 运行下列对照，验证缩短时长、保留窄窗、预算、失败恢复和片头缓存。全绿后归入 `fix(markers): reconcile the current outro window before cache retirement`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --lib --test marker_late_intro_capture -- review_f462_corrected_outro corrected_tail duration_shift tail_reconcile review_b0 review_1d review_9cc_covered_retry reconcile_outro --test-threads=4
```

## 合并验收

- [ ] 先运行本方案的对照组。检查过滤结果中每个预期用例都出现，所有新增断言通过，旧场景没有回归。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- handoff_cancel:: --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test marker_late_intro_capture -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test library_media_info_refresh -- playback_deadline --test-threads=4
```

- [ ] 全部方案实施完后，从仓库根目录统一跑一次最终检查。当前分支的 [`docs/plugins/process-plugins.md:449`](../../../docs/plugins/process-plugins.md#L449) 有两个尾随空格用于 Markdown 换行，分支差异检查会报错。若需清零，单独换成显式 `<br>`，保留渲染效果，勿混入功能修改。

```sh
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py cargo clippy -j4 --all-targets -- -D warnings
python3 scripts/with-build-lock.py --exclusive cargo test -j8 --workspace --no-fail-fast -- --test-threads=8
git diff --check
git diff --cached --check
```

- [ ] 只在实施获得授权且验证通过后，按任务拆分提交对应代码和回归测试。开发方案留在本地，不提交、不推送。

## 附录 · 已执行的复现测试

审查时从 `f462ef02` 导出隔离副本，使用该提交的 Cargo 产物和 `rustc --test` 编译测试模块。合并套件只加载相关模块。附录保留 2 个新增诊断用例，均在目标断言处失败。下文补丁只针对已登记的测试文件。正文另列的扩展场景留待实施时编写。

<details>
<summary>展开仅含测试的补丁</summary>

```diff
diff --git a/crates/api/tests/marker_standalone_control/review_round2/episode_admission/handoff_cancel.rs b/crates/api/tests/marker_standalone_control/review_round2/episode_admission/handoff_cancel.rs
--- a/crates/api/tests/marker_standalone_control/review_round2/episode_admission/handoff_cancel.rs
+++ b/crates/api/tests/marker_standalone_control/review_round2/episode_admission/handoff_cancel.rs
@@ -621,3 +621,57 @@
     assert_eq!(season_cancel_status, StatusCode::CONFLICT);
     state.probe.shutdown_workers().await.unwrap();
 }
+
+#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
+async fn review_f462_season_recapture_during_reuse() {
+    let dir = tempfile::tempdir().unwrap();
+    let root = dir.path().join("tv-review");
+    std::fs::create_dir_all(&root).unwrap();
+    let name = "SeasonRetry.S01E01.mkv";
+    let env = state_with_gated_tracks(dir.path(), root.join(name));
+    let state = env.state.clone();
+    let app = api::router(state.clone());
+    let (lib_id, media_id) = seed_tv_library_and_show(&state.store(), &root, "Season Retry", false);
+    insert_file_in_root(
+        &state.store(),
+        &root,
+        name,
+        media_id,
+        UnitKey::new(1, 1),
+        false,
+    );
+    state.probe.try_start_workers();
+    let url = format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect");
+    let reuse = json!({"season":1, "mode":"reuse_valid"});
+    let (st1, det1) = post_json(&app, &url, reuse.clone()).await;
+    assert_eq!(st1, StatusCode::OK, "{det1}");
+    let job = det1["job"]["id"].as_str().unwrap();
+    env.entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
+    let (st2, det2) = post_json(&app, &url, reuse).await;
+    let res = tower::ServiceExt::oneshot(
+        app,
+        super::super::super::common::request(
+            "POST",
+            &url,
+            Some("management-secret"),
+            json!({"season":1,"mode":"recapture"}),
+        ),
+    )
+    .await
+    .unwrap();
+    let status = res.status();
+    let body = super::super::super::common::json_body(res).await;
+    env.release.store(true, Ordering::Release);
+    let _ = wait_job_terminal(&state.store(), job).await;
+    state.probe.shutdown_workers().await.unwrap();
+    state.probe.shutdown_workers().await.unwrap();
+    assert_eq!(st2, StatusCode::OK);
+    assert_eq!(det2["already_running"], true);
+    assert_eq!(det2["job"]["id"], job);
+    assert_eq!(
+        status,
+        StatusCode::CONFLICT,
+        "reuse job={job} forced result={body}"
+    );
+    assert_eq!(body["error"]["code"], "markers.conflict");
+}
diff --git a/crates/api/tests/marker_late_intro_capture/review_1d_outro.rs b/crates/api/tests/marker_late_intro_capture/review_1d_outro.rs
--- a/crates/api/tests/marker_late_intro_capture/review_1d_outro.rs
+++ b/crates/api/tests/marker_late_intro_capture/review_1d_outro.rs
@@ -257,3 +257,54 @@
         "{reads:?}"
     );
 }
+
+#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
+async fn review_f462_corrected_outro_window() {
+    let (mut s, engine) = scenario(1, -1, 0, None).await;
+    *engine.fault.lock().unwrap() = Some("outro_io");
+    let job = run(&s).await;
+    let due = s.clock.now_ms() + 60_000;
+    let failures = s.store.claim_due_probe_stages(due, 1, 20).unwrap();
+    let tail = failures
+        .iter()
+        .find(|x| x.key.stage == store::ProbeStage::Outro)
+        .unwrap_or_else(|| panic!("initial job={job:?} stages={failures:?}"));
+    let target = tail.retry_target.as_ref().unwrap();
+    assert_eq!(
+        (target.window_start_ms, target.window_end_ms),
+        (2_220_000, 2_400_000)
+    );
+    assert_eq!(target.sampling_mode, "adaptive");
+    let row = &s.ledgers[0];
+    let id = row.file.file_id.to_string();
+    let tracks = s.store.get_file_meta(&id).unwrap().unwrap();
+    s.store
+        .put_file_meta_versioned(
+            &id,
+            &tracks,
+            Some(&row.file.version.source_version),
+            Some(2_500_000),
+        )
+        .unwrap();
+    *engine.fault.lock().unwrap() = None;
+    engine.requests.lock().unwrap().clear();
+    reopen_with_late(&mut s, &engine).await;
+    s.set_time_ms(due + 1_000);
+    let n = s.dispatch_due();
+    wait_ledgers_idle(&s, &tail.key).await;
+    let windows: Vec<_> = engine
+        .requests
+        .lock()
+        .unwrap()
+        .iter()
+        .map(|(_, w)| (w.start_ms, w.end_ms))
+        .collect();
+    let stage = s.store.get_probe_stage(&tail.key).unwrap();
+    s.manager.shutdown_workers().await.unwrap();
+    assert_eq!(
+        (n, windows),
+        (1, vec![(2_320_000, 2_500_000)]),
+        "phase={} stage={stage:?}",
+        target.phase
+    );
+}
```

</details>
