# 订阅完结证据与失败恢复修复方案

> **For agentic workers** — 实施时使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，逐项勾选 `- [ ]`。

**目标**　阻止两类误删订阅的情况，并在跨库写入失败后恢复自动下一季创建。

**架构**　对开放区间先核实目录集数，再将查询所用的 Media 身份与文件快照一起带到发布和删除前。用 subscribe.db 内的持久待办记录已完成但尚未处理的动作，锁外执行并按结果确认。

**技术栈**　Rust 2024、api、store、media、SQLite、Tokio、subscription_e2e。

**依据**　审查 `origin/main...feat/marker-detection`（`92eab65f...0846a529`）。[上一轮完成判定要求](2026-12-18-marker-detection-round-thirty-five-subscriptions.md)、[已完成订阅行为](../../../crates/api/tests/subscription_e2e/m4a_completed_state.rs)、[下一季契约](../../../crates/api/tests/subscription_e2e/g_m3_auto_next_season.rs)。

## 共同约束

遵守 [AGENTS.md](../../../AGENTS.md)。项目尚未上线，按当前版本空库设计，不做升级或兼容。下述复现来自临时夹具，实施时先把回归测试写入仓库。测试在允许本地回环的环境运行，禁止访问真实外部服务。只提交对应实现和测试，不提交开发文档。 目录、文件读取和通知均在锁外。不同数据库分别提交，禁止嵌套 writer。任务 1 可独立执行，任务 3 复用任务 2 的身份复核。

## 复核重点

1. 非目标季缺失计数时，已知集数的下界也不能超过全剧总数。
2. 不计特别篇，目标季完整且其他季缺失的计数未造成矛盾时保留合理的完成路径。
3. 查询途中 Media 的 TMDB 目标变化，旧结果不能停搜、通知或删除订阅。
4. 状态已发布后再发生身份变化，自动下一季和删除仍需复核。
5. 通知标记写入失败后可重启恢复，下一季只创建一次，已暂停、已删除和已重新激活的订阅不受迟到任务影响。

---

## 任务 1　P1 多季目录已有明确矛盾，仍自动删除订阅

[expected_season_count](../../../crates/api/src/completion.rs#L142-L184) 用 `Option::zip` 累加，碰到一个未知值就丢失整个和。只有季数、每季计数都齐全时才比较全剧总数。[解析器](../../../crates/media/src/metadata.rs#L552-L577)允许单季计数为空。实测目录宣称三季共三集，前两季各两集，第三季计数未知。S01 两集入库后开启自动删除，订阅被删除。这里能确定的是目录自相矛盾，无法由此推断 S01 真正的集数。

- [ ] 在 [round35_coverage.rs](../../../crates/api/tests/subscription_e2e/round35_coverage.rs#L42-L87) 新增 `partial_season_counts_cannot_hide_a_contradiction`。沿用开放区间和 `round35_import_first_two`，先设 Returning Series，完成 Transfer 后开启自动删除，再设 Ended。使用下面的数据和断言。

  ```rust
  *catalog.series_counts.lock() = (Some(3), Some(3));
  *catalog.season_counts.lock() = vec![(1, Some(2)), (2, Some(2)), (3, None)];
  h.scheduled_search(id).await.unwrap();
  assert!(h.state.store().get_subscribe(id).unwrap().is_some());
  assert_eq!(state_of(&h, id), "active");
  assert_eq!(search_def_enabled(&h, id), Some(true));
  ```

- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test subscription_e2e partial_season_counts -- --test-threads=4`，确认第一条保留订阅的断言失败。
- [ ] 在 `crates/api/src/completion.rs` 保持 `expected_season_count(meta: &media::TvCompletionDetails, season: u32) -> Option<u32>`。分别记录 `known_sum: u64` 和已知计数的季数。对每个 Some 累加，任何时候已知和大于已声明总数就返回 None。全部正季齐全且都有计数时还要验证精确相等。继续拒绝重复、越界和目标季零集。
- [ ] 参数化覆盖第三季整行缺失、未知项排第一、总季数未知、全量计数偏少、第三季未知但总数为 6 且 S01 证据完整。后者应正常完成。保留单季回退、特别篇排除以及指定结束集的既有行为。
- [ ] 重跑定向命令及 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test subscription_e2e round35_coverage -- --test-threads=4`，均应零失败。提交 `fix(subscriptions): reject inconsistent partial season counts`。

## 任务 2　P1 目录请求返回前更换 TMDB ID，旧结果仍会删除订阅

[读取目录](../../../crates/api/src/completion.rs#L68-L109)在[采集覆盖快照](../../../crates/api/src/completion.rs#L221-L251)之前。当前 [is_current](../../../crates/api/src/completion.rs#L211-L218) 只核对后者。临时用例在 TMDB 100 的季列表返回前通过 Store 将同一个 Media 改为 TMDB 200。100 已完结且有两集，200 无可验证的数据。原订阅仍被自动删除。复现直接更新 Media，未模拟完整的合并界面操作。

- [ ] 在 [fake_catalog.rs](../../../crates/api/tests/subscription_e2e/fake_catalog.rs#L68-L88) 加一次性 `on_completion` 回调，在 `completion_season_episodes` 返回旧结果前取出并释放夹具锁后执行。`tv_completion_details("200", _)` 返回 `Ok(None)`，100 返回 Ended、一季两集。
- [ ] 在 `crates/api/tests/subscription_e2e/round35_coverage.rs` 添加 `completion_rejects_retargeted_media`，沿用任务 1 的入库、开关和三条断言。回调执行 `let mut m = store.get_media(mid).unwrap().unwrap()`、`m.tmdb_id = Some("200".into())`、`store.update_media(&m).unwrap()`。另断言 `store.get_setting(&format!("subscribe.completed:{id}")).unwrap().is_none()`。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test subscription_e2e completion_rejects_retargeted_media -- --test-threads=4`，确认旧实现删除了订阅。
- [ ] 在 `crates/api/src/completion.rs` 新增内部 `CatalogIdentity { media_id: MediaId, revision: i64, tmdb_id: String }`。用同一次 Library 读快照取得 TV 类型、`media_revision` 和 TMDB ID，结束快照后才查目录。将原始身份随 `CompletionUnits` 传给 `CompletionEvidence` 和 `PublishedCompletion`，本地固定区间无需外部目录身份。
- [ ] 为 `CatalogIdentity` 添加 `is_current(&self, store: &store::Store) -> Result<bool, store::StoreError>`。发布前核对原 Media、类型、revision、TMDB ID 与可写状态。过期或不可确认则丢弃本次结果。`completion_for_observed_library` 和手动补搜也要避免使用过期的目录证据。
- [ ] 在 [下一季发布](../../../crates/api/src/completion.rs#L394-L488)、[完成通知](../../../crates/api/src/worker.rs#L288-L310) 和 [自动删除](../../../crates/api/src/completion.rs#L623-L685) 保留原身份并再次核实。跨库操作使用现有 Media 变更准入与幂等复查，失效时触发新身份下的覆盖复查，避免已完成状态长期停搜。保留用户主动删除路径。
- [ ] 用第二个屏障在完成发布后、创建下一季前切换身份。断言无旧身份的后续动作，恢复新目录后可重新判断，身份未变时仍能正常清理。重跑本任务命令及 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test subscription_e2e round38_merge_coverage -- --test-threads=4`，应全部通过。提交 `fix(subscriptions): bind completion decisions to the observed catalog identity`。

## 任务 3　P2 完成标记写入失败后，重试也不会创建下一季

[publish_completion](../../../crates/api/src/completion.rs#L325-L358) 先在 subscribe.db 写 completed，随后写 app.db 的完成通知标记。如果第二步失败，Transfer 返回错误。[skip_search](../../../crates/api/src/completion.rs#L504-L516) 在覆盖完整时直接返回。实测解除写入故障后再跑搜索及 Transfer，下一季数量仍为 0，预期 1。

- [ ] 在 `crates/api/tests/subscription_e2e/g_m3_auto_next_season.rs` 增加 `completed_retries_followup_after_app_failure`。沿用 `run(true)`，在最后一集 Transfer 前通过临时 app.db 注入故障，参考 [现有故障注入](../../../crates/api/tests/subscription_e2e/round38_merge_coverage.rs#L100-L164)。

  ```rust
  conn.execute_batch(&format!("CREATE TRIGGER fail_notice BEFORE INSERT ON settings WHEN NEW.key='subscribe.completed:{id}' BEGIN SELECT RAISE(ABORT,'synthetic App failure'); END")).unwrap();
  assert!(h.transfer(id).await.is_err());
  conn.execute_batch("DROP TRIGGER fail_notice").unwrap();
  h.scheduled_search(id).await.unwrap();
  h.transfer(id).await.unwrap();
  ```

- [ ] 按现有 `run` 过滤原订阅后断言 `assert_eq!(others.len(), 1)`，目标为 S02。运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test subscription_e2e completed_retries_followup -- --test-threads=4`，确认现有实现得到 0。
- [ ] 在 [subscribe.sql](../../../crates/store/src/schema/v1/subscribe.sql) 增加每个订阅当前完成事件的待办，按订阅 ID 与独立事件 ID 标识，保存原覆盖范围、目录身份和待处理步骤。把状态切换和待办插入放在 [Subscribe 写入口](../../../crates/store/src/subscribes/connection.rs#L496) 的同一个事务中。删除或重激活时使原事件失效，迟到的确认只能删除匹配事件。
- [ ] 在 `crates/api/src/completion.rs` 把已接受的后续动作收敛到 `resume_completion(state: &ApiState, id: SubscribeId) -> Result<(), store::StoreError>`。正常路径立即调用，`skip_search` 命中 completed 且仍有待办时也调用。重试先重新观察覆盖、身份和当前设置。按现有完成标记去重通知，使用 `next_created_key` 与订阅重叠检查去重下一季。可重试错误保留待办，要求创建下一季时先完成该步骤再自动删除。
- [ ] 在 `crates/api/src/job_loop.rs` 参照 [recover_due](../../../crates/api/src/subscribe_coverage_review.rs#L45-L78) 分批重试到期事件。将失败留给下一次调度，避免依赖已禁用的 SubscribeSearch。补测进程重开、重复 tick、故障期间暂停或删除、已有下一季、开启自动清理和 wash_cut。
- [ ] 重跑定向测试及 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test subscription_e2e -- --test-threads=4`。验证恢复后恰有一个 S02，原事件无残留，其他订阅可继续处理。提交 `fix(subscriptions): persist and retry completion follow-up work`。
