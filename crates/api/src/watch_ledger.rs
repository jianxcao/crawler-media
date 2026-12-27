//! Scan publication: prepare DB context, observe files without Store, then commit.

use std::collections::HashMap;
use std::path::PathBuf;

use domain::{Confidence, LedgerId, Media, MediaId, MediaKind, QualitySource, Release, UnitKey};
use store::ScannedLedger;
use store::metadata::nfo_input::{
    NfoInputObserver, NfoInputReconcileObserved, NfoInputReconcilePlan,
};

use crate::Store;

mod intake;
#[cfg(test)]
mod tests;
pub(crate) use intake::reserve_intake_destination;

pub(crate) struct ScanLedgerPlan {
    files: Vec<PlannedFile>,
    existing: Vec<ExistingFile>,
    observer: NfoInputObserver,
}

struct PlannedFile {
    row: ScannedLedger,
    kind: MediaKind,
    context: store::ScanWriteContext,
    locale: String,
    pending_watch: Option<store::WatchIntakeProof>,
}

struct ExistingFile {
    file: domain::LibraryFile,
    reconcile: Option<NfoInputReconcilePlan>,
    context: store::ScanWriteContext,
}

pub(crate) struct ObservedScanFiles {
    rows: Vec<ScannedLedger>,
    contexts: Vec<store::ScanWriteContext>,
    watch_proofs: Vec<Option<store::WatchIntakeProof>>,
    existing: Vec<(
        domain::LibraryFile,
        store::ScanWriteContext,
        Option<NfoInputReconcileObserved>,
    )>,
}

pub(crate) struct IntakeLedgerPin {
    pub(crate) file_id: LedgerId,
    pub(crate) library_id: domain::LibraryId,
    pub(crate) proof: IntakeLedgerBinding,
}

pub(crate) enum IntakeLedgerBinding {
    Published(domain::FileVersion),
    Pending(store::WatchIntakeProof),
}

/// DB-only planning. The caller releases Store and its publication gate before observe.
pub(crate) fn plan_paths(
    store: &Store,
    paths: impl IntoIterator<Item = library::TransferredFile>,
) -> Result<ScanLedgerPlan, String> {
    plan_paths_with_intake_pins(store, paths.into_iter().map(|file| (file, None)))
}

pub(crate) fn plan_paths_with_intake_pins(
    store: &Store,
    paths: impl IntoIterator<Item = (library::TransferredFile, Option<IntakeLedgerPin>)>,
) -> Result<ScanLedgerPlan, String> {
    let mut plan = ScanLedgerPlan::new(store);
    for (file, intake_pin) in paths {
        if store
            .path_claimed_by_active_rename(&file.path)
            .map_err(|e| e.to_string())?
        {
            tracing::debug!(path = %file.path.display(), "跳过正在整理中的扫描路径");
            continue;
        }
        if store
            .scan_path_reserved(&file.path.to_string_lossy())
            .map_err(|e| e.to_string())?
        {
            if intake_pin.is_some() {
                return Err(format!(
                    "Watch intake 目标路径正由持久删除意图或 STRM 转换保留: {}",
                    file.path.display()
                ));
            }
            tracing::debug!(path = %file.path.display(), "跳过待删除或 STRM 转换保留中的扫描路径");
            continue;
        }
        if let Some(pin) = &intake_pin
            && let IntakeLedgerBinding::Pending(proof) = &pin.proof
        {
            plan.files.push(intake::plan_pending_watch_file(
                store, &file.path, pin, proof,
            )?);
            continue;
        }
        if plan.reuse(store, &file.path, true, intake_pin.as_ref())? {
            continue;
        }
        plan.files.push(plan_transferred_file(store, file)?);
    }
    Ok(plan)
}

fn plan_transferred_file(
    store: &Store,
    file: library::TransferredFile,
) -> Result<PlannedFile, String> {
    let parsed = file.identified_release.unwrap_or_else(|| {
        release::parse(
            file.path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default(),
        )
    });
    let mut incoming = media_from_release(&parsed);
    if let Some(identity) = file.nfo_identity {
        incoming.kind = identity.kind;
        incoming.title = identity.title.unwrap_or(incoming.title);
        incoming.year = identity.year;
        incoming.original_title = identity.original_title;
        incoming.tmdb_id = identity.tmdb_id;
        incoming.douban_id = identity.douban_id;
        incoming.tvdb_id = identity.tvdb_id;
        incoming.bangumi_id = identity.bangumi_id;
        incoming.anilist_id = identity.anilist_id;
    }
    let media = store
        .resolve_scanned_media(incoming)
        .map_err(|e| e.to_string())?;
    planned_file(store, file.path, media, Some(parsed))
}

pub(crate) fn plan_video_paths(
    store: &Store,
    paths: impl IntoIterator<Item = PathBuf>,
) -> Result<ScanLedgerPlan, String> {
    let mut plan = ScanLedgerPlan::new(store);
    for path in paths {
        if store
            .path_claimed_by_active_rename(&path)
            .map_err(|e| e.to_string())?
        {
            tracing::debug!(path = %path.display(), "跳过正在整理中的扫描视频路径");
            continue;
        }
        if store
            .scan_path_reserved(&path.to_string_lossy())
            .map_err(|e| e.to_string())?
        {
            tracing::debug!(path = %path.display(), "跳过待删除或 STRM 转换保留中的扫描视频路径");
            continue;
        }
        if plan.reuse(store, &path, false, None)? {
            continue;
        }
        let title = path
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_string();
        let media = store
            .ensure_media(Media {
                id: MediaId::new(),
                kind: MediaKind::Video,
                title,
                year: None,
                original_title: None,
                aliases: vec![],
                tmdb_id: None,
                douban_id: None,
                tvdb_id: None,
                bangumi_id: None,
                anilist_id: None,
            })
            .map_err(|e| e.to_string())?;
        plan.files.push(planned_file(store, path, media, None)?);
    }
    Ok(plan)
}

fn planned_file(
    store: &Store,
    path: PathBuf,
    media: Media,
    parsed: Option<Release>,
) -> Result<PlannedFile, String> {
    let units = match (&parsed, media.kind) {
        (Some(parsed), MediaKind::Tv) if parsed.abnormal_episode_span().is_some() => {
            let (from, to) = parsed.abnormal_episode_span().unwrap_or_default();
            tracing::warn!(
                path = %path.display(),
                from,
                to,
                max = Release::MAX_PLAUSIBLE_FILE_EPISODES,
                "abnormal episode mapping: file parsed as covering {} episodes; keeping only the first",
                to - from + 1
            );
            vec![UnitKey::new(parsed.season.unwrap_or(1) as i32, from as i32)]
        }
        (Some(parsed), MediaKind::Tv) => parsed
            .covered_episodes()
            .into_iter()
            .map(|(season, episode)| UnitKey::new(season as i32, episode as i32))
            .collect(),
        _ => vec![UnitKey::WHOLE],
    };
    let context = store
        .scan_write_context(&path, media.kind)
        .map_err(|e| e.to_string())?;
    let locale = store::library_query::library_display_locale(store, context.library_id)
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    Ok(PlannedFile {
        kind: media.kind,
        context,
        locale,
        pending_watch: None,
        row: ScannedLedger {
            file_id: LedgerId::new(),
            media_id: media.id,
            path: path.display().to_string(),
            units,
            resolution: parsed
                .as_ref()
                .and_then(|release| release.resolution.clone()),
            codec: parsed.as_ref().and_then(|release| release.codec.clone()),
            hdr: parsed.as_ref().and_then(|release| release.hdr.clone()),
            quality_source: QualitySource::Release,
            confidence: parsed
                .as_ref()
                .map_or(Confidence::High, |release| release.confidence),
            filter_score: None,
            source_version: String::new(),
            source_digest: None,
            size_bytes: None,
            created_ns: None,
            modified_ns: None,
            artwork: Default::default(),
            observations: vec![],
        },
    })
}

impl ScanLedgerPlan {
    fn new(store: &Store) -> Self {
        Self {
            files: vec![],
            existing: vec![],
            observer: store.nfo_input_observer(),
        }
    }

    fn reuse(
        &mut self,
        store: &Store,
        path: &std::path::Path,
        nfo: bool,
        intake_pin: Option<&IntakeLedgerPin>,
    ) -> Result<bool, String> {
        let row = store
            .file_coverage_by_path(&path.to_string_lossy())
            .map_err(|e| e.to_string())?;
        if let Some(pin) = intake_pin {
            let matches = match (&pin.proof, row.as_ref()) {
                (IntakeLedgerBinding::Published(version), Some(row)) => {
                    row.file.file_id == pin.file_id
                        && row.file.library_id == pin.library_id
                        && &row.file.version == version
                        && row.file.publication == domain::FilePublication::Published
                        && row.file.presence == domain::FilePresence::Present
                }
                _ => false,
            };
            if !matches {
                return Err(format!("Watch intake 目标记录已变更: {}", path.display()));
            }
        }
        let Some(row) = row else {
            return Ok(false);
        };
        let reconcile = if nfo {
            store
                .plan_nfo_input_reconcile(path)
                .map_err(|e| e.to_string())?
        } else {
            None
        };
        let context = store
            .scan_write_context(path, row.file.kind)
            .map_err(|e| e.to_string())?;
        self.existing.push(ExistingFile {
            file: row.file,
            reconcile,
            context,
        });
        Ok(true)
    }

    /// Cold source, artwork and NFO reads. This value owns no Store or work lease.
    pub(crate) fn observe(self) -> Result<ObservedScanFiles, String> {
        let mut rows = Vec::with_capacity(self.files.len());
        let mut contexts = Vec::with_capacity(self.files.len());
        let mut watch_proofs = Vec::with_capacity(self.files.len());
        for PlannedFile {
            mut row,
            kind,
            context,
            locale,
            pending_watch,
        } in self.files
        {
            let path = std::path::Path::new(&row.path);
            if pending_watch.is_some() && !path.symlink_metadata().is_ok_and(|meta| meta.is_file())
            {
                return Err(format!(
                    "Watch placement is not a regular file: {}",
                    path.display()
                ));
            }
            let source = library::observe_source(path).map_err(|e| e.to_string())?;
            if pending_watch
                .as_ref()
                .is_some_and(|p| p.destination_version != source.source_version)
            {
                return Err(format!(
                    "Watch placement changed before observation: {}",
                    path.display()
                ));
            }
            row.source_version = source.source_version;
            row.source_digest = source.content_digest;
            row.size_bytes = source.size_bytes.and_then(|size| i64::try_from(size).ok());
            row.created_ns = source.created_ns;
            row.modified_ns = source.modified_ns;
            row.artwork = store::files::DiscoveredArtwork::discover(path);
            if kind != MediaKind::Video {
                row.observations = self.observer.observe(
                    path,
                    kind,
                    &row.units,
                    &locale,
                    &domain::FileVersion {
                        revision: 1,
                        source_version: row.source_version.clone(),
                    },
                    context.config_revision,
                );
            }
            if library::current_source_version(path) != row.source_version {
                return Err(format!(
                    "source changed during scan observation: {}",
                    path.display()
                ));
            }
            rows.push(row);
            contexts.push(context);
            watch_proofs.push(pending_watch);
        }
        let mut existing = Vec::with_capacity(self.existing.len());
        for prepared in self.existing {
            let mut observed = prepared.reconcile.map(NfoInputReconcilePlan::observe);
            if library::current_source_version(&prepared.file.path)
                != prepared.file.version.source_version
            {
                tracing::warn!(path = %prepared.file.path.display(), "scan source changed; defer NFO inputs until source reconciliation");
                observed = None;
            }
            existing.push((prepared.file, prepared.context, observed));
        }
        Ok(ObservedScanFiles {
            rows,
            contexts,
            watch_proofs,
            existing,
        })
    }
}

impl ObservedScanFiles {
    /// Recheck the managed paths after cold observations and before the caller
    /// enters any Store writer. Ordinary scan plans contain no Watch receipts.
    pub(crate) fn verify_watch_placements(&self) -> Result<(), String> {
        for (row, proof) in self.rows.iter().zip(&self.watch_proofs) {
            let Some(proof) = proof else { continue };
            let path = std::path::Path::new(&row.path);
            if !path.symlink_metadata().is_ok_and(|meta| meta.is_file())
                || library::current_source_version(path) != proof.destination_version
            {
                return Err(format!(
                    "Watch placement changed before publication: {}",
                    path.display()
                ));
            }
        }
        Ok(())
    }

    /// DB-only commit. The caller revalidates the scan scope in its publication gate.
    pub(crate) fn record(self, store: &Store) -> Result<Vec<PathBuf>, String> {
        let mut inserted = Vec::new();
        for (file, context, observed) in self.existing {
            let observations = observed.map(NfoInputReconcileObserved::into_observations);
            if store
                .refresh_scanned_file(&file, &context, observations.as_deref())
                .map_err(|e| e.to_string())?
            {
                inserted.push(file.path);
            }
        }
        let now_ms = crate::job_loop::unix_now().saturating_mul(1_000);
        let roots_by_key: HashMap<(String, String), PathBuf> = if self.rows.is_empty() {
            HashMap::new()
        } else {
            store
                .list_library_roots()
                .unwrap_or_default()
                .into_iter()
                .filter(|r| r.enabled)
                .map(|r| ((r.library_id, r.id), r.path))
                .collect()
        };
        let mut published_ids = std::collections::HashSet::with_capacity(self.rows.len());
        for ((batch, contexts), watch_proofs) in self
            .rows
            .chunks(store::MAX_SCAN_BATCH)
            .zip(self.contexts.chunks(store::MAX_SCAN_BATCH))
            .zip(self.watch_proofs.chunks(store::MAX_SCAN_BATCH))
        {
            let outbox_events: Vec<(LedgerId, store::plugin_events::EmitOutboxEventInput)> = batch
                .iter()
                .zip(contexts.iter())
                .filter_map(|(row, ctx)| {
                    let lib_key = ctx.library_id.to_string();
                    let Some(root_path) = roots_by_key.get(&(lib_key, ctx.root_id.clone())) else {
                        tracing::warn!(
                            file_id = %row.file_id,
                            library_id = %ctx.library_id,
                            root_id = %ctx.root_id,
                            "跳过 transfer.completed：发布根缺失或已禁用"
                        );
                        return None;
                    };
                    let Some(rel_path) = crate::plugins::events::strip_single_root_rel(
                        root_path,
                        std::path::Path::new(&row.path),
                    ) else {
                        tracing::warn!(
                            file_id = %row.file_id,
                            library_id = %ctx.library_id,
                            root_id = %ctx.root_id,
                            path = %row.path,
                            "跳过 transfer.completed：文件路径不在发布根内"
                        );
                        return None;
                    };
                    crate::plugins::events::build_transfer_completed_event(
                        row.media_id,
                        ctx.library_id,
                        None,
                        crate::plugins::events::TransferSource {
                            file_id: row.file_id,
                            file_revision: 1,
                            source_version: row.source_version.clone(),
                            root_id: ctx.root_id.clone(),
                        },
                        rel_path,
                        1,
                        row.size_bytes
                            .and_then(|v| u64::try_from(v).ok())
                            .unwrap_or(0),
                        format!("transfer:watch:{}", row.file_id),
                        now_ms,
                    )
                    .map(|ev| (row.file_id, ev))
                })
                .collect();
            let batch_published = if watch_proofs.iter().any(Option::is_some) {
                store.publish_watch_intake_files(
                    batch,
                    contexts,
                    now_ms,
                    &outbox_events,
                    watch_proofs,
                )
            } else {
                store.insert_scanned_files_in_contexts_with_outbox(
                    batch,
                    contexts,
                    now_ms,
                    &outbox_events,
                )
            }
            .map_err(|e| e.to_string())?;
            published_ids.extend(batch_published);
        }
        inserted.extend(
            self.rows
                .into_iter()
                .filter(|row| published_ids.contains(&row.file_id))
                .map(|row| PathBuf::from(row.path)),
        );
        Ok(inserted)
    }
}

fn media_from_release(parsed: &Release) -> Media {
    Media {
        id: MediaId::new(),
        kind: if parsed.season.is_some() {
            MediaKind::Tv
        } else {
            MediaKind::Movie
        },
        title: parsed.title.clone(),
        year: parsed.year,
        original_title: None,
        aliases: Vec::new(),
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    }
}
