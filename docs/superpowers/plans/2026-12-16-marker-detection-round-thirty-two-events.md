# 第 32 轮 · 插件事件顺序与分库领取修复方案

> **For agentic workers** — 实施时必须使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，用 `- [ ]` 逐项跟踪。

**目标**　同一实体的后续事件不能越过待分发的前序事件。任一库短暂不可写时，其他库已经领取的事件仍正常投递。

**架构**　Store 为到期查询和事务领取复用同一条前序判定。API 汇总每个库成功领取的批次，单独带回需要重试的信号。

**技术栈**　Rust 2024、SQLite、rusqlite、Tokio、回环 Webhook 夹具。

**依据**　审查 `92eab65f...8ac6af34`。[同实体顺序约束](../../../crates/api/src/plugins/events.rs#L556-L581)、[既有顺序测试](../../../crates/store/tests/plugin_events/main.rs#L210-L262)、[分库写入](../../../crates/store/src/writers.rs#L223-L238)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。各库独立提交，不嵌套 writer，不跨等待或网络请求持锁。保留 6 秒租约、5 次尝试上限、每库 32 条领取上限及现有 nonce 校验。只使用临时库和回环服务。

## 复核重点

1. 同毫秒事件 ID 字典序与实体序号相反，前序分发失败仍应阻挡后序，见任务 1。
2. 前序分发确认零订阅者后，后序立即可以领取，见任务 1。
3. 字符串 ID 相同但实体类型不同，或另一实体已到期，仍可投递，见任务 1。
4. Library 写入繁忙，Subscribe 回执首轮仍能完成，见任务 2。
5. 首库失败仍尝试后续健康库，恢复后不重复投递已完成项，见任务 2。

## 任务 1　P2 较早事件尚未完成分发时，后续事件可以先送达

[待分发分页](../../../crates/store/src/plugin_events/queries.rs#L110-L130)按 created_at 和 event_id 排序，[转移事件](../../../crates/api/src/plugins/event_builders.rs#L161-L179)使用随机后缀。序号 2 先生成投递记录，序号 1 随后分发失败，内存 deferred 集合只影响之后的循环。[领取条件](../../../crates/store/src/plugin_events/transitions.rs#L60-L86)只看到已有的投递记录。

已用 `library.sql` 和生产领取条件在内存 SQLite 复现。时间均为 100，事件 z 为序号 1 且 pending，a 为序号 2 且 seeded，当前选出 a。增加下述条件后结果为空，确认 z 无订阅者后重新选出 a。此验证覆盖 SQL，尚未运行 Rust 调度器。

- [ ] 新建 `crates/store/tests/plugin_events/ordering.rs`，在 `crates/store/tests/plugin_events/main.rs` 注册 `mod ordering;`。新增 `round32_pending_predecessor`，依次 emit z、a，复用 `super::sample_event` 与 `super::claim_p1`，只给 a 执行 `seed_event_fanout`。

```rust
assert!(store.list_due_deliveries(db, Some("p1"), 100, None, Some(10)).unwrap().items.is_empty());
assert!(claim_p1(&store, db, 100, 6_000).is_empty());
```

- [ ] 分别在独立夹具为 z 分发给 p1 或空列表。断言前者先领 z，完成后再领 a，后者 `assert_eq!(claim_p1(&store, db, 100, 6_000)[0].event.event_id, "a")`。再加入不同实体、同 ID 不同类型的可投递记录，确认不会一起阻塞。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p store --test plugin_events round32_pending_predecessor -- --test-threads=4`，确认现状提前返回 a。
- [ ] 在 `crates/store/src/plugin_events/queries.rs` 声明 `pub(super) const NO_PENDING_PREDECESSOR: &str`，让 `list_due_deliveries` 与 `transitions.rs` 的 `claim_due_deliveries` 在分页之前共同加入此谓词。保留同插件活动租约、重领及死信判定。

```sql
NOT EXISTS (
  SELECT 1 FROM plugin_event_outbox earlier
  WHERE earlier.entity_type = d.entity_type AND earlier.entity_id = d.entity_id
    AND earlier.entity_sequence < d.entity_sequence AND earlier.fanout_state = 'pending'
)
```

- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p store --test plugin_events -- --test-threads=4`，确认分页、重领、死信放行及新测试均通过。
- [ ] 单独提交 `fix(store): block delivery behind pending entity fanout`。

## 任务 2　P2 后一个库领取失败会丢弃此前已领取的批次

静态审查。[跨库循环](../../../crates/api/src/plugins/events.rs#L596-L619)用 `?` 整体退出，[调用方](../../../crates/api/src/plugins/events.rs#L255-L271)直接返回。此时 Subscribe 的[事务](../../../crates/store/src/plugin_events/transitions.rs#L112-L142)已经提交 delivering 且增加 attempt_count。即使 Library 没有事件，writer 超时也会让这批记录空等租约并消耗尝试次数。

- [ ] 在 `crates/api/tests/plugin_event_dispatcher/round31.rs` 增加 `round32_partial_claim`，复用 `download_event(true, true)`。在独立测试线程用 `store.with_writer` 和通道控制 Library writer 竞争。确认锁已取得后调用 `api::drain_plugin_events_for_test(&env.state, now).await`，结束后释放并 join。另用 App 写竞争覆盖首库错误，保持读取可用。

```rust
let row = receipt(&env.state);
assert_eq!(row.status, OutboxDeliveryStatus::Delivered);
assert_eq!(row.attempt_count, 1);
api::drain_plugin_events_for_test(&env.state, now + 10_000).await;
assert_eq!(receipt(&env.state).attempt_count, 1);
```

- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_3 round32_partial_claim -- --test-threads=4`。Library 竞争时首轮实际为 Delivering，App 竞争时为 Pending。
- [ ] 在 `crates/api/src/plugins/events.rs` 定义 `type ClaimGroups = BTreeMap<String, Vec<(OutboxDb, ClaimedOutboxDelivery)>>`。使 `claim_due_grouped_by_plugin(store: &Store, now_ms: i64) -> (ClaimGroups, bool)` 逐库收集成功项，失败记录 db、error 与重试标志并继续。
- [ ] 在 `drain_ctx` 合并 `any_retry |= claim_retry`，照常投递已领取的各组，空组也保留重试标志。保留 spawn_blocking 异常处理，不把已经持久化的租约手动归零。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_3 plugin_event_dispatcher -- --test-threads=4`。确认首轮健康库已完成、恢复后无重复，真正的失败仍受重试上限约束。
- [ ] 单独提交 `fix(api): deliver successful outbox claims across partial database failures`。
