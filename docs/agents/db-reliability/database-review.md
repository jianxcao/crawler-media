# crawler-media 数据库设计审查

审查范围为宿主 `0dae97c1` 所在工作树和插件库 `908b178`。宿主分支 `feat/marker-detection` 有在途修改，插件库为 `main` 分支，pan115 源码版本为 1.0.8。结论以审查时的源码为准，未核对已部署二进制。

**建议保留现有五库布局。** 单实例下，读写分离和按库划分写入职责已经解决了主要的资源隔离问题。当前最值得投入的是防止误删、确保失败后可恢复、减少写事务内的扫描，以及约束管理页读取量。现有证据不足以支持换数据库、加大连接池或降低持久性要求。

> 本文是修复前的审查快照。代码链接指向两个仓库的审查基线。行号基于当时的工作树，部分内容可能存在偏移。请先读 [移交方案](README.md) 确认当前进度。

## 决策摘要

| 优先级 | 问题 | 证据 | 建议的完成条件 |
|---|---|---|---|
| 第一批 | pan115 删除目录可能波及相邻目录的本地 STRM | SQL 误匹配已复现，清理链路已核对 | 只清理确认归属的文件，无法确认时保留并重新同步 |
| 第一批 | 维护任务失败或超时后按旧策略重试 | SQL 状态序列已复现，执行器已核对 | 新尝试采用新策略，正在执行的尝试仍使用开始时的快照 |
| 第一批 | pan115 上传成功后宿主拒绝 STRM 替换 | 两仓库字段和宿主拒绝分支已核对 | 原文件身份贯穿事件、上传任务、动作和回执，拒绝原因可见 |
| 第二批 | 上传事件、云端增量和扫描操作存在恢复缺口 | 代码路径及中断点推演 | 在每个提交边界注入故障后，任务可继续、可终止且不重复执行副作用 |
| 第二批 | 播放历史重复统计、搜索快照失效、默认 Filter 悬空 | 内存 SQL 复现 | 翻页总数正确，历史可回放，重启后默认引用有效 |
| 第二批 | 扫描领取、播放翻页、动作拉取放大读取 | 内存 SQL 工作量对照 | 结果一致，耗时和工作量随页大小或待办量变化，写入成本可接受 |
| 第三批 | Catalog 全量读取、Transfer 逐集提交、插件状态维护 | 静态审查 | 分页聚合正确，批量结算保留身份校验，清理遵守重试和去重窗口 |

## 架构判断

| 文件 | 业务表 | 命名索引 | 只读连接上限 | 职责 |
|---|---:|---:|---:|---|
| app.db | 36 | 24 | 4 | User、Site、配置、Filter、搜索历史、插件授权与回执 |
| library.db | 82 | 146 | 8 | Library、Media、文件、覆盖、查询摘要、播放及扫描 |
| subscribe.db | 28 | 46 | 2 | Subscribe、下载归属、待处理记录、订阅事实 |
| cache.db | 6 | 12 | 2 | 可重建的元数据来源响应 |
| jobs.db | 8 | 11 | 2 | 周期定义、队列、重试、维护游标和任务回执 |
| 合计 | 160 | 239 | 18 | 含虚拟表，排除 SQLite 内部表、影子表和自动索引 |

- **保留每库一个写连接和独立读池。** Store 共享四个 writer，Jobs 由 Queue 持有自己的 writer。读快照按 Library、App、Subscribe、Cache 的固定顺序申请，同阶段复用。API 读和写有独立预算，写入在拿到实际 writer 后复查准入。建议持续区分读池等待、写锁等待、持锁时间及 SQL 工作量。
- **保留同库事务边界。** 文件、覆盖和 Library 查询摘要在同一库维护，减少页面读取时的重复计算。跨库没有共同提交点，需在业务操作中保留持久意图、唯一身份、版本检查和可重放结果。涉及文件或网络时，先提交待办，锁外执行，再按身份提交结果。
- **保留持久性分级。** 宿主业务库和 Jobs 用 FULL，cache.db 用 NORMAL。pan115 的目录缓存和任务状态分库合理。状态库承载已接收事件、上传、回执及游标，建议在真实磁盘上对比 FULL 的提交延迟和故障恢复收益。当前上传进度回调主要走内存广播，应保留这种分离。
- **保留插件边界。** WASM 通过宿主 KV 及版本检查读写。pan115 作为独立进程管理自己的两个库，宿主只关心通用文件身份、动作和回执。建议统一两边的协议样本和测试。

代码依据见 [Store 打开和池容量](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/store/src/open.rs#L68)、[writer 准入](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/store/src/writers.rs#L251)、[快照顺序](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/store/src/read_scope.rs#L48)、[API 预算](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/api/src/http/store_wait.rs#L17)、[Jobs 写连接](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/jobs/src/queue.rs#L28)、[Jobs 读池](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/api/src/jobs_readers.rs#L14) 和 [ADR-0008](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/docs/adr/0008-sqlite-system-of-record.md)。

## 第一批 · 避免误删和上传结果误报

### 1. pan115 目录删除应按真实归属清理

[目录查询](https://github.com/jianxcao/crawler-media-plugins/blob/908b178a5289aba6cd23db8d6cbdfbdd714c3848/plugins/pan115/rust/src/store/catalog_db.rs#L269) 将去掉末尾斜杠的目录直接拼成模式，并以 `path LIKE ?1` 查询。下划线、百分号和 ASCII 大小写都会影响匹配范围。即使使用绑定参数，模式含义仍然存在。

在六个虚构路径中，查询 `/Media/Show_1/%` 得到五个目录下的文件，分别来自 `Show_1`、`Show11`、`ShowA1`、`Show%1` 和 `show_1`。第六个 `Show_12` 未命中。按二进制路径顺序限定完整目录前缀后只命中目标，同时可利用现有路径索引。

[管理端删除](https://github.com/jianxcao/crawler-media-plugins/blob/908b178a5289aba6cd23db8d6cbdfbdd714c3848/plugins/pan115/rust/src/http/admin.rs#L383) 只把请求中的 ID 发给云端。扩大后的结果用于删本地目录缓存，并交给 [本地 STRM 清理](https://github.com/jianxcao/crawler-media-plugins/blob/908b178a5289aba6cd23db8d6cbdfbdd714c3848/plugins/pan115/rust/src/workers/life_events.rs#L459)。当扩展名、映射和可写目录都允许且目标存在时，可能删除相邻目录的本地 STRM。此次未调用删除接口。

**建议**优先通过父子 ID 确认归属。目录缓存不完整时先刷新或延后清理。路径查询若保留，可用规范化目录和完整斜杠边界的二进制范围，根目录单独处理。对删除前后可能移动的文件复核归属。验收覆盖 `_`、`%`、大小写、相同前缀、根目录、缓存缺失和并发移动，直接断言同级目录缓存与 STRM 均保留。

### 2. 维护策略更新需要覆盖重试

[管理接口](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/api/src/http/job_maintenance.rs#L128) 通过 [更新定义事务](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/jobs/src/store.rs#L351) 刷新定义和已排队任务。正在执行的任务保留当前快照。[失败与超时恢复](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/jobs/src/store/lifecycle.rs#L74) 可将这条任务重新排队，却没有刷新策略。[重新领取](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/jobs/src/store.rs#L136) 只更新状态和开始时间，[执行器](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/api/src/maintenance/runner.rs#L32) 直接解析任务中的策略。

按这组语句模拟，任务开始时为保留 90 天并执行删除，管理员改成 365 天且仅预演。超时重排再领取后，定义为 365 天预演，第一次重试仍为 90 天实删。满足删除条件的记录有风险。实验只检查了策略值，未执行真实清理。

**建议**在领取事务中，仅对绑定定义的维护任务复制当前有效策略。已运行的尝试继续原快照，未绑定定义的临时任务和插件任务保留各自语义。回归需覆盖普通失败、进程重启后超时回收、停用定义和手动触发。用介于 90 与 365 天之间的记录验证重试后仍然存在。

另有一处原子性问题。[完成任务](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/jobs/src/store/lifecycle.rs#L18) 和 [排下一轮](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/jobs/src/schedule.rs#L142) 分两步提交。若中间中断，[补调度](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/jobs/src/schedule.rs#L8) 可能把下一轮提前到当前时刻。建议将终态和下一轮插入放入同一 Jobs 事务。

### 3. 文件身份在插件上传链路中丢失

[宿主事件](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/api/src/plugins/event_builders.rs#L160) 已携带 `file_id`、`file_revision`、`source_version`。[宿主 SDK](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/sdk/crawler-process-plugin-sdk/src/protocol.rs#L41) 也声明了这三个字段。pan115 实际依赖的 [插件库 SDK](https://github.com/jianxcao/crawler-media-plugins/blob/908b178a5289aba6cd23db8d6cbdfbdd714c3848/packages/crawler-process-plugin-sdk/src/protocol.rs#L40)、[上传任务表](https://github.com/jianxcao/crawler-media-plugins/blob/908b178a5289aba6cd23db8d6cbdfbdd714c3848/plugins/pan115/rust/src/store/state_db.rs#L110) 和 [替换动作](https://github.com/jianxcao/crawler-media-plugins/blob/908b178a5289aba6cd23db8d6cbdfbdd714c3848/plugins/pan115/rust/src/workers/upload.rs#L272) 都缺少它们。

[宿主检查](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/api/src/plugins/process/action_consumer.rs#L430) 在权限和 Library ID 校验通过后仍会拒绝缺字段的替换动作。[回执处理](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/api/src/plugins/process/action_consumer.rs#L287) 会保存决定，同一动作重投时重放回执。插件在 [云端上传返回成功后](https://github.com/jianxcao/crawler-media-plugins/blob/908b178a5289aba6cd23db8d6cbdfbdd714c3848/plugins/pan115/rust/src/workers/upload.rs#L166) 就写入 completed，用户可能看到上传完成而本地文件未替换。

**建议**统一协议定义或维护双向序列化契约测试。把宿主原文件身份和版本随任务持久化，和云端文件 ID 分开存储。上传成功与待确认动作一并写入状态库，收到宿主回执后单独展示替换成功、拒绝或等待重试。手动上传缺少身份时仅上传，或先通过受控流程取得正确身份。保留宿主版本检查。验收包含上传过程中源文件被替换、进程重启、重复回执和缺失身份。

## 第二批 · 让中断和重试有明确结果

### 4. pan115 先记去重，再建任务，存在事件丢失窗口

[事件处理](https://github.com/jianxcao/crawler-media-plugins/blob/908b178a5289aba6cd23db8d6cbdfbdd714c3848/plugins/pan115/rust/src/workers/upload.rs#L39) 先写 `processed_events`，之后才解析路径和创建上传任务。中间崩溃会留下去重标记，重投时直接跳过。[任务写入失败](https://github.com/jianxcao/crawler-media-plugins/blob/908b178a5289aba6cd23db8d6cbdfbdd714c3848/plugins/pan115/rust/src/workers/upload.rs#L312) 仅记录日志，去重写入失败也会由 [HTTP 接口](https://github.com/jianxcao/crawler-media-plugins/blob/908b178a5289aba6cd23db8d6cbdfbdd714c3848/plugins/pan115/rust/src/http/mod.rs#L51) 返回 202。[宿主投递](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/api/src/plugins/process/supervisor.rs#L459) 将成功状态视为送达。[启动处理](https://github.com/jianxcao/crawler-media-plugins/blob/908b178a5289aba6cd23db8d6cbdfbdd714c3848/plugins/pan115/rust/src/workers/mod.rs#L149) 回收了中断的 STRM 同步任务，未发现同等的上传恢复流程。

建议将接收事件和创建可恢复任务合为状态库事务，按 `event_id` 唯一去重。明确区分规则跳过、重复事件、临时失败。持久化失败时返回可重试错误。重启后继续已排队任务，对上传中的任务先核对云端结果，避免重复上传。网络和文件操作放在事务外。上传结果和待发动作同事务提交，再通知宿主。重点验证接收后崩溃、上传后断电、动作已应用但确认丢失。

### 5. 云端增量游标应表示已经安全接收的区间

[增量轮询](https://github.com/jianxcao/crawler-media-plugins/blob/908b178a5289aba6cd23db8d6cbdfbdd714c3848/plugins/pan115/rust/src/workers/life_events.rs#L27) 每轮最多 5 页，每页 64 条。以最新事件在前为例，原游标为 100，新增 101 至 421 共 321 条。第一轮只能读到 421 至 102，直接保存 421 后，下一轮会把 101 当作旧事件。即使未超页数，[保存游标](https://github.com/jianxcao/crawler-media-plugins/blob/908b178a5289aba6cd23db8d6cbdfbdd714c3848/plugins/pan115/rust/src/workers/life_events.rs#L88) 也早于文件处理。此为边界推演，未访问 115 确认真实事件排序与流量。

建议将接收进度与应用进度分开。达到页数上限仍有下一页时保存未完成区间，继续向前追溯到原游标。事件和待办持久化后再推进已完整覆盖的水位。按事件 ID 去重，避免把 ID 数字连续当作上游保证。处理并发新增导致的偏移变化，并保留首次初始化不批量改写文件的行为。

### 6. 扫描线程退出后，数据库可能仍显示运行中

[领取事务](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/store/src/scan_operations/connection.rs#L253) 将任务提交为 running。[准入读取失败](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/api/src/scan_operations.rs#L341)、[再次写 running 失败](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/api/src/scan_operations.rs#L410)、[持久化终态失败](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/api/src/scan_operations.rs#L320) 都有只记录错误便结束的路径。[退出守卫](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/api/src/scan_operations.rs#L280) 释放内存槽位，后续调度只领取 queued。同库新的请求可能继续并入无人执行的 running。已有 [启动恢复](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/api/src/management/state/startup.rs#L541) 无法在进程持续运行时解决它。

建议按任务 ID 和本轮领取身份做条件更新，暂时性失败重排，保留 `dirty_rev`、扫描断点及累计报告。终态写失败时由有界巡检处理确认无人持有的尝试。避免在运行期直接套用会回收所有 running 的启动逻辑。验证在同一进程内可继续，旧线程不能覆盖新尝试，取消和删库后不能被重新启动。

### 7. 两个同库一致性问题

- **默认 Filter。** [启动初始化](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/store/src/schema.rs#L22) 分两次写 Filter 和默认 ID。模拟第一条成功后中断，重新执行时已有 Filter，第二次生成的 ID 却写入设置。关联查询找不到对应行，[新建 Subscribe](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/api/src/http/subscriptions/create.rs#L616) 可能失败。应在一个 app.db 事务中使用实际存在的 Filter ID，保留用户已有选择。
- **搜索历史。** [历史入口](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/api/src/http/search/history.rs#L56) 按不同关键词保留 20 项，[快照](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/store/src/open.rs#L558) 按用户和搜索类型保留最近 50 次。按时间递增依次搜索 A 一次、B 五十次，实测快照中仅剩 50 个 B。历史规则仍会保留 A，打开后可能 404。并发读改写还可能互相覆盖。建议参考 [事务删除](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/store/src/search_history.rs#L29)，将保存快照、更新历史、清理未被引用的快照放入同一事务，并为同一时间的记录提供稳定顺序。

## 查询实验与优化方案

使用项目编译产物中的 SQLite 3.50.2，在内存中加载生产建表定义，构造虚构数据，检查查询计划、虚拟机执行步数和排序次数。采用同一引擎对照候选查询。**步数衡量单条 SQL 的计算工作量，无法直接换算成端到端加速比例。** 未测磁盘同步、反序列化、网络、锁排队或真实负载。建议变更尚未写入仓库。

| 单次查询及样本条件 | 现状 VM 步数 | 候选 VM 步数 | 变化 |
|---|---:|---:|---|
| 单库 2 万条已完成扫描，领取空队列 | 60,010 | 9 | 仅覆盖 queued 的部分索引，原查询有 19,999 次全表扫描步和一次排序 |
| 同库计算最大扫描代次 | 120,011 | 15 | 增加按 Library 与代次排序的联合索引 |
| 单用户 2 万条播放，深页取 31 条，已收集统计信息 | 4,328 | 1,375 | 复合游标使用行值比较，复用现有索引 |
| 同一播放样本，未收集统计信息 | 140,601 | 1,375 | 收益受查询计划影响 |
| 每三条播放共享时间戳，深页取 31 条 | 10,994 | 1,364 | 返回的 31 个 ID 顺序相同，排序次数由 1 降至 0 |
| pan115 共 2 万条动作，500 条未确认，取一页 50 条 | 64,009 | 263 | 部分索引和 SQL 端分页共同作用，返回量从 500 条降至 51 条，含下一页探测行 |

### 扫描队列

[领取下一条](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/store/src/scan_operations/connection.rs#L253) 和 [计算代次](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/store/src/scan_operations.rs#L474) 都在 Library 写事务中。建议分别评估 `scan_operations(created_at_ms) WHERE status='queued'` 和 `scan_operations(library_id, generation)`。保留原有按时间及 rowid 领取的顺序。还应覆盖有待办、多库、排除正在执行的 ID、相同创建时间和清理历史后的用例。第二个索引会覆盖全部历史，需同时量化插入和清理成本。

### 播放历史

[分页条件](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/store/src/playback/log_scope.rs#L60) 可在同时给出时间和 ID 时改为 `(l.started_at, l.id) < (?, ?)`，保留单时间游标行为。[已有索引](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/store/src/schema/v1/library.sql#L381) 包含两列。值得优先修复的是 [隐藏数统计](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/store/src/playback/log_scope/connection.rs#L47)。单用户 2 万条记录、最老一条隐藏时，首页读取 31 行为 1,234 步，计算隐藏总数为 420,025 步。

更小的样本有 31 条可见、1 条最老的隐藏记录。首屏 30 条和续页 1 条对应的统计都返回 1。[前端累加](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/web/components/playback-stats-section.tsx#L331) 后会显示 2。建议把隐藏数定义为当前筛选范围总数，首次请求计算，续页复用，切换用户、时间或可见范围时重新计算。所有页面都继续检查访问权限。首屏若仍慢，再判断界面是否需要精确总数。

### pan115 动作领取与确认

[领取和确认](https://github.com/jianxcao/crawler-media-plugins/blob/908b178a5289aba6cd23db8d6cbdfbdd714c3848/plugins/pan115/rust/src/workers/mod.rs#L53) 都会 [读取全部未确认动作](https://github.com/jianxcao/crawler-media-plugins/blob/908b178a5289aba6cd23db8d6cbdfbdd714c3848/plugins/pan115/rust/src/store/state_db.rs#L289) 并解析 JSON。假设 500 条有效动作逐一确认且没有新增，仅确认路径就会尝试解析 125,250 条记录。该数字来自循环次数推算，表中的查询步数不含 JSON 解析。

建议为未确认行建立按 `(created_at, action_id)` 排序的部分索引，查询只取页大小加一条。[宿主](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/api/src/plugins/process/action_consumer.rs#L194) 已能处理下一页游标，[插件 SDK](https://github.com/jianxcao/crawler-media-plugins/blob/908b178a5289aba6cd23db8d6cbdfbdd714c3848/packages/crawler-process-plugin-sdk/src/actions.rs#L101) 还只接收页大小。补齐稳定游标可防止队首长期失败时后面动作得不到处理。确认时按动作 ID 和未确认条件单条更新，区分首次确认、同一结果重放、结果冲突和未知动作。已确认历史与去重记录应按宿主可能重投的时间范围制定保留策略，未确认动作不得按年龄直接淘汰。

## 第三批 · 规模增长与维护成本

### Catalog 管理页应避免全量读取源响应

[Store 列表](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/store/src/catalog/connection.rs#L43) 对六张缓存表做合并排序并取出所有正文。[API](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/api/src/catalog_cache.rs#L37) 先收集所有行再处理，[聚合逻辑](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/api/src/catalog_cache/aggregate.rs#L8) 解析 JSON 后只处理四个来源，[Web](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/web/components/catalog-cache-view.tsx#L45) 在本地筛选分页。若有 10 万条、每条平均 10 KiB，单是正文就约 977 MiB。这是容量估算，未测实际内存峰值。

短期让聚合查询只取支持的来源，减少无用解析。若实际缓存量大，再维护可重建的作品摘要及缓存键关联表，按现有作品合并规则去重后服务端分页。验收时比较作品集合、排序和每项关联的全部缓存键，避免单页切原始响应导致重复作品、遗漏详情或清理不完整。记录首屏读取字节、读池占用时间和进程内存峰值。

### Transfer 应减少逐集提交和重复加载

[收尾流程](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/api/src/worker/transfer/run.rs#L132) 先写事实差量，再逐个覆盖单元 [取得 Subscribe writer](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/store/src/subscribe_wanted.rs#L106) 并 [单独写入](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/store/src/subscribe_wanted/connection.rs#L139)。覆盖 24 集会产生 24 次此类调用，待处理下载还要 [逐条结算](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/store/src/subscribes/observed.rs#L225)。当前调用方没有区分更新成功与身份已变导致的零行更新。

建议先对槽位去重，在 subscribe.db 内批量写事实差量、导入时间及结算结果。明确处理旧身份失效，不能把旧操作结算到新下载上。[质量事实](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/store/src/ledger_quality.rs#L43) 仍由 Library 独立写入，跨库失败靠持久阶段恢复。避免在 Subscribe 写事务里再次调用会获取 Library writer 的高层接口。

[读取订阅事实](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/store/src/subscribes.rs#L648) 逐槽位回查文件覆盖，同一路径覆盖多集时会重复读取。[发布前](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/api/src/worker/transfer/recorder.rs#L39) 还会逐候选复核。可先在一次读取中按路径去重，批量取得覆盖和质量，再评估按版本复核。禁止跨轮复用未验证的旧快照。验收覆盖一文件多集、并发改名、待处理下载被替换及中途失败恢复。

### WASM 并发更新与 pan115 状态维护

[站点统计](https://github.com/jianxcao/crawler-media-plugins/blob/908b178a5289aba6cd23db8d6cbdfbdd714c3848/plugins/site-statistic/wasm-api/src/lib.rs#L148) 和 [订阅提醒](https://github.com/jianxcao/crawler-media-plugins/blob/908b178a5289aba6cd23db8d6cbdfbdd714c3848/plugins/subscribe-reminder/wasm-api/src/lib.rs#L146) 碰到版本冲突后以同一份旧内容和空条件重试。[宿主](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/api/src/plugins/ports/state_ops.rs#L120) 遇到空条件会读取当前版本，再按该版本写入传来的旧内容，可能覆盖另一方已提交的变化。建议冲突后重读值和版本，按业务合并增量，有限次重试并上报最终失败。以两个并发更新保留不同日期或提醒记录为验收目标。

pan115 [状态库](https://github.com/jianxcao/crawler-media-plugins/blob/908b178a5289aba6cd23db8d6cbdfbdd714c3848/plugins/pan115/rust/src/store/state_db.rs#L97) 和 [目录缓存库](https://github.com/jianxcao/crawler-media-plugins/blob/908b178a5289aba6cd23db8d6cbdfbdd714c3848/plugins/pan115/rust/src/store/catalog_db.rs#L38) 目前都使用按需建表。新增文件身份字段时需要配套结构版本检查和明确的部署策略。单靠表已存在就跳过建表，无法确保已有文件具备新字段。[历史清理](https://github.com/jianxcao/crawler-media-plugins/blob/908b178a5289aba6cd23db8d6cbdfbdd714c3848/plugins/pan115/rust/src/store/state_db.rs#L311) 主要覆盖签到与生活事件。建议按实际增长速度观察上传历史、已确认动作、去重记录和最老未确认时间，再确定清理窗口。状态库应进入备份与恢复范围。

## 发布与验证

1. **先处理结构一致性。** [生产定义校验](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/store/src/schema/definitions.rs#L45) 会拒绝额外索引及定义差异。审查时工作树的 [pending_strm_transitions](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/store/src/schema/v1/library.sql#L522) 新增了 root_id，而 [Library 版本](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/crates/store/src/schema/layout.rs#L13) 仍为 8。若按此状态发布，旧结构即使也标为 8 仍会在预检失败。这是在途变更，未判断为已发布故障。建议发布前同步结构版本、生产 DDL、部署说明及重开测试。版本号本身不能转换旧结构。保留原目录和一致备份，使用独立空目录验收，遵守现有零兼容约定。不要在运行库手工添加候选索引。
2. **让字典跟随生产定义。** [数据库字典](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/docs/database/README.md#L22) 仍记录 155 张业务表和 236 个命名索引，本次按相同口径得到 160 和 239。建议由生产定义自动生成结构清单，在持续集成中检查差异，手写内容保留业务语义与生命周期。
3. **先用行为回归验证故障路径。** 通过公开接口覆盖误匹配、重试、重启和跨仓库序列化。验证实际返回的资源、回执和持久结果。云端使用可控替身，不访问真实 115。性能用例同时核对结果集合和工作量，避免只靠固定毫秒阈值判断。
4. **再测真实负载。** 沿用 [存储性能手册](https://github.com/jianxcao/crawler-media/blob/0dae97c1765cba1cdd999cc29e99f8905eed1357/docs/testing/storage-performance.md#L18)，在隔离副本上分别测试空闲、扫描繁忙和冷启动。观察播放及管理页 p95/p99、写锁等待和持有时间、读池等待、每轮提交数、SQL 读取字节、积压量和最老待办年龄。保持远程读取并发 1、间隔 500ms。只有观察到持续的连接池饱和或写入排队后，再评估连接参数或更大的架构调整。

本次为只读源码审查和内存 SQL 实验，未打开用户业务数据库，未连接真实 115，未进行线上压测、完整服务故障注入或全量工作区测试。报告记录的是候选修复及验收建议，两个仓库均未由本次审查修改或提交。
