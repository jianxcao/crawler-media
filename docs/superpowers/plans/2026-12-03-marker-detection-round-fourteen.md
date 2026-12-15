# 片头片尾检测分支第十四轮审查修复方案

> 实施时使用 `superpowers:executing-plans` 或 `superpowers:subagent-driven-development`。每项从公开入口的失败用例开始，完成对应验证后在当前分支独立提交。

**受审提交**　`b4476e72a0be67d1572e3e07a6a956fd023a27bd`，相对 `origin/main` 的合并基点 `92eab65fba45ef0ff3a158dab955796bee93e4b0`。

**目标**　手动下载被接受后，订阅能在重启后继续跟踪到入库。同一 HTTP 请求重放应保留已完成的入库状态。作品详情页应如实显示每个文件最后一次检测的结果，以及当前任务正在进行的工作。

**技术和边界**　Axum 处理请求，Transmission 回环服务提供远端任务和归属标签。SQLite 的下载操作和订阅占位都在 Subscribe 库。探测任务及其单元在 Library 库。React 展示 `GET …/markers` 的诊断。在短事务中持久化归属与状态，结束事务之后调用下载器。[仓库约定](../../../AGENTS.md) · [探测接口](../../api-contracts/probe-settings.md) · [远程媒体探测](../../design/remote-media-probing.md)

## 1. P1　恢复远端已经接单的订阅下载

**现场**　用带标签的 Transmission 回环服务接受手动订阅提交。在收到 `torrent-add` 并创建远端任务、尚未发送回复时，保存数据库快照。用快照重新打开 Store，此时下载操作为 `Submitting`，没有订阅占位。同键重放返回 200，对账以归属标签确认 `Submitted`，但数据库仍有 0 条活动占位。后台从活动占位枚举需要跟踪的下载，因而漏掉这次入库。

- [x] 在 `crates/api/tests/download_service_remediation/` 新增 `round14_pending_lifecycle.rs`，通过 `crates/api/tests/download_service_remediation.rs` 注册。复用 `round12_recovery.rs` 的带标签回环服务，在创建任务与发送回复之间设屏障，对打开的数据目录取一致快照。以快照启动新的 `ApiState`，在同键重放前后分别执行一次对账。断言操作为 `Submitted`、远端只有一个任务、`load_pending(sub_id)` 有一条带已确认提交时间的记录，`info_hash` 与同一远端任务一致。
- [x] 修改 `crates/api/src/download_service/mod.rs` 进入 `Submitting` 的路径，并在 `crates/store/src/download_operations/operations.rs` 的同一个 Subscribe 事务里持久化这次手动提交的占位。用已解析的 `Torrent`、分数、下载器 ID、enclosure 和 `operation_id` 保存恢复所需的数据。只有带订阅的投递需要这条占位。提交事务后再调用 `torrent-add`。
- [x] 让在线成功结算和重启对账共用归属检查。确认远端任务后更新对应占位的提交时间及 hash，确认未添加或被拒时释放本操作的占位，归属仍待判定时保留。将 `Submitted` 与占位的确认放在同一事务，避免进程在两个写操作之间退出。普通终态转换与对账目前走不同的 Store 入口，两条都要覆盖。
- [x] 验证原请求仍在抓种时的同键重放、抓种失败后重试、远端缺失、同一 enclosure 对应其他操作这四个对照。重复对账后任务数与记录数都应保持为一或零，符合对应场景。运行下载套件并独立提交。

## 2. P2　同键重放保留已入库的终态

**现场**　成功手动提交一次，使用生产的 `mark_pending_imported` 将该条目标记为已入库，再 POST 相同 body 和 `Idempotency-Key`。实得 HTTP 200，远端仍只有一个任务，但原本为空的活动队列重新出现一条记录，可被后续入库扫描再次选中。

- [x] 在同一下载测试模块增加 `replaying_imported_manual_download_keeps_terminal_pending`。同键重放后同时检查 HTTP 状态、活动队列、`load_pending_state(sub_id, "imported")` 和远端状态。将用例扩展到管理员已拒绝的下载，验证重放不会撤销管理员的操作。
- [x] 修改 `crates/api/src/http/downloaders/submission_idempotency.rs` 的 `ensure_replayed_pending`。在 `crates/store/src/subscribes/connection.rs` 增加重放专用的状态检查与写入，按 `(subscribe_id, enclosure)` 在同一 Subscribe 写事务内分辨缺失、活动和终态。已有终态直接返回历史回执。活动行若需要确认，校验操作归属；确实缺失时才补录。读取错误应传回调用方，让请求可以重试。
- [x] 保留显式新请求及 `force` 的现有准入。用新键按产品允许的方式重新提交，确认该用户动作仍能启动下载。同时覆盖重放与 `mark_pending_imported` 并发的两个提交顺序。验收时检查 `list_all_pending_routed()` 没有重新暴露已入库记录。

```rust
assert_eq!(replay_status, StatusCode::OK);
assert!(store.load_pending(sub_id).unwrap().is_empty());
assert_eq!(store.load_pending_state(sub_id, "imported").unwrap().len(), 1);
assert_eq!(tx_torrents.lock().unwrap().len(), 1);
```

## 3. P2　逐文件诊断的顺序独立于其他分集何时结束

**现场**　批任务 A 中 E01 先失败，E02 仍在运行。E01 的重试 B 结束后，GET 正确返回 B。随后仅结束 A 的 E02，再次 GET E01，它的 `job_id` 和错误文本都退回 A。查询排序使用了父任务的 `finished_at_ms`。

- [x] 在 `crates/api/tests/marker_standalone_control/` 新增 `round14_diagnostics.rs` 并在 `crates/api/tests/marker_standalone_control.rs` 注册。建立 E01、E02 和上述两个任务。分别在 A 收尾前后读取 `GET …/markers?season=1`。两次都断言 E01 的 `detection.job_id` 和 `error` 属于 B，E02 属于 A。
- [x] 修改 `crates/store/src/probe_tasks/fingerprint_control.rs` 的 `latest_probe_unit_for_ledger_version`。优先选择该文件仍活动的相关检测。比较终态尝试时使用该文件单元的创建顺序，例如已用于破除平局的 `u.rowid DESC`。保留当前文件版本、普通 metadata 刷新过滤，以及 Intro/Outro 只取同一次尝试结果的条件。
- [x] 以第二个分集收尾前后两次 GET 的差异验证失败用例，再运行同版失败、旧版结论、仅媒体信息刷新以及同集多文件的对照。修复无需修改整季摘要选取规则。

## 4. P2　队列中等待分析的单元不能把正在采集的任务显示为比对中

**现场**　同一任务内，E01 的采集结束并排队等待分析，E02 正在采集声纹。GET 返回 `phase="analyzing"`。投影只检查是否有单元的 `stage` 为 `Analysis`，会优先命中等待中的 E01。

- [x] 在 `round14_diagnostics.rs` 构造 `analysis/queued` 与 `fingerprint/running` 两个单元，通过 GET 断言 `phase == "capturing"`。然后让分析被实际认领，断言 `phase == "analyzing"`。覆盖仅有队列等待、metadata 正在运行、分析单元已终结三种状态。
- [x] 修改 `crates/api/src/http/marker_control/render.rs` 的 `probe_job_json_enriched`，让分析分支同时要求 `u.stage == ProbeDispatchStage::Analysis` 和 `u.status == "running"`。继续按分析、采集、媒体探测的优先级选择正在执行的工作。只有等待中的单元时返回 `queued`。
- [x] 运行标记 API 套件，通过真实响应核对上述四种 `phase` 值及已结束任务的终态。

## 5. P2　分集表显示检测失败的原因

**现场**　让 E01 的 `detection` 包含 `status="failed"`、`error="decode failed"`、`intro=null`、`outro=null`，E02 从未检测。在实际 React 表格中，两行都显示“未识别 / 未识别”。即使 API 已知失败原因，管理员也无法从表格中定位失败文件。

- [x] 在 `web/test/marker-standalone-control.test.mjs` 渲染以上两行，按行断言 E01 显示检测失败及服务端返回的 `decode failed`，E02 保持现有空状态。再给 E01 加入可用的旧片头标记，验证旧区间和最新失败可以同时阅读。
- [x] 修改 `web/components/library-item/marker-episodes-table.tsx`，在文件或集号旁显示最近终态。对 `failed`、`cancelled` 与带错误的 `partial` 分别显示简短中文状态和可用的 `detection.error`。每行只显示一次。保留 Intro/Outro 单独的区间和决策原因。
- [x] 运行 Web 标记组件套件，确认多个文件对应同一集时，失败信息仍只出现在正确文件所在行。

## 6. P3　任务排队耗时从持久化时间计算

**现场**　任务有 `started_at_ms = created_at_ms + 125`，真实标记 GET 仍返回 `queue_wait_ms=null`。该字段读取内存 timing ledger 的 `stage_totals.queue_wait`，运行时没有向其中填入排队耗时。终态日志已有两个持久化时间戳之差的计算。

- [x] 在 `round14_diagnostics.rs` 对已开始且有可测排队时间的任务断言 `job.queue_wait_ms == 125`。增加尚未开始的任务及 Store 重开后仍可读取的终态任务。后者的排队时长应与重开前一致。
- [x] 修改 `crates/api/src/http/marker_control/render.rs` 的 JSON 投影。用 `job.started_at_ms.map(|start| start.saturating_sub(job.created_at_ms).max(0))` 表达首次派发前的等待。尚未开始时保留空值。`priority_wait_ms` 继续单列远程读闸门等待。[计时定义](../../design/remote-media-probing.md)
- [x] 用零耗时、正耗时和未开始三种结果验证 JSON 数值与空值。运行标记 API 套件并提交本项。

## 验证与交付

各任务先按新增测试名运行，确认预期断言失败，再实现并运行对应套件。发生状态冲突时保留能定位操作或文件的 ID。全部修复完成后按仓库规则进行一次全量回归。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 download_service_remediation -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 marker_standalone_control -- --test-threads=4
python3 scripts/with-build-lock.py pnpm --dir web exec node --test test/marker-standalone-control.test.mjs
python3 scripts/with-build-lock.py pnpm --dir web typecheck
python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast
```

本轮受审版本已有 98 个定向用例通过，其中下载 API 20、标记 API 50、Web 标记 28。另在仓库外复用回环下载器、临时 SQLite、Axum 路由和 React 渲染器，观察到以上六项行为。混合阶段与 125 毫秒时差由临时数据库夹具设置。
