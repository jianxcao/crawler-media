# 搜索、订阅、转移与维护共用一个 Job 队列

实例能排队、运行、重试或检查的每个工作单元都是 **Job** 行。搜索、**Subscribe** 填充、**Transfer**、**Scrape**、**Check-in**、catalog 刷新和 Watch-directory 扫描都进同一张表。不存在带私有内存映射的第二个“scheduler 模块”。

MoviePilot 拆分：APScheduler 进程内任务（`subscribe_search`、`transfer`、`sitedata_refresh`、…）外加独立的 `JobManager` 管理单个媒体的 transfer 任务。重启会丢失运行中的 APScheduler 状态；transfer 任务又是另一个 dict。那是两套 UI 和两套重试故事。我们只有一个 NAS 进程和 SQLite——一个队列就够了。

**Hook** 保持步骤拦截器（ADR-0002）。**Job** 是工作单元；**Hook** 可以在其中的步骤上行使否决。登录/**Check-in** **Plugins** 由该类 **Job** *调用*，它们本身不是队列。

## 位置

Store 四文件之外的队列文件：`{data}/jobs.db`。它不是可随意清空的 cache：清空会丢用户修改的 def 策略／开关／周期、queued/running 工作、重试和历史。当前 Media/别名、Library 文件与 Playback 在 `library.db`，Metadata source HTTP 响应在 `cache.db`，Subscribe 在 `subscribe.db`，实例配置在 `app.db`（`crates/store/src/open.rs`、`schema/v1/*.sql`；[ADR-0008](<0008-sqlite-system-of-record.md>)）。终态历史可按明确的 latest/tie 保护规则分批删；不得据“不丢 Media 身份”推断整个 `jobs.db` 可丢。

两张核心表（下面是字段摘要，不是完整 DDL；另有 `retention_cursors`、`job_change_state`、`subscribe_config_receipts`、`subscribe_lifecycle_fences`、`plugin_operation_receipts`、`plugin_task_fences` 与变更 triggers，见 `crates/jobs/src/schema.sql`、`store.rs`、`retention_cursor.rs`、`change_state.rs`、`plugin_operations.rs`、`plugin_tasks.rs`）：

```
job_defs (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,            -- subscribe_search | subscribe_rss | transfer
                                 -- | scrape | catalog_refresh | watch_intake
                                 -- | discover_refresh | browser_reconcile
                                 -- | plugin_task | plugin_command | plugin_reconcile | 维护类
  scope_key TEXT NOT NULL,       -- 与 kind 构成唯一结构化身份
  name TEXT NOT NULL,
  enabled INTEGER NOT NULL,
  schedule TEXT,                 -- null = 仅按需；现行仅 interval:<secs>，未实现 cron
  payload TEXT NOT NULL,         -- JSON: subscribe_id, media_id, 插件任务绑定或维护策略等
  timeout_secs INTEGER,
  concurrency_key TEXT           -- 可选互斥，如 subscribe:<id>、catalog_refresh、plugin:<id>:<task>
)

jobs (
  id TEXT PRIMARY KEY,
  def_id TEXT,                   -- null 表示按需一次性任务（如 browser_reconcile）
  kind TEXT NOT NULL,
  scope_key TEXT NOT NULL,       -- 继承任务身份；payload 仅保存参数
  payload TEXT NOT NULL,
  status TEXT NOT NULL,          -- queued | running | succeeded | failed | cancelled
  attempt INTEGER NOT NULL DEFAULT 0,
  run_after INTEGER NOT NULL,    -- unix 秒
  started_at INTEGER,
  finished_at INTEGER,
  error TEXT,
  progress TEXT,                 -- 简短的运维可见行，不是日志文件
  -- 现行分别对 queued 和 running 建部分UNIQUE(def_id)；各状态至多一条，
  -- 不是一个覆盖两状态的共同唯一约束。应用逻辑另控制普通排期的live child。
)
```

API 查询通过 `jobs_readers` 的容量 2 严格只读 `ReaderPool` 和 `jobs::QueueRead` 执行，不获取 Queue writer。

WAL。进程内通过Queue mutex串行访问 writer 连接，**不是专用单写线程**。API进程就是worker；正式循环claim时持锁、StateRunner执行离锁、落结果短锁，无Redis或独立worker服务。Jobs mutation 有界准入，前台共享写期限。执行结果遇 writer 或 SQLite Busy/Locked 时保留原 attempt 和进程内活动 fence，离锁退避重试结果落库，不重新执行工作。进程崩溃或非 Busy 持久化错误仍可能触发恢复；这不是持久结果 spool 或跨进程 exactly-once 保证。

## 运行时

每秒一次循环：`SELECT … FROM jobs WHERE status='queued' AND run_after<=now ORDER BY run_after LIMIT N`。条件更新使同一 queued 状态不能被同时成功认领；超时或崩溃恢复可能重新执行 attempt，不保证 exactly-once。进程启动时，超过 `timeout_secs` 的 `running` 变为 `queued` 且 `attempt+1`。`attempt` 达到 5 后置为 `failed` 并停止。

带schedule的def在完成时spawn follow-up（run_after=完成时间＋interval）；缺live child时ensure_scheduled也可立即补首个子任务。这里只是Interval循环，不是已支持cron表达式。UI 列出 `job_defs`（能跑什么）与近期 `jobs`（跑了什么）。按需任务（如 `browser_reconcile`）可入队 `def_id` 为 null 的一次性 `jobs` 行。

并发：每tick最多claim2条，当前tick内逐条执行；后台每秒派发blocking tick且不等待上一tick结束，因此**不等价于全实例最多2个运行任务**。`concurrency_key`阻止同key的running重叠；不同key可跨tick并行，若需全局并发上限须单独设计／验收。

## Kind → 现有模块

| kind | payload | 调用 |
|---|---|---|
| `subscribe_search` | `subscribe_id`（`Subscribe` 作用域） | Indexer.search + Filter + subscribe::run |
| `subscribe_rss` | `{}`（Global） | Indexer.rss，然后对每个匹配 **Subscribe** 跑同一 run |
| `transfer` | `{}`（runner 不读 payload） | 轮询已完成文件、**Naming template**、ledger |
| `scrape` | `{}`（runner 不读 payload） | `watch_scrape::run(&state)` |
| `watch_intake` | `{}`（runner 不读 payload） | `watch_intake::run(&state)` |
| `catalog_refresh` | `{}`（Global）或 `media_id`（一次性 `Media` 作用域） | 全局定时强刷近期入库、活跃未完结 TV 与活跃订阅（覆盖元数据/分集/未锁定海报/NFO，失败即放弃）；创建订阅时另入队一条无 def 一次性单条目刷新 |
| `discover_refresh` | `{}`（Global） | `discover_refresh::run(&state)` 每日预热发现页榜单 |
| `browser_reconcile` | `{}`（Global 按需） | 受管 Obscura 安装与进程对账（ADR-0007） |
| `plugin_task` | 插件任务绑定参数 | 执行插件声明的周期或手动任务（如签到 `cm.checkin`、刷流 `cm.boost`；ADR-0013） |
| `plugin_command` | `operation_id` 等命令参数 | 执行插件提交的宿主异步业务命令（ADR-0013） |
| `plugin_reconcile` | 对账目标参数 | 插件不确定副作用与生命周期跨库对账恢复（ADR-0013） |

`subscribe_search` 将 Torrent 加入 Downloader 后结束；独立的 `transfer` Job 读取已完成文件并发布 Library 文件事实。两个阶段各自持久化状态与结果。

投递候选时严格区分「源确定性拒绝」与「暂时性错误」：仅当 Indexer 解析下载地址或 Downloader 拉取种子明确确认源不可用（HTTP 404/410、API 成功回执但下载地址为空、qBittorrent 预取返回非种子且非 Cloudflare 质询/截断 `d...` bencode 的响应体）或下载任务已损坏时，才持久化为 `rejected` 在自动轮次中永久排除，并在同轮内回退尝试后续候选（单轮最多回退 8 次；用户显式手动提交仍可重新激活）；网络/DNS/超时、401/403/429/5xx、Cloudflare 质询、截断传输以及 qBittorrent 返回 `Fails.` 均归为暂时错误，仅记入本轮 `add_errors` 供后续轮次继续重试，避免短暂故障永久拉黑可用种子源。

用户手动关键词搜种直接走同步 HTTP/SSE 接口（`/api/v1/search/torrents`、`/search/torrents/stream`），不入 `jobs` 表；`SubscribeSearch` 任务要求绑定具体 `SubscribeId` 作用域。

## 默认（启用）

- 每个 active **Subscribe** 一个 `subscribe_search`，默认间隔 30 分钟（search **Fetch mode** 或 both，最小 5 分钟）。
- 实例级 `subscribe_rss`（10 分钟）、`scrape`（10 分钟）。
- 实例级 `transfer`（30 秒）、`watch_intake`（30 秒）。
- 实例级 `discover_refresh`（24 小时，`concurrency_key=discover_refresh`）。
- 实例级 `catalog_refresh`（默认 24 小时，由 `metadata.scrape` 的 `recent_refresh_*` 开关/间隔/天数配置同步，`concurrency_key=catalog_refresh`）；创建 **Subscribe** 时另入队一条无 def 的一次性 `media:<id>` 刷新任务（启动时自动清理遗留的条目级 `catalog_refresh` 定义）。
- 已启用插件的定时任务由 `app.db.plugin_task_bindings` 按单调代次投影为 `plugin_task` 定义（经 `jobs.db.plugin_task_fences` 防乱序复活），不再使用全局硬编码 `check_in` 定义。

Subscribe 创建及影响搜索策略的更新在 subscribe.db 保存 generation、lifecycle epoch、revision 和待同步意图；jobs.db 在自身事务应用配置及 receipt，再按 generation/revision 确认。已应用 revision 的重放不覆盖后续手动 Jobs 编辑。删除在 Subscribe 事务记录清理意图，按 incarnation 关闭 lifecycle fence，删除该身份定义及子任务，包括 defless 历史；恢复按窗口重试。旧 epoch 或已关闭 incarnation 的迟到投递不能覆盖新 incarnation。新 incarnation 投递前可短暂看到旧配置；runner 重读当前 Subscribe，Library 引用安全不依赖 Jobs 投影。孤儿 definition-backed Search 禁用定义并允许正在运行的 Job 完成。跨库提交不是原子事务。

## 维护任务

注册 `database_maintenance`、`jobs_retention`、`playback_history_retention`、`data_retention` 四类；默认只开启前两类，保留参数仅在 `job_defs.payload`（`crates/api/src/maintenance/mod.rs`）。schema version 不是配置并发 revision。

runner 在批/库边界检查禁用、取消、停机；配置 CAS 同事务保存 payload/可选周期并刷新 queued payload，running 保持快照。令牌仅覆盖 payload，不能检测仅改周期冲突。Jobs 预览与实跑走含保护行的原始 keyset 窗口，预览经 blocking budget 执行；批间 2 秒预算不是 SQL 硬执行上限。开发 `/jobs/tick` 跳过维护并将已 claim 的维护无惩罚放回 queued。依据 `maintenance/runner.rs`、`http/job_maintenance.rs`、`jobs/src/store.rs`、`job_loop.rs`；验证方法见[性能测试方法](../testing/storage-performance.md)。

## 不做这些

- APScheduler / cron 守护进程 / 额外进程。
- 每文件 transfer 子任务（MoviePilot 的 `task` vs `job`）。一个 `transfer` Job 处理 Downloader 自上次运行以来完成的任何内容；ledger 行是每文件记录。
- 把 Indexer 或 Downloader *作为* Job kind 内嵌。它们保持模块。Job 只做编排。
- 任意第三方自定义 `JobKind`。固定使用宿主内置类型（插件任务与异步命令统一投影到 `plugin_task` / `plugin_command` / `plugin_reconcile`，见 [ADR-0013](0013-wasm-plugin-runtime.md)）。
