# 第 32 轮 · 插件升级配置与启动回执修复方案

> **For agentic workers** — 实施时必须使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，用 `- [ ]` 逐项跟踪。

**目标**　升级只使用管理员选定的配置版本，启动结果准确反映后台任务状态。

**架构**　所有升级入口共用一次配置一致性检查。插件启用与逐项任务启用分别确认，保留已成功的操作及可重试的任务标识。

**技术栈**　TypeScript、React、现有插件 HTTP 客户端、Node test、tsx。

**依据**　审查 `92eab65f...8ac6af34`。[升级与版本变化](../../plugins/ui-and-api.md#L56-L59)、[运行态与配置冲突](../../plugins/ui-and-api.md#L83-L102)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。保持同源 /api/v1、If-Match、幂等键及终态检查。测试用受控 HTTP 响应，断言持久状态、提交内容和用户可见错误，不记录秘密值。与授权方案都涉及 PluginUploadModal，按任务顺序合并，避免并发编辑。

## 复核重点

1. 配置读取 503，升级中止，原配置不变，见任务 1。
2. 两次 GET 跨越另一次保存，旧值不能借用新 revision 写回，见任务 1。
3. 明确选用默认配置与合法的空配置都可提交，见任务 1。
4. 任务列表为空可成功，分页读取失败必须给出未完成提示，见任务 2。
5. 首项失败后仍处理其他独立任务，绑定被替换时不覆盖新任务，见任务 2。

## 任务 1　P1 保留配置升级可能覆盖现有设置

[准备函数](../../../web/components/plugins/PluginUploadModal.tsx#L170-L190)并行读详情和配置，配置失败被转成 null，再用详情 revision 发送请求。[服务端](../../../crates/api/src/plugins/upgrade_ops.rs#L564-L583)分别校验目标值与旧值。[切换版本](../../../crates/store/src/plugins/upgrade.rs#L251-L256)会写入目标配置。允许默认值的 schema 下，即使选择 preserve 也可能丢失个性化值。

已用实际前端函数和受控 HTTP 响应复现。详情 revision=15、config_revision=4，配置 503 时提交了空对象，配置版本 10/3 时提交了旧值 `{interval_secs:7200}`。两次请求的 If-Match 都是 `"15"`。一致版本 15/4 的对照正常。复现截至准备请求，落库影响由代码确认。

- [ ] 在 `web/test/plugin-ui-market.test.tsx` 用 `jsonResp`、`makeSummary` 和受控 fetch 新增 `Round 32 saved config snapshot`。覆盖上述三组响应，以及 plugin_id 不匹配、仅 config_revision 过期、values 缺失。失败分支使用以下断言，prepared 表示已提交到准备端点的目标配置。

```ts
await assert.rejects(prepareUpgradeWithSavedConfig("cm.checkin", source, "preserve", false))
assert.deepEqual(prepared, [])
assert.deepEqual(saved.values, { interval_secs: 3600 })
```

- [ ] 增加同版本 `values: {}`、带已配置 secret 和明确 `useDefaultCfg=true` 三个正例。核对 `assert.deepEqual(body.target_config.values, expectedValues)`，保留配置路径只发送相应 keep 动作。单独验证 reset 状态且 useDefaultCfg 为 false 时仍须成功读取配置。
- [ ] 运行 `python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test --test-name-pattern='Round 32' test/plugin-ui-market.test.tsx`，确认错误响应或过期响应仍产生准备请求。
- [ ] 在 `web/components/plugins/PluginUploadModal.tsx` 的 `prepareUpgradeWithSavedConfig` 保持原签名，移除吞错逻辑。增加 `assertUpgradeSnapshot(pluginId: string, detail: PluginDetailView, cfg: PluginConfigView): void`。校验两个 ID、正整数管理版本、非负配置版本、两个版本分别相等，values 和 secrets 均为非空引用的对象且不是数组。合法空对象通过。
- [ ] 明确选择默认配置时直接构造空 values 和 secrets。其余情况仅使用已验证的 cfg 和 `buildKeepSecrets(cfg)`。发生版本冲突提示刷新并重新准备，在 `PluginMarketTab.tsx`、`PluginManagerView.tsx`、`usePluginDetailActions.ts` 检查这个错误不会被归为 schema 重置，也不会静默重试。
- [ ] 重跑定向测试，再运行 `python3 scripts/with-build-lock.py pnpm --dir web typecheck`。期望异常路径无提交，正常路径保持值与 If-Match 一致，类型检查通过。
- [ ] 单独提交 `fix(web): require a consistent saved config before plugin upgrade`。

## 任务 2　P2 启用任务失败仍提示启动成功

[启动流程](../../../web/lib/api/plugin-workflows.ts#L30-L57)只读取首页，整段循环共用空 catch。[上层](../../../web/components/plugins/PluginUploadModal.tsx#L239-L251)拿不到 enableWarning。[市场](../../../web/components/plugins/PluginMarketTab.tsx#L194-L206)因此显示已启动。受控响应中插件启用成功，两个任务均停用，首项更新返回 503，函数正常返回且两个任务仍停用。

- [ ] 在 `web/test/plugin-ui-workflows.test.tsx` 复用 `task` 与现有 HTTP 夹具，新增 `Round 32 partial task enable`。启用后返回两个具有独立 binding_id 的任务，首项更新 503，第二项成功。再测空列表、第二页可用、第二页读取失败、绑定替换和已经启用的任务。

```ts
const server = liveServer(t)
Object.assign(server.detail, { revision: 15, enabled: false, lifecycle: "disabled" })
server.tasks = [task("check-in", false), task("verify", false)]
server.failedTask = "check-in"
await assert.rejects(enablePluginAndTasks("cm.checkin", 15), /check-in/)
assert.deepEqual(server.tasks.map(t => t.enabled), [false, true])
```

- [ ] 在 `web/test/plugin-ui-market.test.tsx` 验证显式请求启动时，任务失败后 `assert.match(result.enableWarning ?? "", /check-in/)`，安装已完成，界面不引导重新安装。
- [ ] 运行 `python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test --test-name-pattern='Round 32' test/plugin-ui-workflows.test.tsx test/plugin-ui-market.test.tsx`。现状错误地正常返回。
- [ ] 修改 `web/lib/api/plugin-workflows.ts` 的 `enablePluginAndTasks(pluginId: string, expectedRevision: number | string): Promise<void>`。插件启用成功后取当前详情和 generation，复用 `readLiveTasks` 完整读取，列表失败抛出带阶段的错误。空列表直接成功。
- [ ] 每个待启用任务沿用现有 schedule、config、definition_revision 与 `restore_precondition: { binding_id: task.binding_id, generation: detail.generation }`。逐项处理失败并继续，禁止重试覆盖被替换的绑定。引入 `PluginTaskEnableError extends Error`，字段为 `stage: "list" | "update"`、`pendingTaskIds: string[]`，信息明确“插件已启用，任务未全部启动”。启用成功后的刷新通知放在 finally。
- [ ] `web/components/plugins/` 下的 `PluginManagerView.tsx`、`usePluginDetailActions.ts`、`PluginMarketTab.tsx` 和 `PluginUploadModal.tsx` 显示部分完成及失败 ID，保留已安装状态。区分任务列表不可读与插件启动失败。
- [ ] 运行 `python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test --test-concurrency=1 test/plugin-ui-workflows.test.tsx test/plugin-ui-market.test.tsx` 及 typecheck，确认上述场景与既有配置重启用例全部通过。
- [ ] 单独提交 `fix(web): surface incomplete plugin task activation`。
