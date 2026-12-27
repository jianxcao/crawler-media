# STRM 转换期间的扫描隔离和回滚 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 从登记转换到确认完成，同一视频只保留原账本身份。恢复到已核实的本地原片时，同步恢复可用状态。

**Architecture:** 以 library.db 中的转换阶段和规范路径为准，规划时过滤，写入时再次校验。回滚在一个 Library 事务内结算文件状态、依赖和投影。

**Tech Stack:** Rust 2024、SQLite、Tokio、文件身份校验、Nextest。

**Spec:** [审查总览](2026-12-27-marker-detection-review-048a49e3-index.md)、[仓库约束](../../../AGENTS.md)、[ADR-0008](../../../docs/adr/0008-sqlite-system-of-record.md)、[ADR-0012](../../../docs/adr/0012-library-removal.md)。

## Global Constraints

- 基于 `origin/main@92eab65f...feat/marker-detection@048a49e3`。本次仅提供方案。勾选框和提交说明供后续实施，当前未改产品代码或提交。
- 先按[附录](2026-12-27-marker-detection-review-048a49e3-reproductions.md)在隔离副本应用测试，再从副本根目录运行各任务的命令。每个筛选必须命中列出的测试。通过后按[总览](2026-12-27-marker-detection-review-048a49e3-index.md)做最终验收。
- 每库一个 writer，读使用读池，取得实际 writer 后复核准入。禁止嵌套 writer。任何锁不得跨 `.await`、网络或文件 IO。跨库更新必须可恢复。
- 不加兼容层和迁移垫片。生产 Rust 文件上限 800 行，函数上限 120 行，测试文件上限 3000 行。保持现有的远程读取并发 1、间隔 500ms 和媒体信息 worker 默认 1。

## Review Focus

1. S1 已经发布 STRM 但仅登记为 staged 时，扫描不能把目标当作新文件。
2. S1 提交后尚未确认时，扫描不能把原片当作第二个版本。
3. S1 在两个窗口内，同批无关文件仍应成功登记，Watch 的凭据不能被误消费。
4. S1 同路径换成新文件或存在活动播放时，恢复必须保护现有文件并按原协议处理。
5. S2 目标先被核实缺失，再恢复到原片，原片应可用。身份不符或 IO 失败时不能虚报恢复。

---

## 文件分工

- [watch_ledger.rs](../../../crates/api/src/watch_ledger.rs#L82) 和 [scan_probe_obligations/connection.rs](../../../crates/store/src/scan_probe_obligations/connection.rs#L113) 是扫描规划与最终发布入口。
- [转换意图](../../../crates/store/src/library_write/strm_transition/intent.rs#L238) 使用 [library.sql](../../../crates/store/src/schema/v1/library.sql#L522) 中的 `pending_strm_transitions`。在同目录新增 `scan_guard.rs`，由 [strm_transition.rs](../../../crates/store/src/library_write/strm_transition.rs#L23) 登记模块并按最小可见性导出判定。
- [recovery.rs](../../../crates/api/src/strm_transition/recovery.rs#L135) 负责检查磁盘，[ledger_presence.rs](../../../crates/store/src/ledger_presence.rs#L159) 定义存在性和探测语义。测试追加到 [strm_transition.rs](../../../crates/api/tests/strm_transition.rs)。附录应用后该测试文件为 2842 行，后续大组对照放到 `crates/api/tests/strm_transition/f7_controls.rs`。

### S1 · P1 · 转换未确认时执行扫描，会登记两个文件

目前 [两个规划入口](../../../crates/api/src/watch_ledger.rs#L154) 和最终写事务只防范已有删除意图。`staged` 阶段的 STRM 已可能在盘，`committed` 阶段账本已切换到 STRM，旧视频仍在盘。直到 [确认](../../../crates/store/src/library_write/strm_transition/intent.rs#L447) 才可能写入待删除记录。此时普通扫描可认出两份文件，为另一条路径创建新 ID。后续 [安全回滚](../../../crates/api/src/strm_transition/staged_file.rs#L256) 和 [删除结算](../../../crates/api/src/strm_transition/recovery.rs#L320) 遇到已有归属会保护文件，无法自动合并。

**接口**　新增 `pub(crate) fn transition_holds_path(conn: &rusqlite::Connection, path_key: &str) -> Result<bool, StoreError>`。对外只提供 `Store::scan_path_reserved(&self, path: &str) -> Result<bool, StoreError>`，通过 Library 读池组合转换和原删除意图判断。事务版本直接用当前连接。保留原 `file_deletion_pending` 在专门的删除逻辑中的语义。

- [ ] **1. 先加测试。** 使用可识别的 `Movie (2024)/Movie (2024).mkv`。`review048a_scan_staged` 和 `review048a_scan_committed` 以相同文件身份构造两个阶段，各跑一次真实扫描。再调用转换恢复及删除重试。`review048a_control_no_scan` 是无扫描基线。

```rust
assert!(get(&other).is_some());
assert_eq!(scanned, before);
assert_eq!(recovered, if commit {
    (None, Some(id), false, true)
} else {
    (Some(id), None, true, false)
});
```

- [ ] **2. 运行以下命令。** 两个扫描用例现在均从一个 ID 变为两个，恢复后两条路径仍在。无扫描及已确认延迟删除对照通过。

```sh
python3 scripts/with-build-lock.py cargo nextest run --build-jobs 4 --test-threads 4 -p api --test api_suite_4 --no-fail-fast --show-progress=none --status-level=pass --final-status-level=fail -E 'test(review048a_scan_) | test(review048a_control_no_scan) | test(review_efae_scan_during_deferred_delete) | test(review_0da_real_reassignment) | test(review_f7_staged_replay_and_confirmed_guards)'
```

- [ ] **3. 用同一规范化规则保留两条路径。** 在 `library.sql` 给转换意图增加 `old_path_key TEXT NOT NULL` 和 `strm_path_key TEXT NOT NULL`，各建索引。在 `register_pending_strm_transition` 中从已核验账本取原 key，目标用与 `library_files` 相同的 `canonical_recorded_key`。登记时复查任何一端是否已由其他转换占用。两个阶段都保护两端，阻止扫描创建第二条记录，也防止扫描更新已有版本使恢复校验失效。读取时不能做文件 IO。

```sql
SELECT EXISTS (
  SELECT 1 FROM pending_strm_transitions WHERE old_path_key = ?1
  UNION ALL
  SELECT 1 FROM pending_strm_transitions WHERE strm_path_key = ?1
)
```

- [ ] **4. 规划和落库都要拦截。** 将 `plan_paths_with_intake_pins`、`plan_video_paths` 的删除检查替换为统一判定。写事务在计算 `path_key` 后、更新或复用文件前用同一连接重查。普通扫描仅跳过这一项，保留其他文件和发布 ID 的对应关系。携带 Watch 证明时返回 `StoreError::Protected`，不登记成功回执或事件，保持原有重试能力。增加在规划后、写入前调用登记的竞态测试，分别验证普通批次和 Watch。
- [ ] **5. 保持原来的恢复责任。** 只有确认、回滚或安全终止才释放转换保留。删除本地文件时，确认事务必须同时写入删除意图再清除转换记录。`delete_local=false` 在确认后释放原片。旧路径被替换时按设备、inode、大小和时间验证，保留新文件并进入路径复核，禁止按文件名直接删除。在播时旧片仍等 Stop。额外测试扫描后替换原片、同一目录重建、活动播放及不删除原片四种输入。
- [ ] **6. 复跑步骤 2 和新增对照。** 要求每个阶段只有原 ID，重放两次仍无重复，其他文件正常入库。检查已有重复记录时只导出两个 ID、路径、来源版本和播放引用供人工核对，不能据扩展名批量删文件。后续提交建议为 `fix(store): reserve both paths until STRM transitions settle`。

### S2 · P2 · 目标标为缺失后回滚，原视频仍显示缺失

[目标无效且原片身份一致](../../../crates/api/src/strm_transition/recovery.rs#L187) 时触发回滚。[回滚更新](../../../crates/store/src/library_write/strm_transition/intent.rs#L509) 恢复路径、版本和 stat，没有同步清理 `missing_at` 和 `presence_state`。之前的 [缺失处理](../../../crates/store/src/ledger_presence/lifecycle.rs#L33) 已撤销探测工作。实测原片文件存在，账本路径已回到 MKV，但状态仍为 Missing。

**接口**　保持 `Store::revert_committed_strm_transition(&self, transition_id: &str) -> Result<bool, StoreError>` 的用途。将匹配且已核验的回滚后处理提取到 `crates/store/src/library_write/strm_transition/revert.rs`。使用现有 `PresenceBatch::capture`、`PresenceBatch::settle` 和 `crate::ledger_presence::source_restored`，禁止从事务内再次调用 Store 写入口。

- [ ] **1. 先加测试。** `review048a_revert_missing` 在提交后移走目标，以 Verify 记录 Missing，再从真实恢复入口回滚。补测重启两次、目标只有权限错误、原片换成其他内容以及原路径另有归属。后三者均不能把错误对象宣布为可用。

```rust
assert!(old.is_file());
assert_eq!(restored.path, old);
assert_eq!(restored.presence, domain::FilePresence::Present);
```

- [ ] **2. 运行命令。** 预期当前只有新增的缺失回滚用例出现 `Missing != Present`。

```sh
python3 scripts/with-build-lock.py cargo nextest run --build-jobs 4 --test-threads 4 -p api --test api_suite_4 --no-fail-fast --show-progress=none --status-level=pass --final-status-level=fail -E 'test(review048a_revert_missing) | test(review_f7_reversion_unknown_double_bump_and_reuse_guards) | test(review_f462_missing_strm_keeps_deferred_movie) | test(review_efae_stop_after_strm_without_duration)'
```

- [ ] **3. 在原回滚事务恢复可用性。** 先由 API 无锁核对原片身份。Store 内按当前 ID 取得 Media 和旧 presence，调用 [PresenceBatch::capture](../../../crates/store/src/library_write/presence.rs#L19)。保留原 UPDATE 的版本、Library、根、路径和其他所有者检查，在同一 SET 中增加 `presence_state='present', missing_at=NULL`。只有实际更新恰好一条时才能继续。
- [ ] **4. 同事务结算。** 继续执行 [版本依赖重绑](../../../crates/store/src/library_write/strm_transition/intent.rs#L624)。从缺失恢复时调用 `crate::ledger_presence::source_restored(&tx, &fid_str, now_ms)?`，使用当前毫秒时间。已 Present 的回滚不重复创建探测工作。调用 `batch.settle(&tx)?` 更新投影，最后删除已处理意图并提交。更新零行沿用原复核流程，禁止刷新错误文件。任何异常应回滚整笔事务。
- [ ] **5. 复跑步骤 2。** 通过公共查询校验原片可选、缺失列表不含该 ID、进度和版本仍正确，重复恢复不增加探测任务。后续提交建议为 `fix(store): restore file presence when reverting verified STRM targets`。
