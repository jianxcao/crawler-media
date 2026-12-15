# 下载器删除路由、刷流磁盘配额与退役查询修复方案

> 使用 Superpowers `executing-plans` 逐项实施。每项先在公开入口重现故障，运行失败测试，再改实现、运行对照用例并独立提交。

**审查范围**　`feat/marker-detection` 的 `50e5b870`，比较基点为 `92eab65fba45ef0ff3a158dab955796bee93e4b0`。下述五项都使用该版本的 API 和 Store 在隔离的本地夹具中验证。

**目标**　从任务列表发起的删除应落到列表实际读取的下载器。刷流配额应反映文件的实际占用，在删除回执丢失后也能恢复。单任务删除和配置退役的查询成本应由目标数据量决定。

**实现边界**　沿用 Rust、axum、SQLite、现有每下载器准入、刷流任务的 revision 以及宿主文件身份证据。远端 RPC 和文件检查放在数据库读写作用域之外。先完成第 2 项的文件取证，再实施第 3 项的恢复；两个查询优化可以独立交付。[根仓库约定](../../../AGENTS.md#硬性规则) · [磁盘预算与持久操作约定](../../adr/0013-wasm-plugin-runtime.md)

## 1. 让删除和列表使用同一个有效下载器 · P1

**复现**　在数据库默认 qBittorrent A 和启动配置覆盖的 qBittorrent B 上放入相同哈希、不同名字的任务。GET 列表显示 B 的名字。把列表中的 `downloader_id` 和哈希原样用于 `DELETE ?delete_files=true`，HTTP 返回 200，A 的任务消失，B 的任务仍在。两个端点在测试期间都保持稳定。

- [x] 在 `crates/api/tests/boost_cleanup_safety/round11_identity.rs` 复用 `StubQbitServer` 给 A 和 B 分配不同回环端口，在 SQLite 写入这个哈希的 `Owned` 归属。以 `DynamicDownloader` 启动 API，将 `DownloaderEnv.qb_url` 和凭据指向 B。新增 `round24_delete_uses_effective_default`，先断言 GET 返回 B 的任务名，再做 DELETE，断言 HTTP 200、A 的任务仍在、B 的任务消失。两台桩各自暴露任务状态即可验证结果。
- [x] 修改 `crates/api/src/delivery.rs::resolve_frozen_action_target`、`dynamic_downloader.rs` 和 `runtime_downloader.rs`。从同一次默认行读取，结合 `DynamicDownloader` 已持有的 `DownloaderEnv` 选出有效配置和逻辑 ID，再构建具体客户端。可把 `choose_downloader` 的选择逻辑提取为接受已读默认行和 `&DownloaderEnv` 的函数。保留已从 `ServerConfig` 解析的 `_FILE` 凭据、路径映射和显式非默认行的路由。
- [x] 让 `crates/api/src/http/downloaders/tasks.rs` 和 `crates/api/src/http/subscriptions.rs` 使用这次选择的 `(DownloaderId, Arc<dyn Downloader>)` 贯穿身份检查、删除和本地记账。取得每下载器准入后若发现默认选择已变，重新解析并取得对应 ID 的准入，或在发出 RPC 前返回可重试响应。固定注入的客户端仍应可用于测试。
- [x] 对省略 ID、显式默认 ID、显式非默认 ID 分别验证两个端点的最终状态。再运行既有的 `delete_task_binds_default_target_across_midflight_patch_and_controls`，确认 RPC 进行期间改变默认值也不会改变本次记账目标。

## 2. 用宿主文件证据决定是否释放配额 · P1

**复现**　下载器仅报告容器内绝对路径，宿主没有对应映射。下载器接受 `delete_files=true`、移除任务并保留文件。测试卷仍有 4,096 字节，API 已将任务写成 `Cleaned`，`used_bytes` 和 `retained_file_bytes` 均为零。`apply_maps` 原样返回未命中的路径，`host_files_proven_absent` 把宿主对该字符串的 `NotFound` 当成远端文件已删除。

- [x] 在 `crates/api/tests/boost_cleanup_safety/round23_keep_files_quota.rs` 新增 `round24_unmapped_file_stays_billed`。夹具为同一文件提供容器名和独立的实际存储目录。经 DELETE 后读取真实文件和 `get_boost_snapshot_facts`，期望 `retained_file_bytes == 4096`。再覆盖映射正确、RPC 期间挂载根消失，以及同机部署直接使用有效绝对路径三种场景。
- [x] 在 `crates/api/src/download_service/task_delete_boost.rs::stage_boost_tasks_before_delete` 取得任务实际使用的文件清单和路径映射。对删除前可访问的文件保存规范路径、文件身份与稳定存储根的身份；记录无法验证的条目。复用 `plugin_command_cleanup_identity.rs` 的路径边界、目录项和设备身份检查。不能把允许清理的任意目录直接视作已验证的存储根。
- [x] 修改 `host_files_proven_absent` 和其调用点。只有清单覆盖全部相关文件、每项删除前已被观察到、相同存储根仍可访问，并且相应文件已消失时，才按 revision 结算为 `Cleaned`。缺映射、挂载根改变、权限错误或清单不完整时保留配额和已有清单。使用与任务匹配的稳定根，兼顾下载器删除整棵单任务子目录的情况。
- [x] 在映射正确的对照组中确认文件真实删除后配额归零。再检查只删 Torrent 的请求、仍在的文件、已存在的 `CleanupPlanned` 及重复 DELETE，验证配额、清单和已有清理进度。

## 3. 在回执丢失后按最初的删除方式结算 · P2

**复现**　通过 HTTP 暂存 `delete_files=true` 的意图，模拟客户端丢失回执后的持久状态：删除意图仍是 pending，原远端任务和已映射的 4,096 字节文件均已消失。运行 `boost.run` 后任务被写为 `RetainedOnly`。重试 HTTP 删除后仍计费 4,096 字节，`downloader.prepare-cleanup` 返回 `manual-cleanup-required`。当前持久意图只有预期保留字节，没有原请求的删除方式。

- [x] 在第 2 项的测试模块新增 `round24_recovers_requested_file_removal`。让 fake 下载器执行完文件与任务删除后丢弃响应，重新打开同一数据目录，再用 `boost.run` 触发对账。断言文件、远端任务均消失，最终状态为 `Cleaned`，配额为零；随后再次运行同步和 HTTP DELETE。保留一个 `delete_files=false` 的镜像用例，期望文件仍在，配额为 4,096 字节。
- [x] 将删除方式与第 2 项的宿主证据一起写入 `task_delete_boost.rs` 暂存的意图。让独立 HTTP 删除、pending 移除、订阅清理和插件 `downloader.delete-task` 分别传入真实语义。插件命令采用保留文件。`plugin_command_delete.rs` 用同一个类型读写意图，避免前台与后台生成不同 JSON。
- [x] 让 HTTP 结算和 `plugin_command_delete.rs::reconcile_pending_delete_intent_if_absent` 共用判定。先验证下载器端点和原任务状态，再按删除方式和宿主证据结算。若远端先确认、文件稍后才消失，保存仍待核实的删除意图和原配额；在 `crates/api/src/plugins/boost/cycle.rs` 的后续同步中重查，并通过 revision 控制单次结算。保留文件的意图可直接转 `RetainedOnly`。文件或根的身份始终无法确认时继续计费。
- [x] 补一个对照，让原文件在第一次结算后才消失。第一次读取预算仍为 4,096，下一次同步才归零。再让文件被同名替换，确认恢复流程保留可疑条目，且不会删除替换文件。

## 4. 删除单个 Torrent 时只读取相关刷流事实 · P2

**测量**　A 只有一个普通 Torrent。分别在 B 准备 1、64、1,024 条活跃刷流记录，用真实 HTTP DELETE 删除 A 的 Torrent。Subscribe reader 的 `SQLITE_TRACE_ROW` 分别记录到 2、128、2,048 行 `boost_task_facts` 输出。预处理和结算各将全库记录及清单读入内存一次。

- [x] 在上述 API 测试模块新增 `round24_plain_delete_skips_unrelated_boost_facts`。固定 A 的任务，改变 B 的记录量，并在实际 DELETE 期间记录返回行数及 SQLite `VmStep`。期望三组无关记录都产生零行刷流事实输出，执行步数保持有界。在另一组中给 A 的目标哈希加入匹配事实，断言每条应处理的事实都得到结算。
- [x] 在 `crates/store/src/download_operations/boost_queries.rs` 增加按 `(downloader_id, info_hash)` 返回全部待结算事实的查询。复用 `upsert_task_fact_in_tx` 已采用的小写哈希约定，查询端同样先 `trim().to_ascii_lowercase()`。把状态限制为 `downloading`、`seeding`、`paused`，并与第 3 项所需的待核实状态保持一致。现有按插件且 `LIMIT 1` 的方法不适合多个匹配记录。
- [x] 将 `task_delete_boost.rs` 中暂存前和结算前的两次读取均切换到新查询。分别读取最新 revision。在 `crates/store/src/schema/v1/subscribe.sql` 检查以 `(downloader_id, info_hash)` 定位的索引，用实际查询验证 `EXPLAIN QUERY PLAN`；通过与保留文件清单较大的无关记录对照，检查返回行数和扫描步数。

## 5. 退役前按下载器和状态定位未决操作 · P3

**测量**　A 没有未决操作，B 分别有 1、64、1,024 条已成功投递的历史。退役 A 时，用于读 `Submitting` 和 `Unknown` 的两条查询各自执行了 23、464、7,184 个 SQLite VM 步骤。最后一组每条有 1,023 个 fullscan 步骤。执行计划显示 `SCAN download_operations` 和 `USE TEMP B-TREE FOR ORDER BY`。这些读取都在 A 的独占退役准入期间。

- [x] 扩展 `crates/api/tests/download_service_remediation/round23_unproven_query_scale.rs`，新增 `round24_retire_skips_other_downloaders_history`。捕获这两条查询的 `SQLITE_TRACE_PROFILE`。对大量无关成功投递断言 `FullscanStep == 0`，同时检查返回的候选和远端结果。再加入真正的 `Submitting`、`Unknown` 记录，覆盖超过 64 条与远端仍不可证两种情况。
- [x] 在 `crates/store/src/download_operations/operations.rs` 添加退役专用的按状态分页读取。将 `downloader_id = ?` 和 `state = ?` 作为必选等值条件。采用稳定游标，例如固定下载器和状态后按 `operation_id` 排序，后续页增加 `operation_id > ?`；用不同 SQL 处理首页和后续页。验证形如 `(downloader_id, state, operation_id)` 的索引，若使用部分索引，确保查询显式包含相应的状态谓词。
- [x] 将 `reconcile_pre_delete.rs::reconcile_submitting_operations_for_downloader` 接入该查询，按现有顺序分别处理 `Submitting` 和 `Unknown`。维持每批 64 条、逐批释放 reader、在途返回可重试与核实失败阻止退役的行为。继续运行已有 `Unproven` 候选回归。

## 验收命令

每项先在修复前运行上文命名的新增单例，核对失败断言，再在修复后运行同一单例和所属套件。两项规模测试沿用 `relax_sync_for_scale_seed()` 生成临时数据。恢复和持久化测试使用默认持久化配置。[仓库测试与构建约定](../../../AGENTS.md#资源规则mac-mini磁盘cpu-紧张)

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 round24 -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 boost_cleanup_safety -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 download_service_remediation -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_1 downloader_remove_cancel -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p store --test download_operations -- --test-threads=4
python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast
```
