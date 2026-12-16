# 第 31 轮 · 刷流保留文件的清理修复方案

> **For agentic workers** — 实施时必须使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，用 `- [ ]` 逐项跟踪。

**目标**　只有能确认原始存储位置、文件身份和独占归属时才删除文件并释放额度。

**架构**　删除下载任务时记录宿主存储证据。准备计划和执行计划共用一套校验，在首次删除前完成所有目标的检查，逐个删除时再核对身份。生产路径同时覆盖交互确认和自动清理。

**技术栈**　Rust 2024、SQLite、现有 Downloader、HostFileEvidence、临时目录与本地桩。

**依据**　静态审查 `92eab65f...bdd4327f`。[清理契约](../../plugins/ui-and-api.md#L141-L145)、[映射约束](../../../crates/api/src/download_service/task_delete_boost/storage.rs#L29-L61)、[自动清理](../../../crates/api/src/download_service/plugin_command_cleanup.rs#L683-L737)。

## 共同约束

遵守 [AGENTS.md](../../../AGENTS.md)。不用真实下载器、生产路径或实际卸载磁盘。跨库先取有界快照，释放后做远端与文件 IO，写入按计划版本复查。拒绝清理时保留占用、进度和原始证据。现有 plugin_command_cleanup.rs 已达 768 行，新增校验独立成模块。

## 复核重点

1. 无映射且宿主存在同名文件，必须保留，见任务 1。
2. 正确的显式同路径映射仍可清理，部分映射不能授权整批，见任务 1。
3. 其他下载器被停用但仍在做种，共用目录受保护，见任务 2。
4. 预览后其中一个根被替换，全部目标停止删除，见任务 3。
5. 原根未变且文件已确实删除时可恢复，重试不能删除新同名文件，见任务 3。

## 任务 1　P1 无映射的远端路径可能删除宿主同名文件

[qBittorrent 文件列表](../../../crates/downloader/src/qbit/boost_ops.rs#L231-L252)在空映射下保留远端路径。移除任务并保留文件时，[清单](../../../crates/api/src/download_service/task_delete_boost/storage.rs#L92-L132)包含路径且标为 unverifiable。[选择根目录](../../../crates/api/src/download_service/plugin_command_cleanup.rs#L231-L258)仍接受 save_path，[准备校验](../../../crates/api/src/download_service/plugin_command_cleanup_identity.rs#L158-L177)又恰好跳过全部未映射的情形。若宿主恰有同名文件，首次准备会将其当成目标。

- [ ] 在 `crates/api/tests/boost_cleanup_safety.rs` 注册 `#[path = "boost_cleanup_safety/round31.rs"] mod round31;`，新建该文件。用回环 qB 桩、独立宿主目录、同路径但不同内容的 4096 字节文件，先 delete_files=false 再 prepare-cleanup。加入 `round31_unmapped_remote`，分别走管理员和插件移除入口。对照显式同路径映射、嵌套映射和半数文件缺少映射。

```rust
assert_eq!(op["state"], "rejected");
assert_eq!(fact.state, BoostTaskState::RetainedOnly);
assert_eq!(fact.retained_bytes, 4096);
assert!(fact.cleanup_plan_handle.is_none());
assert_eq!(std::fs::read(&file).unwrap(), original);
```

- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 round31_unmapped_remote -- --test-threads=4`。预期空映射场景错误地产生计划。
- [ ] 修改 `crates/api/src/download_service/plugin_command_cleanup_identity.rs` 的 validate_prepare_identities，移除 unmapped_local_only 例外。要求远端删除意图提供完整 host_evidence、所有路径都能关联原文件和根。缺失、部分覆盖、首次发现于准备阶段均拒绝。
- [ ] 在 `crates/api/src/download_service/plugin_command_cleanup.rs` 移除 save_path 授权回退。真实远端只接收显式映射，明确本地的适配器由适配器提供受控根并在移除前采集同等证据。更新 `crates/api/tests/brushflow_boost/support.rs` 本地成功夹具，显式设置测试目录映射。重跑上述用例及既有部分映射测试，提交 `fix(boost): require original host evidence for retained cleanup`。

## 任务 2　P1 停用下载器后共享文件失去保护

[保护快照](../../../crates/api/src/download_service/plugin_command_cleanup.rs#L180-L225)会收集有活动记录的下载器。[补全文件路径](../../../crates/api/src/download_service/plugin_command_ops.rs#L301-L346)遇到已禁用配置直接跳过。若 B 只有活动哈希、没有清理清单，B 远端继续做种时 A 可以删除共用文件。

- [ ] 在同一测试文件写 `round31_disabled_sibling`。A 已保留文件，B 有活动做种记录、不同哈希、相同宿主映射。禁用 B 后请求 A 清理。再测准备后才禁用 B。两者都断言 `assert_eq!(std::fs::read(&file).unwrap(), original)`，额度不变。补充不相交、父子目录、别名及 B 未配置映射。
- [ ] 用任务 1 命令过滤 `round31_disabled_sibling`，预期共享路径被放行。
- [ ] 在 `crates/api/src/download_service/plugin_command_ops.rs` 的 extend_sibling_paths_from_live_downloaders 处理已停用且仍有活动哈希的下载器。把无法核实文件清单的根单独作为受保护目录，未知根保守拒绝。共享判断按规范化路径分量进行，避免将 /data2 判成 /data 子目录。禁止向停用端点发请求。
- [ ] 让 read_protection_context 同时返回目录保护集。在 prepare 和 delete-files 两个入口将每个目标与这些目录比较。补测 B 已无任何活动记录时解锁。重跑上述命令，提交 `fix(boost): preserve shared files for disabled downloaders`。

## 任务 3　P1 挂载根被替换后误报清理成功，并可能部分删除

[删除前](../../../crates/api/src/download_service/plugin_command_cleanup.rs#L349-L392)仅对整批检查路径，文件身份逐个检查。[文件缺失](../../../crates/api/src/download_service/plugin_command_cleanup.rs#L425-L437)直接跳过，[最终结算](../../../crates/api/src/download_service/plugin_command_cleanup.rs#L577-L622)仍报告全部释放。挂载消失后同名空目录不具有原根的 device 和 inode。

- [ ] 新增 `round31_replaced_root`。用两处临时根准备计划，重命名第二个目录并在原址建空目录。调用确认删除，断言 `assert!(first_file.exists())`、`assert_eq!(fact.retained_bytes, before)`，原第二个目录内的文件不变。再测单根和准备前被替换的场景。
- [ ] 用任务 1 命令过滤 `round31_replaced_root`，预期报告成功或已删除第一个文件。
- [ ] 在 `crates/api/src/download_service/task_delete_boost/storage.rs` 暴露模块内 `verify_storage_roots(roots: &[ObservedStorageRoot]) -> Result<(), &'static str>`，复用 observe_storage_root，逐项核对原始规范路径、device、inode。经 `crates/api/src/download_service/task_delete_boost.rs` 导出给相邻清理模块。将使用到的原始根证据保留在 build_cleanup_plan_json 中。
- [ ] 在 `crates/api/src/download_service/plugin_command_cleanup.rs` 的准备和确认路径校验全部根，在首次记录 deleting 前预检全部文件身份。每次删除前及最终结算前再校验相关根，根变化时停止、保留已确认进度，原根一致才接受 NotFound。保留逐文件删除后的验证。
- [ ] 增加原根上文件消失、进度提交后重启及同名替换对照。运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 boost_cleanup_safety -- --test-threads=4` 和 `python3 scripts/with-build-lock.py cargo test -j4 -p api --lib audit_round1_boost_tests -- --test-threads=4`。提交 `fix(boost): verify every storage root before cleanup and settlement`。
