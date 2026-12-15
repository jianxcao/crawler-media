# 第 27 轮订阅删除与任务快照修复方案

> 实施时使用 Superpowers `subagent-driven-development` 或 `executing-plans`。逐项执行，验证通过后勾选对应步骤。

**目标**　删除订阅时保护后来添加的同哈希任务。远端已删除的记录可以安全重试，单次删除的查询成本只随相关记录增加。

**架构**　把待处理记录的定位信息和当前远端任务的删除授权分开。Store 按目标读取历史记录，API 在冻结的下载器上核验实时归属，远端操作结束后按快照版本结算。三个任务按顺序实施。

**技术栈**　Rust 2024、axum、rusqlite、SQLite、Transmission 和 qBittorrent。

**依据**　审查 `92eab65fba45ef0ff3a158dab955796bee93e4b0..58a9fac1`。参见 [下载归属账本](../../database/subscribe.md#L331)、[第 26 轮退役方案](2026-12-13-marker-detection-round-twenty-six-retirement.md) 和 [AGENTS.md](../../../AGENTS.md#L34-L35)。

## 审查实测

在 `58a9fac1` 的临时测试副本中走真实 axum 路由，下载器使用本地 Transmission 桩。下列都是修复前的结果。

| 输入 | 实测结果 |
| --- | --- |
| 首次远端删除后切只读，重启前重新加入无原标签的同哈希实例 99 | 重试返回 200，`removed_from_client=1`，实例数从 1 降到 0 |
| 同一路径改为 `imported` 且重启后远端确实为空 | 返回 502，错误码 `subscription.downloader_cleanup_failed` |
| 删除无关联的普通任务，同下载器分别有 1、64、1,024、4,096 条其他 Submitted 记录 | 通过 `SQLITE_TRACE_ROW` 分别观察到 1、64、1,034、4,136 行，包含每页多取的下一行 |

## 共同约束

- 保留原有共享引用保护、下载器退役准入、只读和维护模式的响应。读快照在发起远端请求前释放，网络请求和文件检查均在写锁外。API 写入走现有前台准入，获得目标库 writer 后再核对。
- HTTP 用例沿用 `crates/api/tests/download_service_remediation/round26_retire_r3_r4.rs` 的 `setup_dynamic_two_tx_fixture` 和重开数据目录的方法。在同目录新建 `round27_removal.rs`，由 `crates/api/tests/download_service_remediation/round26_retire.rs` 引入，测试名以 `round27_` 开头。只操作 `/tmp` 中的数据和本机回环桩。
- 每项先以用例全名替换下面第一条命令中的 `round27_` 确认失败，再改实现、复跑。最后运行下列命令，检查测试计数大于零。每项单独提交对应源码和测试。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 round27_ -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 round26_retire -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p store --test download_operations -- --test-threads=4
```

## 重点复核

| 输入 | 必须观察到的结果 | 任务 |
| --- | --- | --- |
| 重启后原哈希对应一个没有归属标签的新实例 | 新实例及其文件保留，旧归属不能覆盖新实例 | 1 |
| 下载器 ID 未变但地址改变，或远端查询超时 | 不把无法证明的任务当成已消失 | 1 |
| 已入库的 HTTP Torrent，远端成功后本地进入只读 | 恢复可写后重试可结算，不再发送删除请求 | 2 |
| 另一个订阅仍引用同一下载器和哈希 | 删除本次引用后，存活引用与远端任务保留 | 1、2 |
| 多千条无关操作，目标含大小写差异与重复标签 | 删除结果相同，读出的记录只包含相关候选 | 3 |

## 任务 1　远端删除必须有当前归属证明

**位置**　`crates/api/src/http/subscriptions/removal.rs` 的 `proven_task_identity_for_pending`，`crates/api/src/http/subscriptions/task_removal.rs` 的 `plan_frozen_client`、`remove_exclusive_task`、`delete_planned_task`。核对 `crates/downloader/src/transmission.rs` 的 `owned_identity` 和 `delete_task_instance`。

**接口与断言**　在 `removal.rs` 增加 `verify_removal_target(client: &dyn Downloader, hash: &str, owner: &store::DownloadOwnershipRecord) -> Result<RemovalDecision, DownloaderError>`。`RemovalDecision` 分为 `Live { task_instance_id: Option<String>, session_id: Option<String> }`、`Absent` 和 `Preserve`。重试后检查 `assert!(torrents.iter().any(|(id, h, _)| *id == 99 && h == &f.hash));`，并核对 `assert_eq!(std::fs::read(path).unwrap(), original_bytes);`。

- [x] **写失败用例**　`round27_retry_preserves_readded_torrent` 通过 HTTP 投递到 A，记录 H。调用 `DELETE /api/v1/subscriptions/{id}?delete_torrents=true`，让桩在删掉远端任务后暂停响应，切只读并释放响应。确认首次返回 409，重开 Store 与 DynamicDownloader，在 A 加入 `(99, H, [])` 和独立测试文件，重试。断言 99 和文件仍在，新实例没有被标为已删除。
- [x] **确认失败**　现有逻辑在 `owned_identity` 找不到标签时从 pending 读回 H，最终发送 `delete_task(H, true)`。记录重试响应、桩中的实例列表和文件内容。再测相同 ID 改配到持有 H 的 B，B 也须保持不变。
- [x] **分离定位与授权**　在 `removal.rs` 中让历史哈希只参与查找和共享引用比较。定义模块内 `RemovalDecision`，分别表达已验证的在线目标、已确认不存在、必须保留。在线目标携带 H 以及核实过的可选实例 ID 和会话。查询失败继续返回错误，不得转换成“不存在”。
- [x] **执行前复核**　在冻结的客户端上读取与原投递匹配的归属记录，检查端点。支持标签的客户端检查当前归属标签，无标签客户端核对原回执的端点、会话和实例。能按实例删除时使用 `delete_task_instance`。若有同哈希异主任务或证据不足，保留任务和待处理记录并返回现有归属错误。仅比较哈希不能放行。共享引用检查必须先于任何删除。
- [x] **验证并提交**　同一实例仍在且归属有效时仍可删除。无标签实例变化、查询出错、共享引用和端点变化均不删除。核查无意外刷流清单、配额或归属变动，运行本项及原重试测试。提交 `fix(api): verify live task ownership before subscription removal`。

## 任务 2　已入库记录也能从远端成功、本地失败中恢复

**位置**　`crates/api/src/http/subscriptions/deletion.rs` 的 `persisted_pending`、`crates/api/src/http/subscriptions/removal.rs`、`crates/api/src/http/subscriptions/task_removal.rs`，`crates/store/src/pending_progress.rs` 与 `crates/store/src/pending_progress/connection.rs`。

**接口与断言**　任务 1 返回 `Absent` 时，复用 `mark_deleted_task_ownership` 和 `persist_removed_pending`，避免将当前任务不存在当作删除新实例的许可。检查 `assert_eq!(st_ok, StatusCode::OK);`、`assert!(reopened.load_pending_state(f.sub_id, "imported").unwrap().is_empty());` 和 `assert!(reopened.get_subscribe(f.sub_id).unwrap().is_none());`。

- [x] **写失败用例**　`round27_retry_imported_after_read_only` 复用任务 1 的时序，在首次删除前执行 `mark_pending_imported(sub_id, &[enclosure])`。确认只读错误后 `load_pending_state(id, "imported")` 仍有一条记录。重启时保持远端为空。另跑 `active` 对照。
- [x] **确认失败**　检查已入库分支重试返回的错误和残留订阅。删除收集两个状态，`load_pending_info_hashes` 只读取 `active`，重启后已无远端标签可补回哈希。
- [x] **按删除范围查询**　在 Store 新增 `pending_hash_for_removal(SubscribeId, &str) -> Result<Option<String>, StoreError>`，按订阅、enclosure 精确读取 `active` 或 `imported` 的非空哈希。保持进度轮询使用的原接口只读活动记录。使用该查询为任务 1 提供定位信息，核对下载器和原归属，缺证或冲突时保持可重试。
- [x] **结算已消失的目标**　同一端点已明确查无该任务时跳过文件暂存和远端删除，仅对原快照中的归属、已有删除意图与 pending 做幂等结算。跨库写入仍按现有顺序和准入执行。先写成功再清理旧引用，不扩大到后来创建的同哈希记录。继续满足现有 `removed_from_client` 的响应约定。
- [x] **验证并提交**　两种状态重试均成功，旧归属变为 `Deleted`，原订阅和目标 pending 消失。保留其他订阅、不同下载器和不确定远端状态的对照。提交 `fix(store,api): reconcile imported subscription removals after restart`。

## 任务 3　按删除对象查询归属及未独立登记归属的投递

**位置**　`crates/api/src/http/subscriptions/task_removal.rs` 的 `capture_task_deletion_snapshot`，`crates/store/src/download_operations/{mod.rs,ownership.rs,operations.rs}`。新增 `crates/store/src/download_operations/deletion_snapshot.rs`，必要时调整 `crates/store/src/schema/v1/subscribe.sql` 的索引。

**验收断言**　删除相同目标后比较 `assert_eq!(large.delivered_rows, small.delivered_rows);` 和 `assert_eq!(large.removed_tags, small.removed_tags);`。仅对目标查询记录统计，不能把无关准备工作算入。按 `EXPLAIN QUERY PLAN` 复核 `find_download_ownership_by_hash` 的 `LOWER(info_hash)` 也能使用完整索引键。

- [x] **写规模用例**　在 `crates/api/tests/boost_cleanup_safety/round24_boost_delete_scale.rs` 的公开 DELETE 夹具基础上新增 `round27_delete_ignores_unrelated_submitted`。固定一个目标，分别放入 64、1,024、4,096 条同下载器其他哈希的 Submitted 记录。另测同哈希多标签、有归属、已退役及只有订阅 enclosure 的记录。纯查询造数使用 `relax_sync_for_scale_seed()`，持久化重试用例维持正常同步。
- [x] **确认失败**　通过读连接的返回行数、虚拟机步数和最终归属验证，避免对 SQL 文本或墙钟做断言。审查时使用仓库 DDL、原分页查询、每页 100 条和内存 SQLite 复测，1,024 条需 11 页、约 40.6 万步，4,096 条需 41 页、约 573 万步。该数据仅衡量分页查询，不包含网络和归属查找。
- [x] **实现定向查询**　新增 `Store::submitted_without_ownership_for_hash(DownloaderId, &str) -> Result<Vec<DownloadOperationRecord>, StoreError>` 和 `Store::owned_for_enclosure(DownloaderId, SubscribeId, &str) -> Result<Vec<DownloadOwnershipRecord>, StoreError>`。前者按下载器、规范化哈希、Submitted 和未退役条件过滤，用 `NOT EXISTS` 排除同下载器、同标签的任意归属记录，保持原更新时间和操作 ID 排序。后者只取指定订阅和 enclosure 的 Owned 行。
- [x] **替换分页**　保留单次 Subscribe 读快照和标签去重。复用 Store 行映射，避免每条候选额外查一次归属。检查各写入处是否统一规范化哈希，保证大小写和首尾空格语义一致。用查询计划检查现有哈希索引和订阅索引，确需时补匹配谓词的索引。保留原远端删除后按版本比较写入，禁止事后批量覆盖。
- [x] **验证并提交**　目标不变时，返回的业务行数不随无关历史增加，查询步数只允许索引深度带来的小幅变化。验证晚到投递仍保留、已退役行不复活、每个目标标签只结算一次。提交 `perf(store): scope deletion snapshots to referenced downloads`。
