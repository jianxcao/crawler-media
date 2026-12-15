# 第 29 轮 · 文件改归属后的探测交接、诊断与删库取消修复方案

> **For agentic workers** — 使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans` 逐项执行，以 `- [ ]` 跟踪进度。

**目标**　文件改归属后继续必要的媒体信息探测，隔离旧检测结论，并在删除 Library 时停止后续云查询。

**架构**　在 library.db 原事务内交接未完成工作，单独记录检测目标变更代次。云同步从首次查询前就纳入 Library 工作租约，网络和短暂发布临界区分离。

**技术栈**　Rust 2024、SQLite、axum、Tokio、现有 TheIntroDB 本地桩。

**依据**　静态审查 `92eab65f...fd7f5b8f`。[ADR-0008](../../adr/0008-sqlite-system-of-record.md)、[ADR-0012](../../adr/0012-library-removal.md)、[标记接口](../../api-contracts/self.md#L47-L53)。

## 共同约束

按 [AGENTS.md](../../../AGENTS.md) 先测公开接口。保持媒体信息 worker 和远程读取并发默认各 1、间隔 500 ms。禁止锁跨 IO 或 await。新测试放已登记模块或其子模块。不得修改文件源版本来表达季集变化，不清空仍有效的源级缓存。每个任务先按所列命令确认红灯，实施后重跑。

## 复核重点

1. 扫描任务已被确认接收，执行前换 Media，重启后仍可派发，见任务 1。
2. 合并时有运行中任务，旧结果无法写回，幸存者原有任务不受影响，见任务 1。
3. 同源文件改集、跨季或换 Media，再次改回也不能复用旧诊断，见任务 2。
4. 仅刷新时长、封面或调整相同覆盖集合的顺序，原诊断保留，见任务 2。
5. 第一集返回无匹配或命中时已删库，不启动第二次查询，不发布旧结果，见任务 3。

## 任务 1　P2 恢复已确认派发的媒体信息探测

[扫描派发](../../../crates/api/src/scan_probe_dispatch.rs#L107-L114)在 queued 时即可删除义务。[重新识别](../../../crates/store/src/library_write/reassign.rs#L210-L214)和[合并](../../../crates/store/src/media_operations/apply.rs#L385-L415)都会[取消活动单元及阶段状态](../../../crates/store/src/probe_tasks/retirement.rs#L57-L84)。没有新的义务时，文件可能一直缺少时长和轨道信息，直到其他操作再次发起探测。

- [ ] 在 `crates/store/tests/media_merge_recovery/probe_work.rs` 新增 `round29_metadata_handoff`。沿用现有重新识别和合并夹具，用 `insert_scanned_files` 产生义务，创建 kind 为 media_probe、stage 为 metadata 的任务，分别停在 queued 或 running。以 `ack_scan_probe_obligation_for_work(&ob, Some("old"))` 确认派发。执行 `reassign_files` 或推进 `advance_media_merge`，关闭再打开 Store。

```rust
assert_eq!(store.probe_job_units("old").unwrap()[0].status, "cancelled");
let pending = store.scan_probe_obligations(100).unwrap();
assert_eq!(pending.iter().filter(|o| o.ledger_id == fid).count(), 1);
assert!(!store.ack_scan_probe_obligation_for_work(&ob, Some("old")).unwrap());
```

- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p store --test store_suite_3 round29_metadata -- --test-threads=4`，预期重开后没有该文件的义务。
- [ ] 改 `crates/store/src/probe_tasks/retirement.rs`，在 `retire_stale_probe_units` 中收集实际被 MediaChanged 取消且仍处于 metadata 的 media_probe 文件。新增私有 `requeue_metadata(tx: &Connection, file_id: &str, now_ms: i64) -> Result<(), StoreError>`。只对 present、published 且仍可见的文件，在原事务内写入新义务。使用独立 reason 和递增时间戳区分过期确认，参考 `crates/store/src/library_write/source.rs`。同文件多次交接只保留一条。
- [ ] 重启后用新归属创建任务并确认，断言新任务可完成、旧任务不可发布。补做已完成 metadata、仅 fingerprint、缺失源和幸存者任务不额外入队的对照。重跑整个 `media_merge_recovery` 模块。
- [ ] 提交 `fix(store): hand off unfinished metadata probes on media changes`。

## 任务 2　P2 隔离旧季集的终态诊断

[同源更新](../../../crates/store/src/library_write/publish/file_row.rs#L88-L90)不推进文件版本。改变覆盖会清理已移除集的标记，但[批量诊断主查询和回退](../../../crates/store/src/probe_tasks/diagnostics_batch.rs#L245-L310)只按文件和源版本选取历史单元。[详情接口](../../../crates/api/src/http/marker_control/render.rs#L118-L122)可能把 S1E1 的 verified 或 no_match 显示给 S2E3。

- [ ] 在 `crates/api/tests/marker_standalone_control/round12_version_diagnostics.rs` 注册子模块 `round12_version_diagnostics/round29.rs`。复用 `seed_item`、`record_terminal_outcome` 和 `get_markers`。写 `round29_target_diagnostics`，保持文件 ID 和版本不变，分别改为同季另一集、另一季及另一 Media。检查新的目标行 `assert!(row["detection"].is_null())`，同时确认旧 Job 详情仍可查。再改回原集，直到新的检测完成前都不能显示旧结论。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 round29_target -- --test-threads=4`，预期仍看到旧 job_id。
- [ ] 在 `crates/store/src/schema/v1/library.sql` 给 library_files 与 probe_job_units 添加独立 `marker_target_revision INTEGER NOT NULL DEFAULT 1`，将其加入诊断查询索引。在 `crates/store/src/library_write/publish/file_row.rs` 比较变更前后的 Media 和排序后的覆盖集合，仅实际变化时递增。在 `crates/store/src/library_write/reassign.rs` 与 `crates/store/src/media_operations/apply.rs` 移动文件时同步递增。
- [ ] 更新 `crates/store/src/probe_tasks/connection.rs` 的创建和后续入队路径，以及 `crates/store/src/probe_analysis/reconcile.rs` 的分析入队路径，在原事务记录当前代次。`crates/store/src/probe_tasks/diagnostics_batch.rs` 主查询及回退查询都在排序和 LIMIT 之前约束代次相同，继续核对源版本，保留历史。
- [ ] 补测时长更新、覆盖重排、新检测完成后可见，重跑上述测试及 `api_suite_4 marker_standalone_control`，检查现有批量诊断规模测试。提交 `fix(markers): scope diagnostic history to the current file assignment`。

## 任务 3　P2 整季云同步遇到无匹配时绕过取消

[同步循环](../../../crates/api/src/http/marker_control/cloud.rs#L94-L126)在无匹配时直接进入下一集，只有[命中后的发布](../../../crates/api/src/http/marker_control/cloud.rs#L181-L198)取得租约。删除 Library 后仍可消耗上游配额。

- [ ] 在 `crates/api/tests/marker_standalone_control/review_fixes/cloud_sync.rs` 登记 `cloud_sync/removal.rs`。新增 `round29_cloud_removal`，为两集提供时长和 TMDB ID。用 `scripted_gated` 阻塞首集响应，发起删库并等到库已隐藏、取消已发出，再释放首集无匹配响应。第二集桩返回可辨识的上游故障，断言同步返回 `409 library.protected`，删除最终成功。不能在释放首集前等待删除完成，以免与正确的租约排空相互等待。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 round29_cloud -- --test-threads=4`，预期出现第二集上游错误或整批误报成功。
- [ ] 改 `crates/api/src/http/marker_control/cloud.rs` 的 `run_theintrodb_only`，在 blocking 闭包内按原 Library 取得一次 `acquire_bounded`，空目标直接结束。每次清除负缓存和查询前、返回后分支处理前检查 `lease.control().is_cancelled()`，取消即按已有冲突响应退出。已提交部分仍须唤醒章节截图任务。
- [ ] 给 `publish_direct_cloud_marker` 增加 `lease: &crate::library_lifecycle::LibraryWorkLease`，移除重复申请，保留源观察和 `put_cloud_marker_checked`。只在发布时进入 `lease.publish`。补首集命中、删除后同路径重建及正常全部无匹配对照。重跑整个 cloud_sync 模块。
- [ ] 提交 `fix(markers): stop season cloud lookups on library cancellation`。
