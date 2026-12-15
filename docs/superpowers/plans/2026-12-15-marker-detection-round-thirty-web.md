# 第 30 轮 · 收起检测面板后章节仍显示旧时间修复方案

> **For agentic workers** — 使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans` 逐项实施，以 `- [ ]` 跟踪进度。

**目标**　面板收起后仍在看的章节，应反映整季云端部分成功和本地任务完成后的实际标记。

**架构**　章节会话负责跟踪本次提交的结果，面板负责诊断与错误提示。提交时捕获发起会话，返回时由会话验证页面身份和目标，完成后仅读取已保存的章节。

**技术栈**　React、TypeScript、AbortController、node:test、react-test-renderer。

**依据**　审查 `92eab65f...4ba06fcc`。[章节与检测接口](../../api-contracts/self.md#L53)、[面板条件挂载](../../../web/components/library-item/item-chapters-section.tsx#L135-L147)、[章节会话校验](../../../web/components/library-item/use-item-chapters-and-probe.ts#L230-L264)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。两种模式均已用真实组件和受控 HTTP 响应复现。面板打开时章节更新为 0:23，收起时存储值已为 23000 ms，按钮仍是 0:05，未观察到新的章节读取。测试在本地运行，不连接外部服务。保留既有清除、保存、云端成功及切换会话的断言。

## 复核重点

1. E01 成功、E02 失败，收起后 E01 仍更新，见任务 1。
2. 面板仍开时保留失败提示，诊断读取慢或失败不阻塞章节更新，见任务 1。
3. 切换 Library、Media、季、集、文件及 A → B → A 后，迟到结果均不影响新会话，见任务 1 和 2。
4. 本地任务既覆盖立即结束，也覆盖先 active 后结束，见任务 2。
5. 诊断与章节刷新不重叠提交，卸载停止轮询，清除后的只读模式仍然生效，见任务 2。

## 任务 1　P2 整季云端部分成功后丢失更新

[服务端](../../../crates/api/src/http/marker_control/cloud.rs#L143-L183)逐集发布。后续集失败时前面已写入。[runDetect](../../../web/components/library-item/marker-control-panel.tsx#L195-L250)在成功路径先通知发起会话，错误路径则先校验面板，等待诊断刷新后再校验一次。两个等待窗口内收起面板都会丢失通知。

- [ ] 在 `web/test/marker-standalone-control.test.mjs` 扩展 [renderRound29Chapters](../../../web/test/marker-standalone-control.test.mjs#L6041-L6194)，增加可选 `scenario`。仅新场景将初始标记设为未锁定的 theintrodb，新增 `setMode` 操作“片头片尾检测策略”。POST 等待 syncGate，设置 E01 为 23000 ms，云端部分失败场景随后抛出 E02 503。加入以下测试及面板保持打开的对照。

```js
test("Round 30 collapsed panel shows partial cloud writes", async (t) => {
  const view = await renderRound29Chapters(t, { scenario: "partial" });
  await view.setMode("theintrodb_only");
  assert.equal(view.introChapterButton(), "从 0:05 播放：片头");
  await view.click("检测本季");
  await view.click("收起片头片尾控制");
  const before = view.chapterRequests.length;
  await act(async () => { view.syncGate.resolve(); });
  assert.equal(view.rows[0].marker.intro_start_ms, 23000);
  assert.equal(view.introChapterButton(), "从 0:23 播放：片头");
  assert.equal(view.chapterRequests.slice(before).at(-1)?.storedOnly, true);
});
```

- [ ] 运行 `python3 scripts/with-build-lock.py pnpm --dir web exec node --test --test-name-pattern='Round 30' test/marker-standalone-control.test.mjs`。预期收起后的断言收到 0:05。
- [ ] 在 `web/components/library-item/marker-control-panel.tsx` 增加可选 `onDetectionResult?: (change: ChapterMarkerChange) => void`，由 `web/components/library-item/item-chapters-section.tsx` 传入 onMarkersChanged。runDetect 提交前捕获此回调。将 detectItemMarkers 的异常处理与诊断读取分开，云端请求完成或抛错时，在面板代次校验与诊断读取之前发送一次 `{ kind: "cloud-sync", scope }`。存在会话回调时禁止重复发送普通 onChanged。仅有面板回调的独立调用方仍校验面板代次，保留[卸载与切季测试](../../../web/test/marker-standalone-control.test.mjs#L3206)。
- [ ] 在 `web/components/library-item/use-item-chapters-and-probe.ts` 沿用原会话对象身份、pageKey 和目标检查。命中后使用 `discover({ storedOnly: true })`。错误提示和诊断状态只写入仍挂载的原面板。补测诊断未完成时收起、其他媒体相同文件 ID、A → B → A、同步失败无写入和清除后同步。
- [ ] 重跑定向测试和 `python3 scripts/with-build-lock.py pnpm --dir web typecheck`。提交 `fix(web): refresh visible chapters after partial cloud sync`。

## 任务 2　P2 本地检测已排队但收起面板后无人跟踪

[本地回执](../../../web/components/library-item/marker-control-panel.tsx#L207-L239)只在面板有效时登记，随后依赖[面板中的活动状态变化](../../../web/components/library-item/marker-control-panel.tsx#L133-L156)触发章节刷新。[页面探测轮询](../../../web/components/library-item/use-item-chapters-and-probe.ts#L155-L195)首次空闲后会停止，本地检测未重启它。[probe-status](../../../crates/api/src/http/library_chapters/refresh.rs#L275-L343)只覆盖 marker_refresh，无法代替单集诊断。

- [ ] 同一测试文件新增 `Round 30 collapsed local detection`。沿用任务 1 的流程，将模式换成 `reuse_valid`，POST 改为返回 `{ queued: true, already_running: false, skipped_multi_unit: 0 }`，初始 probe-status 空闲。第一次诊断已结束时断言 `assert.equal(view.introChapterButton(), "从 0:23 播放：片头")`。另设 recapture 复用既有任务，回执后再收起，依次返回 active=true 且 job=null、active=false，结束时才写入新标记。
- [ ] 运行任务 1 定向命令，确认快速完成场景仍为 0:05，持续任务也无法自动更新。
- [ ] 在 `web/components/library-item/marker-control-helpers.ts` 扩展 ChapterMarkerChange，加入 `{ kind: "detection-started"; scope: Partial<ChapterTarget> }`。在 runDetect 收到 queued 或 already_running 时、校验面板之前向原会话报告。未创建且未复用和提交失败均不启动跟踪。
- [ ] 在 `web/components/library-item/use-item-chapters-and-probe.ts` 复用 cloud-sync 的范围匹配，按会话合并重复跟踪。立即调用 `fetchSeasonMarkers(libraryId, mediaItemId, season, signal)`，电影沿用面板的 targetSeason。仅当 active 时通过 `startSingleFlightPoll` 每 2 秒跟踪，首读已空闲也执行一次 storedOnly 刷新。可恢复读取失败保留跟踪，目标改变、权限撤销或卸载时 abort 并停止。每次异步返回复查会话与代次。
- [ ] 面板继续显示诊断，已由会话接管的提交跳过 prevActiveRef 的重复完成通知。保留独立面板和其他后台任务的完成通知。用受控计时器验证取消、快速完成、重开面板、相同集不同文件和切换会话。确保清除后没有普通读取自动写回标记。
- [ ] 运行 `python3 scripts/with-build-lock.py pnpm --dir web exec node --test test/marker-standalone-control.test.mjs` 和 `python3 scripts/with-build-lock.py pnpm --dir web typecheck`，全部通过后提交 `fix(web): follow local detection in the originating chapter session`。
