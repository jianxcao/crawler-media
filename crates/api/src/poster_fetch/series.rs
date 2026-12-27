//! Series-level poster refresh anchored at `show_root/poster.jpg`.

use std::path::Path;

use domain::Media;

use super::{
    ArtworkOutcome, ExistingPoster, attach_poster_catalog, check_existing_poster,
    record_discovered_artwork_with_poster,
};
use crate::management::ApiState;
use crate::scrape_store::ScrapeStoreExt;

/// Refresh a TV show's poster at `show_root/poster.jpg` without touching `Season X/poster.jpg`.
///
/// Only fetches catalog artwork (never falls back to video frame extraction) and
/// binds the refreshed file path explicitly during artwork discovery so an
/// existing season poster cannot shadow the show-root poster.
pub(crate) fn refresh_show_poster(
    state: &ApiState,
    media: &Media,
    sample_video: &Path,
    show_root: &Path,
    force: bool,
) -> ArtworkOutcome {
    if !crate::scrape_metadata::targets::video_present(sample_video) {
        return ArtworkOutcome::Skipped;
    }
    let lease = match state.acquire_path_work(sample_video, media.kind) {
        Ok(lease) => lease,
        Err(error) => {
            tracing::warn!(
                %error,
                media = %media.title,
                video = %sample_video.display(),
                "获取剧集工作租约失败，跳过剧集海报刷新"
            );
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
        tracing::info!(media = %media.title, "镜像图片已关闭，跳过剧集海报刷新");
        return ArtworkOutcome::Skipped;
    }
    if !crate::scrape_metadata::targets::video_present(sample_video) {
        return ArtworkOutcome::Skipped;
    }
    let target = show_root.join("poster.jpg");
    tracing::debug!(
        media = %media.title,
        video = %sample_video.display(),
        target = %target.display(),
        "刷新剧集根目录海报"
    );
    match check_existing_poster(state, media, &target, force) {
        ExistingPoster::Locked | ExistingPoster::Present => {
            record_discovered_artwork_with_poster(state, sample_video, Some(&target));
            return ArtworkOutcome::AlreadyPresent;
        }
        ExistingPoster::Missing => {}
    }
    if attach_poster_catalog(state, media, sample_video, &target, lease.as_ref()).is_some() {
        record_discovered_artwork_with_poster(state, sample_video, Some(&target));
        return ArtworkOutcome::Written;
    }
    if !crate::scrape_metadata::targets::video_present(sample_video) {
        return ArtworkOutcome::Skipped;
    }
    ArtworkOutcome::Failed
}
