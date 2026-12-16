# 第 32 轮 · 延迟声纹补采策略修复方案

> **For agentic workers** — 实施时必须使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，用 `- [ ]` 逐项跟踪。

**目标**　管理员选择“重新读取音频”后，即使等待同季初采再恢复，也只允许使用本次任务采到的音频。

**架构**　Store 在同一 Library 事务内从原单元读取采样策略，创建后继单元时原样传递。沿用现有按 job_id 筛选样本的逻辑。

**技术栈**　Rust 2024、SQLite、rusqlite、ProbeManager。

**依据**　审查 `92eab65f...8ac6af34`。[刷新合同](../../api-contracts/self.md#L51)、[延迟任务夹具](../../../crates/store/src/probe_tasks/audit_round1_probe_tests.rs#L370-L437)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。默认媒体信息 worker 1、远程读取并发 1、间隔 500 ms。只使用本地夹具，保留现有取消、退休和换源复查。不修改数据库结构。

## 复核重点

1. E01 明确要求 recapture，取消阻塞它的 E02 后，E01 仍要求重新采样。
2. 原策略为 reuse_valid 时，合法缓存仍然可用。
3. Library 自动检测关闭时，显式覆盖标记的选择仍生效。
4. 等待期间重启和连续两次扫描只产生一个后继单元。
5. 旧任务已有完全覆盖下一窗口的样本时，recapture 不采用旧任务证据。

## 任务 1　P2 延迟唤醒会把 recapture 改成 reuse_valid

静态审查。[查询](../../../crates/store/src/probe_analysis/deferred.rs#L50-L58)只读覆盖标志，[后继单元](../../../crates/store/src/probe_analysis/deferred.rs#L300-L309)固定写入 `reuse_fingerprint_cache: true`。[采集请求](../../../crates/api/src/probe_manager/analysis/capture.rs#L142-L146)由此改变策略，[缓存筛选](../../../crates/api/src/fingerprint_job/adaptive/cache.rs#L32-L41)不再限制 captured_job_id。原先存在相同源和窗口的缓存时，补采可能直接使用旧音频。

- [ ] 在 `crates/store/src/probe_tasks/audit_round1_probe_tests.rs` 扩展 `seed_blocked_deferred` 夹具，给 E01 的 `fp_spec` 传入布尔变量 reuse，保留现有调用场景。新增 `round32_deferred_capture_policy`，用 false、true 分别建库，保持自动检测关闭，结束 E01，取消 E02，分别在原进程和重新打开 Store 后扫描。

```rust
assert_eq!(store.requeue_all_ready_deferred_seasons().unwrap(), vec![(media, 1)]);
let active = store.active_probe_unit_for_ledger(&files[0]).unwrap().unwrap();
assert_eq!(active.reuse_fingerprint_cache, reuse);
assert!(active.is_explicit_marker_detection());
assert!(store.requeue_all_ready_deferred_seasons().unwrap().is_empty());
```

- [ ] 在 `crates/api/tests/adaptive_fingerprint_capture.rs` 扩展 `recapture_requires_new_job_evidence`，用上一步两种后继策略及同版本旧样本，断言 recapture 的新窗口证据 `assert_eq!(sample.captured_job_id, successor_job_id)`，reuse_valid 可复用原样本。同一 job 中断恢复仍允许自己的成功样本。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p store --lib round32_deferred_capture_policy -- --test-threads=4`，确认 false 分支实际为 true。
- [ ] 在 `crates/store/src/probe_analysis/deferred.rs` 为 `Pending` 增加 `reuse_fingerprint_cache: bool`。在 `current(conn: &Connection, file: &str) -> Result<Option<Pending>, StoreError>` 的 eligibility 表达式后追加 `u.reuse_fingerprint_cache`，用 `row.get(9)?`，保持已有列索引不变。
- [ ] 在同文件 `requeue_capture` 里传入 `p.reuse_fingerprint_cache`，保留 `force_fingerprint`、独立的媒体信息缓存策略和原计划。不得从 overwrite 推断采样方式。
- [ ] 重跑 Store 用例并运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 adaptive_fingerprint_capture -- --test-threads=4` 和 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test fingerprint_refresh_policy -- --test-threads=4`。两种策略、同任务恢复与取消后扫描均通过。
- [ ] 单独提交 `fix(store): preserve capture policy when waking deferred fingerprint work`。
