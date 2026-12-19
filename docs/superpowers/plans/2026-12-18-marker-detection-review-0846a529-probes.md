# 扫描声纹任务、自动补入队与到期重试修复方案

> **For agentic workers** — 实施时使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，逐项勾选 `- [ ]`。

**目标**　播放、库配置变更和暂时不可执行的失败记录都不能让其他已接受的探测工作丢失或无限期排队。

**架构**　Store 只在持久化任务确实覆盖扫描需求时确认扫描记录。库重配置中断的自动探测继续沿用现有后台调度器。重试队列保留有限的扫描预算，用稳定游标跨轮向前推进。

**技术栈**　Rust 2024、Tokio、SQLite、api、store、ProbeManager。

**依据**　审查 `origin/main...feat/marker-detection`（`92eab65f...0846a529`）。[ADR-0011](../../adr/0011-probe-stage-retry.md)、[上一轮独立队列要求](2026-12-18-marker-detection-round-thirty-five-probes.md)。

## 共同约束

遵守 [AGENTS.md](../../../AGENTS.md)。项目尚未上线，按当前版本空库设计，不做升级或兼容。下述复现来自临时夹具，实施时先把回归测试写入仓库。测试在允许本地回环的环境运行，禁止访问真实外部服务。只提交对应实现和测试，不提交开发文档。 三项可分别实施。媒体信息并发默认 1，远程读取并发默认 1，读取间隔默认 500ms。不得通过提高并发、扩大单轮预算或缩短退避来解决。不得持锁执行文件、网络操作或等待异步任务。

## 复核重点

1. 同文件正在播放时，纯媒体信息任务不能代替扫描要求的声纹分析。
2. 扫描记录重新登记或文件换源后，迟到确认不能清掉新工作。
3. 调整显示语言中断正在进行的补入队时，恢复后继续覆盖剩余剧集。
4. 恢复前关闭自动探测、删除库或停止服务时，已取消的工作不能复活。
5. 队首长期无法派发且数量超过预算时，后面的有效记录仍得到机会，恢复队首后也不会重复派发。

---

## 任务 1　P2 播放探测占用文件时，扫描丢失声纹工作

[扫描派发](../../../crates/api/src/scan_probe_dispatch.rs#L108-L120)收到 AlreadyRunning 后按活动任务确认。[Store 条件](../../../crates/store/src/scan_probe_obligations/connection.rs#L239-L267)只核对文件和任务状态。纯播放任务在[媒体信息阶段](../../../crates/api/src/probe_manager/probe.rs#L108-L126)就结束。已结束任务的 TV 保护逻辑无法覆盖仍在执行的任务。

- [ ] 在 [scan_probe_backpressure.rs](../../../crates/api/tests/scan_probe_backpressure.rs#L10-L73) 添加 `tv_scan_waits_for_fingerprint_after_playback`。另建 TV Library，启用两个自动开关，扫描单集 `UnitKey::new(1,1)`。用无后台 worker 的夹具，通过 `request_probe(&row, ProbeRequestOrigin::Playback)` 创建任务，再用 `start_probe_unit` 将其推进到 Metadata。
- [ ] 调用 `api::scan_probe_dispatch::dispatch_once(fix.state.clone())`，断言 `assert_eq!(acked, 0)` 和 `assert_eq!(store.scan_probe_obligations(10).unwrap().len(), 1)`。写入当前源的有效媒体信息和 2_400_000ms 时长，结束该任务，再派发一次。断言出现 fingerprint_probe 且原扫描记录已确认。临时复现按公开 Store 接口推进任务状态，未实际读取远程视频。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test scan_probe_backpressure tv_scan_waits -- --test-threads=4`。旧实现先确认 1 条，第二次派发 0 条，最终没有活动任务。
- [ ] 在 `crates/api/src/scan_probe_dispatch.rs` 将是否要求声纹随当前文件和库设置传给 Store。只对已启用自动声纹、单单元 TV 且仍缺声纹的文件要求额外工作。保持 Playback 只读取媒体信息。已有有效声纹、电影和多单元文件走原有适用路径。
- [ ] 在 `crates/store/src/scan_probe_obligations/connection.rs` 及其 Store 包装层给 `ack_scan_probe_obligation_for_work` 增加 `requires_fingerprint: bool`。在同一事务中核对原登记标识、当前文件版本、设置和工作类型。要求声纹时仅接受明确承担声纹阶段的任务，依据 `force_fingerprint`、任务 kind 和当前阶段判定。仅 metadata 的活动任务保留登记，下一 tick 重新评估。对 Queued、AlreadyRunning 和任务恰好结束三条路径都检查。
- [ ] 加入换源后重新登记、已有声纹任务、纯媒体信息任务失败、关闭开关和电影对照。重跑 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test scan_probe_backpressure -- --test-threads=4`、`python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 scan_probe_recovery -- --test-threads=4` 及 `python3 scripts/with-build-lock.py cargo test -j4 -p api --lib scan_probe_dispatch -- --test-threads=4`，均应通过。提交 `fix(probe): retain pending scan fingerprints during playback`。

## 任务 2　P2 开启自动声纹后再改库语言，剩余剧集不再入队

[重配置](../../../crates/api/src/library_lifecycle.rs#L432-L452)会取消已有租约。[分页循环](../../../crates/api/src/http/library_config/patch.rs#L188-L236)收到取消后跳出并返回 Finished。第二次 PATCH 没改变自动开关，[不会再启动补入队](../../../crates/api/src/http/library_config.rs#L320-L334)。现有用例只覆盖同一个 PATCH 同时改变开关与语言。

- [ ] 在 [decoupled_queues.rs](../../../crates/api/tests/library_media_info_refresh/decoupled_queues.rs#L292-L337) 添加 `auto_fingerprint_resumes_after_separate_locale_patch`。在运行时外创建 Fixture，录入 120 集并缓存有效时长，暂持普通 Library 工作租约以控制重配置结束时间。第一次 PATCH 仅开启 `detect_intros` 和 `enable_fingerprint`，断言 200。
- [ ] 等待 `0 < total_pending < 120`，用第二次 PATCH 仅设置 `display_locale = "en-US"`，断言 202。释放普通租约，等 Library 回到 ready 且后台补入队收敛，按 120 个文件 ID 逐项核对有效任务，断言 `assert_eq!(store.fingerprint_queue_counts().unwrap().total_pending, 120)`。用可控分页屏障保证中断发生，收尾用有界条件等待。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test library_media_info_refresh auto_fingerprint -- --test-threads=4`。临时测试观察到第二次 PATCH 前有 3 条，ready 后两开关均为 true，最终仅 8 条。再次验证得到 11 条，同批次未改语言的对照用例为 120 条。实际数目取决于调度顺序，断言覆盖完整性。
- [ ] 在 `crates/api/src/http/library_config/patch.rs` 的 `enqueue_library_auto_fingerprints_blocking` 中统一处理页首、页内和最后一页的中断。新增 `fn interrupted_pass(state: &ApiState, library_id: &str) -> AutoFingerprintPass`。停服、不可写、冻结删除或已关闭开关返回 Finished。可恢复的重配置取消返回 Reconfiguring，即使原操作刚结束也重新复核。
- [ ] 让 [run_auto_fingerprint_enqueue_loop](../../../crates/api/src/http/library_config/patch.rs#L136-L161) 在重配置时保留原 guard。先释放旧租约和文件系统工作槽，再等待 `wait_reconfiguration`。重新获得准入后从第一页复查，复用现有缓存与活动任务去重。排除因重配置而暂时不接受任务的情况被当作最终完成。
- [ ] 补测第二次 PATCH 关闭自动探测、连续两次语言切换、删除库、停服。重复执行定向命令，验证不会重复创建任务、持有旧租约等待自己或无限重排。提交 `fix(library): resume interrupted automatic fingerprint enqueue passes`。

## 任务 3　P2 重试窗口被暂不可执行的记录反复占满

[每轮预算与释放逻辑](../../../crates/api/src/probe_manager/retry.rs#L26-L80)会在轮末归还跳过项的租约。[下一轮查询](../../../crates/store/src/probe_state/connection.rs#L232-L263)仍从最早的记录开始。库关闭声纹后，原有到期片尾任务[一直被跳过](../../../crates/api/src/probe_manager/retry.rs#L145-L160)。实测 `limit=1` 时 32 条阻塞记录足以复现。按[生产每轮 32 项](../../../crates/api/src/job_loop.rs#L326-L334)和 32 倍预算推算，1024 条即可占满一轮。

- [ ] 扩展 [probe_retry_support.rs](../../../crates/api/tests/probe_retry_support.rs#L253-L327) 增加可配置集数的构造函数，原默认用例保留 8 集。在 [probe_retry.rs](../../../crates/api/tests/probe_retry.rs) 新增 `retry_progresses_past_disabled_prefix`。用 33 个文件，前 32 个以当前声纹 cache_key 记录 Outro 失败，最后一个以当前源记录 Metadata 失败且移除有效时长。用 `claim_probe_stage` 和 `finish_probe_stage` 模拟失败时间 `1_000_000 + i`。随后关闭该库自动声纹，保留媒体信息能力。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test probe_retry retry_progresses -- --test-threads=4`。按 `[1_061_000, 1_066_000, 1_071_000, 1_700_000]` 推进假时钟，收集 `dispatch_due(at, 1)`，断言 `assert!(actual.contains(&1))`。旧实现为 `[0,0,0,0]`，同一状态改用 limit 2 则返回 1。
- [ ] 在 `crates/store/src/probe_state.rs` 增加 `ProbeRetryCursor { next_retry_at_ms: i64, key: ProbeStageKey }`。在 `crates/store/src/probe_state/connection.rs` 给分队列领取入口添加 `after: Option<&ProbeRetryCursor>`，使用与排序相同的截止时间、文件 ID、上下文和阶段作严格下界。保留原子领取、已有租约和限制条件。补充 `crates/store/tests/probe_stage_state.rs` 的同毫秒跨页、空页和已换源测试。
- [ ] 在 `crates/api/src/probe_manager.rs` 为 ProbeManager 保存下一轮起点。在 `retry.rs` 仅预算耗尽且仍有未满足的派发需求时记住末条位置，到达末尾后回绕。用完剩余预算即停，禁止同轮无界重复。游标只保护短时读写，不能跨 Store 调用。保留被阻塞阶段的失败次数、原截止时间与租约归属检查。
- [ ] 验证新到期的较早记录、恢复声纹、重启、双暂停和同文件多阶段。运行 `python3 scripts/with-build-lock.py cargo test -j4 -p store --test store_suite_1 probe_stage_state -- --test-threads=4` 和 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test probe_retry -- --test-threads=4`，要求后排可执行任务最终入队且没有重复任务。提交 `fix(probe): advance bounded retry scans past blocked stages`。
