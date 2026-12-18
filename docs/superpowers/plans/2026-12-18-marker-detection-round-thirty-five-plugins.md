# 第 35 轮 · 插件配置保存与任务周期修复方案

> **For agentic workers** — 实施时必须使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，用 `- [ ]` 逐项跟踪。

**目标**　保存插件普通配置时，保留用户选择的手动调度方式和未编辑的显式配置值。

**架构**　服务端以任务绑定决定是否同步周期，配置默认值只更新确实存在的周期。前端保留原始字段是否存在的信息，规范化时区分有效值、自动生成的空白控件和用户主动清除。

**技术栈**　Rust 2024、api、plugin-package、SQLite、React、TypeScript、Testing Library、node:test。

**依据**　审查 `92eab65f...eb3d7950`。[任务更新契约](../../plugins/ui-and-api.md#L248)、[配置校验](../../../crates/api/src/plugins/config_ops.rs#L432-L442)、[默认值填充](../../../crates/plugin-package/src/config_values.rs#L166-L175)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。项目尚未上线，直接基于当前版本和空库设计，不做升级、迁移或兼容。复现使用独立临时夹具，以下步骤为待实施的代码修复，不提交开发文档。 两个任务互相独立。遵循 [ADR-0013](../../adr/0013-wasm-plugin-runtime.md#插件不使用密钥)，插件无密钥。只使用普通配置，不引入签名、验签、信任库、配置 secrets 或端点委托密钥。保留包与资产 SHA-256 校验、管理员鉴权、按包 UI 授权、权限检查和宿主管理的 Site 凭据隔离。

## 复核重点

1. `interval_secs: null` 表示无周期。插件停用、配置保存、恢复启用后仍只能手动运行。
2. 已有周期的任务继续同步有效间隔，保留 revision、幂等和 Jobs 同步语义。
3. 只修改一个字段时，其他显式配置逐项保留，包括空字符串枚举、false 和空数组。
4. 选择“自动 / 默认”和主动清空可选对象仍能删除相应配置。空白控件不自动生成可选对象。
5. 保存后重新加载得到相同的有效配置，校验与并发保护不被绕过。

## 任务 1　P2 原样保存配置会把手动签到改为每天一次

**已复现**　将 `cm.checkin` 的 `check-in` 设为已启用且无周期。停用插件后读取配置，原样 PUT `values: {}`，HTTP 200，绑定从 `None` 变为 `Some(86400)`。[同步逻辑](../../../crates/api/src/plugins/config_ops.rs#L129-L178)对名为 check-in 的绑定直接写入默认周期，只有其他任务才筛选已有周期的绑定。[前端恢复流程](../../../web/lib/api/plugin-workflows.ts#L252-L279)会按新绑定重新启用任务，因此存在意外周期执行的风险。实际验证到绑定变更，未等待一天执行。

- [ ] 在 [round31.rs](../../../crates/api/tests/plugin_http_ops_tasks/round31.rs#L603-L635) 增加 `round35_keep_manual`。使用 `installed().await` 和 `post` 提交 `{"enabled":true,"schedule":{"interval_secs":null},"config":{}}`。调用 `disable_plugin` 后保存当前 binding_id、definition_revision 与 interval_secs，确认此时仍无周期。
- [ ] GET `/api/v1/plugins/cm.checkin/config`，用原样 schema_revision、values、匹配的 If-Match 和独立幂等键 PUT。断言 200，`assert_eq!(binding(&env).definition.interval_secs, None)`，绑定标识和定义版本与停用后相同，响应无 `task_revision_change`。以相同幂等键重放后结果不变。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_1 plugin_http_ops_tasks -- --test-threads=4`，确认旧代码得到 `Some(86400)`。再覆盖手动签到与另一个周期任务同时存在、显式修改配置周期、已有周期任务正常调整到 7200 秒。
- [ ] 修改 `crates/api/src/plugins/config_ops.rs` 的 `sync_interval_secs_task_binding_in_app`。在匹配 `check-in` 的分支先处理 `Some(binding) if binding.definition.interval_secs.is_none() => return Ok(None)`。仅在完全没有 check-in 绑定时才执行现有的唯一周期任务回退。相同周期、无周期或目标不唯一时不写定义、不发布变更凭据、不触发额外 Jobs 同步。
- [ ] 在 [plugin-ui-workflows.test.tsx](../../../web/test/plugin-ui-workflows.test.tsx) 增加停用、保存、重新启用的公开工作流测试。验证 [enableBoundTask](../../../web/lib/api/plugin-workflows.ts#L124-L141) 仍显式发送 `interval_secs: null`，保留绑定和 generation 校验。检查恢复后没有周期排期且手动运行仍可用。若发现意外从无周期变为有周期，禁止自动启用该任务并报告待确认的任务 ID。
- [ ] 重跑 API 命令，保留 [live_save.rs](../../../crates/api/tests/plugin_http_ops_tasks/live_save.rs#L144-L204) 的周期变更与重放覆盖。运行 `python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test test/plugin-ui-workflows.test.tsx`。单独提交 `fix(plugins): preserve manual task schedules on config save`。

## 任务 2　P2 修改无关字段导致有效的可选配置丢失

**已复现**　在 JSDOM 渲染真实 [PluginSchemaForm](../../../web/components/plugins/PluginSchemaForm.tsx#L56-L69)。只改 label 并点击保存，`onSave` 收到 `{"label":"new"}`，其余三个合法值全部消失。[可选对象判断](../../../web/lib/plugins/schema-validation.ts#L266-L308)和[对象删除分支](../../../web/lib/plugins/schema-validation.ts#L536-L555)会丢弃只包含 false 或空数组的对象。[空字符串分支](../../../web/lib/plugins/schema-validation.ts#L659-L670)还会删除有默认值的合法空字符串枚举。服务端对缺失的 mode 填入 auto，改变原配置含义。

- [ ] 在 [plugin-ui-round12-slice-f.test.tsx](../../../web/test/plugin-ui-round12-slice-f.test.tsx) 添加 `round35_preserve_explicit_values`，使用以下数据。根对象和两个可选子对象均设 `additionalProperties: false`。label 为字符串，mode 为字符串枚举 `["","auto"]` 且默认值为 `"auto"`，options.report 为布尔值，filters.names 为字符串数组。

  ```ts
  const values = { label: "old", mode: "", options: { report: false }, filters: { names: [] } }
  // 渲染可编辑表单，onSave 记录 payload
  fireEvent.change(screen.getByLabelText("label"), { target: { value: "new" } })
  await act(async () => fireEvent.click(screen.getByRole("button", { name: "保存配置" })))
  assert.deepEqual(payload, { ...values, label: "new" })
  ```

- [ ] 运行 `python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test --test-concurrency=1 test/plugin-ui-round8-slice-f.test.tsx test/plugin-ui-round12-slice-f.test.tsx`，确认旧实现只提交 label。再分别验证初始无值、显式选择空字符串、选择“自动 / 默认”、只编辑同一对象里的另一个字段、主动清除整个可选对象。
- [ ] 修改 `web/lib/plugins/schema-validation.ts` 的 `isEffectivelyEmptyOptionalObject` 和 `validateAndNormalizeObject`。逐路径判断原始对象是否自有该键。未变更的显式 false、空数组或合法枚举值参与保留判断，并继续执行 schema 校验。仅由控件初始化生成的占位值仍可折叠。禁止直接合并整个旧对象，以免重新带回已清除或已移除的字段。
- [ ] 保留 [PluginSchemaFields.tsx](../../../web/components/plugins/PluginSchemaFields.tsx#L280-L325) 已有的未设置哨兵。合法的空字符串枚举必须进入正常枚举和字符串校验，不能因存在 default 就删除。未设置仍使用 undefined。若初始值与草稿不足以区分主动清除和未触碰，在 `PluginSchemaForm.tsx` 的 `onSetPath` 记录变更路径，随 schema 或 values 重置，递归传入规范化流程。
- [ ] 用保存结果重新渲染，再提交一次，确认幂等。保留 R8-F3 主动清空对象、R12-F2 省略空白字符串、必填字段及 JSON 输入校验。重跑定向命令及 `python3 scripts/with-build-lock.py pnpm --dir web typecheck`。
- [ ] 运行 `python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test --test-concurrency=1 "test/plugin-ui-*.test.tsx" "test/plugin-ui-*.test.ts"`，验证插件表单与工作流。单独提交 `fix(web): retain explicitly configured plugin values on unrelated edits`。
