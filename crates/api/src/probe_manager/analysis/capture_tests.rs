use super::observations_to_cost_summary;

#[test]
fn cost_summary_groups_by_job_ledger_kind_subtracts_first_pcm_and_tracks_fallbacks() {
    let mk_metrics = |elapsed: u64, first_pcm: Option<u64>, complete: bool| {
        serde_json::to_string(&marker::CaptureMetrics {
            elapsed_ms: elapsed,
            capture_process_ms: Some(elapsed),
            time_to_first_pcm_ms: first_pcm,
            measurement_complete: complete,
            ..Default::default()
        })
        .unwrap()
    };
    // Interleave attempts across episodes, jobs, and kinds using real planner phases.
    let attempts = vec![
        store::StoredFingerprintAttempt {
            attempt_id: "a1".into(),
            job_id: "j1".into(),
            ledger_id: "ep1".into(),
            kind: "intro".into(),
            window_start_ms: 230_000,
            window_end_ms: 400_000, // 170s long fast_verify (> 160s)
            phase: "fast_verify".into(),
            started_at_ms: 100,
            finished_at_ms: Some(2_600),
            status: "succeeded".into(),
            error_kind: None,
            metrics_json: mk_metrics(2_500, Some(500), true),
        },
        store::StoredFingerprintAttempt {
            attempt_id: "a2".into(),
            job_id: "j1".into(),
            ledger_id: "ep2".into(),
            kind: "intro".into(),
            window_start_ms: 10_000,
            window_end_ms: 110_000,
            phase: "fast_verify".into(),
            started_at_ms: 200,
            finished_at_ms: Some(1_200),
            status: "failed".into(),
            error_kind: Some("timeout".into()),
            metrics_json: mk_metrics(1_000, None, false),
        },
        store::StoredFingerprintAttempt {
            attempt_id: "a-short-full".into(),
            job_id: "j2".into(),
            ledger_id: "ep9".into(),
            kind: "intro".into(),
            window_start_ms: 0,
            window_end_ms: 130_000, // 130s short full_window (< 160s) must NOT count as fast_verify
            phase: "full_window".into(),
            started_at_ms: 250,
            finished_at_ms: Some(1_250),
            status: "failed".into(),
            error_kind: Some("timeout".into()),
            metrics_json: mk_metrics(1_000, None, false),
        },
        store::StoredFingerprintAttempt {
            attempt_id: "a3".into(),
            job_id: "j1".into(),
            ledger_id: "ep1".into(),
            kind: "intro".into(),
            window_start_ms: 0,
            window_end_ms: 180_000,
            phase: "fallback_full_window".into(),
            started_at_ms: 3_000,
            finished_at_ms: Some(7_100),
            status: "succeeded".into(),
            error_kind: None,
            metrics_json: mk_metrics(4_100, Some(500), true),
        },
        store::StoredFingerprintAttempt {
            attempt_id: "a4".into(),
            job_id: "j1".into(),
            ledger_id: "ep3".into(),
            kind: "intro".into(),
            window_start_ms: 10_000,
            window_end_ms: 110_000,
            phase: "fast_verify".into(),
            started_at_ms: 4_000,
            finished_at_ms: Some(6_500),
            status: "succeeded".into(),
            error_kind: None,
            metrics_json: mk_metrics(2_500, Some(500), true),
        },
        // Outro fallback in another kind must NOT mark ep3's intro fast_verify as fallen back.
        store::StoredFingerprintAttempt {
            attempt_id: "a5".into(),
            job_id: "j1".into(),
            ledger_id: "ep3".into(),
            kind: "outro".into(),
            window_start_ms: 1_200_000,
            window_end_ms: 1_380_000,
            phase: "fallback_full_window".into(),
            started_at_ms: 4_500,
            finished_at_ms: Some(8_600),
            status: "succeeded".into(),
            error_kind: None,
            metrics_json: mk_metrics(4_100, Some(500), true),
        },
    ];

    let summary = observations_to_cost_summary(&attempts);
    assert_eq!(summary.measured_samples, 4);
    assert_eq!(summary.median_first_pcm_ms, Some(500));
    assert_eq!(summary.recent_fast_attempts, 3);
    assert_eq!(summary.recent_fallbacks, 2);
}

#[test]
fn clean_eof_tail_capture_admits_sub_500ms_shortfall_only_at_media_end() {
    let mut capture = marker::CapturedFingerprint {
        window: marker::SampleWindow::new(1_320_000, 1_500_000),
        words: vec![1; 400],
        pcm_duration_ms: Some(179_680), // 320ms shortfall (< 500ms)
        metrics: marker::CaptureMetrics {
            time_mapping_version: 3,
            pcm_frame_ms: 20,
            ffmpeg_exit_code: Some(0),
            audio_stream_index: Some(0),
            source_facts: Some(marker::CaptureSourceFacts {
                audio_stream_index: 0,
                format_start_time_us: Some(0),
                stream_start_pts: Some(0),
                stream_time_base: Some("1/16000".into()),
                codec_name: Some("aac".into()),
                native_sample_rate: Some(48_000),
                audio_channels: Some(2),
                provenance: "fixture".into(),
            }),
            pcm_timeline: marker::PcmTimeline::Contiguous,
            contiguous_pcm_start_ms: Some(1_320_000),
            ..Default::default()
        },
    };
    assert!(
        super::super::intro_search::complete_or_clean_eof_pcm(&capture, Some(1_500_000)),
        "clean EOF tail with 320ms shortfall must be admitted"
    );
    assert!(
        !super::super::intro_search::complete_or_clean_eof_pcm(&capture, Some(1_600_000)),
        "interior window short by 320ms must stay incomplete"
    );
    capture.metrics.ffmpeg_exit_code = Some(1);
    assert!(
        !super::super::intro_search::complete_or_clean_eof_pcm(&capture, Some(1_500_000)),
        "non-zero ffmpeg exit code must never qualify as clean EOF"
    );
}
