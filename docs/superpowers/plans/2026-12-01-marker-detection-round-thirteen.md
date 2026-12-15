# 片头片尾检测分支第十三轮审查修复方案

> 实施时可用 `superpowers:executing-plans` 或 `superpowers:subagent-driven-development` 逐项执行。每一项以公开入口的失败用例开始，验证通过后在当前分支独立提交。

**受审范围**　`feat/marker-detection` 的 `630716ca9e2451d2ba533b31af1b50cbc532e40d`，相对 `origin/main` 的合并基点 `92eab65fba45ef0ff3a158dab955796bee93e4b0`。

**目标**　让失败的下载可以重试，让后台云端响应尊重并发发布的标记，让管理员和 API 客户端能根据准确的任务状态、错误原因和文件版本操作。

**架构与约束**　Rust/Axum 处理请求，SQLite 保存下载操作、标记与探测任务，React/TypeScript 展示服务端结果。下载状态和占位使用 Subscribe 库，标记比较和写入使用 Library 库。网络请求在事务外执行，读取诊断沿用同一 Library 读快照。接口验证使用本地回环服务和临时数据库。[仓库规则](../../../AGENTS.md) · [云端标记发布规则](../../design/marker-optimization.md) · [探测控制契约](../../api-contracts/probe-settings.md)

## 1. P1　同键重试在原请求失败后仍可下载

**复现**　让种子 HTTP 服务暂挂首次响应，再向 `/api/v1/downloaders/submit` 发送相同订阅、载荷和 `Idempotency-Key`。重放返回 200。放行无效种子后，原请求返回 400，下载器中有 0 个任务，订阅却有 1 条未确认占位。种子服务恢复后，同键重试返回 `409 subscribe.slot_taken`。

- [x] 在 `crates/api/tests/download_service_remediation/round12_intent_controls.rs` 复用现有 HTTP 屏障，增加 `live_replay_then_invalid_torrent_allows_retry`。让首个响应返回无效种子，后续响应返回有效种子。在原请求退出后断言 `store.load_pending(sub_id)?.is_empty()`。再次提交并断言 HTTP 200、下载器只有一份任务、订阅只有一条已确认记录。先运行文末下载套件，现状会在占位断言处失败。
- [x] 修改 `crates/api/src/http/downloaders/submission_idempotency.rs`、`crates/api/src/http/downloaders/submission.rs` 和 `crates/api/src/download_service/mod.rs` 的两条重放路径。HTTP 预查询命中，以及预查询未命中、随后 `accept_intent_op` 发现竞争者时，都要从数据库状态识别 `Intent`、`Reserved`、`Submitting`。在途重放可以复用当前 HTTP 回执，但应直接返回，避免调用 `ensure_replayed_pending` 或 `persist_or_rollback_pending`。让持有操作的请求按其最终结果写账，真实 `Unknown` 仍进入现有对账流程。
- [x] 在相同屏障下增加首次成功、同键异载荷、下载器结果未知的对照。前两者分别验证单次远端投递与摘要冲突；后一项验证未确认占位一直保留到公开对账入口确认结果。用同一订阅和另一操作测试占位归属。修复过程中若需要结算占位，复用 `crates/store/src/download_operations/operations.rs` 的 Subscribe 写事务，并以操作身份限定受影响记录。
- [x] 重跑下载套件及重启恢复对照，提交本项。

首个请求退出、第二次有效提交前后的公开断言分别为：

```rust
assert!(env.state.store().load_pending(sub_id).unwrap().is_empty());
// 用同一 body 和 Idempotency-Key 再次 POST 有效种子。
assert_eq!(retry_status, StatusCode::OK);
assert_eq!(tx_torrents.lock().unwrap().len(), 1);
let pending = env.state.store().load_pending(sub_id).unwrap();
assert_eq!(pending.len(), 1);
assert!(pending[0].1.submitted_at.is_some());
```

## 2. P1　显式云同步保留请求期间新发布的标记

**复现**　暂挂电影的 TheIntroDB 响应，在相同 `FileVersion` 上通过 `put_file_marker_checked` 写入未锁定的章节标记，片头为 20–50 秒。放行云端的 1–90 秒响应后，接口返回 `updated_episodes=1`，持久化来源变为 `theintrodb`，起点变为 1 秒。播放将使用被覆盖后的边界。[发布优先级](../../design/marker-optimization.md)

- [x] 在 `crates/api/tests/marker_standalone_control/review_fixes/cloud_sync.rs` 增加 `cloud_sync_preserves_marker_published_during_lookup`，复用 `scripted_gated`。分别用 `source="chapter"` 和 `source="fingerprint"` 发布同版未锁定结果，再放行原请求。断言 `updated_episodes == 0`，重新读取后来源、Intro、Outro 都等于并发写入值。另保留查询开始时就有云端标记、全程没有标记、期间新增人工锁的对照。
- [x] 在 `crates/api/src/http/marker_control/cloud.rs` 让 `prepare_cloud_targets` 保留读取时的 `Option<StoredFileMarker>`，传入 `crates/store/src/library/markers.rs` 的 `DirectCloudMarkerGuard`。继续在 HTTP 请求之前结束读快照。
- [x] 在 `crates/store/src/library/markers/connection.rs` 的 `put_cloud_marker_checked` 中，完成现有文件、绑定、时长校验后，在同一写事务里读取当前标记。比较文件版本、来源、锁定状态及 Intro/Outro 边界等快照字段，覆盖“原先无记录、现在有记录”的情况。发生竞争时返回 `Ok(false)`，让调用者计为跳过。仅在允许应用时执行 UPSERT 并更新章节截图任务。单凭更新时间无法区分同一时间粒度内的两次写入。
- [x] 运行标记 API 套件，验证正常云端刷新仍能更新，文件换版仍返回 `409 chapters.source_changed`，然后提交本项。

## 3. P2　逐文件诊断显示最近一次显式检测的失败或取消

**复现**　同一文件先完成 `no_match`，再显式重新检测并在生成声纹结论前失败。`GET …/markers?season=1` 顶层返回新的失败任务，分集行却返回旧任务的 `job_id`、`succeeded`、`no_match` 和 `error=null`。管理员看不到这一集的 `decode failed`。

- [x] 在 `crates/api/tests/marker_standalone_control/round12_version_diagnostics.rs` 增加 `same_version_failed_recapture_reports_latest_attempt`。复用 `record_terminal_outcome`，通过 `finish_probe_job` 完成旧刷新任务，再创建同版、`force_fingerprint=true`、`overwrite_markers=true` 的显式任务。在 metadata 阶段分别以 `failed` 和 `cancelled` 结束且不写 outcome。通过 GET 断言行的 `job_id`、`status`、`error` 属于新任务，新任务的 `intro`、`outro` 没有检测结论。
- [x] 修改 `crates/store/src/probe_tasks/fingerprint_control.rs` 的 `latest_probe_unit_for_ledger_version`。在当前文件的相关检测尝试中选最近记录，考虑活动检测、显式声纹请求以及匹配当前文件版本的结果。结束时间上较早的 outcome 不应仅因包含有效 JSON 就排在较新的显式失败前。普通媒体信息刷新仍应由其声纹参与条件决定是否进入候选。
- [x] 让 `crates/api/src/http/marker_control/render.rs` 的 `detection` 各字段取自同一次尝试。旧的正式片头片尾继续由行内 `marker` 独立返回。用已替换源文件、仅媒体信息刷新、其他分集仍在跑三组对照，断言每一行对应自身文件的任务 ID 和版本。运行标记 API 套件，提交本项。

## 4. P2　人工标记保存和清除展示实际的 409 原因

**复现**　只读实例收到带有效版本的 PUT 后返回 `409 instance.read_only`，消息为“数据目录由另一个实例占用，本实例为只读模式”。将这一响应交给组件，页面提示“源文件已替换为新版本”。保存和清除共用该分类逻辑。

- [x] 在 `web/test/marker-standalone-control.test.mjs` 的 `MarkerControlPanel` 用例中保持 `file_version` 恒定。让保存和清除分别抛出具有真实 `HttpError.details` 结构的 `409 instance.read_only`。通过 `role="alert"` 断言显示只读原因，保存的时间草稿仍在。对 `409 library.protected` 做相同检查。
- [x] 在 `web/components/library-item/marker-control-helpers.ts` 的 `isSourceVersionConflict` 中，以 HTTP 状态和具体业务码共同判断。对 `HttpError`，判定条件为 `err.status === 409 && err.details?.error?.code === "chapters.source_changed"`。若调用方提供顶层 `code`，同样要求状态和业务码都匹配。`web/components/library-item/marker-control-panel.tsx` 已有展示原始错误消息的分支。
- [x] 运行 Web 标记套件，保留真实 `chapters.source_changed` 的草稿、刷新及版本复核断言。确认普通 409 留在当前草稿并呈现服务端原因，提交本项。

## 5. P2　最近任务展示部分完成状态和数量

**复现**　显式 `media_probe` 的唯一单元以 `partial` 完成，Store 中 `completed=1, partial=1, failed=0`。标记 GET 返回 `status="partial"` 却漏掉 `partial` 计数；React 面板将其渲染为“最近任务：失败，进度：1/1（成功 0）”。

- [x] 在 `crates/api/tests/marker_standalone_control/round12_version_diagnostics.rs` 创建上述显式任务，用 `finish_probe_unit_with_status` 写入 `partial`，从真实 GET 断言 `job.status == "partial"`、`job.partial == 1`、`job.failed == 0`。在 `web/test/marker-standalone-control.test.mjs` 用同一响应验证标题“部分完成”和计数“部分完成 1”。
- [x] 在 `crates/api/src/http/marker_control/render.rs` 的 `probe_job_json_enriched` 中序列化 `"partial": job.partial`。检查同用 `ProbeJobStatus` 的 `crates/api/src/http/library_chapters/refresh.rs` 投影及对应夹具，补齐相同字段。在 `web/lib/api/libraries/chapters.ts` 将 `"partial"` 加入状态联合类型，同时声明数值字段 `partial`。
- [x] 在 `web/components/library-item/marker-control-panel.tsx` 中为 `partial` 单独显示“部分完成”，在 `partial > 0` 时列出其数量。分别用全部成功、有真实失败、部分完成和取消测试标签。`marker_refresh` 自身将采样失败归为失败的既有规则按其实际后端状态展示。运行标记 API、Web 套件和类型检查，提交本项。

## 6. P2　主 API 契约给出可执行的人工标记请求

**复现**　按 `docs/api-contracts/self.md` 的 PUT 字段和 DELETE 查询参数发请求，两者都收到 HTTP 400。该页也漏列了可从 GET 行读取的 `file_version`。专门的探测契约已给出这一参数。[主 API 契约](../../api-contracts/self.md) · [探测控制契约](../../api-contracts/probe-settings.md)

- [x] 在 `docs/api-contracts/self.md` 的标记接口段补齐 GET 行的 `file_version: string`，说明客户端应保存所编辑行的原始令牌，PUT body 和 DELETE query 都必填该令牌。区分缺少令牌的 400 和使用已过期令牌的 `409 chapters.source_changed`。
- [x] 写出一个 TV 单集往返示例。GET 后从同一行提取 `file_id`、`file_version`、`season`、`episode`，PUT 增加 `intro_start_ms=1000`、`intro_end_ms=5000`、`locked=true`。DELETE 使用 `URLSearchParams` 编码相同四项。电影使用对应 GET 行的文件 ID 和令牌，省略季集。令牌按原样传递，客户端无需解析。
- [x] 在现有 `crates/api/tests/marker_standalone_control/manual_async_obs/version_binding.rs` 对照示例运行 GET → PUT → GET → DELETE → GET，分别断言区间、锁和清除后的空值。覆盖带 URL 保留字符的有效令牌或通过前端客户端测试核对查询参数编码。同步复核 `docs/api-contracts/probe-settings.md` 的字段形状，提交本项。

文档中的 TV 示例可用以下字段构造。`row` 是 GET 响应中管理员选中的分集行，`markersPath` 是同一作品的 `/api/v1/libraries/{id}/items/{item_id}/markers`。

```js
const { file_id, file_version, season, episode } = row;
const putBody = {
  file_id, file_version, season, episode,
  intro_start_ms: 1000, intro_end_ms: 5000, locked: true,
};
const deleteParams = new URLSearchParams({
  file_id, file_version, season: String(season), episode: String(episode),
});
const deleteUrl = `${markersPath}?${deleteParams}`;
```

## 验证命令

每项先用测试名过滤观察预期断言失败，再运行对应套件。全部修复完成后按仓库规则执行一次全量回归。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 download_service_remediation -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 marker_standalone_control -- --test-threads=4
python3 scripts/with-build-lock.py pnpm --dir web exec node --test test/marker-standalone-control.test.mjs
python3 scripts/with-build-lock.py pnpm --dir web typecheck
python3 scripts/with-build-lock.py pnpm --dir web test
python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast
```

**本轮审查验证**　受审版本已有定向测试通过 75 项（标记 API 46、下载恢复与重放 3、Web 标记 26）。另在临时目录复用现有回环服务、SQLite、Axum 路由及 React 测试渲染器，复现了上述六项问题。修复实施后另跑全量回归。
