//! Backdrop (`fanart.jpg`) fetch/publish helpers guarded by `backdrop_locked`,
//! monotonic manual revisions, and `SidecarScope` root confinement.

use std::path::{Path, PathBuf};

use domain::Media;

use super::locks::{ArtworkKind, current_manual_revision, read_locks};
use super::{ArtworkOutcome, fetch_artwork, pick_candidate, record_backdrop};
use crate::management::ApiState;
use crate::scrape_metadata::sidecar_scope::{SidecarScope, atomic_write_sidecar};
use crate::scrape_store::ScrapeStoreExt;

/// Best-effort backdrop (`fanart.jpg`) beside a file (or show root for `Season X` dirs).
pub fn backdrop_target(video: &Path) -> Option<PathBuf> {
    let dir = video.parent()?;
    let show_dir = if dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.to_ascii_lowercase().starts_with("season"))
    {
        dir.parent().unwrap_or(dir)
    } else {
        dir
    };
    Some(show_dir.join("fanart.jpg"))
}

pub fn attach_backdrop(state: &ApiState, media: &Media, video: &Path) -> Option<Vec<u8>> {
    attach_backdrop_opts(state, media, video, false, None)
}

pub fn force_attach_backdrop(state: &ApiState, media: &Media, video: &Path) -> Option<Vec<u8>> {
    attach_backdrop_opts(state, media, video, true, None)
}

pub fn attach_backdrop_outcome(state: &ApiState, media: &Media, video: &Path) -> ArtworkOutcome {
    attach_backdrop_outcome_opts(state, media, video, false, None)
}

pub(crate) fn attach_backdrop_outcome_scoped(
    state: &ApiState,
    media: &Media,
    video: &Path,
    force: bool,
    scope: &SidecarScope,
) -> ArtworkOutcome {
    attach_backdrop_outcome_opts(state, media, video, force, Some(scope))
}

fn attach_backdrop_opts(
    state: &ApiState,
    media: &Media,
    video: &Path,
    force: bool,
    scope: Option<&SidecarScope>,
) -> Option<Vec<u8>> {
    let outcome = attach_backdrop_outcome_opts(state, media, video, force, scope);
    match outcome {
        ArtworkOutcome::Written | ArtworkOutcome::AlreadyPresent => {
            let target = backdrop_target(video)?;
            std::fs::read(&target).ok()
        }
        ArtworkOutcome::Skipped | ArtworkOutcome::Failed => None,
    }
}

fn check_backdrop_unlocked(
    state: &ApiState,
    media: &Media,
    target: &Path,
    expected_rev: u64,
) -> Result<bool, ()> {
    if current_manual_revision(media.id, ArtworkKind::Backdrop) != expected_rev {
        tracing::debug!(media = %media.title, "背景图手动版本已更新，取消过期自动刷新");
        return Ok(false);
    }
    match read_locks(state.store.as_ref(), media.id) {
        Ok(locks) if locks.backdrop_locked => {
            tracing::debug!(media = %media.title, path = %target.display(), "背景图已锁定，保留现有文件");
            Ok(false)
        }
        Ok(_) => Ok(true),
        Err(error) => {
            tracing::warn!(%error, media = %media.title, "读取背景图锁定状态失败，按锁定拒绝覆盖");
            Err(())
        }
    }
}

fn attach_backdrop_outcome_opts(
    state: &ApiState,
    media: &Media,
    video: &Path,
    force: bool,
    explicit_scope: Option<&SidecarScope>,
) -> ArtworkOutcome {
    let captured_rev = current_manual_revision(media.id, ArtworkKind::Backdrop);
    let scope = match explicit_scope {
        Some(s) => s.clone(),
        None => match SidecarScope::capture_for_video(state, video) {
            Ok(s) => s,
            Err(error) => {
                tracing::warn!(%error, media = %media.title, video = %video.display(), "捕获背景图目录范围失败，跳过背景图");
                return ArtworkOutcome::Skipped;
            }
        },
    };
    let Some(config) = state.store.as_ref().get_scrape_config().ok() else {
        tracing::warn!(media = %media.title, "读取刮削配置失败，跳过背景图");
        return ArtworkOutcome::Failed;
    };
    if !config.effective.mirror_images {
        tracing::info!(media = %media.title, "镜像图片已关闭，跳过背景图");
        return ArtworkOutcome::Skipped;
    }
    if !crate::scrape_metadata::targets::video_present(video) {
        return ArtworkOutcome::Skipped;
    }
    let Some(target) = backdrop_target(video) else {
        tracing::warn!(media = %media.title, video = %video.display(), "背景图落盘失败：视频没有父目录");
        return ArtworkOutcome::Failed;
    };
    if let Err(reason) = scope.validate_target(&target) {
        tracing::warn!(media = %media.title, target = %target.display(), reason, "拒绝越界或符号链接背景图写入");
        return ArtworkOutcome::Skipped;
    }
    match check_backdrop_unlocked(state, media, &target, captured_rev) {
        Ok(false) => {
            if target.is_file() {
                record_backdrop(state, video, &target);
            }
            return ArtworkOutcome::AlreadyPresent;
        }
        Err(()) => return ArtworkOutcome::Failed,
        Ok(true) => {}
    }
    if !force && target.is_file() {
        tracing::debug!(media = %media.title, path = %target.display(), "背景图已存在，跳过下载");
        record_backdrop(state, video, &target);
        return ArtworkOutcome::AlreadyPresent;
    }
    let Some(tmdb_id) = media.tmdb_id.as_deref() else {
        tracing::warn!(media = %media.title, "没有 TMDB ID，跳过背景图");
        return ArtworkOutcome::Failed;
    };
    let candidates = match state.catalog.image_candidates(media.kind, tmdb_id) {
        Ok(candidates) => candidates,
        Err(error) => {
            tracing::warn!(%error, media = %media.title, tmdb_id, "拉取背景图候选失败");
            return ArtworkOutcome::Failed;
        }
    };
    if candidates.backdrops.is_empty() {
        tracing::warn!(media = %media.title, tmdb_id, "目录没有背景图候选");
        return ArtworkOutcome::Failed;
    }
    let Some(picked) = pick_candidate(
        &candidates.backdrops,
        &config.effective.backdrop_language_priority,
        config.effective.primary_language(),
        config.effective.backdrop_min_width,
    ) else {
        tracing::warn!(
            media = %media.title,
            tmdb_id,
            backdrops = candidates.backdrops.len(),
            min_width = config.effective.backdrop_min_width,
            "没有符合语言和宽度的背景图候选"
        );
        return ArtworkOutcome::Failed;
    };
    let url = picked.url(&config.effective.backdrop_size);
    let Some(bytes) = fetch_artwork(state, media, "背景图", &url) else {
        return ArtworkOutcome::Failed;
    };
    if !crate::scrape_metadata::targets::video_present(video) {
        return ArtworkOutcome::Skipped;
    }
    match check_backdrop_unlocked(state, media, &target, captured_rev) {
        Ok(false) => return ArtworkOutcome::AlreadyPresent,
        Err(()) => return ArtworkOutcome::Failed,
        Ok(true) => {}
    }
    match atomic_write_sidecar(state, &scope, &target, &bytes) {
        Ok(()) => {
            tracing::info!(
                media = %media.title,
                path = %target.display(),
                bytes = bytes.len(),
                "背景图已写入"
            );
            record_backdrop(state, video, &target);
            ArtworkOutcome::Written
        }
        Err(error) => {
            tracing::warn!(%error, media = %media.title, path = %target.display(), "背景图安全写入失败");
            ArtworkOutcome::Skipped
        }
    }
}
