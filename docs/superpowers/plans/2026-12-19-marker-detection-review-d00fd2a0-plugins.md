# 插件任务并发更新、停用与草稿保存修复方案

> **For agentic workers** — 实施时使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，逐项勾选 `- [ ]`。

**目标**　排队的旧命令和旧草稿不能覆盖管理员的新操作，包内任务输入定义损坏时管理员仍可停用任务。

**架构**　命令受理时固定任务身份和版本，执行时在 App 写事务中复核。管理接口只允许纯停用跳过包内输入校验。前端保存时使用打开草稿时的任务快照，冲突后保留输入。

**技术栈**　Rust 2024、SQLite、Tokio、React、TypeScript、node:test、Testing Library。

**依据**　审查范围为 `origin/main...feat/marker-detection`（`92eab65f...d00fd2a0`）。 参照[上轮插件方案](2026-12-18-marker-detection-review-0846a529-plugins.md)及 [ADR-0013](../../adr/0013-wasm-plugin-runtime.md#插件不使用密钥)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。项目尚未上线，按当前版本空库设计，不做升级或兼容。临时复现用例未写入仓库，实施时先补回归测试。测试在允许本地回环的环境运行，禁止访问真实外部服务。只提交实现与测试，不提交开发文档。 插件不使用密钥，不引入签名、验签、公私钥、信任库、配置 secrets 或端点委托密钥。保留包与资产 SHA-256、管理员鉴权、按包授权 UI、能力和目标检查、宿主管理的 Site 凭据隔离。任务的 `binding_id` 和 `definition_revision` 分别表达身份与版本。

**文件分工**　`crates/store/src/plugins/operations.rs` 负责命令受理与持久化，`crates/api/src/plugins/effect.rs` 执行调度命令，`crates/api/src/plugins/task_ops.rs` 管普通任务更新，`web/components/plugins/PluginConfigHost.tsx` 管草稿。Rust 复用 [round39.rs](../../../crates/api/tests/plugin_p1c_operations/round39.rs) 中的安装、授权及有效任务配置，前端复用 [plugin-ui-workflows.test.tsx](../../../web/test/plugin-ui-workflows.test.tsx#L331-L366) 的 renderConfig 与 liveServer。

**定向命令 R**　`python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_3 plugin_p1c_operations -- --test-threads=4`

**定向命令 W**　`python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test --test-concurrency=1 test/plugin-ui-workflows.test.tsx`

## 复核重点

1. 管理员停用后，先前已受理的旧命令不得重新启用任务。
2. 删除并同名重建的任务即使版本相同，也要拒绝旧命令。
3. schema 缺失时允许原样停用，仍拒绝修改配置、变更周期和启用。
4. 相同配置版本下刷新任务列表，不得让旧草稿获得新版本的写入资格。
5. 多次刷新、切换插件和显式重新加载后，草稿值与任务快照始终来自同一份配置。

## 任务 1　P2　旧 schedule.set 命令重新启用管理员刚停用的任务

[管理命令入口](../../../crates/api/src/plugins/admin_ops.rs#L558-L587) 的外层版本对应插件。[执行器](../../../crates/api/src/plugins/effect.rs#L226-L264) 在 payload 未带 expected_revision 时采用执行当下的任务版本，而[任务更新](../../../crates/store/src/plugins/tasks.rs#L120-L132) 单独递增定义版本。实测启用状态和间隔从 true、600 秒变为 false、600 秒，队列执行后变回 true、900 秒。

- [ ] 加 `queued_schedule_set_cannot_undo_admin_disable`。先配置 `{"action":"sync"}` 并启用 600 秒周期。用正确的插件版本提交 `{"task_id":"sync","enabled":true,"interval_secs":900}`，不传内层版本。断言状态 Queued。随后用当前定义版本成功调用 `update_task` 停用，最后执行 `drain_ticks(&state)`。
- [ ] 跑 R。观察 `assert!(!binding().definition.enabled)` 失败。固定预期为旧命令冲突、周期仍为 `Some(600)`、定义版本等于停用后的版本、没有重新启用的 JobDef。
- [ ] 在 `operations.rs` 的 `accept_plugin_command` 共用受理事务中，为 schedule.set 保存宿主读取的 `ScheduleBindingSnapshot { binding_id: Option<uuid::Uuid>, definition_revision: i64 }`。不存在时固定为 `None, 0`。显式传入任务版本时必须匹配。先处理幂等重放，首次受理才取快照。将快照和原始 payload 分离持久化，避免改变请求幂等比较或接受调用方提供的宿主快照。涉及 `crates/store/src/schema/v1/app.sql` 与 `crates/store/src/plugins/operation_payloads.rs`，不对旧数据做兼容。
- [ ] 在 `effect.rs::execute_schedule_set` 取回原快照，读取绑定时核对身份和版本，锁外验证输入，再在 `app_write` 中核对身份并将原始定义版本交给 `save_plugin_task_binding`。冲突返回 `binding-conflict`，跳过 Jobs 同步。保留插件生命周期、generation、包哈希和能力校验。所有提交来源使用相同机制。
- [ ] 重跑 R。另测同名重建且定义版本相同、受理时无绑定后新增、重启恢复、同一请求重放和正常更新。失败操作不写任务或 JobDef，重放返回原 operation_id。运行 `python3 scripts/with-build-lock.py cargo test -j4 -p store plugin -- --test-threads=4`。
- [ ] 单独提交 `fix(plugin): bind queued schedules to accepted task revisions`。

## 任务 2　P2　缺少任务 schema 时管理页无法停用任务

[管理页开关](../../../web/components/plugins/usePluginDetailActions.ts#L198-L208) 调用普通任务更新。[服务端](../../../crates/api/src/plugins/task_ops.rs#L169-L174) 对纯停用也读取包内 schema。临时移除测试包中的 `schemas/task.schema.json` 后，管理接口返回 HTTP 400、`plugin.invalid_package`，绑定仍启用。现有 schedule.disable 命令用例未覆盖管理页实际入口。

- [ ] 加 `admin_can_disable_unchanged_task_with_missing_schema`。复用任务 1 的 600 秒有效配置，在临时包中移除 schema。调用 `update_task`，传 `enabled=false`、原周期、原 public_config 和原 definition_revision。跑 R，确认 `assert_eq!(result.unwrap().state, PluginOperationState::Succeeded)` 在现有实现失败。
- [ ] 在 `task_ops.rs` 增加 `is_pure_disable(current: &PluginTaskBinding, input: &UpdateTaskInput) -> bool`。要求原任务已启用、新值为关闭、周期与 JSON 配置完全相等、版本一致。仅此情形跳过包内输入校验，其他请求保持现有校验。
- [ ] `update_task_with_restore_precondition` 在锁外读取并保存原绑定，事务内复查 binding_id、版本、周期、配置以及包身份。先验证幂等回放和恢复前提，发现变化按现有冲突处理。纯停用从当前绑定复制定义并只改 enabled，复用原保存和 Jobs 同步。禁止将任意无效配置借停用写入。
- [ ] 重跑 R。断言定义版本恰加 1、JobDef 不再调度、配置和周期未变。分别修改配置、改周期、提交旧版本、恢复启用，均应被拒且不改变任务。保留原 schedule.disable 用例。
- [ ] 单独提交 `fix(plugin): allow unchanged task disable without input schema`。

## 任务 3　P2　刷新后旧配置草稿覆盖他人修改的周期

[载入逻辑](../../../web/components/plugins/PluginConfigHost.tsx#L140-L153) 每次更新 configView，配置版本没变时保留旧输入。[保存逻辑](../../../web/components/plugins/PluginConfigHost.tsx#L302-L311) 使用最新的 tasks，导致[保存前比对](../../../web/lib/api/plugin-workflows.ts#L323-L342) 通过。实测只编辑名称，另一管理员将周期从 600 改为 3600 秒，刷新后保存发出了停用、保存、启用、更新任务四次写入，周期被改回 600 秒。

- [ ] 为 `renderConfig` 暴露 `refresh(): void`，只递增 reloadKey。新增 `same_config_reload_keeps_task_snapshot_of_dirty_draft`，沿用原 Round 39 测试，编辑名称为 draft，改服务端周期为 3600 并递增 definition_revision，保持 config_revision。触发刷新，等待新响应实际应用后提交。跑 W，确认 `assert.equal(server.tasks[0].schedule.interval_secs, 3600)` 实际为 600。
- [ ] 在 `PluginConfigHost.tsx` 用 `draftBaseRef: React.MutableRefObject<PluginConfigView | null>` 或等价的 `useRef<PluginConfigView | null>(null)` 管理草稿基线。让 `applyConfigSnapshot` 同步更新输入及不可变任务快照。仅在首次载入、切换插件、用户明确放弃草稿并重新加载、确认保存成功时接受新基线。脏草稿期间后台刷新只更新展示信息。
- [ ] `saveFullConfig` 取同一份基线的 revision、schema_revision、tasks 和当前草稿值。被动刷新发现配置、包或任务变化时保留草稿、提示冲突，避免发起停用请求。复用 `web/lib/api/plugin-workflows.ts` 的实时核验，覆盖刷新结束后到提交前的二次变更。普通表单与插件 UI 提交使用同一基线。
- [ ] 重跑 W。断言 `assert.deepEqual(server.writes, [])`、`assert.equal(input.value, "draft")`、服务端名称仍为 original。补重复刷新、任务同名换绑定、切换插件、显式重新载入并成功保存的对照用例。执行 `python3 scripts/with-build-lock.py pnpm --dir web typecheck` 和 `python3 scripts/with-build-lock.py pnpm --dir web test`。
- [ ] 单独提交 `fix(web): preserve task revisions with plugin config drafts`。
