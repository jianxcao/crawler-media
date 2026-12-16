# 第 32 轮 · 插件安装确认与授权范围修复方案

> **For agentic workers** — 实施时必须使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，用 `- [ ]` 逐项跟踪。

**目标**　升级保留所有已选对象范围，新增权限、信任前端和启动插件分别由管理员确认。

**架构**　安装和升级共用宿主确认界面，按预检返回的完整授权记录生成提交内容。前端信任使用已有按包哈希重新鉴权的流程。已有授权不因同名能力而合并。

**技术栈**　React、TypeScript、Node test、Rust 2024、axum、Store。

**依据**　审查 `92eab65f...8ac6af34`。[包级信任](../../plugins/ui-and-api.md#L35)、[安装升级确认与默认状态](../../plugins/ui-and-api.md#L56-L69)、[对象范围](../../plugins/ui-and-api.md#L87)、[宿主职责](../../plugins/frontend.md#L34)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。不引入旧字段兜底，不依据浏览器自报值扩大范围。保留 preparation_id、consent_token、package_hash、revision 校验。先完成同轮配置方案对共享文件的修改，再串行合并本文两项。

## 复核重点

1. 同一 capability 对应两个 Site 或两个 Downloader，保留两条授权，见任务 1。
2. 等价对象表示不重复提交，缺失明确候选时不生成 Global，见任务 1。
3. 新增敏感能力在确认前未选中，取消后原版本仍生效，见任务 2。
4. 重新预检或目标包哈希变化后，之前的选择不能自动生效，见任务 2。
5. 带 UI 的新包安装完成后默认停用且未获得新信任，单独授权只针对当前包，见任务 2。

## 任务 1　P2 升级悄悄丢弃第二个对象的授权

[后端 diff](../../../crates/api/src/plugins/upgrade_ops.rs#L606-L640)保留全部匹配对象，[前端](../../../web/components/plugins/PluginUploadModal.tsx#L152-L168)只用 capability 做 Map 键。[落库](../../../crates/store/src/plugins/upgrade.rs#L259-L275)按提交数组重建目标包的授权。已通过实际 `runPreparedInstallOrUpgrade` 和受控预检复现，kept 含 read:sites 的 SITE-A、SITE-B，提交只剩 SITE-A。两个代号用于前端复现，集成测试使用有效 SiteId。

- [ ] 在 `web/test/plugin-ui-market.test.tsx` 添加 `Round 32 retains exact scopes`。按已有 HTTP 夹具捕获升级正文，两条 Site 都选中，再用两个 `Object { kind: "downloader", id }` 验证同样语义。分别覆盖撤选一项、removed、重复项、无候选。

```ts
assert.deepEqual(body.grants, [grantA, grantB])
assert.equal(body.grants.some((g: PluginGrantSpec) => g.scope === "Global"), false)
assert.deepEqual(singleSelection.grants, [grantB])
```

- [ ] 运行 `python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test --test-name-pattern='Round 32 retains' test/plugin-ui-market.test.tsx`，确认当前只出现第一个 Site。
- [ ] 新建 `web/components/plugins/plugin-grants.ts`，提供 `grantKey(grant: PluginGrantSpec): string` 和 `selectedGrants(diff: GrantDiffView, keys: ReadonlySet<string>): PluginGrantSpec[]`。按[服务端范围语义](../../../crates/store/src/plugins/authority.rs#L150-L195)计算 capability、对象类型和规范 ID 组成的键。只处理 kept 与 added，去除等价项，保留原始 scope 和 sensitive。相同键出现矛盾标记或 required 缺少候选时中止并要求重新预检。
- [ ] `web/components/plugins/PluginUploadModal.tsx` 中的 `PreparationDetailsBox` 和 `runPreparedInstallOrUpgrade` 改用 `selectedGrantKeys: ReadonlySet<string>`。逐行显示范围并切换，必需能力按至少一个已选范围校验。同步 `PluginManagerView.tsx`、`PluginMarketTab.tsx`、`usePluginDetailActions.ts` 及测试中的调用点，不再补造 Global。
- [ ] 重跑上述测试和 `python3 scripts/with-build-lock.py pnpm --dir web typecheck`。确认两个对象均保留，取消一个不会影响另一个，缺失候选不提交。
- [ ] 单独提交 `fix(web): preserve every selected grant scope on package switches`。

## 任务 2　P1 安装与更新入口代替管理员确认新增权限和前端信任

静态审查。[市场安装](../../../web/components/plugins/PluginMarketTab.tsx#L182-L206)默认选择全部权限并自动启动。[列表](../../../web/components/plugins/PluginManagerView.tsx#L184-L211)、[详情](../../../web/components/plugins/usePluginDetailActions.ts#L144-L173)和市场更新在无需重新鉴权时直接执行。[执行函数](../../../web/components/plugins/PluginUploadModal.tsx#L199-L230)固定传 `trust_ui: true`，本地上传也预选全部权限。符合[包条件](../../../crates/api/src/plugins/install_ops.rs#L98-L123)的 UI 会在[安装](../../../crates/api/src/plugins/install_ops.rs#L747-L759)或[升级](../../../crates/api/src/plugins/upgrade_switch_exec.rs#L174-L185)时获得信任。现有 API 测试明确支持主动传 true，问题在于宿主未让管理员作选择。

- [ ] 在 `web/test/plugin-ui-market.test.tsx` 添加 `Round 32 explicit consent`，覆盖市场、已安装列表、本地上传与重置后的再准备。对新增 `command:downloader.delete-files` 的包，预检后断言 `assert.equal(checkbox.checked, false)`、`assert.equal(installed.version, oldVersion)`。取消或重新准备后仍未切换版本。确认安装后断言 `assert.equal(body.trust_ui, false)` 和 `assert.equal(installed.enabled, false)`。在 `web/test/plugin-ui-workflows.test.tsx` 覆盖详情更新及单独信任新包。
- [ ] 在 `crates/api/tests/plugin_http_lifecycle_upgrade.rs` 增加 `round32_sensitive_diff`，构造含上述新能力的升级，检查对应项 `assert_eq!(added["sensitive"], true)`。安装预检在 `crates/api/tests/plugin_http_trust_install.rs` 做同样断言。
- [ ] 运行 `python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test --test-name-pattern='Round 32' test/plugin-ui-market.test.tsx test/plugin-ui-workflows.test.tsx` 和 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_3 --test api_suite_4 round32_sensitive_diff -- --test-threads=4`。预期现状跳过确认或预选全部，后端新增项固定为 false。
- [ ] 在 `crates/api/src/plugins/install_ops.rs` 提供 `pub(super) fn grant_is_sensitive(capability: &str) -> bool`，统一现有宿主标注的 `command:downloader.delete-files`、`hooks:` 与 `http` 前缀类别，在该文件及 `upgrade_ops.rs` 生成新增项时使用。对所有新增项要求明确选择，避免依赖敏感标记决定是否确认。
- [ ] 在 `web/components/plugins/PluginGrantReview.tsx` 抽取并复用预检界面，输入 `prep: InstallationPreparationView | UpgradePreparationView`、`onConfirm: (keys: ReadonlySet<string>) => void`、`onCancel: () => void`。初始仅选 kept，展示来源、版本、包哈希、增删范围、配置及状态变化，敏感标识读预检结果。以 preparation_id 和 package_hash 重置选择，失效或冲突后要求重新准备。
- [ ] 将任务 1 的四个入口和重新鉴权、重置重试分支接入确认页。新安装默认 `autoEnable: false`，显示已安装、待配置或启动。安装与升级均传 `trust_ui: false`，需要信任时使用[现有独立流程](../../../web/components/plugins/usePluginDetailActions.ts#L232-L257)。保留管理员明确启动、既有启用状态和独立重置确认。
- [ ] 更新 `web/test/plugin-ui-market.test.tsx` 原先直接期待安装启动的场景，保留仓库切换与失败恢复断言。运行 `python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test --test-concurrency=1 test/plugin-ui-market.test.tsx test/plugin-ui-workflows.test.tsx test/plugin-ui-sdk-host.test.ts`、上述两个 API 测试及 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 plugin_remote_repository -- --test-threads=4`。确认主动授权仍可用，默认安装不信任新 UI，取消无变更。
- [ ] 单独提交 `fix(plugins): require explicit review before granting new permissions`。
