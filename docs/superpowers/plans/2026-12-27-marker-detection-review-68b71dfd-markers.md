# 标记刷新单元结算与空队列调度 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 标记刷新单元数量增加时，结算成本保持近似线性。没有候选任务时，周期恢复不占用 Library 写连接。

**Architecture:** 保留单元和任务在同一事务中完成的保证。先检查已有计数，最后一个单元再计算全季终态。恢复在读池筛选候选，只有存在工作才进入短写事务，并复核状态。

**Tech Stack:** Rust 2024、SQLite、Store 公开统计接口、Cargo 集成测试。

**Spec:** [`docs/adr/0008-sqlite-system-of-record.md`](../../../docs/adr/0008-sqlite-system-of-record.md)、[`docs/adr/0011-probe-stage-retry.md`](../../../docs/adr/0011-probe-stage-retry.md)、[`docs/design/marker-optimization.md`](../../../docs/design/marker-optimization.md)、[`crates/store/tests/probe_counter_transitions.rs:47`](../../../crates/store/tests/probe_counter_transitions.rs#L47)。

## Global Constraints

- 审查范围 `origin/main@92eab65f...feat/marker-detection@68b71dfd`。项目未上线，直接更新现有实现和初始定义，无需迁移或兼容逻辑。以下均为待实施步骤。
- Rust 2024。每库一个 writer，读走对应读池，写入事务内复查版本和准入。不嵌套 writer，不持锁跨异步等待、网络或文件 IO。生产文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。
- 插件不使用密钥。保留包与资产 SHA-256、管理员鉴权、按包授权、权限检查与 Site 凭据隔离。媒体信息 worker 与远程读取并发默认各 1，可调 1–8，间隔默认 500 ms，可调 0–60000 ms。
- 在允许本机回环监听的环境验证，普通测试最多同时两组。临时文件放在 `/tmp` 并在用后删除。复现使用隔离副本与本提交 Cargo 构建产物，通过 `rustc --test` 编译新增诊断。落地时使用仓库已注册的 Cargo 测试入口。

## Review Focus

1. 100 和 1,000 个单元的整季任务，完整事务的 SQLite 执行步数保持近似线性。
2. 最后一个成功单元无音轨时，混合有声任务仍进入分析，全静音任务直接结束。
3. 重复完成、部分失败、取消和文件退役均应延续原有计数与终态优先级。
4. 空库、没有可收尾任务或只有正常待分析任务时，周期检查不应产生无效写事务。
5. 读写间任务被取消、已被其他 worker 完成或还有下一页任务时，恢复不得重复结算或长期遗漏。

---

## 复现准备

- [ ] 从仓库根目录给 [`crates/store/tests/probe_counter_transitions.rs`](../../../crates/store/tests/probe_counter_transitions.rs) 追加附录中的测试。只应用一次。若当前文件与审查版本有冲突，先核对用例是否已存在。

```sh
plan="docs/superpowers/plans/2026-12-27-marker-detection-review-68b71dfd-markers.md"
extract_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_review_tests | git apply --check --whitespace=error - &&
    extract_review_tests | git apply --whitespace=error -
```

### Task 1 · P2 · 消除每个单元完成时对全部单元的扫描

**Files:** [`crates/store/src/probe_tasks/counters/connection.rs:78`](../../../crates/store/src/probe_tasks/counters/connection.rs#L78) 维护增量计数。[`crates/store/src/probe_tasks/counters.rs:52`](../../../crates/store/src/probe_tasks/counters.rs#L52) 计算无音轨和异常终态。[`crates/store/src/ledger_cleanup/probe_unit_retirement.rs:95`](../../../crates/store/src/ledger_cleanup/probe_unit_retirement.rs#L95) 处理退役，[`crates/store/src/probe_tasks/connection.rs:259`](../../../crates/store/src/probe_tasks/connection.rs#L259) 处理恢复。测试见 [`crates/store/tests/probe_counter_transitions.rs`](../../../crates/store/tests/probe_counter_transitions.rs)。

**Interfaces:** 维持 `finish_probe_unit_with_status` 和 `aggregate_marker_refresh_terminal_in_tx` 的签名。使用 `Store::with_stats(StatsScope::Library, ...)` 覆盖完整事务，原来单独累计的 `vm_steps` 未包含聚合函数内部的语句。

**实测**　下表为两次独立运行中相同的 SQLite 虚拟机步数。诊断用临时数据库预置指纹阶段，所有单元通过 Store 的公开完成入口结算。只测数据库成本，不包含读媒体和分析耗时。

| 任务 | 100 单元 | 1,000 单元 | 倍数 |
| --- | ---: | ---: | ---: |
| scan 对照 | 26,799 | 267,999 | 10.0 |
| marker_refresh | 102,680 | 7,325,180 | 71.3 |

- [ ] 运行新增用例，确认所有单元完成且任务成功，最后在步数断言失败。沿用已有 10 倍规模最多 15 倍执行步数的回归阈值。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p store --test store_suite_4 -- review_68_marker_cost --test-threads=4
```

- [ ] 在 [`crates/store/src/probe_tasks/counters/connection.rs:102`](../../../crates/store/src/probe_tasks/counters/connection.rs#L102) 已有 `changed == 1` 的分支中，使用刚算出的计数限制终态聚合。当前每次都把整项任务的 stage、status、error 读取到向量，然后才判断还有排队或运行单元。仅让可能完成的任务执行此扫描。

```rust
if kind == "marker_refresh" && completed >= total {
    super::aggregate_marker_refresh_terminal_in_tx(&tx, job_id, now_ms())?;
}
```

- [ ] 保留即时取消处理、失败通知和分析交接。最后一次结算与单元结果仍在同一事务。恢复及退役时先核对真实单元数，避免使用过期 total。终态聚合内部仍需复查排队和运行状态，不能单凭计数判定全部静音。
- [ ] 若需减小最后一次扫描的内存占用，使用一条按 job_id 限定的聚合查询，返回总量、未完成、取消、成功、失败、partial 及 fingerprint 无音轨成功数。先实测简单条件修复，达标时不必追加新表或缓存。
- [ ] 补测重点 2、3。覆盖全静音、混合音轨、最后一个有声单元退役、部分失败、重复完成和终态写入失败回滚。仅在复杂度测试的临时夹具里使用 `relax_sync_for_scale_seed`。重复运行本节测试，确认状态正确、100 与 1,000 的步数比达标，暂存本任务。

### Task 2 · P3 · 空队列每秒申请 Library 写事务

**Files:** [`crates/api/src/probe_manager/worker.rs:598`](../../../crates/api/src/probe_manager/worker.rs#L598) 每秒触发恢复。[`crates/api/src/probe_manager/recovery.rs:234`](../../../crates/api/src/probe_manager/recovery.rs#L234) 调用 [`crates/store/src/probe_tasks.rs:338`](../../../crates/store/src/probe_tasks.rs#L338)。读池查询放在 [`crates/store/src/probe_tasks/connection.rs:203`](../../../crates/store/src/probe_tasks/connection.rs#L203) 同类查询旁。测试见 [`crates/store/tests/probe_counter_transitions.rs`](../../../crates/store/tests/probe_counter_transitions.rs)。

**Interfaces:** 保留 `Store::reconcile_terminal_marker_refresh_jobs(limit: usize) -> Result<Vec<ProbeJob>, StoreError>`。新增内部 `terminal_marker_refresh_candidates(&self, limit: usize) -> Result<Vec<String>, StoreError>`，通过 Library 读池调用，返回候选 ID。

**实测**　新建空库，恢复返回空集合，但 `covered_owned_write_tx_count` 为 1。周期调度即使没有标记任务也进入写事务。该现象增加争用机会，尚未证实它单独导致 STRM 取消测试超时。

- [ ] 运行以下用例，确认空结果正确且写事务断言为 1 对 0。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p store --test store_suite_4 -- review_68_idle_reconciliation --test-threads=4
```

- [ ] 在读池中先筛选可收尾任务。保留 `limit == 0` 早退。候选读取完成即归还读连接，空结果直接返回。读失败要返回错误并保留现有延期逻辑。

```rust
let ids = self.with_library_read(|db| db.terminal_marker_refresh_candidates(limit))?;
if ids.is_empty() {
    return Ok(Vec::new());
}
```

- [ ] 筛选时排除正常等待分析的有声任务，保留全取消、空任务、失败、部分完成及全部成功单元为无音轨的任务。在应用 LIMIT 前筛选，防止前 64 条普通待分析任务长期占满页面。使用已有 job_id 和状态索引，核对查询计划。
- [ ] 写事务中按 ID 重新检查 kind、活动状态和完成条件，复用已有计数修复和聚合。对已经被取消或完成的项跳过。保持每轮处理上限 64，禁止把读池快照当作写入授权。
- [ ] 覆盖重点 4、5。占用 Library writer 时空队列查询仍应正常返回。存在符合条件的任务时仍须服从写入准入。用两页不同状态的任务验证恢复进度，重复调用不改变已完成时间。复跑本节，空库写事务数应为 0，暂存本任务。

## 验收

- [ ] 验证不同规模的步数、完整任务计数、静音恢复和播放等待对照。测试过滤条件应命中新增用例。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p store --test store_suite_4 -- probe_counter_transitions:: --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test marker_late_intro_capture --test library_media_info_refresh -- review_1d_outro decoupled_queues:: playback_deadline --test-threads=4
```

- [ ] 两份方案实施完成后统一跑以下检查。workspace 套件独占两槽，只跑一次。全绿后在当前分支按任务提交实现与测试，方案本地保留，不提交、不推送。

```sh
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py cargo clippy -j4 --all-targets -- -D warnings
python3 scripts/with-build-lock.py --exclusive cargo test -j8 --workspace --no-fail-fast -- --test-threads=8
git diff --check
git diff --cached --check
```

## 附录 · 测试补丁

<details>
<summary>展开隔离副本中的测试改动</summary>

```diff
diff --git a/crates/store/tests/probe_counter_transitions.rs b/crates/store/tests/probe_counter_transitions.rs
--- a/crates/store/tests/probe_counter_transitions.rs
+++ b/crates/store/tests/probe_counter_transitions.rs
@@ -321,3 +321,58 @@
     assert_eq!(job.status, "succeeded");
     assert_eq!(job.succeeded + job.failed + job.partial, job.completed);
 }
+
+#[test]
+fn review_68_idle_reconciliation() {
+    let temp = tempfile::tempdir().unwrap();
+    let store = Store::open(temp.path()).unwrap();
+    let (jobs, stats) = store.with_stats(store::stats::StatsScope::Library, || {
+        store.reconcile_terminal_marker_refresh_jobs(64).unwrap()
+    });
+    assert!(jobs.is_empty());
+    assert_eq!(stats.covered_owned_write_tx_count, 0, "empty refresh queue");
+}
+
+#[test]
+fn review_68_marker_cost() {
+    let run = |n: usize, kind: &str| {
+        let temp = tempfile::tempdir().unwrap();
+        let store = Store::open(temp.path()).unwrap();
+        store.relax_sync_for_scale_seed();
+        let ids: Vec<_> = (0..n).map(|i| format!("file-{i}")).collect();
+        let specs: Vec<_> = ids.iter().map(|id| ProbeJobUnitSpec {
+            ledger_id: id,
+            kind: "tv",
+            force_fingerprint: true,
+            reuse_fingerprint_cache: true,
+            overwrite_markers: true,
+            reuse_media_info_cache: true,
+        }).collect();
+        assert!(store.create_probe_job("job", "scan", "series", Some(1), "season", &specs).unwrap());
+        if kind == "marker_refresh" {
+            let seed = rusqlite::Connection::open(store.data_dir().join("library.db")).unwrap();
+            seed.execute_batch(
+                "BEGIN;
+                 UPDATE probe_jobs SET kind='marker_refresh' WHERE id='job';
+                 UPDATE probe_job_units SET stage='fingerprint' WHERE job_id='job';
+                 COMMIT;"
+            ).unwrap();
+        }
+        let (_, stats) = store.with_stats(store::stats::StatsScope::Library, || {
+            for id in &ids {
+                let (_, accepted, _) = store.finish_probe_unit_with_status(
+                    "job", id, "succeeded", Some("no_audio_track"), Some("no_audio_track"),
+                ).unwrap();
+                assert!(accepted);
+            }
+        });
+        let job = store.get_probe_job("job").unwrap().unwrap();
+        assert_eq!(job.completed, n);
+        assert_eq!(job.status, "succeeded");
+        stats.vm_steps
+    };
+    let control = (run(100, "scan"), run(1000, "scan"));
+    let marker = (run(100, "marker_refresh"), run(1000, "marker_refresh"));
+    assert!(control.0 > 0 && control.1 <= control.0 * 15, "scan={control:?}");
+    assert!(marker.1 <= marker.0 * 15, "marker={marker:?}, scan={control:?}");
+}
```

</details>
