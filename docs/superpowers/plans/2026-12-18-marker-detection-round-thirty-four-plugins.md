# 第 34 轮 · 插件卸载与配置修复方案

> **For agentic workers** — 实施时必须使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，用 `- [ ]` 逐项跟踪。

**目标**　让插件启用后能使用默认配置，管理员在卸载前能明确哪些数据会被删除。

**架构**　宿主统一呈现不可逆操作。生命周期和运行时共用有效配置解析。配置范围遵循 [ADR-0013](../../adr/0013-wasm-plugin-runtime.md#插件不使用密钥)。

**技术栈**　React、TypeScript、Node test、Rust 2024、axum、Store。

**依据**　审查 `92eab65f...79a16d59`。[配置合同](../../plugins/ui-and-api.md#L98-L103)、[安装及卸载](../../plugins/authoring.md#L484-L492)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。每个任务先在公开行为边界复现失败，再实施并回归。仅提交该任务相关改动。本篇两项均来自静态审查，使用空库和同一份插件包验证。只使用 fake HTTP、临时包与普通配置值。配置读走读池。宿主只使用同源 API。

## 复核重点

1. 两个卸载入口都明确告知不勾选私有数据也会删除配置，见任务 1。
2. 首次启用且无保存记录时，重启前后任务与生命周期看到相同默认值，见任务 2。
3. 已保存 false、0 或空字符串不被默认值替换，见任务 2。
4. 卸载时复选框只控制可选私有数据，取消操作不删除任何数据，见任务 1。
5. 首次启用时缺少必填普通字段，应拒绝启用并指出具体字段，见任务 2。

## 任务 1　P1 卸载对话框把必删的配置列为可选

[插件列表](../../../web/components/plugins/PluginManagerView.tsx#L165-L179)和[详情](../../../web/components/plugins/usePluginDetailActions.ts#L68-L82)都将配置写在复选框说明中。[Store](../../../crates/store/src/plugins/lifecycle.rs#L453-L476)无条件删除 plugin_configs，即使不勾选，配置也会丢失。

- [ ] 扩展 `web/test/plugin-ui-review-remediation.test.tsx` 的卸载用例，在列表和详情分别检查未选、已选、取消。断言 `assert.match(dialog.textContent ?? "", /定时任务和配置将被删除/)`，未选时 `assert.equal(payload.remove_private_data, false)`。勾选时检查 `assert.equal(payload.remove_private_data, true)`，取消后插件及配置仍可读取。
- [ ] 运行 `python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test test/plugin-ui-review-remediation.test.tsx`，确认缺少必删提示。
- [ ] 新建 `web/components/plugins/plugin-uninstall.ts` 的 `uninstallPrompt(name: string)`，供上述两个入口复用。主说明使用“插件版本、授权、定时任务和配置将被删除。仅想暂停使用时，请选择停用。”复选框说明使用“同时清除插件保存的 KV、Blob、配额和操作私有数据”。保留未选默认值与原删除语义。
- [ ] 在 `crates/store/tests/plugin_upgrade_uninstall.rs` 新增 `round34_uninstall_data_scope`，以保存配置和 KV 的同一包分别验证两种选择。卸载后用相同包重新安装，两种情况下都读不到原配置，KV 仅在未勾选时保留。
- [ ] 重跑 Web 命令及 `python3 scripts/with-build-lock.py cargo test -j4 -p store --test store_suite_2 round34_uninstall_data_scope -- --test-threads=4`，确认文案、请求和实际删除范围一致。
- [ ] 提交 `fix(web): disclose unconditional configuration deletion during uninstall`。

## 任务 2　P2 校验时有默认配置，运行时却读到空对象

[启用](../../../crates/api/src/plugins/lifecycle_ops.rs#L288-L304)把有效配置传给校验组件。[运行时](../../../crates/api/src/plugins/ports/mod.rs#L604-L633)只读取保存记录，缺行就返回 `{}`。首次启用无需先保存配置即可触发。

- [ ] 扩展 `crates/api/tests/plugin_p1c_install_config.rs` 的[默认 mode 夹具](../../../crates/api/tests/plugin_p1c_install_config.rs#L352-L376)，首次启用后以任务组件读取 config.get，检查 `assert_eq!(values["mode"], "ok")`。重开实例再运行。补测已保存的 false、0 和空字符串。另建缺少必填普通字段的包，断言启用失败且错误指向该字段。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_1 plugin_p1c_install_config -- --test-threads=4`，确认运行时缺少 mode。
- [ ] 在 `crates/api/src/plugins/config_ops.rs` 抽取 `effective_public_config<L: PluginConfigLookup>(lookup: &L, plugin_id: &str, version: &PluginVersionMetadata, saved: Option<&PluginConfig>) -> Result<PluginConfig, (&'static str, String)>`，复用 `validate_config_for_enable` 的 schema 默认值与普通字段校验。无保存记录时保留 revision 0。
- [ ] 在 `crates/api/src/plugins/ports/mod.rs` 的运行时 config_get 路径，在同一 App 读快照内核对代次、包和授权，取得对应版本与配置并调用上述函数。只序列化公开值。生命周期继续使用传入的快照，不写入默认值或递增 revision。
- [ ] 重跑 API 用例和 `python3 scripts/with-build-lock.py cargo test -j4 -p api --lib plugins::ports -- --test-threads=4`，确认默认值、显式值、版本和脱敏均正确。
- [ ] 提交 `fix(plugins): align runtime configuration with activation defaults`。
