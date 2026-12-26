# STRM 前台转换、取消与订阅路径恢复 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 正在发布的 STRM 不被周期恢复撤销。取消请求后能清理未登记的临时文件。订阅路径改写失败或 STRM 版本变化时，旧文件和待办不会同时丢失。

**Architecture:** 以 transition_id 登记前台与恢复操作的所有权。准备文件的阻塞任务在返回时一并交付清理责任。由 Library 库持久化订阅路径改写与删除意图的依赖关系，Subscribe 单独条件提交，随后再释放原片清理。

**Tech Stack:** Rust 2024、Tokio、SQLite、同目录临时文件与排他硬链发布。

**Spec:** [`docs/plugins/process-plugins.md:501`](../../../docs/plugins/process-plugins.md#L501)、[`docs/adr/0008-sqlite-system-of-record.md`](../../../docs/adr/0008-sqlite-system-of-record.md)、[`docs/adr/0005-jellyfin-compatible-playback.md`](../../../docs/adr/0005-jellyfin-compatible-playback.md)、[`docs/superpowers/plans/2026-12-27-marker-detection-review-fcd6eb8d-strm.md`](../../../docs/superpowers/plans/2026-12-27-marker-detection-review-fcd6eb8d-strm.md)。

## Global Constraints

- 基准 `origin/main@92eab65f`，审查提交 `feat/marker-detection@70ab685b`。当前文档只记录复现与计划。项目未上线，无需升级、迁移和兼容逻辑。
- Rust 2024。每个数据库使用独立读池和唯一 writer，事务内复核所有权和版本。禁止嵌套 writer、持锁跨 await 或文件及网络 IO。每个生产文件最多 800 行，每个生产函数最多 120 行，单个测试文件最多 3000 行。
- 插件不使用密钥。保留包与资产 SHA-256 校验、管理员鉴权、按包授权、权限检查与宿主管理的 Site 凭据隔离。
- 在允许本机回环和子进程的环境运行。以下任务共用测试补丁，先在仓库根目录应用一次。诊断在隔离副本使用当前提交的 Cargo 依赖产物和 `rustc --test` 各执行两轮。实施时通过已注册的 `api_suite_4` 运行。

## Review Focus

1. 发布后提交前、提交后确认前恰逢 60 秒周期恢复，仍由前台完成转换。
2. 发布期间前台被取消，仍在执行的阻塞工作结束后才允许恢复接手。
3. 临时文件已经写好但调用方尚未接收结果，取消应回收本次创建的文件，不能误删同名替换文件。
4. Subscribe 短暂写失败或已更新但未结清，旧文件应受到保护，重复执行不修改评分。
5. 目标换版、旧路径被占用或本地播放尚未结束，不能把订阅事实绑定到无关文件，也不能误删原片。

---

## 复现准备

- [ ] 核对测试文件 [`crates/api/tests/strm_transition.rs`](../../../crates/api/tests/strm_transition.rs)，只在尚未加入附录用例时执行。先检查补丁，再应用到工作区。

```sh
plan="docs/superpowers/plans/2026-12-27-marker-detection-review-70ab685b-strm.md"
extract_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_review_tests | git apply --check --whitespace=error - &&
    extract_review_tests | git apply --whitespace=error -
```

## 文件与责任

- [`crates/api/src/strm_transition.rs:238`](../../../crates/api/src/strm_transition.rs#L238) 负责编排。新增 `crates/api/src/strm_transition/ownership.rs` 管理运行中的转换。[`crates/api/src/strm_transition/recovery.rs:238`](../../../crates/api/src/strm_transition/recovery.rs#L238) 区分活动转换和可接手记录。
- [`crates/api/src/strm_transition/staged_file.rs:36`](../../../crates/api/src/strm_transition/staged_file.rs#L36) 管理临时文件，[`crates/api/src/strm_transition.rs:67`](../../../crates/api/src/strm_transition.rs#L67) 管理清理责任。把所有权交接延伸到阻塞任务返回之前。
- [`crates/store/src/library_write/strm_transition/intent.rs:404`](../../../crates/store/src/library_write/strm_transition/intent.rs#L404) 与 [`crates/store/src/library_write/strm_transition/fact_rewrites.rs:22`](../../../crates/store/src/library_write/strm_transition/fact_rewrites.rs#L22) 负责持久化。[`crates/store/src/pending_file_deletions/connection.rs:74`](../../../crates/store/src/pending_file_deletions/connection.rs#L74) 和 [`crates/api/src/http/file_delete.rs:298`](../../../crates/api/src/http/file_delete.rs#L298) 负责删除准入。测试均放入现有 [`crates/api/tests/strm_transition.rs`](../../../crates/api/tests/strm_transition.rs)。

### Task 1 · P2 · 周期恢复撤销正在发布的转换

**Interfaces:** 保持 `replace_with_strm`、`recover_pending_strm_transitions` 的外部签名。新增进程内 `TransitionOwners::try_acquire(&self, id: &str) -> Option<TransitionLease>`。令牌可克隆，最后一个持有者退出才释放，同一数据目录和转换 ID 共用登记表。

**实测**　通过现有发布后测试入口，在硬链已可见且尚未提交时调用生产恢复入口。现场有一个 staged 记录。恢复删除目标和记录，前台返回 `NotFound("strm transition …")`，账本仍指向 MKV。[`crates/api/src/job_loop.rs:345`](../../../crates/api/src/job_loop.rs#L345) 每 60 秒执行同一恢复逻辑。[`crates/api/src/plugins/process/action_consumer.rs:484`](../../../crates/api/src/plugins/process/action_consumer.rs#L484) 只对 Busy 和 IO 延后处理，NotFound 会进入拒绝分支。复现直接验证到转换返回值，插件回执为代码路径推断。

- [ ] 运行下列用例，确认错误为 NotFound 且目标消失。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_70_active_publish --test-threads=4
```

- [ ] 在 [`crates/api/src/management/state.rs:38`](../../../crates/api/src/management/state.rs#L38) 的共享服务或 Store 共享状态中保存登记表，使用短临界区完成尝试认领和释放。可用弱引用保存令牌，释放时按相同实例条件移除，防止旧令牌析构误删后来的所有者。令牌不能持有 MutexGuard。不要用记录年龄区分活动和中断。
- [ ] 在 [`crates/api/src/strm_transition.rs:471`](../../../crates/api/src/strm_transition.rs#L471) 首次登记前取得令牌，保留至确认或撤回结束。传给可能在 future 取消后继续的登记、发布、提交、清理和确认闭包。每个闭包持有独立克隆直到退出。任务取消时，无需等同一请求重来才允许恢复。
- [ ] 在 [`crates/api/src/strm_transition/recovery.rs:238`](../../../crates/api/src/strm_transition/recovery.rs#L238) 逐条尝试认领。忙时跳过，成功后通过 Library 读池重读当前记录，避免拿旧列表里 staged 的快照撤销已确认转换。恢复期间也持有令牌。建议结构如下，`read_pending_transition` 是需在 [`crates/store/src/library_write/strm_transition/intent.rs:215`](../../../crates/store/src/library_write/strm_transition/intent.rs#L215) 现有读取逻辑上提供的按 ID 读接口。

```rust
let Some(_lease) = owners.try_acquire(&candidate.transition_id) else {
    continue;
};
let Some(item) = state.store.read_pending_transition(&candidate.transition_id)? else {
    continue;
};
match item.phase {
    PendingStrmPhase::Staged => recover_staged(state, &item)?,
    PendingStrmPhase::Committed => recover_committed(state, &item)?,
}
```

- [ ] 将原有两个恢复分支提取为上面的函数。发生暂时 IO 故障时保留意图。前台 [`crates/api/src/strm_transition.rs:464`](../../../crates/api/src/strm_transition.rs#L464) 的撤回也按同一规则先完成身份核验及清理，再结清 staged 记录。不得回滚被其他文件或已提交账本占用的路径。
- [ ] 补测重点 1、2。使用已发布屏障和提交后屏障，检查前台完成、活动播放保护和账本版本。另测前台取消、两个恢复任务同时运行、清理中断后重试，以及重新打开 Store 后无活动令牌的真实遗留记录。重跑本节用例并核对旧的 staged 恢复测试，暂存本任务。

### Task 2 · P2 · 取消准备中的请求会遗留包含播放地址的临时文件

**Interfaces:** 在 [`crates/api/src/strm_transition.rs:198`](../../../crates/api/src/strm_transition.rs#L198) 让 `prepare_disk_temp` 成功返回 `(LocalFileIdentity, PreparedStrm, TempStrmGuard)`，沿 [`crates/api/src/strm_transition.rs:385`](../../../crates/api/src/strm_transition.rs#L385) 将守卫移交给 `execute_registered_transition`。临时文件的身份验证继续调用 [`crates/api/src/strm_transition/staged_file.rs:137`](../../../crates/api/src/strm_transition/staged_file.rs#L137) 的 `cleanup_owned_temp`。

**实测**　手动轮询真实转换 future，确认同目录已有完整播放地址且数据库尚无 pending 记录后丢弃 future。恢复后原片仍在，最终路径未出现，但 `.Movie.strm.<id>.tmp` 仍存在。当前守卫在接收阻塞任务的结果后才创建，取消可落在二者之间。上轮用例覆盖的是更晚的等待 writer 阶段。

- [ ] 执行用例。修复前应只命中一项，失败信息包含 leftovers 路径。用例只读取本地夹具，不向播放地址发起网络请求。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_70_cancel_prepared --test-threads=4
```

- [ ] 在阻塞任务中成功创建临时文件后立即建立唯一守卫。第二次核验失败或结果未被异步调用方接收时，返回值析构也能安排清理。避免守卫在完全没有异步运行时的路径丢失清理责任。

```rust
let prepared = prepare_temp_strm(transition_id, strm_path, strm_url)?;
let guard = TempStrmGuard::new(&prepared);
verified_local_source(old_path, expected_version, expected_size_bytes)?;
Ok((local_id, prepared, guard))
```

- [ ] 取消执行函数内部重新创建守卫的逻辑。登记成功后才调用 `disarm`，让持久记录接手清理。若取消与登记提交同时发生，允许恢复幂等处理已经消失的临时文件。避免两个分支各自无条件 unlink。
- [ ] 对清理错误记录转换 ID、文件路径和错误类别，不打印播放地址。目标被替换时保护外部文件。将附录的轮询条件在长期回归中替换为准备完毕的通知屏障，覆盖重点 3，额外验证没有最终目标、没有遗留意图、可以正常重投。
- [ ] 重跑本节和 `review_fcd_cancelled_publish`，所有阶段应通过。检查真实文件状态后暂存本任务。

### Task 3 · P2 · 订阅路径更新失败后删除原片，目标换版又清掉待办

**Interfaces:** 在 [`crates/store/src/schema/v1/library.sql:548`](../../../crates/store/src/schema/v1/library.sql#L548) 定义待办与具体删除意图的关联。Subscribe 继续使用 [`crates/store/src/ledger.rs:205`](../../../crates/store/src/ledger.rs#L205) 的 `rewrite_fact_paths`。在 [`crates/api/src/strm_transition/recovery.rs:204`](../../../crates/api/src/strm_transition/recovery.rs#L204) 内区分已完成、等待重试、需要复核三种结果。只有确认更新已完成或旧事实已不再属于这次转换才可以移除对应待办。

**实测**　确认转换时用 SQLite 触发器仅拒绝订阅事实的更新。待办已登记，执行公开删除队列入口后 MKV 仍被删除。随后同一 file_id 的 STRM 更换播放地址并通过 `replace_file_source` 登记新版。解除写入故障并恢复两次后，旧路径事实 1 条、改写待办 0 条、原片不存在。[`crates/api/src/strm_transition/recovery.rs:224`](../../../crates/api/src/strm_transition/recovery.rs#L224) 的版本检查跳过了改写，后续却无条件结清。

- [ ] 运行以下用例，命中一项并复现 `old missing, stale=1, pending rewrites=0`。实施时拆成删除前置条件和目标换版两项长期用例，避免只保护旧文件就掩盖待办丢失。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_70_delete_before_rewrite --test-threads=4
```

- [ ] 在 Library 确认事务内让待办保存本次排入的唯一 deletion_id，没有删除需求时为空。沿用现有删除 ID 的类型和唯一性，添加针对非空值的索引。由入队函数返回 ID，避免按旧路径猜测归属。不要阻塞同路径后来的无关删除操作。
- [ ] 在 [`crates/store/src/pending_file_deletions/connection.rs:161`](../../../crates/store/src/pending_file_deletions/connection.rs#L161)、[`crates/store/src/pending_file_deletions/connection.rs:337`](../../../crates/store/src/pending_file_deletions/connection.rs#L337) 和 [`crates/store/src/pending_file_deletions/connection.rs:353`](../../../crates/store/src/pending_file_deletions/connection.rs#L353) 的单路径、批量以及删除前复查中，统一排除仍有路径待办的删除意图。示例条件中的 `d` 指当前删除行。等待路径改写不消耗物理删除的失败预算。

```sql
AND NOT EXISTS (
    SELECT 1 FROM pending_strm_fact_rewrites AS r
    WHERE r.deletion_id = d.deletion_id
)
```

- [ ] 在 [`crates/api/src/strm_transition.rs:293`](../../../crates/api/src/strm_transition.rs#L293) 的前台与周期任务中共用处理函数。匹配时通过一个 Library 快照验证文件 ID、Media、路径、FileVersion 和原路径是否被复用，再单独执行 Subscribe 条件更新。更新 path 与 path_key，保留评分。写忙或读失败时保留待办并继续处理其他独立记录，避免一条失败挡住整批。
- [ ] 目标换版、移除或原路径被复用时，禁止直接覆盖旧事实。先撤销旧版本的物理删除许可，持久登记路径复核。核对 [`crates/api/src/subscribe_coverage_review/path_registration.rs:265`](../../../crates/api/src/subscribe_coverage_review/path_registration.rs#L265) 在无发布记录时的处理，检查对应订阅和实际单集覆盖。对仍属本次转换的旧事实安全改写，失去覆盖的按原订阅政策复核，无法证明归属则保留待办。禁止在同一事务中获取两个库的 writer。
- [ ] 成功后按转换 ID、目标版本和 deletion_id 条件结清，释放匹配的删除。Subscribe 已提交、Library 结清失败时，重放须识别已迁移事实。删除前继续执行播放会话、目标身份和原路径复用保护。
- [ ] 覆盖重点 4、5。分别验证暂时失败但目标未变时原片保留，成功后事实指向 STRM 且评分仍为 88，原片才允许清理。目标变更时核对复核完成后的最终事实或明确撤销结果。再测重放、同名新文件、活动播放及不同订阅互不阻塞。重跑本节并暂存本任务。

## 验收

- [ ] 以下 STRM、播放会话和插件代理用例全部通过。确认测试目录无多余临时文件，无新产生的未决转换，除明确等待复核的用例外无未结清意图。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 --test jellyfin -- strm_transition:: process_plugin_proxy:: event_sources:: --test-threads=4
```

- [ ] 两份方案全部实施后统一执行下列检查。全量套件使用独占槽位，只运行一次。全部通过后在当前分支按任务提交实现与测试，文档本地保留，不推送。

```sh
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py cargo clippy -j4 --all-targets -- -D warnings
python3 scripts/with-build-lock.py --exclusive cargo test -j8 --workspace --no-fail-fast -- --test-threads=8
git diff --check
git diff --cached --check
```

## 附录 · 已运行的复现测试

<details>
<summary>展开测试补丁</summary>

```diff
diff --git a/crates/api/tests/strm_transition.rs b/crates/api/tests/strm_transition.rs
--- a/crates/api/tests/strm_transition.rs
+++ b/crates/api/tests/strm_transition.rs
@@ -1891,3 +1891,133 @@
         (expected_strm, expected_key, 88)
     );
 }
+#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
+async fn review_70_active_publish() {
+    let fix = PresenceFixture::new();
+    let rel = "InFlight/Movie.mkv";
+    let (lib, fid, old, _, size) = seed_local_movie(&fix, rel, false);
+    let req = current_req(&fix, lib, rel, STRM_URL.into(), false, Some(size));
+    let state = fix.state.clone();
+    let dest = old.with_extension("strm");
+    let published = dest.clone();
+    let result = api::strm_transition::replace_with_strm_after_publish_for_test(
+        &fix.state, req, move || {
+            assert!(published.is_file());
+            assert_eq!(state.store().list_pending_strm_transitions().unwrap().len(), 1);
+            api::strm_transition::recover_pending_strm_transitions(&state).unwrap();
+        },
+    ).await;
+    let row = fix.state.store().file_coverage_by_id(fid).unwrap().unwrap();
+    assert!(result.is_ok() && dest.is_file() && row.file.path == dest,
+        "result={result:?}, dest_exists={}, ledger={:?}", dest.exists(), row.file.path);
+    assert!(old.is_file());
+}
+
+#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
+async fn review_70_cancel_prepared() {
+    use std::time::Duration;
+    let fix = PresenceFixture::new();
+    let rel = "CancelledPrep/Movie.mkv";
+    let (lib, _, old, _, size) = seed_local_movie(&fix, rel, false);
+    let req = current_req(&fix, lib, rel, STRM_URL.into(), false, Some(size));
+    let private_files = || {
+        std::fs::read_dir(old.parent().unwrap()).unwrap()
+            .map(|e| e.unwrap().path())
+            .filter(|p| p.extension().is_some_and(|ext| ext == "tmp"))
+            .collect::<Vec<_>>()
+    };
+    let mut request = Box::pin(replace_with_strm(&fix.state, req));
+    for _ in 0..50 {
+        assert!(futures_util::poll!(request.as_mut()).is_pending());
+        tokio::time::sleep(Duration::from_millis(30)).await;
+        if !private_files().is_empty() {
+            break;
+        }
+    }
+    let before = private_files();
+    assert_eq!(before.len(), 1);
+    assert_eq!(std::fs::read(&before[0]).unwrap(), STRM_URL.as_bytes());
+    assert!(fix.state.store().list_pending_strm_transitions().unwrap().is_empty());
+    drop(request);
+    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
+    for _ in 0..50 {
+        if private_files().is_empty() {
+            break;
+        }
+        tokio::time::sleep(Duration::from_millis(20)).await;
+    }
+    assert!(old.is_file() && !old.with_extension("strm").exists());
+    assert!(private_files().is_empty(), "leftovers={:?}", private_files());
+}
+
+#[tokio::test]
+async fn review_70_delete_before_rewrite() {
+    // Subscribe write failure retains pending_strm_fact_rewrites; retry updates path/path_key and keeps score.
+    let fix = PresenceFixture::new();
+    let (file_id, mkv_path, target) = committed_for_review(&fix);
+    let store = fix.state.store();
+    let cov = store.file_coverage_by_id(file_id).unwrap().unwrap();
+    let user_id = UserId::new();
+    store
+        .insert_user(&domain::User {
+            id: user_id,
+            login: format!("subc-{user_id}"),
+            enabled: true,
+            role: domain::UserRole::Member,
+        })
+        .unwrap();
+    let sub_db = Connection::open(store.data_dir().join("subscribe.db")).unwrap();
+    sub_db
+        .execute(
+            "INSERT INTO subscribes(id, user_id, media_id, coverage_kind, fetch_mode, filter_id, created_at, updated_at, jobs_sync_generation, lifecycle_epoch)
+             VALUES ('sub-c', ?1, ?2, 'work', 'auto', 'default', 100, 100, 'gen-c', 1)",
+            params![user_id.to_string(), cov.file.media_id.to_string()],
+        )
+        .unwrap();
+    let mkv_str = mkv_path.to_string_lossy().into_owned();
+    let mkv_key = store.recorded_path_key(&mkv_str);
+    sub_db
+        .execute(
+            "INSERT INTO subscribe_facts(subscribe_id, season, episode, score, path, path_key)
+             VALUES ('sub-c', -1, -1, 88, ?1, ?2)",
+            params![mkv_str, mkv_key],
+        )
+        .unwrap();
+    sub_db
+        .execute_batch(
+            "CREATE TRIGGER fail_fact_rewrite BEFORE UPDATE ON subscribe_facts
+             BEGIN SELECT RAISE(ABORT, 'subscribe busy'); END;",
+        )
+        .unwrap();
+    drop(sub_db);
+
+    assert!(api::strm_transition::recover_pending_strm_transitions(&fix.state).is_err());
+    assert_eq!(store.list_pending_strm_fact_rewrites(10).unwrap().len(), 1);
+    api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
+    assert!(target.is_file());
+    let current = store.resolve_strm_transition_target(
+        cov.file.library_id, None, "RecoverStaged/Movie.strm"
+    ).unwrap();
+    assert_eq!(current.file.file_id, file_id);
+    let scope = store::library_write::WriteScope {
+        library_id: cov.file.library_id,
+        config_revision: current.config_revision,
+    };
+    std::fs::write(&target, b"https://example.invalid/new-playback-location").unwrap();
+    let obs = library::observe_source(&target).unwrap();
+    let new_version = store.replace_file_source(
+        &scope, file_id, &current.file.version, &obs, 5000
+    ).unwrap();
+    assert_ne!(new_version, current.file.version);
+    let db = Connection::open(store.data_dir().join("subscribe.db")).unwrap();
+    db.execute_batch("DROP TRIGGER fail_fact_rewrite").unwrap();
+    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
+    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
+    let remaining = store.list_pending_strm_fact_rewrites(10).unwrap().len();
+    let stale: i64 = db.query_row(
+        "SELECT count(*) FROM subscribe_facts WHERE subscribe_id='sub-c' AND path=?1",
+        [&mkv_str], |r| r.get(0)
+    ).unwrap();
+    assert!(mkv_path.exists() || stale == 0 || remaining > 0,
+        "old missing, stale={stale}, pending rewrites={remaining}");
+}
```

</details>
