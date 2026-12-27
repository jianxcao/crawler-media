# 目录刷新与播放探测 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 定时刷新时保护季海报、更新 SQLite 分集信息，让排队中的播放请求优先取得媒体流信息。

**Architecture:** 将整剧海报目标与真实视频路径分开。让分集数据采纳与文件镜像共用一轮查询。播放只调整当前元数据步骤的调度顺序。

**Tech Stack:** Rust 2024、SQLite、媒体目录客户端、ProbeManager、Jellyfin 兼容播放接口。

**Spec:** [AGENTS.md](../../../AGENTS.md)、[docs/adr/0009-job-queue.md](../../../docs/adr/0009-job-queue.md)、[docs/api-contracts/probe-settings.md](../../../docs/api-contracts/probe-settings.md)。

## Global Constraints

- 审查范围为 `origin/main@92eab65f...feat/marker-detection@efae7f5c`。以下均为待实施步骤，当前只交付方案，不改产品代码、不提交。
- 从仓库根目录执行命令。先用公开接口重现，再做最小修复，最后复跑新用例与原有对照。每条过滤命令必须命中目标用例，0 项不算通过。
- SQLite 是唯一事实来源。读走读池，每库一个 writer，写事务内复核准入。禁止嵌套 writer 或持锁跨 `.await`、网络或文件 IO。跨库操作必须可恢复。
- 不加兼容层或迁移垫片。生产 Rust 文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。普通构建和测试一律用仓库包装器，最多并发两组，临时文件放在 `/tmp`。
- 媒体信息 worker 默认 1，远程读取默认并发 1、间隔 500 ms。两个并发范围均为 1–8，间隔为 0–60000 ms。保留暂停、退避及动态下调语义。不得为本轮测试调整远程读闸门。

---

## Review Focus

[审查总览](2026-12-27-marker-detection-review-efae7f5c-index.md) · [复现补丁和运行记录](2026-12-27-marker-detection-review-efae7f5c-reproductions.md)

| 编号 | 优先级 | 已复现的行为 | 修复边界 |
|---|---|---|---|
| R1 | P1 | 旧季海报内容由 `season-art` 变为整剧海报 `img-v2` | 只改全局定时强刷的 TV 目标选择 |
| R2 | P2 | 关闭 NFO 后更新到第 2 版，分集标题仍为 `None` | 镜像开关只管文件写入 |
| R3 | P2 | 第 2 集发起播放，第 1 集普通任务仍先开始 | 仅优先当前文件的 Metadata 步骤 |

R1、R2 共用 [catalog_refresh_unified.rs](../../../crates/api/tests/catalog_refresh_unified.rs#L470) 的 `MockTmdb`、`make_state`、`publish_file` 和 `run_global_catalog_refresh_job`。在该文件末尾增加 `check_tv_refresh(mirror_nfo: bool)`，创建最近一天入库的 `Show/Season 1/Show - S01E01.mkv`，使用 TMDB ID 200。测试函数完整代码见[复现附录](2026-12-27-marker-detection-review-efae7f5c-reproductions.md)。

### Task R1 · P1 · 全局刷新把整剧海报写入季目录

**证据**　[TV 分支](../../../crates/api/src/catalog_refresh/global.rs#L183)已算出 `show_root`，但强刷海报仍只传入首选视频路径。[海报下载](../../../crates/api/src/poster_fetch.rs#L204)获取整剧素材，[写入目标](../../../crates/api/src/poster_fetch.rs#L267)取视频父目录。对分季布局，这正是[季海报使用的位置](../../../crates/api/src/fanart_artwork.rs#L595)。手工保存的季图和已有季图都可能被覆盖。背景图已有[单独的路径判断](../../../crates/api/src/poster_fetch.rs#L642)。

**Files**　改 `crates/api/src/catalog_refresh/global.rs`、`crates/api/src/poster_fetch.rs`，新增 `crates/api/src/poster_fetch/series.rs` 并由父模块登记。父模块已有 775 行。测试放 `crates/api/tests/catalog_refresh_unified.rs`。

- [ ] 新增 `review_efae_tv_keep_season_art`，调用 `check_tv_refresh(true)`。首轮使用 `img-v1`，在第二轮开始前放入不同字节的季海报，对两份文件分别检查。

```rust
let season = ep1_path.parent().unwrap().join("poster.jpg");
std::fs::write(&season, b"season-art").unwrap();
*mock.version.lock() = 2;
*poster.lock() = Ok(b"img-v2".to_vec());
run_global_catalog_refresh_job(&app).await;
assert_eq!(std::fs::read(&season).unwrap(), b"season-art");
assert_eq!(std::fs::read(tv_dir.join("Show/poster.jpg")).unwrap(), b"img-v2");
```

- [ ] 执行以下命令，旧实现第一条断言读到 `img-v2`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 review_efae_tv_keep_season_art -- --test-threads=4
```

- [ ] 在 `force_overwrite && mirror_images` 的 TV 海报路径使用 [live_groups](../../../crates/api/src/scrape_metadata/targets.rs#L18) 产生的每个有效剧目录。每组只挑一个可用视频。沿用 [show_root](../../../crates/api/src/scrape_metadata/work.rs#L100) 对平铺与分季的定义。已有 `scrape_tv_sidecars_with_options` 自身会分组，不要在每组内再传入整库的 `live`。

```rust
for (root, group) in crate::scrape_metadata::targets::live_groups(&live) {
    if lease.control().is_cancelled() { break; }
    let rows: Vec<_> = group.iter().collect();
    if let Some(row) = crate::http::library::preferred_coverage(&rows) {
        let _ = crate::poster_fetch::refresh_show_poster(state, media, &row.file.path, &root);
    }
}
```

- [ ] 新建 `pub(crate) fn refresh_show_poster(state: &ApiState, media: &Media, video: &Path, show_root: &Path) -> ArtworkOutcome`。让通用写图逻辑接收明确的 `target: &Path`，只在此入口传入 `&show_root.join("poster.jpg")`。原调用点继续传视频父目录下的目标。视频参数始终用于获取文件版本、工作租约、存在性复核和截帧。取下载前的 file_id、版本与 Library，目标和视频必须归属同一有效 Library。无法确认归属时跳过写入。
- [ ] 下载前后检查海报锁、图片开关、取消状态和源文件版本，保留 [refresh_poster_from_catalog](../../../crates/api/src/poster_fetch.rs#L67) 的 `allow_frame_overwrite=false`。失败时不覆盖既有文件。记录图片引用时以本次实际写成的整剧路径为准。[默认发现顺序](../../../crates/store/src/files/artwork.rs#L28)会先返回季图，不能直接把它当成刚写入的整剧图。沿用 [record_discovered_artwork](../../../crates/api/src/poster_fetch.rs#L509) 的版本条件提交，保留独立的剧照和背景图引用。
- [ ] 复跑红测，再覆盖平铺、两季、多根、锁定、关闭图片、下载失败、下载时文件换版和删除 Library。保留[普通入库补图用例](../../../crates/api/tests/catalog_refresh_unified.rs#L1092)中季目录缺图时的行为。后续可独立提交 `fix(api): keep series poster refresh out of season directories`。

### Task R2 · P2 · 关闭 NFO 镜像同时停掉了分集数据的更新

**证据**　[全局刷新约定](../../../docs/adr/0009-job-queue.md#L70)覆盖分集。[分集保存](../../../crates/api/src/scrape_metadata/series.rs#L222)只在写 NFO 的循环中发生。[开关关闭](../../../crates/api/src/scrape_metadata/series.rs#L486)后走[只取剧照的分支](../../../crates/api/src/scrape_metadata/series.rs#L748)，已有分集可能停在旧值，新分集也不能从此次刷新取得标题。整剧和季元数据有各自的采纳路径。

**Files**　改 `crates/api/src/scrape_metadata/series.rs`，新增 `crates/api/src/scrape_metadata/series/episodes.rs` 并在父模块登记。父模块已有 782 行。按函数签名至右花括号（含空行）计算，`scrape_tv_episodes_and_nfos` 从 `origin/main` 的 108 行增至[当前 123 行](../../../crates/api/src/scrape_metadata/series.rs#L405)（405–527），超过 120 行硬上限。测试仍在 `crates/api/tests/catalog_refresh_unified.rs`。

- [ ] 新增 `review_efae_tv_adopt_without_nfo`，调用 `check_tv_refresh(false)`。通过 PUT `/api/v1/settings/scrape` 保存下面的值，断言返回 200。连续运行 v1、v2 刷新，用 Store 读出已采纳的分集，和文件结果分开断言。

```rust
let setting = json!({"setting": {"mirror_nfo": false, "mirror_images": true}});
let (status, _) = json_body(app.clone().oneshot(req("PUT", "/api/v1/settings/scrape", setting)).await.unwrap()).await;
assert_eq!(status, StatusCode::OK);
run_global_catalog_refresh_job(&app).await;
*mock.version.lock() = 2;
run_global_catalog_refresh_job(&app).await;
assert!(!ep1_path.with_extension("nfo").exists());
let eps = store.adopted_episode_metadata(tv_show.id, 1, None, "zh-CN").unwrap();
assert_eq!(eps.iter().find(|e| e.episode == 1).and_then(|e| e.title.as_deref()), Some("Ep1 v2"));
```

- [ ] 执行下列命令。实测没有创建 NFO，标题也为空。再加一组 v1 开启、v2 关闭，要求 SQLite 为 v2、磁盘 NFO 保留 v1。分别关闭剧照、图片，确保采纳独立于所有文件开关。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 review_efae_tv_adopt_without_nfo -- --test-threads=4
```

- [ ] 从 [write_series_nfos](../../../crates/api/src/scrape_metadata/series.rs#L144) 提取共用的分集遍历，保留对其他显式写入入口的语义。用 `season_episodes(catalog, tmdb_id, season, language)` 按季取语言匹配的分集。先捕获 `capture_metadata_revision(state, media.id)`，请求后复核租约、有效路径和当前文件版本。对每个真实覆盖的 unit 走原有采纳逻辑，保留人工覆盖和修订冲突保护。

```rust
if lease.control().is_cancelled() { return matched_episodes; }
if !targets::video_present(&row.file.path) { continue; }
adopt_tmdb_episode(state, media, tmdb_id, season, episode_number, &episode, language, captured);
let writes_file_nfo = mirror_nfo
    && file_nfo_episode(&row.units) == Some((season, episode_number));
```

- [ ] `mirror_nfo` 只控制 tvshow、season、分集 NFO 的写入。`mirror_episode_thumbs` 控制下载和缺图补查。统一返回 `Vec<(PathBuf, Option<String>)>` 给剧照阶段，移除只取剧照的重复查询。分集无数据或上游失败保留原值，禁止以空数据覆盖旧文件。取消后停止本组后续发布。
- [ ] 提取分集遍历和季素材准备后，复核主函数及新增函数均不超过 120 行。复跑红测并补测同一文件覆盖多集、跨季、多语言回退、人工覆盖、目录源超时。每集均可查询，单文件只写首集 NFO。后续可独立提交 `fix(api): adopt episode metadata independently of NFO mirroring`。

### Task R3 · P2 · 自动声纹任务排队时播放请求失去优先级

**证据**　[自动任务](../../../crates/api/src/probe_manager/admission_auto.rs#L134)在缺时长时创建 `kind=fingerprint_probe, stage=Metadata`，并[排入媒体信息队列](../../../crates/api/src/probe_manager/admission_auto.rs#L400)。[播放准入](../../../crates/api/src/probe_manager/admission.rs#L225)会尝试提速，但[现有判断](../../../crates/api/src/probe_manager/admission.rs#L603)只接受 `media_probe`。声纹队列未暂停时也不会触发替代流程。因此播放要等待原有队列，积压越大，首次获取流信息越慢。

**Files**　改 `crates/api/src/probe_manager/admission.rs`，可将纯播放准入提取到同目录 `admission_playback.rs` 并在 `crates/api/src/probe_manager.rs` 登记。复用 `dispatch/playback.rs` 的有界优先队列与 `admission_supersede.rs` 的暂停逻辑。测试在 `crates/api/tests/library_media_info_refresh/worker.rs`。

- [ ] 以[普通积压用例](../../../crates/api/tests/library_media_info_refresh/worker.rs#L304)为基础新增 `review_efae_playback_before_auto_fingerprint_metadata`。保留第 1 集的普通任务，把第 2 集改成以下自动准入。通过第 2 集的 Jellyfin 播放请求后才启动 worker，使用 `ProbeStartOrder` 记录真实开始顺序。

```rust
store.set_library_intro_settings(&fixture.library, true, true).unwrap();
let pref = store.file_coverage_by_id(preferred.file_id).unwrap().unwrap();
assert_eq!(fixture.state.probe.enqueue_auto_fingerprint_for_file(&pref).unwrap(),
    api::probe_manager::AutoFingerprintAdmission::Queued);
let unit = store.active_probe_unit_for_ledger(&preferred.file_id.to_string()).unwrap().unwrap();
assert_eq!(unit.stage, store::ProbeDispatchStage::Metadata);
assert_eq!(store.get_probe_job(&unit.job_id).unwrap().unwrap().kind, "fingerprint_probe");
```

- [ ] 运行下列命令。实测顺序为 `Episode.1.mkv → Episode.2.mkv`，预期为 `Episode.2.mkv → Episode.1.mkv`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test library_media_info_refresh review_efae_playback_before_auto_fingerprint_metadata -- --test-threads=4
```

- [ ] 在 `request_playback_metadata` 的退避检查通过后、普通任务提速前，为正在排队的自动任务增加专门判断。核对当前活跃项、来源版本和自动任务标志。按现有准入规则排除手工强制覆盖、已进入声纹阶段、已运行及等待远程读取的任务。若声纹已暂停，保留现有[替代流程](../../../crates/api/src/probe_manager/admission_supersede.rs#L6)。

```rust
let ledger_id = row.file.file_id.to_string();
if !self.fingerprint_dispatch_paused()
    && !self.should_defer_remote_dispatch(&row.file.path)
    && let Some(active) = self.store.active_probe_unit_for_ledger(&ledger_id)?
    && active.status == "queued" && active.stage == store::ProbeDispatchStage::Metadata
    && active.force_fingerprint && !active.overwrite_markers
    && self.store.get_probe_job(&active.job_id)?.is_some_and(|j| j.kind == "fingerprint_probe")
    && self.prefer_playback_metadata(store::ProbeDispatchId {
        job_id: active.job_id.clone(), ledger_id, stage: store::ProbeDispatchStage::Metadata,
    })
{
    return Ok(policy::ProbeRequestResult::Queued { job_id: active.job_id });
}
```

- [ ] 保留 [prefer_playback_metadata](../../../crates/api/src/probe_manager/dispatch/playback.rs#L31) 的 8 项上限、去重和按 job、文件、阶段的 SQLite 领用校验。优先队列已满则保留原工作，禁止再建一项任务。不要给整个 job 加暂停豁免或调用 `mark_explicit_fingerprint_retry`，避免后续声纹绕过暂停。
- [ ] 复跑上述测试及原有播放优先、暂停、重试、远程准入对照。增加阶段已变化、连续 Range 请求、偏好队列已满、等待时取消四项，检查一个版本只落一次流信息，后续声纹仍受独立闸门控制。后续可独立提交 `fix(api): prioritize the queued metadata stage needed by playback`。

## 模块验收

- [ ] 两个测试二进制中的相关用例全部通过，保留原有超时和并发约束。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 catalog_refresh_unified:: -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test library_media_info_refresh -- --test-threads=4
```
