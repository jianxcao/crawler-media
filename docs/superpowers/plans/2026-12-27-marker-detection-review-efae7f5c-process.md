# 进程插件运行时与升级确认 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 确保管理员能准确预见数据清理与重新授信的影响，确保每次进程启动都使用有效的健康判断和最新 Library 根。

**Architecture:** 由后端预检返回已验证目标包的事实，前端展示这些事实并在切换后核对按包信任。主管在每次启动时重新取得授权快照，以协议定义的健康响应推进状态。

**Tech Stack:** Rust 2024、进程插件 SDK、SQLite、React、TypeScript、Node 测试。

**Spec:** [AGENTS.md](../../../AGENTS.md)、[docs/adr/0014-process-plugin-runtime.md](../../../docs/adr/0014-process-plugin-runtime.md)、[docs/plugins/process-plugins.md](../../../docs/plugins/process-plugins.md)。

## Global Constraints

- 审查范围为 `origin/main@92eab65f...feat/marker-detection@efae7f5c`。以下均为待实施步骤，当前只交付方案，不改产品代码、不提交。
- 从仓库根目录执行命令。先用公开接口重现，再做最小修复，最后复跑新用例与原有对照。每条过滤命令必须命中目标用例，0 项不算通过。
- SQLite 是唯一事实来源。读走读池，每库一个 writer，写事务内复核准入。禁止嵌套 writer 或持锁跨 `.await`、网络或文件 IO。跨库操作必须可恢复。
- 不加兼容层或迁移垫片。生产 Rust 文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。普通构建和测试一律用仓库包装器，最多并发两组，临时文件放在 `/tmp`。
- 插件不使用密钥。保留管理员二次验证、包与资产 SHA-256 校验、按包授权、独立进程执行信任和前端信任。先停进程并确认已回收，再清理私有目录。

---

## Review Focus

[审查总览](2026-12-27-marker-detection-review-efae7f5c-index.md) · [复现补丁和运行记录](2026-12-27-marker-detection-review-efae7f5c-reproductions.md)

| 编号 | 优先级 | 场景 | 后果 |
|---|---|---|---|
| N1 | P1 | 升级选择全量 reset，KV 和 Blob 均为零 | 预览遗漏整个进程插件数据目录被删除的事实 |
| N2 | P2 | 从已启用的旧版升级到新进程包 | 确认页缺目标运行信息，升级成功后自动启用又报失败 |
| N3 | P2 | 健康接口一直返回 HTTP 200 和 starting，或就绪后持续 degraded | 进程不受启动期限或连续失败阈值限制 |
| N4 | P2 | Library 变更后子进程崩溃，主管自动重启 | 新进程仍取得旧的 Library 根，启动期间还可能长占读池 |

后端测试扩展 `crates/api/tests/process_plugin_supervisor.rs` 时，该文件已有 2979 行。只添加 `#[path = "process_plugin_supervisor/review_efae.rs"] mod review_efae;`，具体测试放入 `crates/api/tests/process_plugin_supervisor/review_efae.rs` 并 `use super::*;`。代理测试使用 `crates/api/tests/process_plugin_proxy/review_efae.rs`，父文件仅登记一次。两套均在 `api_suite_4` 中。前端用已有的 `web/test/plugin-ui-round32-grants.test.tsx`。

### Task N1 · P1 · 升级前明确提示私有目录会被完整删除

**证据**　[预检](../../../crates/api/src/plugins/upgrade_ops.rs#L459) 在全量 reset 且旧包或目标包任一为 process 时设置 `removes_private_data=true`。[执行分支](../../../crates/api/src/plugins/upgrade_switch_exec.rs#L248) 将删除目录列入切换操作，[清理函数](../../../crates/api/src/plugins/upgrade_switch_exec.rs#L174) 实际删除整个目录。后端 [StateResetPreviewView](../../../crates/api/src/plugins/types.rs#L451) 已有该字段，[Web 类型](../../../web/lib/api/plugins.ts#L389) 却遗漏，[确认页](../../../web/components/plugins/PluginGrantReview.tsx#L119) 只展示 KV/Blob 数。使用同一预检数据分别传入 true 与 false 渲染组件，两次都显示“将重置插件私有状态，清空 KV 0 项 / Blob 0 项”。独立数据库、登录状态和待处理队列均可能在目录中，计数不覆盖它们。

**Files**　改 `web/lib/api/plugins.ts` 和 `web/components/plugins/PluginGrantReview.tsx`。测试用 `web/test/plugin-ui-round32-grants.test.tsx:74` 的 `upgradePreparation`。保持后端清理条件不变。

- [ ] 添加两组组件用例。把 `removes_private_data` 放在单独的 preview 对象中，让运行期断言先暴露文案问题。复用本文件的渲染环境和清理逻辑。

```tsx
for (const removes of [true, false]) {
  test("review efae private directory removal " + removes, () => {
    const preview = { kv_entries: 0, blob_entries: 0, kv_bytes: 0, blob_bytes: 0,
      state_revision: 1, removes_private_data: removes };
    const base = upgradePreparation();
    const prep = upgradePreparation({ state_policy: "reset",
      state_diff: { ...base.state_diff, reset_preview: preview },
      impact: { ...base.impact, resets_state: true } });
    try {
      render(<PluginGrantReview prep={prep} source="本地包" busy={false} error={null}
        onCancel={() => {}} onConfirm={() => {}} />);
      assert.equal(Boolean(screen.queryByText(/删除整个进程插件私有目录/)), removes);
      assert.ok(screen.getByText(/清空 KV 0 项/));
    } finally {
      cleanup();
    }
  });
}
```

- [ ] 运行下列命令。预期 true 分支缺少提示，false 不应误报。补测 preserve、非零计数、process 转 WASM 的全量 reset 和指定范围 reset。

```sh
python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test --test-concurrency=1 test/plugin-ui-round32-grants.test.tsx
```

- [ ] 在 Web 的 `StateResetPreviewView` 添加必填 `removes_private_data: boolean`，同步所有构造 preview 的测试。将以下内容置于状态迁移预览内、原计数段落之后，按后端标志决定，无需从权限或当前运行时推断。

```tsx
{upgrade.state_policy === "reset" && upgrade.state_diff.reset_preview?.removes_private_data && (
  <p role="alert" className="font-semibold text-[var(--danger)]">
    本次升级会删除整个进程插件私有目录。独立数据库、登录状态和待处理队列可能丢失，此操作无法撤销。
  </p>
)}
```

- [ ] 对 `state_policy === "reset"` 而预览缺失或删除标志类型不正确的响应，按组件已有的“重新预检”错误界面阻止确认。保持已知 false 的范围重置可用。复跑组件用例与 typecheck，后端原有 `upgrade_scoped_reset_does_not_wipe_process_private_dir` 仍通过。后续实施可独立提交 `fix(web): disclose process data removal in upgrade review`。

### Task N2 · P2 · 预检展示目标包信息，切换后按信任状态决定是否启动

**证据**　[安装预检](../../../crates/api/src/plugins/types.rs#L386)和[升级预检](../../../crates/api/src/plugins/types.rs#L480)都缺少目标运行类型与本机二进制摘要。[确认页](../../../web/components/plugins/PluginGrantReview.tsx#L158)用少数 capability 猜测是否提醒管理员，且以 `requires_drain` 判断会自动重新启用。[升级执行](../../../web/components/plugins/PluginUploadModal.tsx#L151)在切换已成功后直接 enable。[启用校验](../../../crates/api/src/plugins/process/lifecycle.rs#L302)要求新包、本机二进制及平台匹配，旧版授信不能让新包启动。[ADR-0014](../../../docs/adr/0014-process-plugin-runtime.md#L66) 要求确认页展示运行模式、二进制摘要、可写目录及公开路由权限。

**实测**　两个真实预检接口均返回成功，但 `result.runtime` 读取为 `Null`。升级预检中 `state_diff.reset_preview.removes_private_data` 正确为 true。Web 用例模拟升级成功、新版本未授信，随后收到启用接口 409，最终显示“插件启动失败”，没有告诉管理员需要重新授信。

**Files**　改 `crates/api/src/plugins/{types,install_ops,upgrade_ops}.rs`。新增 `crates/api/src/plugins/process/preview.rs` 并由 `process/mod.rs` 登记，共享从已校验 manifest 提取预检信息的逻辑。改 `web/lib/api/plugins.ts`、`web/components/plugins/{PluginGrantReview,PluginUploadModal}.tsx`、`web/lib/plugins/reload-notice.ts`。

- [ ] 在主管测试子模块分别添加 `review_efae_process_preview_install` 和 `review_efae_process_preview_upgrade`。复用 `build_process_fixture_package_version` 和 `env.upload_package`，分别校验安装和升级预检的 JSON 与实际包一致。通过上文前端文件第 155 行已有成功切换夹具，返回目标 runtime 为 process、`trust.trusted=false`。在假服务器记录最终生命周期，断言用户收到需授信提示，目标仍为 disabled。

```rust
assert_eq!(p["runtime"], "process");
assert_eq!(p["process_preview"]["platform"], current_host_platform().unwrap());
assert_eq!(p["process_preview"]["binary_sha256"], sha256_hex(&std::fs::read(fixture_binary_path()).unwrap()));
assert!(p["process_preview"]["public_routes"].as_array().unwrap().iter()
    .any(|r| r["path"] == "/play/*" && r["allow_external_redirect"] == true));
```

```ts
assert.equal(result.upgraded, true);
assert.match(result.enableWarning ?? "", /进程执行信任/);
assert.doesNotMatch(result.enableWarning ?? "", /启动失败/);
assert.equal(detail.enabled, false);
```

- [ ] 执行以下命令。预期缺少目标运行字段或仍尝试启动，原有 WASM 切换对照正常。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 review_efae_process_preview -- --test-threads=4
python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test --test-concurrency=1 test/plugin-ui-round32-grants.test.tsx
```

- [ ] 两个准备响应都加入 `runtime: plugin_package::PluginRuntime`、`process_preview: Option<ProcessPreview>`。使用 [host_binary_info](../../../crates/api/src/plugins/process/lifecycle.rs#L48) 选择当前平台二进制。`process.writable_dir_slots` 原样提供槽位名，遍历 `components[].endpoints`，仅取 `auth == "public"` 的方法、路径与外部重定向标志。WASM 返回 null。平台缺失时明确返回错误，不能显示其他平台摘要。将 `build_install_prep_view` 返回值改成 `Result<InstallationPreparationView, PluginServiceError>`，在 [调用处](../../../crates/api/src/plugins/install_ops.rs#L192) 传播错误。升级构造点为 [build_upgrade_prep_view](../../../crates/api/src/plugins/upgrade_ops.rs#L530)。在生成 consent 前完成提取，执行时仍按原包 hash 校验。

```ts
interface ProcessPreview {
  platform: string;
  binary_sha256: string;
  writable_dir_slots: string[];
  public_routes: { method: string; path: string; allow_external_redirect: boolean }[];
}
type PackageRuntimePreview = {
  runtime: "process" | "wasm";
  process_preview: ProcessPreview | null;
};
```

- [ ] 让两个 Web 预检类型继承 `PackageRuntimePreview`。确认页直接显示运行模式、平台、包摘要与二进制摘要、目录槽位和公开路由，并区分外部跳转权限。即使没有所列高风险 capability，也要展示进程执行信任。将进程升级提示改为“升级完成后将核对新版进程执行信任。未授信时插件保持停用，请到详情页确认后启动。”
- [ ] 保留原有 receipt 的 id、hash、版本、revision、generation 校验。在 `!fresh.enabled && prep.runtime === "process"` 分支内使用已有 `getProcessPluginStatus`，将下列判断作为启动前提。信任不匹配时不执行 enable、不自动授信，也不激活原任务。状态读取出错时提示“已升级，无法核对进程执行信任，请在详情页确认”。对已受信和 WASM 的包保留 `enableSnapshotAndTasks`，仅恢复原先启用的任务。

```ts
const native = prep.process_preview;
const { trust } = await getProcessPluginStatus(pluginId);
const mayStart = native !== null && trust?.trusted === true
  && trust.package_sha256 === prep.package_hash
  && trust.platform === native.platform
  && trust.binary_sha256 === native.binary_sha256;
if (!mayStart) {
  enableWarning = "插件保持停用，请到详情页核对新版摘要并授予进程执行信任。";
} else {
  await enableSnapshotAndTasks(fresh, upgradeTasks?.enabled);
}
```

- [ ] 给 `queueUpgradeReloadNotice` 和 `takeUpgradeReloadNotice` 增加枚举化原因 `"trust-required"`、`"trust-unavailable"`，刷新后仍能准确解释状态。不要在浏览器中保存密码、原始错误或 token。复跑上述测试，覆盖同包已授信、换包、平台不匹配、无公开权限的进程、原本停用、授权读失败、重载提示和原任务部分失败。后续实施可独立提交 `fix(plugins): preview native packages and gate restart on current trust`。

### Task N3 · P2 · 合法的非 ok 健康响应不受启动期限与失败阈值约束

**证据**　[check_health](../../../crates/api/src/plugins/process/uds_client.rs#L68)接受任意 2xx 加可解析的 JSON。[运行循环](../../../crates/api/src/plugins/process/supervisor/runner.rs#L339)进入 Ok 后先清零计数，仅 `status == "ok"` 时转为 Ready。启动期限和三次连续失败只在 Err 分支检查。于是持续返回 `{"status":"starting"}` 会一直停在 Starting，已就绪后返回 degraded 也不会触发恢复。`wait_ready` 的调用方超时不会回收进程。[协议](../../../docs/plugins/process-plugins.md#L294)要求 HTTP 200 且 ok。

**实测**　限定启动期 1 秒、最大尝试次数 1。4 秒后主管仍报告 `Starting`，仍有 PID，重启次数为 0。连续 degraded 的行为来自同一控制流的代码审查。

**Files**　改 `crates/api/src/plugins/process/uds_client.rs`、`crates/api/src/plugins/process/supervisor/runner.rs`。测试改 `sdk/process-fixture/src/main.rs` 和主管测试子模块。

- [ ] 给夹具 `health` 加仅在私有目录有 `review-starting` 文件时返回 `HealthStatus::Starting` 的分支。复用 [现有 spec](../../../crates/api/tests/process_plugin_supervisor.rs#L465)，设置启动期限 1 秒、`max_restart_attempts=1`，让父进程观测主管终态而非仅检查等待超时。

```rust
std::fs::create_dir_all(&spec.plugin_data_dir).unwrap();
std::fs::write(spec.plugin_data_dir.join("review-starting"), b"1").unwrap();
let sup = env.state.plugins().process_supervisor().clone();
sup.start_plugin(spec, true, true, Arc::new(|| Ok(()))).await.unwrap();
let _ = sup.wait_ready(PLUGIN_ID, Duration::from_secs(4)).await;
let status = sup.status(PLUGIN_ID);
sup.stop_all().await;
assert_eq!(status.state, ProcessPluginState::Degraded);
assert!(status.pid.is_none());
```

- [ ] 运行下列命令，预期状态仍为 Starting 且有 PID。再用夹具依次返回 ok、degraded、degraded、ok，检查短暂故障恢复后没有重启，随后三次 degraded 应触发回收和退避。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 review_efae_starting_must_time_out -- --test-threads=4
```

- [ ] 在 `check_health` 用以下协议判断。错误只记录可控状态，不打印完整响应。启动中遇到非 ok 仍按 100 ms 轮询，到期才终止。已 Ready 后仅真成功清零失败计数，沿用当前三次阈值。

```rust
if status != StatusCode::OK {
    return Err(ProcessError::Protocol(format!("health HTTP {}", status.as_u16())));
}
let snap: HealthSnapshot = serde_json::from_slice(&body)
    .map_err(|e| ProcessError::Protocol(format!("invalid health JSON: {e}")))?;
if snap.status != "ok" {
    return Err(ProcessError::Protocol("health status is not ok".into()));
}
Ok(snap)
```

- [ ] 在启动循环发起请求前、轮询返回后都检查 `start_deadline`，将整次请求超时限制在剩余期限内。保留停止、租约丢失和子进程退出优先级，回收后复用现有退避。将 [socket 身份记录](../../../crates/api/src/plugins/process/supervisor/runner.rs#L363) 与健康成功解耦，在确认本次子进程建立 UDS 后记录设备号和 inode。否则一直 Starting 的进程不再进入 Ok 分支，退出时 `remove_socket_if_owned` 会缺少清理依据。补测启动超时后本实例的 socket 已清理，其他实例新建的同路径 socket 不受影响。复跑上述用例，覆盖 202 加 ok、截止前恢复、截止后才返回 ok、停用中的 draining。后续实施可独立提交 `fix(api): enforce process health semantics and startup deadline`。

### Task N4 · P2 · 崩溃重启复用过期的授权根目录

**证据**　[初次构造](../../../crates/api/src/plugins/process/lifecycle.rs#L265)把 Library 根写到 spec。[变更通知](../../../crates/api/src/plugins/process/lifecycle.rs#L139)只推送一次，未修改后续启动参数。[重启前](../../../crates/api/src/plugins/process/lifecycle.rs#L370)只查 App 中的代际、包和信任，[spawn](../../../crates/api/src/plugins/process/supervisor/runner.rs#L203)仍使用原 spec，导致 [CM_LIBRARY_ROOTS_JSON](../../../crates/api/src/plugins/process/env.rs#L40) 回到旧值。另有同一启动路径的资源问题，[store_read 闭包](../../../crates/api/src/plugins/process/lifecycle.rs#L320)内调用 [canonicalize](../../../crates/api/src/plugins/process/lifecycle.rs#L198)，网络文件系统响应慢时会同时占用 Library 与 App 读租约。

**实测**　通过夹具调试接口使旧进程退出。新 PID 已进入 Ready，根列表仍包含已隐藏的 Old，缺少新加入的 New。读池受慢文件系统影响是静态检查发现的风险，本轮没有挂载真实 NAS 或测量其延迟。

**Files**　改 `crates/api/src/plugins/process/{lifecycle,supervisor,mod}.rs` 与 `crates/api/src/plugins/process/supervisor/runner.rs`。测试在代理子模块和主管子模块，不修改正式环境变量协议。

- [ ] 增加 `review_efae_roots_after_crash`。启用持有 Global `library:read` 的进程，使用 `GET /debug/roots` 确认初值包含 A、不含 B，随后新增 B、隐藏 A。通过 `POST /debug/exit` 模拟崩溃。等待新 PID 进入 Ready，再读取 `/debug/roots`。此端点返回启动环境，和 `/debug/events` 的增量更新分别验证。

```rust
let roots = after.as_array().unwrap();
assert!(roots.iter().any(|v| v["library_id"] == b), "{after}");
assert!(!roots.iter().any(|v| v["library_id"] == a), "{after}");
```

- [ ] 执行下列命令。预期初始 A 在重启后仍在，B 缺失。增加限定 Library 权限的对照，确保重启不能扩大所见目录。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 review_efae_roots_after_crash -- --test-threads=4
```

- [ ] 把启动预检改为返回本次启动的根目录 JSON。更新 `ProcessPreflight` 的唯一业务构造点、主管 `start_plugin` 的测试闭包和本方案 N3 的测试闭包，固定空根测试用 `Arc::new(|| Ok("[]".to_string()))`。每次预检通过 `Store::with_read_snapshot` 显式声明 `&[store::Db::Library, store::Db::App]`，按既有读取等待上限核对现有插件身份与信任，且仅从已授权、可接受工作的 Library 和已启用根生成 `build_libraries_json`。读取失败走现有预检错误路径，禁止回退到旧目录。

```rust
pub type ProcessPreflight = Arc<dyn Fn() -> Result<String, ProcessError> + Send + Sync>;
// run_preflight_step 的成功结果从 true 改为 Some(libraries_json)，退避为 None。
// spawn_child_with_pipes 增加 libraries_json: String 参数。
let mut spec = managed.spec.clone();
spec.libraries_json = libraries_json;
let command = build_command(&spec)?;
```

- [ ] 初始读取仅复制版本、配置、授权和数据目录等有所有权的数据。释放读租约后在阻塞工作线程解析目录、计算 socket 并准备二进制。启动前再次核对 generation、package、配置版本、所有者和授权。原 `build_process_spec` 不应再隐式读取 Store。在等待文件系统的测试闸门内发起并发读，确认 App 和 Library 的读池容量没有被该计算占用。
- [ ] 为启动期间变更增加补偿。在同一插件目录通知任务中串行取得最新根，变更时标记待同步，Ready 后重新读取并与本次启动值比较。发送成功且期间无新变化才清除标记，保留未就绪时的待同步状态。用 `/debug/events` 验证启动中再次改根时最终为最新集合。复跑新用例、`review_df_restart_digest`、原只读和撤销信任测试。后续实施可独立提交 `fix(api): refresh library roots on every supervised spawn`。

## 模块验收

- [ ] 所有新增测试与既有套件通过，检查从市场和本地上传发起的安装、升级及页面重载三条路径。

```sh
python3 scripts/with-build-lock.py pnpm --dir web typecheck
python3 scripts/with-build-lock.py pnpm --dir web test:plugins
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 process_plugin_supervisor:: -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 process_plugin_proxy:: -- --test-threads=4
```
