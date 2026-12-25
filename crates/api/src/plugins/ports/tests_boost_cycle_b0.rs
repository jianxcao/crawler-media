use super::*;

fn enable_budget_cleanup_grants(env: &mut BoostHookTestEnv) {
    let store = env.state.store();
    let dl_dir = env._dir.path().join("dl");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let dl_path_maps = vec![downloader::PathMap::new(dl_dir.to_str().unwrap(), &dl_dir)];
    store
        .mutate_downloader(env.dl_id, false, |row| {
            row.path_maps = dl_path_maps;
            Ok(())
        })
        .unwrap();
    let mut cur = store
        .get_plugin(&env.boost_self.plugin_id)
        .unwrap()
        .unwrap();
    let dis = store
        .begin_plugin_lifecycle(&cur.plugin_id, cur.revision, uuid::Uuid::new_v4(), false)
        .unwrap();
    cur = store
        .finalize_plugin_lifecycle(&store::plugins::PluginLifecycleObservation {
            plugin_id: dis.plugin_id,
            operation_id: dis.active_operation_id.unwrap(),
            revision: dis.revision,
            generation: dis.generation,
            workers_exited: true,
            unknown_effects_reconciled: true,
            validation_succeeded: true,
        })
        .unwrap();
    let grants = [
        "kv",
        "read:sites",
        "read:downloads",
        "read:boost",
        "command:boost.run",
        "command:indexer.search",
        "command:downloader.add",
        "command:downloader.delete-task",
        "command:downloader.prepare-cleanup",
        "command:downloader.delete-files",
        "hooks:download.before",
    ]
    .into_iter()
    .map(|cap| PluginGrant {
        capability: cap.into(),
        scope: PluginGrantScope::Global,
        sensitive: cap == "command:downloader.delete-files",
    })
    .collect::<Vec<_>>();
    let updated = store
        .replace_plugin_grants(&cur.plugin_id, &cur.package_hash, cur.revision, &grants)
        .unwrap();
    let en = store
        .begin_plugin_lifecycle(
            &updated.plugin_id,
            updated.revision,
            uuid::Uuid::new_v4(),
            true,
        )
        .unwrap();
    env.boost_self = store
        .finalize_plugin_lifecycle(&store::plugins::PluginLifecycleObservation {
            plugin_id: en.plugin_id,
            operation_id: en.active_operation_id.unwrap(),
            revision: en.revision,
            generation: en.generation,
            workers_exited: true,
            unknown_effects_reconciled: true,
            validation_succeeded: true,
        })
        .unwrap();
}

fn seed_budget_candidate(
    env: &BoostHookTestEnv,
    tag: &str,
    name: &str,
    file: &std::path::Path,
    speed: u64,
    now: i64,
) -> (String, String) {
    let store = env.state.store();
    let bytes = minimal_bencoded_torrent(name, 4096);
    let hash = downloader::torrent_info_hash(&bytes).unwrap();
    use downloader::Downloader;
    env.dl
        .submit_verified(
            &downloader::SubmitPayload::TorrentBytes {
                bytes,
                bytes_digest: format!("d-{tag}"),
                info_hash: hash.clone(),
            },
            &downloader::SubmitOptions {
                ownership_tag: tag.into(),
                ..Default::default()
            },
        )
        .unwrap();
    env.dl.set_task_files(&hash, vec![file.to_path_buf()], 4096);
    env.dl.set_task_metrics(
        &hash,
        downloader::MemoryTaskMetrics {
            progress: 1.0,
            upload_speed: speed,
            added_at: Some(now - 900),
            ..Default::default()
        },
    );
    let op_id = format!("op-{tag}");
    store
        .accept_download_operation(&store::AcceptDownloadOperationInput {
            operation_id: op_id.clone(),
            idempotency_key: format!("ik-{tag}"),
            source_kind: "boost".into(),
            subscribe_id: None,
            plugin_id: Some(env.boost_self.plugin_id.clone()),
            subject: env.boost_self.plugin_id.clone(),
            cause_id: "seed".into(),
            site_id: Some(env.site_id),
            downloader_id: Some(env.dl_id),
            endpoint_fingerprint: Some("memory|memory".into()),
            enclosure: format!("http://{}/{name}.torrent", env.srv.addr),
            ownership_tag: tag.into(),
            info_hash: Some(hash.clone()),
            bytes_digest: Some(format!("d-{tag}")),
            verified_bytes: Some(4096),
            request_digest: format!("r-{tag}"),
            now_utc: now,
        })
        .unwrap();
    store
        .record_download_ownership(&store::RecordDownloadOwnershipInput {
            downloader_id: env.dl_id,
            ownership_tag: tag.into(),
            info_hash: Some(hash.clone()),
            operation_id: op_id,
            subscribe_id: None,
            plugin_id: Some(env.boost_self.plugin_id.clone()),
            subject: env.boost_self.plugin_id.clone(),
            site_id: Some(env.site_id),
            enclosure: format!("http://{}/{name}.torrent", env.srv.addr),
            ownership_state: store::DownloadOwnershipState::Owned,
            provenance_kind: store::DownloadProvenanceKind::CreatedFresh,
            verified_bytes: Some(4096),
            bytes_digest: Some(format!("d-{tag}")),
            endpoint_fingerprint: Some("memory|memory".into()),
            session_id: None,
            task_instance_id: None,
            fresh_creation_proof: None,
            now_utc: now,
        })
        .unwrap();
    let tf = store
        .upsert_boost_task_fact(&store::UpsertBoostTaskFactInput {
            task_fact_id: format!("tf-{tag}"),
            plugin_id: env.boost_self.plugin_id.clone(),
            quota_key: format!("{}:{}", env.boost_self.plugin_id, env.dl_id),
            downloader_id: env.dl_id,
            ownership_tag: tag.into(),
            info_hash: hash.clone(),
            site_id: Some(env.site_id),
            state: store::BoostTaskState::Seeding,
            occupied_bytes: 4096,
            retained_bytes: 0,
            hr_active: Some(false),
            hr_until: None,
            hold_until: None,
            free_until: None,
            protection_state: store::BoostProtectionState::Eligible,
            protection_reason: None,
            observed_at: now,
            expected_revision: None,
            now_utc: now,
        })
        .unwrap();
    (tf.task_fact_id, hash)
}

#[test]
fn review_b0_guest_budget_halts_subsequent_actions() {
    let mut env = setup_boost_hook_env();
    enable_budget_cleanup_grants(&mut env);
    let ports = env.state.plugins().ports();
    let mut inv = Invocation::new(env.boost_self.plugin_id.clone(), Duration::from_secs(10));
    inv.generation = u64::try_from(env.boost_self.generation).unwrap();
    inv.role = GuestRole::Task;
    let _g = ports.begin_invocation(&inv).unwrap();
    let _ts = ports.register_task_state(inv.id().to_string(), env.state.clone());

    let store = env.state.store();
    let now = crate::job_loop::unix_now();
    let file1 = env._dir.path().join("dl").join("one.mkv");
    let file2 = env._dir.path().join("dl").join("two.mkv");
    std::fs::write(&file1, vec![1; 4096]).unwrap();
    std::fs::write(&file2, vec![2; 4096]).unwrap();
    let (tid1, hash1) = seed_budget_candidate(&env, "cand-1", "One.mkv", &file1, 1, now);
    let (_tid2, hash2) = seed_budget_candidate(&env, "cand-2", "Two.mkv", &file2, 100, now);

    // Record a prior successful last_cycle KV summary before the failing run.
    let auth = store
        .issue_plugin_state_authority(&env.boost_self, None)
        .unwrap();
    let prev_kv = br#"{"added":99,"evicted_tasks":0}"#;
    store
        .plugin_state_put(
            &auth,
            store::plugins::PluginStateKind::Kv,
            "last_cycle",
            prev_kv,
            0,
        )
        .unwrap();

    let db = rusqlite::Connection::open(store.data_dir().join("subscribe.db")).unwrap();
    db.execute_batch("CREATE TRIGGER fail_retained BEFORE UPDATE OF state ON boost_task_facts WHEN NEW.state='retained_only' BEGIN SELECT RAISE(ABORT,'fixture: write unavailable'); END;").unwrap();

    let cfg_json = serde_json::json!({
        "dry_run": false,
        "hold_days": 0,
        "downloader_id": env.dl_id.to_string(),
        "sites": [env.site_id.to_string()],
        "categories": ["tv"],
        "free_mode": "free",
        "exclude_hr": true,
        "budget_bytes": 8192,
        "watermark_low_bytes": 0,
        "dynamic_delete": true,
        "auto_cleanup_files": false,
    })
    .to_string();
    let out = {
        let _guest = plugin_api::GuestExecutionGuard::enter();
        ports.boost_run_cycle(&inv, &cfg_json)
    };
    assert!(
        matches!(&out, Err(e) if e.code == plugin_api::ErrorCode::UnknownOutcome),
        "{out:?}"
    );
    use downloader::Downloader;
    assert!(env.dl.task_files_by_hash(&hash1).unwrap().is_none());
    assert!(
        env.dl.task_files_by_hash(&hash2).unwrap().is_some(),
        "second candidate must remain live when first delete is unresolved"
    );
    assert_eq!(
        env.dl.submitted().len(),
        2,
        "no new candidate may be submitted after unresolved delete"
    );
    let after_kv = store
        .plugin_state_get(&auth, store::plugins::PluginStateKind::Kv, "last_cycle")
        .unwrap()
        .unwrap();
    assert_eq!(
        after_kv.value.as_bytes(),
        prev_kv,
        "previous KV summary must not be overwritten"
    );

    db.execute_batch("DROP TRIGGER fail_retained").unwrap();
    let snap = store
        .get_boost_snapshot_for_plugin(&env.boost_self.plugin_id, &[], &[env.dl_id])
        .unwrap();
    crate::plugins::boost::cycle_sync::sync_live_task_facts(
        &env.state,
        env.dl_id,
        &snap.tasks,
        now + 10,
    );
    let settled = store.get_boost_task_fact(&tid1).unwrap().unwrap();
    assert_eq!(settled.state, store::BoostTaskState::RetainedOnly);
    let snap2 = store
        .get_boost_snapshot_for_plugin(&env.boost_self.plugin_id, &[], &[env.dl_id])
        .unwrap();
    crate::plugins::boost::cycle_sync::sync_live_task_facts(
        &env.state,
        env.dl_id,
        &snap2.tasks,
        now + 20,
    );
    let settled2 = store.get_boost_task_fact(&tid1).unwrap().unwrap();
    assert_eq!(settled2.state, store::BoostTaskState::RetainedOnly);
    assert_eq!(settled2.revision, settled.revision);
}
