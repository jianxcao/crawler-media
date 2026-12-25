#[path = "probe_retry_support.rs"]
mod support;

use api::probe_manager::policy::{ProbeRequestOrigin, ProbeRequestResult};
use support::ProbeScenario;

#[tokio::test]
async fn missing_outro_skips_metadata_and_preserves_intro() {
    let mut s = ProbeScenario::cached_season();
    s.missing_outro(8);
    s.fail_next_outro(8, "HTTP error 403 Forbidden");
    assert!(matches!(
        s.request(8, ProbeRequestOrigin::Detail),
        ProbeRequestResult::Queued { .. }
    ));
    s.drain().await;
    assert_eq!(s.metadata_reads(8), 0);
    assert_eq!(s.intro_reads(8), 0);
    assert_eq!(s.outro_reads(8), 1);
    assert_eq!(s.fingerprint_job_status(8), "partial");
}

#[tokio::test]
async fn queries_cannot_bypass_outro_retry_deadline() {
    let mut s = ProbeScenario::cached_season();
    s.set_time_ms(1_000_000);
    s.missing_outro(8);
    s.fail_next_outro(8, "HTTP error 403 Forbidden");
    s.request(8, ProbeRequestOrigin::Detail);
    s.drain().await;
    for _ in 0..20 {
        assert_eq!(
            s.request(8, ProbeRequestOrigin::Detail),
            ProbeRequestResult::Waiting {
                next_retry_at_ms: 1_060_000
            }
        );
    }
    s.reopen().await;
    s.set_time_ms(1_059_999);
    assert_eq!(s.dispatch_due(), 0);
    s.set_time_ms(1_060_000);
    assert_eq!(s.dispatch_due(), 1);
    s.drain().await;
    assert_eq!(s.metadata_reads(8), 0);
    assert_eq!(s.intro_reads(8), 0);
    assert_eq!(s.outro_reads(8), 2);
}

#[tokio::test]
async fn fifth_failure_exhausts_automatic_retries() {
    let mut s = ProbeScenario::cached_season();
    s.set_time_ms(1_000_000);
    s.missing_outro(8);
    s.fail_next_outro(8, "HTTP error 403 Forbidden");
    s.request(8, ProbeRequestOrigin::Detail);
    s.drain().await;
    let deadlines = [1_060_000, 1_360_000, 2_260_000, 5_860_000];
    for deadline in deadlines {
        s.set_time_ms(deadline);
        assert_eq!(s.dispatch_due(), 1);
        s.drain().await;
    }
    s.set_time_ms(i64::MAX / 4);
    assert_eq!(s.dispatch_due(), 0);
    assert_eq!(
        s.request(8, ProbeRequestOrigin::Detail),
        ProbeRequestResult::Exhausted
    );
    assert_eq!(s.outro_reads(8), 5);
}

#[tokio::test]
async fn repeated_outro_failure_does_not_recompare_season() {
    let mut s = ProbeScenario::cached_season();
    s.set_time_ms(1_000_000);
    s.missing_outro(8);
    s.fail_next_outro(8, "HTTP error 403 Forbidden");
    s.request(8, ProbeRequestOrigin::Detail);
    s.drain().await;
    let after_first = s.comparison_runs();
    s.set_time_ms(1_060_000);
    assert_eq!(s.dispatch_due(), 1);
    s.drain().await;
    assert_eq!(s.comparison_runs(), after_first);
}

#[tokio::test]
async fn disabled_master_switch_blocks_fingerprint() {
    let mut s = ProbeScenario::cached_season();
    s.set_intro_settings(false, true);
    s.missing_outro(8);
    assert_eq!(
        s.request(8, ProbeRequestOrigin::Detail),
        ProbeRequestResult::Complete
    );
    assert_eq!(s.dispatch_due(), 0);
    assert_eq!(s.outro_reads(8), 0);
}

#[tokio::test]
async fn delete_restore_retries_only_missing_episode_stage() {
    let mut s = ProbeScenario::cached_season();
    s.set_time_ms(1_000_000);
    s.missing_outro(8);
    s.fail_next_outro(8, "HTTP error 403 Forbidden");
    s.request(8, ProbeRequestOrigin::Detail);
    s.drain().await;
    for episode in 1..=7 {
        assert_eq!(s.metadata_reads(episode), 0);
        assert_eq!(s.intro_reads(episode), 0);
        assert_eq!(s.outro_reads(episode), 0);
    }
    assert_eq!(s.metadata_reads(8), 0);
    assert_eq!(s.intro_reads(8), 0);
    assert_eq!(s.outro_reads(8), 1);
    assert_eq!(s.fingerprint_job_status(8), "partial");
    for _ in 0..20 {
        assert!(matches!(
            s.request(8, ProbeRequestOrigin::Detail),
            ProbeRequestResult::Waiting { .. }
        ));
    }
    s.reopen().await;
    s.set_time_ms(1_060_000);
    *s.engine.outro_error.lock() = None;
    assert_eq!(s.dispatch_due(), 1);
    s.drain().await;
    assert_eq!(s.outro_reads(8), 2);
    assert_eq!(s.fingerprint_job_status(8), "succeeded");
}

#[tokio::test]
async fn cached_complete_episode_creates_no_job() {
    let s = ProbeScenario::cached_season();
    assert_eq!(
        s.request(1, ProbeRequestOrigin::Detail),
        ProbeRequestResult::Complete
    );
}

#[tokio::test]
async fn round35_playback_respects_persisted_metadata_retry_after_reopen() {
    let mut s = ProbeScenario::cached_season();
    let row = &s.ledgers[0];
    let key = store::ProbeStageKey {
        ledger_id: row.file.file_id.to_string(),
        context_key: api::fingerprint_job::current_source_version(&row.file.path),
        stage: store::ProbeStage::Metadata,
    };
    s.store
        .put_file_meta_versioned(
            &key.ledger_id,
            &library::Tracks::default(),
            Some(&key.context_key),
            None,
        )
        .unwrap();
    assert!(
        s.store
            .claim_probe_stage(&key, "failed-fixture", 1_000_000)
            .unwrap()
    );
    assert!(
        s.store
            .finish_probe_stage(
                &key,
                "failed-fixture",
                &store::ProbeStageCompletion::Failed {
                    error_kind: "fixture".into(),
                    error: "synthetic metadata failure".into(),
                },
                1_000_000,
            )
            .unwrap()
    );
    s.reopen().await;
    s.set_time_ms(1_059_999);
    assert_eq!(
        s.request(1, ProbeRequestOrigin::Playback),
        ProbeRequestResult::Waiting {
            next_retry_at_ms: 1_060_000
        }
    );
    assert_eq!(
        s.store
            .get_probe_stage(&key)
            .unwrap()
            .unwrap()
            .failure_count,
        1
    );
    s.set_time_ms(1_060_000);
    assert!(matches!(
        s.request(1, ProbeRequestOrigin::Playback),
        ProbeRequestResult::Queued { .. }
    ));
}

#[tokio::test]
async fn round35_pause_retry_only_metadata_does_not_block_due_outro() {
    let mut s = ProbeScenario::cached_season();
    s.set_time_ms(1_000_000);
    s.missing_outro(8);
    s.fail_next_outro(8, "synthetic failure");
    s.request(8, ProbeRequestOrigin::Detail);
    s.drain().await;
    s.reopen().await;
    s.manager.pause_background();
    s.set_time_ms(1_059_999);
    assert_eq!(s.dispatch_due(), 0);
    s.set_time_ms(1_060_000);
    *s.engine.outro_error.lock() = None;
    assert_eq!(s.dispatch_due(), 1);
    s.drain().await;
    assert_eq!(s.metadata_reads(8), 0);
    assert_eq!(s.intro_reads(8), 0);
    assert_eq!(s.outro_reads(8), 2);
}

#[test]
fn retry_progresses_past_disabled_prefix() {
    let s = ProbeScenario::cached_season_with_episodes(33);
    for (i, row) in s.ledgers.iter().enumerate() {
        let ledger_id = row.file.file_id.to_string();
        let (stage, context_key) = if i == 32 {
            let source = row.file.version.source_version.clone();
            s.store
                .put_file_meta_versioned(
                    &ledger_id,
                    &library::Tracks::default(),
                    Some(&source),
                    None,
                )
                .unwrap();
            (store::ProbeStage::Metadata, source)
        } else {
            let cache = s.store.get_fingerprint_cache(&ledger_id).unwrap().unwrap();
            (store::ProbeStage::Outro, cache.cache_key)
        };
        let key = store::ProbeStageKey {
            ledger_id,
            context_key,
            stage,
        };
        let at = 1_000_000 + i as i64;
        assert!(s.store.claim_probe_stage(&key, "synthetic", at).unwrap());
        assert!(
            s.store
                .finish_probe_stage(
                    &key,
                    "synthetic",
                    &store::ProbeStageCompletion::Failed {
                        error_kind: "fixture".into(),
                        error: "synthetic retry".into()
                    },
                    at,
                )
                .unwrap()
        );
    }
    s.set_intro_settings(false, false);
    let dispatched: Vec<_> = [1_061_000, 1_066_000, 1_071_000, 1_700_000]
        .into_iter()
        .map(|at| {
            s.set_time_ms(at);
            s.manager.dispatch_due(at, 1).unwrap()
        })
        .collect();
    assert!(
        dispatched.contains(&1),
        "later metadata should get a dispatch turn: {dispatched:?}"
    );
    let latest = &s.ledgers[32].file.file_id.to_string();
    let unit = s
        .store
        .active_probe_unit_for_ledger(latest)
        .unwrap()
        .unwrap();
    assert_eq!(
        s.store.get_probe_job(&unit.job_id).unwrap().unwrap().kind,
        "media_probe"
    );
}
