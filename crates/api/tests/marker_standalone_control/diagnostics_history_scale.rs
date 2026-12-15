//! Round 22 Diagnostics Item 1 TDD: select winning probe unit rowids before loading full
//! `sampling_plan_json`/`detection_outcome_json` payloads so repeated season polling delivers
//! at most 1 full probe unit row per target file even as per-file probe history grows.

use std::num::NonZeroUsize;

use domain::{LedgerId, MediaId};
use rusqlite::ToSql;
use serde_json::json;
use store::ProbeJobUnitSpec;

use super::{
    ControllableFingerprint, measure_season_markers_get, seed_tv_library_and_episodes,
    seed_unrelated_show_probes, test_state,
};

fn seed_history_batch(
    store: &api::Store,
    media_id: MediaId,
    file_ids: &[LedgerId],
    versions: &[(i64, String)],
    start_idx: usize,
    end_idx: usize,
) {
    let media_s = media_id.to_string();
    let lid_strs: Vec<String> = file_ids.iter().map(ToString::to_string).collect();
    store
        .with_writer(store::Db::Library, |conn| {
            let tx = conn.unchecked_transaction()?;
            for h in start_idx..end_idx {
                let job_id = format!("hist-job-{h:04}");
                tx.execute(
                    "INSERT INTO probe_jobs
                     (id, kind, media_id, season, scope_key, status, total, completed, succeeded, created_at_ms, started_at_ms, finished_at_ms)
                     VALUES (?1, 'marker_refresh', ?2, 1, ?3, 'succeeded', ?4, ?4, ?4, ?5, ?5, ?6)",
                    rusqlite::params![
                        job_id,
                        media_s,
                        format!("scope:{job_id}"),
                        lid_strs.len() as i64,
                        1_700_000_000_000i64 + h as i64,
                        1_700_000_000_500i64 + h as i64,
                    ],
                )?;
                let mut stmt = tx.prepare_cached(
                    "INSERT INTO probe_job_units
                     (job_id, file_id, kind, force_fingerprint, reuse_fingerprint_cache,
                      overwrite_markers, status, stage, file_revision, source_version,
                      sampling_plan_json, detection_outcome_json)
                     VALUES (?1, ?2, 'tv', 1, 0, 1, 'succeeded', 'analysis', ?3, ?4, ?5, ?6)",
                )?;
                for (fid, (rev, sv)) in lid_strs.iter().zip(versions.iter()) {
                    let plan_json = json!({
                        "sampling_mode": "adaptive",
                        "round": h,
                        "pad": "x".repeat(256),
                    })
                    .to_string();
                    let outcome_json = json!({
                        "source_revision": rev,
                        "source_version": sv,
                        "kinds": {
                            "intro": { "status": "verified", "decision": "applied" },
                            "outro": { "status": "no_match", "decision": "kept" }
                        },
                        "pad": "y".repeat(256),
                    })
                    .to_string();
                    stmt.execute(rusqlite::params![
                        job_id,
                        fid,
                        rev,
                        sv,
                        plan_json,
                        outcome_json,
                    ])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
        .unwrap();
}

fn measure_batch_probe_plan_and_steps(
    store: &api::Store,
    sql: &str,
    file_ids: &[LedgerId],
    versions: &[(i64, String)],
) -> (Vec<String>, i32, usize) {
    let id_strs: Vec<String> = file_ids.iter().map(ToString::to_string).collect();
    store
        .with_read(store::Db::Library, |conn| {
            let mut params_owned: Vec<rusqlite::types::Value> = Vec::new();
            if sql.contains("WITH targets(") {
                for (fid, (rev, sv)) in id_strs.iter().zip(versions.iter()) {
                    params_owned.push(rusqlite::types::Value::Text(fid.clone()));
                    params_owned.push(rusqlite::types::Value::Integer(*rev));
                    params_owned.push(rusqlite::types::Value::Text(sv.clone()));
                }
            } else {
                for fid in &id_strs {
                    params_owned.push(rusqlite::types::Value::Text(fid.clone()));
                }
            }
            let refs: Vec<&dyn ToSql> = params_owned.iter().map(|v| v as &dyn ToSql).collect();
            let explain_sql = format!("EXPLAIN QUERY PLAN {sql}");
            let mut eqp = conn.prepare(&explain_sql)?;
            let plan: Vec<String> = eqp
                .query_map(refs.as_slice(), |row| row.get::<_, String>(3))?
                .collect::<Result<Vec<_>, _>>()?;

            let mut stmt = conn.prepare(sql)?;
            let mut rows = stmt.query(refs.as_slice())?;
            let mut delivered = 0usize;
            while rows.next()?.is_some() {
                delivered += 1;
            }
            drop(rows);
            let vm_steps = stmt.get_status(rusqlite::StatementStatus::VmStep);
            let fullscan = stmt.get_status(rusqlite::StatementStatus::FullscanStep);
            assert_eq!(fullscan, 0, "batch probe query must do 0 fullscan steps");
            Ok((plan, vm_steps, delivered))
        })
        .unwrap()
}

#[tokio::test]
async fn history_growth_delivers_at_most_one_full_probe_payload_per_file() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast())
        .with_library_read_pool_size(NonZeroUsize::new(1).unwrap())
        .unwrap();
    state.store().relax_sync_for_scale_seed();
    let eps: Vec<u32> = (1..=48).collect();
    let (lib_id, media_id, ep_ids, _) =
        seed_tv_library_and_episodes(&state.store(), dir.path(), &eps, false);
    let cov = state
        .store()
        .file_coverage_in_library_season(
            lib_id.parse().unwrap(),
            media_id,
            1,
            store::FileReadScope::AllRecorded,
        )
        .unwrap();
    let versions: Vec<(i64, String)> = ep_ids
        .iter()
        .map(|fid| {
            let c = cov.iter().find(|c| c.file.file_id == *fid).unwrap();
            (
                c.file.version.revision,
                c.file.version.source_version.clone(),
            )
        })
        .collect();

    let mut seeded = 0usize;
    let mut steps_at_1 = 0i32;
    let mut captured_sql = String::new();
    for depth in [1usize, 20, 50, 100] {
        seed_history_batch(&state.store(), media_id, &ep_ids, &versions, seeded, depth);
        seeded = depth;

        let (data1, counts1, sql1) = measure_season_markers_get(&state, &lib_id, media_id).await;
        let (data2, counts2, _) = measure_season_markers_get(&state, &lib_id, media_id).await;
        assert_eq!(data1, data2, "repeated GET at depth={depth} must match");
        assert_eq!(
            counts1.detection, 1,
            "depth={depth}: 1 batched detection SQL"
        );
        assert_eq!(
            counts2.detection, 1,
            "depth={depth}: 1 batched detection SQL"
        );
        assert!(
            counts1.delivered_probe_rows <= ep_ids.len(),
            "depth={depth}: expected <= {} full probe payload rows delivered from SQLite, got {}",
            ep_ids.len(),
            counts1.delivered_probe_rows
        );
        assert!(
            counts2.delivered_probe_rows <= ep_ids.len(),
            "depth={depth}: second GET delivered {} rows",
            counts2.delivered_probe_rows
        );
        let expected_job = format!("hist-job-{:04}", depth - 1);
        let rows = data1["episodes"].as_array().unwrap();
        assert_eq!(rows.len(), 48);
        for row in rows {
            assert_eq!(row["detection"]["job_id"], expected_job);
            assert_eq!(row["detection"]["intro"]["status"], "verified");
        }
        let sql = sql1.expect("batch probe SQL must be captured");
        let (plan, vm_steps, delivered) =
            measure_batch_probe_plan_and_steps(&state.store(), &sql, &ep_ids, &versions);
        assert_eq!(
            delivered, 48,
            "depth={depth}: direct query must deliver 48 rows"
        );
        assert!(
            !plan
                .iter()
                .any(|line| line.contains("SCAN u") || line.contains("SCAN probe_job_units")),
            "depth={depth}: plan must never scan probe_job_units: {plan:?}"
        );
        assert!(
            plan.iter()
                .any(|line| line.contains("probe_unit_file_version")),
            "depth={depth}: plan must seek probe_unit_file_version index: {plan:?}"
        );
        assert!(
            !plan
                .iter()
                .any(|line| line.contains("USE TEMP B-TREE FOR ORDER BY")),
            "depth={depth}: plan must not sort history in temp B-tree: {plan:?}"
        );
        if depth == 1 {
            steps_at_1 = vm_steps;
        } else {
            assert!(
                vm_steps <= steps_at_1 + 1024,
                "depth={depth}: target-file history growth must keep vm_steps flat via reverse index seek (at_1={steps_at_1}, depth={vm_steps})"
            );
        }
        captured_sql = sql;
    }

    // Adding unrelated show history must keep vm_steps flat.
    let (_, steps_before_noise, _) =
        measure_batch_probe_plan_and_steps(&state.store(), &captured_sql, &ep_ids, &versions);
    seed_unrelated_show_probes(&state.store(), dir.path(), "r22-noise", 300);
    let (_, steps_after_noise, _) =
        measure_batch_probe_plan_and_steps(&state.store(), &captured_sql, &ep_ids, &versions);
    assert!(
        steps_after_noise <= steps_before_noise + 64,
        "unrelated history must not grow vm_steps (before={steps_before_noise}, after={steps_after_noise}, at_1={steps_at_1})"
    );
}

fn seed_edge_control_cases(
    store: &api::Store,
    media_id: MediaId,
    ep_ids: &[LedgerId],
    ver_of: &impl Fn(LedgerId) -> domain::FileVersion,
) {
    // Edge 1 (ep 1): active queued unit with EARLIER rowid than a newer succeeded unit -> active wins!
    let ep1_s = ep_ids[0].to_string();
    assert!(
        store
            .create_probe_job(
                "edge1-active-earlier",
                "marker_refresh",
                &media_id.to_string(),
                Some(1),
                "scope:edge1-active",
                &[ProbeJobUnitSpec {
                    ledger_id: &ep1_s,
                    kind: "tv",
                    force_fingerprint: true,
                    reuse_fingerprint_cache: false,
                    overwrite_markers: true,
                    reuse_media_info_cache: true,
                }],
            )
            .unwrap()
    );
    let v1 = ver_of(ep_ids[0]);
    let v2 = ver_of(ep_ids[1]);
    let v4 = ver_of(ep_ids[3]);
    store
        .with_writer(store::Db::Library, |conn| {
            conn.execute(
                "INSERT INTO probe_jobs (id, kind, media_id, season, scope_key, status, total, completed, succeeded, created_at_ms)
                 VALUES ('edge1-terminal-later', 'marker_refresh', ?1, 1, 'scope:edge1-term', 'succeeded', 1, 1, 1, 1700000500000)",
                rusqlite::params![media_id.to_string()],
            )?;
            conn.execute(
                "INSERT INTO probe_job_units (job_id, file_id, kind, force_fingerprint, overwrite_markers, status, stage, file_revision, source_version)
                 VALUES ('edge1-terminal-later', ?1, 'tv', 1, 1, 'succeeded', 'analysis', ?2, ?3)",
                rusqlite::params![ep1_s, v1.revision, v1.source_version],
            )?;
            // Edge 2 (ep 2): out-of-order job IDs ("z-older" before "a-newer") -> higher rowid wins!
            for jid in ["z-older-job", "a-newer-job"] {
                conn.execute(
                    "INSERT INTO probe_jobs (id, kind, media_id, season, scope_key, status, total, completed, succeeded, created_at_ms)
                     VALUES (?1, 'marker_refresh', ?2, 1, ?3, 'succeeded', 1, 1, 1, 1700001000000)",
                    rusqlite::params![jid, media_id.to_string(), format!("scope:{jid}")],
                )?;
                conn.execute(
                    "INSERT INTO probe_job_units (job_id, file_id, kind, force_fingerprint, overwrite_markers, status, stage, file_revision, source_version)
                     VALUES (?1, ?2, 'tv', 1, 1, 'succeeded', 'analysis', ?3, ?4)",
                    rusqlite::params![jid, ep_ids[1].to_string(), v2.revision, v2.source_version],
                )?;
            }
            // Edge 3 (ep 3): old file version + stale embedded JSON outcome -> excluded!
            conn.execute(
                "UPDATE library_files SET file_revision = file_revision + 1, source_version = 'sv-v2' WHERE file_id = ?1",
                rusqlite::params![ep_ids[2].to_string()],
            )?;
            conn.execute(
                "INSERT INTO probe_jobs (id, kind, media_id, season, scope_key, status, total, completed, succeeded, created_at_ms)
                 VALUES ('edge3-stale-json', 'marker_refresh', ?1, 1, 'scope:edge3', 'succeeded', 1, 1, 1, 1700002000000)",
                rusqlite::params![media_id.to_string()],
            )?;
            conn.execute(
                "INSERT INTO probe_job_units (job_id, file_id, kind, force_fingerprint, overwrite_markers, status, stage, file_revision, source_version, detection_outcome_json)
                 VALUES ('edge3-stale-json', ?1, 'tv', 1, 1, 'succeeded', 'analysis', 2, 'sv-v2', ?2)",
                rusqlite::params![
                    ep_ids[2].to_string(),
                    json!({ "source_revision": 1, "source_version": "sv-old" }).to_string(),
                ],
            )?;
            // Edge 4 (ep 4): invalid JSON in qualifying marker_refresh + newer plain media_probe with invalid JSON.
            conn.execute(
                "INSERT INTO probe_jobs (id, kind, media_id, season, scope_key, status, total, completed, succeeded, created_at_ms)
                 VALUES ('edge4-bad-json-mr', 'marker_refresh', ?1, 1, 'scope:edge4-mr', 'succeeded', 1, 1, 1, 1700003000000)",
                rusqlite::params![media_id.to_string()],
            )?;
            conn.execute(
                "INSERT INTO probe_job_units (job_id, file_id, kind, force_fingerprint, overwrite_markers, status, stage, file_revision, source_version, detection_outcome_json)
                 VALUES ('edge4-bad-json-mr', ?1, 'tv', 1, 1, 'succeeded', 'analysis', ?2, ?3, '{invalid-json')",
                rusqlite::params![ep_ids[3].to_string(), v4.revision, v4.source_version],
            )?;
            conn.execute(
                "INSERT INTO probe_jobs (id, kind, media_id, season, scope_key, status, total, completed, succeeded, created_at_ms)
                 VALUES ('edge4-plain-mp', 'media_probe', ?1, 1, 'scope:edge4-mp', 'succeeded', 1, 1, 1, 1700004000000)",
                rusqlite::params![media_id.to_string()],
            )?;
            conn.execute(
                "INSERT INTO probe_job_units (job_id, file_id, kind, force_fingerprint, overwrite_markers, status, stage, file_revision, source_version, detection_outcome_json)
                 VALUES ('edge4-plain-mp', ?1, 'tv', 0, 0, 'succeeded', 'metadata', ?2, ?3, '{invalid-json')",
                rusqlite::params![ep_ids[3].to_string(), v4.revision, v4.source_version],
            )?;
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn history_selection_edge_controls_across_chunks_and_versions() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let state = test_state(dir.path(), ControllableFingerprint::fast())
        .with_library_read_pool_size(NonZeroUsize::new(1).unwrap())
        .unwrap();
    state.store().relax_sync_for_scale_seed();
    let eps: Vec<u32> = (1..=140).collect();
    let (lib_id, media_id, ep_ids, multi_id) =
        seed_tv_library_and_episodes(&state.store(), dir.path(), &eps, true);
    let multi_id = multi_id.unwrap();
    let store = state.store();
    let cov = store
        .file_coverage_in_library_season(
            lib_id.parse().unwrap(),
            media_id,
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

    // Seed 3 historical marker_refresh rows for all 140 episodes (> 128 chunk boundary).
    let versions: Vec<(i64, String)> = ep_ids
        .iter()
        .map(|fid| {
            let v = ver_of(*fid);
            (v.revision, v.source_version)
        })
        .collect();
    seed_history_batch(&store, media_id, &ep_ids, &versions, 0, 3);
    seed_edge_control_cases(&store, media_id, &ep_ids, &ver_of);

    let (data, counts, _) = measure_season_markers_get(&state, &lib_id, media_id).await;
    assert_eq!(counts.detection, 2, "141 files = 2 chunks of 128");
    assert!(
        counts.delivered_probe_rows <= 141,
        "must deliver at most 1 full probe row per target file, got {}",
        counts.delivered_probe_rows
    );
    let rows = data["episodes"].as_array().unwrap();
    assert_eq!(rows.len(), 141, "140 single eps + 1 multi-unit file");

    let row_of = |fid: LedgerId| {
        rows.iter()
            .find(|r| r["file_id"] == fid.to_string())
            .unwrap()
    };
    assert_eq!(
        row_of(ep_ids[0])["detection"]["job_id"],
        "edge1-active-earlier"
    );
    assert_eq!(row_of(ep_ids[1])["detection"]["job_id"], "a-newer-job");
    assert!(row_of(ep_ids[2])["detection"].is_null());
    assert_eq!(
        row_of(ep_ids[3])["detection"]["job_id"],
        "edge4-bad-json-mr"
    );
    assert_eq!(row_of(multi_id)["multi_unit"], true);
    assert!(row_of(multi_id)["marker"].is_null());
    for fid in [ep_ids[0], ep_ids[1], ep_ids[3], ep_ids[139]] {
        let single = store
            .latest_probe_unit_for_ledger_version(&fid.to_string(), &ver_of(fid))
            .unwrap()
            .map(|u| u.job_id);
        let batch_jid = row_of(fid)["detection"]["job_id"]
            .as_str()
            .map(String::from);
        assert_eq!(batch_jid, single, "parity mismatch on file {fid}");
    }
}
