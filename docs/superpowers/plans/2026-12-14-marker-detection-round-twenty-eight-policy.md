# 第 28 轮 · 订阅 RSS 与刷流候选策略修复方案

> **For agentic workers** — 使用 Superpowers `subagent-driven-development` 或 `executing-plans`。按下列顺序实施，每项验证后勾选。

**目标**　搜索 Hook 的拒绝和过滤在订阅 RSS、混合模式及刷流中生效，自动刷流只提交明确满足配置的 Torrent。

**架构**　复用现有 `run_search_before`、`run_search_site_after`、`run_search_after`、`run_filter_after`。共享输入范围和聚合逻辑，保留 Subscribe 与刷流各自的宿主准入、预算和提交边界。对外不增加 WIT 字段。

**技术栈**　Rust 2024、axum、Indexer、Hooks、Wasmtime、SQLite。

**依据**　静态审查 `92eab65f..6ff6dec1`。[插件设计](../specs/2026-11-03-plugin-system-design.md#L129-L134)、[刷流轮次](../specs/2026-11-03-plugin-system-design.md#L307-L317)、[作者契约](../../plugins/authoring.md#L328-L342)、[ADR-0013](../../adr/0013-wasm-plugin-runtime.md)。下述 Rust 用例为拟新增的失败测试。

## 共同约束

- 依照 [AGENTS.md](../../../AGENTS.md) 在公开行为处先红后绿。不得跨网络、插件执行、文件 IO 或 await 持有数据库锁或读租约。每轮沿用一个 RegistrySnapshot。
- 保留 Site 授权范围、搜索和 RSS 两种能力的独立授权、投递前生命周期复查、下载归属及预算校验。Hook 故障与明确拒绝按现有策略分别处理。
- 用 `crates/plugin-host/tests/fixtures/policy.wasm`、本地回环种子桩和内存下载器。沿用 [规则安装示例](../../../crates/api/tests/plugin_hook_catalog.rs#L144-L253)，只在测试环境启用开发模式。测试通过真实状态判断，不断言 mock 调用次数。

## 复核重点

| 输入 | 预期 | 任务 |
| --- | --- | --- |
| 同一 Torrent 同时来自 Search 和 RSS | 已被同一规则丢弃的项不能从 RSS 回流 | 1 |
| 全局 RSS 涉及多个 Subscribe 和部分失败的 Site | 共用批次，成功站继续，逐订阅过滤仍独立 | 1 |
| 搜索被拒绝、缩小站点或只获 RSS 授权 | 不从其他路径恢复拒绝的候选，不扩大权限 | 2 |
| 两个合格候选争一个名额 | 依据最后有效排序或调分选择 | 2 |
| 未知 H&R、未知做种数、阈值边界 | 只有符合已启用条件的候选可提交 | 3 |

## 任务 1 · P1　订阅 RSS 绕过搜索 Hook

[手动运行](../../../crates/api/src/management/subscribes/run.rs#L564-L597) 和 [定时任务](../../../crates/api/src/worker.rs#L57-L66) 直接取 RSS 结果。[关键词路径](../../../crates/api/src/worker/search.rs#L138-L169) 则执行前后 Hook。Both 模式从过滤后的列表建立去重集合，被丢弃的 enclosure 反而可以从原始 RSS 重新加入。只注册搜索 Hook 的插件无法依靠后续订阅评分阻止这项下载。

**文件与接口**　改 `crates/api/src/worker.rs`、`crates/api/src/worker/search.rs`、`crates/api/src/management/subscribes/run.rs`。新增 `crates/api/src/plugins/search_candidates.rs` 并在 `crates/api/src/plugins/mod.rs` 注册。测试放 `crates/api/tests/plugin_hook_catalog/rss_policy.rs`，由 `crates/api/tests/plugin_hook_catalog.rs` 通过显式 path 引入。

- [x] **写测试**　新增 `round28_rss_policy_manual_and_global`。复用测试包构造器，安装只对搜索阶段执行 drop 的策略。用同一 Site、相同 enclosure 和能通过订阅识别的标题，先在无插件对照验证候选可以入选。使用[现有策略](../../../sdk/policy-fixture/src/guest.rs#L114-L120)的精确标题 A，给电影 Media 和 Torrent 都使用标题 A，年份留空，使用无画质限制的 Filter，保留无插件能匹配的正对照。分别对 Rss、Both 调用 `POST /api/v1/subscriptions/{id}/run`。参照 `crates/api/tests/management/jobs.rs` 再通过 `POST /api/v1/jobs/tick?now=1` 驱动两个 RSS 订阅。
- [x] **确认失败**　运行验证命令第一行。丢弃组应满足 `assert!(store.load_pending(id).unwrap().is_empty())` 和 `assert!(downloader.added().is_empty())`，未安装策略组应满足 `assert_eq!(store.load_pending(id).unwrap().len(), 1)`。当前应在 RSS 组出现被拒候选。补一个站点失败而另一个站点允许 B 的对照。
- [x] **统一后处理**　从 `apply_subscribe_search_hooks` 提取 `pub(crate) fn apply_search_results(state: &ApiState, sites: &[Site], keyword: &str, page: u32, categories: &[String], outcome: indexer::SearchOutcome) -> Vec<Torrent>` 至新模块。按获准 Site 顺序分组，丢弃不属于该集合的项，按站处理再聚合，保留失败信息。替换关键词路径的两个调用点。
- [x] **统一 RSS 入口**　将 `rss_torrents_for_sites_with_snapshot(state: &ApiState, snapshot: &indexer::RegistrySnapshot, sites: &[domain::Site]) -> RssBatch` 和别名提升到 crate 内可见。以空关键词、页 1、空分类执行 search.before，明确拒绝或空集合时返回成功空批次。只在返回的站点集合抓取 RSS，沿用 report_site_failures，结果经过上一步再交给去重和逐订阅准入。手动 Rss、Both 均改用该入口。全局 Job 继续在分发给各 Subscribe 前生成一次批次。
- [x] **回归并提交**　前两条命令通过，保留已有全局 RSS 与 FetchMode 对照。提交 `fix(api): apply search hooks to shared and manual subscription RSS`。

## 任务 2 · P1　刷流提交前缺少搜索与过滤 Hook

[发现候选](../../../crates/api/src/plugins/boost/cycle_submit.rs#L20-L48) 直接调用 Indexer，[执行轮次](../../../crates/api/src/plugins/boost/cycle.rs#L566-L611) 将结果送去本地条件检查与下载服务。后者执行 download.before，无法补做仅注册在搜索和过滤阶段的规则。即使插件明确丢弃 A，A 仍可占用唯一名额。

**文件与接口**　改 `crates/api/src/plugins/boost/cycle.rs` 和 `crates/api/src/plugins/boost/cycle_submit.rs`。复用任务 1 的 `apply_search_results`。新增 `crates/api/tests/builtin_boost_cycle/candidate_policy.rs`，在 `crates/api/tests/builtin_boost_cycle.rs` 注册，复用 `builtin_boost/support.rs`。

- [x] **写测试并确认失败**　新增 `round28_boost_policy_search_and_rss`。扩展 `StubBoostProvider` 使搜索和 RSS 分别可给出 A、B，两个不同哈希，均免费、明确非 HR、10 人做种。设置 `max_adds_per_round=1`。使用与 plugin_hook_catalog 相同的管理员密码和开发模式安装策略，启用后通过 `run_boost_cycle_cmd` 执行真实命令。断言 `assert_eq!(snap.tasks.len(), 1)`、`assert_eq!(snap.tasks[0].info_hash, hash_b)`、`assert!(snap.reservations.is_empty())`。第三条命令应先显示 A 被选中。再用 `First.RescoreSecond.1080p` 和 `Second.RescoreSecond.1080p` 验证第二项因调分优先。
- [x] **应用搜索策略**　保留 `discover_candidates(state: &ApiState, sites: &[AuthorizedBoostSite]) -> Vec<Torrent>`。先对已授权集合执行 search.before，按结果与原始 can_search、can_rss 取交集。只有原始搜索无结果且该站获 RSS 授权时才走原有回退。明确拒绝和 Hook 过滤为空不得触发回退。把本轮成功结果和失败信息聚合成同一快照下的 SearchOutcome，再交给任务 1 的处理函数。
- [x] **应用过滤策略**　在 `cycle_submit.rs` 将免费、H&R、人数、来源、已跟踪项和去重检查移至构建候选列表时。给 `run_filter_after` 传入合格的 `Vec<(Torrent, String)>` 与本轮 `RescoreBudget::new(&[])`，按返回顺序消费名额。保留提交前的 Site 启用状态、插件代次、目标 Downloader 和 download.before 复查。不得凭空创建 Subscribe 或给刷流执行订阅专属选择。
- [x] **回归并提交**　加上显式拒绝、只授 RSS、过滤后空集合、未注册 Hook 和有效 set-order 对照。运行第三、四条命令通过后提交 `fix(api): honor search and filter hooks before boost submissions`。

## 任务 3 · P1　自动刷流接受无法证实符合限制的候选

[默认配置](../../../crates/api/src/plugins/boost/config.rs#L30-L40) 启用排除 H&R 且最低做种数为 1。[现有判断](../../../crates/api/src/plugins/boost/cycle_submit.rs#L147-L157) 只拒绝明确的 true，缺少 seeders 时也跳过比较。[RSS 解析](../../../crates/indexer/src/parse.rs#L157-L172) 确实可返回两个 None。用户可能承担未预期的保种义务。

- [x] **写测试并确认失败**　在任务 2 的测试文件增加 `round28_boost_policy_unknown_facts`。分别构造 `(hr, seeders) = (None, Some(10))`、`(Some(false), None)`、`(Some(true), Some(10))` 和 `(Some(false), Some(1))`。用不同哈希及足够额度，断言 `assert_eq!(selected_hashes, vec![known_safe_hash])`。第三条命令应发现前两项也入选。
- [x] **收紧自动选择**　在 `cycle_submit.rs` 定义 `fn meets_boost_policy(torrent: &Torrent, cfg: &BuiltinBoostConfig) -> bool`。排除 H&R 时仅接受 `hr == Some(false)`，人数阈值大于 0 时要求已知且达到阈值。用无损整数比较。保留免费条件，不改变显式下载命令的三态记录和删除保护。
- [x] **回归并提交**　分别关闭排除、把阈值设为 0，证明仅解除对应限制。运行第三、四条命令通过后提交 `fix(api): require eligible HR and seeder facts for automatic boost`。

## 验证命令

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 plugin_hook_catalog -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test management rss -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 round28_boost_policy -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 builtin_boost -- --test-threads=4
```

检查筛选命中目标，退出码均为 0。与[刷流名额方案](2026-12-14-marker-detection-round-twenty-eight-boost.md)一起实施时先完成本方案，最终全量只跑一次。
