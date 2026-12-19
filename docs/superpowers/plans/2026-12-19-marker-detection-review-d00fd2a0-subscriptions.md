# 订阅完成、自动续订与清理修复方案

> **For agentic workers** — 实施时使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，逐项勾选 `- [ ]`。

**目标**　只有能证明本季完整且续订决策可靠时才清理订阅，恢复过程尊重用户已经提交的操作。

**架构**　目录与文件观测在锁外进行，写入前核对事件、策略和 Library 快照。用 Subscribe 库事务记录下一季创建结果，App 只处理仍未完成的设置写入。恢复任务丢失写入资格后立即退出。

**技术栈**　Rust 2024、axum、Tokio、SQLite、现有 Catalog 与 Jobs 测试夹具。

**依据**　审查范围为 `origin/main...feat/marker-detection`（`92eab65f...d00fd2a0`）。 参照[上轮订阅方案](2026-12-18-marker-detection-review-0846a529-subscriptions.md)和[目录决策缓存](../../../crates/media/src/cache.rs#L146-L156)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。项目尚未上线，按当前版本空库设计，不做升级或兼容。临时复现用例未写入仓库，实施时先补回归测试。测试在允许本地回环的环境运行，禁止访问真实外部服务。只提交实现与测试，不提交开发文档。 每库单写者，事务内不跨库，不持锁进行网络、文件 IO 或等待异步结果。每次实现独立验证后再提交。

**文件分工**　`crates/api/src/completion/effects.rs` 管续订决策、恢复及副作用，`crates/api/src/completion.rs` 管完成证据与清理。`crates/store/src/subscribe_completion.rs` 管事件，`crates/store/src/subscribe_retention.rs` 管订阅落库。测试统一放在 [g_m3_auto_next_season.rs](../../../crates/api/tests/subscription_e2e/g_m3_auto_next_season.rs)，复用 `after_app_failure_fixture(&h, false)`、`block_notice` 和 `tick_followups_at`。按任务补测试，文件超过 800 行前拆为同目录子模块。

**定向命令 S**　每项先跑一次确认失败，修复后重跑，最终整个模块必须通过。

`python3 scripts/with-build-lock.py cargo test -j4 -p api --test subscription_e2e g_m3_auto_next_season -- --test-threads=4`

## 复核重点

1. 目录源超时且有过期缓存时保留当前订阅，明确 404 仍允许清理。
2. 远端请求期间唯一副本消失时重新搜索，其他有效副本仍能满足覆盖。
3. 用户关闭自动续订或主动删除下一季后，原事件再次执行不撤销用户操作。
4. 扫描批次中途变为只读时，当前及后续到期事件的重试时间均保持不变。
5. 首次清理发生暂时冲突时，重启恢复测试覆盖完整退避窗口和幂等性。

## 任务 1　P1　缓存刷新超时会误删本季订阅

[prepare_next_season](../../../crates/api/src/completion/effects.rs#L269-L276) 用 `Ok(_)` 合并了未知和确认无数据。[目录适配层](../../../crates/api/src/catalog.rs#L616-L625) 已将 404 明确表达为 `Some(vec![])`。实测开启自动删除后，过期缓存刷新超时仍返回转移成功，订阅数为 0，待处理事件也为空。

- [ ] 写 `expired_next_season_timeout_keeps_completion_pending`。仿照 `SeasonNotFound` 实现可切换的 `media::CatalogGet`。以 `Tmdb::new_at` 在 1_000_000 秒预热 TMDB 100 的 S02E01，时钟推进 `DEFAULT_TTL_SECS + 1`，返回 `TmdbError::OriginTimeout`。先断言 `tmdb.completion_season_episodes("100", 2, false).unwrap().is_none()`。
- [ ] 使用上述 TmdbCatalog，设置 `auto_next_season=true` 和 `auto_delete_completed=true`，转移 S01E01。断言 `store.get_subscribe(id).unwrap().is_some()`、`store.pending_subscribe_completion(id).unwrap().is_some()`、无 S02。跑 S，当前第一条保留断言失败。
- [ ] 在 `effects.rs` 保持 `prepare_next_season(&ApiState, &SubscribeCompletionEvent, &Subscribe) -> Result<NextSeason, StoreError>`。非空 `Ok(Some(episodes))` 返回 Ready，空列表返回 Unavailable，`Ok(None) | Err(_)` 走 retry。未请求及无适用季号保持现有路径。禁止把过期展示缓存用作决策。
- [ ] 恢复目录源，推进到期时间执行两轮，断言仅一个 S02、本季及待办已清除。增加自动删除关闭时的保留用例，沿用 404 用例验证明确无下一季不会无限重试。重跑 S 和 `python3 scripts/with-build-lock.py cargo test -j4 -p media --test catalog_refresh_failures -- --test-threads=4`。
- [ ] 单独提交 `fix(subscribe): retry uncertain next-season lookups`。

## 任务 2　P1　查询下一季期间文件消失仍会清理本季

[恢复顺序](../../../crates/api/src/completion/effects.rs#L124-L162) 在外部查询前取得文件证据，[最终校验](../../../crates/store/src/subscribe_library_snapshot.rs#L55-L86) 仅比对数据库。实测查询 S02 时移走唯一 S01 文件，账本未动，转移返回成功，最终只剩 S02。

- [ ] 写 `missing_file_during_next_lookup_reactivates_parent`。开启自动删除，用 `FakeCatalog.on_completion` 在 S02 返回前移走临时目录内 `list_file_coverage()` 指向的唯一文件。保持数据库原样。跑 S，确认 `assert_eq!(state_of(&h, id), "active")` 失败。
- [ ] 在 `completion.rs` 让完整的 `CompletionEvidence` 携带已解析的 `Vec<store::SubscribeUnit>`。抽取 `observe_resolved_units(state: &ApiState, subscribe: &Subscribe, units: &[store::SubscribeUnit], catalog: Option<SubscribeCompletionCatalog>) -> CompletionEvidence`，复用 [observe_subscribe_library_facts](../../../crates/api/src/subscribe_library_read.rs#L49-L103) 与 `check_observed_units`，无需重复发目录请求。
- [ ] `effects.rs::resume_completion` 在慢查询后、`apply_effects` 加锁前重新观测。确定缺失走现有重新激活路径，无法判定保留事件。将新证据传给写前校验。自动删除前在锁外再次检查文件，锁内继续核对事件和快照。若只在删除前发现缺失，保留并重新激活父订阅，避免撤销已被用户编辑的子订阅。
- [ ] 重跑 S。首次观测发现缺失时应有 `search_def_enabled(&h, id) == Some(true)`、无完成通知标记、无 S02。补不可确认和另有有效副本两例，分别断言保留重试与正常完成。
- [ ] 单独提交 `fix(subscribe): refresh file evidence after catalog IO`。

## 任务 3　P1　恢复会重建已删除的下一季并覆盖用户设置

[发布下一季](../../../crates/api/src/completion/effects.rs#L348-L383) 先插入子订阅，再写两条 App 设置。若父关联写失败，重试把子行不存在视为从未创建，存在则再次写入自动续订。两条路径均已复现，DELETE 返回 200 后子订阅重新出现，PATCH 关闭后设置又变成 `Some("1")`。

- [ ] 写 `recovery_respects_deleted_successor` 和 `recovery_preserves_successor_opt_out`。仿照 `block_notice`，在临时 app.db 对 `subscribe.next_season_created:{id}` 的 INSERT 使用 `RAISE(ABORT,'fail_link')`。转移失败后确认 S02 可见，解除故障，分别 DELETE 子订阅或 PATCH `{"auto_next_season":false}`。先断言请求成功和即时状态，再重启并执行两次到期恢复。跑 S，确认 `get_subscribe(child)?.is_none()` 或 `get_setting(&key)?.is_none()` 失败。
- [ ] 在 `crates/store/src/schema/v1/subscribe.sql` 的完成事件表增加可空 `successor_id` 和 `successor_created` 标志，记录本事件创建或复用了谁。记录随父事件结束而释放，不能随子行删除级联消失。`subscribe_completion.rs` 读出该结果。保留 `event_id` 作为本事件预留的子 ID。
- [ ] 为 `subscribe_retention.rs` 的创建事务增加 `commit_followup_creation(&self, op: &SubscribeCreation, child: &Subscribe, event: &SubscribeCompletionEvent) -> Result<(), StoreError>`，复用普通创建的引用、重叠与 Jobs 逻辑。同事务检查父事件有效且无结果，写子行、Jobs 意图和结果。`crates/api/src/subscribe_create.rs` 的 `create_followup_with_pending_jobs` 接收事件。命中已有重叠订阅仅登记复用结果，不修改其设置。
- [ ] 解决子行提交到初始化设置之间的故障。让 `effects.rs` 在同一个 App 事务内初始化子设置并登记该事件的初始化回执。[用户 PATCH](../../../crates/api/src/http/subscriptions/patch.rs#L48-L69) 对同一子订阅写入显式开关时也要原子标记已设置，包括关闭时删除值的操作。失败须向调用者返回错误。避免父子锁嵌套，按子订阅串行处理设置和删除。恢复见已删除的子行只结束父事件，见已设置的子行跳过默认值，禁止重新插入或重复通知。清理回执随相关订阅生命周期完成。
- [ ] 重跑 S，再覆盖子行刚提交即中断、用户改覆盖范围、重叠已存在、重复恢复。断言子订阅最多一个，已删除子订阅无搜索任务，设置与用户最后一次成功操作一致，父事件最终可结束。运行 `python3 scripts/with-build-lock.py cargo test -j4 -p store subscribe -- --test-threads=4`。
- [ ] 单独提交 `fix(subscribe): persist successor decisions across retries`。

## 任务 4　P2　实例转为只读后仍写入退避时间

[recover_reserved](../../../crates/api/src/completion/effects.rs#L58-L89) 在批次开始检查准入，单项恢复因只读失败后仍调用 defer。实测同一时刻到期数从 1 变成 0，事件仍在。

- [ ] 写 `read_only_mid_sweep_does_not_defer`。通过 `block_notice` 留下待办，撤掉故障。S02 回调中调用共享状态的 `with_instance_writable(false)`，用固定 `now` 触发恢复。跑 S，断言 `assert_eq!(store.due_subscribe_completions(now * 1000, 32).unwrap().len(), 1)`。
- [ ] 在 `effects.rs` 每个事件开始及失败分支调用 `ensure_writes(state)`。失去资格或停机立即停止批次。`subscribe_completion.rs` 的退避更新在实际 Subscribe writer 获取后、写入之前再次执行准入检查，并按 event_id 限定更新。仅可写状态的可恢复错误写入 `now_ms + 30_000`。
- [ ] 重跑 S，增加同批第二条待办、等待 writer 时变为只读两例，断言均保持原到期时间。恢复可写后原时刻可以继续执行。普通故障仍应退避。
- [ ] 单独提交 `fix(subscribe): respect write admission during recovery`。

## 任务 5　P2　重启恢复测试没有跨过退避窗口

[现有测试](../../../crates/api/tests/subscription_e2e/g_m3_auto_next_season.rs#L243-L246) 连续两次调用 `unix_now() + 31`，第二次通常与第一次同秒。原套件、模块复跑和单例日志均重现失败。日志记录首次清理暂时受阻。临时副本测得 T 和 T+29 到期数为 0，T+30 为 1，推进后原断言全通过。此项属于测试时钟问题，未证明生产环境永久卡死。

- [ ] 先跑 S，保留原失败输出。将 `completed_recovers_after_restart_before_automatic_cleanup` 的两次调用改为固定 `let t = api::job_loop::unix_now() + 31` 后依次 `tick_followups_at(&h, t).await` 和 `tick_followups_at(&h, t + 30).await`。
- [ ] 若第一次已清理，第二次验证幂等。若仍有事件，校验同一事件在 T+29 未到期、T+30 到期。另用可控故障强制一次退避覆盖该路径。保留最终父行和事件消失、只有一个 S02 的断言，不加 sleep，不缩短生产退避。
- [ ] 重跑 S 和 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test subscription_e2e -- --test-threads=4`，要求零失败。
- [ ] 单独提交 `test(subscribe): advance recovery clock through backoff`。
