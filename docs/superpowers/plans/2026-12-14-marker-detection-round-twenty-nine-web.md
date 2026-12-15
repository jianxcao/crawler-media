# 第 29 轮 · 详情页标记清除与搜索翻页修复方案

> **For agentic workers** — 使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans` 逐项执行，以 `- [ ]` 跟踪进度。

**目标**　收起面板后仍能看到清除结果，翻页失败后能重试原页。

**架构**　详情页按当前章节会话接收写入完成事件，面板独立管理诊断请求。搜索按页缓存临时结果，收到完整成功的终态后才提交页码和去重集合。

**技术栈**　React、TypeScript、Node 测试运行器、tsx、受控 SSE。

**依据**　`92eab65f...fd7f5b8f`。[章节读取契约](../../api-contracts/self.md#L47-L53)、[搜索终态](../../../crates/api/src/http/search.rs#L338-L358)、[上一轮搜索方案](2026-12-14-marker-detection-round-twenty-eight-search.md)。

## 共同约束

沿用 [AGENTS.md](../../../AGENTS.md)。只用受控 Promise 和本地响应。保留普通章节解析、显式同步、首屏单站重试、Hook 排序和搜索历史快照行为。每个任务先跑红灯，再改实现，确认对应测试实际被执行。

## 复核重点

1. 删除中收起面板，目标文件仍刷新已保存章节，见任务 1。
2. 删除中切换文件或删除失败，当前选择不继承旧事件，见任务 1。
3. 第二页全部失败或只在 done 报超时，保留第一页，见任务 2。
4. 部分失败重试后，顺序和去重与成功加载一次一致，见任务 2。
5. 全部成功但被 Hook 过滤时仍能翻页，真正空页才结束，见任务 2。

## 任务 1　P2 清除成功后仍显示片头

[收起按钮](../../../web/components/library-item/item-chapters-section.tsx#L60-L65)卸载面板。[DELETE 完成逻辑](../../../web/components/library-item/marker-control-panel.tsx#L347-L381)在通知前检查面板代次，导致[章节会话](../../../web/components/library-item/use-item-chapters-and-probe.ts#L226-L244)收不到 cleared。临时集成测试观测到服务端桩已无标记，仍渲染「片头、正片」，删除后章节请求为零。

- [ ] 在 `web/test/marker-standalone-control.test.mjs` 沿用 Round 28 的章节桩，挂载真实 `ItemChaptersSection` 和 `useItemChaptersAndProbe`。用例 `Round 29 collapse while clearing` 先打开面板，再点击清除，挂起 DELETE，收起面板，释放成功响应。等待异步刷新，断言如下。

```js
const after = chapterRequests.slice(reqBeforeClear)
const displayed = latestHook.chapters.map(c => c.title)
assert.equal(storedMarker, null)
assert.ok(after.length > 0 && after.every(r => r.storedOnly))
assert.deepEqual(displayed, ["正片"])
```

- [ ] 运行 `python3 scripts/with-build-lock.py pnpm --dir web exec node --test --test-name-pattern='Round 29' test/marker-standalone-control.test.mjs`，确认当前失败于空请求列表。
- [ ] 修改 `web/components/library-item/marker-control-panel.tsx`。DELETE 开始时捕获目标和当时的完成回调，成功后先调用该回调，再检查 `isCurrentScope(gen)` 更新面板编辑态、消息和诊断。删除旧的第二处通知，保留 `skipOnChanged: true`。失败分支不得发 cleared。
- [ ] 修改 `web/components/library-item/use-item-chapters-and-probe.ts`。让 `reloadChaptersAndFrames(change?: {kind: "cleared"; target: ChapterTarget}): void` 闭包捕获当前页面会话代次，离开、换库、换 Media 或文件时失效。保留文件、季、集匹配及 `setStoredOnly(true)` 先于 discover 的顺序。面板收起不改变页面代次。
- [ ] 补充删除失败、切换到 B、A→B→A 和删除另一集的用例。断言失败保留原片头，迟到结果不触发当前会话的只读刷新。用上面命令去掉名称过滤运行整个文件，确认旧轮询测试也通过。
- [ ] 提交 `fix(web): deliver marker clears to the originating chapter session`。

## 任务 2　P2 翻页把站点失败当成已加载全部

[loadMore](../../../web/components/search/use-search-stream.ts#L316-L354)只处理结果和 done.items，正常结束即推进页码。[界面](../../../web/components/search-results.tsx#L274-L288)随即隐藏按钮。临时测试从第一页成功进入第二页，发送 site_error 和带错误的 done 后，得到 `page=2, exhausted=true`，站点仍为 ok。

- [ ] 在 `web/test/plugin-ui-search-stream.test.tsx` 用 `renderStreamHook()` 建立 `Round 29 failed next page`。第一页推入一个命中和成功 done，再触发 loadMore，向第二条流写入下列事件。另跑一次省略 site_error，覆盖截止时间只在 done 上报的情况。

```tsx
const fail = { ...siteA, error: "timeout", elapsed_ms: 42, count: 0 }
streams[1].push("site_error", fail)
streams[1].push("done", { total: 0, items: [], sites: [fail], elapsed_ms: 42 })
await waitFor(() => assert.equal(result.current.loadingMore, false))
assert.equal(result.current.page, 1)
assert.equal(result.current.exhausted, false)
```

- [ ] 运行 `python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test test/plugin-ui-search-stream.test.tsx`，确认实际页码为 2。
- [ ] 修改 `web/components/search/use-search-stream.ts`，增加 `pageError: string | null`。按本次 start 的站点集合合并 site_error 和 done.sites，缺失终态或任一失败时撤销本次临时批次，保留已提交页、首屏重试结果和原始键集合。只在所有站点成功且收到有效 done 时执行 `recordPageRawKeys` 和 `setPage`。沿用 epoch、controller 保护并在新查询时清空错误。
- [ ] 修改 `web/components/search-results.tsx`，错误展示失败站点和「重试第 N 页」，点击仍走 loadMore。采用整页重试以保留跨站 Hook 的全页排序。单站重试使用第一页的批次，不能代替翻页重试。
- [ ] 补测 A 成功 B 失败后整页重试、重试中切换查询、全过滤有新原始键及成功空页。断言重试 URL 仍为第 2 页，第一页不丢，第二页每项只出现一次。重跑上面命令和 `python3 scripts/with-build-lock.py pnpm --dir web typecheck`。前端收尾运行同一包装器下的 `pnpm --dir web test`。
- [ ] 提交 `fix(search): keep failed result pages retryable`。
