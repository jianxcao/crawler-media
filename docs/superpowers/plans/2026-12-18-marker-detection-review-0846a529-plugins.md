# 插件任务调度与配置保存修复方案

> **For agentic workers** — 实施时使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，逐项勾选 `- [ ]`。

**目标**　避免配置保存覆盖他人的任务周期、阻止无效参数的周期任务启用，并保留用户已保存的合法空字符串。

**架构**　配置写入时在同一 App 事务内校验任务绑定版本。命令调度与 HTTP 调度复用插件包中的输入约束。前端表单按初始字段是否存在区分显式值和空白控件。

**技术栈**　Rust 2024、api、plugin-package、SQLite、React、TypeScript、Testing Library、node:test。

**依据**　审查 `origin/main...feat/marker-detection`（`92eab65f...0846a529`）。[在线保存与并发控制](../../plugins/ui-and-api.md#L98)、[任务输入契约](../../plugins/authoring.md#L312)、[上一轮配置保存要求](2026-12-18-marker-detection-round-thirty-five-plugins.md)。

## 共同约束

遵守 [AGENTS.md](../../../AGENTS.md)。项目尚未上线，按当前版本空库设计，不做升级或兼容。下述复现来自临时夹具，实施时先把回归测试写入仓库。测试在允许本地回环的环境运行，禁止访问真实外部服务。只提交对应实现和测试，不提交开发文档。 遵循 [ADR-0013](../../adr/0013-wasm-plugin-runtime.md#插件不使用密钥)。插件不使用密钥，不引入签名、验签、信任库、配置 secrets 或端点委托密钥。保留包与资产 SHA-256 校验、管理员鉴权、按包 UI 授权、权限检查及宿主管理的 Site 凭据隔离。三项可独立执行。

## 复核重点

1. 停用后另一管理员改了周期，保存旧草稿不能覆盖新周期，即使任务原来已停用。
2. 同 ID 更换绑定、并发改配置和重放相同请求都可区分，手动任务仍无周期。
3. 缺少必填输入时禁止启动周期任务，已配置正确输入后可启用。
4. 包内输入约束文件缺失、配置过期或任务已替换时安全拒绝，停用任务始终可用。
5. 修改无关字段和再次保存时保留合法空字符串，主动清除与非法输入继续按约束处理。

---

## 任务 1　P2 在线保存覆盖另一名管理员刚写入的任务周期

[在线保存流程](../../../web/lib/api/plugin-workflows.ts#L315-L360)在停用前保存了任务版本，但配置 PUT 只传插件版本。[服务端](../../../crates/api/src/plugins/config_ops.rs#L175-L187)重新读取绑定后用最新版本写入，导致旧草稿也能覆盖并发修改。恢复阶段核对版本时，覆盖已经发生。

- [ ] 在 [round31.rs](../../../crates/api/tests/plugin_http_ops_tasks/round31.rs#L762-L798) 增加 `live_config_rejects_concurrent_interval_change`。`installed()` 建立 600 秒任务。停用后 GET 配置并保存插件和任务快照。另一管理员以当前任务版本提交 `{"enabled":false,"schedule":{"interval_secs":3600},"config":{}}`，确认写入成功。原请求用之前的插件 If-Match 和相同 schema_revision 保存 `{"interval_secs":7200,"sites":[]}`。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_1 plugin_http_ops_tasks -- --test-threads=4`。在请求尚未扩展时先断言 `assert_eq!(binding(&env).definition.interval_secs, Some(3600))`。临时测试中 PUT 返回 200，任务从版本 4 变为 5，周期变为 7200。扩展契约后传入旧任务快照，断言 409、`plugin.revision_conflict`，插件配置与任务均不变。
- [ ] 在 `crates/api/src/plugins/types.rs`、`crates/api/src/http/plugins/dto.rs` 和 `crates/api/src/http/plugins/config_and_perms.rs` 给配置 PUT 增加 `expected_tasks: Vec<PluginTaskRevision>`。复用已有 task_id、binding_id、definition_revision。无任务时传空数组。让 `PluginConfigView` 返回当前任务快照，读取与配置使用同一个 App 快照。同步调整 `docs/plugins/ui-and-api.md` 的请求和响应说明。
- [ ] 在 `crates/api/src/plugins/config_ops.rs` 的 `apply_config_update_tx` 内，校验完整任务集合和每个版本后再调用 `save_plugin_config`。复用停用时的集合校验，拒绝重复、遗漏、替换和并发变化。校验与周期同步须在同一事务完成。命中相同幂等请求仍返回原凭据。保留无周期任务、唯一周期任务和无变更不升级版本的规则。
- [ ] 在 `web/lib/api/plugins.ts`、`web/lib/api/plugin-workflows.ts` 和 `web/components/plugins/PluginConfigHost.tsx` 传递快照。离线保存沿用加载草稿时的快照。在线保存使用本次停用已确认的绑定和定义版本变化，不能用停用后的任意最新读数覆盖预期。冲突时保留草稿并报告实际停用状态，禁止自动恢复存在冲突的任务。同步更新所有配置写入调用点及测试构造。
- [ ] 在 [plugin-ui-workflows.test.tsx](../../../web/test/plugin-ui-workflows.test.tsx#L573) 用 `beforePut` 改动 interval_secs，分别覆盖原先已启用、已停用、同名绑定替换和正常重放。重跑 API 命令及 `python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test test/plugin-ui-workflows.test.tsx`，均应通过。提交 `fix(plugins): guard schedule updates with the original task revisions`。

## 任务 2　P2 schedule.set 启用缺少必填输入的周期任务

[命令执行](../../../crates/api/src/plugins/effect.rs#L206-L242)只核对任务声明，将原配置直接复制到新定义。安装时任务可以带空对象且默认停用。[定时运行](../../../crates/api/src/plugins/wasm_runner.rs#L233-L237)会把保存值序列化为 validated_input。实测要求 action 的任务以空配置成功启用，周期为 120 秒。验证截至启用和绑定写入，未等待实际周期执行。

- [ ] 在 [plugin_p1c_support/pkg.rs](../../../crates/api/tests/plugin_p1c_support/pkg.rs#L140-L162) 添加独立的必填输入夹具。沿用 sync 的 manifest 和权限，仅改任务 schema 为 `{"type":"object","additionalProperties":false,"required":["action"],"properties":{"action":{"type":"string","minLength":1}}}`，保留原 schema 方言声明。不要改变现有可选输入夹具。
- [ ] 在 [plugin_p1c_operations.rs](../../../crates/api/tests/plugin_p1c_operations.rs#L86-L185) 新增 `schedule_set_requires_valid_task_input`。安装启用插件，初始任务配置为空。通过现有生产适配器发送 `schedule.set`，指定 sync、enabled=true、interval_secs=120 和当前 definition_revision。执行 `drain_ticks` 后断言 `assert_ne!(settled.state, PluginOperationState::Succeeded)`，再验证任务仍禁用、定义版本不变、无可运行的定时 Job。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_3 plugin_p1c_operations -- --test-threads=4`。旧实现得到 `Succeeded`、`enabled: true`、`public_config: {}`。
- [ ] 将 [task_ops.rs](../../../crates/api/src/plugins/task_ops.rs#L653-L731) 的 `validate_task_declared_and_input_sync(data_dir: &Path, version: &PluginVersionMetadata, task_id: &str, input: &serde_json::Value, allow_null: bool) -> Result<(), PluginServiceError>` 调整为 `pub(super)`。在 `effect.rs` 的 `execute_schedule_set` 中，对启用请求在保存绑定之前用 `store.data_dir()`、已读取的包版本、任务 ID、实际 public_config 和 false 调用它。读取 schema 时不持有 writer。
- [ ] 对非法输入返回明确的拒绝阶段，文件读取失败不得发布启用状态。写入仍复核包、generation、binding 和定义版本。`schedule.disable` 及停用请求不受损坏输入阻碍。在 `wasm_runner.rs` 交给 guest 前复核有效输入，保留已校验的单次 input_override 语义，错误不泄露配置内容。
- [ ] 补测合法 `{"action":"sync"}`、可选输入、schema 文件不可读、并发替换绑定和停用。重跑 API 命令，检查原有合法调度、HTTP 手动运行和重放通过。提交 `fix(plugins): validate effective task input before enabling schedules`。

## 任务 3　P2 保存无关字段时丢失合法的普通空字符串

[空值判断](../../../web/lib/plugins/schema-validation.ts#L617-L627)识别了已保存的空字符串，但[可选对象折叠](../../../web/lib/plugins/schema-validation.ts#L255-L280)和[默认值处理](../../../web/lib/plugins/schema-validation.ts#L671-L683)仍会删除普通字符串。服务端[为缺失字段填默认值](../../../crates/plugin-package/src/config_values.rs#L166-L175)。这里的字段没有 enum，也没有禁止空串的约束。

- [ ] 在 [plugin-ui-round12-slice-f.test.tsx](../../../web/test/plugin-ui-round12-slice-f.test.tsx#L578-L629) 增加 `preserve_explicit_blank_string_on_unrelated_edit`。label、prefix 和 opts.suffix 都是字符串，后两者的 default 为 `"abc"`。opts 为可选对象。渲染真实 PluginSchemaForm，使用以下输入和断言。

  ```ts
  const values = { label: "old", prefix: "", opts: { suffix: "" } }
  // 用上方 schema 和 values 挂载表单，onSave 将参数写入 payload
  fireEvent.change(screen.getByLabelText("label"), { target: { value: "new" } })
  await act(async () => fireEvent.click(screen.getByRole("button", { name: "保存配置" })))
  assert.deepEqual(payload, { ...values, label: "new" })
  ```

- [ ] 运行 `python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test --test-concurrency=1 test/plugin-ui-round8-slice-f.test.tsx test/plugin-ui-round12-slice-f.test.tsx`。临时 JSDOM 用例只收到 `{"label":"new"}`。
- [ ] 在 `web/lib/plugins/schema-validation.ts` 中让 `isEffectivelyEmptyOptionalObject` 的显式值判断同时识别原对象自有且依旧为 `""` 的普通字符串。`validateAndNormalizeObject` 的省略逻辑与 `emptyStringAllowed` 共用相同规则，保留后仍执行类型、长度、pattern 和 enum 校验。禁止将未触碰的空白控件或站点、下载器的未选择状态当成已保存字符串。
- [ ] 重新加载保存结果再提交，断言值不变。加测原本缺失、原为非空后主动清除、用户移除整个可选对象、拒绝空串的 pattern、显式 false 和空数组。重跑定向命令及 `python3 scripts/with-build-lock.py pnpm --dir web typecheck`，要求均通过。提交 `fix(web): preserve saved blank strings with nonempty defaults`。
