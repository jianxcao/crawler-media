# 进程插件升级、媒体库根同步和宿主接管 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让无本机二进制的包在准备阶段失败，让运行中的插件在根目录变更后得到最新授权范围，并保证 macOS 接管期间只有一个插件使用私有目录。

**Architecture:** 复用宿主已有的平台解析规则，在修改插件生命周期前验证目标包。在 Library 重配置成功后异步生成授权快照，复用已有的更新通知和启动补发机制。让独立的进程所有者在宿主异常退出时负责回收插件。

**Tech Stack:** Rust 2024、SQLite、Tokio、进程插件 SDK、React、TypeScript。

**Spec:** [审查总览](2026-12-27-marker-detection-review-048a49e3-index.md)、[仓库约束](../../../AGENTS.md)、[ADR-0008](../../../docs/adr/0008-sqlite-system-of-record.md)、[ADR-0012](../../../docs/adr/0012-library-removal.md)、[进程插件 ADR](../../../docs/adr/0014-process-plugin-runtime.md)、[插件协议](../../../docs/plugins/process-plugins.md)。

## Global Constraints

- 基于 `origin/main@92eab65f...feat/marker-detection@048a49e3`。本次仅提供方案。勾选框和提交说明供后续实施，当前未改产品代码或提交。
- 先按[附录](2026-12-27-marker-detection-review-048a49e3-reproductions.md)在隔离副本应用测试，再从副本根目录运行各任务的命令。每个筛选必须命中列出的测试。通过后按[总览](2026-12-27-marker-detection-review-048a49e3-index.md)做最终验收。
- 每库一个 writer，读使用读池，取得实际 writer 后复核准入。禁止嵌套 writer。任何锁不得跨 `.await`、网络或文件 IO。跨库更新必须可恢复。
- 不加兼容层和迁移垫片。生产 Rust 文件上限 800 行，函数上限 120 行，测试文件上限 3000 行。保持现有的远程读取并发 1、间隔 500ms 和媒体信息 worker 默认 1。

## Review Focus

1. N1 缺少本机目标的本地安装包不能取得有效预检令牌。
2. N1 旧版正在运行时，错误平台的升级请求必须保持 PID、版本、授权和私有数据。正常 WASM 可以缺少进程预览。
3. N3 原宿主跳过析构直接退出后，旧进程必须先停止写入，新实例才能接管私有目录。
4. N2 纯根变更、改名、恢复中的重配置完成后均能看到当前目录，不依赖重启。
5. N2 变更发生在 Starting 时应在 Ready 后补发，未授权库不能出现在内容里。

---

## 文件分工

- `crates/api/src/plugins/process/preview.rs` 负责构建预览，`process/lifecycle.rs` 持有宿主二进制选择与根快照实现。安装、升级、回滚在开始改变状态前都必须经过同一判断。
- `crates/api/src/storage_operations/driver.rs` 负责异步操作终态与通知的先后关系。`http/library_config.rs` 保留同步提交路径。
- [supervisor/runner.rs](../../../crates/api/src/plugins/process/supervisor/runner.rs#L196) 和 [directory_lease.rs](../../../crates/api/src/plugins/process/directory_lease.rs#L26) 负责进程启动及私有目录所有权。
- 测试使用 `crates/api/tests/process_plugin_supervisor/review_efae.rs`、`crates/api/tests/process_plugin_proxy/review_efae.rs` 和 `web/test/plugin-ui-review-efae.test.tsx`。父测试已登记。保留 SHA-256、管理员鉴权和按包授信，禁止增加签名和密钥。

### N1 · P1 · 无本机二进制的升级包在停掉旧版后才被拒绝

[构建预览](../../../crates/api/src/plugins/process/preview.rs#L25) 在 WASM 和缺本机二进制时均返回 None。[本地安装](../../../crates/api/src/plugins/install_ops.rs#L570) 和 [升级准备](../../../crates/api/src/plugins/upgrade_ops.rs#L585) 照常生成预检结果。[前端](../../../web/components/plugins/PluginGrantReview.tsx#L165) 没有将缺失的进程预览计入禁用条件。执行升级先 [进入停机流程](../../../crates/api/src/plugins/upgrade_switch.rs#L106) 并 [停止旧进程](../../../crates/api/src/plugins/upgrade_switch.rs#L515)，之后 [校验组件](../../../crates/api/src/plugins/upgrade_switch_exec.rs#L86) 才发现 [本机不可执行](../../../crates/api/src/plugins/component_cache.rs#L345)。

**接口**　将 `build_process_preview(manifest: &PluginManifest) -> Result<Option<ProcessPreviewView>, PluginServiceError>` 作为统一的预检入口。仅 WASM 返回 `Ok(None)`。进程包使用 [host_binary_info](../../../crates/api/src/plugins/process/lifecycle.rs#L48) 选出平台、包内路径和摘要，错误沿用 `plugin.platform_unsupported`。

- [ ] **1. 先加测试。** 附录 `review048a_foreign_install`、`review048a_foreign_upgrade` 用仅声明其他支持平台的包测试两个预检入口。`review048a_foreign_live` 在旧版 Ready 时实际执行升级并核对 PID。给后者增加当前包哈希、revision、授权与私有目录哨兵文件不变的断言。另在 Web 同名测试模块复用 `upgradePreparation`、`render` 和 `cleanup`，分别测试进程包空预览和正常 WASM。

```rust
assert!(status.is_client_error());
assert_eq!(after, Some(before));
```

```tsx
const prep = upgradePreparation({ runtime: "process", process_preview: null });
render(<PluginGrantReview prep={prep} source="本地包" busy={false}
  error={null} onCancel={() => {}} onConfirm={() => {}} />);
assert.ok(screen.getByText(/当前平台的运行信息不完整/));
assert.equal((screen.getByRole("button", {name: "确认更新"}) as HTMLButtonElement).disabled, true);
```

- [ ] **2. 运行下列命令。** 当前两个准备接口均为 202，`process_preview=null`。实际升级返回 `400 plugin.invalid_component`，旧版 Disabled，PID 消失。Web 新断言供实施时加入，尚未运行。

```sh
python3 scripts/with-build-lock.py cargo nextest run --build-jobs 4 --test-threads 4 -p api --test api_suite_4 --no-fail-fast --show-progress=none --status-level=pass --final-status-level=fail -E 'test(review048a_foreign_) | test(review_efae_process_preview_)'
```

```sh
python3 scripts/with-build-lock.py pnpm --dir web test
```

- [ ] **3. 提前选择可运行目标。** 在 `install_ops.rs::validate_and_compile_install` 和 `upgrade_ops.rs::compile_upgrade_source` 验证清单和包内容后、创建操作结果或同意令牌前执行上述预检。把已验证的预览传给两个视图构建器，避免重新走有损的 Option 分支。对平台不支持返回明确冲突和当前平台名。测试同时断言错误码和没有返回令牌。
- [ ] **4. 在实际切换时再次验证。** 在 `upgrade_switch.rs::run_package_switch` 验证幂等重放、令牌和授权后、调用 `pre_drain_for_switch` 前固定 `consent.package_hash`。按上传或历史版本来源读取已校验归档，核对摘要、插件 ID、版本、清单与本机二进制。复用已有暂存保护和校验逻辑，避免持锁读取文件。失败时不进入 Draining，不消费重置授权，不清空数据。保留安装后对实际落盘二进制的完整性检查。增加直接调用切换入口的回滚测试，检查同一不变量。
- [ ] **5. 在 `web/components/plugins/PluginGrantReview.tsx` 补充确认条件。** 当 `prep.runtime === "process"` 且预览缺失、平台为空或摘要并非 64 位十六进制时，显示“当前平台的运行信息不完整，请重新预检”，沿用重置预览的阻止提交和返回入口。WASM 保留原逻辑。不要自动给升级包授信。
- [ ] **6. 复跑步骤 2。** 错误包均在停机前被拒绝，旧版原 PID 可继续响应。正常平台的安装、升级、回滚和 WASM 预览保持通过。后续提交建议为 `fix(plugins): validate process target before preparing or draining`。

### N2 · P2 · 异步更换媒体库根后，运行中的插件保留旧快照

[PATCH 请求](../../../crates/api/src/http/library_config.rs#L275) 只在同步完成时通知插件。修改 `root_paths` 会创建异步操作。[驱动到达终态](../../../crates/api/src/storage_operations/driver.rs#L81) 后的 [资源释放](../../../crates/api/src/storage_operations/driver.rs#L239) 仅触发内部重新分配工作。此时插件进程仍存活，启动时刷新根的逻辑不会运行。影响是插件得到的根列表过期，未发现据此绕过宿主授权检查。

**接口**　新增 `async fn notify_completed_roots(state: &ApiState, operation_id: &str, library_id: &str)`。限定持久操作属于该库、`kind == "roots"` 且 `state == "succeeded"`。复用 [notify_process_plugins_libraries_updated](../../../crates/api/src/plugins/process/lifecycle.rs#L140)。

- [ ] **1. 先加测试。** `review048a_update_roots` 以 `library:read` 授权启动真实夹具，提交 PATCH，等到操作成功并确认 Store 已有新路径，再检查同一 PID 收到事件。失败时额外 PATCH 名称作为对照。再覆盖操作恢复成功、失败、未授权库以及启动期间变更。

```rust
assert_eq!(after, Some(before));
assert!(root_update, "only rename notified the running process");
```

- [ ] **2. 运行以下命令。** 当前仅改名时收到了包含新路径的通知，纯改根用例失败。同步改名和异步迁移原有对照应通过。

```sh
python3 scripts/with-build-lock.py cargo nextest run --build-jobs 4 --test-threads 4 -p api --test api_suite_4 --no-fail-fast --show-progress=none --status-level=pass --final-status-level=fail -E 'test(review048a_update_roots) | test(review_efae_roots_after_crash)'
```

```sh
python3 scripts/with-build-lock.py cargo nextest run --build-jobs 4 --test-threads 4 -p api --test api_suite_3 -E 'test(patch_with_roots_is_accepted_and_migrates_files) | test(patch_without_roots_stays_synchronous)'
```

- [ ] **3. 以持久终态为准。** 修改 `storage_operations/driver.rs::spawn_claimed_driver`。在 `finalize` 完成并释放 driver 和 Library 占用后，走有界读池读取操作视图。`drive` 在停止时也会返回 Ok，因此不能仅按返回值通知。失败、消失、未完成和其他类型的操作均不发布根变更。重启恢复共用这一入口。
- [ ] **4. 按当前权限重建。** 快照内只取数据库字段，释放读租约后再推送。每个插件独立筛选授权范围，快照不得来自 PATCH 原始输入。Starting 和 Backoff 复用 `mark_roots_dirty`。短暂读忙或推送失败时保留待补发标志，交由 [既有循环](../../../crates/api/src/plugins/process/action_consumer.rs#L746) 重试。补发读取最新列表，不重放旧路径。测试按事件内容判断，允许幂等重发。
- [ ] **5. 复跑步骤 2 与额外场景。** 插件在不重启、不改名的情况下收到新路径，旧路径和未授权 Library 均不存在。后续提交建议为 `fix(plugins): publish scoped roots after reconfiguration succeeds`。

### N3 · P1 · macOS 宿主退出后，旧插件和接管进程可以同时写私有目录

[目录租约](../../../crates/api/src/plugins/process/directory_lease.rs#L41) 只在原宿主的 [监督循环](../../../crates/api/src/plugins/process/supervisor/runner.rs#L243) 中持有。[创建子进程](../../../crates/api/src/plugins/process/supervisor/runner.rs#L71) 依赖正常析构终止子进程，并且只有 Linux 设置父进程死亡信号。macOS 宿主直接退出时没有执行 Drop，目录租约已释放，旧进程却仍能继续写。下一宿主可再次启动同 ID 的插件。[启动时](../../../crates/api/src/plugins/process/supervisor/runner.rs#L258) 还会尝试清理同名 socket。测试证明了两个不同进程在同一私有目录重叠写入，没有假定数据库已经损坏。

**接口**　在 `crates/api/src/plugins/process/supervisor` 下新增 `child_owner.rs`。给现有 `DirectoryLease` 增加 `try_clone_for_owner(&self) -> Result<std::fs::File, ProcessError>`。为 macOS 增加独立的小型守护进程，从专用描述符接收生命周期通知，负责启动并回收真实插件。新入口由 `crates/api/src/main.rs` 在启动 API 服务前分派，禁止通过普通 HTTP 请求触发。

- [ ] **1. 先加测试。** 附录的 `review048a_host_exit` 在独立测试子进程启动第一份限时夹具，子进程用 `std::process::exit` 模拟跳过析构的退出。第二个监督器使用同一临时根和 ID，再由旧夹具在观察到新夹具写入后写一份证据。两个夹具都有自动退出边界，不接触实际服务或用户目录。

```rust
assert_ne!(first, second);
assert!(late.is_none(), "first process wrote after takeover");
```

- [ ] **2. 在 macOS 运行。** 当前 `late` 等于第一份夹具的 PID，期望为空。另测正常 stop、所有权撤销和重复 stop，确保不会重复启动或遗留子进程。

```sh
python3 scripts/with-build-lock.py cargo nextest run --build-jobs 4 --test-threads 4 -p api --test api_suite_4 --no-fail-fast --show-progress=none --status-level=pass --final-status-level=fail -E 'test(review048a_host_exit) | test(review_f462_concurrent_stop_waits_for_socket_close) | test(review_f462_lease_loss_stops_ready_plugin) | test(cancelled_stop_waiter_does_not_strand_reaper)'
```

- [ ] **3. 让目录独占期覆盖插件实际存活期。** 原宿主获得现有操作系统目录租约后，向守护进程传递同一已加锁文件的描述符副本和只读控制管道。守护进程确认接管前禁止启动插件。仅允许显式指定的描述符跨 exec，插件不持有控制管道写端。守护进程保持独占直到真实插件退出并被回收。不得以删除锁文件、固定等待秒数或仅比较数值 PID 来判断旧实例已死。
- [ ] **4. 收敛异常和正常停止。** 原宿主退出令控制管道出现 EOF。守护进程先向自己持有的子进程请求优雅停止，超过已有配置的宽限后终止并 wait，再释放租约。正常 stop 走同一回收路径。不得持有数据库读租约或互斥锁等待进程。新宿主在未取得目录所有权前不得删除旧 socket、重置私有数据或启动第二份插件。继续保留 Linux 已有的启动保护。为守护进程自身异常、启动失败和手工重启增加测试，要求不确定旧进程是否还存活时拒绝第二个写入者。
- [ ] **5. 复跑步骤 2。** 旧进程未退出时新实例不能写，正常接管后只能有一个进程使用该目录。后续提交建议为 `fix(plugins): retain exclusive directory ownership across host exit`。
