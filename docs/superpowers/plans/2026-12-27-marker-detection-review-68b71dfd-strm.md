# STRM 并发认领、临时缺失恢复与取消测试 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 消除同一转换 ID 竞争时的死锁。目标暂时离线后恢复原版本时仍能完成订阅路径更新。取消场景的测试只等待本次请求的进度。

**Architecture:** 认领登记表在临界区内只查看弱引用状态。路径更新区分短暂缺失和已确认的所有权变化。取消回归通过请求自己的同步点协调。

**Tech Stack:** Rust 2024、parking_lot、Tokio、SQLite、Cargo 集成测试。

**Spec:** [`docs/plugins/process-plugins.md:501`](../../../docs/plugins/process-plugins.md#L501)、[`docs/adr/0008-sqlite-system-of-record.md`](../../../docs/adr/0008-sqlite-system-of-record.md)、[`docs/superpowers/plans/2026-12-27-marker-detection-review-70ab685b-strm.md`](../../../docs/superpowers/plans/2026-12-27-marker-detection-review-70ab685b-strm.md)。

## Global Constraints

- 审查范围 `origin/main@92eab65f...feat/marker-detection@68b71dfd`。项目未上线，直接更新现有实现和初始定义，无需迁移或兼容逻辑。以下均为待实施步骤。
- Rust 2024。每库一个 writer，读走对应读池，写入事务内复查版本和准入。不嵌套 writer，不持锁跨异步等待、网络或文件 IO。生产文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。
- 插件不使用密钥。保留包与资产 SHA-256、管理员鉴权、按包授权、权限检查与 Site 凭据隔离。媒体信息 worker 与远程读取并发默认各 1，可调 1–8，间隔默认 500 ms，可调 0–60000 ms。
- 在允许本机回环监听的环境验证，普通测试最多同时两组。临时文件放在 `/tmp` 并在用后删除。复现使用隔离副本与本提交 Cargo 构建产物，通过 `rustc --test` 编译新增诊断。落地时使用仓库已注册的 Cargo 测试入口。

## Review Focus

1. 最后一个前台令牌和后台认领检查同时结束，两个线程都能继续工作。
2. 新旧令牌交接、不同 ID 和并行恢复互不影响，同一时刻只有一方能处理同一份意图。
3. 订阅写失败后目标暂时缺失，原版本恢复后改写路径并保留评分。
4. 目标换版、删除、Media 改变或旧路径被复用时，不迁移无关事实，也不删除替换文件。
5. 取消时还有独立请求等待 Library writer，测试仍能验证自己的临时文件、最终文件和重投结果。

---

## 复现准备

- [ ] 从仓库根目录给 [`crates/api/tests/strm_transition.rs`](../../../crates/api/tests/strm_transition.rs) 追加附录中的测试。只应用一次。若当前文件与审查版本有冲突，先核对用例是否已存在。

```sh
plan="docs/superpowers/plans/2026-12-27-marker-detection-review-68b71dfd-strm.md"
extract_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_review_tests | git apply --check --whitespace=error - &&
    extract_review_tests | git apply --whitespace=error -
```

### Task 1 · P1 · 同一转换 ID 竞争时可自锁

**Files:** [`crates/api/src/strm_transition/ownership.rs:30`](../../../crates/api/src/strm_transition/ownership.rs#L30)、[`crates/api/src/strm_transition/ownership.rs:44`](../../../crates/api/src/strm_transition/ownership.rs#L44)。调用方为 [`crates/api/src/strm_transition.rs:563`](../../../crates/api/src/strm_transition.rs#L563) 和 [`crates/api/src/strm_transition/recovery.rs:366`](../../../crates/api/src/strm_transition/recovery.rs#L366)。长期回归复用 [`crates/api/tests/strm_transition.rs:1895`](../../../crates/api/tests/strm_transition.rs#L1895) 的发布后入口。

**Interfaces:** 保留 `TransitionOwners::try_acquire(self: &Arc<Self>, id: &str) -> Option<TransitionLease>`。令牌可由尚未结束的阻塞任务持有，最后一个持有者退出后才能重新认领。

**实测**　直接编译本次提交原样的 ownership.rs。4 个线程各竞争 50,000 次，同 ID 两轮分别停在 2,892 和 2,532 次，连续一秒没有线程推进。不同 ID 对照均完成 200,000 次。隔离副本只把获取临时强引用改为检查 strong_count 后，两轮同 ID 与不同 ID 均完成。该诊断验证了登记表的并发行为，未在真实媒体服务中触发死锁。

**原因**　持有 active 锁期间，`Weak::upgrade` 临时增加一个强引用。若前台此时释放最后一个外部令牌，则条件表达式结束时临时引用成为最后一个持有者。销毁它会同步进入 `LeaseInner::drop`，再次申请当前线程已持有的非可重入锁。登记表由所有转换共享，后续无关转换也可能阻塞。

- [ ] 先运行本节的隔离诊断，确认同 ID 停滞、不同 ID 对照通过。以下程序仅用于定位，避免将依赖线程调度的压力测试合并到常规套件。

<details>
<summary>独立并发诊断源码与运行命令</summary>

```rust
#[path="./crates/api/src/strm_transition/ownership.rs"]
mod ownership;
use std::sync::{Arc, Barrier, mpsc, atomic::{AtomicUsize,Ordering}};
use std::time::Duration;
fn exercise(shared: bool) {
    let owners = Arc::new(ownership::TransitionOwners::new());
    let barrier = Arc::new(Barrier::new(4));
    let (tx, rx) = mpsc::channel();
    let progress = Arc::new(AtomicUsize::new(0));
    for i in 0..4 {
        let (owners, barrier, tx, count) = (owners.clone(), barrier.clone(), tx.clone(), progress.clone());
        std::thread::spawn(move || {
            let id = if shared { "same".into() } else { i.to_string() };
            barrier.wait();
            for _ in 0..50_000 {
                let lease = owners.try_acquire(&id);
                drop(lease);
                count.fetch_add(1, Ordering::Relaxed);
            }
            tx.send(()).unwrap();
        });
    }
    for _ in 0..4 {
        loop {
            let last = progress.load(Ordering::Relaxed);
            if rx.recv_timeout(Duration::from_secs(1)).is_ok() { break; }
            assert_ne!(last, progress.load(Ordering::Relaxed), "all contenders stopped at {last}");
        }
    }
    assert_eq!(progress.load(Ordering::Relaxed), 200_000);
}
#[test]
fn review_68_ownership_progress() { exercise(true); }
#[test]
fn review_68_distinct_control() { exercise(false); }
```

在仓库根目录执行以下整段命令。脚本提取本节唯一的 Rust 围栏并复制被测模块，退出时仅清理自建临时目录。预期修复前退出非零。

```sh
set -eu
work=$(mktemp -d /tmp/cm-owner.XXXXXXXX)
trap 'rm -r -- "$work"' EXIT
plan=docs/superpowers/plans/2026-12-27-marker-detection-review-68b71dfd-strm.md
sed -n '/^```rust$/,/^```$/p' "$plan" | sed '1d;$d' > "$work/check.rs"
mkdir -p "$work/crates/api/src/strm_transition"
cp crates/api/src/strm_transition/ownership.rs "$work/crates/api/src/strm_transition/"
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 --no-run --message-format=json > "$work/build.json"
python3 scripts/with-build-lock.py python3 - "$work" <<'PY'
import json, subprocess, sys
from pathlib import Path
d = Path(sys.argv[1])
deps = d / 'deps'
deps.mkdir()
for line in (d / 'build.json').read_text().splitlines():
    if not line.startswith('{'):
        continue
    msg = json.loads(line)
    for file in msg.get('filenames', []):
        p = Path(file)
        if p.suffix not in ('.rlib', '.dylib', '.so'):
            continue
        if not (deps / p.name).exists():
            (deps / p.name).symlink_to(p)
        if msg['target']['name'] == 'parking_lot' and p.suffix == '.rlib':
            parking = p
subprocess.run(['rustc', '--test', '--edition=2024', str(d / 'check.rs'),
    '-L', 'dependency=' + str(deps), '--extern', 'parking_lot=' + str(parking),
    '-o', str(d / 'check')], check=True)
sys.exit(subprocess.run([str(d / 'check'), '--test-threads=4'], timeout=30).returncode)
PY
```

</details>

- [ ] 通过 `replace_with_strm_after_publish_for_test` 和 `recover_pending_strm_transitions` 增加长期行为回归。两个独立请求分别使用同 ID 的恢复检查和另一个文件的转换作为对照。让恢复检查与前台结束重叠。测试主进程以有界子进程运行场景，超时应终止并回收子进程，避免死锁拖住整个套件。断言前台完成、每个账本只推进一次、无遗留意图，重放返回 Duplicate。
- [ ] 在持锁检查处做以下最小修改。计数为正时保守跳过本轮。计数为零时旧弱引用不能再升级，可以登记新实例。验证旧析构不能移除正在使用的新令牌。禁止用扩大超时、递归锁或锁外先查再插替代。

```diff-inline
-        if active.get(id).and_then(Weak::upgrade).is_some() {
+        if active.get(id).is_some_and(|entry| entry.strong_count() > 0) {
             return None;
         }
```

- [ ] 覆盖重点 1、2。复跑隔离诊断及 `review_70_active_publish`、`review_70_strm_controls`。增加取消后阻塞任务仍持有克隆的情况，确认最后一个令牌释放前后台不会回滚。检查通过后只暂存实现和长期测试。

### Task 2 · P2 · 暂时离线的目标恢复后，订阅仍指向旧 MKV

**Files:** [`crates/api/src/strm_transition/recovery.rs:201`](../../../crates/api/src/strm_transition/recovery.rs#L201) 进行归属判断。[`crates/store/src/library_write/strm_transition/fact_rewrites.rs:90`](../../../crates/store/src/library_write/strm_transition/fact_rewrites.rs#L90) 保存和读取待办。[`crates/api/src/subscribe_coverage_review.rs:69`](../../../crates/api/src/subscribe_coverage_review.rs#L69) 与 [`crates/api/src/subscribe_coverage_review/path_registration.rs:321`](../../../crates/api/src/subscribe_coverage_review/path_registration.rs#L321) 处理通用路径复核。测试见 [`crates/api/tests/strm_transition.rs`](../../../crates/api/tests/strm_transition.rs) 附录用例。

**Interfaces:** 在 recovery.rs 增加内部 `RewriteDisposition`，区分 `Completed` 和 `Deferred`。`process_one_fact_rewrite` 返回 `Result<RewriteDisposition, store::StoreError>`。保持公开 `drain_strm_fact_rewrites` 只统计已结清数量。

**实测**　首次更新订阅时通过 SQLite 触发器模拟失败，确认有一个持久待办。暂时移开 STRM，再用公开的 `apply_ledger_presence` 将其标记 Missing。恢复逻辑清掉待办。把同一文件放回并恢复 Present，确认版本未变，连续恢复两次后，评分为 88 的事实仍指向旧 MKV。旧文件在这个场景受到保护，实际问题是路径改写丢失。

- [ ] 运行新增用例。修复前应命中一项，在 `pending_offline=0`、实际 MKV 路径与预期 STRM 路径处失败。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_68_offline_rewrite --test-threads=4
```

- [ ] 提取身份判断，将 file_id 对应行、Media、Published、目标路径、FileVersion 与 presence 分开。若原路径未复用且目标身份、版本相同，仅 presence 为 Missing 或 Unknown，返回 Deferred，不进入撤销及结清分支。保留删除与待办之间的关联，继续阻止物理删除。
- [ ] 原版本恢复 Present 后，按现有旧路径条件改写 path 和 path_key，保留原评分。若仍有本地播放继续等待。发生版本或归属变化时按实际覆盖重新核实，先撤销不适用的物理删除。只有已改写、旧事实已不存在，或明确交接给可继续追踪该事实的持久复核任务时才允许结清。`recover_sync` 可能在另一轮运行中返回 `Ok(0)`，其返回值无法证明当前项已经完成。
- [ ] 在 [`crates/api/src/strm_transition/recovery.rs:267`](../../../crates/api/src/strm_transition/recovery.rs#L267) 区分已完成、延期和错误。避免前 64 条长期离线任务占住整页。建议为待办增加下次可执行时间，在 [`crates/store/src/schema/v1/library.sql:548`](../../../crates/store/src/schema/v1/library.sql#L548) 的初始定义和 Store 查询一起更新。保证后续就绪项可执行，目标恢复时可立即唤醒或按现有每分钟调度重试。按 transition_id 和版本条件更新，避免旧快照覆盖新进度。
- [ ] 覆盖重点 3、4。断言离线时原片仍在、待办为 1、已完成数为 0。恢复后核对 path、path_key、评分 88、待办清零及重复执行。补测换版、复用旧路径、删除目标、其他复核正在运行和超过一页的离线项。重跑本节及 `review_70_delete_before_rewrite`，暂存本任务。

### Task 3 · P3 · 取消回归用例依赖整个 Library 写等待队列清空

**Files:** [`crates/api/tests/strm_transition.rs:1694`](../../../crates/api/tests/strm_transition.rs#L1694)、[`crates/store/src/writers.rs:138`](../../../crates/store/src/writers.rs#L138)、[`crates/api/src/strm_transition.rs:579`](../../../crates/api/src/strm_transition.rs#L579)。

**Interfaces:** 优先在测试中控制该夹具的后台 worker 和写入屏障。若需要新同步点，沿用 [`crates/api/src/strm_transition.rs:245`](../../../crates/api/src/strm_transition.rs#L245) 的 TransitionHooks，在登记任务结束时发送本次请求的独立通知，公开业务请求和回执保持不变。

**实测**　组合运行时，`review_fcd_cancelled_publish` 两次在第 1731 行等待 `writer_waiters(Db::Library)` 归零超时。只跑这组取消用例 2 项通过，只跑 STRM 模块 29 项也均通过。计数器覆盖同一个 Store 的所有 Library 等待者。尚未定位是哪一个后台任务占用等待队列，不能据此断言线上取消失败，也没有证据把它与任务 1 的自锁归为同一根因。

- [ ] 先运行下面的组合命令和单模块对照，记录超时行、等待者数、当前请求的状态与文件。用独立的第二个 Library 写请求模拟同时排队，确认全局计数不代表该转换是否退出。不要延长 3 秒超时。
- [ ] 在测试夹具中隔离无关的后台 worker。用本次请求的登记屏障确认已经开始等写入，再取消并等待请求自身退出。释放占位 writer，等待本次注册闭包明确结束，清理过程随后可调用恢复入口。全局等待者计数只能作为诊断信息。
- [ ] 覆盖重点 5。检查原片字节未变、无孤立临时文件或最终文件、同一请求可重新执行。保留对外部同名文件的保护测试。组合与单模块至少各重复两次，确认通过后单独暂存测试修订。

## 验收

- [ ] 在支持本地回环及子进程的环境运行。检查失败用例和新增断言实际命中，组合运行不得再次在取消等待处超时。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- strm_transition:: --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 --test jellyfin --test marker_late_intro_capture --test library_media_info_refresh --no-fail-fast -- strm_transition:: process_plugin_proxy:: process_plugin_supervisor:: event_sources:: review_1d_outro playback_deadline episode_admission:: decoupled_queues:: --test-threads=4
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
diff --git a/crates/api/tests/strm_transition.rs b/crates/api/tests/strm_transition.rs
--- a/crates/api/tests/strm_transition.rs
+++ b/crates/api/tests/strm_transition.rs
@@ -2162,3 +2162,80 @@
         .unwrap();
     assert_eq!((p, sc), (target2.to_string_lossy().into_owned(), 88));
 }
+
+#[tokio::test]
+async fn review_68_offline_rewrite() {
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
+             VALUES ('d4848a6b-42f8-4b43-8692-22fcd69621f2', ?1, ?2, 'work', 'auto', 'default', 100, 100, 'gen-c', 1)",
+            params![user_id.to_string(), cov.file.media_id.to_string()],
+        )
+        .unwrap();
+    let mkv_str = mkv_path.to_string_lossy().into_owned();
+    let mkv_key = store.recorded_path_key(&mkv_str);
+    sub_db
+        .execute(
+            "INSERT INTO subscribe_facts(subscribe_id, season, episode, score, path, path_key)
+             VALUES ('d4848a6b-42f8-4b43-8692-22fcd69621f2', -1, -1, 88, ?1, ?2)",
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
+    let offline = target.with_extension("offline");
+    std::fs::rename(&target, &offline).unwrap();
+    let result = store.apply_ledger_presence(
+        &[store::LedgerPresenceObservation {
+            observed_source: None,
+            path_key: cov.path_key.clone(),
+            file: cov.clone(),
+            missing_at: None,
+            presence: domain::FilePresence::Missing,
+        }], store::LedgerPresenceMode::Verify, 9000
+    ).unwrap();
+    assert_eq!(result.missing, 1);
+    let sub_db = Connection::open(store.data_dir().join("subscribe.db")).unwrap();
+    sub_db.execute_batch("DROP TRIGGER fail_fact_rewrite").unwrap();
+    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
+    let pending_offline = store.list_pending_strm_fact_rewrites(10).unwrap().len();
+    std::fs::rename(&offline, &target).unwrap();
+    assert!(store.clear_ledger_missing(&target.to_string_lossy()).unwrap());
+    let restored = store.file_coverage_by_id(file_id).unwrap().unwrap();
+    assert_eq!(restored.file.version, cov.file.version);
+    assert_eq!(restored.file.presence, domain::FilePresence::Present);
+    for _ in 0..2 {
+        api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
+    }
+    let (actual, score): (String, i64) = sub_db.query_row(
+        "SELECT path, score FROM subscribe_facts WHERE subscribe_id='d4848a6b-42f8-4b43-8692-22fcd69621f2'",
+        [], |r| Ok((r.get(0)?, r.get(1)?))
+    ).unwrap();
+    assert_eq!(score, 88);
+    assert_eq!(actual, target.to_string_lossy(), "pending_offline={pending_offline}");
+}
```

</details>
