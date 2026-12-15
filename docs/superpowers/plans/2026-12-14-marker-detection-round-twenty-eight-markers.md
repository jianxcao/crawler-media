# 第 28 轮 · 清除标记与检测完成并发修复方案

> **For agentic workers** — 使用 Superpowers `subagent-driven-development` 或 `executing-plans` 逐项实施。验证通过后勾选。

**目标**　管理员清除当前文件的片头片尾后，同季任务结束和后台轮询都只展示已保存的结果。

**架构**　让选中文件的章节会话管理被动刷新模式。面板先通知删除成功，再更新诊断，沿用现有 `stored_only=true` 契约。允许后端独立任务发布真实新结果。

**技术栈**　React、TypeScript、Node 测试运行器、现有 axum 章节 API。

**依据**　审查 `92eab65f..6ff6dec1`。[章节接口](../../api-contracts/self.md#L47-L53)、[第 27 轮任务 2](2026-12-13-marker-detection-round-twenty-seven-markers.md)、[后端只读与普通读取对照](../../../crates/api/tests/theintrodb_resolution/stored_only.rs#L88-L145)。

## P2 · 清除成功后重新写回云端标记

[删除回调](../../../web/components/library-item/marker-control-panel.tsx#L366-L378)先等待诊断刷新。假设上次诊断仍有同季活动任务，此次已结束，[load](../../../web/components/library-item/marker-control-panel.tsx#L141-L150) 会先发出无参数变更通知。[详情页](../../../web/components/library-item/use-item-chapters-and-probe.ts#L226-L243) 因而启动普通章节 GET，并重新启动探测状态检查。等 `cleared` 到达，普通请求已经发出。中止客户端请求无法保证撤销服务端发布。

审查时原有 Round 27 用例通过。复制其 React 夹具到临时目录，只让诊断在清除前为活动、清除后为空闲，保持 probe-status 非活动。实际观测到删除后第一个章节请求缺少 `stored_only=true`，共享桩的标记从空变为 `source=theintrodb`，片头为 0–70.5 秒。后端允许同季另一集活动时删除本集标记。未调用真实云服务。

## 共同约束

- 保持源文件版本检查、目标隔离、实体章节与有效截图。不得永久屏蔽后续探测结果或改变普通浏览的解析行为。
- 只用本地桩和可控 Promise。媒体信息 worker、远程并发、间隔默认值保留 1、1、500 ms。遵循 [AGENTS.md](../../../AGENTS.md) 的构建锁和先红后绿流程。

## 复核重点

| 场景 | 应观察到的行为 |
| --- | --- |
| 同季另一集在删除期间结束 | 删除后的首次和后续被动读取都只读 |
| 诊断轮询先于删除后的手动刷新返回 | 旧请求不能触发普通读取 |
| 探测队列变空或截图任务终结 | 实体章节仍在，已清除的合成片头消失 |
| 清除非当前集，或在途切换文件 | 其他文件不继承只读模式，旧响应不污染新选择 |
| 删除失败或稍后显式同步 | 失败仍显示原标记，显式同步可重新发布 |

## 任务 1　让被动刷新遵循当前章节会话的读取模式

**文件与接口**　改 `web/components/library-item/marker-control-panel.tsx`、`web/components/library-item/use-item-chapters-and-probe.ts` 和 `web/lib/chapter-frame-task.ts`。保持现有 `cleared` 通知类型。测试放在 `web/test/marker-standalone-control.test.mjs`。

- [x] **先写失败用例**　给夹具增加一条持久的“正片”章节。复用第 5177 行的面板和 Hook 夹具，新增 `Round 28: clear during season completion stays stored-only`。让 S01E02 的活动状态在 S01E01 的 DELETE 回执前结束。使用同一份标记状态模拟普通 GET 可发布云端结果。记录删除完成后的 URL，并等到截图状态与诊断都稳定。

```js
assert.ok(postClearReqs.length > 0 && postClearReqs.every(r => r.storedOnly))
assert.equal(storedMarker, null)
assert.equal(latestHook.chapters.some(c => c.title === "片头"), false)
assert.equal(latestHook.chapters.some(c => c.title === "正片"), true)
```

- [x] **验证失败**　运行下方第一条命令，确认失败来自普通 GET 和标记回填。
- [x] **调整通知顺序**　DELETE 成功且仍属当前作用域时，先发出带完整目标的 `cleared`，随后 `await load(gen, undefined, { skipOnChanged: true })`。自删除开始使已有诊断请求失效，删除期间暂停该面板的轮询，结束后恢复。保留冲突提示和非当前集清除时正常的诊断更新。
- [x] **统一被动读取**　在 `createChapterFrameSession` 内按会话保存默认选项，增加 `setStoredOnly(value: boolean): void`。命中当前 file_id、season、episode 的清除事件时先设置为 true，立即以新操作替换旧操作。让未指定模式的 `discover()`、截图刷新、探测结束和重试沿用它。新建会话默认为 false。保持本次选择内的被动 GET 只读，直到切换目标或重新进入详情页。主动强刷和云同步仍走原有 POST，成功后只读 GET 自然能读到新标记。无需推断云同步覆盖了哪些集。
- [x] **补并发对照**　新增 `Round 28: late poll and frame completion after clear`，用可控时钟推进诊断、probe-status 和帧任务，覆盖上表其余四行。晚到的后端真实新标记应能被只读 GET 展示。断言 `assert.equal(storedMarker?.source, "theintrodb")` 仅在显式同步对照中成立。
- [x] **回归**　下列命令均通过，筛选命令命中新旧用例。提交 `fix(web): preserve stored-only chapter reads across marker completion`，仅暂存上述改动。

```sh
python3 scripts/with-build-lock.py pnpm --dir web exec node --test --test-name-pattern='Round 2[78]' test/marker-standalone-control.test.mjs
python3 scripts/with-build-lock.py pnpm --dir web exec node --test test/marker-standalone-control.test.mjs
python3 scripts/with-build-lock.py pnpm --dir web typecheck
python3 scripts/with-build-lock.py pnpm --dir web lint
```
