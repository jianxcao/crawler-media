# 第 32 轮 · 下载共享文件保护与磁盘预留修复方案

> **For agentic workers** — 实施时必须使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，用 `- [ ]` 逐项跟踪。

**目标**　清理时保护停用 Downloader 上的普通任务，提交时计入同一 Downloader 的跨插件磁盘预留。

**架构**　Store 提供只供宿主使用的下载占用信息。预览、准备与删除共用一套保护规则。宿主在锁外读取磁盘余量，最终预留在 Subscribe 写事务内复核。

**技术栈**　Rust 2024、SQLite、rusqlite、Tokio、临时文件与回环 Downloader。

**依据**　审查 `92eab65f...8ac6af34`。[容量与文件回执](../../plugins/ui-and-api.md#L141-L143)、[预留合同](../../plugins/authoring.md#L414)、[停用实例保护](../../../crates/api/src/download_service/plugin_command_ops.rs#L338-L356)、[最低空间用例](../../../crates/api/tests/brushflow_boost/guards_and_budget.rs#L19-L77)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。所有文件操作使用临时目录，不接真实 Downloader。读走原有快照，writer 不跨文件、网络 IO 或 await。不得把其他插件的路径、任务或预留明细加入插件响应。既有 H&R、Library、转移保护和幂等回执继续生效。

## 复核重点

1. 停用实例仅有普通 Owned 下载，不同 hash 仍可能共享主机文件，见任务 1。
2. 预览后才出现的普通下载或 Subscribe 待处理任务也要阻止删除，见任务 1。
3. 已退役或删除的任务、本次清理自身不能永久阻塞，见任务 1。
4. 同一 Downloader 上其他插件的 unknown_held 在重启后仍占预留，见任务 2。
5. 两笔提交使用同一余量读数时不能同时突破下限，当前操作、其他 Downloader 和 released 记录不得重复扣除，见任务 2。

## 任务 1　P1 停用 Downloader 上的普通下载可能被误删共享文件

静态审查。A 的刷流任务已移除且保留文件。B 的普通任务以不同 hash 使用同一路径，仍有 Owned 记录。管理员[停用 B](../../../crates/api/src/http/downloaders/instances.rs#L351-L386)不代表远端任务已停。[清理上下文](../../../crates/api/src/download_service/plugin_command_cleanup.rs#L156-L196)只补充启用的实例和[刷流任务](../../../crates/api/src/download_service/plugin_command_ops.rs#L288-L317)。B 没有 boost_task_facts 时不会进入停用实例保护。[待处理订阅](../../../crates/store/src/download_operations/boost_queries.rs#L327-L339)只贡献 hash，挡不住不同 hash。准备和确认都可能放行 A 的主机删除。

- [ ] 在 `crates/api/tests/boost_cleanup_safety/round31.rs` 复用 `Retained::new(Layout::SamePath, false)` 和 `add_disabled_sibling` 的路径映射部分，新增 `round32_disabled_ordinary_sibling`。按[现有所有权夹具](../../../crates/api/tests/boost_cleanup_safety/target_mismatch.rs#L148-L169)写入 B 的普通下载及 Owned 记录，使用不同 hash，不创建刷流事实。第一组先建 B 再 prepare，第二组先取 `f.confirmation().await` 再建 B 并 confirm。

```rust
assert_eq!(op["state"], "rejected", "{op}");
assert_eq!(op["phase"], "protection-denied:shared-path");
assert_eq!(fs::read(&f.first).unwrap(), BYTES);
assert_eq!(f.fact().retained_bytes, 4096);
```

- [ ] 增加仅保留 pending_downloads 与关联 operation 的用例，验证预览标明受保护。加入已明确 retired、Deleted、只剩 A 本身三组对照，确认可完成清理且 `assert_eq!(f.fact().retained_bytes, 0)`。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 round32_disabled_ordinary_sibling -- --test-threads=4`，确认现状至少一条路径误放行。只使用临时文件。
- [ ] 在 `crates/store/src/download_operations/boost_queries.rs` 的 `BoostProtectionSets` 增加 `ordinary_downloaders: HashSet<DownloaderId>` 和 `unresolved_pending_downloader: bool`。在 `load_boost_protection_sets` 已有的 Subscribe 快照中按 downloader_id、ownership_tag 排除已有刷流事实的记录，收集未退役普通 Owned 下载。pending 项按 operation_id 取得冻结实例，缺失且无法确认归属时标为未知。保留原 hash 保护，排除已经明确删除、退役的任务。
- [ ] 在 `crates/api/src/download_service/plugin_command_ops.rs` 给 `ActiveSiblings` 增加 `include_ordinary(&mut self, protections: &store::download_operations::BoostProtectionSets)`，以独立实例集合合并到枚举和 has_active 判定。停用或缺失的 B 不发 RPC，缺少原始路径证据按 unknown 处理，不能用当前映射推断旧位置。启用实例继续读实时文件。未知归属不能当作无其他任务。
- [ ] 在 `crates/api/src/plugins/boost/preview.rs` 的 `sibling_active_paths` 和 `crates/api/src/download_service/plugin_command_cleanup.rs` 的 `read_protection_context` 接入同一逻辑。保证 prepare、confirm 分别重新采集，拒绝时不写文件完成回执、不释放保留字节。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 boost_cleanup_safety -- --test-threads=4`。确认已知不相交根、映射替换、部分证据及新场景全部通过。
- [ ] 单独提交 `fix(downloads): protect ordinary downloads on disabled instances during cleanup`。

## 任务 2　P2 跨插件预留漏算，最低可用磁盘空间可能被突破

[提交检查](../../../crates/api/src/plugins/boost/cycle_submit.rs#L322-L346)使用[当前插件的快照](../../../crates/store/src/download_operations/boost_queries.rs#L78-L98)。[最终事务](../../../crates/store/src/download_operations/boost.rs#L208-L229)按[插件与实例组成的 quota_key](../../../crates/api/src/plugins/boost/config.rs#L267-L269)核算余额，没有对共享磁盘预留二次核对。

用仓库 subscribe.sql 与生产查询条件在内存 SQLite 验证。cm.boost 在同一实例预留 4096 字节，状态 unknown_held。org.example.brush 提交另一 hash，当前插件和配额查询都返回 0。可用 12000、最低 5000、新任务 4096 时，现算剩余 7904，计入两笔后为 3808。该实验验证查询范围和算术，未执行真实下载。

- [ ] 在 `crates/api/tests/brushflow_boost/guards_and_budget.rs` 增加 `round32_shared_disk_reservation`，沿用 `BrushEnv::new(4096)`、`set_disk`，按[未知结果夹具](../../../crates/api/tests/builtin_boost.rs#L107-L148)在同一 Downloader 留下另一插件的 unknown_held，重开后执行新一轮。两个插件预算和任务名额都充足，路径与分类一致，hash 不同。

```rust
assert_eq!(result["added"], 0);
assert!(env.dl.task_snapshots().unwrap().is_empty());
```

- [ ] 在 `crates/store/tests/download_operations/active_limit.rs` 增加 `round32_shared_disk_final`。两笔操作都先取得相同磁盘读数，先提交 A 再让 B 以旧读数进入 final。断言 `assert!(second.is_err())`，B 未进入 submitting。另覆写 A 为 released、其他 Downloader 或仅当前预留时均应成功，恰好剩余 5000 也应成功。
- [ ] 先运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 round32_shared_disk_reservation -- --test-threads=4`，确认当前错误添加。Store 测试先用现有提交输入复现两笔均成功，再随接口补充读数。
- [ ] 在 `crates/store/src/download_operations/types.rs` 给 `CommitBoostFinalInput` 新增必填 `disk_headroom_bytes: u64`，表示锁外最小可用字节减最低保留值和本轮额外预留后的余量。负余量直接拒绝。用 `rg -l 'CommitBoostFinalInput \{' crates` 找到全部构造点，非磁盘测试显式给足余量。
- [ ] 在 `crates/api/src/plugins/boost/cycle_submit.rs` 让 `check_boost_payload_guards` 返回 `Result<u64, (&'static str, &'static str)>`，保留大小校验及磁盘不可读时的拒绝，空 plugin_id 仍返回 reservation_unavailable，避免改变原有失败语义。移除以插件快照作磁盘判定的部分。同步 `crates/api/src/download_service/boost.rs` 的 `validate_boost_payload_guards`、`prepare_boost_reservation` 和 `crates/api/src/download_service/audit_round1_boost_tests.rs`。预留前拒绝单笔已经超限的提交，不改变对外插件快照。
- [ ] 在 `crates/store/src/download_operations/boost.rs` 增加 `check_disk_headroom(tx: &rusqlite::Connection, res: &BoostReservationRecord, input: &CommitBoostFinalInput) -> Result<(), StoreError>`。在 final 事务写入前汇总同一 downloader_id 下其他 operation 的 provisional、final、unknown_held。用 checked_add 加 verified_bytes，超过 headroom 或溢出则拒绝。插件预算、小时限制与活动数仍各自校验。
- [ ] 在 `crates/store/src/plugins/types.rs` 增加 `PluginError::InsufficientDiskSpace`，由 `handle_commit_boost_error` 释放本次临时预留并返回原有 `insufficient_disk_space`，保留其他操作的预留。同步穷举匹配。
- [ ] 重跑 API 新用例和 `python3 scripts/with-build-lock.py cargo test -j4 -p store --test download_operations -- --test-threads=4`、`python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 brushflow_boost -- --test-threads=4`。确认并发上限、预算、重启和磁盘下限均符合预期。
- [ ] 单独提交 `fix(downloads): account for shared disk reservations at final admission`。
