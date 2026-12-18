# 第 35 轮 · 订阅完成判定与缺集恢复修复方案

> **For agentic workers** — 实施时必须使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，用 `- [ ]` 逐项跟踪。

**目标**　目录提供的集数互相矛盾时保留订阅。已完成的订阅因文件丢失或重新识别出现缺集后，能继续搜索并下载替代资源。

**架构**　在锁外取得目录、Library 快照和文件状态。用一套经复核的覆盖结果决定完成状态、搜索范围和候选筛选。重新识别提交后，按原归属触发局部复查。

**技术栈**　Rust 2024、api、media、store、subscribe、SQLite、subscription_e2e。

**依据**　审查 `92eab65f...eb3d7950`。[完成判定](../../../crates/api/src/completion.rs#L96-L141)、[自动清理](../../../crates/api/src/completion.rs#L580-L596)、[定时搜索](../../../crates/api/src/subscribe_job_sync.rs#L94-L109)、[RSS](../../../crates/api/src/worker.rs#L244-L251)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。项目尚未上线，直接基于当前版本和空库设计，不做升级、迁移或兼容。复现使用独立临时夹具，以下步骤为待实施的代码修复，不提交开发文档。 使用注入的 Catalog、下载器与临时 Library，测试环境允许本地回环。所有网络与文件操作在 Subscribe guard 和 writer 外执行。不同数据库间不假定原子提交。任务 1 可独立实施，任务 3 复用任务 2 的覆盖判定。

## 复核重点

1. 目录证据不全时不能停搜、通知、创建下一季或自动删除。
2. 明确缺失与暂时无法读取分开处理。保留有效副本和未登记但合法的 Transfer 目标。
3. 历史抓取记录不能永久阻止替换丢失的文件。仍在下载或等待转移的同集资源继续去重。
4. 重新识别后只复查受影响的原 Media 与 Library，不恢复暂停、正在删除或已修改范围的订阅。
5. 电影、指定结束集、跨季剧集、wash_cut 和通知幂等维持现有契约。

## 任务 1　P1 季列表不完整时自动删除仍缺集的订阅

**已复现**　单季剧集的元数据明确给出三集，季列表只有已入库的 E01、E02。开放区间从第一集开始，状态从 Returning Series 变为 Ended。开启自动删除再执行一轮搜索，读取订阅得到 `None`。媒体文件仍在，后续 E03 失去追踪。当前实现直接把返回列表当作全集。[目录适配器](../../../crates/api/src/catalog.rs#L570-L582)还可能收到[刷新失败时返回的旧值](../../../crates/media/src/cache.rs#L236-L271)。临时测试注入了冲突响应，未访问外部 TMDB。

- [ ] 在 [fake_catalog.rs](../../../crates/api/tests/subscription_e2e/fake_catalog.rs#L53-L74) 支持独立配置总季数、总集数和每季集数。在 [m4a_completed_state.rs](../../../crates/api/tests/subscription_e2e/m4a_completed_state.rs#L81-L110) 增加 `round35_catalog_contradiction`。设置 `number_of_seasons = Some(1)`、`number_of_episodes = Some(3)`、`episode_to = None`、`follow_future = false`，前两集日期均为昨天。Transfer 后用 `PUT /api/v1/subscriptions/settings` 打开 `auto_delete_completed`，切换 Ended，再执行 `h.scheduled_search(id)`。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test subscription_e2e m4a_completed_state -- --test-threads=4`。预期旧实现首先在 `assert!(h.state.store().get_subscribe(id).unwrap().is_some())` 失败。关闭自动删除再测，断言保持 active、搜索启用、无完成通知标记，无下一季副作用。
- [ ] 在 [catalog_refresh_failures.rs](../../../crates/media/tests/catalog_refresh_failures.rs) 用可控时间和假 CatalogGet 先缓存两集，再让条目过期且刷新超时。验证展示读取仍能返回旧值，完成判定不能把旧值当新鲜数据。运行 `python3 scripts/with-build-lock.py cargo test -j4 -p media --test catalog_refresh_failures -- --test-threads=4`。
- [ ] 在 `crates/media/src/cache.rs` 和 `crates/media/src/client.rs` 为完成判定提供可识别新鲜度的目录读取，覆盖剧状态、季摘要和剧集列表。通过 `crates/api/src/catalog.rs` 的 Catalog 暴露同一季的计数和剧集证据。`cached_only` 只读有效缓存，无缓存或已过期时返回未知，避免触发 HTTP。展示路径保留原有降级能力。
- [ ] 在 `crates/api/src/completion.rs` 的 `completion_units` 中先核对整季，再按 `episode_from` 裁切。优先使用[对应季的 episode_count](../../../crates/media/src/metadata.rs#L530-L540)。仅明确只有一季且目标为第 1 季时才可用全剧总数核对。多季禁止用全剧总数代替单季。计数缺失且无可靠替代、来源冲突、重复集号、缺号或有效唯一集数不符均返回 `CompletionUnits::Indeterminate`。保留未来播出日期和未完结状态的阻断逻辑。
- [ ] 让状态发布和自动删除前的复核都遵守这一结果。未知时维持追踪状态、JobDef 和既有通知标记，不创建下一季、不删除。补测 E03 出现但未入库、E03 入库后正常完成、从 E02 开始订阅、第二季集数小于全剧总数、E01/E01/E03 和未来集。既有正常完结夹具要显式提供可信计数。
- [ ] 重跑上述两条命令，确认计数冲突时订阅保留、证据完整后按开关执行一次清理。单独提交代码与测试 `fix(api): require complete season evidence before closing subscriptions`。

## 任务 2　P2 文件丢失后手动搜索仍返回没有缺失资源

**已复现**　两集全部 Transfer 并进入 completed 后，删除 E02 文件并清空测试下载器。定时搜索再次运行前调用手动搜索，返回 `409 subscription.no_missing_resources`，状态仍为 completed，搜索定义仍禁用。[预检查](../../../crates/api/src/http/subscription_missing.rs#L42-L62)已发现缺集，但[后续筛选](../../../crates/api/src/http/subscription_missing.rs#L240-L263)又用已保存的路径和历史 `grabbed_at` 排除了它，在[恢复状态前](../../../crates/api/src/http/subscription_missing.rs#L162-L180)返回。

- [ ] 从 [m4a_completed_state.rs](../../../crates/api/tests/subscription_e2e/m4a_completed_state.rs#L35-L77) 派生 `round35_missing`。删除 E02、`h.qb.remove_all()` 后立即带 TOKEN 向 `POST /api/v1/subscriptions/{id}/missing-resource-searches` 发送 `{}`。断言 HTTP 200、active 和 `search_def_enabled(&h, id) == Some(true)`。准备不同 enclosure 的 E02，运行排队的任务并检查下载器只新增这一集。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test subscription_e2e m4a_completed_state -- --test-threads=4`，先确认 409 与预期 200 的差异。
- [ ] 复用 [subscribe_library_read.rs](../../../crates/api/src/subscribe_library_read.rs#L49-L108) 和 [completion.rs](../../../crates/api/src/completion.rs#L181-L245) 的路径观察，在锁外得到快照、有效覆盖、确认丢失的单元及读取错误。修正 [ResolvedSubscribeFacts::evaluate](../../../crates/store/src/subscribe_library.rs#L125-L147) 直接复制已保存记录的行为。对保存路径也校验存在性，有效副本可覆盖失效记录。权限、超时等错误返回不可判定，不触发补抓。
- [ ] 修改 `crates/api/src/http/subscription_missing.rs`，让预检查、`missing_units` 与入队共用观察结果。进入 guard 后复核订阅、删除标志和 `subscribe_snapshot_is_current`，变化则拒绝过期请求。在最新 pending、活动下载或 Transfer 仍覆盖该集时继续去重。对已确认丢失且无在途资源的单元，跳过过期抓取标记的阻断，保留抓取历史和播出上限。
- [ ] 核对 `crates/api/src/worker.rs` 的事实加载和 [choose.rs](../../../crates/subscribe/src/choose.rs#L164-L168) 的筛选，确保替代候选实际可选。沿用现有入队失败处理与锁外 `finish_reactivated_subscribe`，不在 writer 内读文件。补测下载未结束、同集有副本、权限错误、并发暂停和替换后的第二次请求。
- [ ] 重跑定向命令，确认只补 E02，成功后可再次完成。单独提交 `fix(api): search confirmed lost episodes despite prior grabs`。

## 任务 3　P2 转为花絮后原订阅永久停搜

**已复现**　两集订阅完成后，向 `POST /api/v1/reidentify/extras` 提交其中一个 file_id，HTTP 200，Library 正片记录由两条变一条，文件仍在。订阅仍为 completed，JobDef 仍禁用。[花絮处理](../../../crates/api/src/http/reidentify/extras.rs#L57-L65)提交后直接返回。[改归其他 Media](../../../crates/api/src/http/reidentify.rs#L335-L369)也需要同类检查，后者仅做静态审查。

- [ ] 在 `crates/api/tests/subscription_e2e/m4a_completed_state.rs` 添加 `round35_extras`，复用任务 2 的两集 Transfer。保留路径，用 `{"file_ids":[file_id]}` 转为花絮，先断言 200 和正片台账只剩一条，再断言 active、搜索启用、下一轮只补原单元。另测重新识别到其他 Media 和仍有第二份正片的情况。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test subscription_e2e m4a_completed_state -- --test-threads=4`，确认旧实现得到 completed。
- [ ] 在 `crates/api/src/http/reidentify/extras.rs` 与 `crates/api/src/http/reidentify.rs` 取得实际提交变更的旧 Media、Library、路径和覆盖单元。用文件身份与版本复核旧归属。只有成功提交的变更产生恢复工作，后续别名写入失败也不能遗漏已提交的变更。释放 Library writer 与相关租约后再处理订阅。
- [ ] 对照 [保存路径归属](../../../crates/store/src/subscribe_library.rs#L49-L116)，按原订阅、单元和旧路径精确失效旧覆盖，防止路径仍存在时被当成未登记的 Transfer。保留合法的未登记目标、其他 Library 和并发写入的新路径。跨库失效失败时保留可重试的工作并记录错误，重试需幂等。
- [ ] 复用 [reactivate_completed_for_media](../../../crates/api/src/completion.rs#L531-L575) 复查原 Media 的受影响订阅。确认丢失后恢复追踪、清理该轮完成标记并同步 JobDef。仍有副本、已暂停或删除中则不恢复。重复处理同一事件不能重复入队。
- [ ] 重跑定向命令，再运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test subscription_e2e -- --test-threads=4`，检查重新识别后不会因旧路径立即再次完成。单独提交 `fix(api): recover affected subscriptions after file reclassification`。
