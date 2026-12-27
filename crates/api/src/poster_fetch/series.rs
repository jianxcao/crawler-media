//! Series-level poster refresh anchored at `show_root/poster.jpg`.

use std::path::Path;

use domain::Media;

use super::locks::{ArtworkKind, current_manual_revision};
use super::{
    ArtworkOutcome, ExistingPoster, attach_poster_catalog_scoped, check_existing_poster,
    record_discovered_artwork_with_poster,
};
use crate::management::ApiState;
use crate::scrape_metadata::sidecar_scope::SidecarScope;
use crate::scrape_store::ScrapeStoreExt;

/// Refresh a TV show's poster at `show_root/poster.jpg` without touching `Season X/poster.jpg`.
pub(crate) fn refresh_show_poster_scoped(
    state: &ApiState,
    media: &Media,
    sample_video: &Path,
    show_root: &Path,
    force: bool,
    scope: &SidecarScope,
) -> ArtworkOutcome {
    let captured_rev = current_manual_revision(media.id, ArtworkKind::Poster);
    if !crate::scrape_metadata::targets::video_present(sample_video) {
        return ArtworkOutcome::Skipped;
    }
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
    let target = show_root.join("poster.jpg");
    if let Err(reason) = scope.validate_target(&target) {
        tracing::warn!(
            media = %media.title,
            target = %target.display(),
            reason,
            "剧集根目录海报越界或为符号链接，跳过写入"
        );
        return ArtworkOutcome::Skipped;
    }
    tracing::debug!(
        media = %media.title,
        video = %sample_video.display(),
        target = %target.display(),
        "刷新剧集根目录海报"
    );
    match check_existing_poster(state, media, &target, force) {
        ExistingPoster::Locked => {
            if target.is_file() {
                record_discovered_artwork_with_poster(state, sample_video, Some(&target));
            }
            return ArtworkOutcome::AlreadyPresent;
        }
        ExistingPoster::Present => {
            record_discovered_artwork_with_poster(state, sample_video, Some(&target));
            return ArtworkOutcome::AlreadyPresent;
        }
        ExistingPoster::Missing => {}
    }
    if attach_poster_catalog_scoped(
        state,
        media,
        sample_video,
        &target,
        None,
        Some(scope),
        Some(captured_rev),
    )
    .is_some()
    {
        record_discovered_artwork_with_poster(state, sample_video, Some(&target));
        return ArtworkOutcome::Written;
    }
    if !crate::scrape_metadata::targets::video_present(sample_video) {
        return ArtworkOutcome::Skipped;
    }
    ArtworkOutcome::Failed
}
