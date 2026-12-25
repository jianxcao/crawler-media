use std::path::PathBuf;

use domain::{Media, MediaId, MediaKind};
use library::{WatchIntakeCandidate, WatchJob, WatchKind, plan_watch_intake_candidates};

use crate::management::ApiState;
use crate::scrape_store::ScrapeStoreExt;

mod destination;
mod proven_file;
#[path = "watch_intake/receipt.rs"]
mod receipt;
use receipt::{IntakeRoute, PlannedIntakeCandidate, verify_intake_destinations};
struct IntakeSnapshot {
    intake: PathBuf,
    movie_library: store::Library,
    movie_rev: i64,
    tv_library: Option<store::Library>,
    tv_rev: Option<i64>,
    nfo: bool,
}

fn load_intake_snapshot(store: &crate::Store) -> Result<Option<IntakeSnapshot>, String> {
    let Some(path) = store.watch_intake().map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    if path.is_empty() {
        return Ok(None);
    }
    let movie_library = store
        .default_library(MediaKind::Movie)
        .map_err(|e| e.to_string())?
        .ok_or("Movie Library 不存在")?;
    let movie_rev = store
        .library_config_revision(&movie_library.id)
        .map_err(|e| e.to_string())?;
    let tv_library = store
        .default_library(MediaKind::Tv)
        .map_err(|e| e.to_string())?;
    let tv_rev = tv_library
        .as_ref()
        .map(|lib| store.library_config_revision(&lib.id))
        .transpose()
        .map_err(|e| e.to_string())?;
    let nfo = store
        .get_scrape_config()
        .map_err(|e| e.to_string())?
        .effective
        .mirror_nfo;
    Ok(Some(IntakeSnapshot {
        intake: PathBuf::from(path),
        movie_library,
        movie_rev,
        tv_library,
        tv_rev,
        nfo,
    }))
}

struct PreparedIntake {
    movie_library: store::Library,
    movie_rev: i64,
    tv_library: Option<store::Library>,
    tv_rev: Option<i64>,
    job: WatchJob,
    probe: Media,
    candidates: Vec<PlannedIntakeCandidate>,
}

pub fn run(state: &ApiState) -> Result<(), String> {
    if let Some(prepared) = prepare_intake(state)? {
        run_prepared_intake(state, prepared)?;
    }
    Ok(())
}

fn prepare_intake(state: &ApiState) -> Result<Option<PreparedIntake>, String> {
    let has_hook = std::cell::OnceCell::new();
    prepare_intake_with_planner(state, |request| {
        if *has_hook
            .get_or_init(|| crate::plugins::transfer_rename::has_transfer_rename_subscribers(state))
        {
            (
                crate::plugins::transfer_rename::run_transfer_rename(state, request),
                false,
            )
        } else {
            (
                request.library_root.join(&request.proposed_relative_path),
                true,
            )
        }
    })
}

#[cfg(test)]
fn prepare_intake_with_rename(
    state: &ApiState,
    mut rename: impl FnMut(&crate::plugins::transfer_rename::TransferRenameRequest) -> PathBuf,
) -> Result<Option<PreparedIntake>, String> {
    prepare_intake_with_planner(state, |request| (rename(request), false))
}

fn prepare_intake_with_planner(
    state: &ApiState,
    rename: impl FnMut(&crate::plugins::transfer_rename::TransferRenameRequest) -> (PathBuf, bool),
) -> Result<Option<PreparedIntake>, String> {
    let Some(IntakeSnapshot {
        intake,
        movie_library,
        movie_rev,
        tv_library,
        tv_rev,
        nfo,
    }) = load_intake_snapshot(state.store.as_ref())?
    else {
        return Ok(None);
    };
    if !intake.is_dir() {
        return Ok(None);
    }
    let library_root = movie_library
        .root_paths
        .first()
        .cloned()
        .ok_or("Movie Library 没有根目录")?;
    let tv_library_root = tv_library
        .as_ref()
        .and_then(|library| library.root_paths.first().cloned());
    let probe = Media {
        id: MediaId::new(),
        kind: MediaKind::Movie,
        title: "intake".into(),
        year: None,
        original_title: None,
        aliases: Vec::new(),
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    };
    let job = WatchJob {
        kind: WatchKind::Intake,
        path: intake,
        library_root,
        tv_library_root,
        scrape: nfo,
    };
    let candidates = preplan_intake_renames(
        state.store.as_ref(),
        &job,
        &probe,
        &movie_library.id,
        tv_library.as_ref(),
        rename,
    )?;
    Ok(Some(PreparedIntake {
        movie_library,
        movie_rev,
        tv_library,
        tv_rev,
        job,
        probe,
        candidates,
    }))
}

fn run_prepared_intake(state: &ApiState, prepared: PreparedIntake) -> Result<(), String> {
    let PreparedIntake {
        movie_library,
        movie_rev,
        tv_library,
        tv_rev,
        job,
        probe,
        candidates,
    } = prepared;
    let movie_lease = state.acquire_library_work(&movie_library.id)?;
    let tv_lease = tv_library
        .as_ref()
        .map(|library| state.acquire_library_work(&library.id))
        .transpose()?;
    let mut verified = {
        let store = state.store.as_ref();
        check_intake_libraries(&store, &movie_lease, tv_lease.as_ref())?;
        let tv_id = tv_library.as_ref().map(|l| l.id.as_str());
        verify_leased_intake_state(&store, &movie_library.id, movie_rev, tv_id, tv_rev)?;
        verify_intake_destinations(
            &store,
            &movie_library.id,
            tv_id,
            candidates,
            movie_lease.control(),
            tv_lease.as_ref().map(|lease| lease.control()),
        )?
    };
    let mut outcome = WatchIntakeCandidate::run_approved(
        &job,
        &probe,
        movie_lease.control(),
        tv_lease.as_ref().map(|lease| lease.control()),
        std::mem::take(&mut verified.placements),
        |dest| verified.check_placement(state.store.as_ref(), dest),
        |dest| verified.start_placement(state.store.as_ref(), dest),
    )
    .map_err(|e| e.to_string())?;
    outcome.errors.append(&mut verified.errors);
    let pinned = verified.bind_placements(outcome.transferred, outcome.placement_versions)?;
    let transferred: Vec<_> = pinned.iter().map(|(file, _)| file.clone()).collect();
    {
        let store = state.store.as_ref();
        check_intake_libraries(&store, &movie_lease, tv_lease.as_ref())?;
        for parked in outcome.unidentified {
            store
                .insert_unidentified(parked.path.display().to_string(), parked.confidence)
                .map_err(|e| e.to_string())?;
        }
    }
    let plan = {
        let store = state.store.as_ref();
        check_intake_libraries(&store, &movie_lease, tv_lease.as_ref())?;
        crate::watch_ledger::plan_paths_with_intake_pins(
            &store,
            pinned.into_iter().map(|(file, pin)| (file, Some(pin))),
        )?
    };
    let observed = plan.observe()?;
    let inserted = {
        let store = state.store.as_ref();
        check_intake_libraries(&store, &movie_lease, tv_lease.as_ref())?;
        observed.verify_watch_placements()?;
        observed.record(&store)?
    };
    if !inserted.is_empty() {
        crate::plugins::events::wake(state);
    }

    finish_intake_metadata(
        state,
        &transferred,
        inserted,
        &movie_lease,
        tv_lease.as_ref(),
        job.scrape,
    )?;
    if !outcome.errors.is_empty() {
        let err_msgs: Vec<String> = outcome
            .errors
            .iter()
            .map(|e| format!("{}: {}", e.path.display(), e.error))
            .collect();
        return Err(format!(
            "watch intake completed with {} error(s): {}",
            outcome.errors.len(),
            err_msgs.join("; ")
        ));
    }
    Ok(())
}

fn preplan_intake_renames(
    store: &crate::Store,
    job: &WatchJob,
    probe: &Media,
    movie_library_id: &str,
    tv_library: Option<&store::Library>,
    mut rename: impl FnMut(&crate::plugins::transfer_rename::TransferRenameRequest) -> (PathBuf, bool),
) -> Result<Vec<PlannedIntakeCandidate>, String> {
    let intake_root = job.path.canonicalize().map_err(|e| e.to_string())?;
    let candidates = plan_watch_intake_candidates(job, probe).map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(candidates.len());
    for cand in candidates {
        let (target_library, media_kind) = if cand.is_tv {
            (tv_library.map(|lib| lib.id.as_str()), MediaKind::Tv)
        } else {
            (Some(movie_library_id), MediaKind::Movie)
        };
        let Some(library_id) = target_library
            .filter(|_| cand.is_identified())
            .and_then(|id| id.parse::<domain::LibraryId>().ok())
        else {
            out.push(PlannedIntakeCandidate {
                source: cand,
                route: IntakeRoute::Unrouted,
            });
            continue;
        };
        let file_id = IntakeRoute::receipt_id(&intake_root, &cand, library_id);
        if store
            .get_file_version(file_id)
            .map_err(|error| error.to_string())?
            .is_some()
        {
            out.push(PlannedIntakeCandidate {
                source: cand,
                route: IntakeRoute::Existing(file_id),
            });
            continue;
        }
        let (destination, plain_default) =
            rename(&crate::plugins::transfer_rename::TransferRenameRequest {
                workflow_id: format!("watch:{}", library_id),
                library_id,
                library_root: cand.target_root.clone(),
                media_id: MediaId::new(),
                media_kind,
                subscribe_id: None,
                source_path: cand.source_path.clone(),
                proposed_relative_path: cand.proposed_relative_path.clone(),
            });
        out.push(PlannedIntakeCandidate {
            source: cand,
            route: IntakeRoute::Place {
                file_id,
                destination,
                plain_default,
            },
        });
    }
    Ok(out)
}

fn resolve_existing_ancestor_path(path: &std::path::Path) -> PathBuf {
    for anc in path.ancestors() {
        if anc.as_os_str().is_empty() {
            break;
        }
        if let Ok(canon) = std::fs::canonicalize(anc) {
            return match path.strip_prefix(anc) {
                Ok(rem) if !rem.as_os_str().is_empty() => canon.join(rem),
                _ => canon,
            };
        }
    }
    path.to_path_buf()
}

fn verify_leased_intake_state(
    store: &crate::Store,
    movie_id: &str,
    movie_rev: i64,
    tv_id: Option<&str>,
    tv_rev: Option<i64>,
) -> Result<(), String> {
    let cur_movie = store
        .default_library(MediaKind::Movie)
        .map_err(|e| e.to_string())?;
    if cur_movie.as_ref().map(|l| l.id.as_str()) != Some(movie_id)
        || store
            .library_config_revision(movie_id)
            .map_err(|e| e.to_string())?
            != movie_rev
    {
        return Err("Watch intake 默认 Movie Library 配置已变更".into());
    }
    let cur_tv = store
        .default_library(MediaKind::Tv)
        .map_err(|e| e.to_string())?;
    if cur_tv.as_ref().map(|l| l.id.as_str()) != tv_id {
        return Err("Watch intake 默认 TV Library 配置已变更".into());
    }
    if let (Some(tid), Some(expected_rev)) = (tv_id, tv_rev)
        && store
            .library_config_revision(tid)
            .map_err(|e| e.to_string())?
            != expected_rev
    {
        return Err("Watch intake 目标 TV Library 配置已变更".into());
    }
    Ok(())
}

fn intake_destination_is_owned(
    store: &crate::Store,
    expected_owner: &str,
    kind: MediaKind,
    dest: &std::path::Path,
) -> Result<bool, String> {
    let resolved = resolve_existing_ancestor_path(dest);
    let owner = store
        .library_root_owning_key(&resolved, kind)
        .map_err(|e| e.to_string())?;
    Ok(owner.as_ref().map(|(lib_id, _)| lib_id.as_str()) == Some(expected_owner))
}

fn finish_intake_metadata(
    state: &ApiState,
    transferred: &[library::TransferredFile],
    inserted: Vec<PathBuf>,
    movie_lease: &crate::library_lifecycle::LibraryWorkLease,
    tv_lease: Option<&crate::library_lifecycle::LibraryWorkLease>,
    nfo: bool,
) -> Result<(), String> {
    // 为没有 TMDB ID 的影视条目自动匹配 TMDB 元数据与海报；已有 TMDB ID 的新文件立即补齐分集元数据/NFO/剧照。
    let (unresolved_media, identified_media) = {
        let store = state.store.as_ref();
        let mut unresolved = std::collections::HashMap::new();
        let mut identified: std::collections::HashMap<
            domain::MediaId,
            (domain::Media, Vec<PathBuf>),
        > = std::collections::HashMap::new();
        for dest in transferred {
            if let Ok(Some(row)) = store.file_coverage_by_path(&dest.path.display().to_string())
                && let Ok(Some(m)) = store.get_media(row.file.media_id)
                && m.kind != domain::MediaKind::Video
            {
                if m.tmdb_id.is_none() {
                    unresolved.entry(m.id).or_insert((m, dest.path.clone()));
                } else {
                    identified
                        .entry(m.id)
                        .or_insert_with(|| (m, Vec::new()))
                        .1
                        .push(dest.path.clone());
                }
            }
        }
        (unresolved, identified)
    };
    for (_, (media, dest)) in unresolved_media {
        check_intake_libraries(&state.store.as_ref(), movie_lease, tv_lease)?;
        let resolved = crate::auto_resolve::resolve_scanned_media(state, &media, &dest);
        let active_media = if let Some(canonical) = resolved {
            crate::auto_resolve::rebind_scan_rows(state, media.id, canonical.id, &inserted)?;
            canonical
        } else {
            media
        };
        if nfo && active_media.tmdb_id.is_some() {
            let _ = crate::poster_fetch::attach_poster(state, &active_media, &dest);
            let _ = crate::poster_fetch::attach_backdrop(state, &active_media, &dest);
            crate::auto_resolve::write_resolved_nfo(state, &active_media, &dest);
        }
    }
    if nfo {
        for (_, (media, paths)) in identified_media {
            check_intake_libraries(&state.store.as_ref(), movie_lease, tv_lease)?;
            crate::catalog_refresh::refresh_intake_media(state, &media, &paths);
        }
    }

    crate::http::library::enqueue_probes_for_paths(state, inserted);

    // 自动补封面：目标媒体库目录下缺 poster.jpg 的文件从 TMDB 拉海报 + 背板
    let targets: Vec<(domain::MediaId, PathBuf)> = {
        let store = state.store.as_ref();
        transferred
            .iter()
            .filter_map(|t| {
                let row = store
                    .file_coverage_by_path(&t.path.display().to_string())
                    .ok()
                    .flatten()?;
                Some((row.file.media_id, t.path.clone()))
            })
            .collect()
    };
    let mut attempted_no_tmdb_dirs = std::collections::HashSet::new();
    for (media_id, row_path) in targets {
        let Some(parent) = row_path.parent() else {
            continue;
        };
        if parent.join("poster.jpg").is_file() {
            continue;
        }
        check_intake_libraries(&state.store.as_ref(), movie_lease, tv_lease)?;
        let Some(real) = state.store.as_ref().get_media(media_id).ok().flatten() else {
            continue;
        };
        if real.tmdb_id.is_none()
            && !attempted_no_tmdb_dirs.insert((media_id, parent.to_path_buf()))
        {
            continue;
        }
        let _ = crate::poster_fetch::attach_poster(state, &real, &row_path);
        if real.tmdb_id.is_some() {
            let _ = crate::poster_fetch::attach_backdrop(state, &real, &row_path);
        }
    }
    Ok(())
}

fn check_intake_libraries(
    store: &crate::Store,
    movie: &crate::library_lifecycle::LibraryWorkLease,
    tv: Option<&crate::library_lifecycle::LibraryWorkLease>,
) -> Result<(), String> {
    for lease in std::iter::once(movie).chain(tv) {
        lease.control().check().map_err(|e| e.to_string())?;
        if !store
            .library_accepts_work(lease.library_id())
            .map_err(|e| e.to_string())?
        {
            return Err("Watch intake 的目标 Library 正在删除或已不存在".into());
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "watch_intake/preplanned_tests.rs"]
mod preplanned_tests;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use downloader::MemoryDownloader;
    use indexer::{FetchRequest, Fetcher, IndexerError, RegistrySnapshot};

    use super::*;

    pub(super) struct EmptyFetcher;

    impl Fetcher for EmptyFetcher {
        fn fetch(&self, _request: &FetchRequest) -> Result<String, IndexerError> {
            Err(IndexerError::Fetch("unexpected request".into()))
        }
    }

    #[test]
    fn transferred_media_is_queued_for_probe_without_waiting_for_detail_view() {
        let tmp = tempfile::tempdir().unwrap();
        let intake = tmp.path().join("intake");
        std::fs::create_dir_all(&intake).unwrap();
        std::fs::write(intake.join("The.Matrix.1999.2160p.BluRay.mkv"), b"media").unwrap();
        let store = crate::Store::open(tmp.path().join("data")).unwrap();
        store.set_watch_intake(intake.to_str().unwrap()).unwrap();
        let state = ApiState::new(
            store,
            "test-token".into(),
            RegistrySnapshot::builtin().unwrap(),
            Arc::new(EmptyFetcher),
            Arc::new(MemoryDownloader::new(tmp.path().join("stage"))),
        )
        .unwrap();

        run(&state).unwrap();

        let rows = state.store.as_ref().list_file_coverage().unwrap();
        assert_eq!(rows.len(), 1);
        assert!(
            state.probe.is_queued(&rows[0].file.file_id.to_string()),
            "new files should start media probing during intake"
        );
    }

    #[test]
    fn newly_added_tv_episode_queues_metadata_without_voiceprint_when_voiceprint_is_off() {
        let tmp = tempfile::tempdir().unwrap();
        let store = crate::Store::open(tmp.path().join("data")).unwrap();
        let state = ApiState::new(
            store,
            "test-token".into(),
            RegistrySnapshot::builtin().unwrap(),
            Arc::new(EmptyFetcher),
            Arc::new(MemoryDownloader::new(tmp.path().join("stage"))),
        )
        .unwrap();
        let tv_library = state
            .store
            .as_ref()
            .default_library(MediaKind::Tv)
            .unwrap()
            .unwrap();
        assert!(!tv_library.detect_intros);
        assert!(!tv_library.enable_fingerprint);
        let root = tv_library.root_paths.first().unwrap();
        let episode_path = root.join("Pantheon").join("Pantheon.S01E01.mkv");
        std::fs::create_dir_all(episode_path.parent().unwrap()).unwrap();
        std::fs::write(&episode_path, b"media fixture").unwrap();

        let media = Media {
            id: MediaId::new(),
            kind: MediaKind::Tv,
            title: "万神殿".into(),
            year: Some(2022),
            original_title: Some("Pantheon".into()),
            aliases: Vec::new(),
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        };
        let media = state.store.as_ref().ensure_media(media).unwrap();
        let fixture = store::test_support::FixtureFile {
            media_id: media.id,
            path: episode_path.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        };
        store::test_support::publish_fixture_file(&state.store.as_ref(), &fixture).unwrap();

        assert_eq!(
            crate::http::library::enqueue_probes_for_paths(
                &state,
                [std::path::PathBuf::from(&fixture.path)]
            ),
            1
        );
        let queued = state.probe.take_queued_for_test().unwrap();
        assert_eq!(queued.kind, MediaKind::Tv);
        assert!(
            !queued.force_fingerprint,
            "metadata ingestion should not override the library voiceprint toggle"
        );
    }

    #[test]
    fn newly_added_tv_episode_runs_voiceprint_when_chapter_detection_is_off() {
        let tmp = tempfile::tempdir().unwrap();
        let store = crate::Store::open(tmp.path().join("data")).unwrap();
        let state = ApiState::new(
            store,
            "test-token".into(),
            RegistrySnapshot::builtin().unwrap(),
            Arc::new(EmptyFetcher),
            Arc::new(MemoryDownloader::new(tmp.path().join("stage"))),
        )
        .unwrap();
        let tv_library = state
            .store
            .as_ref()
            .default_library(MediaKind::Tv)
            .unwrap()
            .unwrap();
        state
            .store
            .as_ref()
            .set_library_intro_settings(&tv_library.id, true, true)
            .unwrap();
        let episode_path = tv_library.root_paths[0]
            .join("Pantheon")
            .join("Pantheon.S01E01.mkv");
        std::fs::create_dir_all(episode_path.parent().unwrap()).unwrap();
        std::fs::write(&episode_path, b"media fixture").unwrap();

        let media = state
            .store
            .as_ref()
            .ensure_media(Media {
                id: MediaId::new(),
                kind: MediaKind::Tv,
                title: "万神殿".into(),
                year: Some(2022),
                original_title: Some("Pantheon".into()),
                aliases: Vec::new(),
                tmdb_id: None,
                douban_id: None,
                tvdb_id: None,
                bangumi_id: None,
                anilist_id: None,
            })
            .unwrap();
        let fixture = store::test_support::FixtureFile {
            media_id: media.id,
            path: episode_path.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        };
        store::test_support::publish_fixture_file(&state.store.as_ref(), &fixture).unwrap();

        assert_eq!(
            crate::http::library::enqueue_probes_for_paths(
                &state,
                [std::path::PathBuf::from(&fixture.path)]
            ),
            1
        );
        let queued = state.probe.take_queued_for_test().unwrap();
        assert!(queued.force_fingerprint);
    }

    #[cfg(unix)]
    #[test]
    fn leased_intake_revalidation_rejects_symlink_nested_root_and_revision_drift() {
        let tmp = tempfile::tempdir().unwrap();
        let store = crate::Store::open(tmp.path().join("data")).unwrap();
        let movie = store.default_library(MediaKind::Movie).unwrap().unwrap();
        let root = movie.root_paths[0].clone();
        let tv = store.default_library(MediaKind::Tv).unwrap();
        let tv_id = tv.as_ref().map(|l| l.id.as_str());
        let tv_rev = tv
            .as_ref()
            .map(|l| store.library_config_revision(&l.id).unwrap());

        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();
        let sym_dest = root.join("escape/Movie (2024)/Movie (2024).mkv");
        assert!(
            !intake_destination_is_owned(&store, &movie.id, MediaKind::Movie, &sym_dest).unwrap()
        );

        let nested_dir = root.join("nested_lib");
        std::fs::create_dir_all(&nested_dir).unwrap();
        store
            .create_library(
                MediaKind::Movie,
                "Nested",
                &[nested_dir.to_str().unwrap()],
                "everyone",
                false,
                &[],
            )
            .unwrap();
        let nested_dest = nested_dir.join("Movie (2024).mkv");
        assert!(
            !intake_destination_is_owned(&store, &movie.id, MediaKind::Movie, &nested_dest)
                .unwrap()
        );

        assert!(verify_leased_intake_state(&store, &movie.id, 99, tv_id, tv_rev).is_err());
    }
}
