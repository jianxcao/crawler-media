# 跨库标记任务状态与整季诊断查询修复方案

> 使用 Superpowers `executing-plans` 逐项实施。状态修复和查询优化各自有独立的 HTTP 验收用例。

**目标**　成员能持续跟踪本库文件的检测，管理员能停止该文件的任务。大季轮询的数据库查询按批次执行。

**范围与依据**　`feat/marker-detection` 的 `45ce92d3` 相对 `origin/main` 的 `92eab65f`。axum 的季诊断路由通过 Store 的 Library 读快照生成结果。React 面板每两秒轮询活动任务。见 [标记诊断契约](../../api-contracts/probe-settings.md) 与 [仓库统一读池约定](../../../AGENTS.md#关键位置)。

## 1. 按本库、本季文件的状态判定 `active`

**已复现**　Library A 和 B 各有同一 TV 的一个文件，`POST /libraries/A/items/{id}/probe` 将两者放入同一 `marker_refresh` 批次。成员和管理员读取 A 的季诊断，都收到 `active=false`、`job=null`，同时 A 文件行的检测状态却是 `queued`。面板因此停止轮询并隐藏停止按钮。直接用取消接口停止 A 的文件，A 的行变成 `cancelled`，B 的行仍是 `queued`。

- [x] 在 `crates/api/tests/marker_standalone_control/review_round2/mixed_batch_cancel.rs` 增加 `mixed_job_tracks_only_visible_active_units`。复用 `seed_two_libraries_shared_tv` 和现有批次。用普通成员读取 A，断言 `active=true`、`job=null`，`episodes` 只含 A 的文件。管理员按 A 的文件取消后，A 返回 `active=false`，B 的管理员诊断仍返回 `active=true`。若只有 B 入队，A 应从首次 GET 就返回 `active=false`。
- [x] 在 `crates/api/src/http/marker_control.rs` 生成季诊断时，将可见、当前文件版本的检测单元纳入活动判定。保留现有整批摘要的 Library 隔离查询。建议由 `render.rs` 返回行结果和 `has_active_unit`，使用已有单元的 `queued`、`running` 状态即可计算。活动条件是 `has_active_unit || job.as_ref().is_some_and(|j| j.is_active())`。若仅有混库任务正在执行，避免用旧终态摘要描述当前活动阶段。
- [x] 在 `web/test/marker-standalone-control.test.mjs` 按顺序返回 `{active:true, job:null}` 的队列行、运行行、最后一个 `{active:false, job:null}` 的终态行。断言轮询持续到终态，界面能对本库文件发起限定 `library_id` 和 `file_id` 的取消，章节刷新恰好一次。复用 `marker-control-panel.tsx` 和 `marker-episodes-table.tsx` 已有权限及按钮行为。

## 2. 批量读取整季文件的时长、标记与最近检测

**已测量**　对真实 `GET /api/v1/libraries/{id}/items/{media}/markers?season=1` 使用单连接 Library 读池，创建在位单集文件，记录 SQLite `trace_v2`。各组均返回了预期文件数。下表统计一次请求实际执行的 Library SQL，包括公共查询。

| 文件数 | SQL 总数 | 时长查询 | 标记查询 | 最近检测查询 |
| ---: | ---: | ---: | ---: | ---: |
| 12 | 63 | 12 | 12 | 12 |
| 24 | 99 | 24 | 24 | 24 |
| 96 | 315 | 96 | 96 | 96 |
| 192 | 603 | 192 | 192 | 192 |

- [x] 在 `crates/api/tests/marker_standalone_control/` 新增 `diagnostics_scale.rs`，在现有 `marker_standalone_control.rs` 中登记。使用 `seed_tv_library_and_episodes` 构造 12、24、192 个单集文件。沿用 `round18_local_detect_reads.rs` 的单连接观测方法，统计公开 GET 期间的查询总数。修复前 12 到 24 集多出 36 条。修复后，同一批容量内增加文件仅增加结果行；超过批容量时只增加对应批的查询。同步断言响应的文件数、季集和排序。
- [x] 在 `crates/store/src/probe_tasks/fingerprint_control.rs` 旁增加批量诊断查询，通过当前 Library 读快照和有上限的文件 ID 集合读取。按文件聚合当前版本的可用时长、适用单元的标记和最近一次检测。复用现有来源版本、轨道版本及检测资格条件。最近检测在每个文件内优先 `queued/running`，其次按 `u.rowid DESC` 取一条。批次查询应从本次文件集合开始，利用既有 `probe_unit_file` 索引。
- [x] 修改 `crates/api/src/http/marker_control/render.rs` 的 TV、电影入口，使 `build_file_entry` 只投影批量结果。保留现有时长回退、无记录的 `null`、同集多版本排序和合并集语义。以已替换文件版本、较新无关探测、活动检测和旧终态并存、另一 Library 含同集、无标记的电影文件为对照，比较完整 JSON。
- [x] 重测表中四组规模。让 192 个文件同时带有历史探测记录，检查查询计划和执行步数，验证批量查询只访问入选文件的探测历史。轮询间不缓存响应，每次使用该请求的读快照。

## 验收命令

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 marker_standalone_control -- --test-threads=4
python3 scripts/with-build-lock.py pnpm --dir web exec node --test test/marker-standalone-control.test.mjs
```

两份方案实施完毕后，统一执行一次 `python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast`。
