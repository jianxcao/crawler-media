//! Round 21 Item 2 TDD: batched marker diagnostics SQL scaling, index/vm_steps bounds,
//! and full JSON parity across TV & Movie edge controls.

use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::StatusCode;
use domain::{Confidence, LedgerId, Media, MediaId, MediaKind, QualitySource, UnitKey};
use serde_json::Value;
use store::{ProbeJobUnitSpec, ScannedLedger, StoredFileMarker};
use tower::ServiceExt;

use super::{ControllableFingerprint, common, seed_tv_library_and_episodes, test_state};

static TOTAL_SQL: AtomicUsize = AtomicUsize::new(0);
static DURATION_SQL: AtomicUsize = AtomicUsize::new(0);
static MARKER_SQL: AtomicUsize = AtomicUsize::new(0);
static DETECTION_SQL: AtomicUsize = AtomicUsize::new(0);
static DELIVERED_PROBE_PAYLOAD_ROWS: AtomicUsize = AtomicUsize::new(0);
static CAPTURED_BATCH_PROBE_SQL: parking_lot::Mutex<Option<String>> = parking_lot::Mutex::new(None);
static SQL_TRACE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn is_batch_probe_payload_sql(sql: &str) -> bool {
    sql.contains("probe_job_units")
        && sql.contains("sampling_plan_json")
        && sql.contains("detection_outcome_json")
        && (sql.contains("file_id IN (") || sql.contains("WITH targets("))
}

fn observe_diag_sql(event: rusqlite::trace::TraceEvent<'_>) {
    match event {
        rusqlite::trace::TraceEvent::Stmt(_, sql) => {
            TOTAL_SQL.fetch_add(1, Ordering::SeqCst);
            if sql.contains("FROM file_details") {
                DURATION_SQL.fetch_add(1, Ordering::SeqCst);
            }
            if sql.contains("FROM file_markers") {
                MARKER_SQL.fetch_add(1, Ordering::SeqCst);
            }
            if is_batch_probe_payload_sql(sql) {
                DETECTION_SQL.fetch_add(1, Ordering::SeqCst);
                let mut slot = CAPTURED_BATCH_PROBE_SQL.lock();
                if slot.is_none() {
                    *slot = Some(sql.to_string());
                }
            } else if sql.contains("FROM probe_job_units") && sql.contains("WHERE u.file_id = ?1") {
                DETECTION_SQL.fetch_add(1, Ordering::SeqCst);
            }
        }
        rusqlite::trace::TraceEvent::Row(stmt) if is_batch_probe_payload_sql(&stmt.sql()) => {
            DELIVERED_PROBE_PAYLOAD_ROWS.fetch_add(1, Ordering::SeqCst);
        }
        _ => {}
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SqlCounts {
    total: usize,
    duration: usize,
    marker: usize,
    detection: usize,
    delivered_probe_rows: usize,
}

async fn measure_season_markers_get(
    state: &api::ApiState,
    lib_id: &str,
    media_id: MediaId,
) -> (Value, SqlCounts, Option<String>) {
    let _guard = SQL_TRACE_LOCK.lock().await;
    TOTAL_SQL.store(0, Ordering::SeqCst);
    DURATION_SQL.store(0, Ordering::SeqCst);
    MARKER_SQL.store(0, Ordering::SeqCst);
    DETECTION_SQL.store(0, Ordering::SeqCst);
    DELIVERED_PROBE_PAYLOAD_ROWS.store(0, Ordering::SeqCst);
    *CAPTURED_BATCH_PROBE_SQL.lock() = None;

    state
        .store()
        .with_read(store::Db::Library, |conn| {
            conn.trace_v2(
                rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT
                    | rusqlite::trace::TraceEventCodes::SQLITE_TRACE_ROW,
                Some(observe_diag_sql),
            );
            Ok(())
        })
        .unwrap();

    let app = api::router(state.clone());
    let resp = app
        .oneshot(common::request(
            "GET",
            &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers?season=1"),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    let status = resp.status();
    let data = common::json_data(resp).await;

    state
        .store()
        .with_read(store::Db::Library, |conn| {
            conn.trace_v2(rusqlite::trace::TraceEventCodes::empty(), None);
            Ok(())
        })
        .unwrap();

    assert_eq!(status, StatusCode::OK, "body={data}");
    let counts = SqlCounts {
        total: TOTAL_SQL.load(Ordering::SeqCst),
        duration: DURATION_SQL.load(Ordering::SeqCst),
        marker: MARKER_SQL.load(Ordering::SeqCst),
        detection: DETECTION_SQL.load(Ordering::SeqCst),
        delivered_probe_rows: DELIVERED_PROBE_PAYLOAD_ROWS.load(Ordering::SeqCst),
    };
    let captured = CAPTURED_BATCH_PROBE_SQL.lock().clone();
    (data, counts, captured)
}

fn seed_historical_probes_for_files(
    store: &api::Store,
    media_id: MediaId,
    job_prefix: &str,
    file_ids: &[LedgerId],
) {
    let lid_strs: Vec<String> = file_ids.iter().map(ToString::to_string).collect();
    let specs: Vec<ProbeJobUnitSpec<'_>> = lid_strs
        .iter()
        .map(|lid| ProbeJobUnitSpec {
            ledger_id: lid,
            kind: "tv",
            force_fingerprint: true,
            reuse_fingerprint_cache: false,
            overwrite_markers: true,
            reuse_media_info_cache: true,
        })
        .collect();
    let job_id = format!("{job_prefix}-hist");
    assert!(
        store
            .create_probe_job(
                &job_id,
                "marker_refresh",
                &media_id.to_string(),
                Some(1),
                &format!("scope:{job_id}"),
                &specs,
            )
            .unwrap()
    );
    store
        .with_writer(store::Db::Library, |conn| {
            conn.execute(
                "UPDATE probe_job_units SET status = 'succeeded' WHERE job_id = ?1",
                rusqlite::params![job_id],
            )?;
            conn.execute(
                "UPDATE probe_jobs SET status = 'succeeded', completed = total, succeeded = total WHERE id = ?1",
                rusqlite::params![job_id],
            )?;
            Ok(())
        })
        .unwrap();
}

fn put_marker_checked(store: &api::Store, marker: StoredFileMarker) {
    let obs = store::SourceObservation {
        file_id: marker.file_id,
        expected: marker.version.clone(),
        presence: domain::FilePresence::Present,
    };
    assert!(store.put_file_marker_checked(&marker, &[obs]).unwrap());
}

fn measure_probe_query_plan_and_steps(
    store: &api::Store,
    sql: &str,
    targets: &[(String, i64, String)],
) -> (Vec<String>, i32) {
    store
        .with_read(store::Db::Library, |conn| {
            let mut params_owned: Vec<rusqlite::types::Value> = Vec::new();
            if sql.contains("WITH targets(") {
                for (fid, rev, sv) in targets {
                    params_owned.push(rusqlite::types::Value::Text(fid.clone()));
                    params_owned.push(rusqlite::types::Value::Integer(*rev));
                    params_owned.push(rusqlite::types::Value::Text(sv.clone()));
                }
            } else {
                for (fid, _, _) in targets {
                    params_owned.push(rusqlite::types::Value::Text(fid.clone()));
                }
            }
            let refs: Vec<&dyn rusqlite::ToSql> = params_owned
                .iter()
                .map(|v| v as &dyn rusqlite::ToSql)
                .collect();
            let explain_sql = format!("EXPLAIN QUERY PLAN {sql}");
            let mut eqp = conn.prepare(&explain_sql)?;
            let plan: Vec<String> = eqp
                .query_map(refs.as_slice(), |row| row.get::<_, String>(3))?
                .collect::<Result<Vec<_>, _>>()?;

            let mut stmt = conn.prepare(sql)?;
            let mut rows = stmt.query(refs.as_slice())?;
            while rows.next()?.is_some() {}
            drop(rows);
            let vm_steps = stmt.get_status(rusqlite::StatementStatus::VmStep);
            let fullscan = stmt.get_status(rusqlite::StatementStatus::FullscanStep);
            assert_eq!(fullscan, 0, "batch probe query must do 0 fullscan steps");
            Ok((plan, vm_steps))
        })
        .unwrap()
}

fn seed_unrelated_show_probes(store: &api::Store, root: &std::path::Path, tag: &str, count: usize) {
    let other_root = root.join(format!("other-{tag}"));
    std::fs::create_dir_all(&other_root).unwrap();
    let other_lib = store
        .create_library(
            MediaKind::Tv,
            &format!("OtherTV-{tag}"),
            &[other_root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let other_media = MediaId::new();
    store
        .insert_media(&Media {
            id: other_media,
            kind: MediaKind::Tv,
            title: format!("NoiseShow-{tag}"),
            year: Some(2023),
            original_title: None,
            aliases: Vec::new(),
            tmdb_id: None,
            tvdb_id: None,
            douban_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();
    let mut batch = Vec::with_capacity(count);
    let mut ids = Vec::with_capacity(count);
    for ep in 1..=count {
        let path = other_root.join(format!("Noise.{tag}.S01E{ep:03}.mkv"));
        std::fs::write(&path, b"noise").unwrap();
        let fid = LedgerId::new();
        ids.push(fid);
        batch.push(ScannedLedger {
            file_id: fid,
            media_id: other_media,
            path: path.to_string_lossy().into_owned(),
            units: vec![UnitKey::new(1, ep as i32)],
            resolution: Some("1080p".into()),
            codec: None,
            hdr: None,
            quality_source: QualitySource::Release,
            confidence: Confidence::High,
            filter_score: None,
            source_version: format!("sv-{tag}-{ep}"),
            source_digest: None,
            size_bytes: None,
            created_ns: None,
            modified_ns: None,
            artwork: Default::default(),
            observations: Vec::new(),
        });
    }
    for chunk in batch.chunks(store::MAX_SCAN_BATCH) {
        store.insert_scanned_files(chunk, 1).unwrap();
    }
    let _ = other_lib;
    seed_historical_probes_for_files(store, other_media, &format!("noise-{tag}"), &ids);
}

#[tokio::test]
async fn season_diagnostics_batches_queries_and_uses_probe_unit_file_index() {
    let mut results = Vec::new();
    let mut final_192 = None;

    for n in [12u32, 24, 96, 192] {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let state = test_state(dir.path(), ControllableFingerprint::fast())
            .with_library_read_pool_size(NonZeroUsize::new(1).unwrap())
            .unwrap();
        state.store().relax_sync_for_scale_seed();
        let eps: Vec<u32> = (1..=n).collect();
        let (lib_id, media_id, ep_ids, _) =
            seed_tv_library_and_episodes(&state.store(), dir.path(), &eps, false);
        seed_historical_probes_for_files(&state.store(), media_id, &format!("s{n}"), &ep_ids);

        let (data, counts, batch_sql) = measure_season_markers_get(&state, &lib_id, media_id).await;
        let rows = data["episodes"].as_array().unwrap();
        assert_eq!(rows.len(), n as usize);
        for (idx, row) in rows.iter().enumerate() {
            assert_eq!(row["season"], 1);
            assert_eq!(row["episode"], (idx + 1) as u32);
            assert!(row["detection"].is_object());
        }
        results.push((n, counts));
        if n == 192 {
            final_192 = Some((dir, state, lib_id, media_id, ep_ids, batch_sql));
        }
    }

    let c12 = results[0].1;
    let c24 = results[1].1;
    let c96 = results[2].1;
    let c192 = results[3].1;
    assert_eq!(c12.duration, 1, "12 eps duration SQL: {c12:?}");
    assert_eq!(c12.marker, 1, "12 eps marker SQL: {c12:?}");
    assert_eq!(c12.detection, 1, "12 eps detection SQL: {c12:?}");
    let stmt_counts = |c: SqlCounts| (c.total, c.duration, c.marker, c.detection);
    assert_eq!(
        stmt_counts(c12),
        stmt_counts(c24),
        "12 vs 24 within one batch must execute identical SQL count"
    );
    assert_eq!(
        stmt_counts(c12),
        stmt_counts(c96),
        "12 vs 96 within one batch must execute identical SQL count"
    );
    assert_eq!(c12.delivered_probe_rows, 12);
    assert_eq!(c24.delivered_probe_rows, 24);
    assert_eq!(c96.delivered_probe_rows, 96);
    assert_eq!(c192.delivered_probe_rows, 192);
    assert_eq!(
        c192.duration, 2,
        "192 eps duration SQL (2 chunks): {c192:?}"
    );
    assert_eq!(c192.marker, 2, "192 eps marker SQL (2 chunks): {c192:?}");
    assert_eq!(
        c192.detection, 2,
        "192 eps detection SQL (2 chunks): {c192:?}"
    );
    assert_eq!(c192.total, c96.total + 3, "only +3 SQLs for second batch");

    // Verify EXPLAIN QUERY PLAN uses probe_unit_file and vm_steps stay constant when
    // unrelated historical probe rows are added to other libraries/shows.
    let (dir192, state192, lib_id, media_id, ep_ids, batch_sql) = final_192.unwrap();
    let sql = batch_sql.expect("batched probe_job_units SQL must be observed");
    let cov192 = state192
        .store()
        .file_coverage_in_library_season(
            lib_id.parse().unwrap(),
            media_id,
            1,
            store::FileReadScope::AllRecorded,
        )
        .unwrap();
    let first_chunk_targets: Vec<(String, i64, String)> = ep_ids
        .iter()
        .take(128)
        .map(|fid| {
            let c = cov192.iter().find(|c| c.file.file_id == *fid).unwrap();
            (
                fid.to_string(),
                c.file.version.revision,
                c.file.version.source_version.clone(),
            )
        })
        .collect();
    let (plan, steps_before) =
        measure_probe_query_plan_and_steps(&state192.store(), &sql, &first_chunk_targets);
    assert!(
        plan.iter()
            .any(|line| line.contains("probe_unit_file_version")),
        "query plan must seek probe_unit_file_version index: {plan:?}"
    );
    assert!(
        !plan
            .iter()
            .any(|line| line.contains("USE TEMP B-TREE FOR ORDER BY")),
        "query plan must not sort probe history in temp B-tree: {plan:?}"
    );
    assert!(
        !plan
            .iter()
            .any(|line| line.contains("SCAN u") || line.contains("SCAN probe_job_units")),
        "query plan must never scan probe_job_units: {plan:?}"
    );

    seed_unrelated_show_probes(&state192.store(), dir192.path(), "extra1", 300);
    let (_plan2, steps_after) =
        measure_probe_query_plan_and_steps(&state192.store(), &sql, &first_chunk_targets);
    assert!(
        steps_after <= steps_before + 64,
        "adding 300 unrelated historical probe rows must keep selected-file batch vm_steps bounded (before={steps_before}, after={steps_after})"
    );

    // No cross-poll response caching: mutating a marker is immediately visible on next GET.
    let e1_file = ep_ids[0];
    let e1_cov = state192
        .store()
        .file_coverage_in_library_season(
            lib_id.parse().unwrap(),
            media_id,
            1,
            store::FileReadScope::AllRecorded,
        )
        .unwrap()
        .into_iter()
        .find(|c| c.file.file_id == e1_file)
        .unwrap();
    put_marker_checked(
        &state192.store(),
        StoredFileMarker {
            file_id: e1_file,
            unit: UnitKey::new(1, 1),
            version: e1_cov.file.version,
            intro_start_ms: Some(12_000),
            intro_end_ms: Some(42_000),
            outro_start_ms: None,
            outro_end_ms: None,
            source: "manual".into(),
            locked: true,
            updated_at: 1_700_000_000,
        },
    );
    let (fresh, _, _) = measure_season_markers_get(&state192, &lib_id, media_id).await;
    assert_eq!(fresh["episodes"][0]["marker"]["intro_start_ms"], 12_000);
    assert_eq!(fresh["episodes"][0]["marker"]["intro_end_ms"], 42_000);
}

#[tokio::test]
async fn diagnostics_batch_projection_matches_single_file_semantics_across_controls() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast());
    let app = api::router(state.clone());
    let (lib_a, media_tv, ep_ids, multi_id) =
        seed_tv_library_and_episodes(&state.store(), dir.path(), &[1, 2, 3], true);
    let multi_id = multi_id.unwrap();
    let store = state.store();

    // Load file versions for ep 1..3.
    let cov = store
        .file_coverage_in_library_season(
            lib_a.parse().unwrap(),
            media_tv,
            1,
            store::FileReadScope::AllRecorded,
        )
        .unwrap();
    let ver_of = |fid: LedgerId| {
        cov.iter()
            .find(|c| c.file.file_id == fid)
            .unwrap()
            .file
            .version
            .clone()
    };

    // Control 1 (ep 1): replaced file version -> old marker & old probe unit must NOT show.
    let v1_old = ver_of(ep_ids[0]);
    put_marker_checked(
        &store,
        StoredFileMarker {
            file_id: ep_ids[0],
            unit: UnitKey::new(1, 1),
            version: v1_old.clone(),
            intro_start_ms: Some(10_000),
            intro_end_ms: Some(30_000),
            outro_start_ms: None,
            outro_end_ms: None,
            source: "manual".into(),
            locked: true,
            updated_at: 100,
        },
    );
    seed_historical_probes_for_files(&store, media_tv, "ep1-old", &[ep_ids[0]]);
    // Bump ep 1 file_revision & source_version in library_files to simulate file replacement.
    store
        .with_writer(store::Db::Library, |conn| {
            conn.execute(
                "UPDATE library_files SET file_revision = file_revision + 1, source_version = 'sv-replaced' WHERE file_id = ?1",
                rusqlite::params![ep_ids[0].to_string()],
            )?;
            Ok(())
        })
        .unwrap();

    // Control 2 (ep 2): older marker_refresh + newer unrelated plain media_probe -> must keep marker_refresh!
    seed_historical_probes_for_files(&store, media_tv, "ep2-mr", &[ep_ids[1]]);
    let ep2_s = ep_ids[1].to_string();
    assert!(
        store
            .create_probe_job(
                "ep2-plain-probe",
                "media_probe",
                &media_tv.to_string(),
                Some(1),
                &format!("plain:{ep2_s}"),
                &[ProbeJobUnitSpec {
                    ledger_id: &ep2_s,
                    kind: "tv",
                    force_fingerprint: false,
                    reuse_fingerprint_cache: false,
                    overwrite_markers: false,
                    reuse_media_info_cache: false,
                }],
            )
            .unwrap()
    );
    store
        .with_writer(store::Db::Library, |conn| {
            conn.execute(
                "UPDATE probe_job_units SET status = 'succeeded' WHERE job_id = 'ep2-plain-probe'",
                [],
            )?;
            Ok(())
        })
        .unwrap();

    // Control 3 (ep 3): older terminal succeeded + newer active queued -> active queued wins!
    seed_historical_probes_for_files(&store, media_tv, "ep3-term", &[ep_ids[2]]);
    let ep3_s = ep_ids[2].to_string();
    assert!(
        store
            .create_probe_job(
                "ep3-active",
                "marker_refresh",
                &media_tv.to_string(),
                Some(1),
                &format!("active:{ep3_s}"),
                &[ProbeJobUnitSpec {
                    ledger_id: &ep3_s,
                    kind: "tv",
                    force_fingerprint: true,
                    reuse_fingerprint_cache: false,
                    overwrite_markers: true,
                    reuse_media_info_cache: true,
                }],
            )
            .unwrap()
    );
    // Also insert a valid marker on ep 2 to verify marker projection + duration fallback.
    let v2 = ver_of(ep_ids[1]);
    put_marker_checked(
        &store,
        StoredFileMarker {
            file_id: ep_ids[1],
            unit: UnitKey::new(1, 2),
            version: v2,
            intro_start_ms: Some(15_000),
            intro_end_ms: Some(45_000),
            outro_start_ms: Some(1_300_000),
            outro_end_ms: Some(1_380_000),
            source: "fingerprint".into(),
            locked: false,
            updated_at: 200,
        },
    );

    // Control 4: another Library B containing same media_tv S01E01 with its own marker & probe.
    let root_b = dir.path().join("tv-other-lib");
    std::fs::create_dir_all(&root_b).unwrap();
    let _lib_b = store
        .create_library(
            MediaKind::Tv,
            "TV-B",
            &[root_b.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let other_path = root_b.join("Severance.S01E01.B.mkv");
    std::fs::write(&other_path, b"other-lib").unwrap();
    let fid_b = LedgerId::new();
    let sv_b = api::fingerprint_job::current_source_version(&other_path);
    store
        .insert_scanned_files(
            &[ScannedLedger {
                file_id: fid_b,
                media_id: media_tv,
                path: other_path.to_string_lossy().into_owned(),
                units: vec![UnitKey::new(1, 1)],
                resolution: Some("1080p".into()),
                codec: None,
                hdr: None,
                quality_source: QualitySource::Release,
                confidence: Confidence::High,
                filter_score: None,
                source_version: sv_b.clone(),
                source_digest: None,
                size_bytes: None,
                created_ns: None,
                modified_ns: None,
                artwork: Default::default(),
                observations: Vec::new(),
            }],
            1,
        )
        .unwrap();
    put_marker_checked(
        &store,
        StoredFileMarker {
            file_id: fid_b,
            unit: UnitKey::new(1, 1),
            version: domain::FileVersion {
                revision: 1,
                source_version: sv_b,
            },
            intro_start_ms: Some(5_000),
            intro_end_ms: Some(25_000),
            outro_start_ms: None,
            outro_end_ms: None,
            source: "manual".into(),
            locked: true,
            updated_at: 300,
        },
    );

    // GET TV Library A diagnostics and assert full JSON parity.
    let resp_tv = app
        .clone()
        .oneshot(common::request(
            "GET",
            &format!("/api/v1/libraries/{lib_a}/items/{media_tv}/markers?season=1"),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(resp_tv.status(), StatusCode::OK);
    let tv_data = common::json_data(resp_tv).await;
    assert_eq!(tv_data["active"], true);
    let eps = tv_data["episodes"].as_array().unwrap();
    assert_eq!(eps.len(), 4, "3 single eps + 1 multi-unit file: {tv_data}");

    let row_by_id = |fid: LedgerId| {
        eps.iter()
            .find(|r| r["file_id"] == fid.to_string())
            .unwrap()
            .clone()
    };
    let r1 = row_by_id(ep_ids[0]);
    assert!(
        r1["marker"].is_null(),
        "replaced version must hide old marker: {r1}"
    );
    assert!(
        r1["detection"].is_null(),
        "replaced version must hide old detection: {r1}"
    );

    let r2 = row_by_id(ep_ids[1]);
    assert_eq!(r2["marker"]["intro_start_ms"], 15_000);
    assert_eq!(r2["marker"]["outro_end_ms"], 1_380_000);
    assert_eq!(
        r2["detection"]["job_id"], "ep2-mr-hist",
        "newer unrelated plain media_probe must not shadow marker_refresh: {r2}"
    );

    let r3 = row_by_id(ep_ids[2]);
    assert_eq!(
        r3["detection"]["job_id"], "ep3-active",
        "active queued unit must win over older terminal unit: {r3}"
    );
    assert_eq!(r3["detection"]["status"], "queued");

    let r_multi = row_by_id(multi_id);
    assert_eq!(r_multi["multi_unit"], true);
    assert!(r_multi["marker"].is_null());

    // Control 5: Movie file without marker -> clean null marker/detection, season=null, active=false.
    assert_movie_without_marker_control(&app, &store, dir.path()).await;
}

async fn assert_movie_without_marker_control(
    app: &axum::Router,
    store: &api::Store,
    root: &std::path::Path,
) {
    let movie_root = root.join("movies");
    std::fs::create_dir_all(&movie_root).unwrap();
    let movie_lib = store
        .create_library(
            MediaKind::Movie,
            "Movies",
            &[movie_root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let movie_id = MediaId::new();
    store
        .insert_media(&Media {
            id: movie_id,
            kind: MediaKind::Movie,
            title: "Inception".into(),
            year: Some(2010),
            original_title: None,
            aliases: Vec::new(),
            tmdb_id: None,
            tvdb_id: None,
            douban_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();
    let movie_path = movie_root.join("Inception.2010.mkv");
    std::fs::write(&movie_path, b"movie-bytes").unwrap();
    let movie_fid = LedgerId::new();
    let movie_sv = api::fingerprint_job::current_source_version(&movie_path);
    store
        .insert_scanned_files(
            &[ScannedLedger {
                file_id: movie_fid,
                media_id: movie_id,
                path: movie_path.to_string_lossy().into_owned(),
                units: vec![UnitKey::WHOLE],
                resolution: Some("1080p".into()),
                codec: None,
                hdr: None,
                quality_source: QualitySource::Release,
                confidence: Confidence::High,
                filter_score: None,
                source_version: movie_sv,
                source_digest: None,
                size_bytes: None,
                created_ns: None,
                modified_ns: None,
                artwork: Default::default(),
                observations: Vec::new(),
            }],
            1,
        )
        .unwrap();
    let resp_movie = app
        .clone()
        .oneshot(common::request(
            "GET",
            &format!(
                "/api/v1/libraries/{}/items/{movie_id}/markers",
                movie_lib.id
            ),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(resp_movie.status(), StatusCode::OK);
    let mdata = common::json_data(resp_movie).await;
    assert!(mdata["season"].is_null());
    assert_eq!(mdata["active"], false);
    assert!(mdata["job"].is_null());
    let meps = mdata["episodes"].as_array().unwrap();
    assert_eq!(meps.len(), 1);
    assert_eq!(meps[0]["file_id"], movie_fid.to_string());
    assert!(meps[0]["marker"].is_null());
    assert!(meps[0]["detection"].is_null());
}

#[path = "diagnostics_history_scale.rs"]
mod diagnostics_history_scale;
