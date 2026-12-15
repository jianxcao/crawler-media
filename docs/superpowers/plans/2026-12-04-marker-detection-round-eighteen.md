# 手动投递回滚、幂等重放与本地标记检测修复方案

> 实施时使用 Superpowers 的 `executing-plans`，按下列复现、实现和验收步骤逐项完成。

**目标**　重叠回滚后恢复最后一笔有效投递，旧请求重放时保留当前工单归属，识别手动投递的分类变更，并消除本地整季检测中仅供云端使用的数据库查询。

**审查范围**　`origin/main` 的 `92eab65f` 至 `feat/marker-detection` 的 `894e1420`。四项均通过临时 Rust 集成用例复现。下载用例使用真实 SQLite 和本地下载器夹具。标记检测用例通过 axum 路由入队，并用 SQLite trace 记录入队期间的 SQL。

**实施约束**　投递状态和工单历史由 `subscribe.db` 持久化，相关写入复用同一个 Subscribe writer 和事务。HTTP 和下载器调用留在事务外。标记检测继续通过 `store_read` 取得请求阶段需要的快照。回归断言放在 Store 或 HTTP 公开入口。依据仓库 `AGENTS.md` 第 34–35、45、47–50、59–62 行。

## 1. 重叠回滚按最后一笔有效投递恢复

**复现**　同一订阅、同一 enclosure、同一集先后结算 A、B、C，A 已完成，B 和 C 使用 `force` 改投，两者都还可能因配置更新而回滚。用 `delete_pending_for_operation` 依次撤销 B、C，`load_pending` 和 `load_wanted_history` 都返回 B。反过来先撤销 C 再撤销 B，两处都正确返回 A。B 回滚时当前行属于 C，删除 B 的快照会丢掉 A，而 C 的快照仍记着 B。

- [x] 在 `crates/store/tests/download_operations/wanted_rollback.rs` 添加 `overlapping_rollbacks_restore_last_surviving_submission_in_either_order`。复用 `settle_manual_op`，为三笔操作设置可区分的标题、哈希和提交时间。A 结算后调用 `clear_operation_rollback_snapshots("A")` 模拟完成收尾。分别在新建的 Store 中执行两种撤销顺序，断言队列只剩 A、哈希和下载器属于 A，且 S01E01 的标题与首次抓取时间属于 A。
- [x] 在 `crates/store/src/download_operations/pending_settlement.rs` 中，撤销 B 时**先读取并接续后继快照，再消耗 B 的快照**。同一 `(subscribe_id, enclosure)` 下，后继快照的 `prev_operation_id` 指向 B 时，将其保存的整条 pending 前态替换为 B 保存的前态。若 B 独占创建了 pending，则后继回滚的效果应为移除该行。保留当前行的归属条件，已提交的 C 可以继续占有当前行。
- [x] 对 `wanted_grab_rollback_snapshots` 按 `(subscribe_id, season, episode)` 做相同处理。只替换直接指向 B 的前态，复制 `prev_existed`、标题、时间和归属。当前集仍属于 B 且应撤销时，复用既有按归属还原逻辑。搜索、拒绝、入库等独立字段取当前值。`crates/store/src/subscribes/connection.rs` 的 `delete_pending_for_operation` 在一次 `wanted_write` 事务中完成上述操作，然后清理已消费的快照。正常完成收尾时继续保留后继撤销能恢复的那笔成功投递。
- [x] 增加三个对照。A 原本不存在时，B、C 均撤销后队列为空。B、C 使用不同 enclosure 但覆盖同一集时，两条 pending 分别回滚，工单恢复该集最后的有效投递。在两次撤销之间关闭并重新打开 Store，再次撤销同一操作时结果稳定。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p store --test download_operations overlapping_rollbacks_restore_last_surviving_submission_in_either_order -- --test-threads=4
```

## 2. 旧请求重建在途记录时保留新工单

**复现**　通过 `POST /api/v1/downloaders/submit` 给 S01E01 投递 1080p 的 A，再强制投递不同 enclosure 的 2160p 版本 B。删除 A 的在途记录后，工单仍显示 B。用原请求体和原幂等键重放 A，HTTP 返回 200，工单立即退回 A 的 1080p。`ensure_replayed_pending` 当前把 A 的 pending 插入成功当作可以覆盖整集抓取历史的依据。

- [x] 在 `crates/api/tests/download_service_remediation/round16_wanted_settlement.rs` 增加 `replaying_cleared_pending_preserves_later_episode_grab`。复用该文件的双下载器夹具，调用 `delete_pending(sub_id, &enc1)` 后先确认工单为 B，再重放 A。断言 A 的 pending 恢复首次 `submitted_at`，B 的标题和该集首次 `grabbed_at` 在 HTTP 返回后、再次重放后都正确。远端任务与重放前一致。
- [x] 将重放需要的工单补录并入 `crates/store/src/subscribes.rs` 的 `ensure_replayed_pending_submission` 事务。可从下载操作已持久化的 `wanted_grab_json` 取得标题与覆盖单元。仅在补建已确认的 pending 时逐集补缺。工单不存在时插入；已有行且抓取字段与归属均为空时才补齐；已有投递标题或其他抓取归属时保留现值。自动订阅可以留下有抓取字段但 `grab_operation_id` 为空的行，这也是有效抓取。`Unknown` 继续等待下载器对账。
- [x] 在 `crates/api/src/http/downloaders/submission_idempotency.rs` 的 `ensure_replayed_pending` 与 `persist_or_rollback_pending` 两个补录入口复用这一 Store 操作，删除分步执行并忽略工单写错误的调用。用事务内的连接写入，发生错误时回滚 pending 与工单并沿用现有错误映射。
- [x] 增加多集对照。A 覆盖 E01–E02，B 只接管 E01。让 E02 只有搜索历史，重放后核对 E01 保留 B、E02 补上 A、已有搜索次数仍在。另用自动订阅接管 E01，确认空操作 ID 的有效抓取也能保留。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 replaying_cleared_pending_preserves_later_episode_grab -- --test-threads=4
```

## 3. 手动投递的幂等摘要纳入请求分类

**复现**　用分类 `movies` 和目录 `/old` 成功提交后，同一键仅将分类改为 `tv`。第二次仍返回 200，下载器只有一笔任务，目标偏好只有 `movies`。`compute_request_digest_for_parts` 使用 `plan.category`，手动计划在这里的值固定为 `None`。请求中的分类保存在 `plan.torrent.category`，同时决定 `download.target_prefs` 更新哪一项。

- [x] 在 `crates/api/tests/subscribe_hooks_and_admit/idempotency_retry/target_prefs.rs` 添加 `manual_same_key_different_category_rejects_changed_request`。同键同体重放返回 200。只改分类后，断言返回现有摘要不匹配响应 `400 downloader.add_failed`，远端仍只有一笔任务，`movies` 的偏好及 `updated_at` 保持首次值，`tv` 没有新增项。
- [x] 在 `crates/api/src/download_service/helpers.rs` 的 `compute_manual_request_digest` 纳入 `plan.torrent.category`。按偏好写入的实际语义编码，空值和全空白表示不写偏好，有效分类使用最终作为偏好键的原字符串。使用带边界的编码，例如序列化 `(已有摘要, 有效分类)` 后再计算摘要。可以让无有效分类直接沿用原摘要。`plan.category` 继续用于下载器自身的分类设置。
- [x] 分别验证无订阅手动提交和带订阅手动提交。已有键配不同分类应在远端调用前失败，用新键提交该分类应成功写入相应的偏好。复跑已有的 `manual_replay_preserves_latest_target_prefs`，确认原样重放仍保留最近一次偏好。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 manual_same_key_different_category_rejects_changed_request -- --test-threads=4
```

## 4. 只为 TheIntroDB 同步准备云端数据

**复现**　创建含 12 个在位单集文件的季，分别用 `recapture`、`reuse_valid` 向 `/api/v1/libraries/{id}/items/{media_id}/markers/detect` 提交整季任务。两次请求均成功入队。每次在 `prepare_cloud_targets` 中执行了 12 次标记查询、12 次时长查询，随后本地入队分支丢弃了结果。这些读操作位于 HTTP 请求持有的 Library / App 快照内。

- [x] 用 `crates/api/tests/marker_standalone_control.rs` 的 `seed_tv_library_and_episodes` 创建上述场景。两种模式各用全新的 Store，暂停采集或保持工作线程未启动，断言 HTTP 返回成功、`queued` 为真、任务覆盖预期单集。保留 TheIntroDB 同步中已锁定标记跳过、时长检查、并发发布检查的现有用例。
- [x] 在 `crates/api/src/http/marker_control/detect.rs` 的 `detect_markers` 中，将 `prepare_cloud_targets` 移到已取得 TheIntroDB 客户端的分支内，使客户端和 `Vec<CloudTarget>` 成对返回。本地模式直接将已筛选行交给 `enqueue_detect_work`。继续共享多单元文件计数和空目标响应逻辑。云端模式在当前读快照内取得标记和时长，在快照释放后才访问网络。
- [x] 用同一 12 集输入重复测量。分别统计请求入队阶段为云端准备数据所执行的标记、时长读取，两个本地模式的预期均为 `(0, 0)`，两个请求仍应返回有效任务。独立运行 `theintrodb_only` 用例确认可更新区间、跳过锁定标记。将测量限制在请求准备阶段，排除后台探测本身的数据库读取。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 marker_standalone_control -- --test-threads=4
```

## 验收

审查时运行了以下四组既有测试，共 147 项通过。临时复现另外验证了前三项的失败结果、逆序撤销的成功对照，以及两种本地检测模式各自的 24 次额外查询。

| 测试目标 | 通过 |
| --- | ---: |
| `store` 的 `download_operations` | 33 |
| `api_suite_2` 的 `download_service_remediation` | 31 |
| `api_suite_2` 的 `subscribe_hooks_and_admit` | 29 |
| `api_suite_4` 的 `marker_standalone_control` | 54 |

实施每项修复时先运行新增断言并观察失败，再实现并重跑对应测试。四项完成后运行以下命令。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p store --test download_operations -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 download_service_remediation -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 subscribe_hooks_and_admit -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 marker_standalone_control -- --test-threads=4
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast
```
