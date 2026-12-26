# 片尾采样预算和并发时长校正 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 时长连续变化时按真实消耗结算片尾预算，避免过期缓存判断删除新的重试需求。

**Architecture:** 将可用样本与已耗费的采样预算分开。基于同一份尝试记录进行重排和准入，写入退役结果时复核评估所用文件版本与时长。

**Tech Stack:** Rust 2024、Tokio、Axum、SQLite、Cargo 集成测试。

**Spec:** [ADR-0011](../../adr/0011-probe-stage-retry.md#L9)、[采样与证据复用](../../design/marker-optimization.md#L71)、[探测设置](../../api-contracts/probe-settings.md)。

## Global Constraints

- 审查基线 `origin/main@92eab65f`，目标 `feat/marker-detection@df9094a1`。以下均为待实施步骤。项目尚未上线，直接更新模型、初始化结构与调用方，不加升级或兼容层。
- 读使用目标库读池，写使用单库唯一 writer。事务内复查版本和准入。不得嵌套 writer，不持锁跨异步等待、网络或文件 IO，不假定跨库原子提交。
- 插件不使用密钥。不引入签名、信任库、配置 secrets 或端点委托密钥。保留包和资产 SHA-256、管理员鉴权、按包授权、权限检查及宿主管理的 Site 凭据隔离。
- 默认媒体信息 worker 和远程读取并发各 1，可调 1–8。间隔默认 500 ms，可调 0–60000 ms。生产 Rust 文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。
- 使用可运行本地子进程与回环监听的环境。测试在现有公开入口断言行为，使用临时数据库与本机夹具，不接真实下载器或网盘。普通测试最多同时运行两组，最终全量统一执行一次。

## 工作范围

任务 1 的两组时长已实际复现。任务 2 是覆盖判断与最终提交之间的并发风险。两个任务均保留片头、片尾独立结算及原有暂停和退避策略。重试间隔为 60、300、900、3600 秒，最多 4 次自动重试。不要修改 Jellyfin 等待时间或通过提高读取并发掩盖问题。

## 复现准备

修改的测试模块为 [`crates/api/tests/marker_late_intro_capture/review_1d_outro.rs`](../../../crates/api/tests/marker_late_intro_capture/review_1d_outro.rs)。末尾附录含 1 个在独立副本实际运行过的诊断。审查时用本提交 Cargo 产物和 `rustc --test` 编译这些模块，合并套件只加载相关模块。以下供未来实施时在仓库根目录提取一次。先检查再应用，已有补丁时跳过。其他标明静态审查的任务需先补写用例。

```sh
plan="docs/superpowers/plans/2026-12-26-marker-detection-review-df9094a1-markers.md"
extract_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_review_tests | git apply --check --whitespace=error -
extract_review_tests | git apply --whitespace=error -
```

### Task 1 · P2 · 连续修正时长后将片尾窗口额度耗尽误判为范围错误或损坏计划

**Files:** [`crates/api/src/probe_manager/analysis/capture_pending.rs:49`](../../../crates/api/src/probe_manager/analysis/capture_pending.rs#L49)、[`crates/api/src/probe_manager/analysis/plan_reconcile.rs:296`](../../../crates/api/src/probe_manager/analysis/plan_reconcile.rs#L296)、[`crates/api/src/probe_manager/admission_retry.rs:416`](../../../crates/api/src/probe_manager/admission_retry.rs#L416)、[`crates/api/src/probe_manager/admission_store.rs:444`](../../../crates/api/src/probe_manager/admission_store.rs#L444)、[`crates/api/src/probe_manager/analysis/plan_validation.rs:139`](../../../crates/api/src/probe_manager/analysis/plan_validation.rs#L139)、[`crates/api/tests/marker_late_intro_capture/review_1d_outro.rs:419`](../../../crates/api/tests/marker_late_intro_capture/review_1d_outro.rs#L419)。

**Interfaces:** 复用 `KindSearch::record_consumed` 和 `distinct_window_count`。唯一窗口以 kind、实际起止和同一采集来源区分。Outro 的不同窗口上限是 `policy.max_windows_per_kind.min(2)`。同一窗口的重复尝试只增加实际尝试次数。

**实测**　2400 秒的首窗与 2450 秒的第二个尾窗都发生 IO 失败，实际第二窗为 2270–2450 秒。再校正到 2500 秒时报告 `window_outside_duration`。改为 2600 秒时额外派发一个 Job，随后报 `invalid_capture_plan`。两组都没有第三次物理读取。真实原因是已用两个不同窗口的额度。前一条路径直接写错终因，后一条在裁剪旧窗口后低估用量，建 Job 时才继承真实消耗。

- [ ] 先运行 `review_df_tail_budget`。两组均应为 `(派发 0, 读取 0, sampling_limit, 无下一次重试)`。附录会同时检查第二次失败前真实窗口与阶段到期时间。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test marker_late_intro_capture -- review_df_tail_budget --test-threads=4
```

- [ ] 先补 `tail_budget_repeated_window_counts_once`、`tail_budget_restart_preserves_attempts`。同窗重试不重复占不同窗口名额，实际失败的尝试仍消耗次数。未启动的预留窗口不能冒充已经读取的窗口。
- [ ] 在裁剪前把来源 Job 已持久化的真实 attempt 几何并入 `consumed_windows`，按实际窗口去重。保留 `prior_attempts`，不要在后续 `inherit_prior_fingerprint_attempts` 再叠加同一批计数。`windows` 只承担当前几何仍有效的证据。旧 PCM 和 sample ID 禁止改标。
- [ ] 遇到新窗未被记录且不同窗口已达上限时清空 pending 和 pending_phase，写入 `sampling_limit: distinct window budget exhausted`，复用 `RetryPlanPrep::BudgetExhausted`。旧窗已越界也不能返还已消耗额度。仍有可运行片头时按现有交接路径处理，不能把整个文件误报为坏计划。
- [ ] 复查 `corrected_tail_budget_or_busy`。现有用例只打开并关闭一个空闲连接，没有触发读忙或预算耗尽。将正常校正用例按实际行为命名，另用测试读池门闩或可恢复的读取错误覆盖 busy，断言故障期间保留阶段，恢复后只派发一次。保留损坏 JSON 确实报 invalid_capture_plan 的反例。
- [ ] 复跑本任务上面的命令，核对命中用例数大于零，目标断言全部通过。通过后单独审查本任务的生产与测试差异。

### Task 2 · P2 · 缓存命中后时长发生变化，旧判断仍可删除片尾重试

**Files:** [`crates/api/src/probe_manager/retry.rs:535`](../../../crates/api/src/probe_manager/retry.rs#L535)、[`crates/api/src/probe_manager/retry.rs:323`](../../../crates/api/src/probe_manager/retry.rs#L323)、[`crates/api/src/probe_manager/admission_store.rs:507`](../../../crates/api/src/probe_manager/admission_store.rs#L507)、[`crates/store/src/probe_state/connection.rs:467`](../../../crates/store/src/probe_state/connection.rs#L467)、[`crates/store/src/library_write/probe/connection.rs:83`](../../../crates/store/src/library_write/probe/connection.rs#L83)、[`crates/api/src/fingerprint_job/cache_key.rs:23`](../../../crates/api/src/fingerprint_job/cache_key.rs#L23)。

**Interfaces:** 新增 `CoveredStageEvidence`，至少携带 `FileVersion`、`format_duration_ms`、选择的音轨及 profile。为两条 `RetireCovered` 写入路径提供同一事务内的条件结算，原 claim token、lease 和失败阶段条件继续生效。

**静态审查**　重试用 writer 外读取的时长重排并判断覆盖。媒体信息可在同一来源下修正时长，这个写入只清 metadata 阶段，且采集 profile key 不含时长。无剩余工作时的删除条件只有阶段和租约等字段，没有比较当前时长，旧片尾缓存可能结清新尾窗的重试。有剩余工作时也应检查相同条件。尚未实测这个并发时序。

- [ ] 先补写并运行 `review_df_covered_duration_race`。先在 `review_1d_outro.rs` 添加同名用例，零命中无效。预期失败是首次评估后阶段消失，随后校正的 2320–2500 秒没有被读取。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test marker_late_intro_capture -- review_df_covered_duration_race --test-threads=4
```

- [ ] 用 2400 秒、旧尾窗缓存有效、强制重采失败的夹具，片头先设为已完成。通过测试专用调度屏障让覆盖判断结束但还未进入写事务。此时用公开的同源媒体信息写入入口提交 2500 秒，再放行旧判断。屏障不得放在持有 writer 的区域。
- [ ] 检查旧判断不能删除阶段。驱动下一轮，断言只读取 2320–2500 秒一次。再覆盖有片头交接、时长未变、租约已被重新领取三种情况。只有证据未变时可无读取结算，旧 token 不得释放新 claim。
- [ ] 在无剩余工作的分支和有交接任务的事务内复读当前来源与有效媒体信息，比较评估证据。变化时整笔回滚交接，按原 token 条件释放旧租约，保留失败阶段且不消耗一次采集。数据库返回未修改行时不能记为 Retired。
- [ ] 继续按精确实际窗口和音轨复用缓存。保持现有 profile key 设计，避免时长调整让仍然有效的片头缓存整体失效。
- [ ] 复跑本任务上面的命令，核对命中用例数大于零，目标断言全部通过。通过后单独审查本任务的生产与测试差异。

## 验收

- [ ] 在本方案各任务完成后执行以下对照。新增回归和原有用例均应通过，禁止通过跳过失败场景或放宽时限解决。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test marker_late_intro_capture -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --lib --test library_media_info_refresh -- reconcile_outro playback_deadline --test-threads=4
```

- [ ] 所有计划实施完成后在仓库根目录统一执行以下检查，全量只跑一次。最后按任务分开提交已验证的代码和测试，开发方案保留本地，不提交、不推送。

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
@@ -459,3 +459,61 @@
     s.manager.shutdown_workers().await.unwrap();
     assert_eq!((n, reads), (1, vec![(2_320_000, 2_500_000)]));
 }
+
+#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
+async fn review_df_tail_budget() {
+    let mut results = Vec::new();
+    for duration in [2_500_000, 2_600_000] {
+        let (mut s, engine) = scenario(1, -1, 0, None).await;
+        *engine.fault.lock().unwrap() = Some("outro_io");
+        let _ = run(&s).await;
+        let due = s.clock.now_ms() + 60_000;
+        let failures = s.store.claim_due_probe_stages(due, 1, 20).unwrap();
+        let tail = failures
+            .iter()
+            .find(|x| x.key.stage == store::ProbeStage::Outro)
+            .unwrap();
+        let row = &s.ledgers[0];
+        let id = row.file.file_id.to_string();
+        let source = row.file.version.source_version.clone();
+        let tracks = s.store.get_file_meta(&id).unwrap().unwrap();
+        s.store
+            .put_file_meta_versioned(&id, &tracks, Some(&source), Some(2_450_000))
+            .unwrap();
+        engine.requests.lock().unwrap().clear();
+        reopen_with_late(&mut s, &engine).await;
+        s.set_time_ms(due + 1_000);
+        assert_eq!(s.dispatch_due(), 1);
+        wait_ledgers_idle(&s, &tail.key).await;
+        let reads: Vec<_> = engine
+            .requests
+            .lock()
+            .unwrap()
+            .iter()
+            .map(|(_, w)| (w.start_ms, w.end_ms))
+            .collect();
+        assert_eq!(reads, vec![(2_270_000, 2_450_000)]);
+        let retry = s.store.get_probe_stage(&tail.key).unwrap().unwrap();
+        let due2 = retry.next_retry_at_ms.unwrap();
+        s.store
+            .put_file_meta_versioned(&id, &tracks, Some(&source), Some(duration))
+            .unwrap();
+        engine.requests.lock().unwrap().clear();
+        reopen_with_late(&mut s, &engine).await;
+        s.set_time_ms(due2 + 1_000);
+        let n = s.dispatch_due();
+        wait_ledgers_idle(&s, &tail.key).await;
+        let end = s.store.get_probe_stage(&tail.key).unwrap().unwrap();
+        s.manager.shutdown_workers().await.unwrap();
+        results.push((
+            n,
+            engine.requests.lock().unwrap().len(),
+            end.error_kind,
+            end.next_retry_at_ms,
+        ));
+    }
+    assert_eq!(
+        results,
+        vec![(0, 0, Some("sampling_limit".into()), None); 2]
+    );
+}
```

</details>
