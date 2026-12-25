use domain::{DownloaderId, SiteId, SubscribeId, Torrent};
use store::download_operations::*;
use store::{PendingDownload, Store};

use super::{accept_input, insert_subscribe};

#[allow(clippy::too_many_arguments)]
fn stage_manual_op(
    store: &Store,
    sub_id: SubscribeId,
    dl_id: DownloaderId,
    op_id: &str,
    enclosure: &str,
    title: &str,
    units: Vec<(Option<u32>, Option<u32>)>,
    replace_active: bool,
    now_utc: i64,
) -> Result<DownloadOperationRecord, store::StoreError> {
    let mut acc = accept_input(op_id, op_id, Some(sub_id), Some(dl_id));
    acc.source_kind = "manual".into();
    acc.enclosure = enclosure.into();
    acc.now_utc = now_utc;
    let op = store.accept_download_operation(&acc)?.operation;
    let seed = SubmittingPendingSeed {
        subscribe_id: sub_id,
        score: 100,
        pending: PendingDownload {
            torrent: Torrent {
                site_id: SiteId::new(),
                title: title.into(),
                enclosure: enclosure.into(),
                size_bytes: Some(4096),
                seeders: Some(10),
                free: false,
                free_2x: false,
                free_until: None,
                hr: None,
                imdb_id: None,
                id: None,
                leechers: None,
                snatched: None,
                upload_time: None,
                detail_url: None,
                category: None,
                poster_url: None,
            },
            release_override: None,
            downloader_id: Some(dl_id),
            submitted_at: Some(0),
        },
        info_hash: Some(format!("{op_id}-hash")),
        revive_rejected: true,
        pending_replacement: replace_active.then(|| {
            store
                .observe_pending_replacement(sub_id, enclosure)
                .unwrap()
        }),
        wanted_units: units,
    };
    store.transition_download_operation_with_pending(
        &TransitionDownloadOperationInput {
            operation_id: op.operation_id.clone(),
            expected_revision: op.revision,
            next_state: DownloadOperationState::Submitting,
            downloader_id: Some(dl_id),
            endpoint_fingerprint: Some("ep-1".into()),
            session_id: None,
            task_instance_id: None,
            submit_tags: None,
            requested_paused: Some(false),
            info_hash: Some(format!("{op_id}-hash")),
            bytes_digest: None,
            verified_bytes: None,
            outcome_code: None,
            error_message: None,
            submitted_at: None,
            now_utc,
        },
        Some(&seed),
        None,
    )
}

fn confirm_manual_op(store: &Store, op: &DownloadOperationRecord, now_utc: i64) {
    store
        .reconcile_download_operation(&ReconcileDownloadOperationInput {
            operation_id: op.operation_id.clone(),
            expected_revision: op.revision,
            resolved_state: DownloadOperationState::Submitted,
            info_hash: Some(format!("{}-hash", op.operation_id)),
            session_id: None,
            task_instance_id: None,
            outcome_code: None,
            error_message: None,
            ownership: None,
            boost_task_fact: None,
            settle_subscribe_pending: true,
            now_utc,
        })
        .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn settle_manual_op(
    store: &Store,
    sub_id: SubscribeId,
    dl_id: DownloaderId,
    op_id: &str,
    enclosure: &str,
    title: &str,
    units: Vec<(Option<u32>, Option<u32>)>,
    replace_active: bool,
    now_utc: i64,
) {
    let op = stage_manual_op(
        store,
        sub_id,
        dl_id,
        op_id,
        enclosure,
        title,
        units,
        replace_active,
        now_utc,
    )
    .unwrap();
    confirm_manual_op(store, &op, now_utc);
}

#[test]
fn same_second_consecutive_submissions_rollback_restores_prior_grab_and_preserves_later_writers() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Store::open(dir.path()).unwrap();
    let sub_id = SubscribeId::new();
    let dl_id = DownloaderId::new();
    insert_subscribe(&store, sub_id, None);
    let ts = 1_700_000_000;

    // 1) Op1 grabs S01E01 at ts, Op2 grabs S01E01 with a different enclosure at the EXACT same ts.
    settle_manual_op(
        &store,
        sub_id,
        dl_id,
        "op-same-sec-1",
        "https://pt.example/e1-v1.torrent",
        "Show.S01E01.1080p",
        vec![(Some(1), Some(1))],
        false,
        ts,
    );
    store
        .clear_operation_rollback_snapshots("op-same-sec-1")
        .unwrap();
    settle_manual_op(
        &store,
        sub_id,
        dl_id,
        "op-same-sec-2",
        "https://pt.example/e1-v2.torrent",
        "Show.S01E01.2160p",
        vec![(Some(1), Some(1))],
        false,
        ts,
    );
    store
        .delete_pending_for_operation(sub_id, "https://pt.example/e1-v2.torrent", "op-same-sec-2")
        .unwrap();
    let hist = store.load_wanted_history(sub_id).unwrap();
    let e1 = hist
        .get(&(Some(1), Some(1)))
        .expect("same-second rollback must restore op1 instead of deleting S01E01");
    assert_eq!(e1.grab_title.as_deref(), Some("Show.S01E01.1080p"));
    assert_eq!(e1.grabbed_at, Some(ts));

    // Repeat rollback is idempotent.
    store
        .delete_pending_for_operation(sub_id, "https://pt.example/e1-v2.torrent", "op-same-sec-2")
        .unwrap();
    assert_eq!(store.load_wanted_history(sub_id).unwrap(), hist);

    // 2) Auto-subscribe takeover after op3: late rollback of op3 must keep auto-subscribe's grab.
    settle_manual_op(
        &store,
        sub_id,
        dl_id,
        "op-same-sec-3",
        "https://pt.example/e1-v3.torrent",
        "Show.S01E01.WEB-DL",
        vec![(Some(1), Some(1))],
        false,
        ts,
    );
    store
        .record_wanted_grab(sub_id, Some(1), Some(1), "Show.S01E01.AUTO", ts)
        .unwrap();
    store
        .delete_pending_for_operation(sub_id, "https://pt.example/e1-v3.torrent", "op-same-sec-3")
        .unwrap();
    let after_auto = store.load_wanted_history(sub_id).unwrap();
    let e1_auto = after_auto.get(&(Some(1), Some(1))).unwrap();
    assert_eq!(e1_auto.grab_title.as_deref(), Some("Show.S01E01.AUTO"));
    assert_eq!(e1_auto.grabbed_at, Some(ts));

    // 3) Exclusively created S01E05 gets imported before rollback: rollback clears grab fields
    //    only and preserves imported_at (row is NOT deleted).
    settle_manual_op(
        &store,
        sub_id,
        dl_id,
        "op-same-sec-5",
        "https://pt.example/e5.torrent",
        "Show.S01E05.1080p",
        vec![(Some(1), Some(5))],
        false,
        ts,
    );
    store
        .mark_wanted_imported(sub_id, Some(1), Some(5), ts + 10)
        .unwrap();
    store
        .delete_pending_for_operation(sub_id, "https://pt.example/e5.torrent", "op-same-sec-5")
        .unwrap();
    let e5 = store
        .load_wanted_history(sub_id)
        .unwrap()
        .remove(&(Some(1), Some(5)))
        .expect("imported wanted row must be kept on rollback");
    assert_eq!(e5.grab_title, None);
    assert_eq!(e5.grabbed_at, None);
    assert_eq!(e5.imported_at, Some(ts + 10));

    // 4) Cross-second interleaved episodes: S01E01 at ts, S01E02 at ts+2, S01E01 v2 at ts+5 rolled
    //    back -> S01E01 restores its own prior grab_title (never bleeds S01E02's title).
    settle_manual_op(
        &store,
        sub_id,
        dl_id,
        "op-interleave-e2",
        "https://pt.example/e2.torrent",
        "Show.S01E02.1080p",
        vec![(Some(1), Some(2))],
        false,
        ts + 2,
    );
    store
        .clear_operation_rollback_snapshots("op-interleave-e2")
        .unwrap();
    settle_manual_op(
        &store,
        sub_id,
        dl_id,
        "op-interleave-e1-v2",
        "https://pt.example/e1-interleave-v2.torrent",
        "Show.S01E01.4K",
        vec![(Some(1), Some(1))],
        false,
        ts + 5,
    );
    store
        .delete_pending_for_operation(
            sub_id,
            "https://pt.example/e1-interleave-v2.torrent",
            "op-interleave-e1-v2",
        )
        .unwrap();
    let hist_cross = store.load_wanted_history(sub_id).unwrap();
    assert_eq!(
        hist_cross
            .get(&(Some(1), Some(1)))
            .unwrap()
            .grab_title
            .as_deref(),
        Some("Show.S01E01.AUTO")
    );
    assert_eq!(
        hist_cross.get(&(Some(1), Some(1))).unwrap().grabbed_at,
        Some(ts)
    );
    assert_eq!(
        hist_cross
            .get(&(Some(1), Some(2)))
            .unwrap()
            .grab_title
            .as_deref(),
        Some("Show.S01E02.1080p")
    );
    assert_eq!(
        hist_cross.get(&(Some(1), Some(2))).unwrap().grabbed_at,
        Some(ts + 2)
    );
}

#[test]
fn overlapping_rollbacks_restore_last_surviving_submission_in_either_order() {
    let enc = "https://pt.example/overlap.torrent";
    let (dl_a, dl_b, dl_c) = (
        DownloaderId::new(),
        DownloaderId::new(),
        DownloaderId::new(),
    );
    let (ts_a, ts_b, ts_c) = (1_700_000_100, 1_700_000_200, 1_700_000_300);

    // 1) A finalized, B & C overlap on same enclosure: both rollback orders (B->C and C->B) restore A.
    for (first_rb, second_rb, reopen_between) in [
        ("op-b", "op-c", false),
        ("op-c", "op-b", false),
        ("op-b", "op-c", true),
    ] {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let store = Store::open(dir.path()).unwrap();
        let sub_id = SubscribeId::new();
        insert_subscribe(&store, sub_id, None);
        settle_manual_op(
            &store,
            sub_id,
            dl_a,
            "op-a",
            enc,
            "Show.S01E01.A.1080p",
            vec![(Some(1), Some(1))],
            false,
            ts_a,
        );
        store.clear_operation_rollback_snapshots("op-a").unwrap();
        settle_manual_op(
            &store,
            sub_id,
            dl_b,
            "op-b",
            enc,
            "Show.S01E01.B.2160p",
            vec![(Some(1), Some(1))],
            true,
            ts_b,
        );
        settle_manual_op(
            &store,
            sub_id,
            dl_c,
            "op-c",
            enc,
            "Show.S01E01.C.REMUX",
            vec![(Some(1), Some(1))],
            true,
            ts_c,
        );

        store
            .delete_pending_for_operation(sub_id, enc, first_rb)
            .unwrap();
        let store = if reopen_between {
            drop(store);
            Store::open(dir.path()).unwrap()
        } else {
            store
        };
        store
            .delete_pending_for_operation(sub_id, enc, second_rb)
            .unwrap();
        // Repeat rollbacks must stay stable.
        store
            .delete_pending_for_operation(sub_id, enc, first_rb)
            .unwrap();
        store
            .delete_pending_for_operation(sub_id, enc, second_rb)
            .unwrap();

        let pending = store.load_pending(sub_id).unwrap();
        assert_eq!(
            pending.len(),
            1,
            "order {first_rb}->{second_rb} reopen={reopen_between}"
        );
        assert_eq!(pending[0].1.torrent.title, "Show.S01E01.A.1080p");
        assert_eq!(pending[0].1.downloader_id, Some(dl_a));
        assert_eq!(pending[0].1.submitted_at, Some(ts_a));
        let hashes = store.load_pending_info_hashes(sub_id).unwrap();
        assert_eq!(hashes.get(enc).map(String::as_str), Some("op-a-hash"));
        let hist = store.load_wanted_history(sub_id).unwrap();
        let e1 = hist.get(&(Some(1), Some(1))).unwrap();
        assert_eq!(e1.grab_title.as_deref(), Some("Show.S01E01.A.1080p"));
        assert_eq!(e1.grabbed_at, Some(ts_a));
    }

    // 2) Control: A did not exist -> B creates pending, C replaces B -> both orders leave queue & wanted empty.
    for (first_rb, second_rb) in [("op-b", "op-c"), ("op-c", "op-b")] {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let store = Store::open(dir.path()).unwrap();
        let sub_id = SubscribeId::new();
        insert_subscribe(&store, sub_id, None);
        settle_manual_op(
            &store,
            sub_id,
            dl_b,
            "op-b",
            enc,
            "Show.S01E01.B.2160p",
            vec![(Some(1), Some(1))],
            true,
            ts_b,
        );
        settle_manual_op(
            &store,
            sub_id,
            dl_c,
            "op-c",
            enc,
            "Show.S01E01.C.REMUX",
            vec![(Some(1), Some(1))],
            true,
            ts_c,
        );
        store
            .delete_pending_for_operation(sub_id, enc, first_rb)
            .unwrap();
        store
            .delete_pending_for_operation(sub_id, enc, second_rb)
            .unwrap();
        assert!(
            store.load_pending(sub_id).unwrap().is_empty(),
            "order {first_rb}->{second_rb}: queue must be empty when A did not exist"
        );
        assert!(
            store.load_wanted_history(sub_id).unwrap().is_empty(),
            "order {first_rb}->{second_rb}: wanted must be empty when A did not exist"
        );
    }

    // 3) Control: B & C use different enclosures covering same S01E01 -> both orders restore A.
    let (enc_a, enc_b, enc_c) = (
        "https://pt.example/diff-a.torrent",
        "https://pt.example/diff-b.torrent",
        "https://pt.example/diff-c.torrent",
    );
    for (first, second) in [
        ((enc_b, "op-b"), (enc_c, "op-c")),
        ((enc_c, "op-c"), (enc_b, "op-b")),
    ] {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let store = Store::open(dir.path()).unwrap();
        let sub_id = SubscribeId::new();
        insert_subscribe(&store, sub_id, None);
        settle_manual_op(
            &store,
            sub_id,
            dl_a,
            "op-a",
            enc_a,
            "Show.S01E01.A.1080p",
            vec![(Some(1), Some(1))],
            false,
            ts_a,
        );
        store.clear_operation_rollback_snapshots("op-a").unwrap();
        settle_manual_op(
            &store,
            sub_id,
            dl_b,
            "op-b",
            enc_b,
            "Show.S01E01.B.2160p",
            vec![(Some(1), Some(1))],
            true,
            ts_b,
        );
        settle_manual_op(
            &store,
            sub_id,
            dl_c,
            "op-c",
            enc_c,
            "Show.S01E01.C.REMUX",
            vec![(Some(1), Some(1))],
            true,
            ts_c,
        );
        store
            .delete_pending_for_operation(sub_id, first.0, first.1)
            .unwrap();
        store
            .delete_pending_for_operation(sub_id, second.0, second.1)
            .unwrap();
        let pending = store.load_pending(sub_id).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].1.torrent.enclosure, enc_a);
        let hist = store.load_wanted_history(sub_id).unwrap();
        let e1 = hist.get(&(Some(1), Some(1))).unwrap();
        assert_eq!(e1.grab_title.as_deref(), Some("Show.S01E01.A.1080p"));
        assert_eq!(e1.grabbed_at, Some(ts_a));
    }
}

#[test]
fn rolling_back_predecessor_preserves_staged_successor() {
    let enc = "https://pt.example/staged-succ.torrent";
    let (dl_a, dl_b, dl_c, dl_d) = (
        DownloaderId::new(),
        DownloaderId::new(),
        DownloaderId::new(),
        DownloaderId::new(),
    );
    let (ts_a, ts_b, ts_c, ts_d) = (1_700_001_000, 1_700_001_100, 1_700_001_200, 1_700_001_300);

    // 1) A finalized, B settled, C staged -> rollback B (once or twice, with optional reopen) -> confirm C.
    for (reopen, repeat_b_rb) in [(false, false), (true, false), (false, true)] {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let store = Store::open(dir.path()).unwrap();
        let sub_id = SubscribeId::new();
        insert_subscribe(&store, sub_id, None);
        settle_manual_op(
            &store,
            sub_id,
            dl_a,
            "op-a",
            enc,
            "Show.S01E01.A.1080p",
            vec![(Some(1), Some(1))],
            false,
            ts_a,
        );
        store.clear_operation_rollback_snapshots("op-a").unwrap();
        settle_manual_op(
            &store,
            sub_id,
            dl_b,
            "op-b",
            enc,
            "Show.S01E01.B.2160p",
            vec![(Some(1), Some(1))],
            true,
            ts_b,
        );
        let op_c = stage_manual_op(
            &store,
            sub_id,
            dl_c,
            "op-c",
            enc,
            "Show.S01E01.C.REMUX",
            vec![(Some(1), Some(1))],
            true,
            ts_c,
        )
        .unwrap();

        store
            .delete_pending_for_operation(sub_id, enc, "op-b")
            .unwrap();
        if repeat_b_rb {
            store
                .delete_pending_for_operation(sub_id, enc, "op-b")
                .unwrap();
        }
        let store = if reopen {
            drop(store);
            Store::open(dir.path()).unwrap()
        } else {
            store
        };
        confirm_manual_op(&store, &op_c, ts_c);

        let pending = store.load_pending(sub_id).unwrap();
        assert_eq!(pending.len(), 1, "reopen={reopen} repeat={repeat_b_rb}");
        assert_eq!(pending[0].1.torrent.title, "Show.S01E01.C.REMUX");
        assert_eq!(pending[0].1.downloader_id, Some(dl_c));
        assert_eq!(pending[0].1.submitted_at, Some(ts_c));
        assert_eq!(
            store
                .load_pending_info_hashes(sub_id)
                .unwrap()
                .get(enc)
                .map(String::as_str),
            Some("op-c-hash")
        );
        let e1 = store
            .load_wanted_history(sub_id)
            .unwrap()
            .remove(&(Some(1), Some(1)))
            .unwrap();
        assert_eq!(e1.grab_title.as_deref(), Some("Show.S01E01.C.REMUX"));
        assert_eq!(e1.grabbed_at, Some(ts_a));
    }

    assert_staged_successor_takes_removed_slot(enc, (dl_b, ts_b), (dl_c, ts_c));
    assert_staged_successor_preserves_independent_owner(
        enc,
        (dl_b, ts_b),
        (dl_c, ts_c),
        (dl_d, ts_d),
    );
}

fn assert_staged_successor_takes_removed_slot(
    enc: &str,
    (dl_b, ts_b): (DownloaderId, i64),
    (dl_c, ts_c): (DownloaderId, i64),
) {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Store::open(dir.path()).unwrap();
    let sub_id = SubscribeId::new();
    insert_subscribe(&store, sub_id, None);
    settle_manual_op(
        &store,
        sub_id,
        dl_b,
        "op-b",
        enc,
        "Show.S01E01.B.2160p",
        vec![(Some(1), Some(1))],
        false,
        ts_b,
    );
    let op_c = stage_manual_op(
        &store,
        sub_id,
        dl_c,
        "op-c",
        enc,
        "Show.S01E01.C.REMUX",
        vec![(Some(1), Some(1))],
        true,
        ts_c,
    )
    .unwrap();
    store
        .delete_pending_for_operation(sub_id, enc, "op-b")
        .unwrap();
    assert!(store.load_pending(sub_id).unwrap().is_empty());
    confirm_manual_op(&store, &op_c, ts_c);
    let pending = store.load_pending(sub_id).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].1.torrent.title, "Show.S01E01.C.REMUX");
    assert_eq!(pending[0].1.downloader_id, Some(dl_c));
    assert_eq!(
        store
            .load_pending_info_hashes(sub_id)
            .unwrap()
            .get(enc)
            .map(String::as_str),
        Some("op-c-hash")
    );
    let e1 = store
        .load_wanted_history(sub_id)
        .unwrap()
        .remove(&(Some(1), Some(1)))
        .unwrap();
    assert_eq!(e1.grab_title.as_deref(), Some("Show.S01E01.C.REMUX"));
    assert_eq!(e1.grabbed_at, Some(ts_c));
}

fn assert_staged_successor_preserves_independent_owner(
    enc: &str,
    (dl_b, ts_b): (DownloaderId, i64),
    (dl_c, ts_c): (DownloaderId, i64),
    (dl_d, ts_d): (DownloaderId, i64),
) {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let store = Store::open(dir.path()).unwrap();
    let sub_id = SubscribeId::new();
    insert_subscribe(&store, sub_id, None);
    settle_manual_op(
        &store,
        sub_id,
        dl_b,
        "op-b",
        enc,
        "Show.S01E01.B.2160p",
        vec![(Some(1), Some(1))],
        false,
        ts_b,
    );
    let op_c = stage_manual_op(
        &store,
        sub_id,
        dl_c,
        "op-c",
        enc,
        "Show.S01E01.C.REMUX",
        vec![(Some(1), Some(1))],
        true,
        ts_c,
    )
    .unwrap();
    store
        .delete_pending_for_operation(sub_id, enc, "op-b")
        .unwrap();
    let attempt_d = || {
        stage_manual_op(
            &store,
            sub_id,
            dl_d,
            "op-d",
            enc,
            "Show.S01E01.D.HDR",
            vec![(Some(1), Some(1))],
            false,
            ts_d,
        )
    };
    // C owns the outbound slot even though rollback removed B's visible row.
    assert!(matches!(
        attempt_d(),
        Err(store::StoreError::PendingAlreadyClaimed)
    ));
    let blocked_d = store.get_download_operation("op-d").unwrap().unwrap();
    assert_eq!(blocked_d.state, DownloadOperationState::Intent);
    assert!(store.load_pending(sub_id).unwrap().is_empty());
    assert!(store.load_wanted_history(sub_id).unwrap().is_empty());

    // Reproduce the historical on-disk overlap defensively, without relaxing
    // admission: save C's exact stale reservation and use normal Store
    // settlement to give D a real Confirmed operation and pending owner.
    store
        .with_writer(store::Db::Subscribe, |conn| {
            conn.execute_batch(
                "CREATE TEMP TABLE stale_c_stage AS
                     SELECT * FROM pending_download_staging WHERE operation_id = 'op-c';
                 DELETE FROM pending_download_staging WHERE operation_id = 'op-c';",
            )?;
            Ok(())
        })
        .unwrap();
    let op_d = attempt_d().unwrap();
    confirm_manual_op(&store, &op_d, ts_d);
    store
        .with_writer(store::Db::Subscribe, |conn| {
            conn.execute_batch(
                "INSERT INTO pending_download_staging SELECT * FROM stale_c_stage;
                 DROP TABLE stale_c_stage;",
            )?;
            Ok(())
        })
        .unwrap();
    confirm_manual_op(&store, &op_c, ts_c);
    let owners = store.pending_operation_owners(sub_id, "active").unwrap();
    assert_eq!(owners.get(enc), Some(&op_d.operation_id));
    let pending = store.load_pending(sub_id).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].1.torrent.title, "Show.S01E01.D.HDR");
    assert_eq!(pending[0].1.downloader_id, Some(dl_d));
    assert_eq!(
        store
            .load_pending_info_hashes(sub_id)
            .unwrap()
            .get(enc)
            .map(String::as_str),
        Some("op-d-hash")
    );
    let e1 = store
        .load_wanted_history(sub_id)
        .unwrap()
        .remove(&(Some(1), Some(1)))
        .unwrap();
    assert_eq!(e1.grab_title.as_deref(), Some("Show.S01E01.D.HDR"));
    assert_eq!(e1.grabbed_at, Some(ts_d));
}
