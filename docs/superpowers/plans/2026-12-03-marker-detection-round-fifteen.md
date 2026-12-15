# 片头片尾检测分支第十五轮修复方案

> 实施时使用 `superpowers:executing-plans` 或 `superpowers:subagent-driven-development`。每项先在公开入口复现，再修改生产代码。

**受审版本**　`feat/marker-detection` 的 `920640bc162ff42bf9d547e86f531844cb455e4d`，比较基点为 `92eab65fba45ef0ff3a158dab955796bee93e4b0`。

**目标**　保留已入库和已拒绝的订阅记录，让手动提交重放遵守写准入并能取回原回执，让作品详情只显示当前文件版本的检测结果。

**架构**　下载操作和待下载记录同属 `subscribe.db`，可以在同一事务内确认归属和更新状态。探测单元在 `library.db` 记录所处理的文件版本。验证使用 Axum 路由、临时 SQLite 和本地 Transmission 测试服务。[存储设计](../../adr/0008-sqlite-system-of-record.md) · [探测设计](../../design/remote-media-probing.md)

**实施约束**　远端请求在数据库事务外执行。API 前台写在取得目标 writer 后复查准入，等待预算为 1 秒。新增 API 测试通过已注册的 `download_service_remediation` 或 `marker_standalone_control` 模块接入。普通测试经构建锁运行，每组 `-j4`、`--test-threads=4`。每项通过对应定向测试后在当前分支独立提交。[仓库约定](../../../AGENTS.md)

## 1. 强制重投失败时保留原来的订阅记录

**实测**　手动投递成功后，将该 enclosure 标为 `imported`。让下载器返回同 hash、归属他人的任务，用新键和 `force=true` 重投。接口返回 `400 existing_foreign`，原来的 `imported` 行消失，活动行也为零。以 `rejected` 为起点重复，两类记录都变为零。后者会让自动订阅失去跳过该资源的依据。

- [x] 在 `crates/api/tests/download_service_remediation/round15_pending.rs` 添加参数化用例 `failed_force_keeps_previous_terminal_pending`，通过 `crates/api/tests/download_service_remediation.rs` 注册。复用 `round14_pending_lifecycle.rs` 的带标签 Transmission 夹具，首次提交后清除远端归属标签并更换远端任务实例 ID。分别保存原行状态、时间和 hash，再发起新请求。
- [x] 运行该用例，确认冲突响应正确、历史记录条数断言失败。验收断言包括以下三项。

  ```rust
  assert_eq!(status, StatusCode::BAD_REQUEST);
  assert_eq!(store.load_pending_state(sub_id, previous_state)?.len(), 1);
  assert!(store.load_pending(sub_id)?.is_empty());
  ```

- [x] 修改 `crates/store/src/download_operations/pending_settlement.rs`、`operations.rs` 与 `crates/store/src/schema/v1/subscribe.sql`。已有终态时，在进入 `Submitting` 的同一个事务内按新 `operation_id` 暂存投递数据和观察到的原记录标识，保留原终态行。已有活动占位和首次投递继续走对应的归属校验。暂存数据需能在进程重开后独立完成结算。
- [x] 在线确认或重启对账得到 `Submitted` 时，仅在原记录仍匹配所观察的状态和归属时将新投递发布为活动行。普通拒绝或确定失败时丢弃该次暂存。结果未知时留给下一次对账。晚到的旧操作不得覆盖更新的操作。
- [x] 增加三个对照：远端新建成功后恰有一条已确认活动行；进程在 `Submitting` 时退出后对账得出远端缺失，原终态仍在；失败后重放第一笔成功请求，活动队列仍为空。确认拒绝列表仍包含原来被拒绝的 enclosure，再提交本项。

## 2. 在线请求收尾时保留并发 Transfer 的入库结果

**实测**　在回环下载器接单时占住订阅 guard，放行下载器回复，等 Store 将占位确认为已提交。在同一 guard 内执行生产的 `mark_pending_imported`，再放行原 HTTP 请求。请求返回 200，但活动行从零变为一，已入库行从一变为零。下轮 Transfer 会再次枚举该文件。

- [x] 在 `round15_pending.rs` 添加 `manual_response_preserves_concurrent_import`。用已有 `torrent-add` 屏障控制远端回复，通过 `load_pending` 观察 `submitted_at.is_some()` 后完成入库，再释放 guard。这个顺序覆盖在线首次请求的收尾，与已覆盖的同键重放分别断言。

  ```rust
  assert_eq!(submit_status, StatusCode::OK);
  assert_eq!(store.load_pending_state(sub_id, "imported")?.len(), 1);
  assert!(store.list_all_pending_routed()?.is_empty());
  ```

- [x] 在 `crates/api/src/http/downloaders/submission_idempotency.rs` 的 `persist_or_rollback_pending` 移除成功后可无条件激活 enclosure 的第二次 upsert。由 `download_operations` 的成功结算确认该操作的占位。HTTP 收尾仍需检查订阅配置并记录成功投递的工单历史；如果还需补写缺失记录，复用有归属和终态判断的 Store 写入。上述终态分支返回原下载回执。
- [x] 为 `rejected` 增加同顺序对照，检查本操作获得的远端任务仍只有一个。再运行普通首次提交、`Unknown`、配置变更回滚及显式新键重投成功的用例。验证工单仍有抓取时间和标题，再提交本项。

## 3. 手动提交重放在取得 Subscribe writer 后复查写准入

**实测**　成功投递后移除待下载行，使同键重放进入补录。先占住 Subscribe writer，再发送重放；等待期间关闭维护写门并释放 writer。当前返回 200，并写入一条活动记录。该顺序下应返回 503 和 `Retry-After`。[仓库写准入约定](../../../AGENTS.md#关键位置)

- [x] 在 `round15_pending.rs` 新增 `manual_replay_rechecks_write_admission`，复用 `crates/api/tests/support/writer_hold.rs` 和 `crates/api/tests/write_admission.rs` 的并发测试做法。在重放已进入写路径、尚未取得 writer 时关闭 `state.write_gate()`。必要时在测试夹具增加一个进入写路径的同步信号。读出响应和活动队列。

  ```rust
  assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
  assert_eq!(headers.get("retry-after").unwrap(), "1");
  assert!(store.load_pending(sub_id)?.is_empty());
  ```

- [x] 修改 `crates/api/src/http/downloaders/submission_idempotency.rs` 的 `ensure_replayed_pending`。该函数已在 blocking worker 上运行，用 `http::store_wait::with_foreground_store` 包住补录和关联的工单写入，沿用其锁后准入与响应映射。网络查询和请求摘要计算放在此写作用域之外。
- [x] 释放维护门后以同键再试，应得到 200、一条活动记录和原来的远端任务。再覆盖等待期间实例转为只读时返回 `409 instance.read_only`，验证拒写时工单历史也未变化，然后提交。

## 4. 同键重放按原请求识别自动选择的下载器

**实测**　请求省略 `downloader_id`，订阅把下载投到 A。将订阅的下载器改为 B，重发完全相同的请求体和 `Idempotency-Key`。远端仍只有一个任务，但接口返回 400，提示幂等键被用于不同请求。重放把当前路由 B 计入摘要，首次提交记录的是 A。

- [x] 在 `crates/api/tests/download_service_remediation/round15_replay_routing.rs` 添加 `manual_replay_survives_routing_change`，并通过 `download_service_remediation.rs` 注册。首次提交省略下载器，待回执成功后用 `Store::update_subscribe` 更换路由，再重放同一 body。断言返回 200、待下载行指向 A、B 的测试服务没有新增任务。
- [x] 在 `crates/api/src/http/downloaders/submission.rs` 保留原始请求的显式下载器选项；在 `submission_idempotency.rs` 和 `crates/api/src/download_service/{helpers,mod}.rs` 对齐首次受理与重放使用的请求摘要。摘要应区分省略下载器、显式 A 和显式 B。自动选择的下载器及路径映射是执行结果，首次受理后由操作记录保存。对于 `auto_route`，摘要采用请求中的原始目标路径和模式，避免重新映射后的路径改变同键判断。
- [x] 重放时从已受理操作读取实际下载器；请求当前的身份和订阅权限仍须检查。用同键把显式 A 改成显式 B 应继续报冲突。增加对照，分别修改订阅路由和系统默认下载器，原始请求省略下载器时都应取回原回执。
- [x] 运行下载器路由、同键不同请求、强制提交和回滚后重试用例，确认 A 与 B 的远端任务数，再提交本项。

## 5. 当前文件不继承前一版本的检测失败

**实测**　版本 1 的显式重采在 metadata 阶段失败，`GET …/markers?season=1` 显示 `decode-v1`。用 `replace_file_source` 在同一 `file_id` 上登记版本 2。版本 2 尚未检测，GET 已返回新版 `file_version`，同时仍返回版本 1 的 `job_id`、`status="failed"` 和错误。失败单元没有 `detection_outcome_json`，当前查询会跳过版本匹配。

- [x] 在 `crates/api/tests/marker_standalone_control/round15_version.rs` 添加 `replacement_does_not_inherit_unversioned_failure`，通过 `crates/api/tests/marker_standalone_control.rs` 注册。复用 `round12_version_diagnostics.rs` 的文件替换和 metadata 失败夹具。覆盖同版可见、换版无检测、启动新版检测后可见三个时点。

  ```rust
  assert_eq!(old_row["detection"]["error"], "decode-v1");
  assert_ne!(new_row["file_version"], old_row["file_version"]);
  assert!(new_row["detection"].is_null());
  ```

- [x] 修改 `crates/store/src/schema/v1/library.sql` 和 `crates/store/src/probe_tasks/connection.rs`。在创建单元的事务内把目标 `file_revision`、`source_version` 与 `file_id` 一起保存。metadata 向 fingerprint 移交时继承原单元的版本。检查 `crates/store/src/probe_analysis/reconcile.rs` 的分析单元插入路径，让它使用已校验的参与文件版本。
- [x] 修改 `crates/store/src/probe_tasks/fingerprint_control.rs` 的 `latest_probe_unit_for_ledger_version`。先按单元的文件身份匹配，再按活动状态和创建顺序选择尝试。保留同版失败与取消的错误，以及纯媒体信息刷新的过滤。读取到带声纹结论的 JSON 时仍校验结论本身的版本。
- [x] 重跑同版失败、取消、活动任务、同集多文件与有旧声纹结论的换版测试。额外验证只变 revision、只变 source version 和重开 Store 后查询。新版文件应能正常显示自己的失败。完成后提交。

## 回归与交付

本轮在受审提交上运行了既有下载 API 23 项、标记 API 53 项、Web 标记 29 项，全部通过。另在仓库外链接当前分支的生产 crate，用上面的 HTTP、Store 和回环下载器夹具运行六个失败用例；第一项分别验证了两种历史终态。修复时将这些行为纳入正式套件。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 download_service_remediation -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 marker_standalone_control -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p store -- --test-threads=4
python3 scripts/with-build-lock.py pnpm --dir web exec node --test test/marker-standalone-control.test.mjs
python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast
```
