# 片头片尾检测分支第十七轮修复方案

> 实施时使用 `superpowers:executing-plans` 逐项执行。每项先复现业务断言，再修改实现，最后在当前分支单独提交。

**受审范围**　`origin/main` 的 `92eab65f` 至 `feat/marker-detection` 的 `ddb56162`。

**目标**　使订阅回滚能恢复原任务及对应集的工单，重放能保留首次提交时间，远程采样能识别文件末尾，标记表能解释保留旧区间的原因。

**实施约束**　前三项使用 Rust、Axum、回环下载器和临时 SQLite。待下载记录、下载操作与工单历史共用 `subscribe.db`，在一个 Subscribe writer 的事务内处理相关写入。远端调用放在事务外。采样用现有远程读取闸门，默认并发 1、间隔 500 ms。前端测试渲染实际 React 组件。[存储设计](../../adr/0008-sqlite-system-of-record.md) · [标记的发布与保留语义](../../design/marker-optimization.md) · [仓库约定](../../../AGENTS.md)

## 1. 改投回滚时恢复原下载器的待下载记录

**复现**　同一订阅、同一 enclosure 先成功投给 A。用新键和 `force=true` 投给 B，在 B 的 `torrent-add` 已接单、回复尚未送达时更改订阅的下载器配置。放行后，API 返回 `409 subscription.changed`。实测 A 上仍有一个任务，`load_pending` 却返回零行。

- [x] 在 `crates/api/tests/download_service_remediation/round15_replay_routing.rs` 复用双下载器及 `pause_after_add` 屏障。保存 A 的操作 ID、下载器、hash 和 `submitted_at`，执行上述顺序。先断言 HTTP 409，再断言订阅恢复为一条归属 A 的活动记录。
- [x] 修改 `crates/store/src/download_operations/pending_settlement.rs` 和 `crates/store/src/schema/v1/subscribe.sql`。B 替换 A 时留下按 B 操作 ID 索引的原记录快照，覆盖状态、归属、投递时间、进度及其他会被成功结算重置的字段。前一行由同一笔条件更新识别，快照与替换在同一事务内生效。
- [x] 在 `crates/store/src/subscribes/connection.rs` 的 `delete_pending_for_operation` 中处理回滚。若当前活动行仍属于 B 且有快照，恢复 A；首次投递没有原行时才删除。若期间已入库或被 C 接替，保留当前状态。让 `crates/api/src/http/downloaders/submission_idempotency.rs` 的在线收尾和启动对账使用相同的归属规则，并在操作最终完成后清理快照。
- [x] 增加 A 初始状态为 `imported` 的回滚、B 正常成功、C 已接替后的迟到回滚三组对照。对账重启后再次检查状态与时间；对已回滚的 B 重复执行清理，结果应相同。

## 2. 按操作和季集恢复工单历史

**复现**　订阅中已有 S01E01 的成功投递，稍后又有 S01E02 的待下载记录。为 S01E01 强制提交另一个 enclosure，触发投递后配置校验回滚。实测 S01E01 的 `grab_title` 变成 `CrashShow.S01E02`。用相同生产 SQL 和同秒时间戳作对照，回滚还会删除 S01E01 原有的抓取记录。原因是写入保留首次 `grabbed_at`，撤销却按秒级时间和标题识别所有者，随后从整个订阅选最新标题。

- [x] 在 `crates/api/tests/download_service_remediation/round16_wanted_settlement.rs` 加入上述双集场景。在回滚前保存两集的 `grab_title` 和 `grabbed_at`。回滚后用 `load_wanted_history` 及 `GET /api/v1/subscriptions/{id}` 核对每一集。另在 Store 测试固定时间戳，覆盖同一秒内连续投递和回滚。
- [x] 在 `crates/store/src/download_operations/pending_settlement.rs` 结算工单时，记录本次操作实际修改的 `(subscribe_id, season, episode)`、修改前的抓取字段及其归属。在 `crates/store/src/subscribe_wanted/connection.rs` 的有关写入口维护当前抓取归属。自动订阅写入、手动投递、多集 Release 均纳入判定。
- [x] 撤销时按操作 ID 和季集校验当前归属，仅还原这笔操作写入的字段。保留后续投递、搜索次数、拒绝原因和入库时间。对独占创建且没有其他活动的工单，才移除整行。与第 1 项的 pending 恢复共用 Subscribe 事务。
- [x] 验收四种顺序：不同集交错、同一集同秒连续投递、一个 Release 覆盖多集、回滚前已有第三笔成功投递。每个断言同时核对标题和时间；重复回滚应得到同样的工单。

## 3. `/search/admit` 重放补录时沿用首次提交时间

**复现**　成功投递后保留下载操作，移除 pending 行，再跨一秒发送相同请求体和键。HTTP 回执相同，远端始终只有一个任务，但新建行的 `submitted_at` 比首次投递晚一秒。实际延迟更长时，任务消失后的 15 分钟清理宽限也会从重放时重新计算。

- [x] 在 `crates/api/tests/subscribe_hooks_and_admit/idempotency_retry/admit_presearch.rs` 保存首次投递时间，移除 pending 后跨秒重放。断言 `after.submitted_at == before.submitted_at`、回执完全相同、远端任务数为一。
- [x] 修改 `crates/api/src/admit/replay.rs`。`replay_http_admit_if_present` 已经持有 `DownloadOperationRecord`，将其已确认的 `submitted_at` 传给 `ensure_replayed_admit_pending`，同时用于 `PendingDownload` 和 `ReplayedPendingInput`。已确认操作若缺失持久化时间，按记录异常处理；`Unknown` 仍以零时间戳表示待对账。无需更改首次提交 API。
- [x] 用受控时间的 Store 用例验证超过宽限的补录记录仍可按原截止时间清理。另测活动行已存在、原行已入库、操作仍为 `Unknown` 三种情况，核对原有状态并再次重放。

## 4. 将已读完整前缀后的 HTTP 416 识别为文件末尾

**复现**　同一份 52,065 字节的立体声 AAC/MKV，经 `.strm` 请求 1–7 秒窗口。回环服务器在 206 中声明总大小时采到 96,000 个 PCM 样本；把总大小改成 `*` 后，头部请求同样已读完整文件。接下来的 `bytes=52065-65535` 得到 `416` 和 `Content-Range: bytes */52065`，采样却报 `Decode`。

- [x] 在 `crates/marker/tests/capture_quantized/remote_laced.rs` 以同一 MKV 建立两个回环响应模式，控制 206 显示总长或 `*`，末尾均返回精确的 416 总长。走 `fingerprint::capture::capture_from_source`，断言两次远程结果均成功、样本数和 PCM 摘要相同。
- [x] 修改 `crates/marker/src/fingerprint/quantized/remote_http.rs` 的 `open_initial_head` 和 `fetch_range`。让续读知道调用者已实际读取至哪个偏移。收到 416 时，只有响应声明的总长与已验证的连续前缀末尾、当前游标一致，才更新 `file_size` 并返回已有前缀。之后照常解析 Matroska 头部。
- [x] 增加报错对照：416 缺 `Content-Range`、声明总长与游标不符、首次请求即 416 且没有已读字节。保留分段 206、截断响应、读取预算及取消的原有测试。

## 5. 标记表同时显示保留的区间和本次重检原因

**复现**　API 返回旧片尾 2,100,000–2,150,000 ms、本次 `outro.status=uncertain`，并给出“采样未完整覆盖原标记，保留原标记”。渲染 `MarkerEpisodesTable` 后，片尾单元格只有 `35:00–35:50`，管理员看不到保留原因。片头列使用同样的短路条件。

- [x] 在 `web/test/marker-standalone-control.test.mjs` 为真实组件传入这组服务端字段。按片尾单元格断言时间范围和原因均可见。片头设为 `verified`，同时断言片头列不出现片尾原因。
- [x] 修改 `web/components/library-item/marker-episodes-table.tsx`。片头和片尾分别显示本类已保存区间；有区间且本类 `status === "uncertain"` 时，在区间下展示该类的 `reason_label`。继续通过现有 API 字段区分无区间、检测中和多集单文件。该修复可直接使用当前 API 响应。
- [x] 对照已验证区间、片头未决但片尾已验证、无区间且无匹配三种响应。检查集号、时间、原因归属及编辑动作，以同一份组件测试覆盖这三个状态。

## 验收

现有定向测试在受审提交上全部通过，共 86 项，其中下载恢复 29 项、手动投递与准入 28 项、前端标记控制 29 项。上面各项的独立复现超出了这些原有断言。实施时将新增用例加入相应套件，再运行以下命令。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 download_service_remediation -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 subscribe_hooks_and_admit -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p marker --test capture_quantized -- --test-threads=4
python3 scripts/with-build-lock.py pnpm --dir web exec node --test test/marker-standalone-control.test.mjs
python3 scripts/with-build-lock.py pnpm --dir web typecheck
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast
```
