# 第 30 轮 · 下载任务选择、收集与删除修复方案

> **For agentic workers** — 使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans` 逐项实施，以 `- [ ]` 跟踪进度。

**目标**　让每次写入和收集都对应用户选中的那次投递，避免改动新任务、收集旧文件或删除替换任务。

**架构**　任务列表用 operation_id 标识一次确认投递。qBittorrent 在选择文件前检查当前写入归属，收集时根据实际下载位置解析路径。保留现有的本地快照、端点及提交前复查。

**技术栈**　Rust 2024、axum、rusqlite、现有 Downloader trait、回环 HTTP 桩。

**依据**　审查 `92eab65f...4ba06fcc`。[任务列表](../../api-contracts/self.md#L358)、[历史任务只读证明](../../../crates/store/src/download_operations/types.rs#L316-L329)、[上一轮删除测试](../../../crates/api/tests/subscription_e2e/round29_downloads.rs)。

## 共同约束

遵守 [AGENTS.md](../../../AGENTS.md)。只用测试目录和本地桩。读使用同一 subscribe 快照，禁止锁跨 HTTP 或磁盘 IO。保留 Transmission 的会话校验。`qbit/downloader.rs` 已有 780 行，按职责抽出选择和收集模块。每项先跑红灯，修改后用同一命令确认转绿，再单独提交。

## 复核重点

1. 同端点、同哈希、不同归属时，替换任务文件优先级保持原值，见任务 1。
2. 元数据迟到或读取中途换任务，不能清除延期计划，见任务 1。
3. 未完成整包的临时目录和最终目录都有同名文件，不能选到旧文件，见任务 2。
4. 移动中、路径映射缺失或位置矛盾时保留待处理记录，见任务 2。
5. 删除框打开后、发送前替换任务，旧请求不能删掉新任务，见任务 3。

## 任务 1　P1 qBittorrent 会对其他归属的任务写入文件优先级

[延期重试](../../../crates/api/src/selective_files.rs#L227-L242)传入原操作的标签，[适配器](../../../crates/downloader/src/qbit/downloader.rs#L258-L295)只按哈希检查存在性，写入前的回调只检查本地状态和端点。使用真实 QbitDownloader 与回环桩复现，期望标签 cm-op:old，实际 cm-op:other，仍发送 priority=0 并返回 Some(1)。正确标签的对照通过。

- [ ] 在 `crates/downloader/tests/qbit.rs` 注册子模块 `qbit/selection_owner.rs`。用 FakeServer 保存任务当前优先级，设置两集，默认都下载。写 `round30_selection_owner`，分别让第一次查询就换标签、返回文件后换标签、无标签及始终归属正确。断言外部可见的文件选择和接口返回值。

```rust
let target = SelectionTarget {
    hash: HASH, session_id: None, task_instance_id: None, ownership_tag: Some("cm-op:old"),
};
let result = client.select_files(&target, &|n| n.ends_with("E02.mkv"), &|| true).unwrap();
assert_eq!(result, None);
assert_eq!(fixture.priorities(), [1, 1]);
```

- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p downloader --test qbit round30_selection -- --test-threads=4`，预期返回 Some(1)。
- [ ] 在 `crates/downloader/src/qbit.rs` 注册 `crates/downloader/src/qbit/selection.rs`。把 `crates/downloader/src/qbit/downloader.rs` 中 select_files 主体移到该模块。新增私有 `matches_selection_owner(info: &TorrentInfo, target: &SelectionTarget<'_>) -> bool`，要求哈希匹配、非空 cm-op 标签逐项精确匹配。获取文件前和文件返回后核对，先通过现有 still_current 再发起最后一次远端复查。证据不足返回 Ok(None)，不发送 filePrio，不用历史只读标签授予写入权限。
- [ ] 在 `crates/api/tests/subscription_e2e/f1_selective_files.rs` 复用 deferred_pack 流程，在同一桩替换任务并补齐文件列表。执行 Transfer 后断言 `load_pending_selective(id)` 仍有原计划。正确 owner 下应仅跳过第一集。运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test subscription_e2e f1_selective_files -- --test-threads=4`。
- [ ] 提交 `fix(qbit): verify the live operation tag before file selection`。记录协议限制，按哈希写入无法原子验证最后一次查询与写入间的远端替换，不能承诺彻底消除该时间窗。

## 任务 2　P1 未完成整包从错误目录收集

[两次观察](../../../crates/downloader/src/qbit/downloader.rs#L219-L251)验证位置稳定，但[拼路径](../../../crates/downloader/src/qbit/downloader.rs#L534-L551)固定用 save_path。回环桩返回 progress=0.5、download_path=/temp、content_path=/temp/Pack、save_path=/finished。E01 完成、E02 未完成，实测返回 `(["/finished/Pack/E01.mkv"], false)`。该目录若有旧文件，硬链或复制可能收集错误内容。

- [ ] 在 `crates/api/src/delivery_tests/qbit_collection.rs` 扩展 `start_qbit_metadata_stub`，新增 `round30_active_path`。在两个映射目录写入不同字节，返回同一操作标签和上述状态。断言 `assert_eq!(files, vec![temp_root.join("Pack/E01.mkv")])`、`assert!(!done)` 并核对源文件内容。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --lib round30_active_path -- --test-threads=4`，预期指向最终目录。
- [ ] 在 `crates/downloader/src/qbit.rs` 注册新文件 `crates/downloader/src/qbit/storage.rs`，从 `crates/downloader/src/qbit/boost_ops.rs` 抽取现有 `resolve_qbit_effective_dir` 及所需的偏好和映射判断。供 `crates/downloader/src/qbit/downloader.rs` 的 collectable_paths 共用，返回 `Result<(Vec<PathBuf>, bool), DownloaderError>`。完成任务核对 content_path 与 save_path，未完成任务结合 download_path、临时目录设置和 content_path 核实位置后再映射。仅选择已完成且非零优先级的文件，不给已完成文件机械追加临时扩展名。
- [ ] 补测全局临时目录、移动中、缺少映射、观察期间目录或完成状态变化、整包已完成。无法证明时返回空列表且 done=false，后续可重试。重跑 `qbit_collection` 及 `python3 scripts/with-build-lock.py cargo test -j4 -p downloader -- --test-threads=4`。提交 `fix(qbit): resolve the active directory before collecting completed files`。

## 任务 3　P1 删除确认可能指向替换后的任务

静态审查。[管理员列表](../../../crates/api/src/http/downloaders/task_listing.rs#L240-L245)以 Subscribe ID 和 enclosure 生成 ID。[弹窗](../../../web/components/task-center-view.tsx#L372-L379)保留旧对象。[删除请求](../../../crates/api/src/http/downloaders/tasks/pending_removal.rs#L18-L48)到达后按相同键重新读取，此时拿到的是 B 的完整证据。上轮覆盖的是请求开始后才发生替换的情况。

- [ ] 在 `crates/api/tests/subscription_e2e/round29_downloads.rs` 新增 `round30_stale_task_id`。确认 A，GET tasks 保存其 id，等 `f.force(Some(f.second))` 确认 B，再用旧 ID 调用 remove，分别传 delete_files=true 和 false。断言 `assert_eq!(status, StatusCode::CONFLICT)`、`assert_eq!(f.active(), owner_b)`，B 的任务和文件仍在。用新 ID 删除验证正常路径。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test subscription_e2e round30_stale_task_id -- --test-threads=4`。预期 A、B 的 ID 相同，旧请求会作用于 B。
- [ ] 修改 `crates/api/src/http/downloaders/task_listing.rs` 的 task_row_json，直接传 `&store::ObservedPending`，管理员已确认行使用 `pending:<subscribe_id>:<operation_id>`。无可验证归属的行仅展示，成员继续使用脱敏 ID。更新 `docs/api-contracts/self.md` 的不透明任务 ID 约定。
- [ ] 在 `crates/api/src/http/downloaders/tasks.rs` 的 parse_task_id 和 resolve_task、`crates/api/src/http/downloaders/tasks/pending_removal.rs` 的 RemovalTarget::capture 共用解析与快照查找，原操作已被替换返回 409，禁止回退到 enclosure。同步换源操作，保留执行前的 ensure_current、远端证明与提交条件。检查 `web/lib/api/downloaders.ts` 透传，`web/components/task-center-view.tsx` 对冲突关闭旧对话框并刷新，禁止自动确认新行。
- [ ] 回归 `subscription_e2e` 中的 round29_remove 和 round30_stale_task_id，更新依赖旧 ID 格式的测试，执行 `python3 scripts/with-build-lock.py pnpm --dir web typecheck`。提交 `fix(tasks): bind pending actions to the listed delivery`。
