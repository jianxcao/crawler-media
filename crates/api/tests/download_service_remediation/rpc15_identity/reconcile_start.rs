use super::*;

#[tokio::test]
async fn rpc15_reconcile_completes_pending_start_and_respects_controls() {
    let (bytes, hash) = minimal_torrent_bytes("Rpc15.Reconcile.Start", 4096);
    let srv_t = StubHttpServer::start(bytes);
    let (tx, st) = start_rpc15_stub("sess-rec-start");

    let env = make_env(
        Arc::new(RecordingDownloader::new(
            tempfile::tempdir().unwrap().keep(),
        )),
        Some(net_guard::TargetPolicy::production().with_test_loopback_socket(srv_t.addr)),
    );
    let dl_id = DownloaderId::new();
    insert_tx_downloader(
        env.state.store().as_ref(),
        dl_id,
        &format!("{}/transmission/rpc", tx.url()),
        false,
    );
    let svc = ApiDownloadService::new(env.state.clone());
    let mut plan = default_plan(
        test_torrent(
            SiteId::new(),
            None,
            "Rpc15.Reconcile.Start",
            &srv_t.url("rs.torrent"),
        ),
        api::SubmissionPurpose::Manual,
    );
    plan.downloader_id = Some(dl_id);
    plan.paused = false;

    // 1. Fresh add creates ID 1, then pause it on remote and make torrent-start fail.
    assert!(matches!(
        svc.submit(plan.clone(), op_ctx("rpc15-rec-base"))
            .await
            .unwrap(),
        DownloadOutcome::Submitted { .. }
    ));
    {
        let mut g = st.lock().unwrap();
        g.torrents[0].status = 0;
        g.fail_start = true;
    }

    // 2. Repeat submit with paused=false -> Unknown, remote stays status=0.
    let ctx_start = op_ctx("rpc15-rec-start-op");
    let start_op_id = ctx_start.operation_id.to_string();
    assert!(matches!(
        svc.submit(plan.clone(), ctx_start.clone()).await.unwrap(),
        DownloadOutcome::Unknown { .. }
    ));
    assert_eq!(st.lock().unwrap().torrents[0].status, 0);

    // 3. Persistent RPC failure keeps op Unknown and task paused.
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    assert_eq!(
        env.state
            .store()
            .get_download_operation(&start_op_id)
            .unwrap()
            .unwrap()
            .state,
        DownloadOperationState::Unknown
    );
    assert_eq!(st.lock().unwrap().torrents[0].status, 0);

    // 4. Service recovers -> reconcile resumes verified ID 1 in pinned session, confirms status=4, settles Submitted.
    {
        let mut g = st.lock().unwrap();
        g.fail_start = false;
        g.start_calls.clear();
    }
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    assert_eq!(
        env.state
            .store()
            .get_download_operation(&start_op_id)
            .unwrap()
            .unwrap()
            .state,
        DownloadOperationState::Submitted
    );
    assert_eq!(
        st.lock().unwrap().torrents[0].status,
        4,
        "reconcile must resume paused task before settling Submitted"
    );
    assert_eq!(
        st.lock().unwrap().start_calls,
        vec![(Some("sess-rec-start".to_string()), vec![1])]
    );

    // 5. Control: user manually pauses task after terminal Submitted -> replaying op must NOT resume it.
    {
        let mut g = st.lock().unwrap();
        g.torrents[0].status = 0;
        g.start_calls.clear();
    }
    assert!(matches!(
        svc.submit(plan.clone(), ctx_start).await.unwrap(),
        DownloadOutcome::Submitted { .. }
    ));
    assert_eq!(st.lock().unwrap().torrents[0].status, 0);
    assert!(st.lock().unwrap().start_calls.is_empty());

    // 6. Control: start already took effect on remote (status=4) -> recovery only reads back, zero start calls.
    {
        let mut g = st.lock().unwrap();
        g.torrents[0].status = 0;
        g.fail_start = true;
    }
    let ctx_already = op_ctx("rpc15-rec-already-started");
    let already_id = ctx_already.operation_id.to_string();
    assert!(matches!(
        svc.submit(plan.clone(), ctx_already).await.unwrap(),
        DownloadOutcome::Unknown { .. }
    ));
    {
        let mut g = st.lock().unwrap();
        g.fail_start = false;
        g.start_calls.clear();
        g.torrents[0].status = 4;
    }
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    assert_eq!(
        env.state
            .store()
            .get_download_operation(&already_id)
            .unwrap()
            .unwrap()
            .state,
        DownloadOperationState::Submitted
    );
    assert!(st.lock().unwrap().start_calls.is_empty());

    // 7. Control: replaced ID 2 (paused) must be rejected and NEVER resumed during recovery.
    {
        let mut g = st.lock().unwrap();
        g.torrents[0].status = 0;
        g.fail_start = true;
    }
    let ctx_rep = op_ctx("rpc15-rec-replaced");
    let rep_id = ctx_rep.operation_id.to_string();
    assert!(matches!(
        svc.submit(plan, ctx_rep).await.unwrap(),
        DownloadOutcome::Unknown { .. }
    ));
    {
        let mut g = st.lock().unwrap();
        g.fail_start = false;
        g.start_calls.clear();
        g.torrents = vec![Rpc15Torrent {
            id: 2,
            hash,
            status: 0,
            error: 0,
        }];
    }
    api::recover_plugin_startup_for_test(&env.state).unwrap();
    assert_eq!(
        env.state
            .store()
            .get_download_operation(&rep_id)
            .unwrap()
            .unwrap()
            .state,
        DownloadOperationState::Rejected
    );
    assert_eq!(st.lock().unwrap().torrents[0].status, 0);
    assert!(st.lock().unwrap().start_calls.is_empty());
}
