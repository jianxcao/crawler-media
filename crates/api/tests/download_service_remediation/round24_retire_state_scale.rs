//! Round 24 Item 5 TDD: pre-delete `Submitting`/`Unknown` queries must use
//! partial index `download_operations_dl_state_op_idx` with keyset pagination
//! so another downloader's completed history causes 0 fullscan steps and flat `vm_steps`.

use std::sync::atomic::Ordering;

use axum::http::StatusCode;
use domain::DownloaderId;
use parking_lot::Mutex;
use serde_json::Value;
use store::{
    AcceptDownloadOperationInput, DownloadOperationState, DownloadOwnershipState,
    TransitionDownloadOperationInput,
};
use tower::ServiceExt;

use super::super::super::plugin_http_support::{TOKEN, req_json};
use super::super::read_json;
use super::super::round22_pre_delete_reconcile::setup_two_tx_fixture;
use super::{SQL_TRACE_LOCK, seed_submitted_history};

static PROFILED_OP_SQLS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn observe_profile_op_sql(ev: rusqlite::trace::TraceEvent<'_>) {
    let rusqlite::trace::TraceEvent::Profile(stmt, _) = ev else {
        return;
    };
    let raw = stmt.sql().to_string();
    let upper = raw.to_ascii_uppercase();
    if upper.contains("SELECT")
        && upper.contains("FROM DOWNLOAD_OPERATIONS")
        && !upper.contains("DOWNLOAD_OWNERSHIP")
    {
        PROFILED_OP_SQLS.lock().push(raw);
    }
}

async fn profiled_delete_downloader(
    state: &api::ApiState,
    app: &axum::Router,
    dl_id: DownloaderId,
) -> (StatusCode, Value, Vec<String>) {
    let _guard = SQL_TRACE_LOCK.lock().await;
    PROFILED_OP_SQLS.lock().clear();

    state
        .store()
        .with_read(store::Db::Subscribe, |conn| {
            conn.trace_v2(
                rusqlite::trace::TraceEventCodes::SQLITE_TRACE_PROFILE,
                Some(observe_profile_op_sql),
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

    let sqls = PROFILED_OP_SQLS.lock().clone();
    (status, body, sqls)
}

fn seed_unresolved_ops(
    store: &api::Store,
    dl_id: DownloaderId,
    subject: &str,
    prefix: &str,
    count: usize,
    target_state: DownloadOperationState,
) -> Vec<(String, String, String)> {
    let mut seeded = Vec::with_capacity(count);
    for i in 0..count {
        let op_id = format!("{prefix}-op-{i:05}");
        let tag = format!("cm-op:{prefix}-{i:05}");
        let hash = format!("f{i:039x}");
        let now = 1_700_000_000 + i as i64;
        let accepted = store
            .accept_download_operation(&AcceptDownloadOperationInput {
                operation_id: op_id.clone(),
                idempotency_key: format!("manual-http:{prefix}-k-{i:05}"),
                source_kind: "manual".into(),
                subscribe_id: None,
                plugin_id: None,
                subject: subject.to_string(),
                cause_id: format!("cause-{prefix}-{i:05}"),
                site_id: None,
                downloader_id: Some(dl_id),
                endpoint_fingerprint: None,
                enclosure: format!("http://127.0.0.1/{prefix}-{i:05}.torrent"),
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
        if target_state == DownloadOperationState::Unknown {
            store
                .transition_download_operation(&TransitionDownloadOperationInput {
                    operation_id: op_id.clone(),
                    expected_revision: submitting.revision,
                    next_state: DownloadOperationState::Unknown,
                    downloader_id: Some(dl_id),
                    endpoint_fingerprint: None,
                    session_id: None,
                    task_instance_id: None,
                    submit_tags: None,
                    requested_paused: Some(false),
                    info_hash: Some(hash.clone()),
                    bytes_digest: Some(format!("sha256:{prefix}-{i:05}")),
                    verified_bytes: Some(4096),
                    outcome_code: Some("ambiguous_submit".into()),
                    error_message: Some("rpc dropped".into()),
                    submitted_at: None,
                    now_utc: now,
                })
                .unwrap();
        }
        seeded.push((op_id, tag, hash));
    }
    seeded
}

fn measure_pre_delete_op_sql(
    store: &api::Store,
    sql: &str,
    dl_id: DownloaderId,
    state: &str,
    after: Option<&str>,
    limit: i64,
) -> (Vec<String>, i32, i32) {
    let dl_str = dl_id.to_string();
    store
        .with_read(store::Db::Subscribe, |conn| {
            let params_owned: Vec<rusqlite::types::Value> = if let Some(cursor) = after {
                vec![
                    rusqlite::types::Value::Text(dl_str.clone()),
                    rusqlite::types::Value::Text(state.to_string()),
                    rusqlite::types::Value::Text(cursor.to_string()),
                    rusqlite::types::Value::Integer(limit),
                ]
            } else {
                vec![
                    rusqlite::types::Value::Text(dl_str.clone()),
                    rusqlite::types::Value::Text(state.to_string()),
                    rusqlite::types::Value::Integer(limit),
                ]
            };
            let refs: Vec<&dyn rusqlite::ToSql> = params_owned
                .iter()
                .map(|v| v as &dyn rusqlite::ToSql)
                .collect();
            let mut eqp = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
            let plan: Vec<String> = eqp
                .query_map(refs.as_slice(), |row| row.get::<_, String>(3))?
                .collect::<Result<Vec<_>, _>>()?;
            let mut stmt = conn.prepare(sql)?;
            let mut rows = stmt.query(refs.as_slice())?;
            while rows.next()?.is_some() {}
            drop(rows);
            Ok((
                plan,
                stmt.get_status(rusqlite::StatementStatus::VmStep),
                stmt.get_status(rusqlite::StatementStatus::FullscanStep),
            ))
        })
        .unwrap()
}

async fn assert_flat_vm_steps_across_other_downloader_history(title: &str) {
    let mut submitting_steps: Vec<(usize, i32)> = Vec::new();
    let mut unknown_steps: Vec<(usize, i32)> = Vec::new();

    for b_count in [1usize, 64, 1024] {
        let f = setup_two_tx_fixture(title);
        f.state.store().relax_sync_for_scale_seed();
        let subject = format!("user:{}", f.state.store().list_users().unwrap()[0].id);
        seed_submitted_history(
            f.state.store().as_ref(),
            f.dl_b,
            &subject,
            "r24-other-b",
            b_count,
            DownloadOwnershipState::Owned,
        );

        let (st, body, sqls) = profiled_delete_downloader(&f.state, &f.app, f.dl_a).await;
        assert_eq!(st, StatusCode::OK, "b_count={b_count}: {body}");
        assert!(!f.tx_a.lock().unwrap().get_entered.load(Ordering::SeqCst));
        assert_eq!(
            sqls.len(),
            2,
            "b_count={b_count}: expected 2 pre-delete state queries, got {sqls:?}"
        );
        for (idx, (state_name, bucket)) in [
            ("submitting", &mut submitting_steps),
            ("unknown", &mut unknown_steps),
        ]
        .into_iter()
        .enumerate()
        {
            let (plan, vm_steps, fullscan) = measure_pre_delete_op_sql(
                f.state.store().as_ref(),
                &sqls[idx],
                f.dl_a,
                state_name,
                None,
                65,
            );
            assert_eq!(
                fullscan, 0,
                "b_count={b_count} {state_name}: fullscan={fullscan}, plan={plan:?}"
            );
            let joined = plan.join(" | ");
            assert!(
                joined.contains("download_operations_dl_state_op_idx"),
                "b_count={b_count} {state_name}: must use partial index, plan={plan:?}"
            );
            assert!(
                !joined.contains("USE TEMP B-TREE"),
                "b_count={b_count} {state_name}: must not temp-sort, plan={plan:?}"
            );
            bucket.push((b_count, vm_steps));
        }
    }
    for (label, series) in [
        ("submitting", &submitting_steps),
        ("unknown", &unknown_steps),
    ] {
        let base = series[0].1;
        for (rows, steps) in series {
            assert!(
                *steps <= base + 64,
                "{label} vm_steps grew with B history: rows={rows}, steps={steps}, base={base}, all={series:?}"
            );
        }
    }
}

async fn assert_multipage_submitting_unknown_and_unverifiable_blocks_retire(title: &str) {
    let f = setup_two_tx_fixture(title);
    f.state.store().relax_sync_for_scale_seed();
    let subject = format!("user:{}", f.state.store().list_users().unwrap()[0].id);
    seed_submitted_history(
        f.state.store().as_ref(),
        f.dl_b,
        &subject,
        "r24-mp-b",
        200,
        DownloadOwnershipState::Owned,
    );
    let sub_ops = seed_unresolved_ops(
        f.state.store().as_ref(),
        f.dl_a,
        &subject,
        "r24-sub-a",
        70,
        DownloadOperationState::Submitting,
    );
    let unk_ops = seed_unresolved_ops(
        f.state.store().as_ref(),
        f.dl_a,
        &subject,
        "r24-unk-a",
        5,
        DownloadOperationState::Unknown,
    );
    {
        let mut g = f.tx_a.lock().unwrap();
        for (idx, (_, tag, hash)) in sub_ops.iter().enumerate().skip(35) {
            g.torrents
                .push(((idx as i64) + 500, hash.clone(), vec![tag.clone()]));
        }
    }

    f.tx_a
        .lock()
        .unwrap()
        .fail_get_503
        .store(true, Ordering::SeqCst);
    let (st_fail, body_fail, _) = profiled_delete_downloader(&f.state, &f.app, f.dl_a).await;
    assert_eq!(st_fail, StatusCode::SERVICE_UNAVAILABLE, "{body_fail}");
    assert!(f.state.store().get_downloader(f.dl_a).unwrap().is_some());

    f.tx_a
        .lock()
        .unwrap()
        .fail_get_503
        .store(false, Ordering::SeqCst);
    let (st_ok, body_ok, sqls_ok) = profiled_delete_downloader(&f.state, &f.app, f.dl_a).await;
    assert_eq!(st_ok, StatusCode::OK, "{body_ok}");
    assert!(f.state.store().get_downloader(f.dl_a).unwrap().is_none());
    let page2_sql = sqls_ok
        .iter()
        .find(|s| s.contains("operation_id >"))
        .expect("expected page-2 cursor SQL for 70 Submitting ops");
    let (plan2, _, fullscan2) = measure_pre_delete_op_sql(
        f.state.store().as_ref(),
        page2_sql,
        f.dl_a,
        "submitting",
        Some(&sub_ops[63].0),
        65,
    );
    assert_eq!(fullscan2, 0, "page-2 fullscan={fullscan2}, plan={plan2:?}");
    assert!(
        plan2
            .join(" | ")
            .contains("download_operations_dl_state_op_idx")
    );

    for (idx, (op_id, _, _)) in sub_ops.iter().enumerate() {
        let op = f
            .state
            .store()
            .get_download_operation(op_id)
            .unwrap()
            .unwrap();
        if idx < 35 {
            assert_eq!(op.state, DownloadOperationState::Failed, "sub #{idx}");
        } else {
            assert_eq!(op.state, DownloadOperationState::Submitted, "sub #{idx}");
            assert!(op.downloader_retired_at.is_some(), "sub #{idx} retired");
        }
    }
    for (op_id, _, _) in &unk_ops {
        let op = f
            .state
            .store()
            .get_download_operation(op_id)
            .unwrap()
            .unwrap();
        assert_eq!(op.state, DownloadOperationState::Failed);
    }
}

#[tokio::test]
async fn round24_retire_skips_other_downloaders_history() {
    let title = "RetireScale.S01E01.1080p.WEB-DL";
    assert_flat_vm_steps_across_other_downloader_history(title).await;
    assert_multipage_submitting_unknown_and_unverifiable_blocks_retire(title).await;
}
