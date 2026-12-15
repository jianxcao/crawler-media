# 下载器文件归属与删除恢复修复方案

> 实施时使用 Superpowers `executing-plans` 或 `subagent-driven-development` 逐项执行。每项先运行失败用例，通过后再勾选。

**目标**　清理只能作用于原任务的文件。删除回执丢失、存储卷短暂离线或配置退役时，保留足够的证据核算磁盘占用。

**架构**　沿用 Rust、axum、SQLite 和现有 `delete_intent`。下载器路由给出一次确定的路径映射。前台、后台和配置退役都以原删除意图为依据，通过任务 revision 防止重复结算。

**审查基线**　`feat/marker-detection` 的 `cd2b96b7`，比较基点 `92eab65fba45ef0ff3a158dab955796bee93e4b0`。依据 [ADR-0013](../../adr/0013-wasm-plugin-runtime.md)、[刷流文件操作约定](../../plugins/authoring.md) 和 [上轮方案](2026-12-08-marker-detection-round-twenty-four-downloads.md)。

## 共同约束

- 使用现有 `api_suite_2` 的 `boost_cleanup_safety` 模块。新用例以 `round25_` 开头。将文件恢复测试放在 `crates/api/tests/boost_cleanup_safety/round25_recovery.rs`，从同目录的 `round24_host_evidence.rs` 用 `#[path = "round25_recovery.rs"] mod round25_recovery;` 引入，复用父模块的下载器夹具。
- 只操作临时目录和本地回环桩。通过 HTTP、插件命令结果、Store 快照和实际文件内容验证行为。远端核实、文件系统访问和 SQLite 读写分阶段进行。写入时复查 revision。[仓库约定](../../../AGENTS.md#硬性规则)
- 每个任务先运行文末第一条命令，将过滤词换成该任务的测试名。确认失败符合下述观察。完成修改后重跑单例和对应套件，按任务单独提交。

## 重点复核

| 条件 | 预期结果 | 任务 |
| --- | --- | --- |
| 原路径出现同长度的新文件 | 拒绝为替换文件生成清理计划 | 1 |
| 两台下载器共享容器路径，各自映射到不同卷 | 任务清单和清理根都属于目标下载器 | 2 |
| 原挂载点暂时由空目录占用 | 继续计费，原卷恢复后可重新核实 | 3 |
| HTTP 删除丢失回执，随后通过插件重试 | 与后台核实得到相同配额结果 | 4 |
| 保留文件后在对账前删除下载器配置 | 文件清单和保留字节可恢复 | 5 |

## 1. 首次准备清理时沿用原文件身份 · P1

**已复现**　复用 `assert_delayed_file_removal_and_same_name_replacement_controls`。后台已识别同名替换文件并保留配额，随后调用 `downloader.prepare-cleanup`、预览并确认 `downloader.delete-files`，返回 `succeeded`，替换文件消失。自动清理也使用同一个准备入口。

- [x] 编写 `round25_reject_replacement_before_prepare`。先用 HTTP 删除任务，在文件消失前用 rename 将原路径替换成等长、不同 inode 的文件。运行 `boost.run` 后申请清理，断言拒绝、无可执行句柄、替换文件内容完整。另测原文件未变时预览及确认可以成功。
- [x] 修改 `crates/api/src/download_service/plugin_command_cleanup.rs::execute_prepare_cleanup` 和 `plugin_command_cleanup_identity.rs`。从 `parse_delete_intent(&tf)` 取得已有的 `HostFileEvidence`。在 `observe_planned_file_identities_with_prior` 增加 `host_evidence: Option<&HostFileEvidence>` 参数，沿用现有返回类型。
- [x] 对带原始证据的条目逐一匹配路径、规范路径和存储根。用同一次文件观测比较类型、设备、inode、长度和纳秒修改时间，再将该观测写入计划。替换返回 `file-identity-mismatch`，证据缺失或根不可验证返回 `manual-cleanup-required`。保留原有过期计划的文件版本与已删进度校验。
- [x] 补测多个文件中只替换一个、计划过期后再准备和已授权自动清理。检查整个计划被拒绝时其他文件也保持原内容。运行 `boost_cleanup_safety`。

## 2. 隔离非默认下载器的路径映射 · P1

**已复现**　默认 qBittorrent 的环境配置将 `/downloads` 映射到卷 A，显式下载器 C 的数据库行映射到卷 C。对 C 请求仅删除任务后，文件清单指向 A，允许根指向 C。准备清理返回 `path-outside-allowed-roots`。两端各有一份同名文件。

- [x] 在 `crates/api/tests/boost_cleanup_safety/round24_effective_default.rs` 增加 `round25_nondefault_uses_own_volume`。让两个文件内容不同。显式删除 C 的任务并保留文件，检查清单、证据与允许根均指向 C。预览和确认后只应删除 C 的文件。
- [x] 修改 `crates/api/src/delivery.rs` 的 `client_for_store_id` 和 `resolve_frozen_action_target`。两个显式非默认分支都使用该行自己的映射。将仅用于这两个分支的 `connect_downloader_row` 收窄为 `fn connect_downloader_row(row: store::DownloaderRow) -> Result<Arc<dyn Downloader>, DownloaderError>`，调用 `row_to_chosen(row, &DownloaderEnv::default())`。默认分支保留启动配置覆盖。
- [x] 在 `crates/api/src/download_service/task_delete_boost.rs` 核对已映射绝对路径的处理。让暂存使用与冻结客户端一致的有效映射，避免在远端查询返回后重新读取默认 ID 改变根。检查 `plugin_command_cleanup.rs::resolve_host_roots` 对默认环境覆盖和数据库映射冲突的处理，要求有效根与原证据一致。
- [x] 覆盖显式默认、显式非默认、无环境映射以及请求期间切换默认值。用同样的双卷数据检查 Transmission 和已完成文件的读取路径。运行 `boost_cleanup_safety` 和 `download_service_remediation`。

## 3. 原存储卷恢复后重新核实删除结果 · P2

**已复现**　删除前已确认文件和根。RPC 期间移走原目录并在原位置建立空目录，第一次结算正确保留 4,096 字节。随后在原卷删除文件并挂回同一目录。运行 `boost.run` 和重复 HTTP DELETE 后仍计费 4,096 字节，准备清理返回 `manual-cleanup-required`。

- [x] 写 `round25_recheck_after_original_mount_returns`，复用 `assert_disappearing_mount_root_keeps_quota_billed` 的目录移动方法。先断言空目录期间仍计费，恢复原根后只运行一次同步，期望 `Cleaned` 且保留字节归零。
- [x] 在 `crates/api/src/download_service/task_delete_boost.rs` 扩展 `HostAbsenceProof`，用 `RetryableObservation` 表示原始证据完整、当前无法核实原根或读取文件。将 `verify_host_files_absent` 的暂时不可读和存储根身份不符分支归入该状态。保留已确认替换、原证据不足和文件确实消失三个不同结果。
- [x] 在 `settle_deleted_boost_fact_from_intent` 中对待重查状态沿用 `awaiting_file_removal` 和原始证据，复用 `OriginalStillPresent` 的幂等处理。原根与文件身份均未核实前继续计费。确认 `plugins/boost/cycle.rs::sync_live_task_facts` 能在下轮重新检查。
- [x] 分别验证原卷带文件恢复、原卷已删文件恢复、原卷未恢复、同名替换四种结果，重复同步与重启后再次核对预算。

## 4. 插件重试时按持久化的删除方式结算 · P2

**调用链核对**　HTTP 请求删除文件并丢失回执后，任务仍携带 `pending`。如果先调用插件 `downloader.delete-task`，远端任务已不存在时，`resume_pending_delete_intent` 直接写入已完成的 `RetainedOnly`。后台只重查待处理意图，已经删除的文件将继续占用配额。

- [x] 写 `round25_plugin_retry_after_http_receipt_loss`。沿用 `assert_lost_receipt_delete_files_true_and_false_mirror` 的两个任务，在首次同步前按任务 ID 分别发出插件命令。比较先插件重试和先周期同步两种顺序。已删除文件的任务期望 `Cleaned`，保留文件的任务期望 `RetainedOnly` 且保留 4,096 字节。
- [x] 修改 `crates/api/src/download_service/plugin_command_delete.rs::resume_pending_delete_intent`。端点一致且远端任务缺失时，用持久化的 `intent.delete_files` 调用 `settle_deleted_boost_fact_from_intent(store, tf, meta, intent, effective_delete_files, now)`。复用现有成功回执、冲突及错误映射。
- [x] 远端任务仍在时，保持插件仅移除任务的语义。核对实例、保护状态和当前文件清单后，再持久化这次保留文件的处置。测试这个分支不会向下载器发出删除文件的请求。运行 `boost_cleanup_safety`。

## 5. 配置退役前处理尚未结算的删除意图 · P2

**SQLite 验证**　用仓库的 Subscribe schema 和退役 UPDATE 语句，准备做种中、仅删除任务、意图仍为 pending 的刷流记录。退役后实际文件仍有 4,096 字节，记录变为 `cleaned`，两项字节数归零，清单被清空。HTTP 的退役前检查当前只核实投递及回滚。

- [x] 写 `round25_retire_after_keep_files_receipt_loss`。让下载器移除任务、保留文件并丢弃应答。立即 DELETE 下载器配置。验收成功退役后文件仍存在、保留字节为 4,096、清单可预览。远端无法核实时预期 503，配置和意图可重试。
- [x] 在 `crates/store/src/download_operations/boost_queries.rs` 增加 `pub fn list_unsettled_boost_deletes(&self, id: DownloaderId) -> Result<Vec<BoostTaskFactRecord>, StoreError>`。只取该下载器仍处于 `pending` 或 `awaiting_file_removal` 的记录。释放 reader 后再执行远端核实。
- [x] 在 `crates/api/src/download_service/reconcile_pre_delete.rs` 的退役准入期间处理以上候选。复用端点校验和删除结算，重新读取最终状态。遇到无法确认的远端结果、等待文件消失或并发版本变化时返回 `StillUncertain`，保留重试所需的配置。
- [x] 在 `crates/store/src/download_operations/retire.rs::retire_deleted_downloader_records` 的事务中保护未决意图。对于 App 已删除配置后进入恢复的记录，保留清单并将仍有未决删除意图的占用转为保留字节。对已完成、待清理和普通活跃记录分别验证现有退役语义。重复恢复不得清空清单或重复扣费。
- [x] 用 `Store::open` 重新打开数据目录，复核原文件、配额和清理能力。运行下载器退役及 Store 集成测试。

## 验收命令

各项单例及所属套件应全部通过。全部实现后独占运行一次 workspace 回归。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 round25_ -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 boost_cleanup_safety -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 download_service_remediation -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p store --test download_operations -- --test-threads=4
python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast
```
