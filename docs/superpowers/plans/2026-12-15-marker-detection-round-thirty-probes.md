# 第 30 轮 · 探测任务抢占、取消与整季复用修复方案

> **For agentic workers** — 使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans` 逐项实施，以 `- [ ]` 跟踪进度。

**目标**　取消可选声纹时保留已确认接收的基础媒体信息工作，暂停期间显式复用的整季任务可继续推进。

**架构**　扫描派发确认跟随同文件、同源版本的 metadata 单元，在替换事务内转交。整季和单集共享显式任务的暂停豁免规则，以暂停代次区分旧请求与新操作。

**技术栈**　Rust 2024、Tokio、SQLite、现有 ProbeManager 和受控 MediaProbe。

**依据**　静态审查 `92eab65f...4ba06fcc`。[显式检测与同范围复用](../../api-contracts/self.md#L53)、[扫描确认](../../../crates/store/src/scan_probe_obligations/connection.rs#L239-L269)、[单集暂停处理](../../../crates/api/src/probe_manager/fingerprint_control.rs#L338-L353)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。媒体信息 worker 和远程并发默认均为 1，间隔 500 ms。显式检测不能绕过远程读取暂停或删库取消。数据库事务内不做文件读取，暂停锁不跨数据库或异步等待。使用本地文件和同步屏障。

## 复核重点

1. 普通 metadata 已确认派发，被显式检测替换后再取消，重启仍有基础工作，见任务 1。
2. 未确认派发、已有完整缓存、源替换或删库时不重复派发，见任务 1。
3. 多次替换或批次回滚不重复消费同一份确认，见任务 1。
4. 暂停后重复提交相同整季请求，沿用原 Job 且能进入声纹阶段，见任务 2。
5. 新暂停操作优先于此前开始的提交，其他库或后台任务继续暂停，见任务 2。

## 任务 1　P2 显式抢占后再取消可能丢失媒体信息探测

[确认记录](../../../crates/store/src/probe_tasks/fingerprint_control/metadata_handoff.rs#L9-L29)只为当时的显式任务写入标志。普通任务先确认，扫描义务已删除。[单集](../../../crates/api/src/probe_manager/fingerprint_control.rs#L434-L465)和[整季](../../../crates/api/src/probe_manager/refresh.rs#L200-L223)都可在后台暂停时取消原排队任务，再创建显式任务。后者没有原始标志，[取消交接](../../../crates/store/src/probe_tasks/fingerprint_control/metadata_handoff.rs#L51-L58)无法恢复。

- [ ] 在 `crates/api/tests/marker_standalone_control/review_round2/episode_admission/handoff_cancel.rs` 增加 `round30_superseded_metadata`。扫描一个缺少媒体信息的文件，创建普通 media_probe，无强制声纹、无覆盖标记，调用 `ack_scan_probe_obligation_for_work(&ob, Some("ordinary"))`。确认义务已消失。让另一文件占住唯一 worker，暂停后台，以单集和整季两种请求提交 recapture，确认原任务已取消且新单元仍在 queued。通过 `POST /api/v1/probe/fingerprint/cancel` 取消目标，重开 Store。

```rust
let work = store.active_probe_unit_for_ledger(&file).unwrap().unwrap();
assert_eq!(work.stage, store::ProbeDispatchStage::Metadata);
assert!(!work.is_explicit_marker_detection());
assert!(work.has_cancelled_fingerprint_handoff());
```

- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 round30_superseded_metadata -- --test-threads=4`。预期新单元不存在。保留[现有先创建显式任务再确认](../../../crates/store/src/probe_tasks/fingerprint_control_tests.rs#L198-L261)的相反顺序对照。
- [ ] 修改 `crates/store/src/probe_tasks/fingerprint_control/metadata_handoff.rs` 的 record_scan_metadata_ack，在实际删除义务的同一事务内为承接它的普通 metadata 单元也记账。只记录当前版本、活动中且未注销的单元。继续区分未确认与已确认。
- [ ] 在 `crates/store/src/probe_tasks/fingerprint_control.rs` 增加 `LibraryConnection::transfer_scan_metadata_ack(&self, from: &str, to: &str, file: &str) -> Result<(), StoreError>`。限定旧任务因本次 superseded_by_manual_probe 被取消、同文件同源版本、接收方仍为 metadata，原子转移确认标志。保留 analysis_context_json 中其他字段。同步检查取消后生成的基础单元再被抢占时仍可交接。
- [ ] 在 `crates/api/src/probe_manager/fingerprint_control.rs` 和 `crates/api/src/probe_manager/refresh.rs` 现有写事务内，对本次返回的 cancelled 单元按 file_id 匹配新 Job，创建成功后转移，冲突则整批回滚。不得在提交后补写。取消只恢复基础媒体信息，禁止自动补回刚取消的声纹。
- [ ] 在 `crates/store/src/probe_tasks/fingerprint_control_tests.rs` 补连续抢占、未确认、已有缓存、文件版本变更和事务回滚。运行 `python3 scripts/with-build-lock.py cargo test -j4 -p store --lib fingerprint_control_tests -- --test-threads=4` 并重跑 API 用例。提交 `fix(probe): transfer acknowledged metadata work during explicit supersession`。

## 任务 2　P2 暂停后重新提交整季检测仍卡在声纹队列

[暂停](../../../crates/api/src/probe_manager.rs#L537-L546)会清空已有豁免。[整季请求](../../../crates/api/src/probe_manager/refresh.rs#L95-L114)复用时直接返回 already_running，只有新建分支登记豁免。若原任务停在运行中的 metadata，恢复执行后会被[声纹准入](../../../crates/api/src/probe_manager/dispatch.rs#L183-L192)挡住。

- [ ] 同一测试模块新增 `round30_season_reuse_after_pause`，沿用 `round26_season_retry_after_cancelled_handoff` 的单集整季夹具。提交 `{"season":1,"mode":"recapture"}`，等待 tracks 进入屏障。调用 `POST /api/v1/probe/pause`，重发相同整季请求，断言 `assert_eq!(retry["job"]["id"], first["job"]["id"])` 且 already_running=true。释放屏障，不恢复后台，等待该 Job 结束并核对持久化采样结果。
- [ ] 使用任务 1 的 API 命令过滤 `round30_season_reuse_after_pause`。预期状态停在 queued fingerprint。
- [ ] 修改 `crates/api/src/probe_manager/refresh.rs` 的 enqueue_marker_refresh_scoped。入口获取 pause_epoch，Created 与 AlreadyRunning 均在确定最终 Job ID 后调用统一豁免逻辑。在 `crates/api/src/probe_manager/pause_exemptions.rs` 新增 `mark_explicit_if_current(&self, job_id: &str, epoch: u64) -> bool`，持短暂 pause_state_lock 比对 epoch，匹配才登记。复用分支唤醒 dispatcher，不创建新任务，不重复投入运行中的单元。
- [ ] 补测暂停发生在提交等待期间、其他 Library 同季、已取消交接、远程读取单独暂停。重跑 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 handoff_cancel -- --test-threads=4`。提交 `fix(probe): restore explicit pause exemptions on season reuse`。
