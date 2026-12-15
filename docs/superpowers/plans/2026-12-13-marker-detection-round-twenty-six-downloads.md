# 第 26 轮刷流文件归属与清理修复方案

> 实施时使用 Superpowers `executing-plans` 或 `subagent-driven-development` 逐项执行。以下复现步骤同时定义回归测试，验收通过后勾选。

**目标**　只清理原下载任务确实写入并且身份未变的文件。保留任务文件时，清单和配额必须能跨重试恢复。

**架构**　下载器适配层负责筛选文件并生成宿主路径，API 在删除远端任务前核实任务归属、存储根和文件身份。插件和 HTTP 共用同一次观测。准备计划、确认执行和结算分别核对各自需要的证据，任何一处不确定都不授权新文件。

**技术栈**　Rust、axum、SQLite、qBittorrent、Transmission、现有插件命令与 `boost_task_facts`。

**依据**　审查 `92eab65fba45ef0ff3a158dab955796bee93e4b0..d2243f76`。参见 [ADR-0013](../../adr/0013-wasm-plugin-runtime.md)、[插件文件操作与配额](../../plugins/authoring.md)、[上轮文件身份方案](2026-12-12-marker-detection-round-twenty-five-downloads.md) 及 [仓库规则](../../../AGENTS.md#硬性规则)。

## 共同约束

- 不修改上游客户端配置。只用 `/tmp` 临时卷、注入的 Downloader 和本机回环桩，数据用不同字节填充，检查实际文件内容、持久事实、清理回执与配额。不要把是否调用某个私有函数当作验收标准。
- API 用例放在 `crates/api/tests/boost_cleanup_safety/` 下。在 `round24_host_evidence.rs` 用 `#[path = "round26_files.rs"] mod round26_files;` 引入新夹具，复用 `HookedEvidenceDownloader`、`env_with_dl`、`seed_boost_task`、`run_boost_cmd`。需要实例级删除时复用 `round25_plugin_retry.rs` 的 `RetryDownloader`。新用例以 `round26_` 开头。
- 文件系统和下载器查询在锁外执行。将可写性检查、目标库准入和 revision 比较放在对应写入处。保持 HR、已认领任务、Library 引用、其他任务共享文件和插件授权检查。任务清单不完整时继续计费，拒绝自动删除。
- 每项先将下列命令中的 `round26_` 换成指定用例名运行，确认因所述行为失败。修改后重跑相同用例，按项单独提交。先实施 1、2、3，再实施 4、5、6。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 round26_ -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p downloader --test boost_downloader_ops round26_ -- --test-threads=4
```

## 重点复核

| 输入 | 可观察结果 | 任务 |
| --- | --- | --- |
| 下载器原路径与宿主目录前缀重叠，两处都有同名文件 | 预览、删除、共享保护使用同一条宿主路径 | 1 |
| Transmission 取消选择的文件位置有独立内容 | 该文件不进入清理清单 | 2 |
| 旧刷流任务被同哈希、不同归属的任务取代 | 旧任务不能获得新目录的清理权限 | 3 |
| 插件首次删除后文件被替换，或同机重试没有映射 | 替换文件保留，未变化的原件仍可清理 | 4、5 |
| 预览后原卷暂离，同名空目录接管挂载点 | 不出具成功回执，不释放预算 | 6 |

## 1. P1　每个下载器文件仅做一次路径映射

**位置**　`crates/downloader/src/client.rs::TaskFileSet`、`qbit/boost_ops.rs`、`transmission_boost.rs`、`transmission_instance.rs`，以及 `crates/api/src/download_service/` 的 `plugin_command_ops.rs`、`task_delete_boost.rs` 和 `plugin_command_delete.rs`。

- [x] 写 `round26_overlapping_path_maps_delete_only_original`。配置临时目录 `D → D/qb`。远端返回 `D/x.mkv`，适配器已给出 `D/qb/x.mkv`。在 `D/qb/qb/x.mkv` 放同长度、字节不同的无关文件。通过 HTTP 仅移除任务，再预览并确认清理。再用自动清理重复测试。
- [x] 检查修复前清单和原始证据同时指向第二个文件，身份比较也无法发现偏差。目标为原路径从磁盘消失，无关文件内容不变。用真实适配器的回环测试确认交付给 API 的文件路径。
- [x] 明确 `TaskFileSet.files` 的绝对项为适配器输出的宿主路径，`save_path` 仍是下载器报告的目录。相对项先连接原目录再映射一次。对存在配置但未命中映射且无法证明为宿主路径的条目拒绝自动清理。避免按目录前缀猜测一条绝对路径是否还需要重映射。
- [x] 把 `resolve_file_and_candidate_root` 和 `normalize_task_file_path` 中的计算合并到 `crates/api/src/download_service/task_file_paths.rs`，在 `mod.rs` 登记。以 `resolve_task_file(save_path: &str, file: &Path, maps: &[PathMap]) -> Result<(PathBuf, PathBuf), &'static str>` 同时返回目标和根。绝对宿主路径在配置目标中按最深匹配选根。整份清单、原始观测、保护检查和 `extend_sibling_paths_from_live_downloaders` 用相同结果。
- [x] 验收映射目标落在另一条映射源内、同机无映射、嵌套目标、相对项和未映射容器路径。运行 `round25_` 与 `round24_`，确认跨下载器隔离仍成立后提交。

## 2. P1　Transmission 排除没有下载过的文件

**位置**　`crates/downloader/src/transmission_boost.rs::tr_task_files_by_hash` 和 `crates/downloader/src/transmission_instance.rs::tr_task_files_by_instance`。已有 `transmission_helpers.rs::extract_item_files` 只服务于已完成文件，刷流还需考虑已写入的部分文件。

- [x] 在 `crates/downloader/tests/boost_downloader_ops.rs` 增加 `round26_transmission_excludes_unwanted_unwritten_files`。沿用 `transmission_downloader_boost_ops_wire_protocol` 的回环桩，按请求字段返回 `files` 和 `fileStats`。A 已选且完成 4096 字节，B 长 4096、`wanted=false`、`bytesCompleted=0`。分别从 hash 和固定实例接口读取。
- [x] 验证当前两个结果都包含 B。增加 API 用例 `round26_transmission_preserves_independent_file`，将 B 的路径预置为独立文件。仅删除任务，预览应只列出 A，执行后 B 内容不变。参照 `round12_safety.rs` 已有 qBittorrent 对照。
- [x] 两个 RPC 都请求 `fileStats`。在 `transmission_helpers.rs` 增加共用的 `evidenced_task_files(item: &Value, maps: &[PathMap]) -> Result<Vec<PathBuf>, DownloaderError>`。按索引匹配 `files` 与 `fileStats`，检查长度、选择状态、已写字节和名称。跳过确定未选且零进度的文件。保留有明确写入证据的已选文件，沿用现有部分下载的有效场景。
- [x] 对未选但有写入、正长度已选但无写入证明、字段缺失或两个数组错位返回需人工核实的结果，禁止生成可执行清单。不能因筛掉部分文件直接把整个任务的保留字节降到零。为 `round25_routing.rs::transmission_server` 等已有合法任务桩补上与文件逐项对应的 `fileStats`，缺字段单独作为失败对照。
- [x] 回归 `boost_downloader_ops`、`transmission` 和 API 刷流清理测试。确认固定实例和 session 校验未被弱化后提交。

## 3. P1　禁止旧刷流事实认领同哈希的新任务

**位置**　`crates/api/src/download_service/task_delete_boost.rs::stage_boost_tasks_before_delete` 与 `plugin_command_verify.rs::verify_remote_boost_target`。

- [x] 写 `round26_foreign_readd_never_authorizes_cleanup`。本地有下载器 A、哈希 H、标签 old 的做种事实。远端已改为同哈希、不同标签和不同目录的新任务。管理端调用 `DELETE /api/v1/downloaders/tasks/{H}?delete_files=false&downloader_id={A}`，随后开启 `auto_cleanup_files` 并运行 `boost.run`。
- [x] 检查当前即使 `owned_by_tag=false` 仍给旧事实写入新路径，自动清理会移除新文件。目标为新文件字节原样保留，旧事实没有新路径的可执行计划，无法核实的空间仍计费。
- [x] 对每条候选分别读原始 ownership，核对插件、下载器、归属状态、哈希和端点。复用现有远端归属核实，支持标签时验证所有权，无标签时沿用固定实例及会话凭据。读取文件使用已核实目标的 `task_files`，禁止用本次查询返回的新实例覆盖原始凭据。
- [x] 将管理员按哈希移除任务的权限与刷流插件日后清理文件的权限分开。归属明确不符时不向旧事实附加新路径，保留原有计费和证据。查询故障时在发送删除 RPC 前返回可重试错误。远端已消失且有原意图时沿原证据结算。
- [x] 增加无标签实例变化、查询失败、多 quota 同哈希、合法归属及无刷流事实的普通 Torrent 对照。逐项检查插件预览与自动清理结果后提交。

## 4. P1　插件首次移除任务前保存原文件身份

**位置**　`crates/api/src/download_service/plugin_command_delete.rs::resolve_and_verify_delete_task_files`、`execute_delete_task`，以及 `task_delete_boost.rs::observe_host_file_evidence`。

- [x] 写 `round26_plugin_replacement_before_prepare`。创建 4096 字节已归属文件，通过 `downloader.delete-task` 首次移除任务并保留文件。在首次 prepare 之前用 rename 放入等长、不同 inode 的文件。分别测试手动 prepare 与自动清理。
- [x] 验证当前意图的 `host_evidence` 为空，替换件被授权。期望返回 `file-identity-mismatch`，没有新计划句柄，自动运行后替换件仍在，保留配额仍为 4096。
- [x] 将现有返回二元组改为内部 `DeleteFileManifest { save_path: String, allowed_roots: Vec<String>, paths: Vec<String>, evidence: HostFileEvidence }`。由 `build_delete_manifest(files: &TaskFileSet, maps: &[PathMap]) -> DeleteFileManifest` 使用任务 1 的路径解析。HTTP、插件首次删除共用此构造过程，直接使用已验证的同一份 `TaskFileSet`。
- [x] 在远端移除前将 `Some(manifest.evidence)` 连同清单、原根、操作模式和任务身份一次写入意图。证据不足也要保留不可验证原因，避免首次准备把当前路径当成原始授权。保留 `delete_files=false` 及已暂存时的重试语义。
- [x] 对照未变化原件、任一文件替换、原卷切换、删除应答丢失和重启后首次 prepare。运行 `round25_identity`、`round25_plugin_retry` 后提交。

## 5. P2　同机插件重试保留原始存储根

**位置**　`crates/api/src/download_service/plugin_command_delete.rs::resume_pending_delete_intent` 和 `plugin_command_cleanup.rs::resolve_host_roots`。

- [x] 在 `round25_plugin_retry.rs` 增加 `round26_retry_without_path_maps`。下载器与服务同机，`path_maps=[]`，`save_path` 是临时目录的绝对路径。HTTP 删除 RPC 报错后任务仍在，插件固定实例重试仅删除任务。文件未变化，执行 prepare、预览和确认。
- [x] 观察原 `allowed_roots=[save_path]` 被重试改为 `[]`，随后 prepare 返回 `manual-cleanup-required`。目标是原件可预览、确认后保留字节归零。
- [x] 重试使用任务 4 的清单构造，核对路径集合、原根和原文件身份。原路径未变时沿用已冻结根和身份，只更新实际 RPC 模式等确需改变的字段。保留 `round11_safety.rs::delete_task_retry_rechecks_live_task_claim_active_subscribe_and_moved_location` 的正常迁移场景。原任务仍在线且下载器已将同一文件从临时目录移到完成目录时，核实原实例、设备和 inode 后一并更新路径、根及观测。无法证明迁移或同路径换卷时保留旧清单及预算，拒绝授权。不要在清理时从当前 DB 配置猜测原根。
- [x] 检查带映射、无映射、重试再次丢回执和同路径换卷。重启后确认仍使用原根。运行 `round25_plugin_retry` 后提交。

## 6. P2　确认删除时再次验证存储根

**位置**　`crates/api/src/download_service/plugin_command_cleanup.rs::execute_delete_files_inner` 和 `plugin_command_cleanup_identity.rs::precheck_and_delete_identified_files`。

- [x] 在 `round25_identity.rs` 增加 `round26_volume_changed_after_preview`。通过 `prepare_and_mint_token` 取得有效凭证，将原目录移至旁边，在原路径建同名空目录。确认删除后同时检查回执、原卷文件、持久状态和配额。
- [x] 当前空目录下的 `NotFound` 直接进入已删除列表，最终记录 `Cleaned` 和 `host-fs-verified`。目标为拒绝本次执行，保留 4096 字节和可恢复证据，原件仍在。
- [x] 传递计划所绑定的 `HostFileEvidence`，在全清单预检前复用 `validate_original_storage_roots`。按条目原始根验证路径，核对规范路径、设备与 inode。原根不可达或被替换时中止，不能把另一目录上的缺失当作删除证明。
- [x] 在实际 unlink 及将缺失项记为成功前复核对应根。准备结算前再核对根与清单，对中途失败只保存已核实进度。恢复原卷后用有效授权或重新预览继续。
- [x] 对照原卷同路径文件确已消失、根变化但文件 inode 未变、跨两根中一个离线、自动清理和部分完成后恢复。验收无错误释放、无重复扣减后提交。

## 最终验证

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p downloader -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 boost_cleanup_safety -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 builtin_boost -- --test-threads=4
python3 scripts/with-build-lock.py cargo fmt --all -- --check
```

实施完成后与其他方案合并做一次 workspace 回归。保留每项清理前后的实际文件、配额快照和命令状态作为验收记录，不提交临时卷或测试报告。
