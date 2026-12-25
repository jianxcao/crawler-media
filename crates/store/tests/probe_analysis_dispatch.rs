use domain::{MediaId, MediaKind};
mod quantized {
    use super::*;

    #[test]
    fn analysis_context_identity_changes_when_only_origin_precision_changes() {
        let f = Fixture::new();
        let request = f.captured(1);
        let mut cache = f
            .store
            .get_fingerprint_cache(&request.dispatch.ledger_id)
            .unwrap()
            .unwrap();
        cache.intro.metrics.quantized_mapping = Some(marker::QuantizedPcmMapping {
            origin_min_us: -500,
            origin_max_us: 500,
            native_sample_rate: 44_100,
            source_tick_us: 1000,
            packet_count: 7800,
            block_anchors: 975,
            decoded_native_samples: 7_987_200,
            codec_native_samples: 7_987_200,
            encoded_payload_sha256: "a".repeat(64),
            proof_version: 1,
        });
        cache.intro.metrics.sample_count = Some(2_880_000);
        cache.intro.metrics.pcm_bytes = 5_760_000;
        f.store
            .put_fingerprint_cache(&request.dispatch.ledger_id, &cache)
            .unwrap();
        let old = f.store.prepare_probe_analysis(&request).unwrap();
        cache
            .intro
            .metrics
            .quantized_mapping
            .as_mut()
            .unwrap()
            .origin_min_us = -600;
        f.store
            .put_fingerprint_cache(&request.dispatch.ledger_id, &cache)
            .unwrap();
        let current = f.store.prepare_probe_analysis(&request).unwrap();
        assert_ne!(
            old.context().context_key,
            current.context().context_key,
            "origin-range changes must dirty derived Analysis despite identical words and capture window"
        );
    }

    #[test]
    fn analysis_does_not_treat_old_header_schema_as_current_source_facts() {
        let f = Fixture::new();
        let request = f.captured(1);
        f.store
            .put_file_meta_versioned(
                &request.dispatch.ledger_id,
                &library::Tracks {
                    video: Some(Default::default()),
                    audio: vec![library::AudioTrack {
                        stream_index: Some(0),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                Some(&request.target.file.version.source_version),
                Some(1_800_000),
            )
            .unwrap();
        f.store
            .with_writer(store::Db::Library, |db| {
                db.execute(
                    "UPDATE file_details SET tracks_version=?2 WHERE file_id=?1",
                    rusqlite::params![
                        request.dispatch.ledger_id,
                        store::library_write::probe::CURRENT_TRACKS_VERSION - 1
                    ],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(
            f.store
                .get_media_info_cache_version(&request.dispatch.ledger_id)
                .unwrap()
                .is_none()
        );
        let input = f
            .store
            .read_probe_analysis(&request)
            .unwrap()
            .prepare()
            .unwrap();
        assert!(
            input.duration_ms.is_none(),
            "Analysis must share current metadata version admission"
        );
        assert!(input.audio.is_empty());
    }
}
use store::{
    ProbeAnalysisRequest, ProbeDispatchStage, ProbeJobUnitSpec, ProbeStage, ProbeStageCompletion,
    ProbeStageKey, Store,
};
mod cancellation {
    use super::*;

    #[test]
    fn cancelled_reconciliation_trigger_transfers_durable_cursor_to_survivor() {
        let f = Fixture::new();
        let first = f.store.prepare_probe_analysis(&f.captured(1)).unwrap();
        let second = f.store.prepare_probe_analysis(&f.captured(2)).unwrap();
        for participant in [&first, &second] {
            assert!(f.store.advance_probe_unit_to_analysis(participant).unwrap());
        }
        let cursor = serde_json::to_string(&store::ProbeAnalysisCursor(
            16,
            "library".into(),
            "file".into(),
        ))
        .unwrap();
        assert!(
            f.store
                .refresh_probe_analysis_targets(&store::ProbeAnalysisReconcile {
                    trigger: first.clone(),
                    expected_cursor: None,
                    reference_key: "current".into(),
                    candidates: vec![second.clone()],
                    next_cursor: Some(cursor.clone()),
                })
                .unwrap()
        );
        f.store
            .cancel_probe_unit(
                &first.dispatch().job_id,
                &first.dispatch().ledger_id,
                "Library removed",
            )
            .unwrap();
        let state = f
            .store
            .probe_analysis_refresh_state(second.dispatch())
            .unwrap()
            .unwrap();
        assert!(
            !state.reconcile_done,
            "survivor must finish the unscanned reference suffix"
        );
        assert_eq!(state.reconcile_after, Some(cursor.clone()));
        drop(f.store);
        let store = Store::open(f.dir.path()).unwrap();
        assert!(
            store
                .refresh_probe_analysis_targets(&store::ProbeAnalysisReconcile {
                    trigger: second,
                    expected_cursor: Some(cursor),
                    reference_key: "current".into(),
                    candidates: vec![],
                    next_cursor: None,
                })
                .unwrap()
        );
    }

    #[test]
    fn cancelled_last_trigger_creates_successor_for_terminal_surviving_source() {
        let f = Fixture::new();
        let first = f.store.prepare_probe_analysis(&f.captured(1)).unwrap();
        let second = f.store.prepare_probe_analysis(&f.captured(2)).unwrap();
        for participant in [&first, &second] {
            assert!(f.store.advance_probe_unit_to_analysis(participant).unwrap());
        }
        f.store
            .finish_probe_unit(
                &second.dispatch().job_id,
                &second.dispatch().ledger_id,
                true,
                None,
            )
            .unwrap();
        let cursor = serde_json::to_string(&store::ProbeAnalysisCursor(
            1,
            "library".into(),
            "file".into(),
        ))
        .unwrap();
        assert!(
            f.store
                .refresh_probe_analysis_targets(&store::ProbeAnalysisReconcile {
                    trigger: first.clone(),
                    expected_cursor: None,
                    reference_key: "current".into(),
                    candidates: vec![],
                    next_cursor: Some(cursor.clone()),
                })
                .unwrap()
        );
        f.store
            .cancel_probe_unit(
                &first.dispatch().job_id,
                &first.dispatch().ledger_id,
                "Library removed",
            )
            .unwrap();
        let successor = f
            .store
            .active_probe_unit_for_ledger(&second.dispatch().ledger_id)
            .unwrap()
            .expect("terminal survivor receives the unfinished obligation");
        assert_ne!(successor.job_id, second.dispatch().job_id);
        assert_eq!(successor.stage, ProbeDispatchStage::Analysis);
        let id = store::ProbeDispatchId {
            job_id: successor.job_id,
            ledger_id: successor.ledger_id,
            stage: ProbeDispatchStage::Analysis,
        };
        let state = f.store.probe_analysis_refresh_state(&id).unwrap().unwrap();
        assert_eq!(state.reconcile_after, Some(cursor));
        assert!(!state.reconcile_done);
    }

    #[test]
    fn cancelling_another_library_reference_rejects_old_computation_but_keeps_target() {
        let f = Fixture::new();
        let path = f.dir.path().join("references");
        let library = f
            .store
            .create_library(
                MediaKind::Tv,
                "references",
                &[path.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        let target = f.store.prepare_probe_analysis(&f.captured(1)).unwrap();
        let reference = f
            .store
            .prepare_probe_analysis(&f.captured_in(2, &library))
            .unwrap();
        for participant in [&target, &reference] {
            f.store.advance_probe_unit_to_analysis(participant).unwrap();
        }
        let claim = f
            .store
            .claim_probe_analysis("before-cancel", std::slice::from_ref(&target))
            .unwrap()
            .unwrap();
        let mut commit = store::ProbeAnalysisCommit {
            claim: claim.clone(),
            outputs: vec![store::ProbeAnalysisOutput {
                dispatch: target.dispatch().clone(),
                detection_outcome_json: "{\"status\":\"verified\"}".into(),
                replacement: None,
            }],
            references: vec![target.clone(), reference.clone()],
            observations: [&target, &reference]
                .into_iter()
                .map(|p| store::SourceObservation {
                    file_id: p.context().target.file.file_id,
                    expected: p.context().target.file.version.clone(),
                    presence: domain::FilePresence::Present,
                })
                .collect(),
            models: vec![],
            followups: vec![],
            refresh_job_id: None,
            refresh_error: None,
        };
        f.store
            .set_library_intro_settings(&library.id, false, false)
            .unwrap();
        assert!(
            f.store
                .complete_probe_analysis_checked(&commit)
                .unwrap()
                .is_none(),
            "consumed reference outside outputs was disabled"
        );
        assert!(
            f.store
                .get_probe_job(&target.dispatch().job_id)
                .unwrap()
                .unwrap()
                .is_active()
        );
        f.store.requeue_probe_analysis(&claim).unwrap();
        commit.claim = f
            .store
            .claim_probe_analysis("survivor", std::slice::from_ref(&target))
            .unwrap()
            .unwrap();
        commit.references = vec![target.clone()];
        commit.observations.truncate(1);
        commit.outputs[0].detection_outcome_json = "{\"status\":\"uncertain\"}".into();
        assert!(
            f.store
                .complete_probe_analysis_checked(&commit)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            f.store
                .get_probe_job(&target.dispatch().job_id)
                .unwrap()
                .unwrap()
                .status,
            "succeeded"
        );
    }
}
mod model_followups {
    use super::*;

    fn observation(participant: &store::ProbeAnalysisParticipant) -> store::SourceObservation {
        let file = &participant.context().target.file;
        store::SourceObservation {
            file_id: file.file_id,
            expected: file.version.clone(),
            presence: domain::FilePresence::Present,
        }
    }

    fn assert_unobserved_followup_rejected(store: &Store, commit: &mut store::ProbeAnalysisCommit) {
        let references = std::mem::take(&mut commit.references);
        let previous_observation = commit.observations.remove(0);
        assert!(
            store
                .complete_probe_analysis_checked(commit)
                .unwrap()
                .is_none(),
            "a followup must retain its exact observed source guard"
        );
        commit.references = references;
        commit.observations.insert(0, previous_observation);
    }

    #[test]
    fn model_followup_and_trigger_terminal_roll_back_together_with_unchanged_references() {
        let f = Fixture::new();
        let previous = f.store.prepare_probe_analysis(&f.captured(1)).unwrap();
        f.store.advance_probe_unit_to_analysis(&previous).unwrap();
        f.store.put_probe_detection_outcome(&previous.dispatch().job_id, &previous.dispatch().ledger_id,
            r#"{"status":"verified","available_reference_key":"same","model_reference_key":["old"]}"#).unwrap();
        f.store
            .finish_probe_unit(
                &previous.dispatch().job_id,
                &previous.dispatch().ledger_id,
                true,
                None,
            )
            .unwrap();
        let trigger = f.store.prepare_probe_analysis(&f.captured(2)).unwrap();
        f.store.advance_probe_unit_to_analysis(&trigger).unwrap();
        let claim = f
            .store
            .claim_probe_analysis("model-change", std::slice::from_ref(&trigger))
            .unwrap()
            .unwrap();
        let mut commit = store::ProbeAnalysisCommit {
            claim,
            outputs: vec![store::ProbeAnalysisOutput {
                dispatch: trigger.dispatch().clone(),
                detection_outcome_json:
                    r#"{"status":"verified","available_reference_key":"same","model_reference_key":[]}"#
                        .into(),
                replacement: None,
            }],
            references: vec![previous.clone()],
            observations: vec![observation(&previous), observation(&trigger)],
            models: vec![
                store::StoredFingerprintModelSet::new(f.media, 1, "policy".into(), vec![]).unwrap(),
            ],
            followups: vec![
                store::ProbeAnalysisFollowups::new(
                    trigger.clone(),
                    vec![previous.clone()],
                    "same".into(),
                )
                .unwrap(),
            ],
            refresh_job_id: None,
            refresh_error: None,
        };
        assert_unobserved_followup_rejected(&f.store, &mut commit);
        let db = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER fail_analysis_terminal BEFORE UPDATE OF status ON probe_job_units
            WHEN NEW.status='succeeded' BEGIN SELECT RAISE(ABORT,'injected terminal failure'); END;",
        )
        .unwrap();
        assert!(f.store.complete_probe_analysis_checked(&commit).is_err());
        assert!(
            f.store
                .active_probe_unit_for_ledger(&previous.dispatch().ledger_id)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            f.store.probe_job_units(&trigger.dispatch().job_id).unwrap()[0].status,
            "running"
        );
        db.execute_batch("DROP TRIGGER fail_analysis_terminal")
            .unwrap();
        assert!(
            f.store
                .complete_probe_analysis_checked(&commit)
                .unwrap()
                .is_some()
        );
        let successor = f
            .store
            .active_probe_unit_for_ledger(&previous.dispatch().ledger_id)
            .unwrap()
            .expect(
                "model changes must revisit prior verified files even when reference IDs stay the same",
            );
        assert_ne!(successor.job_id, previous.dispatch().job_id);
        assert_ne!(successor.job_id, trigger.dispatch().job_id);
        assert_eq!(successor.stage, ProbeDispatchStage::Analysis);
        assert_eq!(
            f.store
                .probe_job_units(&trigger.dispatch().job_id)
                .unwrap()
                .len(),
            1
        );
        assert!(
            f.store
                .complete_probe_analysis_checked(&commit)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            f.store
                .active_probe_unit_for_ledger(&previous.dispatch().ledger_id)
                .unwrap()
                .unwrap()
                .job_id,
            successor.job_id
        );
        assert_eq!(
            f.store
                .probe_job_units(&previous.dispatch().job_id)
                .unwrap()[0]
                .status,
            "succeeded"
        );
    }
}
#[path = "probe_analysis_dispatch/reconciliation.rs"]
mod reconciliation;
mod stage_ownership {
    use super::*;

    #[test]
    fn a_stale_capture_start_cannot_claim_queued_analysis() {
        let f = Fixture::new();
        let request = f.captured(1);
        let prepared = f.store.prepare_probe_analysis(&request).unwrap();
        assert!(f.store.advance_probe_unit_to_analysis(&prepared).unwrap());

        for stage in [
            ProbeDispatchStage::Metadata,
            ProbeDispatchStage::Fingerprint,
            ProbeDispatchStage::Analysis,
        ] {
            assert!(
                !f.store
                    .start_probe_unit(&request.dispatch.job_id, &request.dispatch.ledger_id, stage)
                    .unwrap(),
                "ordinary {stage:?} admission must leave Analysis available to its own consumer"
            );
        }
        let unit = f.store.probe_job_units(&request.dispatch.job_id).unwrap();
        assert_eq!(unit[0].stage, ProbeDispatchStage::Analysis);
        assert_eq!(unit[0].status, "queued");
        let participants = f
            .store
            .probe_analysis_participants(f.media, 1, None, 16)
            .unwrap();
        assert_eq!(participants.len(), 1);
        assert!(
            f.store
                .claim_probe_analysis("analysis-owner", &participants)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn a_stale_metadata_start_cannot_claim_queued_capture() {
        let f = Fixture::new();
        let request = f.captured(1);
        f.store
            .cancel_probe_job(&request.dispatch.job_id, "replace fixture job")
            .unwrap();
        let file = request.dispatch.ledger_id;
        assert!(
            f.store
                .create_probe_job(
                    "refresh",
                    "marker_refresh",
                    &f.media.to_string(),
                    Some(1),
                    "refresh",
                    &[ProbeJobUnitSpec {
                        ledger_id: &file,
                        kind: "tv",
                        force_fingerprint: true,
                        reuse_fingerprint_cache: true,
                        overwrite_markers: true,
                        reuse_media_info_cache: true,
                    }],
                )
                .unwrap()
        );
        assert!(
            f.store
                .start_probe_unit("refresh", &file, ProbeDispatchStage::Metadata)
                .unwrap()
        );
        assert!(
            f.store
                .advance_probe_unit_to_fingerprint("refresh", &file)
                .unwrap()
        );
        assert!(
            !f.store
                .start_probe_unit("refresh", &file, ProbeDispatchStage::Metadata)
                .unwrap()
        );
        let units = f.store.probe_job_units("refresh").unwrap();
        assert_eq!(units[0].stage, ProbeDispatchStage::Fingerprint);
        assert_eq!(units[0].status, "queued");
        assert!(
            f.store
                .start_probe_unit("refresh", &file, ProbeDispatchStage::Fingerprint)
                .unwrap()
        );
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    store: Store,
    media: MediaId,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let media = MediaId::new();
        store
            .insert_media(&domain::Media {
                id: media,
                kind: MediaKind::Tv,
                title: "Analysis".into(),
                year: None,
                original_title: None,
                aliases: vec![],
                tmdb_id: None,
                douban_id: None,
                tvdb_id: None,
                bangumi_id: None,
                anilist_id: None,
            })
            .unwrap();
        Self { dir, store, media }
    }

    fn captured(&self, episode: u32) -> ProbeAnalysisRequest {
        let library = self.store.default_library(MediaKind::Tv).unwrap().unwrap();
        self.captured_in(episode, &library)
    }

    fn captured_in(&self, episode: u32, library: &store::Library) -> ProbeAnalysisRequest {
        self.captured_with_policy(episode, library, true, false)
    }

    fn captured_with_policy(
        &self,
        episode: u32,
        library: &store::Library,
        reuse_fingerprint_cache: bool,
        overwrite_markers: bool,
    ) -> ProbeAnalysisRequest {
        self.store
            .set_library_intro_settings(&library.id, true, true)
            .unwrap();
        let file = store::test_support::publish_fixture_file(
            &self.store,
            &store::test_support::FixtureFile {
                media_id: self.media,
                path: library.root_paths[0]
                    .join(format!("S01E{episode}.mkv"))
                    .display()
                    .to_string(),
                season: Some(1),
                episode: Some(episode),
                ..Default::default()
            },
        )
        .unwrap();
        let ledger = file.file_id.to_string();
        let job = format!("job-{episode:03}");
        assert!(
            self.store
                .create_probe_job(
                    &job,
                    "fingerprint_probe",
                    &self.media.to_string(),
                    Some(1),
                    &format!("ledger:{ledger}"),
                    &[ProbeJobUnitSpec {
                        ledger_id: &ledger,
                        kind: "tv",
                        force_fingerprint: true,
                        reuse_fingerprint_cache,
                        overwrite_markers,
                        reuse_media_info_cache: true,
                    }]
                )
                .unwrap()
        );
        assert!(
            self.store
                .start_probe_unit(&job, &ledger, store::ProbeDispatchStage::Fingerprint)
                .unwrap()
        );
        let cache = store::FingerprintCacheEntry {
            cache_key: format!("capture-{episode}"),
            algorithm_version: 1,
            sample_duration_secs: 180,
            media_duration_ms: Some(1_800_000),
            intro: marker::CapturedFingerprint {
                window: marker::SampleWindow::new(0, 180_000),
                words: vec![1, 2, episode],
                pcm_duration_ms: Some(180_000),
                metrics: Default::default(),
            },
            outro: None,
        };
        self.store
            .put_fingerprint_cache_checked(&ledger, Some(&file.version), &cache)
            .unwrap();
        let stage = ProbeStageKey {
            ledger_id: ledger.clone(),
            context_key: cache.cache_key,
            stage: ProbeStage::Intro,
        };
        self.store.claim_probe_stage(&stage, &job, 0).unwrap();
        self.store
            .finish_probe_stage(&stage, &job, &ProbeStageCompletion::Succeeded, 1)
            .unwrap();
        ProbeAnalysisRequest {
            dispatch: store::ProbeDispatchId {
                job_id: job,
                ledger_id: ledger,
                stage: ProbeDispatchStage::Fingerprint,
            },
            target: self
                .store
                .file_coverage_by_id(file.file_id)
                .unwrap()
                .unwrap(),
            season: 1,
            sampling_mode: "full_window".into(),
            analysis_policy_key: "policy".into(),
            analysis_policy_json: serde_json::to_string(&marker::SamplingPolicy::default())
                .unwrap(),
            capture_context_key: stage.context_key,
            required_kinds: vec!["intro".into()],
            selected_audio_index: None,
        }
    }
}

#[test]
fn handoff_survives_reopen_without_completing_capture_job() {
    let f = Fixture::new();
    let request = f.captured(1);
    let prepared = f.store.prepare_probe_analysis(&request).unwrap();
    assert!(f.store.advance_probe_unit_to_analysis(&prepared).unwrap());
    assert!(!f.store.advance_probe_unit_to_analysis(&prepared).unwrap());
    let job = f
        .store
        .get_probe_job(&request.dispatch.job_id)
        .unwrap()
        .unwrap();
    assert!(job.is_active());
    assert_eq!((job.completed, job.succeeded), (0, 0));
    drop(f.store);
    let reopened = Store::open(f.dir.path()).unwrap();
    let keys = reopened.pending_probe_analysis_keys(None, 16).unwrap();
    assert_eq!(keys, vec![(f.media, 1)]);
    let participants = reopened
        .probe_analysis_participants(f.media, 1, None, 16)
        .unwrap();
    assert_eq!(participants.len(), 1);
    assert_eq!(participants[0].context(), prepared.context());
    assert!(
        reopened
            .pending_probe_dispatch_ids(ProbeDispatchStage::Fingerprint, 16)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn interrupted_claim_is_requeued_with_new_token_and_same_context() {
    let f = Fixture::new();
    let prepared = f.store.prepare_probe_analysis(&f.captured(1)).unwrap();
    f.store.advance_probe_unit_to_analysis(&prepared).unwrap();
    let participants = f
        .store
        .probe_analysis_participants(f.media, 1, None, 16)
        .unwrap();
    let old = f
        .store
        .claim_probe_analysis("old", &participants)
        .unwrap()
        .unwrap();
    assert!(
        f.store
            .claim_probe_analysis("duplicate", &participants)
            .unwrap()
            .is_none()
    );
    f.store.reset_running_probe_units().unwrap();
    let resumed = f
        .store
        .probe_analysis_participants(f.media, 1, None, 16)
        .unwrap();
    let current = f
        .store
        .claim_probe_analysis("current", &resumed)
        .unwrap()
        .unwrap();
    f.store.requeue_probe_analysis(&old).unwrap();
    assert!(
        f.store
            .probe_analysis_participants(f.media, 1, None, 16)
            .unwrap()
            .is_empty()
    );
    f.store.requeue_probe_analysis(&current).unwrap();
    assert_eq!(
        f.store
            .probe_analysis_participants(f.media, 1, None, 16)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn analysis_handoff_rejects_same_length_capture_replacement() {
    let f = Fixture::new();
    let request = f.captured(1);
    let prepared = f.store.prepare_probe_analysis(&request).unwrap();
    let mut cache = f
        .store
        .get_fingerprint_cache(&request.dispatch.ledger_id)
        .unwrap()
        .unwrap();
    cache.intro.words[1] = 99;
    f.store
        .put_fingerprint_cache(&request.dispatch.ledger_id, &cache)
        .unwrap();
    assert!(!f.store.advance_probe_unit_to_analysis(&prepared).unwrap());
    assert_eq!(
        f.store.pending_probe_analysis_keys(None, 16).unwrap().len(),
        0
    );
}

#[test]
fn changed_queued_evidence_is_reprepared_without_poisoning_other_participants() {
    let f = Fixture::new();
    let first = f.store.prepare_probe_analysis(&f.captured(1)).unwrap();
    let second = f.store.prepare_probe_analysis(&f.captured(2)).unwrap();
    for item in [&first, &second] {
        assert!(f.store.advance_probe_unit_to_analysis(item).unwrap());
    }
    let mut cache = f
        .store
        .get_fingerprint_cache(&first.dispatch().ledger_id)
        .unwrap()
        .unwrap();
    cache.intro.words[0] = 333;
    f.store
        .put_fingerprint_cache(&first.dispatch().ledger_id, &cache)
        .unwrap();
    let current = f
        .store
        .probe_analysis_participants(f.media, 1, None, 16)
        .unwrap();
    assert_eq!(current.len(), 2);
    assert_ne!(
        current
            .iter()
            .find(|p| p.dispatch().ledger_id == first.dispatch().ledger_id)
            .unwrap()
            .context()
            .context_key,
        first.context().context_key
    );
    assert!(
        f.store
            .claim_probe_analysis("new-evidence", &current)
            .unwrap()
            .is_some()
    );
}

#[test]
fn changed_references_during_claim_cannot_be_lost_at_completion() {
    let f = Fixture::new();
    let first = f.store.prepare_probe_analysis(&f.captured(1)).unwrap();
    f.store.advance_probe_unit_to_analysis(&first).unwrap();
    let rows = f
        .store
        .probe_analysis_participants(f.media, 1, None, 16)
        .unwrap();
    let claim = f.store.claim_probe_analysis("old", &rows).unwrap().unwrap();
    let later = f.store.prepare_probe_analysis(&f.captured(2)).unwrap();
    f.store.advance_probe_unit_to_analysis(&later).unwrap();
    assert!(
        f.store
            .refresh_probe_analysis_targets(&store::ProbeAnalysisReconcile {
                trigger: later,
                expected_cursor: None,
                reference_key: "new".into(),
                candidates: vec![first.clone()],
                next_cursor: None,
            })
            .unwrap()
    );
    let commit = store::ProbeAnalysisCommit {
        claim: claim.clone(),
        outputs: vec![store::ProbeAnalysisOutput {
            dispatch: rows[0].dispatch().clone(),
            detection_outcome_json: "{\"available_reference_key\":\"old\"}".into(),
            replacement: None,
        }],
        references: vec![],
        observations: vec![store::SourceObservation {
            file_id: first.context().target.file.file_id,
            expected: first.context().target.file.version.clone(),
            presence: domain::FilePresence::Present,
        }],
        models: vec![],
        followups: vec![],
        refresh_job_id: None,
        refresh_error: None,
    };
    assert!(
        f.store
            .complete_probe_analysis_checked(&commit)
            .unwrap()
            .is_none()
    );
    f.store.requeue_probe_analysis(&claim).unwrap();
    assert_eq!(
        f.store
            .probe_analysis_participants(f.media, 1, None, 16)
            .unwrap()
            .len(),
        2
    );
    assert!(
        f.store
            .get_probe_job(&first.dispatch().job_id)
            .unwrap()
            .unwrap()
            .is_active()
    );
}

#[test]
fn twenty_four_captures_release_fingerprint_window_before_analysis_completes() {
    let f = Fixture::new();
    for episode in 1..=24 {
        let prepared = f
            .store
            .prepare_probe_analysis(&f.captured(episode))
            .unwrap();
        assert!(f.store.advance_probe_unit_to_analysis(&prepared).unwrap());
    }
    assert!(
        f.store
            .pending_probe_dispatch_ids(ProbeDispatchStage::Fingerprint, 16)
            .unwrap()
            .is_empty()
    );
    let first = f
        .store
        .probe_analysis_participants(f.media, 1, None, 16)
        .unwrap();
    assert_eq!(first.len(), 16);
    let last = first.last().unwrap().dispatch();
    let rest = f
        .store
        .probe_analysis_participants(f.media, 1, Some((&last.job_id, &last.ledger_id)), 16)
        .unwrap();
    assert_eq!(rest.len(), 8);
    assert!(first.iter().chain(&rest).all(|item| {
        f.store
            .get_probe_job(&item.dispatch().job_id)
            .unwrap()
            .unwrap()
            .completed
            == 0
    }));
}

#[test]
fn result_and_exact_claim_completion_share_one_commit() {
    let f = Fixture::new();
    let request = f.captured(1);
    let prepared = f.store.prepare_probe_analysis(&request).unwrap();
    f.store.advance_probe_unit_to_analysis(&prepared).unwrap();
    let participants = f
        .store
        .probe_analysis_participants(f.media, 1, None, 16)
        .unwrap();
    let claim = f
        .store
        .claim_probe_analysis("token", &participants)
        .unwrap()
        .unwrap();
    let output = store::ProbeAnalysisOutput {
        dispatch: participants[0].dispatch().clone(),
        detection_outcome_json: "{\"status\":\"uncertain\"}".into(),
        replacement: None,
    };
    let commit = store::ProbeAnalysisCommit {
        claim: claim.clone(),
        outputs: vec![output],
        references: participants.clone(),
        observations: vec![store::SourceObservation {
            file_id: request.target.file.file_id,
            expected: request.target.file.version.clone(),
            presence: domain::FilePresence::Present,
        }],
        models: vec![],
        followups: vec![],
        refresh_job_id: None,
        refresh_error: None,
    };
    assert!(
        f.store
            .complete_probe_analysis_checked(&commit)
            .unwrap()
            .is_some()
    );
    assert!(
        f.store
            .complete_probe_analysis_checked(&commit)
            .unwrap()
            .is_none()
    );
    let job = f
        .store
        .get_probe_job(&request.dispatch.job_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        (job.status.as_str(), job.completed, job.succeeded),
        ("succeeded", 1, 1)
    );
    assert_eq!(
        f.store.probe_job_units(&job.id).unwrap()[0]
            .detection_outcome_json
            .as_deref(),
        Some("{\"status\":\"uncertain\"}")
    );
}

#[test]
fn later_capture_cannot_be_completed_by_an_earlier_claim() {
    let f = Fixture::new();
    let first = f.store.prepare_probe_analysis(&f.captured(1)).unwrap();
    f.store.advance_probe_unit_to_analysis(&first).unwrap();
    let participants = f
        .store
        .probe_analysis_participants(f.media, 1, None, 16)
        .unwrap();
    let claim = f
        .store
        .claim_probe_analysis("first", &participants)
        .unwrap()
        .unwrap();
    let later = f.store.prepare_probe_analysis(&f.captured(2)).unwrap();
    f.store.advance_probe_unit_to_analysis(&later).unwrap();
    let output = store::ProbeAnalysisOutput {
        dispatch: later.dispatch().clone(),
        detection_outcome_json: "{}".into(),
        replacement: None,
    };
    let commit = store::ProbeAnalysisCommit {
        claim,
        outputs: vec![output],
        references: participants,
        observations: vec![],
        models: vec![],
        followups: vec![],
        refresh_job_id: None,
        refresh_error: None,
    };
    assert!(
        f.store
            .complete_probe_analysis_checked(&commit)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        f.store
            .get_probe_job(&later.dispatch().job_id)
            .unwrap()
            .unwrap()
            .completed,
        0
    );
}

#[test]
fn later_reference_creates_own_durable_successor_for_terminal_uncertainty() {
    let f = Fixture::new();
    let first = f.store.prepare_probe_analysis(&f.captured(1)).unwrap();
    f.store.advance_probe_unit_to_analysis(&first).unwrap();
    let rows = f
        .store
        .probe_analysis_participants(f.media, 1, None, 16)
        .unwrap();
    let claim = f
        .store
        .claim_probe_analysis("first", &rows)
        .unwrap()
        .unwrap();
    let commit = store::ProbeAnalysisCommit {
        claim,
        outputs: vec![store::ProbeAnalysisOutput {
            dispatch: rows[0].dispatch().clone(),
            detection_outcome_json:
                "{\"status\":\"uncertain\",\"available_reference_key\":\"one\"}".into(),
            replacement: None,
        }],
        references: vec![],
        observations: vec![store::SourceObservation {
            file_id: first.context().target.file.file_id,
            expected: first.context().target.file.version.clone(),
            presence: domain::FilePresence::Present,
        }],
        models: vec![],
        followups: vec![],
        refresh_job_id: None,
        refresh_error: None,
    };
    assert!(
        f.store
            .complete_probe_analysis_checked(&commit)
            .unwrap()
            .is_some()
    );
    let later = f.store.prepare_probe_analysis(&f.captured(2)).unwrap();
    f.store.advance_probe_unit_to_analysis(&later).unwrap();
    let page = store::ProbeAnalysisReconcile {
        trigger: later.clone(),
        expected_cursor: None,
        reference_key: "two".into(),
        candidates: vec![first.clone()],
        next_cursor: None,
    };
    assert!(f.store.refresh_probe_analysis_targets(&page).unwrap());
    assert!(!f.store.refresh_probe_analysis_targets(&page).unwrap());
    let successor = f
        .store
        .active_probe_unit_for_ledger(&first.dispatch().ledger_id)
        .unwrap()
        .unwrap();
    assert_ne!(successor.job_id, first.dispatch().job_id);
    assert_ne!(successor.job_id, later.dispatch().job_id);
    assert_eq!(successor.stage, ProbeDispatchStage::Analysis);
    assert_eq!(
        f.store
            .get_probe_job(&first.dispatch().job_id)
            .unwrap()
            .unwrap()
            .status,
        "succeeded"
    );
    drop(f.store);
    let reopened = Store::open(f.dir.path()).unwrap();
    assert_eq!(
        reopened
            .probe_analysis_participants(f.media, 1, None, 16)
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn refresh_capture_failure_finishes_ready_analysis_without_publishing_partial_batch() {
    let f = Fixture::new();
    let mut requests = (1..=2)
        .map(|episode| f.captured(episode))
        .collect::<Vec<_>>();
    for request in &requests {
        f.store
            .cancel_probe_job(&request.dispatch.job_id, "replace fixture job")
            .unwrap();
    }
    let specs = requests
        .iter()
        .map(|request| ProbeJobUnitSpec {
            ledger_id: &request.dispatch.ledger_id,
            kind: "tv",
            force_fingerprint: true,
            reuse_fingerprint_cache: true,
            overwrite_markers: true,
            reuse_media_info_cache: true,
        })
        .collect::<Vec<_>>();
    assert!(
        f.store
            .create_probe_job(
                "refresh",
                "marker_refresh",
                &f.media.to_string(),
                None,
                "refresh",
                &specs
            )
            .unwrap()
    );
    for request in &mut requests {
        request.dispatch.job_id = "refresh".into();
        f.store
            .start_probe_unit(
                "refresh",
                &request.dispatch.ledger_id,
                store::ProbeDispatchStage::Metadata,
            )
            .unwrap();
        assert!(
            f.store
                .advance_probe_unit_to_fingerprint("refresh", &request.dispatch.ledger_id)
                .unwrap()
        );
        assert!(
            f.store
                .start_probe_unit(
                    "refresh",
                    &request.dispatch.ledger_id,
                    store::ProbeDispatchStage::Fingerprint
                )
                .unwrap()
        );
    }
    let first = f.store.prepare_probe_analysis(&requests[0]).unwrap();
    assert!(f.store.advance_probe_unit_to_analysis(&first).unwrap());
    f.store
        .finish_probe_unit_with_status(
            "refresh",
            &requests[1].dispatch.ledger_id,
            "partial",
            Some("timeout"),
            Some("tail unavailable"),
        )
        .unwrap();
    assert!(
        f.store
            .fail_probe_analysis_refresh_if_capture_failed("refresh")
            .unwrap()
            .is_some()
    );
    let job = f.store.get_probe_job("refresh").unwrap().unwrap();
    assert_eq!(job.status, "failed");
    assert_eq!(job.completed, 2);
    assert!(
        f.store
            .active_probe_unit_for_ledger(&requests[0].dispatch.ledger_id)
            .unwrap()
            .is_none()
    );
}

#[test]
fn refresh_survivor_finishes_successfully_after_other_participant_is_cancelled() {
    let f = Fixture::new();
    let mut requests = (1..=2)
        .map(|episode| f.captured(episode))
        .collect::<Vec<_>>();
    for request in &requests {
        f.store
            .cancel_probe_job(&request.dispatch.job_id, "replace fixture job")
            .unwrap();
    }
    let specs = requests
        .iter()
        .map(|request| ProbeJobUnitSpec {
            ledger_id: &request.dispatch.ledger_id,
            kind: "tv",
            force_fingerprint: true,
            reuse_fingerprint_cache: true,
            overwrite_markers: true,
            reuse_media_info_cache: true,
        })
        .collect::<Vec<_>>();
    f.store
        .create_probe_job(
            "refresh",
            "marker_refresh",
            &f.media.to_string(),
            None,
            "refresh",
            &specs,
        )
        .unwrap();
    f.store
        .cancel_probe_unit(
            "refresh",
            &requests[0].dispatch.ledger_id,
            "Library removed",
        )
        .unwrap();
    let request = &mut requests[1];
    request.dispatch.job_id = "refresh".into();
    f.store
        .start_probe_unit(
            "refresh",
            &request.dispatch.ledger_id,
            store::ProbeDispatchStage::Metadata,
        )
        .unwrap();
    f.store
        .advance_probe_unit_to_fingerprint("refresh", &request.dispatch.ledger_id)
        .unwrap();
    f.store
        .start_probe_unit(
            "refresh",
            &request.dispatch.ledger_id,
            store::ProbeDispatchStage::Fingerprint,
        )
        .unwrap();
    let participant = f.store.prepare_probe_analysis(request).unwrap();
    assert!(
        f.store
            .advance_probe_unit_to_analysis(&participant)
            .unwrap()
    );
    let participants = f
        .store
        .probe_analysis_job_participants("refresh")
        .unwrap()
        .unwrap();
    let claim = f
        .store
        .claim_probe_analysis("survivor", &participants)
        .unwrap()
        .unwrap();
    let commit = store::ProbeAnalysisCommit {
        claim,
        outputs: vec![store::ProbeAnalysisOutput {
            dispatch: participants[0].dispatch().clone(),
            detection_outcome_json: "{}".into(),
            replacement: None,
        }],
        references: vec![],
        observations: vec![store::SourceObservation {
            file_id: request.target.file.file_id,
            expected: request.target.file.version.clone(),
            presence: domain::FilePresence::Present,
        }],
        models: vec![],
        followups: vec![],
        refresh_job_id: Some("refresh".into()),
        refresh_error: None,
    };
    assert!(
        f.store
            .complete_probe_analysis_checked(&commit)
            .unwrap()
            .is_some()
    );
    let job = f.store.get_probe_job("refresh").unwrap().unwrap();
    assert_eq!(
        (job.status.as_str(), job.completed, job.succeeded),
        ("succeeded", 2, 1)
    );
}
