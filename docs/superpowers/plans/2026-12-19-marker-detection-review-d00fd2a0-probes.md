# 开启片头片尾检测后漏排任务的修复方案

> **For agentic workers** — 实施时使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，逐项勾选 `- [ ]`。

**目标**　管理员开启检测后，符合条件的存量剧集在资源恢复后自动进入指纹队列，不需要再切换一次开关。

**架构**　按文件区分媒体信息和指纹需求，按 Library 跟踪未完成的分页。单个文件被占用时保留该文件的待办，整页读取失败时保留分页进度。复用现有派发与生命周期检查。

**技术栈**　Rust 2024、Tokio、axum、SQLite、ProbeManager。

**依据**　审查范围为 `origin/main...feat/marker-detection`（`92eab65f...d00fd2a0`）。 参照[上轮探测方案](2026-12-18-marker-detection-review-0846a529-probes.md)与[扫描派发语义](../../../crates/api/src/scan_probe_dispatch.rs#L97-L141)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。项目尚未上线，按当前版本空库设计，不做升级或兼容。临时复现用例未写入仓库，实施时先补回归测试。测试在允许本地回环的环境运行，禁止访问真实外部服务。只提交实现与测试，不提交开发文档。 媒体信息 worker 和远程读取并发默认均为 1，范围 1–8。远程间隔默认 500ms，范围 0–60000ms。暂停、取消、删除、配置变更和远程读闸门继续生效。锁内禁止文件 IO、网络和异步等待。

**文件分工**　`crates/api/src/http/library_config/patch.rs` 管分页和准入，`crates/api/src/probe_manager/admission.rs` 管单文件判断，`crates/api/src/scan_probe_dispatch.rs` 管后台派发，`crates/store/src/scan_probe_obligations.rs` 管待办。两项测试均从 [decoupled_queues.rs](../../../crates/api/tests/library_media_info_refresh/decoupled_queues.rs) 的 Fixture 和 `wait_for_auto_fingerprint` 开始。

**定向命令 P**　`python3 scripts/with-build-lock.py cargo test -j4 -p api --test library_media_info_refresh --test scan_probe_backpressure --test probe_retry -- --test-threads=4`

## 复核重点

1. 播放已经取得媒体信息任务时，开启自动检测仍应补齐指纹。
2. 自动检测先排队后被播放抢占，恢复后台后指纹仍应执行。
3. 同一文件换源、下架或关闭检测后，不可向旧源写入结果。
4. PATCH 返回成功后读池短暂耗尽，释放资源后无需再次 PATCH。
5. 第二页读取失败后仍应遍历剩余文件，第一页不产生重复任务。

## 任务 1　P2　播放占用媒体信息任务时漏掉该剧集的指纹

[单文件入队](../../../crates/api/src/probe_manager/admission.rs#L258-L298) 把已有任务等情形折叠成 `false`，[分页调用者](../../../crates/api/src/http/library_config/patch.rs#L219-L241) 随后继续完成整轮。[播放路径](../../../crates/api/src/probe_manager/probe.rs#L122-L126) 仅完成媒体信息。实测两集只有一集进入指纹队列，`dispatch_once` 返回 0，扫描待办为空。

- [ ] 新增 `enable_during_playback_retains_fingerprint_work`。运行时外构造 Fixture，两开关为 false，建两集且无扫描待办，按 `file_id.to_string()` 排序。第一集 `request_probe(&row, ProbeRequestOrigin::Playback)`，通过 `start_probe_unit` 进入 Metadata。
- [ ] PATCH `/api/v1/libraries/{id}`，传 `{"detect_intros":true,"enable_fingerprint":true}`，断言 200。等第二集进入指纹队列，为第一集缓存 `Some(2_400_000)`，完成播放任务，再执行 `api::scan_probe_dispatch::dispatch_once`。跑 P，确认 `assert_eq!(s.fingerprint_queue_counts().unwrap().total_pending, 2)` 实际为 1。
- [ ] 在 `admission.rs` 为自动检测引入 `AutoFingerprintAdmission::{Queued, Covered, Deferred, Ineligible}`，令 `enqueue_auto_fingerprint_for_file(&self, row: &domain::FileCoverage) -> Result<AutoFingerprintAdmission, store::StoreError>` 返回明确原因，同步修改调用处。只有同源、满足当前片头和片尾需求的有效结果或指纹任务才能视为 Covered。单纯播放、暂停、可恢复忙碌均为 Deferred，真实错误向上返回。
- [ ] 在 `patch.rs` 对 Deferred 登记文件待办。在 `scan_probe_obligations.rs` 增加 `defer_auto_fingerprint(&self, row: &FileCoverage, now_ms: i64) -> Result<(), StoreError>`。事务内核对文件和当前开关，复用现有待办表，以独立 reason 区分自动检测，保留原扫描待办的更完整需求。若已有扫描待办则不得覆盖。登记失败返回任务 2 的分页重试分支。
- [ ] 在 `scan_probe_dispatch.rs` 按 reason 重试自动检测，重新读取源、开关和发布状态。完成或已覆盖才按原待办版本确认，暂时受阻继续保留。源已丢失、Library 已删除或明确关闭时清理对应旧待办。暂停期间不运行指纹。检查 [admission_supersede.rs](../../../crates/api/src/probe_manager/admission_supersede.rs#L62-L99) 中播放替代尚未开始的自动检测时同样保留需求。
- [ ] 重跑 P。反向用例 `playback_preemption_preserves_auto_fingerprint` 在后台暂停时先排自动检测再播放，恢复后断言恰有一份同源任务。补换源、关闭开关、删除和重复派发，核对每个 ledger_id、任务类型和来源，不能只看总数。执行 `python3 scripts/with-build-lock.py cargo test -j4 -p store scan_probe -- --test-threads=4`。
- [ ] 单独提交 `fix(probe): retain fingerprint work during playback`。

## 任务 2　P2　读池繁忙会终止已接受的存量补排

[获取 Library 工作资格](../../../crates/api/src/http/library_config/patch.rs#L171-L184) 只重试重配置，其他错误都结束。[开关和分页读取](../../../crates/api/src/http/library_config/patch.rs#L195-L213) 把读取失败当成关闭开关或遍历结束。实测 PATCH 成功后短暂占满 Library readers，释放后未出现自动指纹任务。

- [ ] 新增 `enable_retries_after_library_reader_contention`。复用 `enabling_auto_fingerprint_retries_after_all_fs_slots_are_busy`，先占满 fs_work 以确定后台尚未开始。PATCH 成功后，通过 `fixture.state.store().reader_pool(store::Db::Library)` 取尽可用 reader，再释放 fs_work。临时复现持有 5.5 秒，正式测试用可控准入故障或屏障确认第一次读取返回忙后释放，不靠延长等待判定通过。
- [ ] 跑 P，确认原 `wait_for_auto_fingerprint(&fixture, &existing)` 超时。增加 `page_two_busy_resumes_without_duplicate_jobs`，准备 101 个可入队剧集，第一页处理完后阻塞第二页。恢复后以文件 ID 集合断言全部 101 个均有任务且没有重复。
- [ ] 在 `patch.rs` 将 `AutoFingerprintPass` 扩展为 `Finished`、`Reconfiguring` 和 `Retry { after: Option<domain::LedgerId> }`。区分 [StoreBusy 与 RegistryBusy](../../../crates/api/src/library_lifecycle.rs#L274-L284)、读取失败、明确不存在、开关关闭及停机。去掉 `get_library(...).ok().flatten()` 对错误的吞并。暂时错误保留上一个成功页游标并记录 Library、游标和原因。
- [ ] `run_auto_fingerprint_enqueue_loop` 将待重试状态与 guard 一起返回给 `spawn_library_auto_fingerprint_enqueue`。释放 Library lease、reader 和文件工作槽后再等待，按 100ms 起步、上限 2s 的有界退避重取资格。重配置结束从头复查，新 PATCH 的 rerun 请求不得随旧轮清除。删除、关闭、停机、失去写入资格时退出并释放 guard。
- [ ] 页内所有文件已入队、确认无需处理或已持久登记后才推进游标。补中途关闭开关、重新配置与重复 PATCH 用例，断言无旧源任务、无无限忙循环、其他 Library 可取得 fs_work。重跑 P，要求零失败。
- [ ] 单独提交 `fix(probe): resume automatic detection after reader contention`。
