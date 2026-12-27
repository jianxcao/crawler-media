# STRM 重放确认、订阅路径更新与遗留转换清理 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 防止未确认的 STRM 转换提前被当作成功。确保目标换版并短暂离线后仍能迁移订阅路径，旧任务失败时不阻塞后续任务，文件移除后不再反复处理失去归属的转换。

**Architecture:** 以 Library 的转换记录和文件版本确认转换是否完成。前台只读识别尚未确认的转换，继续由原持有者或后台恢复结算。订阅改写沿用持久待办和独立 Subscribe 事务，通过条件结清、按项延期和删除前复查保证重放安全。

**Tech Stack:** Rust 2024、Tokio、SQLite、rusqlite、Cargo 集成测试。

**Spec:** [`docs/plugins/process-plugins.md:501`](../../../docs/plugins/process-plugins.md#L501)、[`docs/adr/0008-sqlite-system-of-record.md`](../../../docs/adr/0008-sqlite-system-of-record.md)、[`docs/adr/0012-library-removal.md`](../../../docs/adr/0012-library-removal.md)、[`docs/superpowers/plans/2026-12-27-marker-detection-review-68b71dfd-strm.md`](../../../docs/superpowers/plans/2026-12-27-marker-detection-review-68b71dfd-strm.md)。

## Global Constraints

- 基准 `origin/main@92eab65f`，目标 `feat/marker-detection@f7e618b8`。本文件只记录审查结果与待实施步骤。项目未上线，无需旧版本迁移、兼容字段或升级逻辑。
- 每库一个 writer，读取使用对应读池。写入只持有目标库短事务，复核文件、版本、权限和操作归属。禁止嵌套数据库 writer、持锁跨 await、网络或文件 IO。跨库不假设原子提交。
- 不引入插件密钥。保留包与资产 SHA-256、管理员鉴权、按包授权、权限检查和宿主管理的 Site 凭据隔离。日志避免输出完整播放地址。
- 不改变媒体信息 worker、远程并发默认各 1 和读取间隔默认 500 ms，保留两个并发范围 1–8 与间隔 0–60000 ms。Rust 生产文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。
- 使用允许本地回环和子进程的环境。普通构建最多两组并行，临时文件仅放 `/tmp`，用后清理。所有行为测试使用本地夹具，不连接真实网盘。

## Review Focus

1. 文件已发布但仍可撤回时，另一个相同请求不能提前收到成功回执。
2. 已确认的正常重放仍返回 Duplicate，对外部同名替换文件保持保护。
3. 同一文件先更新 STRM 版本再暂时离线，恢复后应保存正确路径、规范化路径键及原评分。
4. 连续 64 条任务无法结清时，第 65 条无关任务仍有机会完成，失败任务仍可重试。
5. 账本已删除、路径已复用、删除与恢复并发时，不能复活旧文件记录或删除新文件。

---

## 复现准备

四项新增诊断和一项正常对照使用 [`crates/api/tests/strm_transition.rs`](../../../crates/api/tests/strm_transition.rs)，沿用 [`crates/api/tests/api_suite_4.rs`](../../../crates/api/tests/api_suite_4.rs) 的注册。隔离副本中复用目标提交的 Cargo 产物，用 `rustc --test` 编译该模块。两轮结果一致，四项诊断在目标行为断言失败，正常对照通过。以下命令使用仓库正式测试入口。

- [ ] 在仓库根目录执行一次以下命令，核对补丁仅追加测试。若已应用，跳过此步。

```sh
plan="docs/superpowers/plans/2026-12-27-marker-detection-review-f7e618b8-strm.md"
extract_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_review_tests | git apply --check --whitespace=error - &&
    extract_review_tests | git apply --whitespace=error -
```

## 文件分工

- [`crates/api/src/strm_transition.rs:326`](../../../crates/api/src/strm_transition.rs#L326) 编排转换及重放。该文件已有 726 行，可将重复检查和最终复核提取至 `crates/api/src/strm_transition/replay.rs`，避免超过上限。
- [`crates/api/src/strm_transition/recovery.rs:208`](../../../crates/api/src/strm_transition/recovery.rs#L208) 决定待办何时更新、延期或结清。[`crates/store/src/library_write/strm_transition/fact_rewrites.rs:154`](../../../crates/store/src/library_write/strm_transition/fact_rewrites.rs#L154) 管理到期排序与条件写入。
- [`crates/store/src/library_write/strm_transition/intent.rs:311`](../../../crates/store/src/library_write/strm_transition/intent.rs#L311) 负责提交、确认和撤回。[`crates/store/src/ledger_cleanup.rs:24`](../../../crates/store/src/ledger_cleanup.rs#L24) 负责移除文件衍生记录。操作记录与物理文件的清理分别处理。

### Task 1 · P1 · 避免转换确认前错误返回 Duplicate

**Files:** [`crates/store/src/library_write/strm_transition.rs:168`](../../../crates/store/src/library_write/strm_transition.rs#L168)、[`crates/api/src/strm_transition.rs:432`](../../../crates/api/src/strm_transition.rs#L432)、[`crates/api/src/strm_transition/recovery.rs:108`](../../../crates/api/src/strm_transition/recovery.rs#L108)、[`crates/api/src/plugins/process/action_consumer.rs:482`](../../../crates/api/src/plugins/process/action_consumer.rs#L482)。测试见 [`crates/api/tests/strm_transition.rs`](../../../crates/api/tests/strm_transition.rs)。

**Interfaces:** 在 `StrmTransitionLookup` 返回与当前文件一致的 `pending_phase: Option<PendingStrmPhase>`，或用同一 Library 快照包装文件与意图查询。保持 `replace_with_strm` 和插件协议不变。对相同源文件的未决重放返回 `ReplaceWithStrmError::Busy`。

**实测**　使用 Store 公开接口创建 committed 但未确认的转换。用指向相同 URL 的另一个文件替换目标，再重放原请求，得到 `Ok(Duplicate)`。恢复随后发现文件身份不符，账本撤回原 MKV，外部 STRM 仍在。正常确认后重放对照通过。插件消费端会把 Duplicate 映射为终态并尝试写回执及确认，见 [`crates/api/src/plugins/process/action_consumer.rs:311`](../../../crates/api/src/plugins/process/action_consumer.rs#L311)。本次实测到转换返回值和恢复后的账本，未模拟真实插件接收确认。

- [ ] 先运行下面两项。修复前正常对照通过，待确认重放在 Busy 断言失败。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_f7_replay_before_confirmation review_f7_confirmed_control --test-threads=4
```

- [ ] 在 [`crates/store/src/library_write/strm_transition.rs:212`](../../../crates/store/src/library_write/strm_transition.rs#L212) 读取来源版本时按 file_id 一并查询未决阶段。使用同一个读快照，禁止把不同时间的文件和意图拼成一次判断。只检查当前文件，不能因同库其他转换而拒绝重放。
- [ ] 在 [`crates/api/src/strm_transition.rs:337`](../../../crates/api/src/strm_transition.rs#L337) 分支前验证请求文件 ID。有效的相同来源重放若仍处于 staged 或 committed，返回 Busy，保留原持有者和恢复入口的处理权。继续拒绝已明确不匹配的文件或版本。避免在此路径主动调用全库恢复。

```rust
if lookup.pending_phase.is_some() {
    return Err(ReplaceWithStrmError::Busy(
        "STRM transition is awaiting confirmation".into(),
    ));
}
```

- [ ] 对无意图的重放，保持已有 URL 等价规则。在锁外读取目标后，再经读池核对文件 ID、路径、当前版本、发布与在库状态、来源版本和意图。并发改变时重新判断，不能拿旧快照生成成功回执。读取失败保留可重试语义。
- [ ] 覆盖重点 1、2。在 [`crates/api/tests/process_plugin_proxy.rs`](../../../crates/api/tests/process_plugin_proxy.rs) 增加相同动作 ID 的重投测试。未确认时无终态回执、无成功确认。成功确认后重放只补一份回执。回滚后仍可重新执行或按外部占用返回冲突。补测不同 URL、不同来源版本、已恢复的稳定目标及活跃本地播放。
- [ ] 复跑本节两项、`review_70_active_publish` 和插件回执丢失对照。确认前台仍能完成原转换，已确认重放不重复创建文件，单独暂存实现和本任务测试。

### Task 2 · P2 · 换版后离线导致订阅改写丢失

**Files:** [`crates/api/src/strm_transition/recovery.rs:226`](../../../crates/api/src/strm_transition/recovery.rs#L226)、[`crates/store/src/library_write/strm_transition/fact_rewrites.rs:217`](../../../crates/store/src/library_write/strm_transition/fact_rewrites.rs#L217)、[`crates/api/src/subscribe_coverage_review/path_registration.rs:321`](../../../crates/api/src/subscribe_coverage_review/path_registration.rs#L321)、[`crates/store/src/library/connection.rs:283`](../../../crates/store/src/library/connection.rs#L283)、[`crates/store/src/library_write/presence.rs:57`](../../../crates/store/src/library_write/presence.rs#L57)。测试见 [`crates/api/tests/strm_transition.rs`](../../../crates/api/tests/strm_transition.rs)。

**Interfaces:** 复用 `RewriteDisposition::Deferred` 和 `defer_pending_strm_fact_rewrite`。版本变化时撤销原删除资格，保留订阅改写。仍由 `rewrite_fact_paths` 条件更新事实，禁止用通用路径复核的返回值代替迁移证据。

**实测**　SQLite 触发器拒绝首次订阅更新，留下待办。使用 `replace_file_source` 给同一 file_id 的 STRM 登记新版本，再临时移开文件并标为 Missing。移除故障后恢复，待办数变成 0。放回同一新版文件、恢复 Present 并重跑两次后，评分 88 的订阅仍指向旧 MKV。诊断明确校验订阅可被 `get_subscribe` 正常读取。此前仅原版本临时离线的用例仍通过。

- [ ] 执行对照。修复前新增用例应在 `pending_offline=0`、实际路径为 MKV 时失败。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_f7_changed_offline review_68_offline_rewrite review_70_delete_before_rewrite --test-threads=4
```

- [ ] 把暂时离线判断扩大到 Media、文件 ID、目标路径和发布状态一致、旧路径未复用的目标。把 `exact_version` 作为旧删除许可能否保留的判据。不要要求版本必须相同才能保留改写请求。
- [ ] 版本改变且暂时离线时，使用一个短 Library 事务按转换 ID、原目标版本及 deletion_id 条件撤销删除并延期。若待办已经结清则直接退出。避免每分钟无条件重置路径复核代次。原版本离线时继续保留删除保护。参考决策如下。

```rust
if same_identity_target && !is_present && !old_reused {
    if exact_version {
        defer_current_rewrite(state, item, now_ms)?;
    } else {
        revoke_deletion_and_defer(state, item, now_ms)?;
    }
    return Ok(RewriteDisposition::Deferred);
}
```

- [ ] 上述两个内部函数接收 `(&ApiState, &PendingStrmFactRewrite, i64)`，返回 `Result<(), store::StoreError>`。继续使用已有 60 秒离线延期及恢复后立即唤醒。恢复 Present 后，复查当前覆盖关系，走已存在的换版改写分支。旧路径被新文件认领时转专门的路径复核，不得迁移新发布的事实。
- [ ] 在 [`crates/api/src/subscribe_coverage_review.rs:69`](../../../crates/api/src/subscribe_coverage_review.rs#L69) 的通用扫描返回后，不能仅凭旧路径的复核记录消失就判断已迁移。无覆盖且订阅活跃时，复核流程可能无操作完成。结清前须确认旧事实已迁移、已失效或已由明确的持久工作接手。
- [ ] 覆盖重点 3、4。沿用有效 UUID、`search` 和可反序列化的订阅。给原 `review_68_offline_rewrite` 补齐同样的有效夹具，避免 `auto` 或 `default` 解析错误掩盖问题。核对离线时待办数 1，恢复后 path 与 path_key 一致、评分仍为 88、待办清零、旧版本删除许可失效。再测 Unknown、二次换版、重复恢复和旧路径复用。复跑本节并暂存本任务。

### Task 3 · P2 · 一整页错误阻塞后续正常任务

**Files:** [`crates/api/src/strm_transition/recovery.rs:294`](../../../crates/api/src/strm_transition/recovery.rs#L294)、[`crates/store/src/library_write/strm_transition/fact_rewrites.rs:154`](../../../crates/store/src/library_write/strm_transition/fact_rewrites.rs#L154)、[`crates/store/src/schema/v1/library.sql:548`](../../../crates/store/src/schema/v1/library.sql#L548)、[`crates/api/src/job_loop.rs:345`](../../../crates/api/src/job_loop.rs#L345)。测试见 [`crates/api/tests/strm_transition.rs`](../../../crates/api/tests/strm_transition.rs)。

**Interfaces:** 保持 `drain_strm_fact_rewrites(&ApiState) -> Result<usize, store::StoreError>`，每轮最多处理 64 项。增加 Store 内部按旧值条件延期的操作，比较 transition_id、target_version、原 next_retry_at_ms 和 deletion_id。更新时间时使用原有的到期索引。

**实测**　构造 64 个更早到期的待办，并用本地触发器只阻止这些记录结清。第 65 项是真实确认后产生的转换，目标有效且无播放会话。连续调用处理入口三次后仍剩 65 项，正常转换的旧 MKV 因删除保护未释放而滞留。已有测试只覆盖 65 条尚未到期的任务，不能覆盖持续失败的队首。

- [ ] 运行下列命令。先确认首次错误来自测试触发器，随后失败信息应为 `remaining=65, old_exists=true`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_f7_failed_page review_68_strm_controls --test-threads=4
```

- [ ] 读取时以 65 条为探测上限，只处理前 64 条。第 65 条仅用于判断是否有其他就绪项。处理发生错误时，保留原有错误汇总与日志。若有其他就绪页，通过条件更新把失败项延期，继续处理本页独立任务。未溢出一页时保持单项故障后可立即重试，以免影响已有的前台重放和离线恢复。不要删除失败项或解除它的删除保护。若延期本身失败，保留原错误并单独记录延期故障。
- [ ] 建议新增 `Store::defer_failed_strm_rewrite(&self, item: &PendingStrmFactRewrite, retry_at_ms: i64) -> Result<bool, StoreError>`。复用现有 60 秒调度间隔。条件不匹配表示已由其他执行者推进，不覆盖最新状态。

```sql
UPDATE pending_strm_fact_rewrites
SET next_retry_at_ms = ?1
WHERE transition_id = ?2 AND target_revision = ?3
  AND target_source_version = ?4 AND deletion_id IS ?5
  AND next_retry_at_ms = ?6
```

- [ ] 禁止因过期执行者更新了相同版本的待办而延误新唤醒。若确有同值并发重放，使用同一项的短事务复核或重新读取权威状态。处理完成时检查 `complete_pending_strm_fact_rewrite` 的布尔结果，只有实际结清的任务计入 drained。
- [ ] 对照重点 4。正常项应在下一轮可处理，64 条失败记录仍可见。解除触发器后让测试夹具的重试时间到期，再次运行，验证最终无遗留。增加 63、64、65 条错误、Subscribe 写失败、Library 结清失败和两轮并发的组合。探测额外一条只用于判断有无后续页，不能靠扩大每轮处理量或跳过删除保护通过测试。
- [ ] 复跑本节以及暂时性写失败恢复用例。保留显式重放或文件恢复主动唤醒的语义。若已有测试要求故障解除后立即运行，使用可控时间或针对目标 ID 的唤醒来区分手动重试与周期重试。暂存本任务。

### Task 4 · P3 · 文件账本删除后遗留 committed 转换

**Files:** [`crates/store/src/ledger.rs:166`](../../../crates/store/src/ledger.rs#L166)、[`crates/store/src/library_write/delete.rs:50`](../../../crates/store/src/library_write/delete.rs#L50)、[`crates/store/src/ledger_cleanup.rs:24`](../../../crates/store/src/ledger_cleanup.rs#L24)、[`crates/store/src/library_write/strm_transition/intent.rs:390`](../../../crates/store/src/library_write/strm_transition/intent.rs#L390)、[`crates/api/src/strm_transition/recovery.rs:367`](../../../crates/api/src/strm_transition/recovery.rs#L367)。测试见 [`crates/api/tests/strm_transition.rs`](../../../crates/api/tests/strm_transition.rs)。

**Interfaces:** 由现有 `delete_file_in_tx` 在删除文件行的同一事务内按 file_id 退役 committed 意图。保留 staged 的独立清理职责。恢复时根据实际文件归属区分明确失效和暂时不可读取。

**实测**　通过 `Store::delete_ledger_path` 移除确认前的目标行，两个实体文件仍在。两轮恢复后，原账本未复活，两个文件也未被删，但 pending 转换一直存在。确认路径在文件行不存在时返回 Protected，恢复记录警告后保留记录，后续调度反复检查不再属于账本的文件。

- [ ] 运行测试。修复前在最后的未决转换断言失败，两个实体文件和账本不存在的前置检查均通过。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_f7_detached_owner --test-threads=4
```

- [ ] 沿用 [`crates/store/src/ledger_cleanup.rs:71`](../../../crates/store/src/ledger_cleanup.rs#L71) 的事务。实际删除文件行后，按该 file_id 结清仍在 committed 阶段的记录。数据库故障要使删除整体回滚。该步骤不操作文件系统，不创建删除原片、补写订阅或回滚到旧路径的任务。

```sql
DELETE FROM pending_strm_transitions
WHERE file_id = ?1 AND phase = 'committed'
  AND NOT EXISTS (SELECT 1 FROM library_files WHERE file_id = ?1)
```

- [ ] 检查删库、清理单文件及扫描退役共用的入口。若存在不走该函数的删除路径，统一退役逻辑。对已经读入恢复列表的旧快照，按转换 ID 复读并条件操作。若行已消失则停止。切勿把读忙、版本不符或临时 Missing 直接当成删除证据。
- [ ] 对尚未发布的 staged 意图保留临时文件清理责任。继续校验目标所有权、外部同名替换和已被账本认领的文件，禁止整表按路径清空或仅凭文件名删除。
- [ ] 覆盖重点 5。验证删除事务中断回滚、恢复与删除交错、Library 整体移除和同路径重新导入。重复恢复后无未决 committed 意图，不生成新的旧文件删除任务。复跑本节并暂存本任务。

## 验收

- [ ] 五项附录用例均通过。确认原有并发、版本保护、离线恢复、取消、插件回执重放和本地播放用例也通过。附录为复现补丁，实施时按任务拆分暂存，不提交未完成用例。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_f7_ --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 --test jellyfin --test marker_late_intro_capture --test library_media_info_refresh --no-fail-fast -- strm_transition:: process_plugin_proxy:: process_plugin_supervisor:: event_sources:: review_1d_outro playback_deadline episode_admission:: decoupled_queues:: --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked -p store --test store_suite_4 -- probe_counter_transitions:: --test-threads=4
```

- [ ] 全部实施完成后统一执行以下检查，完整 workspace 套件只跑一次。全部通过后在当前分支按任务提交实现与测试，方案仅本地保留，不提交、不推送。

```sh
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py cargo clippy -j4 --all-targets -- -D warnings
python3 scripts/with-build-lock.py --exclusive cargo test -j8 --workspace --no-fail-fast -- --test-threads=8
git diff --check
git diff --cached --check
```

## 附录 · 已执行的复现测试

<details>
<summary>展开四项诊断和一项正常对照的测试补丁</summary>

```diff
diff --git a/crates/api/tests/strm_transition.rs b/crates/api/tests/strm_transition.rs
--- a/crates/api/tests/strm_transition.rs
+++ b/crates/api/tests/strm_transition.rs
@@ -2388,3 +2388,264 @@
     assert_eq!(s2.list_pending_strm_fact_rewrites(100).unwrap().len(), 65);
     assert!(mkv2.exists() && target2.exists());
 }
+
+#[tokio::test]
+async fn review_f7_replay_before_confirmation() {
+    let fix = PresenceFixture::new();
+    let (fid, old, target) = committed_for_review(&fix);
+    let state = &fix.state;
+    let store = state.store();
+    let lib = fix.library_id.parse().unwrap();
+    let replay = current_req(
+        &fix,
+        lib,
+        "RecoverStaged/Movie.mkv",
+        STRM_URL.into(),
+        true,
+        None,
+    );
+    assert_eq!(replay.expected_file_id, fid);
+    let external = target.with_extension("external");
+    std::fs::write(&external, STRM_URL).unwrap();
+    std::fs::rename(&external, &target).unwrap();
+    let result = replace_with_strm(state, replay).await;
+    api::strm_transition::recover_pending_strm_transitions(state).unwrap();
+    let actual = store.file_coverage_by_id(fid).unwrap().unwrap();
+    assert_eq!(std::fs::read(&target).unwrap(), STRM_URL.as_bytes());
+    assert!(old.exists());
+    assert_eq!(actual.file.path, old);
+    assert!(
+        matches!(result, Err(ReplaceWithStrmError::Busy(_))),
+        "replay={result:?}, ledger={:?}",
+        actual.file.path
+    );
+}
+
+#[test]
+fn review_f7_failed_page() {
+    let fix = PresenceFixture::new();
+    let (fid, old, target) = committed_for_review(&fix);
+    let store = fix.state.store();
+    store
+        .confirm_committed_strm_transition("tx-staged-ctrl", true, false)
+        .unwrap();
+    let item = store
+        .list_pending_strm_fact_rewrites(1)
+        .unwrap()
+        .pop()
+        .unwrap();
+    assert_eq!(item.file_id, fid);
+    let db = Connection::open(store.data_dir().join("library.db")).unwrap();
+    for i in 0..64 {
+        db.execute(
+            "INSERT INTO pending_strm_fact_rewrites(transition_id, media_id, file_id,
+              target_revision, target_source_version, old_path, strm_path, created_at_ms)
+             VALUES (?1, ?2, ?3, 1, 'old', ?4, ?5, ?6)",
+            params![
+                format!("blocked-{i}"),
+                item.media_id.to_string(),
+                uuid::Uuid::new_v4().to_string(),
+                format!("/old/{i}.mkv"),
+                format!("/new/{i}.strm"),
+                i
+            ],
+        )
+        .unwrap();
+    }
+    db.execute_batch(
+        "CREATE TRIGGER block_old BEFORE DELETE ON pending_strm_fact_rewrites
+         WHEN OLD.transition_id LIKE 'blocked-%'
+         BEGIN SELECT RAISE(ABORT, 'older task temporarily blocked'); END;",
+    )
+    .unwrap();
+    drop(db);
+    let first = api::strm_transition::drain_strm_fact_rewrites(&fix.state).unwrap_err();
+    assert!(
+        first.to_string().contains("older task temporarily blocked"),
+        "{first}"
+    );
+    for _ in 0..2 {
+        let _ = api::strm_transition::drain_strm_fact_rewrites(&fix.state);
+    }
+    api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
+    let remaining = store.list_pending_strm_fact_rewrites(100).unwrap();
+    assert!(target.is_file());
+    assert_eq!(
+        remaining
+            .iter()
+            .filter(|r| r.transition_id.starts_with("blocked-"))
+            .count(),
+        64
+    );
+    assert!(
+        !remaining.iter().any(|r| r.file_id == fid) && !old.exists(),
+        "remaining={}, old_exists={}",
+        remaining.len(),
+        old.exists()
+    );
+}
+
+#[tokio::test]
+async fn review_f7_changed_offline() {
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
+             VALUES ('d4848a6b-42f8-4b43-8692-22fcd69621f2', ?1, ?2, 'movie', 'search', 'fc9851a3-a478-43cf-bb73-6b80072ab016', 100, 100, 'gen-c', 1)",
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
+    let lookup = store
+        .resolve_strm_transition_target(cov.file.library_id, None, "RecoverStaged/Movie.strm")
+        .unwrap();
+    let scope = store::library_write::WriteScope {
+        library_id: cov.file.library_id,
+        config_revision: lookup.config_revision,
+    };
+    std::fs::write(
+        &target,
+        b"https://example.invalid/revised-playback-location",
+    )
+    .unwrap();
+    let obs = library::observe_source(&target).unwrap();
+    let version = store
+        .replace_file_source(&scope, file_id, &cov.file.version, &obs, 5000)
+        .unwrap();
+    assert_ne!(version, cov.file.version);
+    let cov = store.file_coverage_by_id(file_id).unwrap().unwrap();
+    let sid = "d4848a6b-42f8-4b43-8692-22fcd69621f2".parse().unwrap();
+    assert!(store.get_subscribe(sid).unwrap().is_some());
+    let offline = target.with_extension("offline");
+    std::fs::rename(&target, &offline).unwrap();
+    let result = store
+        .apply_ledger_presence(
+            &[store::LedgerPresenceObservation {
+                observed_source: None,
+                path_key: cov.path_key.clone(),
+                file: cov.clone(),
+                missing_at: None,
+                presence: domain::FilePresence::Missing,
+            }],
+            store::LedgerPresenceMode::Verify,
+            9000,
+        )
+        .unwrap();
+    assert_eq!(result.missing, 1);
+    let sub_db = Connection::open(store.data_dir().join("subscribe.db")).unwrap();
+    sub_db
+        .execute_batch("DROP TRIGGER fail_fact_rewrite")
+        .unwrap();
+    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
+    let pending_offline = store.list_pending_strm_fact_rewrites(10).unwrap().len();
+    std::fs::rename(&offline, &target).unwrap();
+    assert!(
+        store
+            .clear_ledger_missing(&target.to_string_lossy())
+            .unwrap()
+    );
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
+    assert_eq!(
+        actual,
+        target.to_string_lossy(),
+        "pending_offline={pending_offline}"
+    );
+}
+
+#[test]
+fn review_f7_detached_owner() {
+    let fix = PresenceFixture::new();
+    let (fid, old, target) = committed_for_review(&fix);
+    let store = fix.state.store();
+    store.delete_ledger_path(&target.to_string_lossy()).unwrap();
+    assert!(store.file_coverage_by_id(fid).unwrap().is_none());
+    for _ in 0..2 {
+        api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
+    }
+    api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
+    assert!(old.exists() && target.exists());
+    assert!(store.file_coverage_by_id(fid).unwrap().is_none());
+    assert!(
+        store.list_pending_strm_transitions().unwrap().is_empty(),
+        "unowned committed intent still retried after removal"
+    );
+}
+
+#[tokio::test]
+async fn review_f7_confirmed_control() {
+    let fix = PresenceFixture::new();
+    let (fid, _, target) = committed_for_review(&fix);
+    let state = &fix.state;
+    api::strm_transition::recover_pending_strm_transitions(state).unwrap();
+    assert!(
+        state
+            .store()
+            .list_pending_strm_transitions()
+            .unwrap()
+            .is_empty()
+    );
+    let lib = fix.library_id.parse().unwrap();
+    let replay = current_req(
+        &fix,
+        lib,
+        "RecoverStaged/Movie.mkv",
+        STRM_URL.into(),
+        true,
+        None,
+    );
+    let result = replace_with_strm(state, replay).await;
+    assert!(matches!(result, Ok(ReplaceWithStrmOutcome::Duplicate {file_id}) if file_id == fid));
+    assert_eq!(
+        state
+            .store()
+            .file_coverage_by_id(fid)
+            .unwrap()
+            .unwrap()
+            .file
+            .path,
+        target
+    );
+}
```

</details>
