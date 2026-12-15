# 第 28 轮 · 搜索结果合并、分页与默认排序修复方案

> **For agentic workers** — 使用 Superpowers `subagent-driven-development` 或 `executing-plans`。逐项先红后绿，通过后勾选。

**目标**　主搜索、重试和分页各自保留最终命中，用户未选排序时保留插件顺序，过滤空页仍可继续浏览。

**架构**　保留 SSE 渐进展示。同一查询内按页记录各请求的暂存与最终结果，渲染时按页合并并去重。分页是否继续取决于上游是否提供新候选，展示内容取自 Hook 处理后的结果。

**技术栈**　React、TypeScript、Node、tsx、现有 SSE 接口。

**依据**　`92eab65f..6ff6dec1`。[Hook 排序合同](../../plugins/authoring.md#L328-L342)、[服务端事件顺序](../../../crates/api/src/http/search/fanout.rs#L292-L351)、[已有分页回归](../../../web/test/plugin-ui-round2-slice-f.test.tsx#L402-L540)。

## 共同约束

- [AGENTS.md](../../../AGENTS.md) 要求测试验证可观察行为。复用现有 StrictMode、MemoryRouter 和本地 SSE 桩，不接外站。所有命令从仓库根目录运行。
- 只修改 Web。不要从前端重新实现插件策略。每个请求的最终结果可以为空，快照只读，切换查询要中止旧请求并忽略迟到事件。
- 新建 `web/test/plugin-ui-search-stream.test.tsx`，沿用 `web/test/plugin-ui-round2-slice-f.test.tsx` 的环境与 `makeHit` 构造。测试名统一以 `Round 28` 开头，按下方命令单独运行。每个任务先确认对应断言失败，再实施并重跑。

## 复核重点

| 场景 | 结果 | 任务 |
| --- | --- | --- |
| A 重试比原流先结束或后结束 | 均保留 A 与其他站点的最终结果 | 1 |
| 旧重试迟到，或重试时已加载第二页 | 旧请求不能覆盖新请求，第二页仍在 | 1 |
| 中间页全部被过滤或首页全部被过滤 | 不展示被过滤项，允许手动继续 | 2 |
| 上游返回重复页或空页 | 停止翻页，结果去重 | 2 |
| 插件排序与做种数相反，用户切换后刷新 | 默认遵守插件顺序，用户选择可恢复 | 3 |

## 任务 1 · P2　主流结束会覆盖已成功的单站重试

**证据**　[搜索页面](../../../web/components/search-results.tsx#L207-L249) 在主流 done 时用整个数组替换列表。站点状态弹窗在搜索进行中允许重试。隔离 React 用例中 A 先失败，重试成功显示一条，慢站 B 返回空，主流 done 后页面显示“共 0 条结果”，弹窗仍显示 A 有 1 条。

**文件与接口**　改 `web/components/search-results.tsx` 与 `web/lib/api/search.ts`，在新测试文件加入 `Round 28 retry survives primary done`。复用 `TorrentHit` 和 `hitStreamKey`。

- [x] **写测试**　让两个可控 SSE 流分别发送上述事件。实际点击“重试该站”。反转结束顺序，再让 A 重试最终结果为空，确保暂存项不会复活。使用 `assert.ok(screen.getByText("A-retry-result"))` 和 `assert.ok(screen.getByText("共 1 条结果"))` 验证第一组结果，空结果对照用 `assert.equal(screen.queryByText("A-retry-result"), null)`。
- [x] **确认失败**　运行下方第一条命令，核对主流结束后 A 消失。
- [x] **隔离请求**　定义 `type SearchPageBatch = { items: TorrentHit[], retries: Map<string, TorrentHit[]> }` 及 `mergeSearchPage(batch: SearchPageBatch): TorrentHit[]`。主流只替换第一页的 items。重试开始即以空数组占用该 Site 的覆盖项，重试暂存和最终结果只写该项。合并时过滤有覆盖项的原站点，保持其余站点原序，追加重试结果。按查询、页、Site 记录当前控制器，只有当前请求可写结果、进度和结束状态。
- [x] **回归并提交**　加入第二页与旧查询迟到对照，验证同一 Site 的第二页未被第一页重试删除。运行第一条命令通过后提交 `fix(web): isolate site retry results from primary search completion`。

## 任务 2 · P2　过滤空页被误判为末页

**证据**　[分页回调](../../../web/components/search-results.tsx#L276-L304) 收到 done 时用最终可见新增数覆盖原始新增数。[分页入口](../../../web/components/search-results.tsx#L470-L485) 还要求列表非空。隔离用例让第二页先返回新 Torrent，再由汇总 Hook 全部丢弃，页面显示“已加载全部 2 页结果”，无法请求第三页。该结论无法由单页过滤结果推导。

**文件与接口**　改同一页面和 `web/lib/api/search.ts`。新增 `Round 28 filtered page still permits next page`。

- [x] **写测试并确认失败**　第二页原始命中 B，最终为空，第三页有 C。断言 `assert.equal(screen.queryByText("B-filtered"), null)`、`assert.ok(screen.getByText("加载更多（第 3 页）"))`。点击后断言 `assert.ok(screen.getByText("C-visible"))`。运行第一条命令，先看到缺少第三页按钮。
- [x] **拆分两个判断**　使用查询级 `Set<string>` 保存已完成页见过的原始键，页内另记本页原始键。以 `site_id` 加 `id ?? enclosure` 为键。在 done 时把最终键也计入本页，先判定是否有新键，再更新集合。最终可见列表只保留 done.items。首屏和续页共用此规则，用是否还有新键控制按钮，移除对可见列表长度的依赖。切换查询时清空集合，取消或失败的页不得推进页码。
- [x] **补边界并提交**　补首页被汇总过滤、上游完全空页和重复页，保留已有“已加载全部 3 页结果”断言。只允许用户主动翻页。上述规则利用 SSE 已提供的单站结果，若单站 Hook 已在服务端滤空，客户端看不到更早的原始键，本任务不承诺探知这种上游分页。运行前两条命令通过后提交 `fix(web): keep pagination available after aggregate filtering`。

## 任务 3 · P2　默认做种数排序覆盖服务端选择

**证据**　[接收最终列表](../../../web/components/search-results.tsx#L207-L210) 后，页面第 319 行仍执行本地排序。[默认排序](../../../web/lib/torrent-search-view.ts#L79-L93) 为做种数降序。隔离用例输入最终顺序 B、A，做种数分别为 1、10，无 sort 参数，页面显示 A、B。[现有后端测试](../../../crates/api/tests/plugin_hook_catalog.rs#L312-L370) 已覆盖服务端调分和显式排序，未覆盖浏览器。

**文件与接口**　改 `web/lib/torrent-search-view.ts`、`web/components/search-results.tsx`、`web/components/search/torrent-filter-toolbar.tsx` 与 `web/test/torrent-search-view.test.mjs`。在新测试文件加入 `Round 28 default policy order survives rendering`。

- [x] **写测试并确认失败**　在列表模式下用上述 A、B 断言 `assert.deepEqual(titles, ["B", "A"])`，其中 titles 取实际渲染行标题。显式选择做种数后断言 `assert.deepEqual(titles, ["A", "B"])`。第一条命令应在默认排序断言失败。
- [x] **增加默认选项**　给 `SortKey` 增加 `"policy"`，显示“默认顺序”，保留 `SortState` 结构。缺失或无效 sort 时返回 `{ key: "policy", dir: "desc" }`。此选项不显示方向、不反转，`sortHits` 对它直接保留输入顺序。仅此选项移除 URL 的 sort，显式做种数降序写入 `sort=seeders:desc`。保留其他排序和筛选行为。
- [x] **回归并提交**　在旧测试中更新无效参数的默认断言。覆盖显式排序刷新、恢复默认、历史快照与筛选后相对顺序。运行全部命令通过后提交 `fix(web): respect final search ordering until the user sorts`。

## 验证命令

```sh
python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test test/plugin-ui-search-stream.test.tsx
python3 scripts/with-build-lock.py pnpm --dir web exec node --import tsx --test test/plugin-ui-round2-slice-f.test.tsx
python3 scripts/with-build-lock.py pnpm --dir web exec node --test test/torrent-search-view.test.mjs
python3 scripts/with-build-lock.py pnpm --dir web typecheck
python3 scripts/with-build-lock.py pnpm --dir web lint
python3 scripts/with-build-lock.py pnpm --dir web test
```

每条命令应退出 0，定向用例须实际执行。与标记方案合并实施时，Web 全量在最后统一执行一次。
