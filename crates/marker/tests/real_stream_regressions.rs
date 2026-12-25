//! TDD regressions for real-world 115 stream findings:
//! 1. v=4 quantized AAC ±1ms Matroska tick cliff in complete_pcm / complete_eof_pcm / complete_guards / adaptive verify.
//! 2. Bounded WEB-DL splice micro-overlap (-16ms..-34ms) in TimelineObserver.
//! 3. Cold-open splitting platform bumper + OP template coverage gate.

use marker::adaptive::{
    EpisodeEvidence, SamplingPolicy, SegmentKind, TemplateContext, TemplateModel,
    TemplateReference, VerificationOutcome, verify_template_window,
};
use marker::boundary::evidence::{complete_eof_pcm, complete_guards, complete_pcm};
use marker::boundary::{BoundaryPolicy, Interval};
use marker::fingerprint::capture_types::{
    CaptureMetrics, CaptureSourceFacts, CapturedFingerprint, PcmTimeline, QuantizedPcmMapping,
    SampleWindow,
};
use marker::matcher::{FingerprintDecision, verify_season_fingerprints_with};
use marker::{CommonSegment, FingerprintEngine, PairFingerprintDecision, WorkControl};
use std::collections::HashMap;
use std::path::Path;

fn mkv_aac_source() -> CaptureSourceFacts {
    CaptureSourceFacts {
        audio_stream_index: 1,
        format_start_time_us: Some(0),
        stream_start_pts: Some(0),
        stream_time_base: Some("1/1000".into()),
        codec_name: Some("aac".into()),
        native_sample_rate: Some(48_000),
        audio_channels: Some(2),
        provenance: "real-115-mkv".into(),
    }
}

fn make_v4_capture(
    window: SampleWindow,
    origin_min_us: i64,
    origin_max_us: i64,
    sample_count: u64,
) -> CapturedFingerprint {
    let decoded_native = (sample_count as u128 * 48_000 / 16_000) as u64;
    let packet_count = decoded_native.div_ceil(1024);
    CapturedFingerprint {
        window,
        words: (0..1200u32).map(|i| i.wrapping_mul(2654435761)).collect(),
        pcm_duration_ms: Some((sample_count / 16) as i64),
        metrics: CaptureMetrics {
            quantized_mapping: Some(QuantizedPcmMapping {
                origin_min_us,
                origin_max_us,
                native_sample_rate: 48_000,
                source_tick_us: 1000,
                packet_count,
                block_anchors: 50,
                decoded_native_samples: decoded_native,
                codec_native_samples: packet_count * 1024,
                encoded_payload_sha256: "a".repeat(64),
                proof_version: 1,
            }),
            pcm_timeline: PcmTimeline::Contiguous,
            contiguous_pcm_start_ms: None,
            source_facts: Some(mkv_aac_source()),
            audio_stream_index: Some(1),
            time_mapping_version: 4,
            pcm_frame_ms: 20,
            sample_count: Some(sample_count),
            pcm_bytes: sample_count * 2,
            ffmpeg_exit_code: Some(0),
            ..Default::default()
        },
    }
}

struct FixedOutroEngine {
    start_sec: f32,
    end_sec: f32,
}

impl FingerprintEngine for FixedOutroEngine {
    fn extract_at(&self, _: &Path, _: u32, _: u32, _: &WorkControl) -> Result<Vec<u32>, String> {
        Ok(vec![1; 128])
    }
    fn find_common_segment(&self, _: &[u32], _: &[u32], _: f32, _: f32) -> Option<CommonSegment> {
        Some(CommonSegment {
            start1_sec: self.start_sec,
            end1_sec: self.end_sec,
            start2_sec: self.start_sec,
            end2_sec: self.end_sec,
            duration_sec: self.end_sec - self.start_sec,
            score: 0.04,
        })
    }
    fn compare_evidence(
        &self,
        _: &EpisodeEvidence,
        _: &EpisodeEvidence,
        min_s: f32,
        max_s: f32,
    ) -> PairFingerprintDecision {
        match self.find_common_segment(&[], &[], min_s, max_s) {
            Some(seg) => PairFingerprintDecision::Candidates(vec![seg]),
            None => PairFingerprintDecision::NoMatch,
        }
    }
}

struct NoMatchEngine;
impl FingerprintEngine for NoMatchEngine {
    fn extract_at(&self, _: &Path, _: u32, _: u32, _: &WorkControl) -> Result<Vec<u32>, String> {
        Ok(vec![1; 128])
    }
    fn find_common_segment(&self, _: &[u32], _: &[u32], _: f32, _: f32) -> Option<CommonSegment> {
        None
    }
    fn compare_evidence(
        &self,
        _: &EpisodeEvidence,
        _: &EpisodeEvidence,
        _: f32,
        _: f32,
    ) -> PairFingerprintDecision {
        PairFingerprintDecision::NoMatch
    }
}

#[test]
fn v4_quantized_outro_near_eof_passes_completeness_and_guards() {
    // Real《折月亮》S01E01 Outro measurements:
    // window [2_547_160..2_727_160], origin_min=2_547_159_509, origin_max=2_547_160_465, 180s PCM.
    let dur = 2_727_160i64;
    let outro = make_v4_capture(
        SampleWindow::new(2_547_160, dur),
        2_547_159_509,
        2_547_160_465,
        180_000 * 16,
    );
    assert!(complete_pcm(&outro));
    assert!(complete_eof_pcm(&outro, Some(dur)));
    let candidate = Interval {
        start_ms: 2_547_160 + 25_130,
        end_ms: 2_547_160 + 177_300,
    };
    assert!(complete_guards(
        &outro,
        candidate,
        SegmentKind::Outro,
        Some(dur),
        &BoundaryPolicy::default(),
    ));

    // Clean EOF with 200ms audio-shorter-than-video shortfall also passes complete_eof_pcm & guards.
    let short_eof = make_v4_capture(
        SampleWindow::new(2_547_160, dur),
        2_547_159_509,
        2_547_160_465,
        179_800 * 16,
    );
    assert!(!complete_pcm(&short_eof));
    assert!(complete_eof_pcm(&short_eof, Some(dur)));
    assert!(complete_guards(
        &short_eof,
        candidate,
        SegmentKind::Outro,
        Some(dur),
        &BoundaryPolicy::default(),
    ));

    // Negative controls: unmeasured endpoint (> coverage.end_ms), truncated stream, and leading loss fail.
    assert!(!complete_guards(
        &outro,
        Interval {
            start_ms: 2_572_290,
            end_ms: dur,
        },
        SegmentKind::Outro,
        Some(dur),
        &BoundaryPolicy::default(),
    ));
    let truncated = make_v4_capture(
        SampleWindow::new(2_547_160, dur),
        2_547_159_509,
        2_547_160_465,
        100_000 * 16,
    );
    assert!(!complete_pcm(&truncated));
    assert!(!complete_eof_pcm(&truncated, Some(dur)));
    let leading_loss = make_v4_capture(
        SampleWindow::new(2_547_160, dur),
        2_547_170_000,
        2_547_170_956,
        180_000 * 16,
    );
    assert!(!complete_pcm(&leading_loss));
    assert!(!complete_eof_pcm(&leading_loss, Some(dur)));
}

#[test]
fn v4_quantized_outro_verifies_season_and_adaptive_no_match() {
    let dur = 2_727_160i64;
    let outro = make_v4_capture(
        SampleWindow::new(2_547_160, dur),
        2_547_159_509,
        2_547_160_465,
        180_000 * 16,
    );
    let candidate = Interval {
        start_ms: 2_547_160 + 25_130,
        end_ms: 2_547_160 + 177_300,
    };
    let episodes: Vec<EpisodeEvidence> = (1..=3)
        .map(|ep| EpisodeEvidence {
            sample_id: format!("s{ep}"),
            ledger_id: format!("l{ep}"),
            episode: ep,
            source_version: "v1".into(),
            capture_profile_key: "mkv-aac-v4".into(),
            kind: SegmentKind::Outro,
            capture: outro.clone(),
            duration_ms: Some(dur),
        })
        .collect();
    let engine = FixedOutroEngine {
        start_sec: 25.13,
        end_sec: 177.30,
    };
    let policy = SamplingPolicy::default();
    let decisions = verify_season_fingerprints_with(&engine, &episodes, &HashMap::new(), &policy);
    for d in &decisions {
        assert!(
            matches!(d.decision, FingerprintDecision::Verified(_)),
            "expected Verified v=4 outro, got {:?}",
            d.decision
        );
    }

    let templates = TemplateContext {
        models: vec![TemplateModel {
            model_id: "m1".into(),
            version: 1,
            kind: SegmentKind::Outro,
            references: episodes[..2]
                .iter()
                .map(|e| TemplateReference {
                    sample_id: e.sample_id.clone(),
                    ledger_id: e.ledger_id.clone(),
                    episode: e.episode,
                    source_version: e.source_version.clone(),
                    match_interval_ms: (candidate.start_ms, candidate.end_ms),
                    match_from_end_ms: None,
                })
                .collect(),
            expected_duration_ms: candidate.end_ms - candidate.start_ms,
            is_stable: true,
        }],
        references: episodes[..2]
            .iter()
            .map(|e| (e.sample_id.clone(), e.clone()))
            .collect(),
    };
    let no_match = verify_template_window(&NoMatchEngine, &episodes[2], &templates, &policy);
    assert!(
        matches!(no_match, VerificationOutcome::NoMatch { .. }),
        "complete v=4 references must confirm NoMatch instead of unusable_reference_fingerprint, got {no_match:?}"
    );
}

struct PairSegEngine(CommonSegment);
impl FingerprintEngine for PairSegEngine {
    fn extract_at(&self, _: &Path, _: u32, _: u32, _: &WorkControl) -> Result<Vec<u32>, String> {
        Ok(vec![1; 128])
    }
    fn find_common_segment(&self, _: &[u32], _: &[u32], _: f32, _: f32) -> Option<CommonSegment> {
        Some(self.0.clone())
    }
    fn compare_evidence(
        &self,
        _: &EpisodeEvidence,
        _: &EpisodeEvidence,
        _: f32,
        _: f32,
    ) -> PairFingerprintDecision {
        PairFingerprintDecision::Candidates(vec![self.0.clone()])
    }
}

fn make_v3_evidence(
    sample_id: &str,
    episode: u32,
    kind: SegmentKind,
    start_ms: i64,
    end_ms: i64,
    duration_ms: i64,
) -> EpisodeEvidence {
    EpisodeEvidence {
        sample_id: sample_id.into(),
        ledger_id: format!("ledger-{episode}"),
        episode,
        source_version: "v1".into(),
        capture_profile_key: "v3".into(),
        kind,
        capture: CapturedFingerprint {
            window: SampleWindow::new(start_ms, end_ms),
            words: (0..1200u32).map(|i| i.wrapping_mul(2654435761)).collect(),
            pcm_duration_ms: Some(end_ms - start_ms),
            metrics: CaptureMetrics {
                time_mapping_version: 3,
                pcm_timeline: PcmTimeline::Contiguous,
                contiguous_pcm_start_ms: Some(start_ms),
                ffmpeg_exit_code: Some(0),
                ..Default::default()
            },
        },
        duration_ms: Some(duration_ms),
    }
}

fn build_bumper_template_ctx(
    kind: SegmentKind,
    tpl_start: i64,
    tpl_end: i64,
    ref_win: (i64, i64),
    dur: i64,
) -> TemplateContext {
    let r1 = make_v3_evidence("ref-2", 2, kind, ref_win.0, ref_win.1, dur);
    let r2 = make_v3_evidence("ref-3", 3, kind, ref_win.0, ref_win.1, dur);
    TemplateContext {
        models: vec![TemplateModel {
            model_id: "m-bumper".into(),
            version: 1,
            kind,
            references: vec![
                TemplateReference {
                    sample_id: r1.sample_id.clone(),
                    ledger_id: r1.ledger_id.clone(),
                    episode: r1.episode,
                    source_version: "v1".into(),
                    match_interval_ms: (tpl_start, tpl_end),
                    match_from_end_ms: None,
                },
                TemplateReference {
                    sample_id: r2.sample_id.clone(),
                    ledger_id: r2.ledger_id.clone(),
                    episode: r2.episode,
                    source_version: "v1".into(),
                    match_interval_ms: (tpl_start, tpl_end),
                    match_from_end_ms: None,
                },
            ],
            expected_duration_ms: tpl_end - tpl_start,
            is_stable: true,
        }],
        references: HashMap::from([(r1.sample_id.clone(), r1), (r2.sample_id.clone(), r2)]),
    }
}

#[test]
fn cold_open_splitting_platform_bumper_and_op_verifies_with_strict_controls() {
    let (policy, dur) = (SamplingPolicy::default(), 2_700_000i64);
    let ctx_intro = build_bumper_template_ctx(SegmentKind::Intro, 0, 112_047, (0, 180_000), dur);
    let target_e01 = make_v3_evidence("ep-1", 1, SegmentKind::Intro, 120_000, 420_000, dur);
    let op_seg = CommonSegment {
        start1_sec: 12.753,
        end1_sec: 102.389,
        start2_sec: 22.411,
        end2_sec: 112.047,
        duration_sec: 89.636,
        score: 0.05,
    };
    match verify_template_window(
        &PairSegEngine(op_seg.clone()),
        &target_e01,
        &ctx_intro,
        &policy,
    ) {
        VerificationOutcome::Verified(v) => {
            assert_eq!(
                (v.start_ms, v.end_ms, v.supporting_episodes),
                (132_753, 222_389, 2)
            );
        }
        other => panic!("bumper-split cold-open OP must verify, got {other:?}"),
    }

    let missing_end = CommonSegment {
        start2_sec: 0.0,
        end2_sec: 89.636,
        ..op_seg.clone()
    };
    let short_suffix = CommonSegment {
        end1_sec: 52.753,
        start2_sec: 72.047,
        duration_sec: 40.0,
        ..op_seg.clone()
    };
    let ctx_non_head =
        build_bumper_template_ctx(SegmentKind::Intro, 30_000, 142_047, (0, 180_000), dur);
    let non_head_seg = CommonSegment {
        start2_sec: 52.411,
        end2_sec: 142.047,
        ..op_seg.clone()
    };
    let ctx_outro = build_bumper_template_ctx(
        SegmentKind::Outro,
        2_520_000,
        2_632_047,
        (2_520_000, dur),
        dur,
    );
    let target_outro = make_v3_evidence("ep-1-outro", 1, SegmentKind::Outro, 2_520_000, dur, dur);
    let clipped_target =
        make_v3_evidence("ep-1-clip", 1, SegmentKind::Intro, 132_000, 420_000, dur);
    let clipped_seg = CommonSegment {
        start1_sec: 0.753,
        end1_sec: 90.389,
        ..op_seg.clone()
    };
    for (seg, tgt, ctx) in [
        (missing_end, &target_e01, &ctx_intro),
        (short_suffix, &target_e01, &ctx_intro),
        (non_head_seg, &target_e01, &ctx_non_head),
        (op_seg, &target_outro, &ctx_outro),
        (clipped_seg, &clipped_target, &ctx_intro),
    ] {
        assert!(matches!(
            verify_template_window(&PairSegEngine(seg), tgt, ctx, &policy),
            VerificationOutcome::NeedsFullWindow { .. }
        ));
    }
}

fn spawn_range_server(
    mkv: std::path::PathBuf,
    file_size: u64,
) -> (
    u16,
    std::sync::Arc<std::sync::atomic::AtomicU64>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let bytes_sent = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let (sent_srv, stop_srv) = (bytes_sent.clone(), stop.clone());
    let server = std::thread::spawn(move || {
        while !stop_srv.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            };
            let (sent_c, mkv_c) = (sent_srv.clone(), mkv.clone());
            std::thread::spawn(move || {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut req = [0u8; 4096];
                let Ok(n) = stream.read(&mut req) else { return };
                let header = String::from_utf8_lossy(&req[..n]);
                let (mut start, mut end, mut is_range) = (0u64, file_size - 1, false);
                for line in header.lines() {
                    if let Some(val) = line
                        .strip_prefix("Range: bytes=")
                        .or_else(|| line.strip_prefix("range: bytes="))
                    {
                        let parts: Vec<&str> = val.trim().split('-').collect();
                        start = parts
                            .first()
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or(0);
                        if let Some(e) = parts.get(1).and_then(|s| s.parse::<u64>().ok()) {
                            end = e.min(file_size - 1);
                        }
                        is_range = true;
                    }
                }
                let len = end.saturating_sub(start) + 1;
                let resp = if is_range {
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{file_size}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
                    )
                };
                if stream.write_all(resp.as_bytes()).is_err() {
                    return;
                }
                let Ok(mut f) = std::fs::File::open(&mkv_c) else {
                    return;
                };
                if f.seek(SeekFrom::Start(start)).is_err() {
                    return;
                }
                let (mut rem, mut buf) = (len, [0u8; 65536]);
                while rem > 0 {
                    let want = (rem as usize).min(buf.len());
                    let Ok(r) = f.read(&mut buf[..want]) else {
                        break;
                    };
                    if r == 0 || stream.write_all(&buf[..r]).is_err() {
                        break;
                    }
                    sent_c.fetch_add(r as u64, Ordering::Relaxed);
                    rem -= r as u64;
                }
            });
        }
    });
    (port, bytes_sent, stop, server)
}

#[test]
fn remote_strm_v4_outro_seeks_via_cues_without_scanning_whole_file_and_preserves_pcm() {
    use marker::{CaptureRequest, ChromaprintEngine, FingerprintCaptureEngine};
    use std::process::Command;
    use std::sync::atomic::Ordering;

    let dir = tempfile::tempdir().unwrap();
    let mkv = dir.path().join("remote-outro.mkv");
    let status = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-nostdin",
            "-y",
            "-threads",
            "1",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=480x270:rate=24:duration=60",
            "-f",
            "lavfi",
            "-i",
            "anoisesrc=seed=42:sample_rate=48000:duration=60",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-g",
            "48",
            "-b:v",
            "1200k",
            "-c:a",
            "aac",
            "-ac",
            "2",
        ])
        .arg(&mkv)
        .status()
        .unwrap();
    assert!(status.success());
    let file_size = std::fs::metadata(&mkv).unwrap().len();
    assert!(
        file_size > 2_000_000,
        "fixture should be multi-MB: {file_size}"
    );

    let (port, bytes_sent, stop, server) = spawn_range_server(mkv.clone(), file_size);
    let strm = dir.path().join("remote-outro.strm");
    std::fs::write(&strm, format!("http://127.0.0.1:{port}/remote-outro.mkv\n")).unwrap();

    // Capture last 15s of the 60s MKV locally and remotely via .strm.
    let window = SampleWindow::new(45_000, 60_000);
    let local_cap = ChromaprintEngine
        .capture_window(&CaptureRequest {
            path: mkv.clone(),
            window: window.clone(),
            audio_stream_index: None,
            process_deadline_ms: 30_000,
        })
        .unwrap();
    let remote_cap = ChromaprintEngine
        .capture_window(&CaptureRequest {
            path: strm,
            window,
            audio_stream_index: None,
            process_deadline_ms: 30_000,
        })
        .unwrap();
    stop.store(true, Ordering::Release);
    let _ = server.join();

    let transferred = bytes_sent.load(Ordering::Relaxed);
    assert_eq!(remote_cap.metrics.time_mapping_version, 4);
    assert_eq!(remote_cap.metrics.pcm_timeline, PcmTimeline::Contiguous);
    assert!(complete_pcm(&remote_cap));
    assert_eq!(
        remote_cap.metrics.pcm_sha256, local_cap.metrics.pcm_sha256,
        "remote v=4 slice capture must decode bit-identical PCM to local capture"
    );
    assert!(
        transferred < file_size * 3 / 4,
        "remote v=4 outro must seek via Cues instead of scanning whole file: transferred={transferred} bytes, file_size={file_size} bytes"
    );
}
