mod common;

use std::{collections::HashMap, sync::Arc};

use common::{MockVerificationEngine, common_segment, make_target_evidence};
use marker::matcher::session::SeasonMatchSession;
use marker::matcher::{EpisodeFingerprintDecision, FingerprintDecision};
use marker::{EpisodeEvidence, SamplingPolicy, SegmentKind};

mod coordinates {
    use super::*;

    #[test]
    fn model_truncation_and_verifier_rounding_keep_their_existing_millisecond_boundaries() {
        let (engine, mut samples) = fixture(3);
        let mut engine = (*engine).clone();
        for candidates in engine.returns.values_mut() {
            *candidates = vec![common_segment(
                (30.000_6, 90.000_6),
                (30.000_6, 90.000_6),
                0.5,
            )];
        }
        // Nonzero, unequal windows exercise normalization rather than a duration offset.
        samples.retain(|e| e.kind == SegmentKind::Outro);
        let session = Arc::new(SeasonMatchSession::new(
            Arc::new(engine),
            10_000,
            32 * 1024 * 1024,
        ));
        let (models, _) = session
            .observe("p".into())
            .measure(|e| marker::build_season_models(e, &samples, &SamplingPolicy::default()));
        assert_eq!(models.len(), 1);
        let reference = models[0]
            .references
            .iter()
            .find(|r| r.episode == 1)
            .unwrap();
        assert_eq!(reference.match_interval_ms, (931_000, 991_000));
        let (decisions, work) = analyze(&session, &samples);
        assert_eq!(
            decisions[0].decision,
            FingerprintDecision::Verified(marker::boundary::Interval {
                start_ms: 931_001,
                end_ms: 991_001
            })
        );
        // The distinct policy identity above deliberately requires separate entries.
        assert_eq!(work.computed, 6);
    }

    #[test]
    fn adaptive_models_reject_candidates_outside_actual_windows() {
        let (engine, mut samples) = fixture(3);
        samples.retain(|e| e.kind == SegmentKind::Intro);
        for e in &mut samples {
            e.capture.window.end_ms = 60_000;
            e.capture.pcm_duration_ms = Some(60_000);
        }
        let models =
            marker::build_season_models(engine.as_ref(), &samples, &SamplingPolicy::default());
        assert!(
            models.is_empty(),
            "a 30-90 second candidate is outside each actual 0-60 second capture"
        );
    }
}
mod identity {
    use super::*;

    #[test]
    fn every_raw_identity_change_invalidates_only_its_own_pairs() {
        let (engine, samples) = fixture(4);
        let mutations: &[fn(&mut EpisodeEvidence)] = &[
            |e| e.ledger_id.push_str("-other-cut"),
            |e| e.source_version.push_str("-v2"),
            |e| e.capture_profile_key.push_str("-audio-2"),
            |e| e.capture.window.start_ms += 1,
            |e| e.capture.window.end_ms -= 1,
            |e| e.capture.words[1] ^= 1,
            |e| e.capture.words.push(999),
            |e| e.capture.metrics.audio_stream_index = Some(2),
            |e| e.capture.metrics.time_mapping_version += 1,
            |e| e.kind = SegmentKind::Outro,
        ];
        for mutate in mutations {
            let session = Arc::new(SeasonMatchSession::new(
                engine.clone(),
                10_000,
                32 * 1024 * 1024,
            ));
            analyze(&session, &samples);
            let mut changed = samples.clone();
            mutate(&mut changed[0]);
            let (decisions, work) = analyze(&session, &changed);
            assert_eq!(
                decisions,
                analyze(
                    &Arc::new(SeasonMatchSession::new(engine.clone(), 0, 0)),
                    &changed
                )
                .0
            );
            assert_eq!(work.computed, 6);
            assert!(work.reused >= 9);
        }
        let session = Arc::new(SeasonMatchSession::new(engine, 10_000, 32 * 1024 * 1024));
        analyze(&session, &samples);
        let (_, changed_policy) = session.observe("policy-2".into()).measure(|e| {
            marker::matcher::verify_season_fingerprints_with(
                e,
                &samples,
                &HashMap::new(),
                &SamplingPolicy::default(),
            )
        });
        assert_eq!(changed_policy.computed, 24);
    }

    #[test]
    fn input_order_and_reference_removal_recompute_current_consensus() {
        let (engine, samples) = fixture(4);
        let session = Arc::new(SeasonMatchSession::new(
            engine.clone(),
            10_000,
            32 * 1024 * 1024,
        ));
        let (original, _) = analyze(&session, &samples);
        let mut reversed = samples.clone();
        reversed.reverse();
        let (mut reordered, work) = analyze(&session, &reversed);
        reordered.sort_by(|a, b| a.sample_id.cmp(&b.sample_id));
        let mut expected = original;
        expected.sort_by(|a, b| a.sample_id.cmp(&b.sample_id));
        assert_eq!(reordered, expected);
        assert_eq!(work.computed, 0);
        let (removed, work) = analyze(&session, &samples[..4]);
        assert_eq!(
            removed,
            analyze(
                &Arc::new(SeasonMatchSession::new(engine, 0, 0)),
                &samples[..4]
            )
            .0
        );
        assert!(
            removed
                .iter()
                .all(|d| matches!(d.decision, FingerprintDecision::Uncertain(_)))
        );
        assert_eq!(work.computed, 0);
    }

    #[test]
    fn two_files_of_one_episode_keep_separate_intervals_and_one_support_vote() {
        let (engine, mut samples) = fixture(4);
        samples.retain(|e| e.kind == SegmentKind::Intro);
        samples[3].episode = 1;
        samples[3].ledger_id = "another-file-for-episode-1".into();
        samples[3].capture.window = marker::SampleWindow::new(5_000, 185_000);
        let session = Arc::new(SeasonMatchSession::new(engine, 10_000, 32 * 1024 * 1024));
        let (decisions, _) = analyze(&session, &samples);
        assert_eq!(
            decisions[0].decision,
            FingerprintDecision::Verified(marker::boundary::Interval {
                start_ms: 30_000,
                end_ms: 90_000
            })
        );
        assert_eq!(
            decisions[3].decision,
            FingerprintDecision::Verified(marker::boundary::Interval {
                start_ms: 35_000,
                end_ms: 95_000
            })
        );
        assert_ne!(decisions[0].ledger_id, decisions[3].ledger_id);
        let references = vec![samples[0].clone(), samples[1].clone(), samples[3].clone()];
        let (removed, _) = analyze(&session, &references);
        assert!(
            removed
                .iter()
                .all(|d| matches!(d.decision, FingerprintDecision::Uncertain(_)))
        );
    }

    #[test]
    fn pcm_and_chapters_are_live_even_when_all_raw_evidence_is_reused() {
        let (engine, mut samples) = fixture(3);
        let session = Arc::new(SeasonMatchSession::new(
            engine.clone(),
            10_000,
            32 * 1024 * 1024,
        ));
        analyze(&session, &samples);
        // Short, known-aligned PCM retains raw eligibility but loses right guard.
        samples[0].capture.metrics.contiguous_pcm_start_ms = Some(0);
        samples[0].capture.pcm_duration_ms = Some(91_000);
        let (changed, work) = analyze(&session, &samples);
        assert_eq!(work.computed, 0);
        assert!(work.reused > 0);
        assert!(matches!(
            changed[0].decision,
            FingerprintDecision::Uncertain(_)
        ));
        assert_eq!(
            changed,
            analyze(
                &Arc::new(SeasonMatchSession::new(engine.clone(), 0, 0)),
                &samples
            )
            .0
        );
        samples[0].capture.pcm_duration_ms = Some(180_000);
        let chapters = HashMap::from([(
            samples[0].ledger_id.clone(),
            vec![marker::boundary::Interval {
                start_ms: 31_000,
                end_ms: 89_000,
            }],
        )]);
        let run = |e: &dyn marker::FingerprintEngine| {
            marker::matcher::verify_season_fingerprints_with(
                e,
                &samples,
                &chapters,
                &SamplingPolicy::default(),
            )
        };
        let (changed, work) = session.observe("policy-1".into()).measure(run);
        assert_eq!(work.computed, 0);
        assert!(matches!(
            changed[0].decision,
            FingerprintDecision::Uncertain(_)
        ));
        assert_eq!(
            changed,
            Arc::new(SeasonMatchSession::new(engine, 0, 0))
                .observe("policy-1".into())
                .measure(run)
                .0
        );
    }
}
mod native_orientation {
    use super::*;
    use marker::{ChromaprintEngine, FingerprintEngine, PairFingerprintDecision};

    fn block(base: u32, count: u32) -> Vec<u32> {
        (0..count)
            .map(|i| ((base + i) % 4096) << 20 | ((i * 7919 + 31) & 0xfffff))
            .collect()
    }

    fn samples() -> Vec<EpisodeEvidence> {
        let x = block(100, 300);
        let y = block(2200, 300);
        let mut a = block(1000, 250);
        a.extend(x.clone());
        a.extend(block(2700, 80));
        a.extend(y.clone());
        let mut b = block(1500, 250);
        b.extend(y.clone());
        b.extend(block(2800, 80));
        b.extend(x);
        let mut c = block(3000, 250);
        c.extend(y);
        c.extend(block(3300, 300));
        [("z", a), ("a", b), ("c", c)]
            .into_iter()
            .enumerate()
            .map(|(index, (file, words))| EpisodeEvidence {
                sample_id: file.into(),
                ledger_id: file.into(),
                episode: index as u32 + 1,
                source_version: "v1".into(),
                capture_profile_key: "p1".into(),
                kind: SegmentKind::Intro,
                capture: marker::CapturedFingerprint {
                    window: marker::SampleWindow::new(0, 180_000),
                    words,
                    pcm_duration_ms: Some(180_000),
                    metrics: marker::CaptureMetrics {
                        pcm_timeline: marker::PcmTimeline::Contiguous,
                        contiguous_pcm_start_ms: Some(0),
                        ..Default::default()
                    },
                },
                duration_ms: Some(180_000),
            })
            .collect()
    }

    #[test]
    fn native_directional_candidates_match_direct_engine_in_disabled_cold_and_warm_sessions() {
        let samples = samples();
        let direct = |a, b| ChromaprintEngine.compare_evidence(a, b, 15., 240.);
        let forward = direct(&samples[0], &samples[1]);
        let reverse = direct(&samples[1], &samples[0]);
        assert_eq!(
            forward,
            PairFingerprintDecision::Candidates(vec![marker::CommonSegment {
                start1_sec: 77.876_19,
                end1_sec: 115.142_85,
                start2_sec: 30.828_571,
                end2_sec: 68.095_24,
                duration_sec: 37.266_666,
                score: 0.059800664451827246,
            }])
        );
        // Native tie selection chooses X in the reverse direction, rather than Y.
        assert_eq!(
            reverse,
            PairFingerprintDecision::Candidates(vec![marker::CommonSegment {
                start1_sec: 77.876_19,
                end1_sec: 115.142_85,
                start2_sec: 30.828_571,
                end2_sec: 68.095_24,
                duration_sec: 37.266_666,
                score: 0.07641196013289037,
            }])
        );
        assert_ne!(forward, reverse);
        for capacity in [0, 10_000] {
            let session = Arc::new(SeasonMatchSession::new(
                Arc::new(ChromaprintEngine),
                capacity,
                32 * 1024 * 1024,
            ));
            for pass in 0..2 {
                for (a, b, expected) in [
                    (&samples[0], &samples[1], &forward),
                    (&samples[1], &samples[0], &reverse),
                ] {
                    let (actual, work) = session
                        .observe("native".into())
                        .measure(|e| e.compare_evidence(a, b, 15., 240.));
                    assert_eq!(&actual, expected, "capacity={capacity}, pass={pass}");
                    let miss = capacity == 0 || pass == 0;
                    assert_eq!(work.computed, u64::from(miss));
                    assert_eq!(work.reused, u64::from(!miss));
                }
            }
        }
    }

    #[test]
    fn native_file_decisions_match_direct_engine_for_each_input_order() {
        let original = samples();
        let direct = |samples: &[EpisodeEvidence]| {
            marker::matcher::verify_season_fingerprints_with(
                &ChromaprintEngine,
                samples,
                &HashMap::new(),
                &SamplingPolicy::default(),
            )
        };
        assert_eq!(
            direct(&original)[0].decision,
            FingerprintDecision::Verified(marker::boundary::Interval {
                start_ms: 77_876,
                end_ms: 115_143,
            })
        );
        for capacity in [0, 10_000] {
            let session = Arc::new(SeasonMatchSession::new(
                Arc::new(ChromaprintEngine),
                capacity,
                32 * 1024 * 1024,
            ));
            for order in [[0, 1, 2], [2, 1, 0], [1, 0, 2]] {
                let reordered = order.map(|i| original[i].clone());
                let expected = direct(&reordered);
                for pass in 0..2 {
                    let (actual, work) = analyze(&session, &reordered);
                    assert_eq!(actual, expected, "capacity={capacity}, order={order:?}");
                    if capacity == 0 {
                        assert!(work.computed > 0);
                        assert_eq!(work.reused, 0);
                    } else if pass == 1 {
                        assert_eq!(work.computed, 0);
                        assert_eq!(work.compare_ns, 0);
                        assert!(work.reused > 0);
                    }
                }
            }
        }
    }
}
mod resources {
    use super::*;
    use marker::{FingerprintEngine, PairFingerprintDecision};

    fn pair(
        session: &Arc<SeasonMatchSession>,
        a: &EpisodeEvidence,
        b: &EpisodeEvidence,
    ) -> (PairFingerprintDecision, marker::matcher::session::PairWork) {
        session
            .observe("policy-1".into())
            .measure(|e| e.compare_evidence(a, b, 15., 240.))
    }

    #[test]
    fn capacity_eviction_and_oversize_bypass_preserve_uncached_decisions() {
        let (engine, samples) = fixture(4);
        for (pairs, bytes) in [(1, 32 * 1024 * 1024), (10_000, 1), (0, 0)] {
            let session = Arc::new(SeasonMatchSession::new(engine.clone(), pairs, bytes));
            let fresh = Arc::new(SeasonMatchSession::new(engine.clone(), 0, 0));
            assert_eq!(analyze(&session, &samples).0, analyze(&fresh, &samples).0);
            let (again, work) = analyze(&session, &samples);
            assert_eq!(again, analyze(&fresh, &samples).0);
            assert!(
                work.computed > 12,
                "eviction/rejected entries must count repeated real work"
            );
        }
        let session = Arc::new(SeasonMatchSession::new(engine, 1, 32 * 1024 * 1024));
        assert_eq!(pair(&session, &samples[0], &samples[2]).1.computed, 1);
        assert_eq!(pair(&session, &samples[0], &samples[2]).1.reused, 1);
        pair(&session, &samples[0], &samples[4]);
        assert_eq!(pair(&session, &samples[0], &samples[2]).1.computed, 1);
    }

    struct LargeReason;
    impl FingerprintEngine for LargeReason {
        fn extract_at(
            &self,
            _: &std::path::Path,
            _: u32,
            _: u32,
            _: &marker::WorkControl,
        ) -> Result<Vec<u32>, String> {
            unreachable!()
        }
        fn find_common_segment(
            &self,
            _: &[u32],
            _: &[u32],
            _: f32,
            _: f32,
        ) -> Option<marker::CommonSegment> {
            unreachable!()
        }
        fn compare_fingerprints(
            &self,
            _: &[u32],
            _: &[u32],
            _: f32,
            _: f32,
        ) -> PairFingerprintDecision {
            PairFingerprintDecision::Uncertain("x".repeat(40_000))
        }
    }

    #[test]
    fn byte_budget_charges_retained_reason_and_key_storage() {
        let (_, mut samples) = fixture(3);
        let session = Arc::new(SeasonMatchSession::new(
            Arc::new(LargeReason),
            10_000,
            64_000,
        ));
        let (decision, _) = pair(&session, &samples[0], &samples[2]);
        assert_eq!(pair(&session, &samples[0], &samples[2]).1.reused, 1);
        pair(&session, &samples[0], &samples[4]);
        let (recomputed, work) = pair(&session, &samples[0], &samples[2]);
        assert_eq!(decision, recomputed);
        assert_eq!(work.computed, 1);
        // Long source identity alone must also bypass a small global byte budget.
        samples[0].source_version = "v".repeat(65_000);
        pair(&session, &samples[0], &samples[2]);
        assert_eq!(pair(&session, &samples[0], &samples[2]).1.computed, 1);
    }

    #[test]
    fn recently_used_pairs_survive_entry_eviction() {
        let (engine, samples) = fixture(3);
        let session = Arc::new(SeasonMatchSession::new(engine, 2, 32 * 1024 * 1024));
        pair(&session, &samples[0], &samples[2]);
        pair(&session, &samples[0], &samples[4]);
        assert_eq!(pair(&session, &samples[0], &samples[2]).1.reused, 1);
        pair(&session, &samples[2], &samples[4]);
        assert_eq!(pair(&session, &samples[0], &samples[2]).1.reused, 1);
        assert_eq!(pair(&session, &samples[0], &samples[4]).1.computed, 1);
    }

    #[test]
    fn twenty_four_stable_episodes_require_only_1104_ordered_computations() {
        let (engine, samples) = fixture(24);
        let session = Arc::new(SeasonMatchSession::new(
            engine.clone(),
            10_000,
            32 * 1024 * 1024,
        ));
        let uncached = Arc::new(SeasonMatchSession::new(engine, 0, 0));
        let mut computed = 0;
        for count in 1..=24 {
            let current = &samples[..count * 2];
            let (incremental, work) = analyze(&session, current);
            assert_eq!(incremental, analyze(&uncached, current).0);
            computed += work.computed;
        }
        assert_eq!(computed, 1104);
        assert_eq!(analyze(&session, &samples).1.computed, 0);
    }

    struct RendezvousState {
        arrived: usize,
        aborted: bool,
    }

    struct BoundedRendezvous {
        parties: usize,
        state: std::sync::Mutex<RendezvousState>,
        changed: std::sync::Condvar,
    }

    struct RendezvousGuard {
        rendezvous: Arc<BoundedRendezvous>,
        armed: bool,
    }

    impl RendezvousGuard {
        fn disarm(&mut self) {
            self.armed = false;
        }
    }

    impl Drop for RendezvousGuard {
        fn drop(&mut self) {
            if self.armed {
                let mut guard = self
                    .rendezvous
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.aborted = true;
                self.rendezvous.changed.notify_all();
            }
        }
    }

    impl BoundedRendezvous {
        fn new(parties: usize) -> Arc<Self> {
            Arc::new(Self {
                parties,
                state: std::sync::Mutex::new(RendezvousState {
                    arrived: 0,
                    aborted: false,
                }),
                changed: std::sync::Condvar::new(),
            })
        }

        fn guard(self: &Arc<Self>) -> RendezvousGuard {
            RendezvousGuard {
                rendezvous: self.clone(),
                armed: true,
            }
        }

        fn wait(&self) {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.aborted {
                drop(guard);
                panic!("rendezvous aborted");
            }
            guard.arrived += 1;
            if guard.arrived >= self.parties {
                self.changed.notify_all();
                return;
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while guard.arrived < self.parties && !guard.aborted {
                let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now())
                else {
                    guard.aborted = true;
                    self.changed.notify_all();
                    drop(guard);
                    panic!("rendezvous timed out");
                };
                let (next, timeout) = self
                    .changed
                    .wait_timeout(guard, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                guard = next;
                if timeout.timed_out() && guard.arrived < self.parties && !guard.aborted {
                    guard.aborted = true;
                    self.changed.notify_all();
                    drop(guard);
                    panic!("rendezvous timed out");
                }
            }
            if guard.aborted {
                drop(guard);
                panic!("rendezvous aborted");
            }
        }
    }

    struct ConcurrentEngine(Arc<BoundedRendezvous>);

    struct LargeCandidates;
    impl FingerprintEngine for LargeCandidates {
        fn extract_at(
            &self,
            _: &std::path::Path,
            _: u32,
            _: u32,
            _: &marker::WorkControl,
        ) -> Result<Vec<u32>, String> {
            unreachable!()
        }
        fn find_common_segment(
            &self,
            _: &[u32],
            _: &[u32],
            _: f32,
            _: f32,
        ) -> Option<marker::CommonSegment> {
            unreachable!()
        }
        fn compare_fingerprints(
            &self,
            _: &[u32],
            _: &[u32],
            _: f32,
            _: f32,
        ) -> PairFingerprintDecision {
            PairFingerprintDecision::Candidates(vec![
                common_segment((30., 90.), (30., 90.), 0.5);
                4_000
            ])
        }
    }

    #[test]
    fn oversized_candidate_vectors_bypass_storage_without_losing_candidates() {
        let (_, samples) = fixture(2);
        let session = Arc::new(SeasonMatchSession::new(
            Arc::new(LargeCandidates),
            10_000,
            64_000,
        ));
        let (cold, _) = pair(&session, &samples[0], &samples[2]);
        let (again, work) = pair(&session, &samples[0], &samples[2]);
        assert_eq!(again, cold);
        assert!(
            matches!(again, PairFingerprintDecision::Candidates(ref candidates) if candidates.len() == 4_000)
        );
        assert_eq!(work.computed, 1);
        assert_eq!(work.reused, 0);
    }
    impl FingerprintEngine for ConcurrentEngine {
        fn extract_at(
            &self,
            _: &std::path::Path,
            _: u32,
            _: u32,
            _: &marker::WorkControl,
        ) -> Result<Vec<u32>, String> {
            unreachable!()
        }
        fn find_common_segment(
            &self,
            _: &[u32],
            _: &[u32],
            _: f32,
            _: f32,
        ) -> Option<marker::CommonSegment> {
            unreachable!()
        }
        fn compare_fingerprints(
            &self,
            _: &[u32],
            _: &[u32],
            _: f32,
            _: f32,
        ) -> PairFingerprintDecision {
            self.0.wait();
            PairFingerprintDecision::NoMatch
        }
    }

    #[test]
    fn concurrent_duplicate_misses_are_attributed_to_each_actual_invocation() {
        let (_, samples) = fixture(2);
        let rendezvous = BoundedRendezvous::new(2);
        let session = Arc::new(SeasonMatchSession::new(
            Arc::new(ConcurrentEngine(rendezvous.clone())),
            10_000,
            32 * 1024 * 1024,
        ));
        std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                let mut guard = rendezvous.guard();
                let result = pair(&session, &samples[0], &samples[2]);
                guard.disarm();
                result
            });
            let second = scope.spawn(|| {
                let mut guard = rendezvous.guard();
                let result = pair(&session, &samples[0], &samples[2]);
                guard.disarm();
                result
            });
            for result in [first.join().unwrap(), second.join().unwrap()] {
                assert_eq!(result.0, PairFingerprintDecision::NoMatch);
                assert_eq!(result.1.computed, 1);
                assert_eq!(result.1.reused, 0);
            }
        });
        assert_eq!(pair(&session, &samples[0], &samples[2]).1.reused, 1);
    }
}
mod typed {
    use super::*;
    use marker::{FingerprintEngine, PairFingerprintDecision};

    struct Unknown;

    #[test]
    fn native_silence_and_completed_absence_keep_their_typed_states_on_reversal() {
        let (_, samples) = fixture(2);
        let session = Arc::new(SeasonMatchSession::new(
            Arc::new(marker::ChromaprintEngine),
            10_000,
            32 * 1024 * 1024,
        ));
        for (words_a, words_b, expected) in [
            (
                vec![7, 7],
                vec![1, 2],
                PairFingerprintDecision::Uncertain("constant_or_silent_fingerprint".into()),
            ),
            (
                vec![1, 2],
                vec![0xfff0_0003, 0xfff0_0004],
                PairFingerprintDecision::NoMatch,
            ),
        ] {
            let mut a = samples[0].clone();
            let mut b = samples[2].clone();
            a.capture.words = words_a;
            b.capture.words = words_b;
            let (cold, work) = session
                .observe("p".into())
                .measure(|e| e.compare_evidence(&a, &b, 15., 240.));
            assert_eq!(cold, expected);
            assert_eq!(work.computed, 1);
            let (reverse, work) = session
                .observe("p".into())
                .measure(|e| e.compare_evidence(&b, &a, 15., 240.));
            assert_eq!(reverse, expected);
            assert_eq!(work.computed, 1);
            assert_eq!(work.reused, 0);
            for (first, second) in [(&a, &b), (&b, &a)] {
                let (warm, work) = session
                    .observe("p".into())
                    .measure(|e| e.compare_evidence(first, second, 15., 240.));
                assert_eq!(warm, expected);
                assert_eq!(work.computed, 0);
                assert_eq!(work.reused, 1);
            }
        }
    }
    impl FingerprintEngine for Unknown {
        fn extract_at(
            &self,
            _: &std::path::Path,
            _: u32,
            _: u32,
            _: &marker::WorkControl,
        ) -> Result<Vec<u32>, String> {
            unreachable!()
        }
        fn find_common_segment(
            &self,
            _: &[u32],
            _: &[u32],
            _: f32,
            _: f32,
        ) -> Option<marker::CommonSegment> {
            None
        }
    }

    #[test]
    fn typed_unknown_absence_and_native_rejection_survive_hits() {
        let (_, samples) = fixture(3);
        for (engine, expected) in [
            (
                Arc::new(Unknown) as Arc<dyn FingerprintEngine>,
                FingerprintDecision::Uncertain(
                    "pair_comparison_unresolved: engine_did_not_establish_absence".into(),
                ),
            ),
            (
                Arc::new(MockVerificationEngine::default()),
                FingerprintDecision::NoMatch,
            ),
        ] {
            let session = Arc::new(SeasonMatchSession::new(engine, 10_000, 32 * 1024 * 1024));
            let (cold, _) = analyze(&session, &samples);
            let (warm, work) = analyze(&session, &samples);
            assert_eq!(warm, cold);
            assert_eq!(warm[0].decision, expected);
            assert_eq!(work.computed, 0);
            assert_eq!(work.reused, 6);
        }
        let session = Arc::new(SeasonMatchSession::new(
            Arc::new(marker::ChromaprintEngine),
            10_000,
            32 * 1024 * 1024,
        ));
        let a = &samples[0];
        let b = &samples[2];
        let run = |engine: &dyn FingerprintEngine| engine.compare_evidence(a, b, 10_000., 20_000.);
        let (cold, _) = session.observe("long-policy".into()).measure(run);
        assert_eq!(
            cold,
            PairFingerprintDecision::Uncertain("native_candidates_rejected".into())
        );
        let (warm, work) = session.observe("long-policy".into()).measure(run);
        assert_eq!(warm, cold);
        assert_eq!(work.computed, 0);
        assert_eq!(work.reused, 1);
    }

    #[test]
    fn each_argument_order_keeps_its_complete_multi_candidate_result() {
        let mut engine = MockVerificationEngine::default();
        let first = common_segment((30., 90.), (45., 105.), 0.2);
        let second = common_segment((110., 140.), (120., 150.), 0.7);
        engine
            .returns
            .insert((1, 2), vec![first.clone(), second.clone()]);
        let (_, samples) = fixture(2);
        let a = &samples[0];
        let b = &samples[2];
        // The injected engine explicitly guarantees typed/candidate projection agreement.
        assert_eq!(
            engine.compare_fingerprints(&a.capture.words, &b.capture.words, 15., 240.),
            PairFingerprintDecision::Candidates(engine.find_common_segments(
                &a.capture.words,
                &b.capture.words,
                15.,
                240.
            ))
        );
        let session = Arc::new(SeasonMatchSession::new(
            Arc::new(engine),
            10_000,
            32 * 1024 * 1024,
        ));
        let (_, cold) = session
            .observe("p".into())
            .measure(|e| e.compare_evidence(b, a, 15., 240.));
        assert_eq!(cold.computed, 1);
        let (forward, cold) = session
            .observe("p".into())
            .measure(|e| e.compare_evidence(a, b, 15., 240.));
        assert_eq!(
            forward,
            PairFingerprintDecision::Candidates(vec![first, second])
        );
        assert_eq!(cold.computed, 1);
        assert_eq!(cold.reused, 0);
        let (reverse, work) = session
            .observe("p".into())
            .measure(|e| e.compare_evidence(b, a, 15., 240.));
        assert_eq!(
            reverse,
            PairFingerprintDecision::Candidates(vec![
                common_segment((45., 105.), (30., 90.), 0.2),
                common_segment((120., 150.), (110., 140.), 0.7)
            ])
        );
        assert_eq!(work.computed, 0);
        let (_, changed_min) = session
            .observe("p".into())
            .measure(|e| e.compare_evidence(a, b, 15.000_001, 240.));
        assert_eq!(changed_min.computed, 1);
        let (_, changed_max) = session
            .observe("p".into())
            .measure(|e| e.compare_evidence(a, b, 15., 239.999_98));
        assert_eq!(changed_max.computed, 1);
    }

    #[test]
    fn adaptive_model_template_and_boundary_share_raw_cache_but_not_final_outcomes() {
        let (engine, samples) = fixture(4);
        let session = Arc::new(SeasonMatchSession::new(
            engine.clone(),
            10_000,
            32 * 1024 * 1024,
        ));
        let policy = SamplingPolicy::default();
        let pipeline = |e: &dyn FingerprintEngine| {
            let models = marker::build_season_models(e, &samples, &policy);
            let context = marker::TemplateContext {
                models,
                references: samples
                    .iter()
                    .map(|e| (e.sample_id.clone(), e.clone()))
                    .collect(),
            };
            samples
                .iter()
                .map(|target| marker::verify_template_window(e, target, &context, &policy))
                .collect::<Vec<_>>()
        };
        let (cold, work) = session.observe("policy-1".into()).measure(pipeline);
        assert_eq!(work.computed, 24);
        assert!(
            work.reused >= 24,
            "template and final-boundary visits are real hits"
        );
        assert!(
            cold.iter()
                .all(|d| matches!(d, marker::VerificationOutcome::Verified(_)))
        );
        let (warm, work) = session.observe("policy-1".into()).measure(pipeline);
        assert_eq!(
            serde_json::to_value(&warm).unwrap(),
            serde_json::to_value(&cold).unwrap()
        );
        assert_eq!(work.computed, 0);
        let (fresh, _) = Arc::new(SeasonMatchSession::new(engine, 0, 0))
            .observe("policy-1".into())
            .measure(pipeline);
        assert_eq!(
            serde_json::to_value(&warm).unwrap(),
            serde_json::to_value(&fresh).unwrap()
        );
    }
}

fn fixture(count: u32) -> (Arc<MockVerificationEngine>, Vec<EpisodeEvidence>) {
    let mut engine = MockVerificationEngine::default();
    for a in 1..=count {
        for b in a + 1..=count {
            engine
                .returns
                .insert((a, b), vec![common_segment((30., 90.), (30., 90.), 0.5)]);
        }
    }
    let samples = (1..=count)
        .flat_map(|episode| {
            [SegmentKind::Intro, SegmentKind::Outro].map(move |kind| {
                let start = if kind == SegmentKind::Intro {
                    0
                } else {
                    900_000 + i64::from(episode) * 1_000
                };
                make_target_evidence(
                    &format!("{episode}-{kind:?}"),
                    episode,
                    kind,
                    episode,
                    start,
                    start + 180_000,
                )
            })
        })
        .collect();
    (Arc::new(engine), samples)
}

fn analyze(
    session: &Arc<SeasonMatchSession>,
    samples: &[EpisodeEvidence],
) -> (
    Vec<EpisodeFingerprintDecision>,
    marker::matcher::session::PairWork,
) {
    session.observe("policy-1".into()).measure(|engine| {
        marker::matcher::verify_season_fingerprints_with(
            engine,
            samples,
            &HashMap::new(),
            &SamplingPolicy::default(),
        )
    })
}

#[test]
fn incremental_analysis_reuses_raw_pairs_and_rechecks_each_file_boundary() {
    let (engine, samples) = fixture(4);
    let session = Arc::new(SeasonMatchSession::new(
        engine.clone(),
        10_000,
        32 * 1024 * 1024,
    ));
    let (_, initial) = analyze(&session, &samples[..6]);
    assert_eq!(initial.computed, 12);
    assert!(
        initial.reused >= 6,
        "boundary reviews must use the same cache"
    );
    let (incremental, work) = analyze(&session, &samples);
    assert_eq!(
        incremental,
        marker::matcher::verify_season_fingerprints_with(
            engine.as_ref(),
            &samples,
            &HashMap::new(),
            &SamplingPolicy::default()
        )
    );
    let fresh = Arc::new(SeasonMatchSession::new(engine, 0, 0));
    assert_eq!(incremental, analyze(&fresh, &samples).0);
    assert_eq!(work.computed, 12);
    assert!(work.reused >= 24);
    assert_eq!(incremental.len(), 8);
    for decision in incremental {
        let start = if decision.kind == SegmentKind::Intro {
            0
        } else {
            900_000 + i64::from(decision.episode) * 1_000
        };
        assert_eq!(decision.ledger_id, format!("ledger-{}", decision.episode));
        assert_eq!(
            decision.decision,
            FingerprintDecision::Verified(marker::boundary::Interval {
                start_ms: start + 30_000,
                end_ms: start + 90_000
            })
        );
    }
    let (_, warm) = analyze(&session, &samples);
    assert_eq!(warm.computed, 0);
    assert_eq!(warm.compare_ns, 0);
    assert!(warm.reused >= 36);
}
