# 第 34 轮 · 声纹补采和章节任务修复方案

> **For agentic workers** — 实施时必须使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，用 `- [ ]` 逐项跟踪。

**目标**　延迟补采不因图片变化卡住，不重置尝试次数，章节页持续跟踪当前文件最新的截图任务。

**架构**　Store 与分析器使用一致的文件身份判断，交接计划时固化已使用的物理尝试次数。前端将待刷新章节与待发现任务分开记录。

**技术栈**　Rust 2024、Tokio、SQLite、TypeScript、Node test。

**依据**　审查 `92eab65f...79a16d59`。[窗口与重启预算](../../design/marker-optimization.md#L69-L79)、[刷新策略](../../api-contracts/self.md#L51)、[页面通知](../../../web/components/library-item/use-item-chapters-and-probe.ts#L316-L327)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。每个任务先在公开行为边界复现失败，再实施并回归。仅提交该任务相关改动。保持媒体信息 worker 1、远程并发 1、间隔 500 ms。仅用临时库、模拟采集引擎和可控时钟。读不拿 writer，任何锁不跨 await、网络或文件 IO。

## 复核重点

1. 等待同季初采时新增 still，后继分析仍能完成，见任务 1。
2. 文件换源、移动、覆盖变更仍拒绝旧证据，见任务 1。
3. 同一窗口三次中断后第四次成功，不能再发起第五次，见任务 2。
4. 真正的新采样计划独立计数，缓存命中不扣物理尝试，见任务 2。
5. POST 完成前或章节读取期间收到标记变更，界面接管新任务，见任务 3。

## 任务 1　P2 图片变化可让已排队分析无法领取

静态审查。[唤醒](../../../crates/store/src/probe_analysis/deferred.rs#L306-L334)复用旧上下文。写入[图片字段](../../../crates/store/src/library_write/artwork.rs#L98-L112)不改变源版本，[当前性校验](../../../crates/store/src/probe_analysis/connection.rs#L54-L83)通过，[解码](../../../crates/store/src/probe_analysis.rs#L412-L455)仅刷新证据。但 [observed_by](../../../crates/store/src/probe_analysis.rs#L66-L73) 比较整个 FileCoverage，包含 still_path，导致[领取前过滤](../../../crates/api/src/probe_manager/analysis/compute.rs#L205-L217)反复排除该文件。

- [ ] 在 `crates/api/tests/marker_late_intro_capture.rs` 复用 `pending_sibling_initial_captures_defer_premature_late_intro_expansion`，阻塞同季末集，待 E02 延迟后用 `record_file_artwork` 写 still，释放阻塞并等待现有队列排空。检查 `assert!(s.store.active_probe_unit_for_ledger(&file).unwrap().is_none())` 和原有窗口结果。增加替换来源及修改覆盖对照，确认旧标记没有发布。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test marker_late_intro_capture pending_sibling -- --test-threads=4`，确认图片场景仍有 queued 单元。
- [ ] 在 `crates/store/src/probe_analysis.rs` 增加 `same_analysis_target(a: &domain::FileCoverage, b: &domain::FileCoverage) -> bool`。只从相等性判断中排除 poster_path、backdrop_path、still_path，保留版本、归属、轨道、时长、文件路径、覆盖和可见性比较。`observed_by` 使用该判定，证据和精确样本 ID 检查不变。
- [ ] 在 `crates/store/src/probe_analysis/connection.rs` 与 `decode_participants` 统一处理其他影响分析的差异，失效单元回到现有重新准备流程，提交时重查目标和 claim。避免只在唤醒时刷新一次后又被图片写入打断。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test marker_late_intro_capture -- --test-threads=4`，确认图片场景完成且换源场景不发布过期证据。
- [ ] 提交 `fix(probe): exclude artwork changes from analysis target identity`。

## 任务 2　P2 延迟交接后重新获得四次尝试

静态审查。[KindSearch](../../../crates/api/src/probe_manager/analysis/intro_search.rs#L4-L29)只保留去重窗口。后继 job 继承计划但取得新 ID，[采集器](../../../crates/api/src/probe_manager/analysis/capture.rs#L406-L424)只读取新 ID 的尝试，先前同窗失败次数丢失。

- [ ] 在 `crates/api/tests/adaptive_fingerprint_capture/deferred.rs` 扩展 `round32_deferred_recapture_requires_new_job_evidence`，按[预算夹具](../../../crates/api/tests/marker_late_intro_capture/budgets.rs#L19-L35)在原任务首窗写入三次中断和一次成功。重开数据库后要求下一窗口，检查 `assert!(store.list_fingerprint_attempts_for_job(&successor_job_id).unwrap().iter().all(|a| a.kind != "intro"))`，终态原因含 sampling_limit。分别覆盖剩余一次、两次交接、有效缓存、独立新任务及 Outro。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 adaptive_fingerprint_capture::deferred -- --test-threads=4`，确认旧实现产生第五次尝试。
- [ ] 在 `crates/api/src/probe_manager/analysis/intro_search.rs` 为 KindSearch 增加 `prior_attempts: usize`，新计划从零开始。`crates/store/src/probe_analysis/deferred.rs` 与 `reconcile.rs` 中复制同一计划给不同 job 时，在交接事务内按原 job、file、kind 汇总真实 attempts，累加到继承值。仅交接成功后的新计划携带累计数，重复扫描、同 job 恢复不重复累加。
- [ ] 在 `crates/api/src/probe_manager/analysis/capture.rs` 传入各 kind 的 prior_attempts，使用其与当前 job 收据条数之和调用 `capture_bounded_sample`。保留先查缓存再核算物理采集的行为和三窗口上限，不把旧样本视为新 job 的 recapture 证据。
- [ ] 重跑上述命令及任务 1 完整套件，确认四次上限覆盖中断、恢复与交接，缓存命中无新收据。
- [ ] 提交 `fix(probe): carry attempt usage across deferred capture jobs`。

## 任务 3　P2 写入期间的刷新漏掉新截图任务

通过 Node 直接运行前端会话逻辑复现。任务 A 的生成请求尚未返回时，标记变更触发 discover，新任务 B 已排队。[写入期间的通知](../../../web/lib/chapter-frame-task.ts#L159-L178)只补读章节，[reload](../../../web/lib/chapter-frame-task.ts#L60-L94)消费 refresh 后，A 的终态没有触发状态查询。实际最后状态仍为 A，定时器数量为 0，B 完成后图片不更新。

- [ ] 在 `web/test/chapter-frame-task.test.mjs` 新增 `terminal generation rediscovers replacement after marker change`。用 deferred 阻塞 A，调用 `session.discover({storedOnly:true})`，A 返回 completed 或 empty。让无身份状态读取返回 B queued，下一次返回 B completed。断言 `assert.equal(f.updates.tasks.at(-1).task_id, "b")`、`assert.deepEqual(f.updates.chapters.at(-1), ["new image"])`、`assert.equal(f.time.pending(), 0)`。
- [ ] 运行 `python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test test/chapter-frame-task.test.mjs`，确认旧实现停在 a。
- [ ] 在 `web/lib/chapter-frame-task.ts` 将 Write 增加 `rediscover: boolean`，写入期间 discover 设置它，reload 不清除。若旧任务仍运行，沿用有身份轮询与 superseded 响应。若旧任务终态或为空，补一次 `loadStatus(undefined, signal)`，显式接管新任务并沿用单轮询器。每次读取前消费通知，读取期间又收到通知则重查。
- [ ] 保留 storedOnly 强约束，状态请求失败仅重试读取，保持原 POST 错误可见。增加章节 GET 期间变更、重复通知、停止会话及状态失败恢复用例，不再发送 POST。
- [ ] 运行 `python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test test/chapter-frame-task.test.mjs test/marker-standalone-control.test.mjs`，确认 B 的图片生效，失效会话不回写。
- [ ] 提交 `fix(web): rediscover new frame tasks after terminal writes`。
