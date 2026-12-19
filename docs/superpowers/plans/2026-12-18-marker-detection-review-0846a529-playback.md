# 手动标记在播放会话中缺失的修复方案

> **For agentic workers** — 实施时使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，逐项勾选 `- [ ]`。

**目标**　只要当前文件和播放单元有有效的正式标记，即使内嵌章节探测失败，播放器也能显示片头或片尾。

**架构**　条目页、播放授权和轮询共享只读的章节合成逻辑。区分物理章节是否存在、正式标记是否有效和后台任务是否仍在运行。播放请求保持非阻塞。

**技术栈**　Rust 2024、axum、store、api、React、node:test。

**依据**　审查 `origin/main...feat/marker-detection`（`92eab65f...0846a529`）。[标记设计](../../design/marker-optimization.md)、[手动保存](../../../crates/api/src/http/marker_control/manual.rs#L83-L111)、[条目页读取](../../../crates/api/src/marker_resolver.rs#L97-L117)。

## 共同约束

遵守 [AGENTS.md](../../../AGENTS.md)。项目尚未上线，按当前版本空库设计，不做升级或兼容。下述复现来自临时夹具，实施时先把回归测试写入仓库。测试在允许本地回环的环境运行，禁止访问真实外部服务。只提交对应实现和测试，不提交开发文档。 不更改会话绑定、文件可见性、用户鉴权、源版本或多单元边界。后台探测失败不写成功空缓存，不阻断播放，不在 Store 快照内执行文件读取或网络查询。

## 复核重点

1. 无物理缓存但手动片头有效，授权和后续轮询都包含同一时间点。
2. 内嵌章节读取失败，正式标记仍可用且后续探测可以恢复。
3. 已缓存空列表、完全缺少缓存和已有物理章节三种状态分开验证。
4. 云端查询中、无标记时维持 pending，云端返回后更新。
5. 旧源、已撤销设备、已替换的播放会话均不得带入旧标记。

---

## 任务 1　P2 手动保存成功，播放器仍收不到片头

**复现**　本分支新增手动标记写入和 `stored_only` 读取，可在没有物理章节缓存时独立使用。[会话](../../../crates/api/src/http/playback/session.rs#L298-L310)和[轮询](../../../crates/api/src/http/playback/chapter_cache.rs#L83-L110)仍只在缓存为 Some 时合成标记。临时用例对本地 MKV 注入返回 None 的 ChapterProbe，模拟读取失败。手动 PUT 返回 200，条目页返回序幕、片头、正片，授权返回空数组，轮询返回 `{"ready":false,"chapters":[]}`。[播放器](../../../web/components/player/use-player-session.ts#L145-L175)最多尝试 30 次。问题出在新标记功能与已有播放接口的衔接。

- [ ] 在 [theintrodb_resolution.rs](../../../crates/api/tests/theintrodb_resolution.rs#L30-L107) 扩展夹具，允许独立选择本地 MKV 与失败的 ChapterProbe，保留 STRM 用例原行为。在 [stored_only.rs](../../../crates/api/tests/theintrodb_resolution/stored_only.rs) 添加 `playback_keeps_manual_marker_without_physical_cache`。使用 S01E02、时长 2_700_000ms，不写物理缓存。
- [ ] 从 `GET /api/v1/libraries/{lib}/items/{media}/markers?season=1` 取得 file_version。对同一路径 PUT 当前 file_id 和版本、season 1、episode 2、locked true、intro_start_ms 10000、intro_end_ms 60000。断言 HTTP 200 和 `stored_only=true` 返回片头。创建播放会话，用返回的 play_session_id 及 device_id=web-player 轮询。等待后台失败返回，再对授权和轮询两份数据执行下列断言。

  ```rust
  for payload in [&grant, &poll] {
      let chapters = payload["chapters"].as_array().unwrap();
      assert!(chapters.iter().any(|c| c["title"] == "片头" && c["start_ms"] == 10_000));
  }
  assert_eq!(poll["ready"], true);
  assert!(f.store.get_cached_chapters(&fid.to_string()).unwrap().is_none());
  ```

- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test theintrodb_resolution playback_keeps_manual_marker -- --test-threads=4`，确认片头断言失败。另测当前会话开始时无标记，轮询期间新增手动标记。
- [ ] 在 `crates/api/src/marker_resolver.rs` 提取 `project_chapters(cached: Option<Vec<ChapterMarker>>, marker: Option<&StoredFileMarker>, duration_ms: Option<i64>) -> Vec<ChapterMarker>`。使用 `unwrap_or_default`、`append_marker_chapters` 与时间排序，不写数据库。让 `stored_item_chapters` 使用该方法，调用方保留当前版本和 UnitKey 校验。
- [ ] 在 `crates/api/src/http/playback/session.rs` 的 `session_chapters` 先记录原缓存是否缺失，再调用共享方法。已知标记立即进入授权响应。保留缺少物理缓存时的后台探测，不能因临时合成了章节就跳过需要的后台工作。
- [ ] 在 `crates/api/src/http/playback/chapter_cache.rs` 的 `cached_chapters` 中让 Ok(None) 也读取当前正式标记。存在可用标记且本次任务已结束时返回 ready=true。仍有真实后台查询时保留待更新状态，不能因缺少物理缓存永久返回空结果。Store 读取错误沿用错误响应，不能误写空缓存。
- [ ] 在 `web/test/player-chapter-projection-component.test.mjs` 复用 `mountPlayer`，验证授权中的片头在 pending 期间保留，后续成功结果更新，替换授权后迟到响应无效。覆盖物理缓存有值和空值、无标记且查询中、失效版本和撤销设备。已有客户端行为满足时只补测试。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test theintrodb_resolution -- --test-threads=4` 和 `python3 scripts/with-build-lock.py pnpm --dir web exec node --test test/player-chapter-projection-component.test.mjs`，确认所有场景通过。提交 `fix(playback): project current markers without a physical chapter cache`。
