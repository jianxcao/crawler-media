//! Dispatch pending probe obligations bounded at 100 entries per round.

use domain::{FileCoverage, FilePresence, FilePublication, MediaKind};

use crate::management::ApiState;

/// Attempt to dispatch up to 100 pending probe obligations.
///
/// Returns the number of dispatched and acknowledged obligations.
pub async fn dispatch_once(state: ApiState) -> Result<usize, String> {
    tokio::task::spawn_blocking(move || dispatch_once_sync(&state))
        .await
        .map_err(|e| e.to_string())?
}

fn dispatch_once_sync(state: &ApiState) -> Result<usize, String> {
    dispatch_obligations(&state.store, &state.probe)
}

const PAGE_LIMIT: usize = 100;
const MAX_PAGES_PER_TICK: usize = 10_000;

pub(crate) fn dispatch_obligations_sync(
    shared: &store::Store,
    probe: &crate::probe_manager::ProbeManager,
) -> Result<usize, String> {
    dispatch_obligations(shared, probe)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AutoDispatchCounts {
    attempted: usize,
    acked: usize,
}

fn dispatch_obligations(
    shared: &store::Store,
    probe: &crate::probe_manager::ProbeManager,
) -> Result<usize, String> {
    let scan_paused = probe.background_is_paused();
    let auto = if probe.fingerprint_dispatch_paused() {
        AutoDispatchCounts::default()
    } else {
        let budget = if scan_paused {
            PAGE_LIMIT
        } else {
            PAGE_LIMIT / 2
        };
        dispatch_auto_fingerprint_obligations(shared, probe, budget)?
    };
    if scan_paused {
        return Ok(auto.acked);
    }
    let scan_budget = PAGE_LIMIT.saturating_sub(auto.attempted);
    if scan_budget == 0 {
        return Ok(auto.acked);
    }
    let mut acked = 0usize;
    let mut after: Option<(i64, domain::LedgerId)> = None;
    for _ in 0..MAX_PAGES_PER_TICK {
        let obligations = shared
            .scan_probe_obligations_after(after, PAGE_LIMIT)
            .map_err(|e| e.to_string())?;
        if obligations.is_empty() {
            break;
        }
        let page_len = obligations.len();
        let next_cursor = obligations
            .last()
            .map(|last| (last.created_at_ms, last.ledger_id));
        for ob in obligations {
            if dispatch_one_obligation(shared, probe, &ob)? {
                acked += 1;
                if acked == scan_budget {
                    return Ok(auto.acked + acked);
                }
            }
        }
        if page_len < PAGE_LIMIT || after == next_cursor {
            break;
        }
        after = next_cursor;
    }
    Ok(auto.acked + acked)
}

fn dispatch_one_obligation(
    shared: &store::Store,
    probe: &crate::probe_manager::ProbeManager,
    ob: &store::ScanProbeObligation,
) -> Result<bool, String> {
    if probe.background_is_paused() {
        return Ok(false);
    }
    // An obligation means "this file still needs a probe". Once presence has recorded the
    // source missing the work cannot succeed, and keeping the row would fill the head of
    // the 100-row dispatch window with files that will never run. Preserve an obligation
    // re-armed by presence after this read.
    let row = match shared
        .file_coverage_by_id(ob.ledger_id)
        .map_err(|error| error.to_string())?
    {
        Some(row)
            if !shared
                .ledger_is_missing(&ob.ledger_id.to_string())
                .map_err(|error| error.to_string())? =>
        {
            row
        }
        _ => {
            return match shared.discard_scan_probe_obligation_if_source_unavailable(ob) {
                Ok(discarded) => Ok(discarded),
                Err(error) => {
                    tracing::warn!(%error, ledger_id = %ob.ledger_id, "清理不可用源文件的探测义务失败");
                    Ok(false)
                }
            };
        }
    };
    let (result, fingerprint) = probe.request_scan_probe(&row, ob);
    acknowledge_probe_request_result(shared, ob, &row, fingerprint, result)
}

fn dispatch_auto_fingerprint_obligations(
    shared: &store::Store,
    probe: &crate::probe_manager::ProbeManager,
    budget: usize,
) -> Result<AutoDispatchCounts, String> {
    let now_ms = probe.auto_fingerprint_now_ms();
    let mut counts = AutoDispatchCounts::default();
    let obligations = shared
        .due_auto_fingerprint_batch(now_ms, budget)
        .map_err(|error| error.to_string())?;
    for obligation in &obligations {
        if probe.fingerprint_dispatch_paused() {
            return Ok(counts);
        }
        counts.attempted += 1;
        let row = shared
            .file_coverage_by_id(obligation.ledger_id)
            .map_err(|error| error.to_string())?;
        let result = match row {
            Some(row) => {
                dispatch_auto_fingerprint_obligation_inner(shared, probe, &row, obligation, true)
            }
            None => shared.settle_auto_fingerprint_obligation(obligation, None),
        };
        match result {
            Ok(true) => counts.acked += 1,
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(%error, file_id=%obligation.ledger_id, "派发自动声纹待办失败，保留待办")
            }
        }
    }
    Ok(counts)
}

pub(crate) fn dispatch_auto_fingerprint_obligation(
    shared: &store::Store,
    probe: &crate::probe_manager::ProbeManager,
    row: &FileCoverage,
    obligation: &store::AutoFingerprintObligation,
) -> Result<bool, store::StoreError> {
    dispatch_auto_fingerprint_obligation_inner(shared, probe, row, obligation, false)
}

fn dispatch_auto_fingerprint_obligation_inner(
    shared: &store::Store,
    probe: &crate::probe_manager::ProbeManager,
    row: &FileCoverage,
    obligation: &store::AutoFingerprintObligation,
    advance_deferred: bool,
) -> Result<bool, store::StoreError> {
    use crate::probe_manager::AutoFingerprintAdmission;
    if !obligation.matches(row) || shared.ledger_is_missing(&obligation.ledger_id.to_string())? {
        return shared.settle_auto_fingerprint_obligation(obligation, None);
    }
    // A disabled/removed Library must retire even an unreachable source.
    let id = row.file.library_id.to_string();
    if !shared.library_accepts_work(&id)?
        || shared
            .get_library(&id)?
            .is_none_or(|lib| !lib.detect_intros || !lib.enable_fingerprint)
    {
        return shared.settle_auto_fingerprint_obligation(obligation, None);
    }
    match probe.admit_auto_fingerprint(row, Some(obligation))? {
        AutoFingerprintAdmission::Queued
        | AutoFingerprintAdmission::Covered
        | AutoFingerprintAdmission::Ineligible => {
            shared.settle_auto_fingerprint_obligation(obligation, None)
        }
        AutoFingerprintAdmission::SourceUnavailable => {
            shared.settle_auto_fingerprint_obligation(
                obligation,
                Some(probe.auto_fingerprint_now_ms().saturating_add(5_000)),
            )?;
            Ok(false)
        }
        AutoFingerprintAdmission::Deferred => {
            if advance_deferred {
                shared.settle_auto_fingerprint_obligation(
                    obligation,
                    Some(probe.auto_fingerprint_now_ms().saturating_add(5_000)),
                )?;
            }
            Ok(false)
        }
    }
}

fn acknowledge_probe_request_result(
    store: &store::Store,
    ob: &store::ScanProbeObligation,
    row: &FileCoverage,
    fingerprint: store::ScanProbeFingerprint,
    result: Result<crate::probe_manager::policy::ProbeRequestResult, store::StoreError>,
) -> Result<bool, String> {
    use crate::probe_manager::policy::ProbeRequestResult;
    match result {
        Ok(ProbeRequestResult::Queued { job_id }) => store
            .ack_scan_probe_obligation_for_work(ob, Some(&job_id), fingerprint)
            .map_err(|error| error.to_string()),
        Ok(ProbeRequestResult::AlreadyRunning) => {
            match store.ack_scan_probe_obligation_for_work(ob, None, fingerprint) {
                Ok(true) => Ok(true),
                Ok(false) => acknowledge_completed_scan_probe(store, ob, row)
                    .map_err(|error| error.to_string()),
                Err(error) => Err(error.to_string()),
            }
        }
        Ok(
            ProbeRequestResult::Complete
            | ProbeRequestResult::Exhausted
            | ProbeRequestResult::Disabled,
        ) => store
            .ack_scan_probe_obligation_if_current(ob)
            .map_err(|error| error.to_string()),
        Ok(ProbeRequestResult::Cancelled) => {
            match store.discard_scan_probe_obligation_if_source_unavailable(ob) {
                Ok(discarded) => Ok(discarded),
                Err(error) => {
                    tracing::warn!(%error, ledger_id = %ob.ledger_id, "清理已取消探测义务失败");
                    Ok(false)
                }
            }
        }
        Ok(ProbeRequestResult::Waiting { .. }) => Ok(false),
        Err(error) => {
            tracing::error!(%error, ledger_id = %row.file.file_id, "扫描探测义务派发失败，保留义务等待重试");
            Ok(false)
        }
    }
}

fn same_scan_source(expected: &FileCoverage, actual: &FileCoverage) -> bool {
    let left = &expected.file;
    let right = &actual.file;
    right.presence == FilePresence::Present
        && right.publication == FilePublication::Published
        && left.file_id == right.file_id
        && left.version == right.version
        && left.kind == right.kind
        && left.media_id == right.media_id
        && left.library_id == right.library_id
        && left.root_id == right.root_id
        && left.path == right.path
        && expected.path_key == actual.path_key
        && expected.units == actual.units
}

fn acknowledge_completed_scan_probe(
    store: &store::Store,
    ob: &store::ScanProbeObligation,
    assessed: &FileCoverage,
) -> Result<bool, store::StoreError> {
    // A scan of a TV file can also owe fingerprint work. Keep its existing
    // active-job and dispatcher paths; stream metadata alone cannot clear it.
    if assessed.file.kind == MediaKind::Tv {
        return Ok(false);
    }
    let observed = crate::fingerprint_job::current_source_version(&assessed.file.path);
    if observed == library::MISSING_SOURCE_VERSION
        || observed != assessed.file.version.source_version
    {
        return Ok(false);
    }

    // AlreadyRunning is not durable evidence once the unit has ended. Accept
    // the finished non-TV probe only if this source and owner still match,
    // its stream information is live, and this exact receipt was not re-armed.
    store.library_write(|db| {
        let live = db.file_coverage_by_id(ob.ledger_id)?;
        if !live.is_some_and(|live| same_scan_source(assessed, &live)) {
            return Ok(false);
        }
        let Some(media) = db.get_media(assessed.file.media_id)? else {
            return Ok(false);
        };
        if media.kind != assessed.file.kind {
            return Ok(false);
        }
        let cached = db.get_media_info_cache_version(&ob.ledger_id.to_string())?;
        if !cached.is_some_and(|cached| {
            cached.source_version == observed
                && cached
                    .format_duration_ms
                    .is_some_and(|duration| duration > 0)
        }) {
            return Ok(false);
        }
        db.ack_scan_probe_obligation_if_current(ob)
    })
}

/// Start background dispatcher task checking obligations every 5 seconds.
pub fn start_dispatcher(state: ApiState) {
    crate::http::library_config::resume_auto_fingerprint_backfills(state.clone());
    let shared = std::sync::Arc::downgrade(&state.store);
    let probe = std::sync::Arc::downgrade(&state.probe);
    let instance = std::sync::Arc::downgrade(&state.instance_writable);
    let wake = state.probe.obligation_wake();
    tokio::spawn(async move {
        while let Some(writable) = instance.upgrade() {
            let (Some(shared), Some(probe)) = (shared.upgrade(), probe.upgrade()) else {
                break;
            };
            if writable.load(std::sync::atomic::Ordering::SeqCst)
                && (!probe.background_is_paused() || !probe.fingerprint_dispatch_paused())
            {
                let result =
                    tokio::task::spawn_blocking(move || dispatch_obligations(&shared, &probe))
                        .await;
                match result {
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => tracing::error!(%error,"Probe obligation dispatcher failed"),
                    Err(error) => {
                        tracing::error!(%error,"Probe obligation dispatcher worker failed")
                    }
                }
            }
            // The sleep retains Weak handles only; dropping an ApiState can stop
            // its drivers and release its per-instance blocking budgets.
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {}
                _ = wake.notified() => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe_manager::policy::{ProbeRequestOrigin, ProbeRequestResult};
    use domain::{Confidence, LedgerId, Media, MediaId, MediaKind, QualitySource, UnitKey};
    use downloader::MemoryDownloader;
    use indexer::{FetchRequest, Fetcher, IndexerError, RegistrySnapshot};
    use std::sync::Arc;
    use store::ScannedLedger;

    struct NoFetch;
    impl Fetcher for NoFetch {
        fn fetch(&self, _: &FetchRequest) -> Result<String, IndexerError> {
            Err(IndexerError::Fetch("offline".into()))
        }
    }

    fn insert_pin_file(
        store: &crate::Store,
        media_id: MediaId,
        path: &std::path::Path,
        now_ms: i64,
    ) -> LedgerId {
        std::fs::write(path, b"bytes").unwrap();
        let file_id = LedgerId::new();
        let version = crate::fingerprint_job::current_source_version(path);
        store
            .insert_scanned_files(
                &[ScannedLedger {
                    file_id,
                    media_id,
                    path: path.display().to_string(),
                    units: vec![UnitKey::WHOLE],
                    resolution: None,
                    codec: None,
                    hdr: None,
                    quality_source: QualitySource::Release,
                    confidence: Confidence::High,
                    filter_score: None,
                    source_version: version,
                    source_digest: None,
                    size_bytes: None,
                    created_ns: None,
                    modified_ns: None,
                    artwork: Default::default(),
                    observations: Vec::new(),
                }],
                now_ms,
            )
            .unwrap();
        file_id
    }

    struct CompletedScanProbe {
        _directory: tempfile::TempDir,
        state: ApiState,
        obligation: store::ScanProbeObligation,
        row: FileCoverage,
    }

    fn finish_before_scan_ack(kind: MediaKind) -> CompletedScanProbe {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::Store::open(dir.path().join("data")).unwrap();
        let root = dir.path().join("movies");
        std::fs::create_dir_all(&root).unwrap();
        store
            .create_library(
                kind,
                "Library",
                &[root.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        let media = Media {
            id: MediaId::new(),
            kind,
            title: "Probe acknowledgement".into(),
            year: None,
            original_title: None,
            aliases: Vec::new(),
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        };
        store.insert_media(&media).unwrap();
        let path = root.join("movie.mkv");
        let file_id = insert_pin_file(&store, media.id, &path, 1);
        let ledger_id = file_id.to_string();
        let state = ApiState::new(
            store,
            "secret".into(),
            RegistrySnapshot::builtin().unwrap(),
            Arc::new(NoFetch),
            Arc::new(MemoryDownloader::new(dir.path().join("stage"))),
        )
        .unwrap();
        let store = state.store();
        let obligation = store.scan_probe_obligations(10).unwrap().remove(0);
        let row = store.file_coverage_by_id(file_id).unwrap().unwrap();
        assert!(
            store
                .create_probe_job(
                    "probe-in-flight",
                    "media_probe",
                    &media.id.to_string(),
                    None,
                    &format!("ledger:{ledger_id}"),
                    &[store::ProbeJobUnitSpec {
                        ledger_id: &ledger_id,
                        kind: kind.as_str(),
                        force_fingerprint: false,
                        reuse_fingerprint_cache: true,
                        overwrite_markers: false,
                        reuse_media_info_cache: true,
                    }],
                )
                .unwrap()
        );
        assert!(
            store
                .start_probe_unit(
                    "probe-in-flight",
                    &ledger_id,
                    store::ProbeDispatchStage::Metadata
                )
                .unwrap()
        );
        let observed = state
            .probe
            .request_probe(&row, ProbeRequestOrigin::Detail)
            .unwrap();
        assert_eq!(observed, ProbeRequestResult::AlreadyRunning);

        // Insert the completion precisely between the dispatch decision and its ACK.
        let version = crate::fingerprint_job::current_source_version(&path);
        store
            .put_file_meta_versioned(
                &ledger_id,
                &library::Tracks {
                    video: Some(library::VideoTrack::default()),
                    ..Default::default()
                },
                Some(&version),
                Some(24_000),
            )
            .unwrap();
        assert!(
            store
                .finish_probe_unit("probe-in-flight", &ledger_id, true, None)
                .unwrap()
                .1
        );
        CompletedScanProbe {
            _directory: dir,
            state,
            obligation,
            row,
        }
    }

    #[test]
    fn scan_obligation_accepts_valid_probe_that_finishes_before_acknowledgement() {
        let f = finish_before_scan_ack(MediaKind::Movie);
        let store = f.state.store();
        let ledger_id = f.row.file.file_id.to_string();
        assert!(
            acknowledge_probe_request_result(
                &store,
                &f.obligation,
                &f.row,
                store::ScanProbeFingerprint::NotRequired,
                Ok(ProbeRequestResult::AlreadyRunning),
            )
            .unwrap(),
            "the current source already has a completed probe; no later scan tick is required"
        );
        assert!(store.scan_probe_obligations(10).unwrap().is_empty());

        // A fresh receipt must survive a late ACK from a previous scan.
        store
            .arm_scan_probe_obligation(&ledger_id, 2, "previous scan")
            .unwrap();
        let stale = store.scan_probe_obligations(10).unwrap().remove(0);
        store
            .arm_scan_probe_obligation(&ledger_id, 3, "current scan")
            .unwrap();
        let current = store.scan_probe_obligations(10).unwrap().remove(0);
        assert!(
            !acknowledge_probe_request_result(
                &store,
                &stale,
                &f.row,
                store::ScanProbeFingerprint::NotRequired,
                Ok(ProbeRequestResult::AlreadyRunning),
            )
            .unwrap()
        );
        assert_eq!(
            store.scan_probe_obligations(10).unwrap().as_slice(),
            std::slice::from_ref(&current),
        );

        // Even when the ledger has not yet seen a replacement on disk, its
        // new source is not proved by the old media-info cache.
        std::fs::write(&f.row.file.path, b"larger replacement fixture").unwrap();
        assert!(
            !acknowledge_probe_request_result(
                &store,
                &current,
                &f.row,
                store::ScanProbeFingerprint::NotRequired,
                Ok(ProbeRequestResult::AlreadyRunning),
            )
            .unwrap()
        );
        assert_eq!(store.scan_probe_obligations(10).unwrap(), [current]);
    }

    #[test]
    fn late_tv_probe_does_not_clear_its_scan_obligation_from_metadata_alone() {
        let f = finish_before_scan_ack(MediaKind::Tv);
        let store = f.state.store();
        assert!(
            !acknowledge_probe_request_result(
                &store,
                &f.obligation,
                &f.row,
                store::ScanProbeFingerprint::NotRequired,
                Ok(ProbeRequestResult::AlreadyRunning),
            )
            .unwrap()
        );
        assert_eq!(store.scan_probe_obligations(10).unwrap(), [f.obligation]);
    }

    #[test]
    fn cancelled_and_disabled_obligations_do_not_pin() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::Store::open(dir.path().join("data")).unwrap();
        let root = dir.path().join("movies");
        std::fs::create_dir_all(&root).unwrap();
        store
            .create_library(
                MediaKind::Movie,
                "Movies",
                &[root.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        let media = Media {
            id: MediaId::new(),
            kind: MediaKind::Movie,
            title: "Pin Test".into(),
            year: None,
            original_title: None,
            aliases: Vec::new(),
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        };
        store.insert_media(&media).unwrap();
        let file_id = insert_pin_file(&store, media.id, &root.join("pin.mkv"), 1);
        let state = ApiState::new(
            store,
            "secret".into(),
            RegistrySnapshot::builtin().unwrap(),
            Arc::new(NoFetch),
            Arc::new(MemoryDownloader::new(dir.path().join("stage"))),
        )
        .unwrap();
        let store = state.store();
        let ob = store.scan_probe_obligations(10).unwrap().remove(0);
        let row = store.file_coverage_by_id(file_id).unwrap().unwrap();
        let disabled_acked = acknowledge_probe_request_result(
            &store,
            &ob,
            &row,
            store::ScanProbeFingerprint::NotRequired,
            Ok(crate::probe_manager::policy::ProbeRequestResult::Disabled),
        )
        .unwrap();
        assert!(disabled_acked, "Disabled obligation must be acked");
        assert!(store.scan_probe_obligations(10).unwrap().is_empty());

        let file_id2 = insert_pin_file(&store, media.id, &root.join("pin2.mkv"), 2);
        rusqlite::Connection::open(dir.path().join("data/library.db"))
            .unwrap()
            .execute(
                "UPDATE library_files SET missing_at = 200 WHERE file_id = ?1",
                [file_id2.to_string()],
            )
            .unwrap();
        let ob2 = store.scan_probe_obligations(10).unwrap().remove(0);
        let row2 = store.file_coverage_by_id(file_id2).unwrap().unwrap();
        let cancelled_acked = acknowledge_probe_request_result(
            &store,
            &ob2,
            &row2,
            store::ScanProbeFingerprint::NotRequired,
            Ok(crate::probe_manager::policy::ProbeRequestResult::Cancelled),
        )
        .unwrap();
        assert!(cancelled_acked, "Cancelled with missing_at must discard");
        assert!(store.scan_probe_obligations(10).unwrap().is_empty());
    }
}
