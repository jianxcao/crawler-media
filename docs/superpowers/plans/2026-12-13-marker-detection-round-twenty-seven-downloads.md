# 第 27 轮刷流文件保护和配额修复方案

> 实施时使用 Superpowers `subagent-driven-development` 或 `executing-plans`。逐项执行，验证通过后勾选对应步骤。

**目标**　避免清理用户认领的文件、同路径替换文件和长度明显不符的文件。保留未知 H&R 状态，并让旧文件在清理完成前持续计入配额。

**架构**　下载器提供逐文件事实。API 先验证当前任务和文件，再决定是否延用首次删除的证据。Store 在最终预留和结算两处保护保留文件的记录。先完成任务 1 至 3 的共享清理逻辑，任务 4 和 5 可单独实施。

**技术栈**　Rust 2024、axum、SQLite、qBittorrent、Transmission、插件命令和内置刷流周期。

**依据**　审查 `92eab65fba45ef0ff3a158dab955796bee93e4b0..58a9fac1`。[ADR-0013](../../adr/0013-wasm-plugin-runtime.md#L17)、[插件删除与计费契约](../../plugins/authoring.md#L412-L416)、[认领任务的数据所有权](../../../crates/downloader/src/snapshot.rs#L104-L107) 和 [第 26 轮文件方案](2026-12-13-marker-detection-round-twenty-six-downloads.md)。

## 审查实测

在 `58a9fac1` 的临时测试副本中通过 API、插件命令和本地下载器桩验证，所有文件均在隔离的临时目录中。下列为修复前结果。

| 输入 | 实测结果 |
| --- | --- |
| 首次 HTTP 删除返回错误，放回同一任务并替换同路径文件，重试后自动清理 | 替换文件消失，事实变为 `Cleaned`，保留字节为 0 |
| 原归属标签和认领标记并存，仅删任务后自动清理 | 认领文件消失，事实变为 `Cleaned` |
| Transmission 上 B 长度 0，宿主 B 为 4,096 字节 | 清理预览列出 A 和 B，执行后 B 消失 |
| 带站点的 `downloader.add` 省略 `hr` | 持久值为 `Some(false)`，保护状态为 `Eligible` |
| 两个 HTTP 地址返回相同 metainfo，第一次仅删任务后再次投递 | 再次投递成功，原任务事实消失，保留字节由 4,096 降至 0，新占用为 4,096 |

## 共同约束

- 只在 `/tmp` 临时目录造文件，使用注入的 Downloader 与回环桩。检查文件内容、任务状态、保留字节、清理回执和重开数据库后的结果。禁止以私有函数调用次数作为验收标准。
- 首次观察、重试观察、删除前复核均在锁外做文件与网络 IO。写入使用真实目标库 writer 准入和 revision 比较，冲突后重新判定，不能无条件覆盖较新事实。
- 新增 API 清理用例放在 `crates/api/tests/boost_cleanup_safety/round27_files.rs`，由同目录 `round24_host_evidence.rs` 引入。复用 `HookedEvidenceDownloader`、`env_with_dl`、`seed_boost_task`、`run_boost_cmd`。各测试名以 `round27_` 开头。适配器测试放在 `crates/downloader/tests/boost_downloader_ops.rs` 的同套件中。
- 每项先用测试名代替下方 `round27_` 运行至预期失败，修改后重跑。确认过滤器实际执行了用例。收尾运行以下相关套件，每项独立提交。保持 Rust 单文件不超过 800 行，按职责拆分新增模块。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 round27_ -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 boost_cleanup_safety -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p downloader --test boost_downloader_ops -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 builtin_boost_cycle -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p store --test download_operations -- --test-threads=4
```

## 重点复核

| 输入 | 必须观察到的结果 | 任务 |
| --- | --- | --- |
| 第一次删除失败，原路径出现不同 inode 的同长度文件 | 重试不能为替换文件生成删除授权 | 1 |
| 旧归属标签和 `CLAIMED_TAG` 同时存在 | 认领文件在手动和自动清理后仍完整 | 2 |
| 清单中一个文件长 0，磁盘同名文件非空 | 清单不可用于删除，按保留文件继续计费 | 3 |
| `downloader.add` 省略 `hr` 或传 `null` | 状态为未知，删除任务和文件均被拒绝 | 4 |
| 同一配额、下载器、哈希进入新目录，旧文件仍保留 | 旧清单、清理进度、配额都不会被重下覆盖 | 5 |

## 任务 1　HTTP 重试延用首次验证过的文件身份

**位置**　`crates/api/src/download_service/task_delete_boost.rs` 的 `stage_one_active_boost_fact`，`crates/api/src/download_service/plugin_command_delete.rs` 的 `reconcile_retry_manifest`。将共享判断提取到同目录新建的 `delete_manifest.rs`，在 `mod.rs` 注册。

**接口与断言**　共享 `reconcile_retry_manifest(meta: &Value, intent: &DeleteTaskIntent, fresh: DeleteFileManifest) -> Result<(String, Vec<String>, Vec<String>, Option<HostFileEvidence>), &'static str>`，返回保存目录、根、路径及证据。验证 `assert_eq!(std::fs::read(&target).unwrap(), replacement_bytes);` 和 `assert_eq!(fact.retained_bytes, 4096);`。

- [x] **写失败用例**　`round27_http_retry_preserves_replacement` 以 4,096 字节的自有任务调用 `DELETE /api/v1/downloaders/tasks/{hash}?delete_files=false&downloader_id={id}`。令第一次 RPC 返回错误，保持同一任务、标签、端点和实例在线。确认数据库已有 pending 删除意图。用临时文件原子替换同名文件，字节数相同但内容和 inode 不同，重试后运行开启 `auto_cleanup_files` 的 `boost.run`。
- [x] **确认失败**　检查替换文件仍存在且内容不变，保留配额未释放。当前实现每次都把新观察写入 `host_evidence`，revision 校验无法识别这是替换文件。另测任务实际已消失时的重试，不得采信新路径。
- [x] **实施共享规则**　复用插件已有的 `reconcile_retry_manifest` 和移动证明。HTTP 暂存前读取 `parse_delete_intent`，若已有 pending，先核对归属、哈希、端点及已有会话和实例信息。同路径保留原始根和文件证据。路径变化只接受全部文件一一对应且身份未变的真实移动。无法证明时拒绝清理并维持计费。
- [x] **控制写入范围**　将已验证的清单与本次实际执行的 `delete_files` 语义分开处理，第一次选择删除文件、第二次仅删任务时不能沿用错误的释放条件。revision 冲突读回后也要重新核对身份。覆盖直接 DELETE、订阅移除和插件重试。
- [x] **验证并提交**　同一文件正常重试和真实改名仍可清理，替换、换卷、证据缺失和重启后重试均保留不确定文件。提交 `fix(api): retain original file evidence on task removal retries`。

## 任务 2　阻止用户认领文件进入宿主清理

**位置**　`crates/api/src/download_service/task_delete_boost.rs`、`plugin_command_delete.rs`、`plugin_command_verify.rs` 和 `plugin_command_cleanup.rs`。核对 `crates/downloader/src/qbit/downloader.rs` 与 `crates/downloader/src/transmission.rs` 的认领保护。

**接口与断言**　在 `plugin_command_verify.rs` 增加 `check_cleanup_ownership(files: &TaskFileSet, expected_tag: &str, supports_labels: bool) -> Result<(), &'static str>`。认领时返回 `claimed-task-protected`，最新标签不匹配时返回 `downloader-task-foreign`。检查 `assert_eq!(std::fs::read(&target).unwrap(), user_bytes);` 和 `assert_eq!(prep["state"], "rejected");`。

- [x] **写失败用例**　`round27_claimed_file_survives_http_delete` 在已有相符归属的任务清单中同时放入原标签与 `downloader::CLAIMED_TAG`，令 `claimed_by_app=true`。执行仅删任务的 HTTP 请求，然后跑自动清理和手动 `downloader.prepare-cleanup`。另测第一次删除超时后才被认领。
- [x] **确认失败**　检查用户文件内容、保留计费和不可生成清理令牌。下载器可以将删除降为仅删任务，但 HTTP 暂存的路径仍能让后续宿主清理删除认领文件。旧归属标签不能取消认领保护。
- [x] **统一清单校验**　获取最新 `TaskFileSet` 后、构造可清理清单前，从 HTTP 和插件入口调用相同的认领判定。支持标签的客户端同时确认最新清单仍包含预期归属。无标签客户端沿用已核验的实例和会话规则。认领优先于旧的自有标签，保留用户明确请求的仅删任务能力。
- [x] **处理已暂存意图**　若本次发现已认领，按 revision 将旧待删清单变为禁止宿主清理的状态，保留计费和可解释原因。不能只跳过 `build_delete_manifest`，否则结算会再次使用旧 pending。对手动准备、执行及自动清理应用同一结果，避免降级成可删除的普通路径列表。
- [x] **验证并提交**　测试认领前后、两种 `delete_files` 值、有效自有任务和普通无刷流事实的删除。确认不会阻止正常自有任务清理。提交 `fix(api): protect claimed task data from host cleanup`。

## 任务 3　首次观察时核对下载器声明的逐文件长度

**位置**　`crates/downloader/src/client.rs` 的 `TaskFileSet`，`crates/downloader/src/qbit/boost_ops.rs`、`crates/downloader/src/transmission_helpers.rs`、`crates/downloader/src/transmission_boost.rs`、`crates/downloader/src/transmission_instance.rs`。宿主检查位于 `crates/api/src/download_service/task_delete_boost.rs` 的 `observe_host_file_evidence`。

**接口与断言**　在 `client.rs` 定义 `TaskFileEntry { path: PathBuf, length: u64, complete: bool }`，将 `TaskFileSet.files` 改为 `Vec<TaskFileEntry>`，在 `crates/downloader/src/lib.rs` 导出类型并同步 `crates/downloader/src/memory.rs`。验证 `assert_eq!(std::fs::read(&file_b).unwrap(), b_bytes);`、`assert_eq!(fact.retained_bytes, 4096);`。

- [x] **写失败用例**　`round27_zero_length_entry_cannot_authorize_nonempty_file` 复用 `round26_files.rs` 中的 Transmission 回环桩。A 为已完成的 4,096 字节文件，B 为已选的 0 字节文件，总长度 4,096。删除前在 B 的路径放入 4,096 字节的私人文件。仅删任务，再执行准备清理和确认流程。为 qBittorrent 完成态增加同等输入。
- [x] **确认失败**　预览不得将非空 B 当成可删除文件，任何清理路径都不能删除 B。当前适配器交付路径后丢失逐文件长度，宿主直接采用磁盘上的长度作为原始证据。检查 A、B 的内容、清理计划和保留字节，不能只核对总长度。
- [x] **绑定逐项证据**　在下载器层定义包含路径、声明长度、完成状态的文件条目，随 `TaskFileSet` 交付。同步调整所有构造点和路径使用者。qBittorrent 取 `size` 和文件级 `progress`，Transmission 取 `length` 与已校验的 `bytesCompleted`。按实例和按哈希查询使用一致规则，保留已有路径映射、临时后缀和跳过文件检查。
- [x] **拒绝不可能的身份**　完成文件要求长度相等，0 字节条目只允许空文件。未完成文件允许合理的预分配，不可大于声明长度，不将逻辑长度强制等同于下载进度。缺失或矛盾的事实标为不可核实，整份清单不授权自动清理，不提前释放配额。
- [x] **验证并提交**　补充真实空文件、已完成但短于声明、未完成预分配、不同文件一长一短且总长相同的对照。确认 qBittorrent 和 Transmission 的公开文件清单及 HTTP 清理结果。提交 `fix(downloader,api): check per-file sizes before authorizing cleanup`。

## 任务 4　保持 H&R 的未知状态

**位置**　`crates/api/src/download_service/plugin_command.rs` 的 `build_plugin_download_plan`、`outcome.rs` 的 `build_added_boost_task_fact`、`plugin_command_ops.rs` 的 `check_protection_eligible`。测试在 `crates/api/tests/builtin_boost_cycle/http_commands.rs`。

**接口与断言**　保留 `DownloaderAddPayload.hr: Option<bool>` 和 `Torrent.hr: Option<bool>`。缺省和空值均要求 `assert_eq!(tf.hr_active, None);`、`assert_eq!(tf.protection_state, BoostProtectionState::Unknown);`。

- [x] **写失败用例**　`round27_boost_hr_tristate` 用 `submit_boost_http_cmd` 为四个不同 Torrent 提交带有效 `site_id` 的 `downloader.add`，分别省略 `hr`、传 `null`、`true`、`false`。设置 `hold_days=0`，保证没有其他保护、站点授权或预算因素干扰。通过 `get_boost_snapshot_for_plugin` 检查持久结果，再对实际任务执行删除命令。
- [x] **确认失败**　前两项现会落为 `Some(false)` 和 `Eligible`。预期为 `None` 与 `Unknown`，清理结果带 `protection-denied:hr`，任务与文件都在。显式 true 仍受保护，显式 false 在满足其他条件后可以仅删任务。
- [x] **保留三态**　`Torrent` 初始化直接使用 `hr: payload.hr`。沿用已有保护状态计算和拒绝逻辑。同步纠正 `plugin_command.rs` 中把省略值固定为 false 的断言。检查同套件中需要允许删除的夹具，确认为无 H&R 时才显式传 false。
- [x] **验证并提交**　补充已转为保留状态的未知 H&R 任务拒绝文件清理的场景，复跑插件 HTTP 与自动周期测试。提交 `fix(api): preserve unknown HR in plugin download commands`。

## 任务 5　同哈希重下不得抹去保留文件的配额

**位置**　`crates/store/src/download_operations/boost.rs` 中 `commit_boost_final_reservation`、`boost_facts.rs` 中 `upsert_task_fact_by_key`，`crates/api/src/download_service/boost.rs`。测试在 `crates/store/tests/download_operations/boost_cleanup.rs` 及 `crates/api/tests/builtin_boost_cycle/http_commands.rs`。

**接口与断言**　保留 `commit_boost_final_reservation` 的参数和现有冲突错误类型。在同一事务增加 `has_retained_boost_hash(tx: &Connection, quota_key: &str, downloader_id: DownloaderId, norm_hash: &str) -> Result<bool, StoreError>`。检查 `assert_eq!(snap.retained_file_bytes, 4096);`、`assert_eq!(snap.reserved_bytes, 0);` 和 `assert_eq!(original.cleanup_plan_json, after.cleanup_plan_json);`。

- [x] **写失败用例**　`round27_readd_preserves_retained_files` 设置配额 10,240 字节，任务 A 占 4,096 字节，仅删任务后保留目录 A。分别停在 `RetainedOnly` 和 `CleanupPlanned`。用不同 HTTP enclosure 和幂等键、相同 metainfo、相同配额和下载器请求下载到目录 B。检查原任务 ID、清单、进度、计划句柄和 4,096 字节仍可追溯。
- [x] **确认失败**　当前最终预留只排除下载中、做种和暂停状态。新操作落库时把旧任务行改为新 ID，清零 `retained_bytes` 并清除清单。审查时以仓库 SQLite 表结构、冲突检查和更新语句验证了两种保留状态下的覆盖。若 B 也占 4,096 字节，再加第三个 4,096 字节文件将超过预算，覆盖后账面却只会计算两个文件。
- [x] **在提交前处理冲突**　在现有唯一键 `(quota_key, downloader_id, info_hash)` 下，建议保留临时预留语义，最终预留已知真实哈希时若存在未清理的同键保留事实就返回可解释的冲突，在调用下载器前释放临时预留。沿用原测试 `reserve_allows_non_active_boost_task_fact_reactivation` 的临时预留约定。若产品必须并存两个副本，需按任务实例分别持久化和计费，不能复用旧行。
- [x] **对结算兜底**　仅 `Cleaned` 可被新的任务事实重用。发现 `RetainedOnly` 或 `CleanupPlanned` 时保留旧记录，防止迟到回执和恢复对账覆盖它。若远端已执行，保留待对账状态和预留，避免重发。不能只改冲突查询，否则恢复路径仍可能覆盖。
- [x] **验证并提交**　原计划仍能清理，完成后同键可正常重下。不同下载器或不同配额键互不影响，大小写不同的同哈希受同一约束。确认无虚增的小时计数、无悬挂预留。提交 `fix(store): keep retained files billed across same-hash downloads`。
