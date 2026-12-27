# 通知交互的按钮有效期与消息去重 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 确保旧按钮不能操作新选择，不同聊天的同号消息互不影响，跨话题的回复不会选中其他会话的作品。

**Architecture:** 所有入站指令保留逐次授权和同会话串行处理。按钮只引用生成它时的结果集，消息去重和会话状态分别按各自的作用范围存储。

**Tech Stack:** Rust 2024、InteractiveRouter、Telegram 入站驱动、SQLite、已有离线依赖。

**Spec:** [AGENTS.md](../../../AGENTS.md)、[docs/design/notification-and-messaging.md](../../../docs/design/notification-and-messaging.md)。

## Global Constraints

- 审查范围为 `origin/main@92eab65f...feat/marker-detection@efae7f5c`。以下均为待实施步骤，当前只交付方案，不改产品代码、不提交。
- 从仓库根目录执行命令。先用公开接口重现，再做最小修复，最后复跑新用例与原有对照。每条过滤命令必须命中目标用例，0 项不算通过。
- SQLite 是唯一事实来源。读走读池，每库一个 writer，写事务内复核准入。禁止嵌套 writer 或持锁跨 `.await`、网络或文件 IO。跨库操作必须可恢复。
- 不加兼容层或迁移垫片。生产 Rust 文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。普通构建和测试一律用仓库包装器，最多并发两组，临时文件放在 `/tmp`。
- 保持配对先于授权，非配对操作逐次复核绑定、管理员身份和启用状态。保留入站去重容量 512、会话有效期 10 分钟、最多 1024 条会话、8 个作品和 5 个 Torrent 候选。测试不联系真实机器人、站点或下载器。

---

## Review Focus

[审查总览](2026-12-27-marker-detection-review-efae7f5c-index.md) · [复现补丁和运行记录](2026-12-27-marker-detection-review-efae7f5c-reproductions.md)

| 编号 | 优先级 | 影响 | 核心位置 |
|---|---|---|---|
| C1 | P1 | 点击旧消息的按钮会订阅另一部作品或提交另一条 Torrent | [生成与解析按钮](../../../crates/api/src/notifications/interactive/commands.rs#L37) |
| C2 | P2 | 另一聊天中相同编号的消息被丢弃，同一群内的不同话题共用候选列表 | [去重与会话](../../../crates/api/src/notifications/interactive/mod.rs#L158) |

两项均扩展 [notification_interactive.rs](../../../crates/api/tests/notification_interactive.rs#L625)。使用[复现附录](2026-12-27-marker-detection-review-efae7f5c-reproductions.md)的 `review_chat` 和四个测试。附录直接调用入站路由，检查文字回复、已保存的 Subscribe 和下载器收到的 Torrent 内容。

### Task C1 · P1 · 旧按钮指向当前列表，导致误订阅和误下载

**证据**　[搜片](../../../crates/api/src/notifications/interactive/commands.rs#L284)、[选片](../../../crates/api/src/notifications/interactive/commands.rs#L326)和[搜种子](../../../crates/api/src/notifications/interactive/commands.rs#L436)产生的按钮只存序号或动作。后续回调通过最新的 `session.selected` 或 `session.torrent_candidates` 找目标。用户在同一话题先选《三体》，再选《三体（美国版）》，回到第一条详情点“添加订阅”，实测新增了美国版第 1 季。不同的 callback ID 代表不同点击，消息去重无法识别这个问题。

**Files**　改 `crates/api/src/notifications/interactive/mod.rs` 中的 `ChatSession`，改 `crates/api/src/notifications/interactive/commands.rs` 中的列表替换及回调分派。新增 `crates/api/src/notifications/interactive/buttons.rs` 负责短字符串编解码，并在 `mod.rs` 登记。测试更新 `crates/api/tests/notification_interactive.rs` 中原本直接构造旧格式回调的用例。

- [ ] 新增 `review_efae_old_subscription_button`。保留第一次详情返回的真实按钮。注意 [inbound](../../../crates/api/tests/notification_interactive.rs#L331) 默认有话题，而 [callback_msg](../../../crates/api/tests/notification_interactive.rs#L350) 默认没有，必须把同会话的回调设成同一话题，否则只会测到会话隔离。

```rust
let (_tmp, store, ch, td) = review_chat();
let router = InteractiveRouter::new(td.deps);
router.handle_inbound(inbound(ch, "s1", "tg-admin", "三体")).await.unwrap();
let one = router.handle_inbound(inbound(ch, "s2", "tg-admin", "1")).await.unwrap();
let old = one.buttons.iter().flatten().find(|b| b.label == "添加订阅").unwrap();
let two = router.handle_inbound(inbound(ch, "s3", "tg-admin", "2")).await.unwrap();
assert!(two.text.contains("美国版"));
let mut msg = callback_msg(ch, "10", "tg-admin", &old.callback_data);
msg.thread_id = Some("thread-1".into());
let reply = router.handle_inbound(msg).await.unwrap();
assert!(store.list_all_subscribes().unwrap().is_empty(), "{}", reply.text);
assert!(reply.text.contains("过期"));
```

- [ ] 新增 `review_efae_old_download_button`。用两个顺序不同的列表，旧首项为 MTeam 2160p，新首项为 CHDBits 1080p。重放旧下载按钮，实测离线下载器收到 `Three.Body.S01.1080p.WEB-DL.H264-GRP`。预期返回过期且离线下载器没有收到 Torrent。再点击新按钮，校验实际收到的 Torrent ID 与展示一致。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 review_efae_old_ -- --test-threads=4
```

- [ ] 给 `ChatSession` 增加 `catalog_token`、`selection_token`、`torrent_token` 三个 `Option<String>`。生成每份成功的结果时使用 `uuid::Uuid::new_v4().simple().to_string()`。按钮协议采用 `sel:<token>:<序号>`、`act:<token>:sub`、`act:<token>:dl`、`dl:<token>:<序号>`，只传当前阶段的一个标识。校验长度、分段个数、合法动作和序号范围，拒绝旧格式。不要把标题、下载地址或账号信息放进按钮。

```rust
let token = uuid::Uuid::new_v4().simple().to_string();
session.selection_token = Some(token.clone());
session.selected = Some(candidate.clone());
session.torrent_token = None;
session.torrent_candidates.clear();
let buttons = vec![vec![
    OutboundButton { label: "添加订阅".into(), callback_data: format!("act:{token}:sub") },
    OutboundButton { label: "搜索种子".into(), callback_data: format!("act:{token}:dl") },
]];
```

- [ ] 在 `handle_callback` 入口先验证操作所属阶段，验证完成才查序号及调用原业务方法。缺少标识、会话过期或标识不一致时直接回复，不刷新会话时间，不调用业务写入。示例中的 `data` 是已去除两端空白的回调数据。

```rust
let expired = || InteractiveReply::text("这个按钮已过期，请使用最新消息中的按钮。");
let mut parts = data.split(':');
let (Some(kind), Some(token), Some(arg), None) =
    (parts.next(), parts.next(), parts.next(), parts.next()) else { return expired(); };
let expected = match kind {
    "sel" => &session.catalog_token,
    "act" => &session.selection_token,
    "dl" => &session.torrent_token,
    _ => return expired(),
};
if expected.as_deref() != Some(token) { return expired(); }
match (kind, arg) {
    ("act", "sub") => create_subscribe_for_selected(deps, user, None, session).await,
    ("act", "dl") => search_torrents_for_selected(deps, session).await,
    ("sel", n) => match n.parse::<usize>() {
        Ok(i) if (1..=MAX_CATALOG_CANDIDATES).contains(&i) => select_candidate(i, session),
        _ => expired(),
    },
    ("dl", n) => match n.parse::<usize>() {
        Ok(i) if (1..=MAX_TORRENT_CANDIDATES).contains(&i) => submit_torrent(deps, user, i, session).await,
        _ => expired(),
    },
    _ => expired(),
}
```

- [ ] 新的搜片结果替换三个阶段，选片只替换选择与种子阶段，同一搜片列表仍允许改选。重新搜种子只替换种子阶段。成功返回空列表时同样清除对应旧选择及其下游状态。文本 `1`、`s 2`、`d`、`d1` 的原有交互继续有效。
- [ ] 复跑两项测试。原[正常回调链](../../../crates/api/tests/notification_interactive.rs#L690)从实际响应取回按钮，再用不同 callback ID 点击。补测回复空列表、过期后重搜、无效序号、重复投递和管理员被停用。所有发出的回调数据限制在 1–64 字节内。后续可独立提交 `fix(api): bind interactive actions to the result that created them`。

### Task C2 · P2 · 聊天之间丢消息，同一聊天里的话题互相干扰

**证据**　[Telegram 驱动](../../../crates/api/src/notifications/drivers/telegram_inbound.rs#L298)分别解析 chat、message 和 thread。普通消息编号只在对应聊天范围内唯一。[入站去重](../../../crates/api/src/notifications/interactive/mod.rs#L179)使用渠道和原始编号，两个聊天都收到 41 时，第二个请求在授权前直接被丢弃。另一方面，[会话键](../../../crates/api/src/notifications/interactive/mod.rs#L242)只有渠道和聊天，未区分发信人和话题。即使 C1 已修复，文字指令仍能读到别的话题中的候选。

**Files**　改 `crates/api/src/notifications/interactive/mod.rs`，新增 `crates/api/src/notifications/interactive/session.rs` 并在父模块登记。更新 [设计文档入站流水线](../../../docs/design/notification-and-messaging.md#L247) 对归一化消息标识与会话的定义。保持出站 NotificationHub 的去重策略不变。

- [ ] 新增 `review_efae_same_message_id_in_two_chats`，先在第二个聊天中发送编号 40，确认该聊天可以收到正常回复。再发两条不同聊天的 41，最后重复第一条。增加 `review_efae_text_selection_is_thread_local`，在话题 1 搜片，话题 2 回复“2”，要求找不到话题 1 的作品，话题 1 仍可正常选择。

```rust
let a = inbound(ch, "41", "tg-admin", "/help");
let mut b = a.clone();
b.chat_id = "other-chat".into();
let mut control = b.clone();
control.message_id = "40".into();
let expected = router.handle_inbound(control).await.unwrap();
assert!(!expected.text.contains("未授权"));
assert!(router.handle_inbound(a.clone()).await.is_some());
assert_eq!(router.handle_inbound(b).await.expect("second chat was suppressed"), expected);
assert!(router.handle_inbound(a).await.is_none());
```

- [ ] 运行以下命令，旧实现漏掉第二条 41，另外一个话题能选中美国版。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 review_efae_same_message_id_in_two_chats -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 review_efae_text_selection_is_thread_local -- --test-threads=4
```

- [ ] 普通消息和回调使用分开的标识类型。`MessageDedupe.order` 与 `map` 都保存 `DeliveryKey`，`check_and_insert` 接受一个完整键。保留空标识不参与去重的规则。会话使用 `ChatKey`，按授权结果核实会话所有者，绑定改变时丢弃旧状态。

```rust
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
enum InboundId { Message(String), Callback(String) }
type DeliveryKey = (NotificationChannelId, String, InboundId);
type ChatKey = (NotificationChannelId, String, String, Option<String>);
fn delivery_key(msg: &InboundMessage) -> Option<DeliveryKey> {
    let id = match &msg.callback {
        Some(cb) if !cb.callback_id.is_empty() => InboundId::Callback(cb.callback_id.clone()),
        None if !msg.message_id.is_empty() => InboundId::Message(msg.message_id.clone()),
        _ => return None,
    };
    Some((msg.channel_id, msg.chat_id.clone(), id))
}
fn chat_key(msg: &InboundMessage) -> ChatKey {
    (msg.channel_id, msg.chat_id.clone(), msg.platform_user_id.clone(), msg.thread_id.clone())
}
```

- [ ] 现有 [chat_lock](../../../crates/api/src/notifications/interactive/mod.rs#L244) 跨越了配对、鉴权和网络操作。用按 `ChatKey` 的有界队列保持同会话有序，每个条目持有 `InboundMessage` 和 `oneshot::Sender<Option<InteractiveReply>>`。注册表锁只保护登记、换出与取下一项。队列由一个消费者顺序调用原有配对、鉴权、命令和保存流程，释放锁后才执行异步工作。队列空时在同一次临界区内撤销消费者。回收过期空闲会话，不驱逐正在处理的队列。
- [ ] 将“已接收入队”和去重登记放在同一短临界区。满载时返回可重试的忙提示，不留下已消费的编号。并行发送不同话题、相同话题、重复回调、同号普通消息和回调，验证独立性与同会话顺序。保留配对失败计数、管理员撤权、空 callback ID 和会话过期测试。后续可独立提交 `fix(api): scope inbound deduplication and conversations to their owners`。

## 模块验收

- [ ] 复跑所有通知交互集成用例，确认无真实网络请求。更新文档中的回调格式和过期行为，不改变公开 HTTP 路由。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 notification_interactive:: -- --test-threads=4
```
