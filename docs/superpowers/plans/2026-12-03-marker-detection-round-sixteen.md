# 片头片尾检测分支第十六轮修复方案

> 实施时可使用 `superpowers:executing-plans` 逐项执行。每项从公开入口的失败用例开始，完成该项验收后在当前分支提交。

**受审版本**　`feat/marker-detection` 的 `a350ceacd8eb3ef01e2573b3e17304591e6dea22`，`origin/main` 的比较基点为 `92eab65fba45ef0ff3a158dab955796bee93e4b0`。

**目标**　让订阅跟踪实际接单的下载器，让重启后的工单历史与在线提交一致，让同键重试取得原回执并保留用户最近的目录选择，让标记诊断准确说明为何保留旧片尾。

**架构与约束**　下载操作、待下载记录和工单历史都在 `subscribe.db`，可复用同一个事务。分类偏好在 `app.db`，应由首次受理请求单独更新。远端调用放在数据库写事务外。验证使用 Rust、Axum 路由、临时 SQLite、回环 Transmission 和现有声纹测试引擎。[存储设计](../../adr/0008-sqlite-system-of-record.md) · [探测设计](../../design/remote-media-probing.md) · [仓库写入与测试约定](../../../AGENTS.md)

## 1. 强制改投成功后，把待下载记录切到实际接单的下载器

**复现**　同一订阅、同一 enclosure，先正常投给 A。再以新 `Idempotency-Key` 和 `force=true` 显式指定 B。两次均返回 200，A、B 各有一个任务，但 `load_pending` 中唯一活动行的 `downloader_id` 仍是 A。订阅任务列表继续按 A 匹配，B 的进度无法反映到该记录。

- [x] 在 `crates/api/tests/download_service_remediation/round15_replay_routing.rs` 复用双下载器夹具。第二笔响应后断言恰有一条已确认活动记录，归属为 B，并断言两台下载器的任务数均为一。在受审版本运行该测试，确认归属断言失败。
- [x] 从 `crates/api/src/http/downloaders/submission.rs` 把显式强制重投的意图传给 `crates/api/src/download_service/mod.rs` 创建的 `SubmittingPendingSeed`。在 `crates/store/src/download_operations/{types,pending_settlement}.rs` 区分首次占位、已确认活动行的显式替换、已有终态的重投。对已确认的 A，在进入 `Submitting` 的同一事务内按 B 的操作 ID 暂存新数据及所观察的 A 的状态和操作归属。
- [x] 在 `settle_pending_for_operation_in_tx` 确认 B 后，用条件更新原行的操作 ID、下载器、hash、投递时间及进度。用受影响行数判断原行是否仍归 A，防止迟到确认覆盖并发入库或后一次改投。B 明确失败时丢弃本次暂存，结果未知时保留暂存以便重启对账。
- [x] 用相同夹具覆盖 B 拒绝、B 接单后重启、等待 B 期间 A 已入库三种顺序。分别验证归属仍是 A、归属成为 B、原行仍为 `imported`。两台远端的原有任务都可用于核对所有权。

## 2. 重启确认手动投递时，一并保存工单的抓取时间和标题

**复现**　回环下载器已接单、HTTP 回复尚未发出时，取数据库一致快照。从快照启动并完成对账，操作为 `Submitted`，待下载记录也已确认。再次使用同键提交后，S01E01 的 `load_wanted_history` 仍没有记录。订阅详情的 `wanted[].grabbed_at` 和 `grab_title` 都从这份历史读取。

- [x] 扩展 `crates/api/tests/download_service_remediation/round14_pending_lifecycle.rs` 的 `submitting_crash_snapshot_recovers_confirmed_subscribe_pending`。对账完成后、HTTP 重放后分别读取历史，通过 `GET /api/v1/subscriptions/{id}` 核对对应集的抓取标题与时间。对照在线完成的同一笔操作。
- [x] 在 `crates/api/src/http/downloaders/submission_idempotency.rs` 构建投递数据时，沿用 `Release::covered_episodes()` 生成季集键，空集合沿用电影或单集的现有键。让重启可从已持久化的本次操作数据恢复相同的键与原始 Torrent 标题。
- [x] 在 `crates/store/src/download_operations/{operations,pending_settlement}.rs` 结算本次手动投递时，在同一 Subscribe 事务内确认 pending 和写入工单历史。复用 `crates/store/src/subscribe_wanted/connection.rs` 的连接级写入，沿用该操作持久化的 `submitted_at`。对写入错误回滚；对未确认、已回滚或已失去归属的操作保留相应工单状态。同步检查 HTTP 后置回滚分支，确保它撤销本笔投递独有的记录。
- [x] 将在线 HTTP 收尾和重放中的历史副作用收拢到上述结算逻辑。增加多集 Release 和同集先后两笔投递的对照，验证每集都有抓取记录，重复对账或重放旧操作后仍保留新投递标题及既有时间语义。

## 3. `/search/admit` 在重新搜索站点前识别已受理的请求

**复现**　启用站点，第一次 `POST /api/v1/search/admit` 成功后，让同一站点的搜索页变空。相同请求体和同一键从 200 变为 `400 torrent.missing`。在首次成功后禁用站点也得到同样结果。两个场景中第一次投递都已经受理。

- [x] 在 `crates/api/tests/subscribe_hooks_and_admit/idempotency_retry.rs` 使用可切换结果的 `indexer::Fetcher`。保存首次成功回执，移除搜索结果后重放。断言状态及回执中的 `subscribe_id`、`title`、`enclosure`、`score` 一致，远端仍只有一个任务。同一时点换新键应得到 `torrent.missing`。
- [x] 修改 `crates/api/src/admit.rs` 和 `crates/api/src/admit/replay.rs`。先解析订阅、检查当前访问与库状态，再用受理主体、`admit-http` 键和原始请求摘要查操作。摘要取类型化的 `subscribe_id`、`enclosure` 和显式 `release` 覆盖字段。首次受理与重放共用这份摘要；站点返回的标题、打分和自动路由属于首次执行结果。
- [x] 在操作首次受理时，持久化产生回执及修复 pending 所需的最小数据，包括首次打分、Torrent 和已应用的 Release 覆盖。复用 `crates/api/src/download_service` 的受理与回滚状态判定，在 `crates/store/src/download_operations` 与 `crates/store/src/schema/v1/subscribe.sql` 补足缺失字段。对活动操作可从其数据直接响应，对已回滚操作沿用现有再受理流程。保留首次查找与真正受理之间的并发去重。
- [x] 加入同键改 `release`、更换 enclosure、站点仍有结果但分数变化，以及进程重启后的重放。验证冲突沿用既有错误契约，合法重放保留首份回执，首次请求仍经过站点搜索和过滤。

## 4. 重放旧提交时保留分类目录的最新选择

**复现**　对 `movies` 分类用键 A 提交到 `/old`，用键 B 将另一个 Torrent 提交到 `/new`，然后重放 A。三次均为 200。持久化的分类目录依次为 `/old`、`/new`、`/old`，下一次打开投递界面会选回旧目录。

- [x] 在 `crates/api/tests/subscribe_hooks_and_admit/idempotency_retry.rs` 以真实路由完成上述三次请求。在 B 成功后保存 `GET /api/v1/downloaders/target-prefs` 中完整的 `movies` 对象；重放 A 后断言该对象完全相等，包括 `save_path` 和 `updated_at`，并核对两个 Torrent 均仅投递一次。
- [x] 在 `crates/api/src/download_service/mod.rs` 从 `accepted.replayed` 将是否新受理传回调用者。需同时表达已完成操作和仍在执行的操作被重用两种情况，`replayed_in_flight` 仅覆盖后者。保留它对 pending 收尾行为的现有效果。
- [x] 在 `crates/api/src/http/downloaders/submission.rs` 让 `SubmissionDelivery::run` 返回实际下载器和是否应保存偏好。`finish_manual_submission` 只在新请求成功时写偏好，两种重放均返回各自下载回执。既有 `PUT /api/v1/downloaders/target-prefs/{category}` 的人工选择也应经得住旧提交重放。
- [x] 使用屏障使两个同键请求并发受理，验证只有首次受理有权更新偏好。再覆盖先提交 A、手动改目录、重放 A 和首次失败三个场景，通过偏好 GET 核对结果。

## 5. 区分片尾采样覆盖不足与已确认无匹配

**复现**　用 `strict_no_match_clears_only_covered_outro` 的同季声纹夹具运行检测，再访问 `GET /api/v1/libraries/{id}/items/{media_id}/markers?season=1`。完整覆盖旧片尾时，`status=no_match` 且标签为“无匹配片段”。旧片尾在窗口外时，标记得以保留并返回 `status=uncertain`、`decision=no_match`、原因 `previous_interval_outside_complete_capture`，标签仍为“无匹配片段”。

- [x] 扩展 `crates/api/tests/marker_kind_publication/merge.rs` 中上述用例。用同一 Store 建立 Axum 路由，按 `file_id` 读取 `detection.outro`，分别核对完整覆盖和覆盖不足的标签，并断言后一场景仍返回原片尾起止时间。
- [x] 修改 `crates/api/src/http/marker_control/render.rs` 的 `reason_label_zh`。以每类标记最终发布的 `status` 决定“已验证”或“无匹配片段”，再按 `reason` 解释未决结果。对 `previous_interval_outside_complete_capture` 返回“采样未完整覆盖原标记，保留原标记”。保留 JSON 的原始 `decision` 供诊断使用。
- [x] 运行两个覆盖方向的测试，再运行标记控制套件，检查当前文件版本、片头正常验证、无旧区间时确定无匹配的响应。

## 验收命令

先对相应模块运行下列命令，使新增的业务断言在修改前失败、修改后通过。第 1、2 项共用结算代码，先完成第 1 项的归属判定。第 5 项可独立验证。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 download_service_remediation -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 subscribe_hooks_and_admit -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test marker_kind_publication strict_no_match_clears_only_covered_outro -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 marker_standalone_control -- --test-threads=4
python3 scripts/with-build-lock.py cargo nextest run --build-jobs 4 --test-threads 4 -p store
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast
```

审查时在受审版本运行的定向套件为 `download_service_remediation` 27 项和 `marker_standalone_control` 54 项，均已通过。独立复现用例覆盖上面五项缺陷，其中第 3 项在站点保持启用和首次成功后禁用两种条件下均复现。以上验收命令供修复实施时执行。
