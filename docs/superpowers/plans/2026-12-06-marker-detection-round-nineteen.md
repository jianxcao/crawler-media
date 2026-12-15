# 下载投递恢复、远程采样取消与标记界面修复方案

> 实施时使用 Superpowers `executing-plans`，按复现、失败测试、修复、定向验收的顺序逐项完成。

**范围**　比较基点 `92eab65f` 与 `feat/marker-detection` 的 `51b80b54`。本次审查发现九项问题。第 1、2 项优先处理，均会让下载操作显示成功而在途记录仍指向旧 Torrent。

**约束**　跨重启的下载事实持久化在 `subscribe.db`。依赖同一前态的改动共用一个 Subscribe 写事务，下载器调用在事务外执行。默认远程读取并发为 1，读取间隔为 500 ms。使用本地夹具先验证公开行为，再修改实现。参见仓库 `AGENTS.md` 第 34、45、47–51、59–62 行。

## 1. 前一笔改投回滚时，更新尚未确认的后继投递

**复现**　同一订阅和链接依次投递 A、B、C。A 已完成，B 已结算，C 进入 `Submitting` 后等待下载器。此时回滚 B，再确认 C。Store 显示 C 为 `Submitted`，在途下载和单集工单的标题却都是 A。将 B 的回滚移到 C 确认之后，两处都正确指向 C。

- [x] 在 `crates/store/tests/download_operations/wanted_rollback.rs` 将暂存和确认拆成测试夹具的两个步骤，增加 `rolling_back_predecessor_preserves_staged_successor`。按上述顺序提交，使用 `load_pending`、`load_pending_info_hashes`、`load_wanted_history` 核对 C 的标题、哈希及工单。另跑一遍，在撤销 B 与确认 C 之间重新打开 Store。
- [x] 修改 `crates/store/src/download_operations/pending_settlement.rs` 的 `rollback_pending_for_operation_in_tx`。回滚 B 的同一事务既处理已生成的回滚快照，也处理相同订阅、链接且 `expected_prev_operation_id` 为 B 的 `pending_download_staging`。若 B 的前态为 A，更新 C 的期望状态和归属为 A。若前态为空，显式表达“期望链接不存在”，使 C 确认时能按该条件插入。
- [x] 在 `settle_pending_for_operation_in_tx` 覆盖“期望不存在”和“期望指定记录”两条路径。只在前态条件满足并成功写入时发布对应的工单。测试在 C 等待期间插入一笔独立的 D，确认 C 无法覆盖 D。再验收 A 原本不存在和重复撤销 B 两种顺序。

## 2. 重新准入已拒绝链接时，从重启点恢复新操作的归属

**复现**　已有拒绝记录 A，链接保有 A 的操作 ID 和哈希。`/search/admit` 重新投递同一链接时，旧行被改为活动行，B 无法绑定。模拟下载器已接受 B、HTTP 请求尚未收尾的进程重启，随后对账将 B 标记为 `Submitted`，但 pending 的提交时间为空，哈希仍为 A。

- [x] 在 `crates/api/tests/subscribe_hooks_and_admit/idempotency_retry/admit_presearch.rs` 添加 `readmitting_rejected_enclosure_recovers_new_hash_after_restart`。给 A 和 B 使用不同哈希，用本地下载器夹具控制接受时机并重开数据库。验收 B 的操作状态、已确认提交时间、队列中的 B 哈希，以及幂等重放后的远端任务数。沿用 `download_service_remediation/round14_pending_lifecycle.rs` 的重启快照方式。
- [x] 调整 `crates/api/src/admit.rs` 的 `record_manual_admit_pending` 与 `crates/store/src/download_operations/pending_settlement.rs` 的操作绑定。沿用 Store 已有的暂存与结算机制，将 B 的 ID、候选数据、A 的旧状态和归属一同登记；在 B 获得远端成功证据后按记录的前态发布。若并发操作已接管该链接，保留该操作的归属。
- [x] 在远端明确拒绝 B 时验证 A 的终态和哈希恢复。再覆盖没有 A 的首次投递、B 结算后重复对账，以及发布前已有另一笔投递接管链接。

## 3. 原样重放手动投递时恢复首次评分

**复现**　通过 `/downloaders/submit` 将评分为 80 的 Torrent 投递到订阅。把同一过滤原子的优先级改为 9，清理该链接的在途记录，原样重发请求。下载器仍只有一次投递，但新建在途记录的评分由 80 变为 9。任务列表直接显示此值。

- [x] 在 `crates/api/tests/subscribe_hooks_and_admit/idempotency_retry/target_prefs.rs` 的同类 HTTP 夹具增加 `manual_replay_restores_original_pending_score`。验证初始值为 80、当前过滤器会得到 9、重建后仍为 80。再用新键执行独立投递，确认新操作按当前过滤器算分。
- [x] 在 `crates/api/src/download_service/mod.rs` 为首次已接受的手动操作保存实际进入 `SubmittingPendingSeed` 的 `score`。可复用同库的操作回执机制，用带类型的手动回执保存重建所需的 Torrent 及评分。首次结算与重启对账使用同一份持久化数据。
- [x] 在 `crates/api/src/http/downloaders/submission_idempotency.rs` 将原始评分传给 `ensure_replayed_pending`。补建时使用首次回执的评分。覆盖 pending 仍存在、pending 已清理、进程重启三种情况，并断言已有的更新工单仍归其当前所有者。

## 4. 拒绝同键修改已投递 Torrent 的大小

**复现**　首次提交 4,096 字节，清理其在途记录，然后仅将请求中的 `size_bytes` 改为 8,888,888 并复用原键。接口返回 200，远端仍只有一笔下载，但恢复的在途记录已变成 8,888,888 字节。手动摘要遗漏了这个字段，重建又读取了重放请求的 Torrent。

- [x] 在 `crates/api/tests/subscribe_hooks_and_admit/idempotency_retry/target_prefs.rs` 增加 `manual_same_key_rejects_changed_torrent_metadata`。分别验证 pending 存在及已清理时，更改大小均返回现有的 `400 downloader.add_failed`。失败请求应保留已有行或保持空队列。随后原样重放，大小应恢复为 4,096。
- [x] 在 `crates/api/src/download_service/helpers.rs` 的 `compute_manual_request_digest` 对影响已持久化 Torrent 的手动输入使用明确字段和边界的编码。把 `size_bytes` 纳入摘要，并对同样写入 pending 的 `torrent_id`、`publish_time` 做逐字段测试。可复用第 3 项的原始回执补建 pending，以首次接受的数据为准。

## 5. 手动投递的保存路径在摘要、下载器和回执中使用同一语义

**复现**　首次提交目录 `/media/a`，同键重放时在目录末尾追加一个空格。第二次返回 200，回执报告的目录带空格，下载器收到的唯一目标目录是 `/media/a`。摘要对非空路径调用了 `trim`，实际投递和 HTTP 回执则保留原字符串。

- [x] 在同一 HTTP 套件增加 `manual_same_key_distinguishes_verbatim_save_paths`。用 `/media/a` 与 `/media/a ` 作两次提交，断言同键变更返回 400，原样重放返回首次路径。使用独立新键和新链接验证有效目录名中的空格可以送达下载器。
- [x] 调整 `crates/api/src/http/downloaders/submission.rs` 的 `raw_save_path` 和 `helpers.rs` 的摘要编码。在现有语义下，全空白可作为未指定目录处理，有效路径保留其完整字符。手动请求身份取用户提供的路径，自动路由的映射结果仅用于实际投递。分别覆盖显式目录和自动路由，核对下载器选项及响应。

## 6. DNS 解析期间取消应及时释放远程读取名额

**复现**　在公开的 `capture_from_source` 入口注入一个阻塞的本地 DNS 解析。采样期限为 1.8 秒，解析开始后取消，约 1.88 秒后才返回 `Cancelled`，后续读取约 2.46 秒后取得名额。`DefaultResolver` 按整段超时等待，期间看不到 `WorkControl` 的取消。

- [x] 扩展 `crates/marker/tests/capture_diagnostics/remote_cancel.rs`。用可控制的本地解析夹具阻塞并发出“解析已开始”信号，此时取消第一项并排入第二项。沿用现有取消测试的 500 ms 响应上限，分别断言第一项在解析解除前返回 `Cancelled`，第二项在配置的冷却期后获得名额。
- [x] 在 `crates/marker/src/cancellable_http.rs` 的 `build_cancellable_agent` 注入能观察 `WorkControl` 和绝对截止时间的解析器。对一次主机查询只发起一次解析。若底层系统解析不能中断，使用有界的并发及队列来交付结果，取消后丢弃晚到结果。重复取消慢请求时，检查后台解析工作数量仍受限。
- [x] 加入成功、域名不存在、单纯超时、重定向到第二个慢域名四组对照，分别验证返回值和错误分类。

## 7. TCP 握手期间取消应及时关闭正在连接的套接字

**复现**　在本地进程夹具中让 TCP 握手保持进行中，采样期限同样为 1.8 秒。握手开始后取消，约 1.78 秒后才返回 `Cancelled`，排队读取约 2.38 秒后取得名额。连接前的取消检查无法打断已经进入的 `TcpStream::connect_timeout(addr, rem)`。

- [x] 在远程采样的公开用例中单独控制连接阶段，解析立即成功，连接开始后保持未完成。断言调用在夹具解除前返回 `Cancelled`，其后读取可按默认间隔准入。成功、拒绝后尝试下一地址、仅超时三种结果分别覆盖。
- [x] 在 `crates/marker/src/cancellable_http.rs` 的 `CancellableTcpConnector::connect` 为当前地址建立一个非阻塞连接。沿用现有 20 ms 检查间隔等待连接就绪，每轮检查取消和剩余时间。就绪后读取连接错误，确认成功再交给 TLS 或 HTTP。取消时关闭未完成的套接字。多个地址共用一次请求的绝对截止时间。

## 8. 保存人工标记期间保护草稿

**复现**　将片头起点设为 15 秒并保存，在响应到达前仍可改为 20 秒。实测请求已发送 15,000 ms，页面输入框却显示 20，随后成功回执关闭表单并提示已保存，刚输入的 20 秒丢失。

- [x] 扩展 `web/test/marker-standalone-control.test.mjs` 的真实组件用例，延迟保存响应。在请求未完成时验证四个时间输入框和“锁定人工标记”均不可编辑，且提交体中的值等于表单最后一次可编辑的值。
- [x] 在 `web/components/library-item/marker-edit-form.tsx` 用同一保存状态禁用这些控件，例如用 `fieldset` 统一设置 `disabled`。沿用 `marker-control-panel.tsx` 当前的成功提示及关闭行为。失败时保留草稿并重新启用编辑，再提交应发送修改后的值。

## 9. 队列状态重新确认后清除过期警告

**复现**　暂停请求和随后的确认读取都返回 503。下一次正常轮询成功后，队列徽标、操作按钮和重试按钮都已更新，页面仍显示“队列状态待确认”。`applyQueueStatus` 只清除 `statsErrorRef` 标记的错误。

- [x] 在 `web/test/marker-standalone-control.test.mjs` 将 `FingerprintSettingsCard confirms paused state…` 延长一个轮询周期。分别返回已暂停和已恢复，断言按钮、徽标和警告一致。再触发一次独立的设置保存错误，确认成功获取队列状态时该错误仍可见。
- [x] 修改 `web/components/fingerprint-settings-card.tsx`，为“队列状态待确认”保留明确的错误来源。接受当前请求序号的权威状态时，一次更新 `statusUnconfirmed`、警告和队列；继续按请求序号忽略过期轮询。

## 验收命令

审查时在 `51b80b54` 上运行了下列定向测试，Store 下载操作 34 项、API 下载恢复 32 项、API 订阅准入 30 项、远程 HTTP 取消 1 项、Web 标记控制 30 项，共 127 项通过。上述边界条件使用独立的 Store、HTTP、组件或本地故障注入用例验证。远程耗时是夹具观测值。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p store --test download_operations -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 download_service_remediation -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 subscribe_hooks_and_admit -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p marker --test capture_diagnostics remote_redirect_deadline_and_in_flight_http_cancel_work_promptly -- --test-threads=4
python3 scripts/with-build-lock.py pnpm --dir web exec node --test test/marker-standalone-control.test.mjs
```

实施后将新增回归用例纳入对应目标，再执行格式、前端类型检查与全量 Rust 验收。

```sh
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py pnpm --dir web typecheck
python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast
```
