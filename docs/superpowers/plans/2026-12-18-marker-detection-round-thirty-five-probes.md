# 第 35 轮 · 播放触发探测与分队列重试修复方案

> **For agentic workers** — 实施时必须使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，用 `- [ ]` 逐项跟踪。

**目标**　同一文件版本的连续播放请求遵守持久化退避。仅暂停媒体信息时，具备所需媒体信息的声纹任务仍能按期重试。

**架构**　ProbeManager 以文件、上下文和阶段读取失败状态，在自动入队前统一判断截止时间。到期派发按两个队列各自的暂停状态领取工作，Store 在限量和加租约前筛选阶段。

**技术栈**　Rust 2024、Tokio、axum、media-server、api、store、SQLite、可控时钟。

**依据**　审查 `92eab65f...eb3d7950`。[ADR-0011](../../adr/0011-probe-stage-retry.md)、[媒体信息控制](../../../crates/api/src/probe_manager.rs#L546-L555)、[声纹控制](../../../crates/api/src/probe_manager/fingerprint_control.rs#L40-L54)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。项目尚未上线，直接基于当前版本和空库设计，不做升级、迁移或兼容。复现使用独立临时夹具，以下步骤为待实施的代码修复，不提交开发文档。 两个任务可以独立实施。保留默认媒体信息并发 1、远程读取并发 1 和间隔 500ms。使用本地测试文件、假探测引擎和支持回环的测试环境。禁止在持锁时读取源文件、等待队列或执行网络请求。

## 复核重点

1. 首次失败后按 60、300、900、3600 秒退避，重启后仍生效，第五次失败后停止自动尝试。
2. 播放只补媒体信息，返回流的状态码、Range 响应与延迟不依赖探测成功。
3. 手动重试、源版本变化与同文件去重仍按原契约运行。
4. 两种暂停状态的四种组合均覆盖，到期时只派发允许的阶段。
5. 暂停的工作不消耗可派发阶段的名额，恢复后不必额外等待十分钟租约。

## 任务 1　P2 连续播放请求在退避期内创建新探测任务

**已复现**　对同一集连续发两次带 Range 的 Jellyfin GET，两次都返回 206。第一次媒体信息探测失败后，第二次在一秒内产生不同的探测 Job ID，早于一分钟的首次重试期限。[播放路由](../../../crates/media-server/src/routes/media/playback.rs#L374-L388)触发[异步请求](../../../crates/api/src/media_server_provider/playback.rs#L157-L171)。[metadata 分支](../../../crates/api/src/probe_manager/policy.rs#L217-L230)只检查失败次数上限，[播放入队](../../../crates/api/src/probe_manager/admission.rs#L19-L65)又绕开普通内存退避。重复拖动进度条可能提前耗尽自动重试次数。

- [ ] 在 [worker.rs](../../../crates/api/tests/library_media_info_refresh/worker.rs#L220-L282) 增加 `round35_playback_retry`。沿用 `Fixture::new`、`bind_test_device`、`with_probe_engines` 和 `Tracks(AtomicBool::new(true))`。启动 worker，发送 `jellyfin_playback(&fixture, 1, true)` 并消费响应体。等首次 Job 终态为 failed，保留 Job ID、失败次数与截止时间。
- [ ] 在同一源版本的截止时间前再次请求并消费响应体。用受控时钟与异步请求处理完成信号同步，避免固定休眠或抢在后台入队前断言。断言两次均 206、`latest_probe_job_for_ledger` 不变、失败次数为 1、截止时间未变。另在 `crates/api/tests/probe_retry.rs` 直接检查 `request_probe` 在到期前一毫秒返回 `Waiting { next_retry_at_ms }`，到期时只产生一个任务。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test library_media_info_refresh --test probe_retry round35_playback -- --test-threads=4`。确认旧实现返回第二个 Job ID，且策略层未给出 Waiting。
- [ ] 修改 `crates/api/src/probe_manager/policy.rs` 的 `retry_gate`。把 [outro 的失败判断](../../../crates/api/src/probe_manager/policy.rs#L239-L253)提取为共享逻辑。metadata 使用 `(ledger_id, source_version, Metadata)`，outro 继续使用声纹上下文。失败次数达到 5 返回 Exhausted，尚未到期返回 Waiting，到期才允许自动入队。保留 ManualRetry、ManualRefresh、取消、当前活动任务和已有有效缓存的处理。
- [ ] 核对 `crates/api/src/probe_manager/admission.rs`，让播放优先级只作用于获准的工作。在 [stages.rs](../../../crates/api/src/probe_manager/stages.rs#L40-L60) 检查失败写回，避免用 `now_ms.max(due)` 让未经授权的提前自动尝试消耗次数。若手动操作需提前执行，明确传递手动来源并验证，保留 Job 和源版本归属校验。
- [ ] 重跑定向测试，再运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test library_media_info_refresh --test probe_retry -- --test-threads=4`。覆盖进程重开、手动重试、新源、已有媒体信息、HEAD 与 416，确保没有额外声纹工作。单独提交 `fix(api): honor persisted metadata retry deadlines during playback`。

## 任务 2　P2 暂停媒体信息同时阻断到期的片尾重试

**已复现**　已有有效媒体信息和片头，片尾首次失败。重新打开 Store，只调用 `pause_background()`。时钟到 `1_060_000` 时，`dispatch_due()` 应派发 1 个片尾任务，实际为 0。[job_loop](../../../crates/api/src/job_loop.rs#L326-L334) 和 [dispatch_due](../../../crates/api/src/probe_manager/retry.rs#L19-L32) 都以媒体信息暂停为由跳过整个派发过程。

- [ ] 在 [probe_retry.rs](../../../crates/api/tests/probe_retry.rs#L24-L48) 添加 `round35_pause_retry`。从 `ProbeScenario::cached_season()` 出发，在 `1_000_000` 让第 8 集片尾探测失败，执行 `drain` 和 `reopen`，仅暂停媒体信息。断言 `1_059_999` 时派发 0，`1_060_000` 时派发 1，最终片尾成功，原有片头和媒体信息完整。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test probe_retry round35_pause_retry -- --test-threads=4`，确认旧实现到期仍返回 0。补上反向暂停、全部暂停、全部运行、缺少前置媒体信息和暂停后立即恢复。增加一例由实际调度 tick 触发，防止只修 manager 而漏掉外层判断。
- [ ] 在 [probe_stage_state.rs](../../../crates/store/tests/probe_stage_state.rs#L450-L480) 构造较早到期的多条 Metadata 与较晚但已到期的 Outro。限制一条，只允许声纹时应先取得 Outro。相同时间切换为允许 Metadata，应立即取得第一条 Metadata，验证未获准的记录没有被租用。运行 `python3 scripts/with-build-lock.py cargo test -j4 -p store --test store_suite_1 probe_stage_state -- --test-threads=4`。
- [ ] 修改 [Store 接口](../../../crates/store/src/probe_state.rs#L132-L139) 和 [事务领取](../../../crates/store/src/probe_state/connection.rs#L183-L217)，给 `claim_due_probe_stages` 增加允许的阶段集合，同步修改调用点。查询在排序、LIMIT 和写入 `dispatched_until_ms` 前筛选。空集合直接返回。保留原子领取、稳定顺序和已有租约排他性。
- [ ] 在 `crates/api/src/job_loop.rs` 移除仅依据媒体信息暂停的外层判断。`crates/api/src/probe_manager/retry.rs` 每批依据 `background_is_paused()` 和 `fingerprint_dispatch_paused()` 分别允许 Metadata 与 Intro/Outro。保持每批上限、扫描预算和同文件去重。派发前再次核对实际所需阶段、文件版本与暂停状态。
- [ ] 若片尾重试依赖尚未就绪且暂停的 Metadata，或领取后暂停，保留失败状态与原截止时间。按本次领取身份安全释放无效租约，并在本轮排除已检查的阻塞项，避免循环重复领取同一行。不能退役有效阶段、覆盖并发 worker 或绕过暂停。
- [ ] 重跑 Store 和 API 定向命令，再运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test probe_retry --test library_media_info_refresh -- --test-threads=4`。确认恢复后下一轮即可派发、未改变失败计数和远程读限制。单独提交 `fix(probe): dispatch eligible retries per queue pause state`。
