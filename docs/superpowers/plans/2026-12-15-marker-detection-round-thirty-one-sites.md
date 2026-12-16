# 第 31 轮 · Site 维护命令的目标、回执与原生签到修复方案

> **For agentic workers** — 实施时必须使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，用 `- [ ]` 逐项跟踪。

**目标**　维护命令对准提交时选定的 Site 和账号，对账只接受对应操作的证据，状态接口返回的原生签到 Provider 可直接使用。

**架构**　接收命令时绑定 Site 版本及凭据代次，执行前验证。维护窗口继续负责业务去重，命令另行保存每次领取与结算的关联。状态展示、受理与执行共享原生 Provider 选择规则。

**技术栈**　Rust 2024、axum、SQLite、现有 PluginService、回环 SigninStubServer。

**依据**　静态审查 `92eab65f...bdd4327f`。[Site 专用入口](../../../crates/api/src/http/sites/plugin_actions.rs#L322-L339)、[凭据和维护回执](../../../crates/store/src/site_maintenance_receipts/types.rs#L66-L106)、[插件生命周期](../../adr/0013-wasm-plugin-runtime.md)。

## 共同约束

遵守 [AGENTS.md](../../../AGENTS.md)。只使用本地测试站点。不得跨网络持锁，持久化关联只保存标识和必要版本，不保存凭据明文。保留 If-Match、原请求幂等摘要、授权和窗口去重。测试父文件已有 797 行，只增加模块声明。

## 复核重点

1. 原始 ID 与 UI 句柄提交后更换凭据或 URL，旧命令不能操作新账号，见任务 1。
2. 相同幂等键重放仍能定位原操作，见任务 1。
3. 同一时间窗口中前一次验证成功、后一次中断，不可串用回执，见任务 2。
4. 停用期间实际已成功的命令可以结算，恢复时不能重复签到，见任务 2。
5. HDArea 显式回传与省略原生 Provider 均成功，错误 ID 和其他动作仍拒绝，见任务 3。

## 任务 1　P1 插件命令排队期间换账号会改变实际操作对象

[通用命令](../../../crates/api/src/plugins/admin_command_handles.rs#L165-L189)仅把句柄换为 ID，原始 site_id 也可直传。[序列化前](../../../crates/api/src/plugins/admin_ops.rs#L538-L559)未冻结站点，执行时[可选字段检查](../../../crates/api/src/site_maintenance/effect_step.rs#L225-L247)允许两项缺失。若插件按 Site 获授权且仍启用，替换同一 ID 的凭据后命令可能改用新账号。

- [ ] 在 `crates/api/tests/plugin_core_integration_remediation.rs` 注册 `#[path = "plugin_core_integration_remediation/round31.rs"] mod round31;`。在新文件内复用 [cm.checkin 请求](../../../crates/api/tests/plugin_core_integration_remediation.rs#L454-L475)，把提交和 poll_op 分开。写 `round31_site_changed`，分别用原始 ID、句柄提交 check-in，在 202 后更换账号或 URL，随后运行命令。断言 `assert_eq!(op["state"], "rejected")`、`assert_eq!(op["phase"], "site-changed")`，新账号无维护回执。另测未修改、伪旧版本和相同幂等键。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 round31_site_changed -- --test-threads=4`，预期当前仍用变更后的站点执行。
- [ ] 在 `crates/api/src/plugins/admin_ops.rs` 的 accept_admin_command_in_store 中，在目标解析后、序列化前调用 `bind_site_observation(store: &store::Store, kind: &str, payload: &mut serde_json::Value) -> Result<(), PluginServiceError>`，实现在 `crates/api/src/plugins/admin_command_handles.rs`。统一处理 site.maintenance、site.check-in、site.verify-session，核对既有条件再写入 expected_site_revision 和 expected_credential_epoch。不得覆盖不符的旧条件，保留原请求的幂等摘要。
- [ ] 在 `crates/api/src/site_maintenance/effect_step.rs` 对这些命令验证两项条件齐全且匹配。检查其他命令生产者同步绑定，特别是内部插件发出的请求。重跑上述命令和既有 hdarea_api_key_check_in 用例。提交 `fix(sites): bind maintenance commands to the submitted account`。

## 任务 2　P1 按时间窗口对账会把另一条命令的结果记到当前操作

[匹配算法](../../../crates/api/src/plugins/reconcile.rs#L482-L559)只检查 Site、动作和时间。例子是早上一次 verify-session 已完成，下午第二次命令进入 running 后、领取新回执前进程中断。窗口内旧成功会使本次操作也被判成功。[重复验证还可以复用并改写同一回执行](../../../crates/store/src/site_maintenance_receipts/mod.rs#L176-L208)，仅记录 receipt_id 仍无法区分两次尝试。

- [ ] 在同一测试文件写 `round31_site_receipt_identity`。先生成同窗历史成功回执，再分别在本次领取前、领取后和回执已完成但命令未提交时模拟中断。重开 ApiState 并走生产 reconcile_operation。无关联时断言 `assert_ne!(recovered["state"], "succeeded")`，有本次完成关联时断言 `assert_eq!(recovered["state"], "succeeded")`，且结果中的 receipt_id 与该次一致。覆盖旧 attempt、同回执后续重用、正常签到去重与停用。
- [ ] 用任务 1 命令过滤 `round31_site_receipt_identity`，预期领取前中断仍被判成功。
- [ ] 在 `crates/store/src/schema/v1/app.sql` 增加操作回执关联，以 operation_id、attempt 为键，存命令代次、receipt_id、领取时 revision、Provider 身份与代次、credential_epoch、是否明确去重和终态结果。`crates/store/src/site_maintenance_receipts/types.rs` 定义 `MaintenanceCommandOrigin { operation_id: uuid::Uuid, attempt: i64, generation: Option<i64> }`。在 `crates/store/src/site_maintenance_receipts/mod.rs` 的领取事务只对 Claimed 和已核实的 AlreadyCompleted 关联。完成事务按领取版本冻结本次结果。
- [ ] 由 `crates/api/src/site_maintenance/effect_step.rs`、`crates/api/src/site_maintenance.rs` 传入原始命令上下文，定时任务无此来源。修改 `crates/api/src/plugins/reconcile.rs` 的 reconcile_site_maintenance_command，按操作关联读取。`crates/store/src/plugins/reconciliation.rs` 在同一事务复查操作 revision、代次、attempt 和结果，原子写回状态及回执。无证据不得推断成功，数据库读取失败保留待对账并记录错误，保留现有停用时未确认结果的收敛规则。
- [ ] 重跑任务 1 和 2，确认同窗去重不增加实际签到次数，已完成的回执可解除停用等待。提交 `fix(sites): reconcile each operation from its own receipt attempt`。

## 任务 3　P2 状态接口返回的 HDArea 原生 Provider 无法回传

[GET 状态](../../../crates/api/src/http/sites/plugin_actions.rs#L124-L134)返回 native.api 和 hdarea。[提交](../../../crates/api/src/http/sites/plugin_actions.rs#L291-L310)及[执行](../../../crates/api/src/site_maintenance.rs#L402-L415)只在省略 provider_id 时走原生路径。显式 hdarea 落入[普通注册表查询](../../../crates/api/src/site_maintenance.rs#L96-L105)，返回 400。

- [ ] 新增 `round31_site_native_roundtrip`，复用[现有回环场景](../../../crates/api/tests/plugin_core_integration_remediation.rs#L725-L777)。GET plugin-status 后将 `maintenance_provider.provider_id` 原值填入 POST plugin-actions，动作 check-in。断言 `assert_eq!(status, StatusCode::ACCEPTED)`、`assert_eq!(op["state"], "succeeded")`。省略 provider_id 复投应去重，其他 ID、无 API key、verify-session 均不能误用原生签到。
- [ ] 用任务 1 命令过滤 `round31_site_native_roundtrip`，预期显式提交返回 site.maintenance_unsupported。
- [ ] 在 `crates/api/src/check_in.rs` 增加 `select_native_check_in(profile: &indexer::Profile, site: &domain::Site, requested: Option<&str>) -> bool`，要求 uses_api_check_in 且 requested 为空选项或等于当前 profile_id。在 `crates/api/src/http/sites/plugin_actions.rs` 及 `crates/api/src/site_maintenance.rs` 中仅对 CheckIn 复用该选择。显式第三方 Provider 继续走原有授权和注册表。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 plugin_core_integration_remediation -- --test-threads=4` 和 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test review_remediation_site_actions -- --test-threads=4`。提交 `fix(sites): honor the advertised native check-in provider`。
