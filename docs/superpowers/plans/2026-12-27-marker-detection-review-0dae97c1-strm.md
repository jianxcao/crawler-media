# STRM 转换与跨库整理、Media 合并及并发重放 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 恢复未确认的 STRM 转换时保留已完成的文件整理，Media 合并后将订阅事实指向正确路径，并让相同请求的重放结果与真实转换状态一致。

**Architecture:** 由 Library 写事务协调同一文件的整理和 STRM 意图，并校验确认或撤回所针对的准确路径。合并时让待办随文件迁移，以两库各自的条件写入完成订阅改写。并发重放只在释放写入资源后重新读取账本，复用已有的确认与 URL 等价检查。

**Tech Stack:** Rust 2024、Tokio、SQLite、rusqlite、Cargo 集成测试。

**Spec:** [`docs/plugins/process-plugins.md:501`](../../../docs/plugins/process-plugins.md#L501)、[`docs/api-contracts/self.md:140`](../../../docs/api-contracts/self.md#L140)、[`docs/adr/0001-media-identity.md`](../../../docs/adr/0001-media-identity.md)、[`docs/adr/0008-sqlite-system-of-record.md`](../../../docs/adr/0008-sqlite-system-of-record.md)、[`docs/adr/0012-library-removal.md`](../../../docs/adr/0012-library-removal.md)。

## Global Constraints

- 审查范围为 `origin/main@92eab65f` 到 `feat/marker-detection@0dae97c1`。本文仅供后续实施，开发文档留在本地。项目未上线，直接修改目标设计，不引入升级、迁移或兼容逻辑。
- SQLite 是唯一事实来源。每库单写者，读取走对应读池。写前复查准入，事务内只执行必要数据库操作。不得嵌套 writer 或持锁跨 `.await`、文件或网络 IO。跨库操作必须可重放。
- 保持媒体信息 worker 和远程读取并发默认各 1、可调 1–8。远程读取间隔默认 500 ms、可调 0–60000 ms。插件不使用密钥，保留包与资产 SHA-256、管理员鉴权、按包授权、权限检查及宿主管理的 Site 凭据隔离。
- 生产 Rust 文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。先写公开行为测试，避免断言 SQL 文本、内部调用次数和固定时序。只用本地夹具，测试环境允许回环监听和子进程，普通构建最多两组同时运行。临时文件放在 `/tmp`，用后删除。

## Review Focus

1. 已提交未确认的转换与跨库整理交错，任何恢复都不能把新库的文件路径改回旧库。
2. 同根重命名或整理先取得意图时，后来的转换不得抢占文件，失败后可重新提交合法请求。
3. 合并窗口覆盖待办读取、订阅改写与结清，过期任务不能撤销新待办或移除其删除条件。
4. 真实换主、旧路径被复用、STRM 离线或改版时，继续保护新文件及其订阅事实。
5. 同参数并发请求在确认前可重试，确认后可判重。错误版本、不同 URL 或无关占用仍须拒绝。

---

## 复现准备

附录的四个用例追加至 [`crates/api/tests/strm_transition/f7_controls.rs`](../../../crates/api/tests/strm_transition/f7_controls.rs)，通过 [`crates/api/tests/api_suite_4.rs:122`](../../../crates/api/tests/api_suite_4.rs#L122) 注册。审查时在隔离副本中复用目标提交的 Cargo 产物，用 `rustc --test` 编译 STRM 模块。两轮均在相同的可见行为断言失败。原有 `review_f7` 用例通过。所有文件操作均在临时目录执行。

- [ ] 从仓库根目录核对并应用一次补丁，三个任务共用。已经应用时跳过。按任务提交时只暂存对应测试块。

```sh
plan="docs/superpowers/plans/2026-12-27-marker-detection-review-0dae97c1-strm.md"
extract_strm_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_strm_review_tests | git apply --check --whitespace=error - &&
    extract_strm_review_tests | git apply --whitespace=error -
```

### Task 1 · P1 恢复撤回覆盖已完成的跨库整理

**Files:**
- Modify: [`crates/store/src/library_write/rename_intent/connection.rs:68`](../../../crates/store/src/library_write/rename_intent/connection.rs#L68)，在整理意图登记事务内核对冲突。同步同根入口见 [`crates/store/src/library_write/rename.rs:39`](../../../crates/store/src/library_write/rename.rs#L39)，整理发布见 [`crates/store/src/library_write/rename_durable/connection.rs:52`](../../../crates/store/src/library_write/rename_durable/connection.rs#L52)。
- Modify: [`crates/store/src/library_write/strm_transition.rs:286`](../../../crates/store/src/library_write/strm_transition.rs#L286)、[`crates/store/src/library_write/strm_transition/intent.rs:228`](../../../crates/store/src/library_write/strm_transition/intent.rs#L228)、[`crates/store/src/library_write/strm_transition/intent.rs:372`](../../../crates/store/src/library_write/strm_transition/intent.rs#L372)、[`crates/store/src/library_write/strm_transition/intent.rs:470`](../../../crates/store/src/library_write/strm_transition/intent.rs#L470)。需要保存根归属时直接更新 [`crates/store/src/schema/v1/library.sql:522`](../../../crates/store/src/schema/v1/library.sql#L522)。
- Modify: [`crates/api/src/strm_transition/recovery.rs:174`](../../../crates/api/src/strm_transition/recovery.rs#L174)，区分已撤回、任务已被取代和暂时无法核实。
- Test: [`crates/api/tests/strm_transition/f7_controls.rs`](../../../crates/api/tests/strm_transition/f7_controls.rs)、[`crates/store/tests/file_rename_durable.rs:210`](../../../crates/store/tests/file_rename_durable.rs#L210)。

**Interfaces:**
- Consumes: `Store::begin_file_rename`、`apply_file_rename`、`register_pending_strm_transition`、`confirm_committed_strm_transition`、`revert_committed_strm_transition` 和 `recover_pending_strm_transitions`。
- Produces: 两个登记入口保持原签名。整理发现转换未结清时返回 `StoreError::Protected`。增加 Store 内部函数 `ensure_no_live_rename(tx: &rusqlite::Connection, file_id: &str) -> Result<(), StoreError>`，供 STRM 登记和提交复查。撤回的 `Ok(true)` 仅表示本次实际恢复了原行，`Ok(false)` 不能触发磁盘回滚。

**实测结果**

使用 [`crates/api/tests/strm_transition.rs:1554`](../../../crates/api/tests/strm_transition.rs#L1554) 的 `committed_for_review` 建立已提交未确认的 `movies/RecoverStaged/Movie.strm`，保留原 MKV。通过公开整理入口将 STRM 移至另一 Library 的 `other-library/Other.strm`。整理成功，版本未变。恢复后新 STRM 实体仍存在，文件行的 Library 仍为新库，路径却变成旧库 `movies/RecoverStaged/Movie.mkv`。新 STRM 因此失去正确的账本关联。

恢复在原目标缺失、原片匹配时尝试撤回。[`crates/store/src/library_write/strm_transition/intent.rs:482`](../../../crates/store/src/library_write/strm_transition/intent.rs#L482) 的更新条件只包含文件 ID、修订号和来源版本。相同内容的整理保留这些值，导致旧操作仍能命中新位置。

- [ ] **1. 验证失败。** 确认用例先验证整理成功、Library 已改变、版本未变、新目标确实存在，最终在恢复后的路径断言失败。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_0da_rename_before_confirmation --test-threads=4
```

- [ ] **2. 补双向交错测试。** 新增 `review_0da_rename_guards`。分别暂停在 staged、committed，尝试同根改名和跨库整理，断言登记被拒绝且文件未移动。反向先登记整理，在磁盘移动和账本发布之间尝试转换，要求不发布 STRM、不删除原文件。整理完成后用新路径和当前版本重试可成功。
- [ ] **3. 补恢复独立保护测试。** 在 Store 测试中用隔离故障夹具构造同版本、不同路径或不同 Library 的已移动目标，绕开新增互斥所阻止的前置操作。分别调用确认和撤回，再恢复两次。断言目标路径、根、Library、元数据和正式标记归属不变，不登记对新文件的删除，不误报已撤回。增加原 MKV 路径已有新所有者的对照。
- [ ] **4. 让两个意图登记互斥。** 在 `begin_observed_file_rename` 获取 Library 写事务后、写入 `pending_file_renames` 前按 `file_id` 拒绝未结清的转换。反向在 `validate_transition_row` 检查同文件未完成的整理，覆盖登记及提交。覆盖 `planned`、`disk_applied`、`library_published` 和 `references_applied`。对已终结的 `failed` 拒绝记录沿用现有退役规则，避免永久阻塞。两个方向都在同一个目标库事务中完成检查和登记。
- [ ] **5. 明确原归属。** 在登记时从已经验证的 `TransitionRow.root_id` 持久化 `pending_strm_transitions.root_id`，更新 `PendingStrmTransition`、`COLS`、行映射、插入及相应测试夹具。校验原路径与目标确为同一文件换扩展名。提交时复查旧 `path_key`、原根和 Library。确认和撤回时按已提交目标路径复查。撤回更新保留已有条件，再加入以下条件，参数按现有 1–9 顺序续接。

```sql
AND library_id = ?10
AND root_id = ?11
AND path_key = norm_path_key(?12)
AND NOT EXISTS (
    SELECT 1 FROM library_files AS other
    WHERE other.path_key = norm_path_key(?2) AND other.file_id <> ?1
)
```

- [ ] **6. 区分归属变化和可重试故障。** 参数 10–12 分别为登记时的 Library、根和 STRM 路径。只有成功命中一行才连带更新 `file_details`、标记、播放绑定和统计。若权属已明确转移，只按原 `transition_id` 结清失效操作，保留两侧文件，登记必要的旧路径复核。读失败、整理仍在进行或状态不确定时保留原意图重试。确认失败不可创建旧文件删除或错误改写待办。`rollback_if_owned` 只在本次实际撤回后执行。
- [ ] **7. 运行回归。** 两个方向的互斥、旧操作失效、正常整理、仅剩 STRM、目标损坏和已删除 Library 的恢复均应通过。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_0da_rename review_f7_detached review_fcd_last_strm review_f462_rollback --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked -p store --test store_suite_2 -- file_rename_durable:: --test-threads=4
```

- [ ] **8. 实施提交单元。** 归属和恢复保护、初始表定义与对应测试一起提交，建议标题 `fix(store): guard STRM settlement against file moves`。

### Task 2 · P2 Media 合并后待办被结清，订阅事实仍指向旧 MKV

**Files:**
- Modify: [`crates/store/src/media_operations/apply.rs:420`](../../../crates/store/src/media_operations/apply.rs#L420) 的 Library 合并阶段，订阅迁移阶段见 [`crates/store/src/media_operations/apply.rs:224`](../../../crates/store/src/media_operations/apply.rs#L224)。
- Modify: [`crates/store/src/library_write/strm_transition/fact_rewrites.rs:211`](../../../crates/store/src/library_write/strm_transition/fact_rewrites.rs#L211)、[`crates/store/src/library_write/strm_transition/fact_rewrites.rs:327`](../../../crates/store/src/library_write/strm_transition/fact_rewrites.rs#L327)、[`crates/store/src/library_write/strm_transition/fact_rewrites.rs:351`](../../../crates/store/src/library_write/strm_transition/fact_rewrites.rs#L351)。检查所有延期、撤销与结清入口。
- Modify: [`crates/api/src/strm_transition/recovery.rs:244`](../../../crates/api/src/strm_transition/recovery.rs#L244) 与 [`crates/store/src/ledger.rs:205`](../../../crates/store/src/ledger.rs#L205)，复用 [`crates/store/src/media_operations/preflight.rs:96`](../../../crates/store/src/media_operations/preflight.rs#L96) 和 [`crates/store/src/subscribe_completion.rs:329`](../../../crates/store/src/subscribe_completion.rs#L329) 的合并状态检查。
- Test: [`crates/api/tests/strm_transition/f7_controls.rs:23`](../../../crates/api/tests/strm_transition/f7_controls.rs#L23)、[`crates/store/tests/media_merge_recovery.rs`](../../../crates/store/tests/media_merge_recovery.rs)。合并与重放夹具参考 [`crates/api/tests/subscription_e2e/m4a_completed_state/review_38.rs:242`](../../../crates/api/tests/subscription_e2e/m4a_completed_state/review_38.rs#L242)。

**Interfaces:**
- Consumes: `PendingStrmFactRewrite`、`Store::begin_media_merge`、`advance_media_merge` 和 `drain_strm_fact_rewrites`。
- Produces: 将 Store 及 LibraryConnection 的 `complete_pending_strm_fact_rewrite` 改为接收 `&PendingStrmFactRewrite`，返回 `Result<bool, StoreError>`。把 `revoke_strm_fact_rewrite_deletion_and_record_review` 的返回值改为同样的条件写结果。`false` 表示当前快照已失效或暂时不能处理，调用方停止使用它。增加 `Store::strm_rewrite_is_current(&self, item: &PendingStrmFactRewrite) -> Result<bool, StoreError>`，供恢复在同一个 Library 读快照中复核身份。

**实测结果**

确认转换，保留一条待改写记录，同时建立评分 88 的活跃电影订阅。在消费待办前合并 Media。文件和订阅都迁到保留的 Media，目标文件路径为 `Movie.strm`。连续处理两次后待办为空，订阅事实的 `path` 和 `path_key` 仍为 `Movie.mkv`，评分仍为 88。恢复分支还会尝试撤销原删除任务，旧文件可能长期留在磁盘。该影响来自代码追踪，本次诊断直接验证了事实与路径。

[`crates/api/src/strm_transition/recovery.rs:264`](../../../crates/api/src/strm_transition/recovery.rs#L264) 把旧 Media ID 与新文件对比，进入 [`crates/api/src/strm_transition/recovery.rs:311`](../../../crates/api/src/strm_transition/recovery.rs#L311) 的换主分支。按旧 ID 失效事实无法命中已迁移的订阅。现有结清只校验转换 ID、版本和删除 ID，无法识别合并前取得的待办。

- [ ] **1. 验证失败。** 下列测试应在新旧路径比较处失败，合并状态、两侧媒体归属和待办数量的前置断言均通过。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_0da_merge_pending_rewrite --test-threads=4
```

- [ ] **2. 补多阶段故障测试。** 在 Store 套件新增 `review_0da_merge_rewrite_snapshot`。合并前读取待办，在 Library 完成、Subscribe 暂时写失败时尝试消费。断言仍有待办，原删除条件未被撤销。恢复合并后分别用旧快照尝试延期、撤销和结清，均不命中新待办。用新快照完成改写，验证评分、目标路径和规范化键，并确认删除只在其他既有条件满足时才可执行。
- [ ] **3. 在合并事务同步归属。** 在更新 `library_files.media_id` 前按原归属和同一个 `file_id` 迁移待办。保留版本、路径、删除关联及现有退避。下面的 `?1` 是保留的 Media，`?2` 是被合并的 Media。合并重放时不应命中已经迁过的记录。

```sql
UPDATE pending_strm_fact_rewrites
SET media_id = ?1
WHERE media_id = ?2
  AND EXISTS (
      SELECT 1 FROM library_files AS f
      WHERE f.file_id = pending_strm_fact_rewrites.file_id AND f.media_id = ?2
  )
```

- [ ] **4. 保护两个库之间的间隔。** 在恢复用的 Library 快照中同时核对待办、文件和旧路径归属。通过 `merge_holder` 判断正在合并的 Media，按既有短退避延期，禁止提前撤销或结清。保留真实换主与路径复用的复核。Subscribe 写入事务先调用 `ensure_not_merging(&tx, media_id)?`，再按旧路径键更新事实。若有其他调用方需在合并内重写路径，将该检查限定于 STRM 专用写入入口。合并中的暂时失败交由原延期逻辑处理，避免同一批重复空转。
- [ ] **5. 拒绝过期工作。** 全部条件写都核对 `transition_id`、`file_id`、`media_id`、目标修订与来源版本、可空 `deletion_id`。延期保持原先对 `next_retry_at_ms` 的校验。撤销删除并登记路径复核前，在同一 Library 事务确认待办仍匹配且未在合并中。未命中即退出，禁止再删除 `pending_file_deletions`、登记过期复核或清除新任务。Subscribe 事务成功后才单独结清 Library 待办，结清失败重放时不覆盖已改到第三路径的事实。
- [ ] **6. 补非合并对照。** 新增 `review_0da_real_reassignment`，同路径真正换主或重新登记 MKV 时保持旧的保护与复核。改版、离线再恢复、前 64 条均失败和两个消费者同时处理的已有测试必须继续通过。
- [ ] **7. 运行回归。** 验证合并前、中、后和重启重放，无重复写入、错误路径或过期删除。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 --test subscription_e2e -- review_0da_merge review_0da_real_reassignment review_38_merge_pending review_f7_reversion review_f7_page review_f7_failed_page --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked -p store --test store_suite_3 --test store_suite_4 -- media_merge_recovery:: media_merge_snapshots:: media_merge_conflicts:: --test-threads=4
```

- [ ] **8. 实施提交单元。** 归属迁移、条件写和恢复调用方及测试一起提交，建议标题 `fix(store): carry pending STRM fact rewrites through media merges`。

### Task 3 · P2 相同请求在登记前遇到并发转换时被判定为永久冲突

**Files:**
- Modify: [`crates/api/src/strm_transition.rs:327`](../../../crates/api/src/strm_transition.rs#L327)、[`crates/api/src/strm_transition.rs:585`](../../../crates/api/src/strm_transition.rs#L585) 与 [`crates/api/src/strm_transition/replay.rs:75`](../../../crates/api/src/strm_transition/replay.rs#L75)，在登记竞争后重新读取真实状态。
- Read: [`crates/store/src/library_write/strm_transition/intent.rs:246`](../../../crates/store/src/library_write/strm_transition/intent.rs#L246)、[`crates/store/src/library_write/strm_transition.rs:299`](../../../crates/store/src/library_write/strm_transition.rs#L299)、[`crates/api/src/plugins/process/action_consumer.rs:482`](../../../crates/api/src/plugins/process/action_consumer.rs#L482)。
- Test: [`crates/api/tests/strm_transition/f7_controls.rs:65`](../../../crates/api/tests/strm_transition/f7_controls.rs#L65)、[`crates/api/tests/process_plugin_proxy/f7_replay.rs`](../../../crates/api/tests/process_plugin_proxy/f7_replay.rs)。

**Interfaces:**
- Consumes: `replay::load_transition_lookup`、`replay::check_duplicate_strm`、`ReplaceWithStrmRequest`。已有 `replace_with_strm_register_hooks_for_test` 和 `replace_with_strm_after_publish_for_test` 可以精确控制并发顺序。
- Produces: 在 API 模块内部新增 `enum RegistrationResult { Applied(store::library_write::StrmTransitionResult), Recheck(ReplaceWithStrmError) }`。`execute_registered_transition` 返回 `Result<RegistrationResult, ReplaceWithStrmError>`。`replace_with_strm_inner` 只在 `Recheck` 时调用 `replay::recheck_registration(state: &ApiState, req: &ReplaceWithStrmRequest, original: ReplaceWithStrmError) -> Result<ReplaceWithStrmOutcome, ReplaceWithStrmError>`，公开接口不变。

**实测结果**

请求 B 在初始读和临时文件准备之后、登记之前暂停。让请求 A 处理同一源版本、大小和 URL。A 仍处于 staged 时恢复 B，返回 `Conflict("STRM transition already pending ...")`。另一次让 A 完成确认再恢复 B，返回 `Conflict("StaleVersion ...")`。两个用例都验证 A 成功，随后再次顺序重放能得到同一 `file_id` 的 `Duplicate`。

[`crates/api/src/strm_transition.rs:159`](../../../crates/api/src/strm_transition.rs#L159) 把两种 `Protected` 都映射为 `Conflict`。插件消费者只对 `Busy` 和 `Io` 保留重试，其余错误成为 `Rejected`。本次直接复现的是公开转换接口的错误分类，插件最终回执是由消费者分支推导的影响。

- [ ] **1. 验证失败。** 下列命令命中 `review_0da_register_while_staged` 与 `review_0da_register_after_confirm`，预期两者均在最终的并发返回值断言失败。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_0da_register_ --test-threads=4
```

- [ ] **2. 补回执对照。** 在 `f7_replay.rs` 新增 `review_0da_action_receipt_race`，使用两个独立动作 ID 指向同一目标。确认前不生成永久拒绝或成功回执，确认后重放记录 Duplicate，先行操作撤回后可重新执行。补不同 URL、不同原版本、同名其他文件及真实整理冲突的拒绝场景。校验磁盘文件、持久回执和最终 Ack，不断言辅助函数调用次数。
- [ ] **3. 限定重查入口。** 只在登记事务返回 `StoreError::Protected` 且本请求未取得持久意图时，释放本次租约和临时文件守卫，返回 `Recheck(map_store_error(err))`。成功发布与确认包成 `Applied`，保留原有后续处理。登记成功后的发布、提交、确认错误仍按原有恢复路径处理。禁止全局改写 `Protected` 的映射或匹配错误字符串。
- [ ] **4. 重新读取一次状态。** 沿用有界的 Library 读取与既有判重方法。检查读失败时保留原 `Busy` 或 `Io`。新状态是 STRM 时继续校验来源版本、发布状态、目标 URL 和读取后的账本快照。若仍是同一个原文件且有未确认意图，返回 `Busy`。无相关转换证据时返回原错误。

```rust
let lookup = load_transition_lookup(state, req).await?;
if lookup.is_strm {
    return check_duplicate_strm(state, lookup, req).await;
}
if lookup.file.file_id == req.expected_file_id
    && lookup.file.version == req.expected_version
    && lookup.pending_phase.is_some()
{
    return Err(ReplaceWithStrmError::Busy(
        "STRM transition is awaiting confirmation".into(),
    ));
}
Err(original)
```

- [ ] **5. 检查资源与回归。** 竞态失败方只清理自己的临时文件，不能回滚先行方。确认后命中等价 URL 时直接复用现有唤醒待办流程，不重复排入旧文件删除。用例中允许暂时 Busy 后重试，稳定确认态应直接返回 Duplicate。执行以下命令，所有转换、回执与进程插件控制用例均应通过。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- strm_transition:: process_plugin_proxy:: process_plugin_supervisor:: --test-threads=4
```

- [ ] **6. 实施提交单元。** 登记失败重查和回执回归一起提交，建议标题 `fix(api): recheck concurrent STRM requests before rejecting replay`。

## 实施后的验收

- [ ] 确认本方案所有新增测试和对照测试均通过，核对过滤器实际命中测试数。运行格式、静态检查和差异检查。

```sh
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py cargo clippy -j4 --all-targets -- -D warnings
git diff --check
git diff --cached --check
```

- [ ] 所有待实施方案完成后，在允许回环监听的环境中独占执行一次全量回归。多份方案一起实施时共用这一次结果。以下命令属于未来验收，本次审查未运行全量。

```sh
python3 scripts/with-build-lock.py --exclusive cargo test -j8 --workspace --no-fail-fast -- --test-threads=8
```

- [ ] 仅在实施获准且全部通过后，在当前分支按任务提交对应源码与测试，排除本地开发文档。不推送。

## 附录 · 已在目标提交的独立副本中运行的测试补丁

<details>
<summary>展开查看测试差异</summary>

```diff
diff --git a/crates/api/tests/strm_transition/f7_controls.rs b/crates/api/tests/strm_transition/f7_controls.rs
--- a/crates/api/tests/strm_transition/f7_controls.rs
+++ b/crates/api/tests/strm_transition/f7_controls.rs
@@ -564,3 +564,185 @@
         "whole-library removal must leave no committed pending transitions"
     );
 }
+
+#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
+async fn review_0da_register_while_staged() {
+    concurrent_replay(false).await;
+}
+
+#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
+async fn review_0da_register_after_confirm() {
+    concurrent_replay(true).await;
+}
+
+async fn concurrent_replay(after_confirm: bool) {
+    let fix = PresenceFixture::new();
+    let rel = "Concurrent/Movie.mkv";
+    let (lib, fid, _, _, size) = seed_local_movie(&fix, rel, false);
+    let req = current_req(&fix, lib, rel, STRM_URL.into(), false, Some(size));
+    let state = fix.state.clone();
+    let retry = req.clone();
+    let (ready, wait) = tokio::sync::oneshot::channel();
+    let (release, proceed) = std::sync::mpsc::channel();
+    let second = tokio::spawn(async move {
+        api::strm_transition::replace_with_strm_register_hooks_for_test(
+            &state,
+            retry,
+            move || {
+                ready.send(()).unwrap();
+                proceed
+                    .recv_timeout(std::time::Duration::from_secs(10))
+                    .unwrap();
+            },
+            || {},
+        )
+        .await
+    });
+    wait.await.unwrap();
+    let result = if after_confirm {
+        let applied = replace_with_strm(&fix.state, req.clone()).await;
+        release.send(()).unwrap();
+        assert!(
+            matches!(applied, Ok(ReplaceWithStrmOutcome::Applied { .. })),
+            "{applied:?}"
+        );
+        second.await.unwrap()
+    } else {
+        let state = fix.state.clone();
+        let original = req.clone();
+        let (published, wait) = tokio::sync::oneshot::channel();
+        let (resume, go) = std::sync::mpsc::channel();
+        let first = tokio::spawn(async move {
+            api::strm_transition::replace_with_strm_after_publish_for_test(
+                &state,
+                original,
+                move || {
+                    published.send(()).unwrap();
+                    go.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
+                },
+            )
+            .await
+        });
+        wait.await.unwrap();
+        release.send(()).unwrap();
+        let raced = second.await.unwrap();
+        resume.send(()).unwrap();
+        let applied = first.await.unwrap();
+        assert!(
+            matches!(applied, Ok(ReplaceWithStrmOutcome::Applied { .. })),
+            "{applied:?}"
+        );
+        raced
+    };
+    assert_eq!(
+        replace_with_strm(&fix.state, req).await.unwrap(),
+        ReplaceWithStrmOutcome::Duplicate { file_id: fid }
+    );
+    if after_confirm {
+        assert!(
+            matches!(result,Ok(ReplaceWithStrmOutcome::Duplicate{file_id}) if file_id==fid)
+                || matches!(result, Err(ReplaceWithStrmError::Busy(_))),
+            "{result:?}"
+        );
+    } else {
+        assert!(
+            matches!(result, Err(ReplaceWithStrmError::Busy(_))),
+            "{result:?}"
+        );
+    }
+}
+
+#[test]
+fn review_0da_merge_pending_rewrite() {
+    let fix = PresenceFixture::new();
+    let (fid, old, target) = committed_for_review(&fix);
+    let s = fix.state.store();
+    let cov = s.file_coverage_by_id(fid).unwrap().unwrap();
+    let loser = cov.file.media_id;
+    let sid = "a227ac29-97e2-4ab1-9855-735b9d587335";
+    insert_movie_subscribe(&s, cov.file.library_id, loser, sid, "active", &old, 88);
+    s.confirm_committed_strm_transition("tx-staged-ctrl", true, false)
+        .unwrap();
+    assert_eq!(s.list_pending_strm_fact_rewrites(10).unwrap().len(), 1);
+    let mut media = s.get_media(loser).unwrap().unwrap();
+    media.id = MediaId::new();
+    media.title = "Movie survivor".into();
+    s.insert_media(&media).unwrap();
+    let survivor = media.id;
+    let op = s
+        .begin_media_merge(
+            &store::playback::MediaMergeRequest {
+                request_id: "00000000-0000-0000-0001-0000000000c3".into(),
+                survivor,
+                loser,
+                survivor_revision: s.media_revision(survivor).unwrap().unwrap(),
+                loser_revision: s.media_revision(loser).unwrap().unwrap(),
+                refresh_targets: Default::default(),
+            },
+            1000,
+        )
+        .unwrap();
+    assert_eq!(s.advance_media_merge(&op, 1200).unwrap().state, "succeeded");
+    let moved = s.file_coverage_by_id(fid).unwrap().unwrap().file;
+    assert_eq!(moved.media_id, survivor);
+    assert_eq!(moved.path, target);
+    for _ in 0..2 {
+        api::strm_transition::drain_strm_fact_rewrites(&fix.state).unwrap();
+    }
+    assert!(s.list_pending_strm_fact_rewrites(10).unwrap().is_empty());
+    let db = Connection::open(s.data_dir().join("subscribe.db")).unwrap();
+    let fact:(String,String,String,i64)=db.query_row(
+        "SELECT s.media_id, f.path, f.path_key, f.score FROM subscribes s JOIN subscribe_facts f ON f.subscribe_id=s.id WHERE s.id=?1",
+        [sid],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
+    assert_eq!(fact.0, survivor.to_string());
+    let path = target.to_string_lossy().into_owned();
+    assert_eq!(
+        (fact.1, fact.2, fact.3),
+        (path.clone(), s.recorded_path_key(&path), 88)
+    );
+}
+
+#[test]
+fn review_0da_rename_before_confirmation() {
+    let fix = PresenceFixture::new();
+    let (fid, old, target) = committed_for_review(&fix);
+    let s = fix.state.store();
+    let before = s.file_coverage_by_id(fid).unwrap().unwrap().file;
+    let other = fix.root.parent().unwrap().join("other-library");
+    std::fs::create_dir_all(&other).unwrap();
+    s.create_library(
+        MediaKind::Movie,
+        "Other",
+        &[other.to_str().unwrap()],
+        "everyone",
+        true,
+        &[],
+    )
+    .unwrap();
+    let to = other.join("Other.strm");
+    let request = match s.begin_file_rename(fid, &before.version, &target, &to, 1000) {
+        Ok(request) => request,
+        Err(store::StoreError::Protected(_)) => {
+            api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
+            assert_eq!(
+                s.file_coverage_by_id(fid).unwrap().unwrap().file.path,
+                target
+            );
+            assert!(target.is_file() && !to.exists());
+            return;
+        }
+        Err(error) => panic!("{error:?}"),
+    };
+    assert_ne!(request.from_library_id, request.to_library_id);
+    s.apply_file_rename(&request, 1001).unwrap();
+    let moved = s.file_coverage_by_id(fid).unwrap().unwrap().file;
+    assert_eq!(moved.path, to);
+    assert_eq!(moved.library_id, request.to_library_id);
+    assert_eq!(moved.version, before.version);
+    assert!(old.is_file() && to.is_file() && !target.exists());
+    api::strm_transition::recover_pending_strm_transitions(&fix.state).unwrap();
+    let after = s.file_coverage_by_id(fid).unwrap().unwrap().file;
+    assert_eq!(after.library_id, request.to_library_id);
+    assert!(to.is_file());
+    assert_eq!(after.path, to);
+}
```

</details>
