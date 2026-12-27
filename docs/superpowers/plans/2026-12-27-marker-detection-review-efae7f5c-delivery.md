# 进程插件动作与事件投递 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 消除重复动作导致的死锁，确保停用、删库和启动等待期间的动作与事件遵守生命周期。

**Architecture:** 将动作去重、实例身份和业务准入分开处理。SSE、轮询及事件投递共享现有在途登记，SQLite 保留回执和投递状态，跨进程重放以持久结果为准。

**Tech Stack:** Rust 2024、Tokio、SQLite、Unix domain socket、进程插件 SDK。

**Spec:** [AGENTS.md](../../../AGENTS.md)、[docs/adr/0012-library-removal.md](../../../docs/adr/0012-library-removal.md)、[docs/adr/0014-process-plugin-runtime.md](../../../docs/adr/0014-process-plugin-runtime.md)、[docs/plugins/process-plugins.md](../../../docs/plugins/process-plugins.md)。

## Global Constraints

- 审查范围为 `origin/main@92eab65f...feat/marker-detection@efae7f5c`。以下均为待实施步骤，当前只交付方案，不改产品代码、不提交。
- 从仓库根目录执行命令。先用公开接口重现，再做最小修复，最后复跑新用例与原有对照。每条过滤命令必须命中目标用例，0 项不算通过。
- SQLite 是唯一事实来源。读走读池，每库一个 writer，写事务内复核准入。禁止嵌套 writer 或持锁跨 `.await`、网络或文件 IO。跨库操作必须可恢复。
- 不加兼容层或迁移垫片。生产 Rust 文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。普通构建和测试一律用仓库包装器，最多并发两组，临时文件放在 `/tmp`。
- 保留 SHA-256 校验、管理员鉴权、按包授权与 Site 凭据隔离。插件不使用密钥。测试只使用 SDK 的本地 process-fixture。

---

## Review Focus

[审查总览](2026-12-27-marker-detection-review-efae7f5c-index.md) · [复现补丁和运行记录](2026-12-27-marker-detection-review-efae7f5c-reproductions.md)

| 编号 | 优先级 | 可以观察到的后果 | 主要修改位置 |
|---|---|---|---|
| D1 | P1 | 同一动作经两条通道到达时，后续插件动作也卡住 | [action_consumer.rs](../../../crates/api/src/plugins/process/action_consumer.rs#L99) |
| D2 | P1 | 已拉取的旧批次在停用过程中仍能启动文件替换 | [action_consumer.rs](../../../crates/api/src/plugins/process/action_consumer.rs#L198)、[lifecycle_ops.rs](../../../crates/api/src/plugins/lifecycle_ops.rs#L514) |
| D3 | P1 | Library 已隐藏仍然收到入库完成事件 | [event_delivery.rs](../../../crates/api/src/plugins/process/event_delivery.rs#L30)、[events.rs](../../../crates/api/src/plugins/events.rs#L319) |
| D4 | P2 | 进程没有收到一次 POST，事件已进入死信 | [supervisor.rs](../../../crates/api/src/plugins/process/supervisor.rs#L451)、[events_delivery.rs](../../../crates/api/src/plugins/events_delivery.rs#L690) |

四项共用 `crates/api/tests/process_plugin_proxy.rs` 的 `ProxyEnv`。该文件已有 2872 行。在文件末尾登记 `#[path = "process_plugin_proxy/review_efae.rs"] mod review_efae;`，在 `crates/api/tests/process_plugin_proxy/review_efae.rs` 中 `use super::*;`。`api_suite_4` 已登记父模块。通过 `sdk/process-fixture/src/main.rs` 的私有测试目录控制 ACK，避免添加正式 API。各命令先在修复前运行，再用同一命令复验。

### Task D1 · P1 · 同一个动作同时进入 SSE 和轮询时发生自锁

**证据**　[SDK 入队后广播](../../../sdk/crawler-process-plugin-sdk/src/actions.rs#L162)，ACK 前动作仍可被查询。[轮询](../../../crates/api/src/plugins/process/action_consumer.rs#L227)和 [SSE](../../../crates/api/src/plugins/process/action_consumer.rs#L685) 都调用 `process_single_action`。`then_some(Self { key })` 会先构造参数，插入失败时立即析构它。此时集合的互斥锁仍在当前栈帧内，[Drop](../../../crates/api/src/plugins/process/action_consumer.rs#L106) 再次获取同一把锁。集合是进程全局的，其他插件也会等在这里。

**实测**　使用真实 SDK 测试进程等待 SSE 建连，首条 ACK 暂停时再轮询。SDK 已将同一条未确认动作返回给轮询，宿主在 2 秒内仍未返回。隔离副本只改为 `then(|| Self { key })`，同一集成测试通过，只有一条扫描操作。另用抽取的 guard 做对照，验证不同键及释放后的原键都可再次取得。

**Files**　改 `crates/api/src/plugins/process/action_consumer.rs:98–112`，测试使用上文的子模块与 SDK 夹具。

- [ ] 在夹具中给 `/actions/stream` 的响应建立一个已连接标记。在 `/actions/{action_id}/ack` 进入 SDK 前，若该动作对应的测试闸门存在，先写入已进入标记，异步等待释放。只挂住指定动作，不持有 SDK 队列锁。用每个测试独占的插件数据目录，进程退出时清理标记。
- [ ] 增加 `review_efae_duplicate_action`。用 `env.install_with_refresh_grant(true)` 和 `spawn_action_loop(env.state.clone())` 启动监听，等初始对账结束且 SSE 已连接。复用 [df_emit](../../../crates/api/tests/process_plugin_proxy.rs#L1667) 的入队请求，去掉它自带的 drain。向同一真实目录发送 `library_refresh`，ID 取 `review-hold`。在首次 ACK 阻塞时主动执行下列对账。确认首个动作只发布一条扫描且已有回执。复验时再加入另一个目录的第二个 ID，释放后检查两个回执均存在且待确认列表为空。

```rust
use api::plugins::process::action_consumer::drain_pending_actions;
let n = drain_pending_actions(&env.state, PLUGIN_ID).await.unwrap();
assert_eq!(n, 1); // 当前返回值统计读到的条数，重复项也计入
let s = env.state.store();
assert_eq!(s.scan_operations_for_library(&lib.id).unwrap().len(), 1);
assert!(s.get_action_receipt(PLUGIN_ID, "review-hold").unwrap().is_some());
```

- [ ] 将死锁场景封装成独立测试进程，父进程用有界等待并在超时后回收子进程及夹具。不要靠同一 Tokio 线程上的定时器中断同步互斥锁。运行下列命令，预期首次对账阻塞，父进程报告失败。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 review_efae_duplicate_action -- --test-threads=4
```

- [ ] 只有成功插入的调用才拥有删除资格。保留原有 Drop、回执重放和锁作用域。用以下代码替换 `try_acquire` 的最后一行。

```rust
if !guard.insert(key.clone()) {
    return None;
}
drop(guard);
Some(Self { key })
```

- [ ] 复跑上述命令及 `receipt_busy_and_ack_loss_replay_saved_outcome`。在首个 ACK 释放前再重复一次，确保跳过的请求没有移除首次登记。首次释放后重放同 ID 只补 ACK，不再创建扫描。后续实施可单独提交 `fix(api): avoid reentrant action guard drop`。

### Task D2 · P1 · 插件离开启用状态后旧批次仍能发起文件替换

**证据**　[读取整页](../../../crates/api/src/plugins/process/action_consumer.rs#L198)时只在开始检查一次 Ready。[逐项处理](../../../crates/api/src/plugins/process/action_consumer.rs#L250)只读回执和 grants，命中权限便可进入 [replace_with_strm](../../../crates/api/src/plugins/process/action_consumer.rs#L465)。停用会保留 grants。[排空](../../../crates/api/src/plugins/lifecycle_drain.rs#L74) 只等待已登记的调用，D1 的独立集合并不在其中。旧动作的 ACK 也只持有 [socket 路径](../../../crates/api/src/plugins/process/action_consumer/ack.rs#L38)，重启可能复用该路径。

**实测**　管理员发起停用，测试等到插件离开 `Enabled` 后才放行首项 ACK。旧页的下一项仍得到 `Applied`，11 字节的测试 MKV 已消失，同名 STRM 已创建，停用接口也报告成功。此用例没有断言 HTTP 响应与文件替换之间的先后顺序。

**Files**　在 `crates/api/src/plugins/process/action_consumer/admission.rs` 建立单项准入，在 `process/supervisor.rs` 和 `process/supervisor/runner.rs` 维护每次 spawn 的身份。在 `process/action_consumer.rs`、`process/action_consumer/ack.rs`、`process/action_consumer/refresh_targets.rs` 和 `crates/api/src/strm_transition.rs` 的实际写入边界使用它。复用 [in_flight.rs](../../../crates/api/src/plugins/in_flight.rs#L165)，不再建立第二套排空计数。

- [ ] 增加 `review_efae_disable_mid_page`。关闭自动监听，仅入队两项。第一项使用 D1 的 ACK 闸门，第二项按 [真实替换夹具](../../../crates/api/tests/process_plugin_proxy.rs#L520) 传入有效文件 ID、版本、大小与 `delete_local=true`。启动一次主动 drain，等第一项 ACK 到达后经管理员停用接口触发排空。等到状态离开 Enabled 后释放闸门，等待两任务结束。先确认第一项已写回执，再检查第二项。

```rust
assert!(local_file.is_file());
assert!(!local_file.with_extension("strm").exists());
assert!(env.state.store().get_action_receipt(PLUGIN_ID, "late-replace").unwrap().is_none());
assert_eq!(env.state.store().file_coverage_by_id(file_id).unwrap().unwrap().file.path, local_file);
```

- [ ] 用下列命令跑红。预期即使第一项 ACK 因停止而失败，原循环也会继续处理第二项。另测停用再启用及同包自动重启，检查旧连接的确认没有被新实例接受。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 review_efae_disable_mid_page -- --test-threads=4
```

- [ ] 在主管的内部状态里发布不可变的 Ready 快照。每次成功 spawn 都分配新的标识，退出或开始停用先使该标识失效。标识与进程状态在同一临界区内取得。SSE、轮询和分页游标都携带该快照，丢弃旧实例的响应。poll 串行化改用短临界区设置 busy 标记与 RAII 释放，避免当前 `poll_lock.lock().await` 跨越整轮网络操作。

```rust
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ReadyInstance {
    pub(crate) spawn_id: uuid::Uuid,
    pub(crate) generation: i64,
    pub(crate) package_hash: String,
    pub(crate) socket: std::path::PathBuf,
}
```

- [ ] 在每条动作读取回执与权限的同一个 App 快照中取插件记录，核对以下条件。用 `Invocation::new` 创建调用并以实际 generation 调用 `try_enter_owned`。注册后再核对当前实例、可写状态和 `inv.cancelled()`，覆盖读快照与停用间的竞争。持有的是登记凭证，互斥锁已释放。

```rust
let accepted = plugin.lifecycle == store::plugins::PluginLifecycle::Enabled
    && plugin.desired_enabled
    && plugin.generation == source.generation
    && plugin.package_hash == source.package_hash;
if !accepted { return; }
```

- [ ] 准入丢失时停止当前页，不更新旧游标，不写拒绝回执。将取消检查传到注册 STRM 意图、提交发布和各 Library 刷新入队前。已经持久化的意图交给现有恢复逻辑，已提交的结果照常落回执。对首次 ACK 和重放 ACK 都要在建立 UDS 连接后、写入前核验 spawn_id，连接一旦失效就不再按同一路径自动重连。下一次由当前实例自行重送待确认动作。
- [ ] 复跑失败用例和 `restart_with_active_sse_action_loop_finishes_fast_and_stays_ready`。确认停用不会等待常驻 SSE，正在执行的不可取消写入在排空完成前收尾。后续实施可单独提交 `fix(api): fence process actions by live generation and spawn`。

### Task D3 · P1 · 插件仍收到已隐藏 Library 的 transfer.completed

**证据**　[事件封装](../../../crates/api/src/plugins/process/event_delivery.rs#L89)只依据权限决定发送。[找不到根时](../../../crates/api/src/plugins/process/event_delivery.rs#L103)退出的是路径补充函数，外层仍然构造 Send。Global 授权不会随某个 Library 删除消失。进程分支没有带 Library 进入在途登记，因此 [删除流程](../../../crates/api/src/library_lifecycle/removal.rs#L41) 调用的取消逻辑也无法覆盖它。ADR-0014 第 8 点要求立即取消并阻止迟到结果发布。

**实测**　先把 A 置为删除中并确认 `library_accepts_work=false`。随后读取夹具的事件列表，A、B 均在其中。本例给了 Global `library:read`，隐藏中的 A 还包含原始 `local_path`。当根已移除，路径补充函数的提前返回仍无法阻止事件本身投递。

**Files**　改 `crates/api/src/plugins/process/event_delivery.rs`、`crates/api/src/plugins/events.rs`、`crates/api/src/plugins/events_delivery.rs`。使用 `Store::library_accepts_work(&str) -> Result<bool, StoreError>` 和现有任务取消登记。

- [ ] 增加 `review_efae_removal_before_dispatch`。沿用 [双库事件夹具](../../../crates/api/tests/process_plugin_proxy.rs#L937)，两个不同 Media、两个 Library、全局事件授权。发出 `removed-a` 与 `active-b`，在首次 drain 之前调用 `begin_library_removal`，从夹具 `GET /debug/events` 检查结果。

```rust
store.begin_library_removal(&lib_a_id).unwrap();
assert!(!store.library_accepts_work(&lib_a_id).unwrap());
for t in [1_700_000_000_100, 1_700_000_000_200] {
    let _ = api::drain_plugin_events_for_test(&env.state, t).await;
}
// events_arr 来自夹具 debug/events 的 JSON 数组
assert!(events_arr.iter().any(|v| v["event_id"] == "active-b"));
assert!(!events_arr.iter().any(|v| v["event_id"] == "removed-a"));
```

- [ ] 跑红。预期夹具仍收到 A 的事件。再增加已领用但尚未发出时由 HTTP 删除 A 的变体，以覆盖在途取消。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 review_efae_removal_before_dispatch -- --test-threads=4
```

- [ ] 在构造 Send 之前按事件的 Library 范围检查准入。`transfer.completed` 必须有可确定且与载荷一致的 Library。scope 解析复用 `events::extract_event_scope`。授权、根路径与可用状态从显式 Library、App 快照读取，错误不能降级成无根后继续发送。

```rust
if let Some(id) = library_id {
    let outcome = match store.library_accepts_work(id) {
        Ok(true) => None,
        Ok(false) => Some(ProcessEventOutcome::Rejected("library removed or removing".into())),
        Err(e) => Some(ProcessEventOutcome::Retry(e.to_string())),
    };
    if let Some(outcome) = outcome {
        return Some(PreparedProcessEvent::Immediate(outcome));
    }
}
```

- [ ] 让 Send 携带 generation、Library 和已序列化正文。派发前以 `inv.library_id = library_id.clone()`（使用 `extract_event_scope` 核实后的值） 登记确认过的范围，使用 `try_enter_owned` 直至结果结算。在连接前检查取消标志，在请求等待中监听 Library 取消信号并终止等待，返回后复查。已发出的请求无法撤回，迟到响应不得标为成功或唤醒后续动作。删除/隐藏按现有 Rejected 终态结算，临时读错误保留重试，使用原 claim_nonce 防止旧结果覆盖新领用。
- [ ] 复跑并增加对照，覆盖 B 正常、有效但无 `library:read` 的事件仍不含绝对路径、Library 读取暂忙后恢复，以及重启后删除状态依旧有效。后续实施可单独提交 `fix(api): cancel process event deliveries on library removal`。

### Task D4 · P2 · 等待进程就绪耗尽真实投递预算

**证据**　[每次领用](../../../crates/store/src/plugin_events/transitions.rs#L94)已增加 attempt_count。[push_event](../../../crates/api/src/plugins/process/supervisor.rs#L451) 在没有 Ready socket 时尚未发请求便返回 NotReady，[发送结果](../../../crates/api/src/plugins/process/event_delivery.rs#L167) 一律变成 Retry。[第五次失败](../../../crates/api/src/plugins/events_delivery.rs#L690)进入死信。启动期限能超过这五轮的调度间隔。进程进入 Ready 之后不会自动重放死信。

**实测**　新进程健康接口持续报告 Starting，在 15 秒启动期限内按约 1.05 秒间隔执行 6 轮调度。恢复 Ready 前后均为 `DeadLetter / 5`，夹具的接收列表为空。另在 Backoff 中单独推进调度时钟也得到相同结果。

**Files**　改 `crates/api/src/plugins/process/event_delivery.rs`、`crates/api/src/plugins/events_delivery.rs`、`crates/api/src/plugins/events.rs`、`crates/api/src/plugins/process/supervisor/runner.rs`、`crates/store/src/plugin_events/transitions.rs`。沿用 `ScheduleRetryInput`、`OutboxDeliveryRecord` 和现有 scope 检查。

- [ ] 增加 `review_efae_backoff_preserves_delivery_budget`。写入私有夹具的 `review-starting` 标记，经 `POST /debug/exit` 触发重启，等新 PID 报告 Starting 后写入 `waiting`。按经过的时间调度，确认进程仍未 Ready。移除标记，等待 Ready 后再推进一次。

```rust
use store::plugin_events::{OutboxDb, OutboxDeliveryStatus};
let started = std::time::Instant::now();
for _ in 0..6 {
    let now = t + started.elapsed().as_millis() as i64;
    let _ = api::drain_plugin_events_for_test(&env.state, now).await;
    tokio::time::sleep(Duration::from_millis(1050)).await;
}
let row = store.get_delivery_receipt(OutboxDb::Library, "waiting", PLUGIN_ID).unwrap().unwrap();
assert_eq!((row.status, row.attempt_count), (OutboxDeliveryStatus::Pending, 0));
std::fs::remove_file(&marker).unwrap();
sup.wait_ready(PLUGIN_ID, Duration::from_secs(10)).await.unwrap();
let _ = api::drain_plugin_events_for_test(&env.state, t + 30_000).await;
let row = store.get_delivery_receipt(OutboxDb::Library, "waiting", PLUGIN_ID).unwrap().unwrap();
assert_eq!((row.status, row.attempt_count), (OutboxDeliveryStatus::Delivered, 1));
```

- [ ] 执行下列命令。预期等待阶段已进入 DeadLetter。同时覆盖短暂 Backoff 与恢复时的重投递。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 review_efae_backoff_preserves_delivery_budget -- --test-threads=4
```

- [ ] 增加 `ProcessEventOutcome::WaitingForReady`。仅在当前插件仍启用、处于 Starting 或 Backoff，且本次明确未发出请求时返回该分支。已停止、已停用、永久 Degraded 和真实连接失败分开处理。禁止以异常字符串匹配来决定是否退回次数。
- [ ] 增加 `Store::defer_unattempted_delivery(&self, db: OutboxDb, input: &ScheduleRetryInput) -> Result<OutboxDeliveryRecord, StoreError>`。复用 [schedule_retry](../../../crates/store/src/plugin_events/transitions.rs#L172) 的参数检查、冲突映射和事务，内部增加受限分支。未发送时在同一条更新中返还本次领用产生的 1 次，不能覆盖其他 worker 的结果。

```sql
UPDATE plugin_event_deliveries
SET status='pending', attempt_count=attempt_count-1,
    next_attempt_at=?4, claimed_at=NULL, lease_until=NULL, claim_nonce=NULL,
    last_error=?5, revision=revision+1, updated_at=?6
WHERE event_id=?1 AND plugin_id=?2 AND status='delivering'
  AND claim_nonce=?3 AND attempt_count>0
```

- [ ] 使用有界轮询间隔，下一次到期取当前时间加 1 秒，就绪时唤醒调度器。主管启动超时和最大重启次数提供退出条件。永久失败沿用现有失败预算，禁用和移除单独终结。收到 429、5xx、写入后超时均保留真实尝试次数，严格维持 5 次上限。
- [ ] 复跑上述命令，补测已有两次真实失败再经历等待、过期 nonce 两次结算、连续五次真实失败及后续同实体事件的顺序。后续实施可单独提交 `fix(store): preserve the delivery budget while a process starts`。

## 模块验收

- [ ] 各项通过后执行以下命令。确保 SDK 回执、既有插件启停、授权范围、回放及原有出站事件测试均通过，不要重复启动全量 workspace。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked --manifest-path sdk/Cargo.toml -p crawler-process-plugin-sdk -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 process_plugin_proxy:: -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 process_plugin_supervisor:: -- --test-threads=4
```
