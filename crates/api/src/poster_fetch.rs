use std::path::Path;
use std::sync::Arc;

use crate::catalog::ArtworkCandidate;
use domain::Media;

use crate::management::ApiState;
use crate::scrape_store::ScrapeStoreExt;

pub(crate) mod backdrop;
pub(crate) mod locks;
mod policy;
mod series;
pub(crate) use backdrop::attach_backdrop_outcome_scoped;
pub use backdrop::{
    attach_backdrop, attach_backdrop_outcome, backdrop_target, force_attach_backdrop,
};
pub(crate) use policy::allowed_fanart_url;
pub(crate) use series::refresh_show_poster_scoped;

pub trait PosterFetch: Send + Sync {
    fn get(&self, url: &str) -> Result<Vec<u8>, String>;
    fn get_fanart(&self, url: &str) -> Result<Vec<u8>, String> {
        self.get(url)
    }
    fn write(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        std::fs::write(path, bytes)
    }
}

pub struct HttpPoster;

impl HttpPoster {
    #[cfg(test)]
    pub(crate) fn get_with_policy(
        &self,
        url: &str,
        allowed: impl Fn(&str) -> bool,
    ) -> Result<Vec<u8>, String> {
        policy::fetch_with_policy(url, allowed)
    }
}

impl PosterFetch for HttpPoster {
    fn get(&self, url: &str) -> Result<Vec<u8>, String> {
        policy::fetch_with_policy(url, crate::http::image_proxy::allowed_url)
    }

    fn get_fanart(&self, url: &str) -> Result<Vec<u8>, String> {
        policy::fetch_with_policy(url, allowed_fanart_url)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtworkOutcome {
    Written,
    AlreadyPresent,
    Skipped,
    Failed,
}
/// Best-effort poster for a transferred file (Emby-style):
/// 1. catalog poster URL (TMDB etc.) if reachable;
/// 2. else extract a video frame locally (network-independent fallback).
///
/// Writes `poster.jpg` beside the video. Any failure keeps sidecars intact.
pub fn attach_poster(state: &ApiState, media: &Media, video: &Path) -> Option<Vec<u8>> {
    attach_poster_opts(state, media, video, true)
}

/// Refresh `poster.jpg` from TMDB for the periodic catalog refresh job.
///
/// Honors `mirror_images` and `poster_locked`. When TMDB fails and a poster
/// file already exists on disk, returns `ArtworkOutcome::Failed` without
/// overwriting it with an ffmpeg frame grab.
pub fn refresh_poster_from_catalog(
    state: &ApiState,
    media: &Media,
    video: &Path,
) -> ArtworkOutcome {
    attach_poster_with_opts(state, media, video, true, false, |video| {
        let lease = state.acquire_path_work(video, media.kind)?;
        let control = lease
            .as_ref()
            .map(|lease| lease.control().clone())
            .unwrap_or_default();
        frame_poster_controlled(video, &control)
    })
}

/// 扫描缺图补齐专用的海报附着：
/// 当 `target` 已存在时，直接复用现有文件，不重复走网络下载或视频截帧；
/// 仅当海报文件不存在时才执行下载或截帧补齐。
#[allow(dead_code)]
pub fn attach_poster_if_missing(state: &ApiState, media: &Media, video: &Path) -> Option<Vec<u8>> {
    match attach_poster_outcome_opts(state, media, video, false) {
        ArtworkOutcome::Written | ArtworkOutcome::AlreadyPresent => {
            let target = video.parent().map(|p| p.join("poster.jpg"))?;
            std::fs::read(&target).ok()
        }
        ArtworkOutcome::Skipped | ArtworkOutcome::Failed => None,
    }
}

pub fn attach_poster_outcome_if_missing(
    state: &ApiState,
    media: &Media,
    video: &Path,
) -> ArtworkOutcome {
    attach_poster_outcome_opts(state, media, video, false)
}

fn attach_poster_opts(
    state: &ApiState,
    media: &Media,
    video: &Path,
    force: bool,
) -> Option<Vec<u8>> {
    let outcome = attach_poster_outcome_opts(state, media, video, force);
    match outcome {
        ArtworkOutcome::Written | ArtworkOutcome::AlreadyPresent => {
            let target = video.parent()?.join("poster.jpg");
            std::fs::read(&target).ok()
        }
        ArtworkOutcome::Skipped | ArtworkOutcome::Failed => None,
    }
}

fn attach_poster_outcome_opts(
    state: &ApiState,
    media: &Media,
    video: &Path,
    force: bool,
) -> ArtworkOutcome {
    attach_poster_with(state, media, video, force, |video| {
        let lease = state.acquire_path_work(video, media.kind)?;
        let control = lease
            .as_ref()
            .map(|lease| lease.control().clone())
            .unwrap_or_default();
        frame_poster_controlled(video, &control)
    })
}

enum ExistingPoster {
    Locked,
    Present,
    Missing,
}

fn check_existing_poster(
    state: &ApiState,
    media: &Media,
    target: &Path,
    force: bool,
) -> ExistingPoster {
    let locked = match locks::read_locks(state.store.as_ref(), media.id) {
        Ok(lock_state) => lock_state.poster_locked,
        Err(error) => {
            tracing::warn!(%error, media = %media.title, path = %target.display(), "读取海报锁定状态失败，按锁定拒绝覆盖");
            return ExistingPoster::Locked;
        }
    };
    if locked && target.is_file() {
        tracing::debug!(media = %media.title, path = %target.display(), "海报已锁定，保留现有文件");
        return match std::fs::metadata(target) {
            Ok(_) => ExistingPoster::Locked,
            Err(error) => {
                tracing::warn!(%error, media = %media.title, path = %target.display(), "读取已锁定海报元数据失败");
                ExistingPoster::Missing
            }
        };
    }
    if locked {
        return ExistingPoster::Locked;
    }
    if !force && target.is_file() {
        tracing::debug!(media = %media.title, path = %target.display(), "海报已存在且未锁定强制刷新，跳过重新下载/截帧");
        return match std::fs::metadata(target) {
            Ok(_) => ExistingPoster::Present,
            Err(error) => {
                tracing::warn!(%error, media = %media.title, path = %target.display(), "读取已有海报元数据失败");
                ExistingPoster::Missing
            }
        };
    }
    ExistingPoster::Missing
}

fn attach_poster_catalog_scoped(
    state: &ApiState,
    media: &Media,
    video: &Path,
    target: &Path,
    lease: Option<&crate::library_lifecycle::LibraryWorkLease>,
    scope: Option<&crate::scrape_metadata::sidecar_scope::SidecarScope>,
    expected_rev: Option<u64>,
) -> Option<Vec<u8>> {
    let tmdb_id = media.tmdb_id.as_deref()?;
    let config = state.store.as_ref().get_scrape_config().ok();
    let size = config
        .as_ref()
        .map(|c| c.effective.poster_size.as_str())
        .unwrap_or("w780");
    let mode = config
        .as_ref()
        .map(|c| c.effective.poster_mode.as_str())
        .unwrap_or("default");
    let picked: Option<Vec<u8>> = if mode == "language" {
        language_poster(state, media, tmdb_id, config.as_ref())
    } else {
        match state.catalog.poster_url(media.kind, tmdb_id) {
            Ok(Some(url)) => fetch_artwork(state, media, "海报", &poster_url_at_size(&url, size)),
            Ok(None) => {
                tracing::warn!(media = %media.title, tmdb_id, "目录没有海报地址");
                None
            }
            Err(error) => {
                tracing::warn!(%error, media = %media.title, tmdb_id, "查询海报地址失败");
                None
            }
        }
    };
    let bytes = picked?;
    if !crate::scrape_metadata::targets::video_present(video) {
        return None;
    }
    if let Some(rev) = expected_rev
        && locks::current_manual_revision(media.id, locks::ArtworkKind::Poster) != rev
    {
        tracing::debug!(media = %media.title, "海报手动版本已更新，取消过期自动写入");
        return None;
    }
    match locks::read_locks(state.store.as_ref(), media.id) {
        Ok(lock_state) if lock_state.poster_locked => {
            tracing::debug!(media = %media.title, path = %target.display(), "海报已锁定，取消自动覆盖");
            return None;
        }
        Err(error) => {
            tracing::warn!(%error, media = %media.title, "读取海报锁定状态失败，按锁定拒绝覆盖");
            return None;
        }
        Ok(_) => {}
    }
    if let Some(scope) = scope {
        return match crate::scrape_metadata::sidecar_scope::atomic_write_sidecar(
            state, scope, target, &bytes,
        ) {
            Ok(()) => Some(bytes),
            Err(error) => {
                tracing::warn!(%error, media = %media.title, path = %target.display(), "海报安全写入失败");
                None
            }
        };
    }
    publish_artwork(lease, media, target, "海报", &bytes)
}

fn attach_poster_with(
    state: &ApiState,
    media: &Media,
    video: &Path,
    force: bool,
    frame: impl Fn(&Path) -> Result<Vec<u8>, String>,
) -> ArtworkOutcome {
    attach_poster_with_opts(state, media, video, force, true, frame)
}

fn attach_poster_with_opts(
    state: &ApiState,
    media: &Media,
    video: &Path,
    force: bool,
    allow_frame_overwrite: bool,
    frame: impl Fn(&Path) -> Result<Vec<u8>, String>,
) -> ArtworkOutcome {
    if !crate::scrape_metadata::targets::video_present(video) {
        return ArtworkOutcome::Skipped;
    }
    let lease = match state.acquire_path_work(video, media.kind) {
        Ok(lease) => lease,
        Err(error) => {
            tracing::warn!(%error, media = %media.title, video = %video.display(), "获取路径工作租约失败，跳过海报");
            return ArtworkOutcome::Skipped;
        }
    };
    let mirror_images = state
        .store
        .as_ref()
        .get_scrape_config()
        .ok()
        .map(|config| config.effective.mirror_images)
        .unwrap_or(true);
    if !mirror_images {
        tracing::info!(media = %media.title, "镜像图片已关闭，跳过海报");
        return ArtworkOutcome::Skipped;
    }
    if !crate::scrape_metadata::targets::video_present(video) {
        return ArtworkOutcome::Skipped;
    }
    let Some(dir) = video.parent() else {
        tracing::warn!(media = %media.title, video = %video.display(), "海报落盘失败：视频没有父目录");
        return ArtworkOutcome::Failed;
    };
    let target = dir.join("poster.jpg");
    tracing::debug!(media = %media.title, video = %video.display(), target = %target.display(), "为媒体文件补充海报");

    let captured_rev = locks::current_manual_revision(media.id, locks::ArtworkKind::Poster);
    match check_existing_poster(state, media, &target, force) {
        ExistingPoster::Locked | ExistingPoster::Present => {
            record_discovered_artwork(state, video);
            return ArtworkOutcome::AlreadyPresent;
        }
        ExistingPoster::Missing => {}
    }

    // Channel 1: catalog artwork.
    if attach_poster_catalog_scoped(
        state,
        media,
        video,
        &target,
        lease.as_ref(),
        None,
        Some(captured_rev),
    )
    .is_some()
    {
        record_discovered_artwork(state, video);
        return ArtworkOutcome::Written;
    }
    if !crate::scrape_metadata::targets::video_present(video) {
        return ArtworkOutcome::Skipped;
    }
    if !allow_frame_overwrite && target.is_file() {
        tracing::debug!(
            media = %media.title,
            target = %target.display(),
            "上游海报拉取失败，保留现有海报不以截帧覆盖"
        );
        return ArtworkOutcome::Failed;
    }

    // Channel 2: local video frame → 2:3 poster (no network needed).
    if let Some(outcome) = write_frame_poster(state, media, video, &target, lease.as_ref(), frame) {
        if matches!(
            outcome,
            ArtworkOutcome::Written | ArtworkOutcome::AlreadyPresent
        ) {
            record_discovered_artwork(state, video);
        }
        return outcome;
    }
    tracing::warn!(
        media = %media.title,
        video = %video.display(),
        target = %target.display(),
        "海报未写入"
    );
    ArtworkOutcome::Failed
}

fn language_poster(
    state: &ApiState,
    media: &Media,
    tmdb_id: &str,
    config: Option<&crate::scrape_config::ScrapeConfig>,
) -> Option<Vec<u8>> {
    match state.catalog.image_candidates(media.kind, tmdb_id) {
        Ok(candidates) => {
            let effective = config.map(|c| &c.effective);
            let meta = effective.map(|e| e.primary_language()).unwrap_or("zh-CN");
            let priority = effective
                .map(|e| e.poster_language_priority.as_slice())
                .unwrap_or_default();
            let min = effective.map(|e| e.poster_min_width).unwrap_or(500);
            let size = effective.map(|e| e.poster_size.as_str()).unwrap_or("w780");
            match pick_candidate(&candidates.posters, priority, meta, min) {
                Some(candidate) => fetch_artwork(state, media, "海报", &candidate.url(size)),
                None => {
                    tracing::warn!(
                        media = %media.title,
                        tmdb_id,
                        posters = candidates.posters.len(),
                        min_width = min,
                        "没有符合语言和宽度的海报候选"
                    );
                    None
                }
            }
        }
        Err(error) => {
            tracing::warn!(%error, media = %media.title, tmdb_id, "拉取海报候选失败");
            None
        }
    }
}

fn write_frame_poster(
    state: &ApiState,
    media: &Media,
    video: &Path,
    target: &Path,
    lease: Option<&crate::library_lifecycle::LibraryWorkLease>,
    frame: impl Fn(&Path) -> Result<Vec<u8>, String>,
) -> Option<ArtworkOutcome> {
    let is_strm = video
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("strm"));
    // The source disappearing wins over every policy question: there is nothing to
    // frame, and that is "skipped", not "failed".
    if !crate::scrape_metadata::targets::video_present(video) {
        tracing::debug!(video = %video.display(), "源视频已不存在，跳过截帧海报");
        return Some(ArtworkOutcome::Skipped);
    }
    // Thumbnail generation is a Library setting, so a file no Library recorded has no
    // policy to consult: skip the channel instead of defaulting to "allowed".
    let Some(library_id) = recorded_library_id(state, video) else {
        return Some(ArtworkOutcome::Skipped);
    };
    if is_strm || !thumbnails_allowed(state, &library_id) {
        return None;
    }
    match frame_poster_with(video, frame) {
        Ok(bytes) if !bytes.is_empty() => {
            if !crate::scrape_metadata::targets::video_present(video) {
                tracing::debug!(video = %video.display(), "源视频已不存在，跳过截帧海报写入");
                return Some(ArtworkOutcome::Skipped);
            }
            if publish_artwork(lease, media, target, "海报", &bytes).is_some() {
                Some(ArtworkOutcome::Written)
            } else {
                Some(ArtworkOutcome::Failed)
            }
        }
        Ok(_) => {
            tracing::warn!(media = %media.title, video = %video.display(), "视频截帧海报为空");
            None
        }
        Err(error) => {
            tracing::warn!(%error, media = %media.title, video = %video.display(), "视频截帧海报失败");
            None
        }
    }
}

/// The Library that recorded `video`. Ownership is the row's explicit
/// `library_files.library_id`; the path is only the identity of the row.
fn recorded_library_id(state: &ApiState, video: &Path) -> Option<domain::LibraryId> {
    let store = state.store.as_ref();
    match store.file_coverage_by_path(&video.to_string_lossy()) {
        Ok(Some(coverage)) => Some(coverage.file.library_id),
        Ok(None) => {
            tracing::debug!(video = %video.display(), "文件没有台账归属，跳过截帧海报");
            None
        }
        Err(error) => {
            tracing::warn!(%error, video = %video.display(), "读取文件归属失败，跳过截帧海报");
            None
        }
    }
}

/// Thumbnail generation is a Library setting. The Library comes from the file's
/// recorded owner, never from which root the path starts with, and a lookup that
/// fails refuses the work instead of silently allowing it.
fn thumbnails_allowed(state: &ApiState, library_id: &domain::LibraryId) -> bool {
    let store = state.store.as_ref();
    match store.get_library(&library_id.to_string()) {
        Ok(Some(library)) => library.generate_thumbnails,
        Ok(None) => {
            tracing::warn!(%library_id, "文件记录的 Library 已不存在，跳过截帧海报");
            false
        }
        Err(error) => {
            tracing::warn!(%error, %library_id, "读取 Library 缩略图设置失败，跳过截帧海报");
            false
        }
    }
}

fn frame_poster_with(
    video: &Path,
    frame: impl Fn(&Path) -> Result<Vec<u8>, String>,
) -> Result<Vec<u8>, String> {
    if !crate::scrape_metadata::targets::video_present(video) {
        return Err("source missing".into());
    }
    frame(video)
}

fn fetch_artwork(state: &ApiState, media: &Media, kind: &str, url: &str) -> Option<Vec<u8>> {
    match state.poster_fetch.get(url) {
        Ok(bytes) if !bytes.is_empty() => Some(bytes),
        Ok(_) => {
            tracing::warn!(media = %media.title, url, "{kind}下载结果为空");
            None
        }
        Err(error) => {
            tracing::warn!(%error, media = %media.title, url, "{kind}下载失败");
            None
        }
    }
}

fn write_artwork(media: &Media, target: &Path, kind: &str, bytes: &[u8]) -> Option<Vec<u8>> {
    match std::fs::write(target, bytes) {
        Ok(()) => {
            tracing::info!(
                media = %media.title,
                path = %target.display(),
                bytes = bytes.len(),
                "{kind}已写入"
            );
            Some(bytes.to_vec())
        }
        Err(error) => {
            if error.kind() == std::io::ErrorKind::NotFound {
                tracing::debug!(path = %target.display(), "目标目录不存在，跳过{kind}写入");
            } else {
                tracing::warn!(%error, media = %media.title, path = %target.display(), "{kind}写入失败");
            }
            None
        }
    }
}

fn publish_artwork(
    lease: Option<&crate::library_lifecycle::LibraryWorkLease>,
    media: &Media,
    target: &Path,
    kind: &str,
    bytes: &[u8],
) -> Option<Vec<u8>> {
    match lease {
        Some(lease) => lease
            .publish(|| Ok(write_artwork(media, target, kind, bytes)))
            .ok()
            .flatten(),
        None => write_artwork(media, target, kind, bytes),
    }
}

fn poster_url_at_size(url: &str, size: &str) -> String {
    url.replace("/t/p/w342/", &format!("/t/p/{size}/"))
}

/// Persist the artwork that now exists beside `video` on its file row.
///
/// Discovery runs after the write, so only files that really carry artwork get a
/// reference. The version check keeps a late worker from attaching artwork to a file
/// that was replaced while the download ran.
pub(crate) fn record_discovered_artwork(state: &ApiState, video: &Path) {
    record_discovered_artwork_with_poster(state, video, None);
}

/// Persist ONLY `backdrop_path` without overwriting sibling artwork columns.
pub(crate) fn record_backdrop(state: &ApiState, video: &Path, backdrop_path: &Path) {
    record_single_artwork(
        state,
        video,
        store::library_write::FileArtwork {
            poster: None,
            backdrop: Some(backdrop_path),
            still: None,
        },
        "背景图",
    );
}

/// Persist ONLY `still_path` without overwriting sibling artwork columns.
pub(crate) fn record_still(state: &ApiState, video: &Path, still_path: &Path) {
    record_single_artwork(
        state,
        video,
        store::library_write::FileArtwork {
            poster: None,
            backdrop: None,
            still: Some(still_path),
        },
        "剧照",
    );
}

fn record_single_artwork(
    state: &ApiState,
    video: &Path,
    artwork: store::library_write::FileArtwork<'_>,
    label: &str,
) {
    let captured =
        crate::http::store_wait::with_store_read(state, &[store::Db::Library], |store| {
            store.file_version_for_path(&video.to_string_lossy())
        });
    let (file_id, version) = match captured {
        Ok(Ok(Some(version))) => version,
        Ok(Ok(None)) => return,
        Ok(Err(error)) => {
            tracing::error!(%error, video=%video.display(), "failed to capture artwork owner");
            return;
        }
        Err(_) => {
            tracing::warn!(video=%video.display(), "artwork owner capture is busy");
            return;
        }
    };
    let result = crate::http::store_wait::with_foreground_store(state, |store| {
        state
            .require_writable()
            .map_err(|_| store::StoreError::Protected("instance.read_only".into()))?;
        state
            .require_write_admitted()
            .map_err(|_| store::StoreError::Protected("runtime.busy".into()))?;
        store.record_file_artwork(file_id, &version, &artwork)
    });
    match result {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => tracing::warn!(%error, video=%video.display(), "记录文件{label}失败"),
        Err(_) => tracing::warn!(video=%video.display(), "artwork publication is busy"),
    }
}

pub(crate) fn record_discovered_artwork_with_poster(
    state: &ApiState,
    video: &Path,
    poster_override: Option<&Path>,
) {
    let captured =
        crate::http::store_wait::with_store_read(state, &[store::Db::Library], |store| {
            store.file_version_for_path(&video.to_string_lossy())
        });
    let (file_id, version) = match captured {
        Ok(Ok(Some(version))) => version,
        Ok(Ok(None)) => return,
        Ok(Err(error)) => {
            tracing::error!(%error, video=%video.display(), "failed to capture artwork owner");
            return;
        }
        Err(_) => {
            tracing::warn!(video=%video.display(), "artwork owner capture is busy");
            return;
        }
    };
    let discovered = store::files::DiscoveredArtwork::discover_with(video, |path| {
        state.file_stats.is_file(path)
    });
    let poster = match poster_override {
        Some(path) if state.file_stats.is_file(path) => Some(path),
        _ => discovered.poster.as_deref(),
    };
    let result = crate::http::store_wait::with_foreground_store(state, |store| {
        state
            .require_writable()
            .map_err(|_| store::StoreError::Protected("instance.read_only".into()))?;
        state
            .require_write_admitted()
            .map_err(|_| store::StoreError::Protected("runtime.busy".into()))?;
        store.record_file_artwork(
            file_id,
            &version,
            &store::library_write::FileArtwork {
                poster,
                backdrop: discovered.backdrop.as_deref(),
                still: discovered.still.as_deref(),
            },
        )
    });
    match result {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => {
            tracing::warn!(%error, video=%video.display(), "记录文件封面失败：封面不会出现在卡片上")
        }
        Err(_) => tracing::warn!(video=%video.display(), "artwork publication is busy"),
    }
}

/// Extract a 2:3 poster (342x513) from a video frame via ffmpeg.
#[allow(dead_code)]
pub fn frame_poster(video: &Path) -> Result<Vec<u8>, String> {
    frame_poster_controlled(video, &library::WorkControl::default())
}

fn frame_poster_controlled(
    video: &Path,
    control: &library::WorkControl,
) -> Result<Vec<u8>, String> {
    use std::process::Command;
    let out = tempfile_posters_dir()?.join(format!(
        "frame-{}-{}.jpg",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let mut command = Command::new("ffmpeg");
    command.args([
        "-y",
        "-ss",
        "60",
        "-i",
        &video.display().to_string(),
        "-frames:v",
        "1",
        "-vf",
        "scale=342:513:force_original_aspect_ratio=decrease,pad=342:513:(ow-iw)/2:(oh-ih)/2:black",
        "-q:v",
        "2",
        &out.display().to_string(),
    ]);
    let output = control.output(&mut command).map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err("ffmpeg frame extraction failed".into());
    }
    let bytes = std::fs::read(&out).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&out);
    Ok(bytes)
}

fn tempfile_posters_dir() -> Result<std::path::PathBuf, String> {
    let dir = std::env::temp_dir().join("crawler-media-posters");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

#[allow(dead_code)]
pub fn poster_fetch(state: &ApiState) -> Arc<dyn PosterFetch> {
    state.poster_fetch.clone()
}

/// Pick an artwork candidate by language-priority tiers + min-width gate.
/// Priority items: "" = 无文字 (null language), "meta" = metadata primary
/// language, otherwise a language code (subtag match). Falls back to any
/// candidate above the gate, then the first candidate.
pub fn pick_candidate<'a>(
    candidates: &'a [ArtworkCandidate],
    priority: &[String],
    meta_language: &str,
    min_width: u32,
) -> Option<&'a ArtworkCandidate> {
    let meta = lang_subtag(meta_language);
    for item in priority {
        let want = match item.trim() {
            "" => Some(None),
            "meta" => Some(Some(meta.clone())),
            lang => Some(Some(lang_subtag(lang))),
        };
        let Some(want) = want else { continue };
        if let Some(candidate) = candidates
            .iter()
            .find(|c| c.width >= min_width && lang_matches(&c.language, &want))
        {
            return Some(candidate);
        }
    }
    candidates
        .iter()
        .find(|c| c.width >= min_width)
        .or_else(|| candidates.first())
}

fn lang_subtag(language: &str) -> String {
    language
        .split('-')
        .next()
        .unwrap_or(language)
        .to_lowercase()
}

fn lang_matches(candidate: &Option<String>, want: &Option<String>) -> bool {
    match (candidate, want) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        (None, None) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests;
