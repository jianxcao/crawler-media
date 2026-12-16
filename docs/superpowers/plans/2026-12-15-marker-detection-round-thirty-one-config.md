# 第 31 轮 · 在线保存插件配置与恢复任务修复方案

> **For agentic workers** — 实施时必须使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，用 `- [ ]` 逐项跟踪。

**目标**　旧草稿不能覆盖新配置，在线保存不能无提示地停掉已启用任务。

**架构**　把表单加载的版本作为本次保存的起点，自动停用后只接纳由本次操作产生的版本变化。停用前获取完整的任务快照，重启后逐项恢复，明确报告未完成的阶段和任务。

**技术栈**　TypeScript、React、node:test、tsx、现有插件 HTTP 客户端。

**依据**　审查 `92eab65f...bdd4327f`。[版本与冲突](../../plugins/ui-and-api.md#L196-L199)、[草稿保留](../../plugins/ui-and-api.md#L417)、[在线保存](../../plugins/frontend.md#L112)。使用真实 savePluginConfigLive 和受控 fetch 独立复现，正常对照通过，四个异常场景失败。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。保留原生表单与联邦配置页、同源请求、If-Match、归因校验和密钥控件。不要将密钥写入日志、浏览器存储或错误对象。按现有客户端接口处理错误。

## 复核重点

1. 其他标签页先保存，旧表单保留草稿并提示冲突，见任务 1。
2. 停用完成到再次读取之间，其他管理员修改了配置或包，不得覆盖，见任务 1。
3. 停用前任务读取 503 时插件保持运行，见任务 2。
4. 重启后读取 503 或某项恢复失败，说明配置已保存及任务状态，见任务 2。
5. 原先禁用的任务保持禁用，未发生冲突时保留更新后的周期，见任务 2。

## 任务 1　P1 在线保存绕过旧草稿的版本检查

[表单](../../../web/components/plugins/PluginConfigHost.tsx#L325-L342)传入 expectedRevision，[运行中路径](../../../web/lib/api/plugin-workflows.ts#L96-L129)改用最新详情版本。服务端[只校验请求所带版本](../../../crates/api/src/plugins/config_ops.rs#L368-L390)。实测表单版本 10、服务端版本 15，停用请求带 15，配置写入带 17，旧值覆盖新值。再测停用后其他人写入导致版本从 12 变为 13，客户端也直接使用 13。

- [ ] 在 `web/test/plugin-ui-workflows.test.tsx` 复用 makeDetail 与 jsonResp。新增 `Round 31 stale live draft` 和 `Round 31 edit during drain`。桩只接受与当时 revision 一致的 If-Match。停用仿照[开始](../../../crates/store/src/plugins/lifecycle.rs#L145-L149)与[完成](../../../crates/store/src/plugins/lifecycle.rs#L306-L316)两次状态更新。覆盖另一管理员已停用插件和包发生变更。

```ts
await assert.rejects(savePluginConfigLive("cm.checkin", {
  schema_revision: "schema-1", values: { name: "draft" },
}, { expectedRevision: 10, isRunning: true }), /冲突|已变更/);
assert.equal(server.values.name, "other");
```

- [ ] 运行 `python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test --test-name-pattern='Round 31' test/plugin-ui-workflows.test.tsx`，预期请求成功且服务端变成 draft。
- [ ] 在 `web/lib/api/plugin-workflows.ts` 的 savePluginConfigLive 首次读取后比较 `String(detail.revision) === String(opts.expectedRevision)`，不符时抛出 409，连停用都不发起。停用使用原 expectedRevision。保留初始 package_hash、generation、config_revision，停用成功后确认同一包、切换到本次停用代次、配置未变、无其他活动操作才允许 PUT。删除根据旧版本加一猜测重启版本的分支。存在其他管理员操作时不得强行重启。
- [ ] 保留停用后读取和 PUT 间的 If-Match。最后一次 GET 若 config_revision 不等于 PUT 返回值，不要将旧 values 和新版本拼成同一份快照。在 `web/components/plugins/PluginConfigHost.tsx` 区分冲突和保存成功，冲突时不要通过 onSaved 触发覆盖本地草稿的重载。添加组件层断言 `assert.equal(nameInput.value, "draft")`，验证密钥不回显。
- [ ] 重跑定向命令及 `python3 scripts/with-build-lock.py pnpm --dir web typecheck`。提交 `fix(web): honor the original revision throughout live plugin saves`。

## 任务 2　P1 任务读取失败被当成没有任务

[保存流程](../../../web/lib/api/plugin-workflows.ts#L108-L166)两次读取失败都替换成空数组。实际[停用操作](../../../crates/store/src/plugins/tasks.rs#L31-L37)会将任务全部禁用。分别令第一次或第二次 GET tasks 返回 503，两个场景均返回成功，插件已重启，但原有签到任务维持停用。

- [ ] 同一测试文件新增 `Round 31 task snapshot unavailable` 与 `Round 31 task recovery unavailable`。设置一个已启用、一个已禁用任务，停用清空 enabled。首次读取失败断言 `assert.equal(server.enabled, true)`、`assert.equal(server.tasks[0].enabled, true)` 且配置未改。重启后失败断言 `await assert.rejects(save(), PluginConfigRestartError)`，错误保留已保存的非秘密配置及未恢复的任务 ID。
- [ ] 运行任务 1 的定向命令，预期两个 Promise 均意外成功。
- [ ] 修改 `web/lib/api/plugin-workflows.ts`。停用前读取失败直接退出。成功时按 binding_id 与 task.id 记录原已启用集合。重启后读取失败、目标丢失或身份不同均显式报告。逐个使用重启后定义的 revision、schedule 和 config，保持原禁用任务不变。一项恢复失败时继续处理独立的其他项，最后合并错误。
- [ ] 扩展 PluginConfigRestartError 增加 `stage: "enable" | "restore-tasks"` 和 `pendingTaskIds: string[]`。在 `web/components/plugins/PluginConfigHost.tsx` 提示任务尚未恢复并保留新配置，禁止显示全部成功。覆盖保存失败同时恢复失败、恢复第二项失败、正常修改间隔、任务已自行启用和确实没有任务的对照。
- [ ] 运行 `python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test test/plugin-ui-workflows.test.tsx` 和 typecheck。提交 `fix(web): surface incomplete plugin task restoration`。
