# 第 26 轮标记检测发布与任务准入修复方案

> 实施时使用 Superpowers `executing-plans` 或 `subagent-driven-development` 逐项执行。每项先写失败测试，验收通过后勾选。

**目标**　显式云端同步保留已有的高可信标记。重新检测请求只能复用有能力完成请求的任务，任一目标冲突时不给用户返回部分成功。

**架构**　云端同步在请求前筛选来源，在 Library 写事务里做最终校验。整季与单集共用持久单元的判断。多版本单集检测一次决定所有文件的准入，提交成功后才派发任务。

**技术栈**　Rust、axum、Tokio、SQLite、现有 ProbeManager 和本地 TheIntroDB 桩。

**依据**　审查 `92eab65fba45ef0ff3a158dab955796bee93e4b0..d2243f76`。参见 [标记优先级与云端发布](../../design/marker-optimization.md#theintrodb-云端来源)、[标记 API](../../api-contracts/self.md) 和 [仓库规则](../../../AGENTS.md#硬性规则)。

## 共同约束

- 正式标记按 `(file_id, FileVersion, UnitKey)` 隔离。保留现有版本、时长、TMDB 绑定、Library 生命周期和人工锁校验。保持探测默认值、暂停豁免与 `skipped_multi_unit` 语义。
- 复用 `crates/api/tests/marker_standalone_control/`，由 `api_suite_4` 加载。先用下列命令将 `round26_` 换成各项用例名，检查首次失败对应所述行为。修改后重跑同一用例，按项在当前分支提交。回环桩只绑定本机。
- 读取源版本、文件访问和排队都在实际 writer 外完成。事务里只做一致性校验和持久化。任何失败都应保留现有错误映射。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 round26_ -- --test-threads=4
```

## 重点复核

| 输入 | 可观察结果 | 任务 |
| --- | --- | --- |
| 已有未锁定声纹片头、片尾，上游只有片头 | 两段、来源、更新时间都保持 | 1 |
| 只有旧云端标记，查询期间没有并发变化 | 可刷新，计入更新数 | 1 |
| 整季元数据仍在采集，声纹交接已取消 | 返回冲突，旧任务终止后能创建新任务 | 2 |
| 同季部分单元已成功，其余仍正常运行 | 复用同一任务，避免重复采集 | 2 |
| 同集多版本中一个文件被普通探测占用 | 返回冲突，其他文件没有新增任务 | 3 |

## 1. P1　云端同步保留本地正式标记

**位置**　`crates/api/src/http/marker_control/cloud.rs::run_theintrodb_only` 与 `crates/store/src/library/markers/connection.rs::put_cloud_marker_checked`。现状只比较读写两个时点的快照，未锁定的本地标记只要一直没变就会被整行覆盖。

- [x] 在 `review_fixes/cloud_sync/concurrent_publish.rs` 增加 `round26_cloud_preserves_preexisting_local_marker`。复用 `put_concurrent_marker`，在发起请求**之前**写入未锁定的 `fingerprint` 或 `chapter`，片头 20–50 秒、片尾 7050–7180 秒。电影时长 7200 秒，本地桩返回匹配时长、片头 1–90 秒、`credits: []`。调用 `POST …/markers/detect`，请求体 `{"mode":"theintrodb_only"}`。
- [x] 运行失败用例。检查当前 `updated_episodes` 为 1，来源变成 `theintrodb` 且片尾丢失。目标为 200、更新数 0，重新读取两段、来源、锁、更新时间均保持原值。
- [x] 在 `crates/store/src/library/markers.rs` 为现有标记定义可共享的 `StoredFileMarker::allows_cloud_refresh(&self) -> bool`。对已存在的行只允许未锁定的 `theintrodb` 记录直接刷新，缺行可首写。在 HTTP 循环发起请求、清除负缓存之前跳过受保护的目标。
- [x] 在 Store 事务内完成现有绑定与快照核对后再次应用该判断。受保护时返回 `Ok(false)`，跳过 UPSERT 和截图更新。保持普通标记写入和手动编辑的语义。补充 `docs/api-contracts/self.md` 中显式同步的跳过条件。
- [x] 验证空记录首写、旧云端 5–45 秒刷新为 8–55 秒、查询期间新发布本地结果、换源 409。运行 `cloud_sync` 和 `theintrodb_only` 测试后提交本项。

## 2. P2　整季重试识别已取消的声纹交接

**位置**　`crates/api/src/probe_manager/refresh.rs::persist_marker_refresh_job`，参照 `crates/api/src/probe_manager/fingerprint_control.rs` 的单集复用逻辑和 `crates/store/src/probe_tasks.rs::ProbeJobUnit`。

- [x] 在 `review_round2/episode_admission/handoff_cancel.rs` 增加 `round26_season_retry_after_cancelled_handoff`。复用已有单集用例的单集季和可暂停的 tracks 探针，检测请求改为 `{"season":1,"mode":"recapture"}`。确认普通重复请求复用同一 ID，再在元数据阶段取消该集声纹，保持探针阻塞并重试整季。先保存响应，再释放探针，确保断言失败也能结束 worker。
- [x] 运行失败用例。当前重试得到 200 和旧 ID，旧任务随后取消且无采集。目标为 `409 markers.conflict`，旧任务完成后重试返回新 ID 并产生对应声纹尝试。
- [x] `create_probe_job` 未创建时，在现有事务中读同 scope 的活动任务和 `probe_job_units(&existing.id)`。按当前请求的 ledger 集合核对覆盖。未完成的目标必须满足 `can_satisfy_explicit_marker_request()`，已成功的目标可复用本批结果。缺少目标、已取消交接或目标已失败时返回 `RefreshPersistErr::Conflict`。读取错误继续向上返回。
- [x] 检查两集正常任务，一集成功一集运行时重复请求应复用。另测两集仅一集取消、整季取消、不同 Library 的同名季。回归 `handoff_cancel` 和 `mixed_batch_cancel`，确认不误伤普通元数据任务后提交。

## 3. P2　多版本单集检测统一准入

**位置**　`crates/api/src/http/marker_control/detect.rs::enqueue_rows_on_probe` 和 `crates/api/src/probe_manager/fingerprint_control.rs`。当前每个版本单独提交，任一新建或复用结果都会遮住其他版本的冲突。

- [x] 在 `review_round2/episode_admission.rs` 同目录的 `episode_admission/round26_batch.rs` 新增 `round26_episode_batch_conflict_is_atomic`，通过父模块 `#[path = "episode_admission/round26_batch.rs"] mod round26_batch;` 登记。复用 `plain_media_probe_conflicts_with_episode_recapture`。先让 A 的普通媒体信息探测停在 tracks 阶段，再插入同集 B。请求 `{"season":1,"episode":1,"mode":"recapture"}`，省略 `file_id`。
- [x] 运行失败用例。当前返回 200 且 B 获得新任务。断言 409、B 无新增检测任务，释放 A 后原任务正常结束。交换两个文件的排序重复验证，再测 B 已有可复用任务，要求保留 B 的原任务。
- [x] 在 ProbeManager 增加 `enqueue_episode_marker_batch(&self, units: Vec<ProbeUnit>, reuse_cache: bool) -> MarkerDetectEnqueue`。按已有 `file_id` 顺序在事务外准备每个目标的源版本、缓存和任务参数。复用单集当前的派发逻辑。
- [x] 将 `persist_single_episode_marker_job` 的事务内逻辑提成接受当前连接的内部操作。用一次 `library_write_with_error` 加 `with_write_tx` 处理整批，逐文件记录复用 ID、新建 ID 与待取消的休眠单元。复用已有任务属于正常结果，任一冲突或写错回滚整批，包括对休眠任务的修改。
- [x] 事务成功后才清除失败缓存、处理被替代的任务、设置暂停豁免和派发。HTTP 返回首个新建 ID，全部复用时返回首个复用 ID。验收混合新建与复用、全部复用、单文件指定和第二个目标失败，检查没有多余排队或取消。运行 `episode_admission` 后提交。

## 最终验证

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 marker_standalone_control -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p store --lib marker -- --test-threads=4
python3 scripts/with-build-lock.py cargo fmt --all -- --check
```

本轮所有实施任务完成后按仓库约定统一执行一次全量回归。记录失败用例修复前后的 HTTP 状态、任务 ID 和正式标记，确认没有提高远程读取并发或缩短读取间隔。
