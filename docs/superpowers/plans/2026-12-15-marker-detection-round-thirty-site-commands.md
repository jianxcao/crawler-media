# 第 30 轮 · Site 维护命令的接收与对账修复方案

> **For agentic workers** — 使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans` 逐项实施，以 `- [ ]` 跟踪进度。

**目标**　排队时变更 Site 不会让原命令改用新账号，已取得确切成功回执的命令不会阻塞 Plugin 禁用。

**架构**　接收命令时由宿主冻结 Site 观察值。维护回执与触发它的操作在 app.db 同一事务建立关联，启动和日常对账按关联验证结果，全程不重发签到。

**技术栈**　Rust 2024、axum、Tokio、SQLite、现有 Site 维护 Provider。

**依据**　静态审查 `92eab65f...4ba06fcc`。[插件生命周期](../../adr/0013-wasm-plugin-runtime.md)、[命令接口](../../plugins/ui-and-api.md#L243-L252)、[凭据作用域](../../plugins/authoring.md#L20)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。只使用本地 Provider。不得跨网络持锁，保留命令主体、授权、版本及幂等键验证。不通过同一日期或 Site ID 猜测命令结果，证据不足保留 Unknown。测试在 `crates/api/tests/plugin_core_integration_remediation/checkin_admission.rs` 中复用 stub_site、run_queued_checkin 和 receipt_history。

## 复核重点

1. 执行期间停用插件，回执确定完成后应能排空，见任务 1。
2. 完成维护与提交命令结果之间重启，不得重复签到，见任务 1。
3. 不明结果或另一条命令的回执不能结算原命令，见任务 1。
4. 原生 Admin 排队后编辑 URL 或替换账号，命令拒绝，见任务 2。
5. 站点未变化的正常调用、UI 句柄和幂等重放继续可用，见任务 2。

## 任务 1　P1 已完成的签到仍能永久阻塞停用

[关闭授权](../../../crates/store/src/plugins/operations.rs#L40-L47)将 running 改为 Unknown 并撤销 claim。若此时 Provider 已收到请求，仍可能[成功保存回执](../../../crates/api/src/site_maintenance.rs#L586-L616)。迟到的命令结果无法用旧 claim 提交。[生产对账](../../../crates/api/src/plugins/reconcile.rs#L510-L535)缺少站点分支，[生命周期](../../../crates/store/src/plugins/lifecycle.rs#L260-L270)会一直等未决命令。

- [ ] 写 `round30_checkin_drain`。通过 `POST /api/v1/sites/{id}/plugin-actions` 提交签到，阻塞已进入的 Provider，发起 builtin.checkin 禁用，确认旧 claim 已失效，再释放成功响应。分为直接对账及回执提交后重建 ApiState 两组，使用生产适配器驱动 `recover_startup`、`reconcile_pending` 和 Jobs。验证如下。

```rust
assert_eq!(receipt["state"], "completed");
assert_eq!(op["state"], "succeeded");
assert_eq!(op["result"]["receipt_id"], receipt["receipt_id"]);
assert_eq!(plugin["lifecycle"], "disabled");
```

- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 round30_checkin_drain -- --test-threads=4`，预期回执完成、operation 仍为 unknown。
- [ ] 改 `crates/store/src/schema/v1/app.sql` 与 `crates/store/src/site_maintenance_receipts/types.rs`、`crates/store/src/site_maintenance_receipts/mod.rs`。新增操作与回执关联表，以 operation_id 和 attempt 为主键，保存原命令 generation、receipt_id、Site、action、credential_epoch 和是否复用了已完成回执。新增 `MaintenanceCommandOrigin { operation_id: uuid::Uuid, attempt: i64, generation: Option<i64> }`。仅在 Claimed 或 AlreadyCompleted 时于同一事务建立关联，不能把 InFlight、BlockedUnknown 记录为本次发起。
- [ ] 修改 `crates/api/src/site_maintenance/effect_step.rs` 与 `crates/api/src/site_maintenance.rs`，从 ctx 传递 `Option<MaintenanceCommandOrigin>`，普通定时检查没有命令来源。区分命令代次与维护 Provider 代次。完成前后保留原来的防重复和凭据检查。
- [ ] 在 `crates/store/src/plugins/reconciliation.rs` 新增 `reconcile_site_command(observed: &PluginPendingCommand) -> Result<Option<PluginOperation>, StoreError>`。原事务核对操作、版本、代次、尝试与关联回执。已完成时按既有成功格式保存结果及状态。没有唯一匹配、未完成或结果不明时返回 None，交由现有未决流程。接入 `crates/api/src/plugins/reconcile.rs` 的 reconcile_operation，不重新执行 Provider。
- [ ] 增加不同操作同窗口、旧 attempt、未知回执、重复恢复及已完成去重对照。重跑上面用例及 `api_suite_2 checkin_admission`，核对仅一次有效签到。提交 `fix(plugins): settle interrupted site commands from bound receipts`。

## 任务 2　P2 原始 site_id 入口未绑定排队时的站点

[命令解析](../../../crates/api/src/plugins/admin_command_handles.rs#L246-L281)只有解析 site_handle 才补齐版本和凭据代次。内置签到插件的原生管理员入口也接受 site_id。[执行阶段](../../../crates/api/src/site_maintenance/effect_step.rs#L230-L247)放过缺失字段，导致同 ID 的新账号接收原操作。

- [ ] 写 `round30_checkin_raw_site`。向 `POST /api/v1/plugins/builtin.checkin/commands` 提交 `{"kind":"site.maintenance","payload":{"site_id":id,"action":"check-in"}}`，带管理员授权、If-Match 和新幂等键，省略插件 UI 归因头。收到 202 后修改 URL 或以 ManualCredentialWrite::Replace 更新账号，再运行排队命令。断言 `assert_eq!(op["phase"], "site-changed")`、状态 rejected、新站点没有维护回执。
- [ ] 使用任务 1 命令过滤 `round30_checkin_raw_site`，当前会对变更后的站点继续执行。
- [ ] 改 `crates/api/src/plugins/admin_command_handles.rs` 和 `crates/api/src/plugins/admin_ops.rs`。统一 site.maintenance、site.check-in 和 site.verify-session。原始 ID 入口在命令序列化前调用 `Store::observe_site` 并绑定 `expected_site_revision`、`expected_credential_epoch`。客户端若提供旧前置条件应拒绝，不允许用新观察值覆盖后继续。句柄路径保留原始观察值。参考 [Site 专用入口](../../../crates/api/src/http/sites/plugin_actions.rs#L294-L302)。
- [ ] 在 `crates/api/src/site_maintenance/effect_step.rs` 对上述已绑定入口要求两项证明同时存在并匹配。核对其他生产者并同步绑定。补测站点未变化、UI 旧句柄、同幂等键重放和停用站点，运行完整 checkin_admission 模块。
- [ ] 提交 `fix(plugins): bind native site commands to the approved site observation`。
