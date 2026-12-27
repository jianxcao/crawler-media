# 目录刷新中的写入范围、手动图片和剧集海报 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 保护媒体库根外的文件和管理员选择的图片，让整剧刷新结果能够通过图片接口读取。

**Architecture:** 从已发布文件确定 Library 和根，检查每个实际写入目标。手动选择和自动刷新按图片种类独立管理。一次发布仅更新它负责的图片字段。

**Tech Stack:** Rust 2024、SQLite、Tokio、Axum、离线 TMDB 夹具、Nextest。

**Spec:** [审查总览](2026-12-27-marker-detection-review-048a49e3-index.md)、[仓库约束](../../../AGENTS.md)、[ADR-0008](../../../docs/adr/0008-sqlite-system-of-record.md)、[ADR-0012](../../../docs/adr/0012-library-removal.md)。

## Global Constraints

- 基于 `origin/main@92eab65f...feat/marker-detection@048a49e3`。本次仅提供方案。勾选框和提交说明供后续实施，当前未改产品代码或提交。
- 先按[附录](2026-12-27-marker-detection-review-048a49e3-reproductions.md)在隔离副本应用测试，再从副本根目录运行各任务的命令。每个筛选必须命中列出的测试。通过后按[总览](2026-12-27-marker-detection-review-048a49e3-index.md)做最终验收。
- 每库一个 writer，读使用读池，取得实际 writer 后复核准入。禁止嵌套 writer。任何锁不得跨 `.await`、网络或文件 IO。跨库更新必须可恢复。
- 不加兼容层和迁移垫片。生产 Rust 文件上限 800 行，函数上限 120 行，测试文件上限 3000 行。保持现有的远程读取并发 1、间隔 500ms 和媒体信息 worker 默认 1。

## Review Focus

1. R1 将 Season 1 本身设为根时，父目录的海报、背景和 NFO 不能被写入。
2. R1 写入目标越界、属于另一个根、变成符号链接或 Library 被隐藏时都应跳过。
3. R2 锁住背景图不能同时锁住海报，解除其中一种锁也不能误解锁另一种。
4. R2 自动下载未完成时用户上传图片，迟到的自动结果不能覆盖手工文件。
5. R3 既有季海报和整剧海报时，两份图片各自保留，整剧页面返回整剧图片。

---

## 文件分工

- 新建 `crates/api/src/scrape_metadata/sidecar_scope.rs`，在 `scrape_metadata/mod.rs` 声明。接入 [series.rs](../../../crates/api/src/scrape_metadata/series.rs#L90)、[episodes.rs](../../../crates/api/src/scrape_metadata/series/episodes.rs#L304) 和 [poster_fetch/series.rs](../../../crates/api/src/poster_fetch/series.rs#L19)。
- [poster_fetch.rs](../../../crates/api/src/poster_fetch.rs#L656) 已有 789 行，先将背景选择与发布移入 `crates/api/src/poster_fetch/backdrop.rs`。新增 `crates/api/src/poster_fetch/locks.rs` 统一手动锁读写。保留现有调用者需要的导出。
- [library_artwork.rs](../../../crates/api/src/http/library_artwork.rs#L86) 与 [writes.rs](../../../crates/api/src/http/library_artwork/writes.rs#L104) 负责手动选择和响应，[images.rs](../../../crates/api/src/http/library_artwork/images.rs#L199) 负责图片读取。保留静态图片的公开路由和可选用户上下文。
- 测试追加到 [catalog_refresh_unified.rs](../../../crates/api/tests/catalog_refresh_unified.rs) 和 [library_artwork_deletion.rs](../../../crates/api/tests/library_artwork_deletion.rs)，只使用临时库和离线图片。

### R1 · P1 · 定时刷新会改写媒体库根之外的文件

只把 `Show/Season 1` 配置为 Library 根。[show_root](../../../crates/api/src/scrape_metadata/work.rs#L109) 会推算到 `Show`。[海报写入](../../../crates/api/src/poster_fetch/series.rs#L29) 取得的是分集视频的租约，目标却是上级的 `poster.jpg`。[背景图路径](../../../crates/api/src/poster_fetch.rs#L656) 也向上跳一层。[NFO 写入](../../../crates/api/src/scrape_metadata/series/episodes.rs#L314) 在 `Ok(None)` 时仍可直接落盘。实测两个现有图片均被覆盖，开启 NFO 时还新建了 `Show/tvshow.nfo`。没有证据表明已有的手工 NFO 被覆盖。

**接口**　在 `sidecar_scope.rs` 定义 `pub(crate) struct SidecarScope`，保存来源 `LibraryId`、`root_id`、配置 revision、规范根、文件 ID 和版本。`SidecarScope::capture(state: &ApiState, row: &domain::FileCoverage) -> Result<Self, String>` 和 `SidecarScope::admit(&self, state: &ApiState, target: &Path) -> Result<LibraryWorkLease, String>` 分离快照和实际写入授权。

- [ ] **1. 先加测试。** `review048a_poster_outside` 与 `review048a_poster_outside_nfo_on` 在根外预置两份哨兵图片，分别关闭、开启 NFO。`review048a_control_hidden_early` 验证隐藏早于刮削时不写分集 NFO。再将目标改为符号链接、另一个库的路径，测试下载返回前撤销原根。

```rust
assert_eq!(std::fs::read(&show).unwrap(), b"keep-me");
assert_eq!(std::fs::read(&backdrop).unwrap(), b"original-backdrop");
assert!(!nfo.exists());
```

- [ ] **2. 运行命令。** 当前两份图片都变成 `img-v2`，NFO 开启时多出 502 字节的文件。根有效时的季图片和隐藏对照应通过。

```sh
python3 scripts/with-build-lock.py cargo nextest run --build-jobs 4 --test-threads 4 -p api --test api_suite_4 --no-fail-fast --show-progress=none --status-level=pass --final-status-level=fail -E 'test(review048a_poster_outside) | test(review048a_control_hidden_early) | test(review_efae_tv_keep_season_art) | test(review_efae_tv_adopt_without_nfo)'
```

- [ ] **3. 按来源确定归属。** 在 [global.rs](../../../crates/api/src/catalog_refresh/global.rs#L182) 和 `scrape_metadata/series.rs` 以 Library、根和剧目录分组，避免一个根的样本替另一个根授权。短读快照只提取数据库字段，租约外使用 [LibraryPathScope](../../../crates/store/src/library_scope.rs#L94) 和文件系统规范化已存在的父目录。目标必须在原启用根内，且归属仍是同一 Library 和 root_id。找不到所有者、路径解析失败或目标为符号链接都跳过。
- [ ] **4. 检查所有发布路径。** 下载前检查一次，发布前重新检查目标父目录身份、文件版本、配置和 Library 取消状态。使用同目录临时文件和原子替换，避免直接跟随目标符号链接。对库内来源要求确定的 Library 租约，禁止把失败降级为无租约写入。目录越界时跳过该整剧图片和 NFO，不得改写到季目录。合法的分集标题采纳、分集 NFO、缩略图继续运行。覆盖 `scrape_tv_fanart` 和 `fanart_artwork.rs::write_season_nfos` 内部实际生成的目标。
- [ ] **5. 复跑步骤 2 和额外对照。** 两份哨兵均应逐字节不变，根外没有新增侧车文件，库内正常刷新仍写入。后续提交建议为 `fix(scrape): confine sidecar publication to the source library root`。

### R2 · P1 · 上传背景图返回已锁定，下一次刷新仍覆盖手工文件

[手工入口](../../../crates/api/src/http/library_artwork/writes.rs#L175) 正确识别了 backdrop，却 [始终写入 poster_locked](../../../crates/api/src/http/library_artwork/writes.rs#L110)，成功响应为 `locked=true`。[候选接口](../../../crates/api/src/http/library_artwork.rs#L169) 将背景锁固定返回 false。[电影](../../../crates/api/src/catalog_refresh.rs#L166) 和 [电视剧](../../../crates/api/src/catalog_refresh/global.rs#L209) 定时刷新都强制抓取背景，[发布](../../../crates/api/src/poster_fetch.rs#L764) 未复核背景锁。实际复现使用电影，电视剧走同一背景写入函数。

**接口**　在 `poster_fetch/locks.rs` 定义 `ArtworkKind::{Poster, Backdrop}`、`ArtworkLocks { poster_locked: bool, backdrop_locked: bool }`。`read_locks(store: &Store, media: MediaId) -> Result<ArtworkLocks, StoreError>` 和 `set_manual_lock(store: &Store, media: MediaId, kind: ArtworkKind, source: Option<&str>) -> Result<(), StoreError>` 按图片种类处理。保留按 Media 选择的语义。

- [ ] **1. 先加测试。** `review048a_backdrop` 上传手工图片，核实响应、初始内容、刷新后内容。再在 `library_artwork_deletion.rs` 增加双向锁定与逐类解锁场景，读取候选接口检查两个布尔值。利用可控的 `PosterFetch` 在自动下载期间插入用户上传，释放下载后检查手工字节。

```rust
assert_eq!(body["data"]["locked"], true);
assert!(original.ends_with(b"manual"));
assert_eq!(std::fs::read(&target).unwrap(), original);
```

- [ ] **2. 运行命令。** 当前刷新后的字节为 `img-v2`，手工文件原有 JPEG 头及 `manual` 内容丢失。

```sh
python3 scripts/with-build-lock.py cargo nextest run --build-jobs 4 --test-threads 4 -p api --test api_suite_4 --no-fail-fast --show-progress=none --status-level=pass --final-status-level=fail -E 'test(review048a_backdrop) | test(library_artwork_deletion::) | test(global_refresh_overwrites_metadata_and_unlocked_art_and_abandons_on_failure)'
```

- [ ] **3. 按种类更新。** 在 `writes.rs::capture` 的 `Target` 保留 kind。手动选择、上传、恢复自动均传入 kind。在 app.db 单写事务中对 `artwork.{media_id}` 的两个独立布尔值及各自来源做局部更新，防止并发读改写丢失。两者都解锁才可清理整条设置。候选接口返回保存的两个值。确认 `web/components/artwork-picker-dialog.tsx` 的两个页签各自显示正确状态。读取设置失败时拒绝覆盖并记录可诊断的错误。
- [ ] **4. 发布前防止迟到覆盖。** `force` 只跳过未锁定图片已存在的判断。自动任务在取图前读取锁和版本，取图后在发布点复查。手动与自动发布共用按 Media 和 kind 排序的发布队列，任务内部不持有互斥锁执行网络、文件 IO 或等待数据库。自动与手工都使用 R1 的目标检查，锁定期间不覆盖对应文件。上传或写锁失败不能返回锁定成功，清理自己生成的临时文件。保留现有成功更新海报和锁定海报的对照。
- [ ] **5. 复跑步骤 2 和上传竞争用例。** 手工背景不变，自动海报仍更新。两张都锁住后单独解锁背景，仅背景重新允许更新。后续提交建议为 `fix(artwork): preserve manual backdrops during scheduled refresh`。

### R3 · P2 · 剧集海报已写到磁盘，账本和接口仍选择季海报

[整剧刷新](../../../crates/api/src/poster_fetch/series.rs#L13) 的目标明确要求季海报不能遮住整剧海报。它先显式绑定剧目录海报，紧接着 [背景写入](../../../crates/api/src/poster_fetch.rs#L765) 触发全量发现。[发现顺序](../../../crates/store/src/files/artwork.rs#L29) 优先视频相邻目录，导致 [UPDATE](../../../crates/store/src/library_write/artwork.rs#L101) 回写季图片。另有独立的读取问题，[条目卡片](../../../crates/api/src/http/library.rs#L284) 使用文件 ID 构造图片地址，[图片端点](../../../crates/api/src/http/library_artwork/images.rs#L223) 只取视频路径，再次 [优先同目录](../../../crates/api/src/http/library_artwork/images.rs#L83)。只修数据库无法改变接口响应。

**接口**　新增 `pub(super) fn record_backdrop(state: &ApiState, video: &Path, target: &Path) -> Result<(), String>`，只提交背景字段。`images.rs` 中的 `read_sidecar_bytes` 增加 `preferred: Option<&Path>`，仅对合法且已绑定的作品海报优先使用，保持明确请求季海报和剧照时的现有语义。

- [ ] **1. 先加测试。** `review048a_stored_poster` 已记录 GET 字节并断言数据库路径。实施时把打印的字节也作为硬断言。再以缺少背景、网络失败和季目录单独请求为对照。

```rust
assert_eq!(std::fs::read(&season).unwrap(), b"season-art");
assert_eq!(std::fs::read(&show).unwrap(), b"img-v2");
assert_eq!(file.poster_path.as_deref(), Some(show.as_path()));
assert_eq!(bytes.as_ref(), b"img-v2");
```

- [ ] **2. 运行命令。** 当前磁盘两份内容正确，数据库记录 `Season 1/poster.jpg`，GET 返回 `season-art`。

```sh
python3 scripts/with-build-lock.py cargo nextest run --build-jobs 4 --test-threads 4 -p api --test api_suite_4 --no-fail-fast --show-progress=none --status-level=pass --final-status-level=fail -E 'test(review048a_stored_poster) | test(review_efae_tv_keep_season_art) | test(review_efae_tv_locked_show_poster_and_fetch_failure_preserve_file)'
```

- [ ] **3. 收窄写入字段。** 在背景已存在与成功写入分支均使用 `record_backdrop`，复用原有身份和版本校验，调用 `record_file_artwork` 时只传 `FileArtwork { poster: None, backdrop: Some(target), still: None }`。利用 Store 现有的部分更新语义保留整剧海报。检查后续剧照写入同样只更新对应字段。不要通过改动所有媒体的通用发现顺序来修单一作品的绑定。
- [ ] **4. 对齐读取。** 在 `artwork_bytes` 的读快照中一并提取 `coverage.file.poster_path` 和文件所属根，释放快照后再验证候选。若整剧图片已明确绑定且落在 R1 确认的剧目录中，优先读取该文件。仍需验证文件名、非符号链接、根内归属与可见性。绑定不存在时沿用合法候选。检查 [封面候选](../../../crates/api/src/http/library/assets.rs#L161) 与作品页面的一致性，保持电影、明确季图、剧照和公开静态图片路由行为。
- [ ] **5. 复跑步骤 2 及新增 GET 断言。** 两次定时刷新后整剧海报路径、返回字节和磁盘一致，季海报逐字节保留。后续提交建议为 `fix(artwork): keep series poster bindings across backdrop updates`。
