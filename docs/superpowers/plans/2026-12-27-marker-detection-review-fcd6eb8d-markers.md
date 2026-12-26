# 标记检测任务收尾与第 0 集准入 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 无音轨任务在中断后能正常结束并接受新请求，整库检测和后续分析都能覆盖第 0 集。

**Architecture:** 在 Library 事务中统一判定任务是否还需要分析，启动时复用同一规则。整库选集使用 domain 的单集坐标语义，SQL 端同步筛选边界。

**Tech Stack:** Rust 2024、Tokio、SQLite、Cargo 集成测试。

**Spec:** [`docs/adr/0011-probe-stage-retry.md`](../../../docs/adr/0011-probe-stage-retry.md)、[`docs/design/marker-optimization.md`](../../../docs/design/marker-optimization.md)、[`docs/api-contracts/self.md:47`](../../../docs/api-contracts/self.md#L47)。

## Global Constraints

- 审查范围 `origin/main@92eab65f...feat/marker-detection@fcd6eb8d`。以下均为待实施步骤。项目未上线，直接更新初始定义和调用方，不做数据迁移或兼容层。
- 通过对应读池读取，每库仅一个 writer，写事务内复核版本、所有权和准入。禁止嵌套 writer 或持锁跨异步等待、网络与文件 IO。跨库按可重放步骤处理。
- 插件不使用密钥。保留包和资产 SHA-256、管理员鉴权、按包授权、权限检查和宿主管理的 Site 凭据隔离。
- 媒体信息 worker 和远程读取并发默认各 1，可调 1–8，读取间隔默认 500 ms，可调 0–60000 ms。生产 Rust 文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。
- 在支持本机子进程和回环监听的环境执行，普通测试最多同时两组。全部测试采用本地临时夹具。独立副本使用当前提交的 Cargo 产物和 `rustc --test` 编译对应测试模块。下文用仓库正式测试入口执行。

## Review Focus

1. 所有剩余成功单元都没有音轨，任务应完成且允许再次发起。
2. 有可分析音频时保留分析工作，失败、部分完成和全取消保持原先的状态优先级。
3. 最后一个有声单元被移除或收尾时发生写入故障，重启不得卡在 running。
4. 整库 force、missing 与延迟唤醒对第 0 集使用同一取值边界。
5. 保留整片单位、已锁定标记和多集文件的现有语义，不改变播放等待策略。

---

## 复现准备

- [ ] 在仓库根目录执行一次以下命令，加入附录中 2 项已复现的诊断。若已应用，跳过此步。每个任务先运行对应测试，确认失败在描述的行为断言。

```sh
plan="docs/superpowers/plans/2026-12-27-marker-detection-review-fcd6eb8d-markers.md"
extract_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_review_tests | git apply --check --whitespace=error - &&
    extract_review_tests | git apply --whitespace=error -
```

### Task 1 · P1 · 无音轨任务在写入中断后永久占用本季

**Files:** [`crates/api/src/probe_manager/lifecycle.rs:592`](../../../crates/api/src/probe_manager/lifecycle.rs#L592)、[`crates/store/src/probe_tasks.rs:485`](../../../crates/store/src/probe_tasks.rs#L485)、[`crates/store/src/probe_tasks/connection.rs:212`](../../../crates/store/src/probe_tasks/connection.rs#L212)、[`crates/store/src/probe_analysis.rs:239`](../../../crates/store/src/probe_analysis.rs#L239)、[`crates/store/src/probe_analysis.rs:286`](../../../crates/store/src/probe_analysis.rs#L286)、[`crates/store/src/ledger_cleanup/probe_unit_retirement.rs:44`](../../../crates/store/src/ledger_cleanup/probe_unit_retirement.rs#L44)。测试见 [`crates/api/tests/marker_late_intro_capture/review_1d_outro.rs`](../../../crates/api/tests/marker_late_intro_capture/review_1d_outro.rs)。

**Interfaces:** 在 Store 的 Library 写入路径增加内部聚合决策，区分任务仍有未完成单元、已有终态、需要分析、无音轨可直接完成。沿用原有任务状态和查询接口。

**实测**　用临时触发器只拒绝 marker_refresh 任务写入 succeeded。单元已提交 succeeded/no_audio_track，计数 1/1。撤销故障并重建 ProbeManager 后任务仍是 running，再次入队返回 0。单元完成和任务收尾分两次提交，重启跳过已完成单元，分析查询也排除了无音轨单元。

- [ ] 检查附录 `review_fcd_silent_recovery` 的前置条件，运行以下命令。预期命中 1 项并重现上述结果。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test marker_late_intro_capture -- review_fcd_silent_recovery --test-threads=4
```

- [ ] 先保留附录作为修复前复现。拆出两个长期用例。其一用夹具预置上述中断状态，重启后断言任务 succeeded、再次入队 1。其二在最后一次写入注入失败，用可观察的故障通知同步后解除，验证同进程重试或重新启动可以完成。改为原子提交后不要继续等 `completed == 1` 才解除故障，否则事务回滚会让测试等不到条件。
- [ ] 在写入单元结果、重算任务计数的同一 Library 事务内检查实际单元集合。只对仍活动的 marker_refresh 生效。先沿用失败、部分完成和全取消分支。无未完成单元、至少一项成功、每项成功均为 fingerprint 且结果为 no_audio_track、其余均取消时，条件写入 succeeded 和完成时间。存在有效音频时继续等待正常分析。
- [ ] 把最后一个有声单元被退役后的聚合也接到同一规则。移除生命周期层重复读回和二次写入的窗口，提交成功后再通知监听者。若写入失败，回滚单元与任务，记录任务和单元 ID，保留可重新派发的工作，禁止只记录日志就丢弃。
- [ ] 启动恢复在决定跳过已完成单元前，对未终结任务重新聚合，按当前任务状态条件更新，重复执行也只产生一次终态。补测重点 1–3，包括混合音轨、最后一个有声单元退役、失败与取消并存、零单元和两次恢复。不得仅用 completed 等于 total 判断成功。
- [ ] 复跑本节命令确认 1 项通过。核对下方相关对照，审查差异后按任务暂存实现及测试，避免包含其他未通过的用例。

### Task 2 · P2 · 整库强制检测与补缺都遗漏第 0 集

**Files:** [`crates/api/src/http/library/markers.rs:171`](../../../crates/api/src/http/library/markers.rs#L171)、[`crates/domain/src/library_storage.rs:28`](../../../crates/domain/src/library_storage.rs#L28)、[`crates/store/src/probe_analysis/deferred.rs:131`](../../../crates/store/src/probe_analysis/deferred.rs#L131)、[`crates/store/src/probe_analysis/deferred.rs:305`](../../../crates/store/src/probe_analysis/deferred.rs#L305)、[`crates/store/src/probe_analysis/read.rs:248`](../../../crates/store/src/probe_analysis/read.rs#L248)。测试见 [`crates/api/tests/library_media_info_refresh/decoupled_queues.rs`](../../../crates/api/tests/library_media_info_refresh/decoupled_queues.rs)。

**Interfaces:** 保持 POST `/api/v1/libraries/{id}/markers/refresh` 参数和返回结构。使用 `unit.episode_coordinates()` 区分整片和剧集，单集的季号和集号允许为零。

**实测**　夹具确认文件坐标为 S01E00。两次独立调用 force 和 missing，返回的 (seasons_total, files_queued) 都是 (0, 0)，各应为 (1, 1)。入口和后续部分查询都排除了合法的零集号。

- [ ] 检查附录 `review_fcd_episode_zero` 的前置条件，运行以下命令。预期命中 1 项并重现上述结果。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test library_media_info_refresh -- review_fcd_episode_zero --test-threads=4
```

- [ ] 在整库候选遍历里使用 `let Some((season, _episode)) = unit.episode_coordinates() else { continue };`，沿用原有可见性、去重、配置和锁定筛选。在分组前区分无剧集坐标的 WHOLE，不能把缺省坐标改写为零。
- [ ] 逐一核对延迟分析的生产、唤醒和读取查询。将剧集限定中的 `episode > 0` 改为 `episode >= 0`，继续排除整片哨兵、非法负数和缺失值。复用季与文件的去重键，整库入口仍跳过 row.units.len() 不等于 1 的文件。
- [ ] 补测重点 4、5。覆盖 S00E00、S01E00 与第 1 集共存、WHOLE、多集共享文件、missing 已有标记、人工锁定和延迟唤醒。断言实际入队的文件和分析可见的坐标，不能只修响应计数。
- [ ] 复跑本节命令确认 1 项通过。核对下方相关对照，审查差异后按任务暂存实现及测试，避免包含其他未通过的用例。

## 验收

- [ ] 本方案全部任务完成后运行以下对照。新旧用例都应通过，核对过滤条件命中实际测试。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test marker_late_intro_capture --test library_media_info_refresh -- review_fcd review_1d_outro decoupled_queues:: playback_deadline --test-threads=4
```

- [ ] 全部方案实施后统一执行下列检查，完整 workspace 套件只跑一次。验证通过后在当前分支按任务提交实现与测试，方案仅本地保留，不提交、不推送。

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
@@ -897,3 +897,48 @@
         "restoring valid audio tracks must allow auto backfill to re-enqueue"
     );
 }
+
+#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
+async fn review_fcd_silent_recovery() {
+    let mut s = silent_review_scenario("adaptive").await;
+    let db = rusqlite::Connection::open(s.store.data_dir().join("library.db")).unwrap();
+    db.execute_batch("CREATE TRIGGER block_finish BEFORE UPDATE OF status ON probe_jobs WHEN NEW.kind='marker_refresh' AND NEW.status='succeeded' BEGIN SELECT RAISE(ABORT,'final write unavailable'); END;").unwrap();
+    assert_eq!(
+        s.manager
+            .enqueue_marker_refresh(s.ledgers.iter().map(unit).collect()),
+        1
+    );
+    let job = tokio::time::timeout(std::time::Duration::from_secs(4), async {
+        loop {
+            if let Some(j) = s
+                .store
+                .latest_marker_refresh_for_season(&s.media_id.to_string(), 1)
+                .unwrap()
+                && j.completed == 1
+            {
+                break j;
+            }
+            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
+        }
+    })
+    .await
+    .unwrap();
+    s.manager.shutdown_workers().await.unwrap();
+    db.execute_batch("DROP TRIGGER block_finish").unwrap();
+    s.reopen().await;
+    let units = s.store.probe_job_units(&job.id).unwrap();
+    let after = s.store.get_probe_job(&job.id).unwrap().unwrap();
+    let queued = s
+        .manager
+        .enqueue_marker_refresh(s.ledgers.iter().map(unit).collect());
+    s.manager.shutdown_workers().await.unwrap();
+    assert_eq!(
+        (after.status.as_str(), queued),
+        ("succeeded", 1),
+        "unit={:?}/{:?}, completed={}/{}",
+        units[0].status,
+        units[0].error,
+        after.completed,
+        after.total
+    );
+}
diff --git a/crates/api/tests/library_media_info_refresh/decoupled_queues.rs b/crates/api/tests/library_media_info_refresh/decoupled_queues.rs
--- a/crates/api/tests/library_media_info_refresh/decoupled_queues.rs
+++ b/crates/api/tests/library_media_info_refresh/decoupled_queues.rs
@@ -566,3 +566,36 @@
             }
         });
 }
+
+#[test]
+fn review_fcd_episode_zero() {
+    let mut results = vec![];
+    for mode in ["force", "missing"] {
+        let fixture = Fixture::new();
+        let file = fixture.file(0);
+        let row = fixture
+            .state
+            .store()
+            .file_coverage_by_id(file.file_id)
+            .unwrap()
+            .unwrap();
+        assert_eq!(row.units, vec![domain::UnitKey::new(1, 0)]);
+        let runtime = tokio::runtime::Runtime::new().unwrap();
+        let resp = runtime
+            .block_on(router(fixture.state.clone()).oneshot(request(
+                "POST",
+                &format!("/api/v1/libraries/{}/markers/refresh", fixture.library),
+                Some("management-secret"),
+                json!({"mode":mode}),
+            )))
+            .unwrap();
+        assert_eq!(resp.status(), StatusCode::OK);
+        let body = runtime.block_on(json_body(resp));
+        let data = &body["data"];
+        results.push((
+            data["seasons_total"].as_u64().unwrap(),
+            data["files_queued"].as_u64().unwrap(),
+        ));
+    }
+    assert_eq!(results, vec![(1, 1), (1, 1)]);
+}
```

</details>
