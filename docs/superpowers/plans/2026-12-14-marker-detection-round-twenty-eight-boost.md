# 第 28 轮 · 刷流投递上限与模拟运行修复方案

> **For agentic workers** — 使用 Superpowers `subagent-driven-development` 或 `executing-plans` 逐项实施，验证后勾选。

**目标**　下载器响应不确定时仍遵守单轮和活动上限，模拟运行可解释哪些候选会进入投递以及哪些任务受保护。

**架构**　单轮单独记录已消费的投递名额，活动上限由 subscribe.db 最终预留事务裁决。模拟与真实轮次共用只读候选选择和限制判断，真实提交仍须重新验证。任务 1、2 可先做，任务 3 复用[候选策略方案](2026-12-14-marker-detection-round-twenty-eight-policy.md)的筛选结果。

**技术栈**　Rust 2024、axum、SQLite、现有 DownloadService、内存 Downloader。

**依据**　静态审查 `92eab65f..6ff6dec1`。[ADR-0013](../../adr/0013-wasm-plugin-runtime.md)、[刷流设计及演练要求](../specs/2026-11-03-plugin-system-design.md#L307-L317)、[默认配置和范围](../../../crates/api/src/plugins/boost/mod.rs#L61-L78)。下列 Rust 测试为拟新增用例。

## 共同约束

- 遵守 [AGENTS.md](../../../AGENTS.md)。读使用读池，实际写者不得嵌套。所有 Downloader、插件和文件操作均在写锁外完成。Unknown 不自动重发，确认失败才释放未决预留。
- 维持每小时默认 10、每轮默认 20、活动默认 20。保留同哈希检查、小时计数、已验证大小、保留文件计费与删除保护。
- API 用例放在新增的 `crates/api/tests/builtin_boost_cycle/round28.rs`，在 `crates/api/tests/builtin_boost_cycle.rs` 用显式 path 引入。复用 `setup_multi_candidate_env`、`StubTorrentServer::start_dynamic(2048)`、`run_boost_cycle_cmd` 和 `crates/api/tests/builtin_boost/support.rs`。每个用例独立临时目录和幂等键。

## 复核重点

| 输入 | 可观察结果 | 任务 |
| --- | --- | --- |
| A 提交后响应丢失，B 不同哈希 | A 占一次名额，成功数仍为 0 | 1 |
| A 明确被拒或已存在 | 后续合格 B 可以使用名额 | 1 |
| 两轮同时竞争最后一个活动位 | 至多一个不同哈希进入最终预留 | 2 |
| 跨重启、对账确认、保留文件、另一下载器 | 未决不丢失，确认后不重复计数，范围隔离 | 2 |
| 模拟运行遇到低磁盘、不可确认的大小、受保护任务 | 逐项解释，不提交、不清理、不生成预留 | 3 |

## 任务 1 · P1　Unknown 未消耗单轮投递名额

[循环](../../../crates/api/src/plugins/boost/cycle_submit.rs#L129-L133) 仅按 `summary.added` 截断。[结果分支](../../../crates/api/src/plugins/boost/cycle_submit.rs#L238-L260) 遇 Unknown 只记录日志并继续。若下载器已接收 A 但回包丢失，下一项 B 仍会发出。即使字节上限和每小时上限均正常，单轮仍可超限。

- [x] **写失败测试**　新增 `round28_boost_unknown_consumes_round_slot`。设 `max_adds_per_round=1`、`max_active=20`、`max_adds_per_hour=10`、`budget_bytes=50000`，使用两个不同哈希并打开 `unknown_on_submit`。运行命令后读取 `get_boost_snapshot_for_plugin("builtin.boost", &[], &[dl_id])`。

```rust
assert_eq!(op["result"]["added"], 0);
assert_eq!(snap.reservations.len(), 1);
assert_eq!(snap.reserved_bytes, 2048);
assert!(snap.tasks.is_empty());
```

- [x] **确认失败**　运行下方第一条命令，应观察到两个不同预留。保留现有 `boost_run_continues_past_active_duplicate_without_tripping_quota` 作为拒绝对照。
- [x] **实施**　改 `crates/api/src/plugins/boost/cycle_submit.rs`。把 `handle_submit_outcome` 的返回值从 bool 改为文件内 `enum SubmissionStep { Occupied, Skip, Stop }`。Submitted 才递增 added，Submitted 和 Unknown 均返回 Occupied。在 `submit_boost_candidates` 内用独立计数消耗 round_cap。明确拒绝、重复和未发送的延后返回 Skip，配额拒绝和取消返回 Stop。无法排除已发送的异常停止本轮，不依据日志字符串认定已失败。
- [x] **回归并提交**　第一、三条命令通过后提交 `fix(api): count uncertain boost submissions against the round limit`。

## 任务 2 · P1　后续轮次和并发请求可突破活动上限

这是任务 1 的另一条触发路径。[下一轮](../../../crates/api/src/plugins/boost/cycle.rs#L494-L508) 仅计算 downloading、seeding、paused。未决投递仍是 [final 或 unknown_held 预留](../../../crates/store/src/download_operations/boost_queries.rs#L78-L121)，不在 tasks 中。[最终事务](../../../crates/store/src/download_operations/boost.rs#L286-L308) 只复核同哈希、小时和字节限制。两个不同哈希也能同时通过旧快照预检。

**文件与接口**　修改 `crates/store/src/download_operations/{types,boost}.rs`、`crates/api/src/download_service/{mod,boost,plugin_command}.rs` 与 `crates/api/src/plugins/boost/{cycle,cycle_submit}.rs`。新增 `crates/store/tests/download_operations/active_limit.rs`，在同目录 `main.rs` 注册。

- [x] **先用现有 API 验证跨轮失败**　新增 `round28_boost_unknown_survives_next_cycle`，改为 `max_active=1`，单轮 1。A 未决后关闭模拟超时，用新命令键执行第二轮。断言 `assert_eq!(second["result"]["added"], 0)`、`assert!(snap.tasks.is_empty())`、`assert_eq!(snap.reservations.len(), 1)`。运行第一条命令，此时 B 可被添加。重开同一临时库重复未决对照。
- [x] **写并发测试**　参照 `crates/store/tests/download_operations/boost_defers.rs` 的 Barrier 用例，新增 `round28_boost_active_limit_serializes_final_reservations`。同一插件、同一 Downloader，两条不同哈希，字节预算足够。给 `CommitBoostFinalInput` 加 `max_active: Option<i64>`，本例传 Some(1)。同步更新 `rg -l 'CommitBoostFinalInput \{' crates` 找到的全部构造处，非限制测试显式给 None。先只透传值，运行第二条命令，验证 `assert_eq!(ok_count, 1)`、`assert_eq!(quota_err_count, 1)` 因两个成功而失败。
- [x] **传递有效上限**　在下载服务内定义 `BoostLimits { budget_bytes: Option<i64>, max_active: Option<i64> }`，替换 `submit_sync_with_budget_cap` 到 `prepare_boost_reservation` 途中的单一预算参数。只对 builtin.boost 使用其活动限制。轮次输入与持久配置取较严值，直接命令也要使用持久配置。以最终实际 Downloader 为准。
- [x] **复核活动占用**　给 `boost.rs` 增加 `fn check_active_limit(tx: &Connection, res: &BoostReservationRecord, limit: i64) -> Result<(), StoreError>`，在同一最终预留事务、转 final 前调用。按 plugin_id 和 downloader_id 统计三种活动任务与 final、unknown_held。已提交任务不再计 committed 预留，provisional 不占活动位。达到上限返回 `PluginError::QuotaExceeded`，沿用现有拒绝与预留释放路径。轮次预检也统计两种未决状态。
- [x] **补对照并提交**　确认 A 对账为活动后仅占一位，确认失败后 B 可补位，另一 Downloader 不受阻。retained_only 不占活动位但仍计字节。运行前三条及第四条命令通过后提交 `fix(store,api): enforce active boost limits in final reservations`。

## 任务 3 · P2　模拟运行跳过决策，无法预览投递

[模拟分支](../../../crates/api/src/plugins/boost/cycle.rs#L566-L582) 在磁盘、配额和候选准入前返回。候选总数只写日志。[命令回执](../../../crates/api/src/plugins/boost/cycle.rs#L195-L205) 不含选择或保护原因，低磁盘和正常磁盘都可能得到 added 为 0 且 skipped_disk 为 false。现有测试只要求不添加和不删除。

- [x] **写测试并确认失败**　新增 `round28_boost_dry_run_explains_decisions`。磁盘可用 100 字节、配置下限 1000，模拟执行，验证 `assert_eq!(op["result"]["skipped_disk"], true)`。恢复充足磁盘后设置一条合格、一条被拒候选和一条受 H&R 保护的保留任务，断言 `assert_eq!(op["result"]["preview"]["selected_count"], 1)`。运行第一条命令，先看到低磁盘断言失败。
- [x] **拆出只读决策**　在 `crates/api/src/plugins/boost/cycle.rs` 与通过显式 path 注册的 `crates/api/src/plugins/boost/cycle_preview.rs` 中，将 `evaluate_cycle_admission` 的只读检查与 `run_auto_cleanup_pass` 分开。共用选择顺序、剩余名额、保护状态和磁盘判断。模拟运行不调用提交、清理、生成清理令牌或修改 Downloader 的路径。大小未经验证时标记为估算，不承诺最终预留成功。
- [x] **提供回执**　为 `BoostCycleSummary` 增加 `preview: Option<BoostPreview>`。在 `boost.run` 的 result.preview 中返回 selected_count、候选 Site 和站内 ID、任务标识、决定、原因、是否截断。按[结果上限](../../../crates/store/src/plugins/commands.rs#L332)限制完整序列化结果不超过 1,048,576 字节，超出则截断明细并保留总数。只输出授权范围内的信息，禁止包含 enclosure、路径、凭据或原始错误。更新 `docs/plugins/ui-and-api.md`。added 保持实际成功数 0。
- [x] **回归并提交**　覆盖未知磁盘、名额已满、大小未知、受保护任务和自动清理开启。比较模拟运行前后的预留集合、下载器任务和磁盘文件。运行第一、三条命令通过后提交 `fix(api): explain boost dry-run decisions without submitting work`。

## 验证命令

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 round28_boost -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p store --test download_operations round28_boost -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 builtin_boost -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p store --test download_operations -- --test-threads=4
```

修复后检查过滤器命中，结果均为 0 failed。全部后端任务合并后执行以下检查，workspace 全量仅一次。

```sh
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py cargo clippy -j4 --all-targets -- -D warnings
python3 scripts/with-build-lock.py cargo nextest run --build-jobs 4 --test-threads 4 -p store -p api --show-progress=none --status-level=slow --final-status-level=fail
python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast --show-progress=none --status-level=slow --final-status-level=fail
```
