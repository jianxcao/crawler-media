# 第 27 轮单集检测准入与清除标记修复方案

> 实施时使用 Superpowers `subagent-driven-development` 或 `executing-plans`。逐项执行，验证通过后勾选对应步骤。

**目标**　Library 隐藏后不再接受迟到的单集检测。清除当前文件的标记后，控制面板、章节和截图状态一致。

**架构**　把文件观察保留在写锁外，在 Library 写事务内核对检测目标。前端清除后通过只读章节查询更新当前选择，普通浏览和用户主动同步继续使用原有解析流程。两个任务可以独立实施。

**技术栈**　Rust、axum、SQLite、React、TypeScript、Node 测试运行器。

**依据**　审查 `92eab65fba45ef0ff3a158dab955796bee93e4b0..58a9fac1`。参见 [删除 Library 的仓库规则](../../../AGENTS.md#L52)、[ADR-0012](../../adr/0012-library-removal.md)、[章节读取与标记控制契约](../../api-contracts/self.md#L47-L53)。

## 审查实测

在 `58a9fac1` 的隔离用例中确认两条路径，未访问外部服务。

- 对无媒体信息缓存的单集，在读取 STRM 时执行 `begin_library_removal`，恢复请求后仍收到 HTTP 200 和 `queued=true`，新任务类型为 `media_probe`。
- Rust 用例先核实 `delete_file_marker_checked` 已删除标记，再让同一单集的章节解析器读取有效的 TheIntroDB 桩响应，持久来源重新变成 `theintrodb`。独立 React 用例挂载实际面板和章节 Hook，模拟同一接口行为，出现“已清除”、清除按钮消失、章节仍有片头三者并存的结果。

## 共同约束

- 媒体信息 worker 默认 1、远程读取并发默认 1、读取间隔默认 500 ms。不要修改配置或引入额外的远程音频读取。任何锁均不得跨文件 IO、网络或 `.await`。
- 只使用本地临时目录、注入的探测器和 TheIntroDB 桩。断言 HTTP 回执、持久任务、标记与真实渲染结果。用明确的同步点控制时序，避免用延时推测先后。
- 每项先运行新失败用例，核对预期失败原因，再实施和回归。运行命令时检查过滤器确实选中用例。仅提交本项源码、测试和相应接口约定。

## 重点复核

| 输入 | 必须观察到的结果 | 任务 |
| --- | --- | --- |
| 单集媒体信息无缓存，读取 STRM 时 Library 已开始移除 | 返回 409，不在取消之后新增探测 | 1 |
| 同集两个版本，其中一个在落库前改绑 | 整批回滚，另一个版本没有新任务或误取消 | 1 |
| Library 仍有效，后台暂停，用户显式发起检测 | 缓存命中和未命中均保留显式检测语义 | 1 |
| 当前单集可查到云端时间戳，用户点击清除 | 刷新后标记为空，合成章节和旧截图同步移除 | 2 |
| 清除后切换集数、文件，或用户再次主动同步 | 迟到结果不能污染新选择，显式同步仍可恢复标记 | 2 |

## 任务 1　在落库前验证单集所属 Library 与文件覆盖

**位置**　`crates/api/src/http/marker_control/detect.rs`、`crates/api/src/probe_manager/fingerprint_control.rs` 中的 `persist_episode_marker_batch` 和 `persist_episode_marker_unit_in_tx`。参照 `crates/api/src/probe_manager/query.rs`、`crates/store/src/probe_tasks/connection.rs` 及 `crates/store/src/library_deletion/connection.rs`。

**接口与断言**　在 `fingerprint_control.rs` 的事务中使用 `LibraryConnection::file_coverage_by_id` 和 `library_accepts_work`。用 `assert_eq!(status, StatusCode::CONFLICT);`、`assert_eq!(body["error"]["code"], "markers.conflict");` 和 `assert!(store.active_probe_job_for_scope(&format!("ledger:{fid}")).unwrap().is_none());` 验证没有迟到新任务。

- [x] **写失败用例**　在 `crates/api/tests/marker_standalone_control/manual_async_obs.rs` 旁新增 `manual_async_obs/episode_removal.rs` 并在父模块引入。`round27_episode_detect_after_freeze` 用 `seed_strm_episode` 生成第 1 季第 1 集，保留另一 TV Library，删除该文件的媒体信息缓存。用 `replace_with_fifo` 和 `spawn_fifo_writer_once` 在 `current_source_version` 读取时阻塞请求。
- [x] **确认失败**　发起 `POST /api/v1/libraries/{id}/items/{media_id}/markers/detect`，请求体含 `season=1`、`episode=1`、当前 `file_id` 和 `mode=recapture`。等 FIFO 打开，调用 `begin_library_removal`，完成取消后放行原内容。断言返回 `409 markers.conflict` 且目标没有新增活动任务。当前 `ledger_is_missing` 只检测非空 `missing_at`，未命中缓存的 `media_probe` 又绕过了可选探测的准入检查。
- [x] **实施事务校验**　在现有 Library 写事务中、取消休眠任务和创建或复用任务之前，使用同一个 `LibraryConnection` 检查 `library_accepts_work` 并重新读取目标覆盖。校验文件仍存在、`Present`、`Published`，且 Library、Media、文件版本与唯一 `UnitKey` 仍匹配已选目标。若需要新增函数，使用 `validate_episode_target(&store::LibraryConnection<'_>, &PreparedEpisodeMarkerTarget) -> Result<(), BatchPersistErr>`。业务变化映射到 `Conflict`，数据库故障保留 `Store`。
- [x] **保证整批有效**　所有目标在同一写事务内校验。任一目标失效即回滚，事务成功后才能通知取消、分配 worker 或返回新任务。不要把后台自动探测的开关条件加到显式检测上。补充删除完成、改绑到另一集、混合版本回滚、缓存命中和后台暂停对照。
- [x] **回归并提交**　先运行下面第一条命令，修复后两条均应通过。检查被移除 Library 没有新任务，存活 Library 的任务继续。提交 `fix(api): revalidate episode targets in the probe transaction`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 round27_episode -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 marker_standalone_control -- --test-threads=4
```

## 任务 2　清除后的章节刷新只展示已保存结果

**位置**　`web/components/library-item/marker-control-panel.tsx`、`web/components/library-item/item-chapters-section.tsx`、`web/components/library-item-detail-view.tsx`、`web/components/library-item/use-item-chapters-and-probe.ts`、`web/lib/chapter-frame-task.ts`、`web/lib/api/libraries/chapters.ts`。后端修改 `crates/api/src/http/library_chapters.rs`、`crates/api/src/marker_resolver.rs` 与 `docs/api-contracts/self.md`。保持 `crates/api/src/http/marker_control/manual.rs` 中的版本校验和截图任务通知。

**接口与断言**　将 `onChanged` 和 `onMarkersChanged` 统一为 `(change?: { kind: "cleared"; target: ChapterTarget }) => void`。给 `fetchItemChapters` 在 `signal` 后增加 `storedOnly = false`。在 `marker_resolver.rs` 实现 `stored_item_chapters(store: &store::LibraryConnection<'_>, row: &FileCoverage, unit: UnitKey) -> Result<Vec<ChapterMarker>, store::StoreError>`。刷新后检查 `assert.equal(storedMarker, null);`、`assert.equal(chapters.some(c => c.title === "片头"), false);` 和 `assert!(store.get_file_marker(fid, unit).unwrap().is_none());`。

- [x] **写前端失败用例**　在 `web/test/marker-standalone-control.test.mjs` 真实挂载 `MarkerControlPanel` 和 `useItemChaptersAndProbe`，选中单集文件，初始化为有锁的人工标记。桩共用一个标记状态，DELETE 后置空，普通章节请求如无标记则模拟成功解析 TheIntroDB 并写回，仅读取已保存状态的请求保持空。点击“清除”，等待章节和截图状态刷新完成。断言标记仍为空、没有合成片头且面板状态一致。
- [x] **确认失败并补后端用例**　现有顺序是 DELETE、读到空标记、重新请求章节，最后一步可以发布云端结果，面板此时已停止轮询。在 `crates/api/tests/theintrodb_resolution.rs` 复用已知时长、单集 STRM、已启用云端且无内嵌时间点的夹具。补同一文件删除后的 HTTP 读取测试，覆盖带有普通实体章节的缓存，证明普通章节仍保留。
- [x] **提供只读模式**　给现有成员章节 GET 增加明确的 `stored_only=true` 查询选项，仅在该模式下复用访问控制、当前版本及选集检查，读取已缓存的实体章节与该单元当前正式标记，再合成展示章节及有效截图 URL。没有缓存时允许空列表。此分支不调用探测、云端查询、发布或清空缓存。文档写明该模式与普通 GET 的差异。若查询类型与生成路由共享，限定选项仅对 GET 生效。
- [x] **传递删除事件**　从 `handleDeleteMarker` 向 `onChanged` 传递删除动作及目标 `file_id`、季集和当前作用域。详情页只为仍选中的同一目标调用只读刷新。让 `fetchItemChapters` 和章节会话显式传递读取模式，截图状态轮询触发的后续读取沿用本次模式。避免同一次删除触发第二条普通 `discover()`。保留切换目标时的中止与过期结果过滤。
- [x] **验证用户看到的最终状态**　对比未启用云端、带有普通章节、清除非当前集、切换版本和显式 `theintrodb_only`。确认删除动作本身不会创建标记，用户再次主动同步仍能取回有效时间戳。对其他操作保持已有刷新行为。提交 `fix(markers): refresh stored chapters without republishing cleared markers`。

```sh
python3 scripts/with-build-lock.py pnpm --dir web exec node --test test/marker-standalone-control.test.mjs
python3 scripts/with-build-lock.py cargo test -j4 -p api --test theintrodb_resolution -- --test-threads=4
python3 scripts/with-build-lock.py pnpm --dir web typecheck
```
