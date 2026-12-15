//! Round 23 Item 4 TDD: pre-delete unproven rollback candidate query scaling,
//! SQL trace counts, partial index plan, `vm_steps` bounds, and multi-page settlement.

#[path = "round24_retire_state_scale.rs"]
mod round24_retire_state_scale;

use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::StatusCode;
use domain::DownloaderId;
use parking_lot::Mutex;
use serde_json::Value;
use store::{
    AcceptDownloadOperationInput, DownloadOperationState, DownloadOwnershipState,
    DownloadProvenanceKind, RecordDownloadOwnershipInput, TransitionDownloadOperationInput,
};
use tower::ServiceExt;

use super::super::plugin_http_support::{TOKEN, req_json};
use super::read_json;
use super::round22_pre_delete_reconcile::setup_two_tx_fixture;

pub(super) static SQL_TRACE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static OWNERSHIP_SQL_COUNT: AtomicUsize = AtomicUsize::new(0);
static PER_TAG_OWNERSHIP_SQL_COUNT: AtomicUsize = AtomicUsize::new(0);
static CAPTURED_CANDIDATE_SQLS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn observe_subscribe_sql(ev: rusqlite::trace::TraceEvent<'_>) {
    let rusqlite::trace::TraceEvent::Stmt(stmt, raw_sql) = ev else {
        return;
    };
    let sql = stmt.expanded_sql().unwrap_or_else(|| raw_sql.to_string());
    let upper = sql.to_ascii_uppercase();
    if !upper.contains("SELECT") || !upper.contains("DOWNLOAD_OWNERSHIP") {
        return;
    }
    OWNERSHIP_SQL_COUNT.fetch_add(1, Ordering::SeqCst);
    if upper.contains("JOIN DOWNLOAD_OPERATIONS") {
        CAPTURED_CANDIDATE_SQLS.lock().push(raw_sql.to_string());
    } else if upper.contains("OWNERSHIP_TAG =") || upper.contains("OWNERSHIP_TAG=") {
        PER_TAG_OWNERSHIP_SQL_COUNT.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone)]
struct TracedOwnershipSql {
    total_selects: usize,
    per_tag_selects: usize,
    candidate_sqls: Vec<String>,
}

async fn traced_delete_downloader(
    state: &api::ApiState,
    app: &axum::Router,
    dl_id: DownloaderId,
) -> (StatusCode, Value, TracedOwnershipSql) {
    let _guard = SQL_TRACE_LOCK.lock().await;
    OWNERSHIP_SQL_COUNT.store(0, Ordering::SeqCst);
    PER_TAG_OWNERSHIP_SQL_COUNT.store(0, Ordering::SeqCst);
    CAPTURED_CANDIDATE_SQLS.lock().clear();

    // Subscribe ReaderPool has capacity 2; attach trace_v2 on the LIFO top reader
    // (single-request DELETE uses it sequentially for every Subscribe read).
    state
        .store()
        .with_read(store::Db::Subscribe, |conn| {
            conn.trace_v2(
                rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT,
                Some(observe_subscribe_sql),
            );
            Ok(())
        })
        .unwrap();

    let (status, body) = read_json(
        app.clone()
            .oneshot(req_json(
                "DELETE",
                &format!("/api/v1/downloaders/{dl_id}"),
                Some(TOKEN),
                &[],
                None,
            ))
            .await
            .unwrap(),
    )
    .await;

    state
        .store()
        .with_read(store::Db::Subscribe, |conn| {
            conn.trace_v2(rusqlite::trace::TraceEventCodes::empty(), None);
            Ok(())
        })
        .unwrap();

    let traced = TracedOwnershipSql {
        total_selects: OWNERSHIP_SQL_COUNT.load(Ordering::SeqCst),
        per_tag_selects: PER_TAG_OWNERSHIP_SQL_COUNT.load(Ordering::SeqCst),
        candidate_sqls: CAPTURED_CANDIDATE_SQLS.lock().clone(),
    };
    (status, body, traced)
}

pub(super) fn seed_submitted_history(
    store: &api::Store,
    dl_id: DownloaderId,
    subject: &str,
    prefix: &str,
    count: usize,
    ownership_state: DownloadOwnershipState,
) -> Vec<(String, String, String)> {
    let mut seeded = Vec::with_capacity(count);
    for i in 0..count {
        let op_id = format!("{prefix}-op-{i:05}");
        let key = format!("manual-http:{prefix}-k-{i:05}");
        let tag = format!("cm-op:{prefix}-{i:05}");
        let hash = format!("{i:040x}");
        let enc = format!("http://127.0.0.1/{prefix}-{i:05}.torrent");
        let now = 1_700_000_000 + i as i64;
        let accepted = store
            .accept_download_operation(&AcceptDownloadOperationInput {
                operation_id: op_id.clone(),
                idempotency_key: key,
                source_kind: "manual".into(),
                subscribe_id: None,
                plugin_id: None,
                subject: subject.to_string(),
                cause_id: format!("cause-{prefix}-{i:05}"),
                site_id: None,
                downloader_id: Some(dl_id),
                endpoint_fingerprint: None,
                enclosure: enc.clone(),
                ownership_tag: tag.clone(),
                info_hash: Some(hash.clone()),
                bytes_digest: Some(format!("sha256:{prefix}-{i:05}")),
                verified_bytes: Some(4096),
                request_digest: format!("req-{prefix}-{i:05}"),
                now_utc: now,
            })
            .unwrap();
        let submitting = store
            .transition_download_operation(&TransitionDownloadOperationInput {
                operation_id: op_id.clone(),
                expected_revision: accepted.operation.revision,
                next_state: DownloadOperationState::Submitting,
                downloader_id: Some(dl_id),
                endpoint_fingerprint: None,
                session_id: None,
                task_instance_id: None,
                submit_tags: Some(vec![tag.clone()]),
                requested_paused: Some(false),
                info_hash: Some(hash.clone()),
                bytes_digest: Some(format!("sha256:{prefix}-{i:05}")),
                verified_bytes: Some(4096),
                outcome_code: None,
                error_message: None,
                submitted_at: None,
                now_utc: now,
            })
            .unwrap();
        store
            .transition_download_operation(&TransitionDownloadOperationInput {
                operation_id: op_id.clone(),
                expected_revision: submitting.revision,
                next_state: DownloadOperationState::Submitted,
                downloader_id: Some(dl_id),
                endpoint_fingerprint: None,
                session_id: None,
                task_instance_id: None,
                submit_tags: None,
                requested_paused: Some(false),
                info_hash: Some(hash.clone()),
                bytes_digest: Some(format!("sha256:{prefix}-{i:05}")),
                verified_bytes: Some(4096),
                outcome_code: Some("submitted".into()),
                error_message: None,
                submitted_at: Some(now),
                now_utc: now,
            })
            .unwrap();
        store
            .record_download_ownership(&RecordDownloadOwnershipInput {
                downloader_id: dl_id,
                ownership_tag: tag.clone(),
                info_hash: Some(hash.clone()),
                operation_id: op_id.clone(),
                subscribe_id: None,
                plugin_id: None,
                subject: subject.to_string(),
                site_id: None,
                enclosure: enc,
                ownership_state,
                provenance_kind: DownloadProvenanceKind::CreatedFresh,
                verified_bytes: Some(4096),
                bytes_digest: Some(format!("sha256:{prefix}-{i:05}")),
                endpoint_fingerprint: None,
                session_id: None,
                task_instance_id: None,
                fresh_creation_proof: None,
                now_utc: now,
            })
            .unwrap();
        seeded.push((op_id, tag, hash));
    }
    seeded
}

fn measure_candidate_query_plan(
    store: &api::Store,
    sql: &str,
    dl_id: DownloaderId,
    cursor: Option<&str>,
    limit: i64,
) -> (Vec<String>, i32, i32) {
    let dl_str = dl_id.to_string();
    store
        .with_read(store::Db::Subscribe, |conn| {
            let mut params_owned: Vec<rusqlite::types::Value> =
                vec![rusqlite::types::Value::Text(dl_str.clone())];
            if let Some(after) = cursor {
                params_owned.push(rusqlite::types::Value::Text(after.to_string()));
            }
            params_owned.push(rusqlite::types::Value::Integer(limit));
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
            Ok((plan, vm_steps, fullscan))
        })
        .unwrap()
}

#[tokio::test]
async fn delete_downloader_zero_unproven_scales_flat_across_history_and_other_downloader() {
    let title = "ScaleShow.S01E01.1080p.WEB-DL";
    let mut vm_steps_by_count: Vec<(usize, i32)> = Vec::new();
    let mut captured_sql: Option<String> = None;

    for &(a_count, b_count, label) in &[
        (1usize, 0usize, "A=1,B=0"),
        (64, 0, "A=64,B=0"),
        (1024, 0, "A=1024,B=0"),
        (1, 1024, "A=1,B=1024"),
        (1024, 1024, "A=1024,B=1024"),
    ] {
        let f = setup_two_tx_fixture(title);
        f.state.store().relax_sync_for_scale_seed();
        let subject = format!("user:{}", f.state.store().list_users().unwrap()[0].id);
        seed_submitted_history(
            f.state.store().as_ref(),
            f.dl_a,
            &subject,
            "hist-a",
            a_count,
            DownloadOwnershipState::Owned,
        );
        if b_count > 0 {
            seed_submitted_history(
                f.state.store().as_ref(),
                f.dl_b,
                &subject,
                "hist-b",
                b_count,
                DownloadOwnershipState::Owned,
            );
        }

        // Measure EXPLAIN QUERY PLAN & vm_steps BEFORE deletion retires rows (once SQL is known).
        if let Some(sql) = captured_sql.as_deref() {
            let (plan, vm_steps, fullscan) =
                measure_candidate_query_plan(f.state.store().as_ref(), sql, f.dl_a, None, 65);
            assert_eq!(
                fullscan, 0,
                "{label}: candidate query must do 0 fullscan steps, plan={plan:?}"
            );
            let joined = plan.join(" | ");
            assert!(
                joined.contains("download_ownership_unproven_idx"),
                "{label}: candidate query must use partial index download_ownership_unproven_idx, plan={plan:?}"
            );
            assert!(
                !joined.contains("USE TEMP B-TREE"),
                "{label}: candidate query must not require temp B-tree sort, plan={plan:?}"
            );
            vm_steps_by_count.push((a_count + b_count, vm_steps));
        }

        let (status, body, traced) = traced_delete_downloader(&f.state, &f.app, f.dl_a).await;
        assert_eq!(status, StatusCode::OK, "{label}: {body}");
        assert!(
            !f.tx_a.lock().unwrap().get_entered.load(Ordering::SeqCst),
            "{label}: zero unproven ops must not query remote downloader"
        );
        assert_eq!(
            traced.per_tag_selects, 0,
            "{label}: zero unproven ops must do 0 per-tag ownership queries, traced={traced:?}"
        );
        assert_eq!(
            traced.total_selects, 1,
            "{label}: zero unproven ops must execute exactly 1 candidate query, traced={traced:?}"
        );
        assert_eq!(
            traced.candidate_sqls.len(),
            1,
            "{label}: expected 1 candidate JOIN query, traced={traced:?}"
        );
        if captured_sql.is_none() {
            let sql = traced.candidate_sqls[0].clone();
            let (plan, vm_steps, fullscan) =
                measure_candidate_query_plan(f.state.store().as_ref(), &sql, f.dl_a, None, 65);
            assert_eq!(fullscan, 0, "{label}: fullscan={fullscan}, plan={plan:?}");
            let joined = plan.join(" | ");
            assert!(
                joined.contains("download_ownership_unproven_idx"),
                "{label}: plan={plan:?}"
            );
            assert!(
                !joined.contains("USE TEMP B-TREE"),
                "{label}: plan={plan:?}"
            );
            vm_steps_by_count.push((a_count + b_count, vm_steps));
            captured_sql = Some(sql);
        }
    }

    let baseline_steps = vm_steps_by_count[0].1;
    for (rows, steps) in &vm_steps_by_count {
        assert!(
            *steps <= baseline_steps + 64,
            "vm_steps must stay flat as completed history grows (rows={rows}, steps={steps}, baseline={baseline_steps}, all={vm_steps_by_count:?})"
        );
    }
}

#[tokio::test]
async fn delete_downloader_only_verifies_single_real_unproven_op_among_large_history() {
    let title = "ScaleUnproven.S01E01.1080p.WEB-DL";
    let f = setup_two_tx_fixture(title);
    f.state.store().relax_sync_for_scale_seed();
    let subject = format!("user:{}", f.state.store().list_users().unwrap()[0].id);
    let owned_a = seed_submitted_history(
        f.state.store().as_ref(),
        f.dl_a,
        &subject,
        "hist-a",
        1024,
        DownloadOwnershipState::Owned,
    );
    seed_submitted_history(
        f.state.store().as_ref(),
        f.dl_b,
        &subject,
        "hist-b",
        256,
        DownloadOwnershipState::Owned,
    );
    let unp = seed_submitted_history(
        f.state.store().as_ref(),
        f.dl_a,
        &subject,
        "unp-single",
        1,
        DownloadOwnershipState::Unproven,
    );
    let (unp_op_id, unp_tag, _) = &unp[0];

    // Fail remote torrent-get -> fail-closed 503 without scanning 1,024 owned rows.
    f.tx_a
        .lock()
        .unwrap()
        .fail_get_503
        .store(true, Ordering::SeqCst);
    let (st_fail, body_fail, traced_fail) =
        traced_delete_downloader(&f.state, &f.app, f.dl_a).await;
    assert_eq!(st_fail, StatusCode::SERVICE_UNAVAILABLE, "{body_fail}");
    assert_eq!(traced_fail.candidate_sqls.len(), 1, "{traced_fail:?}");
    assert!(
        traced_fail.per_tag_selects <= 2,
        "only the 1 real unproven op may be looked up by tag, got {traced_fail:?}"
    );

    // Recover remote -> DELETE succeeds; unproven settles to Deleted (unretired), owned retired.
    f.tx_a
        .lock()
        .unwrap()
        .fail_get_503
        .store(false, Ordering::SeqCst);
    let (st_ok, body_ok, traced_ok) = traced_delete_downloader(&f.state, &f.app, f.dl_a).await;
    assert_eq!(st_ok, StatusCode::OK, "{body_ok}");
    assert_eq!(traced_ok.candidate_sqls.len(), 1, "{traced_ok:?}");
    assert_eq!(
        traced_ok.per_tag_selects, 1,
        "exactly 1 per-tag ownership check for the 1 real unproven op: {traced_ok:?}"
    );
    assert_eq!(
        f.state
            .store()
            .get_download_ownership(f.dl_a, unp_tag)
            .unwrap()
            .unwrap()
            .ownership_state,
        DownloadOwnershipState::Deleted
    );
    assert!(
        f.state
            .store()
            .get_download_operation(unp_op_id)
            .unwrap()
            .unwrap()
            .downloader_retired_at
            .is_none(),
        "settled Deleted unproven op must not be marked retired"
    );
    assert!(
        f.state
            .store()
            .get_download_operation(&owned_a[0].0)
            .unwrap()
            .unwrap()
            .downloader_retired_at
            .is_some(),
        "completed Owned history op must be marked retired"
    );
}

#[tokio::test]
async fn delete_downloader_settles_multipage_unproven_ops_with_keyset_seek() {
    let title = "ScaleUnprovenMp.S01E01.1080p.WEB-DL";
    let f = setup_two_tx_fixture(title);
    f.state.store().relax_sync_for_scale_seed();
    let subject = format!("user:{}", f.state.store().list_users().unwrap()[0].id);
    seed_submitted_history(
        f.state.store().as_ref(),
        f.dl_a,
        &subject,
        "mp-owned-a",
        200,
        DownloadOwnershipState::Owned,
    );
    seed_submitted_history(
        f.state.store().as_ref(),
        f.dl_b,
        &subject,
        "mp-owned-b",
        200,
        DownloadOwnershipState::Owned,
    );
    let unproven = seed_submitted_history(
        f.state.store().as_ref(),
        f.dl_a,
        &subject,
        "mp-unp",
        70,
        DownloadOwnershipState::Unproven,
    );
    {
        let mut g = f.tx_a.lock().unwrap();
        for (idx, (_, tag, hash)) in unproven.iter().enumerate().skip(35) {
            let tid = (idx as i64) + 100;
            g.torrents.push((tid, hash.clone(), vec![tag.clone()]));
        }
    }

    let (st, body, traced) = traced_delete_downloader(&f.state, &f.app, f.dl_a).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        traced.candidate_sqls.len(),
        2,
        "70 unproven ops with page size 64 must issue exactly 2 candidate page queries: {traced:?}"
    );
    assert_eq!(
        traced.per_tag_selects, 70,
        "only the 70 real unproven ops may be looked up by tag: {traced:?}"
    );

    let page2_sql = &traced.candidate_sqls[1];
    let (plan2, _steps2, fullscan2) = measure_candidate_query_plan(
        f.state.store().as_ref(),
        page2_sql,
        f.dl_a,
        Some(&unproven[63].0),
        65,
    );
    assert_eq!(fullscan2, 0, "page-2 fullscan={fullscan2}, plan={plan2:?}");
    let joined2 = plan2.join(" | ");
    assert!(
        joined2.contains("download_ownership_unproven_idx"),
        "page-2 must seek download_ownership_unproven_idx: {plan2:?}"
    );
    assert!(
        !joined2.contains("USE TEMP B-TREE"),
        "page-2 must not sort with temp B-tree: {plan2:?}"
    );

    for (idx, (op_id, tag, _)) in unproven.iter().enumerate() {
        let op = f
            .state
            .store()
            .get_download_operation(op_id)
            .unwrap()
            .unwrap();
        let own = f
            .state
            .store()
            .get_download_ownership(f.dl_a, tag)
            .unwrap()
            .unwrap();
        if idx < 35 {
            assert_eq!(
                own.ownership_state,
                DownloadOwnershipState::Deleted,
                "absent unproven #{idx} must settle to Deleted"
            );
            assert!(
                op.downloader_retired_at.is_none(),
                "absent unproven #{idx} settled Deleted must stay unretired"
            );
        } else {
            assert!(
                op.downloader_retired_at.is_some(),
                "present unproven #{idx} settled Owned must be retired on delete"
            );
        }
    }
}
