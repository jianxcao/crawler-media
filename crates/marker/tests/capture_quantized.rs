use marker::{CaptureRequest, FingerprintCaptureEngine, PcmTimeline, SampleWindow};
use std::{path::Path, process::Command};
mod aac48 {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn same_aac48_payload_quantized_phase_preserves_pcm() {
        same_payload_phase(48_000);
    }

    fn payload_pcm(path: &Path, samples: usize) -> Vec<u8> {
        let output = Command::new("ffmpeg")
            .args(["-v", "error", "-nostdin", "-threads", "1", "-i"])
            .arg(path)
            .args([
                "-af",
                &format!("aresample=16000:async=0,aformat=sample_fmts=s16:channel_layouts=mono,atrim=end_sample={samples}"),
                "-c:a", "pcm_s16le", "-threads", "1", "-f", "s16le", "pipe:1",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    #[test]
    fn variable_laced_aac48_floor_and_nearest_preserve_payload_pcm_and_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let payloads = container::payloads_at_rate(dir.path(), 12, 48_000);
        let encoded = dir.path().join("encoded.aac");
        let expected = payload_pcm(&encoded, 160_000);
        assert_eq!(expected.len(), 320_000);
        for floor in [false, true] {
            let file = dir.path().join(format!("aac48-{floor}.mka"));
            container::write_at_rate(&file, &payloads, floor, 0, |_| 0, 48_000);
            assert_eq!(
                audio_payload_hashes(&file),
                payloads
                    .iter()
                    .map(|bytes| format!("SHA256:{:x}", Sha256::digest(bytes)))
                    .collect::<Vec<_>>()
            );
            let captured = capture(&file, 0, 10_000);
            assert_eq!(captured.metrics.pcm_timeline, PcmTimeline::Contiguous);
            assert_eq!(captured.metrics.sample_count, Some(160_000));
            assert_eq!(
                captured.metrics.pcm_sha256,
                Some(format!("{:x}", Sha256::digest(&expected)))
            );
            let proof = captured.metrics.quantized_mapping.as_ref().unwrap();
            assert_eq!(proof.native_sample_rate, 48_000);
            assert!(proof.block_anchors > 10 && proof.block_anchors * 3 < proof.packet_count);
            assert!(
                proof.origin_min_us <= 0 && proof.origin_max_us >= 0,
                "{proof:?}"
            );
            assert_eq!(proof.codec_native_samples, proof.packet_count * 1024);
            assert!(proof.decoded_native_samples >= 480_000);
            assert!(proof.decoded_native_samples <= proof.codec_native_samples);
            assert_eq!(captured.metrics.time_mapping_version, 4);
            assert!(captured.metrics.contiguous_pcm_start_ms.is_none());
            assert!(marker::boundary::evidence::complete_pcm(&captured));
            let candidate = marker::boundary::normalize_capture_interval(
                &captured,
                marker::boundary::Interval {
                    start_ms: 3_000,
                    end_ms: 7_000,
                },
            )
            .unwrap();
            assert!(candidate.start_ms >= 3_000 && candidate.end_ms <= 7_000);
            assert!(!marker::boundary::evidence::complete_guards(
                &captured,
                marker::boundary::Interval {
                    start_ms: 5_000,
                    end_ms: 10_000
                },
                marker::SegmentKind::Outro,
                Some(10_000),
                &marker::boundary::BoundaryPolicy::default(),
            ));
            let interior = capture(&file, 1_013, 10_027);
            let proof = interior.metrics.quantized_mapping.as_ref().unwrap();
            assert!(
                proof.origin_min_us <= 1_013_000 && proof.origin_max_us >= 1_012_000,
                "{proof:?}"
            );
            assert!(proof.origin_max_us - proof.origin_min_us <= 2001);
            assert_eq!(interior.metrics.sample_count, Some(144_224));
        }
    }

    #[test]
    fn aac48_window_reaching_true_eof_reports_only_available_samples() {
        let dir = tempfile::tempdir().unwrap();
        let payloads = container::payloads_at_rate(dir.path(), 6, 48_000);
        let file = dir.path().join("aac48-short-eof.mka");
        container::write_at_rate(&file, &payloads, true, 0, |_| 0, 48_000);

        let captured = capture(&file, 1_013, 10_027);
        let count = captured.metrics.sample_count.expect("sample_count");
        assert!(
            count > 75_000 && count < 85_000,
            "6s clip from 1.013s must report only ~5s of actual samples, got {count}"
        );
        assert!(
            !marker::boundary::evidence::complete_pcm(&captured),
            "window truncated by true EOF must not be marked complete_pcm"
        );
    }

    #[test]
    fn aac48_cross_block_gap_overlap_and_drift_remain_unsupported() {
        let dir = tempfile::tempdir().unwrap();
        let payloads = container::payloads_at_rate(dir.path(), 12, 48_000);
        for (name, direction) in [("gap", 1), ("overlap", -1), ("drift", 0)] {
            let file = dir.path().join(format!("{name}.mka"));
            container::write_at_rate(
                &file,
                &payloads,
                false,
                0,
                |group| {
                    if direction == 0 {
                        group as i64 / 3
                    } else if group >= 12 {
                        direction * 8
                    } else {
                        0
                    }
                },
                48_000,
            );
            let result = marker::ChromaprintEngine.capture_window(&CaptureRequest {
                path: file,
                window: SampleWindow::new(0, 10_000),
                audio_stream_index: None,
                process_deadline_ms: 30_000,
            });
            let error = match result {
                Err(error) => error,
                Ok(captured) => panic!(
                    "changed anchors admitted: {:?}",
                    captured.metrics.pcm_timeline
                ),
            };
            assert!(
                error.message.contains("source_block_clock_discontinuity"),
                "{name}: {error}"
            );
        }
    }

    #[test]
    fn aac48_five_second_leading_audio_cannot_borrow_missing_guards() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("leading.mkv");
        ff(
            &[
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=16x16:r=1:d=18",
                "-itsoffset",
                "5",
                "-f",
                "lavfi",
                "-i",
                "anoisesrc=seed=42:sample_rate=48000:duration=12",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-ac",
                "2",
                "-c:v",
                "libx264",
                "-c:a",
                "aac",
                "-threads",
                "1",
            ],
            &file,
        );
        let captured = capture(&file, 0, 10_000);
        let proof = captured.metrics.quantized_mapping.as_ref().unwrap();
        assert!(
            proof.origin_min_us >= 4_999_000 && proof.origin_max_us >= 5_000_000,
            "{proof:?}"
        );
        assert!(!marker::boundary::evidence::complete_pcm(&captured));
        let coverage = marker::boundary::evidence::candidate_pcm_coverage(&captured).unwrap();
        assert!(coverage.start_ms >= 4_999);
        assert!(!marker::boundary::evidence::complete_guards(
            &captured,
            marker::boundary::Interval {
                start_ms: 6_000,
                end_ms: 7_000
            },
            marker::SegmentKind::Intro,
            Some(18_000),
            &marker::boundary::BoundaryPolicy::default(),
        ));
    }

    #[test]
    fn aac48_proof_must_match_source_rate_and_config() {
        let dir = tempfile::tempdir().unwrap();
        let payloads = container::payloads_at_rate(dir.path(), 12, 48_000);
        let file = dir.path().join("source.mka");
        container::write_at_rate(&file, &payloads, true, 0, |_| 0, 48_000);
        let captured = capture(&file, 0, 10_000);
        let relative = marker::boundary::Interval {
            start_ms: 3_000,
            end_ms: 7_000,
        };
        assert!(marker::boundary::normalize_capture_interval(&captured, relative).is_ok());
        let mut wrong_proof = captured.clone();
        wrong_proof
            .metrics
            .quantized_mapping
            .as_mut()
            .unwrap()
            .native_sample_rate = 44_100;
        assert!(marker::boundary::normalize_capture_interval(&wrong_proof, relative).is_err());
        let mut wrong_source = captured.metrics.source_facts.clone().unwrap();
        wrong_source.native_sample_rate = Some(44_100);
        let mut mismatched = captured.clone();
        mismatched.metrics.source_facts = Some(wrong_source.clone());
        assert!(marker::boundary::normalize_capture_interval(&mismatched, relative).is_err());
        let error = marker::fingerprint::capture::capture_from_source(
            &CaptureRequest {
                path: file.clone(),
                window: captured.window.clone(),
                audio_stream_index: Some(wrong_source.audio_stream_index),
                process_deadline_ms: 30_000,
            },
            &wrong_source,
            &marker::WorkControl::default(),
            std::ffi::OsStr::new("ffmpeg"),
        )
        .unwrap_err();
        assert!(error.message.contains("changed source facts"), "{error}");
        assert!(error.metrics.quantized_mapping.is_none());
        let source = captured.metrics.source_facts.as_ref().unwrap();
        assert_eq!(
            marker::capture_profile::profile_for_source(Some(source)).time_mapping_version,
            4
        );
        for (rate, channels) in [
            (Some(32_000), Some(2)),
            (None, Some(2)),
            (Some(48_000), Some(1)),
            (Some(48_000), None),
        ] {
            let mut unknown = source.clone();
            unknown.native_sample_rate = rate;
            unknown.audio_channels = channels;
            assert_eq!(
                marker::capture_profile::profile_for_source(Some(&unknown)).time_mapping_version,
                3
            );
        }
        // Same payload and declared 48k stereo, but an unproved 960-sample ASC.
        let mut bytes = std::fs::read(&file).unwrap();
        let at = bytes
            .windows(5)
            .position(|b| b == [0x63, 0xa2, 0x82, 0x11, 0x90])
            .unwrap();
        bytes[at + 4] = 0x94;
        std::fs::write(&file, bytes).unwrap();
        let error = marker::ChromaprintEngine
            .capture_window(&CaptureRequest {
                path: file,
                window: captured.window,
                audio_stream_index: None,
                process_deadline_ms: 30_000,
            })
            .unwrap_err();
        assert!(error.metrics.quantized_mapping.is_none());
    }
}
mod container {
    use super::*;

    pub(super) fn payloads(root: &Path) -> Vec<Vec<u8>> {
        payloads_seconds(root, 12)
    }

    pub(super) fn payloads_seconds(root: &Path, seconds: u32) -> Vec<Vec<u8>> {
        payloads_at_rate(root, seconds, 44_100)
    }

    pub(super) fn payloads_at_rate(root: &Path, seconds: u32, rate: u32) -> Vec<Vec<u8>> {
        let file = root.join("encoded.aac");
        ff(
            &[
                "-f",
                "lavfi",
                "-i",
                &format!("anoisesrc=seed=42:sample_rate={rate}:duration={seconds}"),
                "-ac",
                "2",
                "-c:a",
                "aac",
                "-threads",
                "1",
                "-f",
                "adts",
            ],
            &file,
        );
        let bytes = std::fs::read(file).unwrap();
        let mut result = Vec::new();
        let mut at = 0;
        while at < bytes.len() {
            assert_eq!(&bytes[at..at + 2], &[0xff, 0xf1]);
            let length = ((usize::from(bytes[at + 3]) & 3) << 11)
                | (usize::from(bytes[at + 4]) << 3)
                | (usize::from(bytes[at + 5]) >> 5);
            result.push(bytes[at + 7..at + length].to_vec());
            at += length;
        }
        result
    }
    fn size(length: usize) -> Vec<u8> {
        for count in 1..=8 {
            if length < (1usize << (7 * count)) - 1 {
                return ((length as u64) | (1u64 << (7 * count))).to_be_bytes()[8 - count..]
                    .to_vec();
            }
        }
        panic!("fixture EBML size");
    }
    fn element(tag: &[u8], value: Vec<u8>) -> Vec<u8> {
        [tag, &size(value.len()), &value].concat()
    }
    fn uint(tag: &[u8], value: u64) -> Vec<u8> {
        let bytes = value.to_be_bytes();
        let first = bytes.iter().position(|b| *b != 0).unwrap_or(7);
        element(tag, bytes[first..].to_vec())
    }
    fn text(tag: &[u8], value: &str) -> Vec<u8> {
        element(tag, value.as_bytes().to_vec())
    }

    /// Actual Xiph lacing with alternating3/5/8 packet blocks; no periodicity guess.
    pub(super) fn write(
        path: &Path,
        payloads: &[Vec<u8>],
        floor: bool,
        leading_ms: i64,
        shift: impl Fn(usize) -> i64,
    ) {
        write_at_rate(path, payloads, floor, leading_ms, shift, 44_100);
    }

    pub(super) fn void_element(payload_len: usize) -> Vec<u8> {
        element(&[0xec], vec![0u8; payload_len])
    }

    pub(super) fn tags_element(payload_len: usize) -> Vec<u8> {
        element(&[0x12, 0x54, 0xc3, 0x67], vec![0u8; payload_len])
    }

    pub(super) fn empty_cues_element() -> Vec<u8> {
        element(&[0x1c, 0x53, 0xbb, 0x6b], vec![])
    }

    pub(super) struct MkvLayout<'a> {
        pub before_info: &'a [u8],
        pub between_info_and_tracks: &'a [u8],
        pub before_cluster: &'a [u8],
        pub split_at_group: Option<usize>,
        pub between_clusters: &'a [u8],
    }

    pub(super) fn write_at_rate(
        path: &Path,
        payloads: &[Vec<u8>],
        floor: bool,
        leading_ms: i64,
        shift: impl Fn(usize) -> i64,
        rate: u32,
    ) {
        write_at_rate_with_layout(
            path,
            payloads,
            floor,
            leading_ms,
            shift,
            rate,
            MkvLayout {
                before_info: &[],
                between_info_and_tracks: &[],
                before_cluster: &[],
                split_at_group: None,
                between_clusters: &[],
            },
        );
    }

    pub(super) fn write_at_rate_with_pre_cluster_elements(
        path: &Path,
        payloads: &[Vec<u8>],
        floor: bool,
        leading_ms: i64,
        shift: impl Fn(usize) -> i64,
        rate: u32,
        extra_before_cluster: &[u8],
    ) {
        write_at_rate_with_layout(
            path,
            payloads,
            floor,
            leading_ms,
            shift,
            rate,
            MkvLayout {
                before_info: &[],
                between_info_and_tracks: &[],
                before_cluster: extra_before_cluster,
                split_at_group: None,
                between_clusters: &[],
            },
        );
    }

    pub(super) fn write_at_rate_with_layout(
        path: &Path,
        payloads: &[Vec<u8>],
        floor: bool,
        leading_ms: i64,
        shift: impl Fn(usize) -> i64,
        rate: u32,
        layout: MkvLayout<'_>,
    ) {
        let ebml = element(
            &[0x1a, 0x45, 0xdf, 0xa3],
            [
                uint(&[0x42, 0x86], 1),
                uint(&[0x42, 0xf7], 1),
                uint(&[0x42, 0xf2], 4),
                uint(&[0x42, 0xf3], 8),
                text(&[0x42, 0x82], "matroska"),
                uint(&[0x42, 0x87], 4),
                uint(&[0x42, 0x85], 2),
            ]
            .concat(),
        );
        let info = element(
            &[0x15, 0x49, 0xa9, 0x66],
            [
                uint(&[0x2a, 0xd7, 0xb1], 1_000_000),
                text(&[0x4d, 0x80], "capture proof fixture"),
                text(&[0x57, 0x41], "capture proof fixture"),
            ]
            .concat(),
        );
        let audio = element(
            &[0xe1],
            [
                element(&[0xb5], (rate as f64).to_be_bytes().to_vec()),
                uint(&[0x9f], 2),
            ]
            .concat(),
        );
        let track = element(
            &[0xae],
            [
                uint(&[0xd7], 1),
                uint(&[0x73, 0xc5], 1),
                uint(&[0x83], 2),
                uint(&[0x23, 0xe3, 0x83], 1_024_000_000_000 / u64::from(rate)),
                text(&[0x86], "A_AAC"),
                element(
                    &[0x63, 0xa2],
                    if rate == 48_000 {
                        vec![0x11, 0x90]
                    } else {
                        vec![0x12, 0x10]
                    },
                ),
                audio,
            ]
            .concat(),
        );
        let mut cluster1_blocks = Vec::new();
        let mut cluster2_blocks = Vec::new();
        let mut cluster2_ts: Option<u64> = None;
        let mut at = 0;
        let mut group = 0;
        while at < payloads.len() {
            let count = [3, 5, 8][group % 3].min(payloads.len() - at);
            let numerator = at as i64 * 1024 * 1000;
            let pts = leading_ms
                + (numerator + if floor { 0 } else { i64::from(rate) / 2 }) / i64::from(rate)
                + shift(group);
            let in_second = layout.split_at_group.is_some_and(|split| group >= split);
            let rel_pts = if in_second {
                let base = *cluster2_ts.get_or_insert(pts.max(0) as u64) as i64;
                pts - base
            } else {
                pts
            };
            let mut block = vec![0x81];
            block.extend_from_slice(&(rel_pts as i16).to_be_bytes());
            block.push(if count > 1 { 0x82 } else { 0x80 });
            if count > 1 {
                block.push(count as u8 - 1);
                for payload in &payloads[at..at + count - 1] {
                    block.extend(std::iter::repeat_n(255, payload.len() / 255));
                    block.push((payload.len() % 255) as u8);
                }
            }
            for payload in &payloads[at..at + count] {
                block.extend(payload);
            }
            let encoded = element(&[0xa3], block);
            if in_second {
                cluster2_blocks.push(encoded);
            } else {
                cluster1_blocks.push(encoded);
            }
            at += count;
            group += 1;
        }
        let cluster1 = element(
            &[0x1f, 0x43, 0xb6, 0x75],
            [uint(&[0xe7], 0), cluster1_blocks.concat()].concat(),
        );
        let mut clusters = cluster1;
        if let Some(c2_ts) = cluster2_ts {
            clusters.extend_from_slice(layout.between_clusters);
            let cluster2 = element(
                &[0x1f, 0x43, 0xb6, 0x75],
                [uint(&[0xe7], c2_ts), cluster2_blocks.concat()].concat(),
            );
            clusters.extend_from_slice(&cluster2);
        }
        let segment = element(
            &[0x18, 0x53, 0x80, 0x67],
            [
                layout.before_info.to_vec(),
                info,
                layout.between_info_and_tracks.to_vec(),
                element(&[0x16, 0x54, 0xae, 0x6b], track),
                layout.before_cluster.to_vec(),
                clusters,
            ]
            .concat(),
        );
        std::fs::write(path, [ebml, segment].concat()).unwrap();
    }

    /// Write a 2-Cluster Matroska file with a valid `Cues` entry pointing ONLY to Cluster 2.
    /// `Cues` is placed right after `Tracks` (inside the initial 64 KiB head), followed by
    /// optional `Void` padding before Cluster 1 so `first_cluster_offset` can lie past 64 KiB.
    pub(super) fn write_with_cluster2_only_cues(
        path: &Path,
        payloads: &[Vec<u8>],
        rate: u32,
        split_at_group: usize,
        void_before_cluster1: usize,
    ) -> u64 {
        let ebml = element(
            &[0x1a, 0x45, 0xdf, 0xa3],
            [
                uint(&[0x42, 0x86], 1),
                uint(&[0x42, 0xf7], 1),
                uint(&[0x42, 0xf2], 4),
                uint(&[0x42, 0xf3], 8),
                text(&[0x42, 0x82], "matroska"),
                uint(&[0x42, 0x87], 4),
                uint(&[0x42, 0x85], 2),
            ]
            .concat(),
        );
        let info = element(
            &[0x15, 0x49, 0xa9, 0x66],
            [
                uint(&[0x2a, 0xd7, 0xb1], 1_000_000),
                text(&[0x4d, 0x80], "capture proof fixture"),
                text(&[0x57, 0x41], "capture proof fixture"),
            ]
            .concat(),
        );
        let audio = element(
            &[0xe1],
            [
                element(&[0xb5], (rate as f64).to_be_bytes().to_vec()),
                uint(&[0x9f], 2),
            ]
            .concat(),
        );
        let track = element(
            &[0xae],
            [
                uint(&[0xd7], 1),
                uint(&[0x73, 0xc5], 1),
                uint(&[0x83], 2),
                uint(&[0x23, 0xe3, 0x83], 1_024_000_000_000 / u64::from(rate)),
                text(&[0x86], "A_AAC"),
                element(
                    &[0x63, 0xa2],
                    if rate == 48_000 {
                        vec![0x11, 0x90]
                    } else {
                        vec![0x12, 0x10]
                    },
                ),
                audio,
            ]
            .concat(),
        );
        let tracks = element(&[0x16, 0x54, 0xae, 0x6b], track);

        let mut cluster1_blocks = Vec::new();
        let mut cluster2_blocks = Vec::new();
        let mut cluster2_ts: Option<u64> = None;
        let mut at = 0;
        let mut group = 0;
        while at < payloads.len() {
            let count = [3, 5, 8][group % 3].min(payloads.len() - at);
            let pts = (at as i64 * 1024 * 1000) / i64::from(rate);
            let in_second = group >= split_at_group;
            let rel_pts = if in_second {
                let base = *cluster2_ts.get_or_insert(pts.max(0) as u64) as i64;
                pts - base
            } else {
                pts
            };
            let mut block = vec![0x81];
            block.extend_from_slice(&(rel_pts as i16).to_be_bytes());
            block.push(if count > 1 { 0x82 } else { 0x80 });
            if count > 1 {
                block.push(count as u8 - 1);
                for payload in &payloads[at..at + count - 1] {
                    block.extend(std::iter::repeat_n(255, payload.len() / 255));
                    block.push((payload.len() % 255) as u8);
                }
            }
            for payload in &payloads[at..at + count] {
                block.extend(payload);
            }
            let encoded = element(&[0xa3], block);
            if in_second {
                cluster2_blocks.push(encoded);
            } else {
                cluster1_blocks.push(encoded);
            }
            at += count;
            group += 1;
        }
        let c2_ts = cluster2_ts.expect("split_at_group must produce Cluster 2");
        let cluster1 = element(
            &[0x1f, 0x43, 0xb6, 0x75],
            [uint(&[0xe7], 0), cluster1_blocks.concat()].concat(),
        );
        let cluster2 = element(
            &[0x1f, 0x43, 0xb6, 0x75],
            [uint(&[0xe7], c2_ts), cluster2_blocks.concat()].concat(),
        );
        let void_pad = if void_before_cluster1 > 0 {
            void_element(void_before_cluster1)
        } else {
            Vec::new()
        };

        let build_cues = |cluster2_rel_pos: u32| {
            let track_pos = element(
                &[0xb7],
                [
                    uint(&[0xf7], 1),
                    element(&[0xf1], cluster2_rel_pos.to_be_bytes().to_vec()),
                ]
                .concat(),
            );
            let cue_point = element(&[0xbb], [uint(&[0xb3], c2_ts), track_pos].concat());
            element(&[0x1c, 0x53, 0xbb, 0x6b], cue_point)
        };
        let cues_len = build_cues(0).len();
        let cluster2_rel_pos =
            u32::try_from(info.len() + tracks.len() + cues_len + void_pad.len() + cluster1.len())
                .expect("fixture cluster2 offset fits u32");
        let cues = build_cues(cluster2_rel_pos);
        assert_eq!(cues.len(), cues_len);

        let segment = element(
            &[0x18, 0x53, 0x80, 0x67],
            [info, tracks, cues, void_pad, cluster1, cluster2].concat(),
        );
        std::fs::write(path, [ebml, segment].concat()).unwrap();
        c2_ts
    }
}
mod decisions {
    use super::*;
    use marker::{CommonSegment, FingerprintEngine, PairFingerprintDecision, SegmentKind};

    pub(super) struct Candidate(pub bool, pub f32);
    impl FingerprintEngine for Candidate {
        fn extract_at(
            &self,
            _: &Path,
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
        ) -> Option<CommonSegment> {
            self.0.then_some(CommonSegment {
                start1_sec: self.1,
                end1_sec: self.1 + 20.,
                start2_sec: self.1,
                end2_sec: self.1 + 20.,
                duration_sec: 20.,
                score: 0.,
            })
        }
        fn compare_fingerprints(
            &self,
            a: &[u32],
            b: &[u32],
            min: f32,
            max: f32,
        ) -> PairFingerprintDecision {
            self.find_common_segment(a, b, min, max)
                .map_or(PairFingerprintDecision::NoMatch, |segment| {
                    PairFingerprintDecision::Candidates(vec![segment])
                })
        }
    }

    #[test]
    fn ranged_capture_verification_narrows_candidates_and_cannot_claim_complete_absence() {
        let dir = tempfile::tempdir().unwrap();
        let payloads = container::payloads_seconds(dir.path(), 32);
        let file = dir.path().join("proof.mka");
        container::write(&file, &payloads, true, 0, |_| 0);
        let captured = capture(&file, 0, 30_000);
        let evidence = (1..=3)
            .map(|episode| marker::EpisodeEvidence {
                sample_id: format!("sample-{episode}"),
                ledger_id: format!("file-{episode}"),
                episode,
                source_version: "measured".into(),
                capture_profile_key: "packet-clock-4".into(),
                kind: SegmentKind::Intro,
                capture: captured.clone(),
                duration_ms: Some(30_000),
            })
            .collect::<Vec<_>>();
        let policy = marker::SamplingPolicy::default();
        let reviewed = marker::matcher::verify_season_fingerprints_with(
            &Candidate(true, 5.),
            &evidence,
            &Default::default(),
            &policy,
        );
        let expected = marker::boundary::normalize_capture_interval(
            &captured,
            marker::boundary::Interval {
                start_ms: 5000,
                end_ms: 25000,
            },
        )
        .unwrap();
        assert!(expected.start_ms > 5000 && expected.end_ms < 25000);
        for outcome in reviewed {
            assert_eq!(
                outcome.decision,
                marker::matcher::FingerprintDecision::Verified(expected)
            );
        }
        let absent = marker::matcher::verify_season_fingerprints_with(
            &Candidate(false, 5.),
            &evidence,
            &Default::default(),
            &policy,
        );
        assert!(
            absent.iter().all(|outcome| matches!(
                outcome.decision,
                marker::matcher::FingerprintDecision::NoMatch
            )),
            "complete v=4 full-window captures within 1ms container tick authorize NoMatch: {absent:?}"
        );
        let mut truncated = evidence.clone();
        for ep in &mut truncated {
            ep.capture.metrics.sample_count = Some(200_000);
            ep.capture.metrics.pcm_bytes = 400_000;
            ep.capture.pcm_duration_ms = Some(12_500);
        }
        let truncated_absent = marker::matcher::verify_season_fingerprints_with(
            &Candidate(false, 5.),
            &truncated,
            &Default::default(),
            &policy,
        );
        assert!(
            truncated_absent.iter().all(|outcome| matches!(
                outcome.decision,
                marker::matcher::FingerprintDecision::Uncertain(_)
            )),
            "truncated v=4 captures cannot authorize full absence"
        );
    }
}
#[path = "capture_quantized/head.rs"]
mod head;
#[path = "capture_quantized/remote_laced.rs"]
mod remote_laced;
mod unusable {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn untrusted_probe_output_is_bounded_and_never_promoted_to_pcm_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let payloads = container::payloads(dir.path());
        let file = dir.path().join("source.mka");
        container::write(&file, &payloads, false, 0, |_| 0);
        let output = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "a:0",
                "-show_packets",
                "-show_frames",
                "-show_streams",
                "-show_format",
                "-show_data",
                "-of",
                "json",
            ])
            .arg(&file)
            .output()
            .unwrap();
        assert!(output.status.success());
        let mut proof: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        proof["packets_and_frames"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|item| item["type"] == "frame")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("pkt_pos");
        let missing = dir.path().join("missing.json");
        std::fs::write(&missing, serde_json::to_vec(&proof).unwrap()).unwrap();
        let fake = dir.path().join("ffprobe");
        std::fs::write(&fake, "#!/usr/bin/env python3\nimport os,sys\ncase=os.environ['CM_PROOF_CASE']\nif case=='capacity':sys.stdout.buffer.write(b' '*(64*1024*1024+1))\nelif case=='malformed':sys.stdout.write('{broken')\nelse:sys.stdout.buffer.write(open(os.environ['CM_PROOF_FILE'],'rb').read())\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            dir.path().display(),
            std::env::var("PATH").unwrap()
        );
        for case in ["missing", "malformed", "capacity", "overflow", "cancel"] {
            let result = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "unusable::probe_child", "--nocapture"])
                .env("PATH", &path)
                .env("CM_PROOF_CASE", case)
                .env("CM_PROOF_FILE", &missing)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{case}: {}",
                String::from_utf8_lossy(&result.stdout)
            );
        }
    }

    #[test]
    fn probe_child() {
        let Ok(case) = std::env::var("CM_PROOF_CASE") else {
            return;
        };
        let source = marker::CaptureSourceFacts {
            audio_stream_index: 0,
            format_start_time_us: Some(0),
            stream_start_pts: Some(0),
            stream_time_base: Some("1/1000".into()),
            codec_name: Some("aac".into()),
            native_sample_rate: Some(44_100),
            audio_channels: Some(2),
            provenance: "injected_probe_header".into(),
        };
        let control = marker::WorkControl::default();
        if case == "cancel" {
            control.cancel();
        }
        let request = CaptureRequest {
            path: "/tmp/owned-probe-observation".into(),
            window: SampleWindow::new(0, if case == "overflow" { i64::MAX } else { 10_000 }),
            audio_stream_index: Some(0),
            process_deadline_ms: 30_000,
        };
        let error = marker::fingerprint::capture::capture_from_source(
            &request,
            &source,
            &control,
            std::ffi::OsStr::new("ffmpeg"),
        )
        .unwrap_err();
        let reason = match case.as_str() {
            "missing" => "ambiguous packet/frame association",
            "malformed" => "incomplete packet JSON",
            "capacity" => "exceeded bounded capacity",
            "overflow" => "end overflow",
            "cancel" => "Library work cancelled",
            _ => unreachable!(),
        };
        assert!(error.message.contains(reason), "{error}");
        assert!(error.metrics.quantized_mapping.is_none());
        assert!(error.metrics.contiguous_pcm_start_ms.is_none());
    }
}

fn ff(args: &[&str], output: &Path) {
    let result = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-nostdin",
            "-y",
            "-filter_threads",
            "1",
            "-threads",
            "1",
        ])
        .args(args)
        .arg(output)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}
fn capture(path: &Path, start: i64, end: i64) -> marker::CapturedFingerprint {
    marker::ChromaprintEngine
        .capture_window(&CaptureRequest {
            path: path.into(),
            window: SampleWindow::new(start, end),
            audio_stream_index: None,
            process_deadline_ms: 30_000,
        })
        .unwrap()
}

#[test]
fn same_aac_payload_quantized_phase_preserves_pcm_and_proves_bounded_mapping() {
    same_payload_phase(44_100);
}

fn same_payload_phase(rate: u32) {
    let dir = tempfile::tempdir().unwrap();
    let mp4 = dir.path().join("source.mp4");
    ff(
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=16x16:r=1:d=12",
            "-f",
            "lavfi",
            "-i",
            &format!("anoisesrc=seed=42:sample_rate={rate}:duration=12"),
            "-ac",
            "2",
            "-c:v",
            "libx264",
            "-c:a",
            "aac",
            "-threads",
            "1",
        ],
        &mp4,
    );
    let mkv = dir.path().join("phase.mkv");
    ff(
        &[
            "-ss",
            &format!("{:.6}", 1024. / f64::from(rate)),
            "-i",
            mp4.to_str().unwrap(),
            "-c",
            "copy",
        ],
        &mkv,
    );
    assert_eq!(
        audio_payload_hashes(&mp4),
        audio_payload_hashes(&mkv),
        "the phase-only fixture must retain every encoded access unit"
    );
    let reference = capture(&mp4, 0, 10_000);
    let quantized = capture(&mkv, 0, 10_000);
    assert_eq!(
        quantized.metrics.pcm_timeline,
        PcmTimeline::Contiguous,
        "{:?}",
        quantized.metrics.pcm_timeline
    );
    assert_eq!(quantized.metrics.sample_count, Some(160_000));
    assert_eq!(quantized.metrics.pcm_sha256, reference.metrics.pcm_sha256);
    assert_eq!(quantized.metrics.time_mapping_version, 4);
    assert!(
        marker::boundary::evidence::complete_pcm(&quantized),
        "full-duration v=4 capture within container tick precision must satisfy complete_pcm"
    );
    if rate == 48_000 {
        assert!(
            !marker::boundary::evidence::complete_guards(
                &quantized,
                marker::boundary::Interval {
                    start_ms: 3_001,
                    end_ms: 6_999
                },
                marker::SegmentKind::Intro,
                None,
                &marker::boundary::BoundaryPolicy::default(),
            ),
            "a 1334us origin bound cannot prove a 1ms left guard"
        );
    }
    assert!(
        marker::boundary::evidence::complete_guards(
            &quantized,
            marker::boundary::Interval {
                start_ms: if rate == 48_000 { 3_002 } else { 3_001 },
                end_ms: 6_999
            },
            marker::SegmentKind::Intro,
            None,
            &marker::boundary::BoundaryPolicy::default()
        ),
        "mapping={:?}, coverage={:?}",
        quantized.metrics.quantized_mapping,
        marker::boundary::evidence::candidate_pcm_coverage(&quantized)
    );
}

fn audio_payload_hashes(path: &Path) -> Vec<String> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_packets",
            "-show_data_hash",
            "sha256",
            "-show_entries",
            "packet=data_hash",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .unwrap();
    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    value["packets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|packet| packet["data_hash"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn measured_variable_laces_accept_floor_and_nearest_without_guessing_groups() {
    let dir = tempfile::tempdir().unwrap();
    let payloads = container::payloads(dir.path());
    let mut previous = None;
    for floor in [false, true] {
        let file = dir.path().join(format!("laced-{floor}.mka"));
        container::write(&file, &payloads, floor, 0, |_| 0);
        let captured = capture(&file, 0, 10_000);
        assert_eq!(captured.metrics.pcm_timeline, PcmTimeline::Contiguous);
        let proof = captured.metrics.quantized_mapping.as_ref().unwrap();
        assert!(proof.block_anchors > 10);
        assert!(proof.block_anchors * 3 < proof.packet_count);
        assert!(
            proof.origin_min_us <= 0 && proof.origin_max_us >= 0,
            "{proof:?}"
        );
        assert!(captured.metrics.contiguous_pcm_start_ms.is_none());
        assert!(marker::boundary::evidence::complete_pcm(&captured));
        if let Some(hash) = previous {
            assert_eq!(captured.metrics.pcm_sha256, hash);
        }
        previous = Some(captured.metrics.pcm_sha256.clone());
        let candidate = marker::boundary::normalize_capture_interval(
            &captured,
            marker::boundary::Interval {
                start_ms: 3_000,
                end_ms: 7_000,
            },
        )
        .unwrap();
        assert!(candidate.start_ms >= 3_000 && candidate.end_ms <= 7_000);
        assert!(
            !marker::boundary::evidence::complete_guards(
                &captured,
                marker::boundary::Interval {
                    start_ms: 5_000,
                    end_ms: 10_000
                },
                marker::SegmentKind::Outro,
                Some(10_000),
                &marker::boundary::BoundaryPolicy::default()
            ),
            "quantized right edge cannot borrow exact media end"
        );
    }
}

#[test]
fn grouped_source_gap_overlap_and_cumulative_drift_cannot_be_normalized_away() {
    let dir = tempfile::tempdir().unwrap();
    let payloads = container::payloads(dir.path());
    for (name, direction) in [("gap", 1), ("overlap", -1), ("drift", 0)] {
        let file = dir.path().join(format!("{name}.mka"));
        container::write(&file, &payloads, false, 0, |group| {
            if direction == 0 {
                group as i64 / 3
            } else if group >= 12 {
                direction * 8
            } else {
                0
            }
        });
        let result = marker::ChromaprintEngine.capture_window(&CaptureRequest {
            path: file,
            window: SampleWindow::new(0, 10_000),
            audio_stream_index: None,
            process_deadline_ms: 30_000,
        });
        let error = result.expect_err("one global clock phase cannot admit changed block anchors");
        assert!(
            error.message.contains("source_block_clock_discontinuity"),
            "{name}: {error}"
        );
    }
}

#[test]
fn interior_laced_capture_has_measured_preroll_and_honest_origin_range() {
    let dir = tempfile::tempdir().unwrap();
    let payloads = container::payloads(dir.path());
    let file = dir.path().join("interior.mka");
    container::write(&file, &payloads, true, 0, |_| 0);
    let captured = capture(&file, 1_013, 10_027);
    assert_eq!(captured.metrics.pcm_timeline, PcmTimeline::Contiguous);
    let proof = captured.metrics.quantized_mapping.unwrap();
    assert!(
        proof.origin_min_us <= 1_013_000 && proof.origin_max_us >= 1_012_000,
        "{proof:?}"
    );
    assert!(proof.origin_max_us - proof.origin_min_us <= 2001);
    assert_eq!(captured.window, SampleWindow::new(1_013, 10_027));
    assert_eq!(captured.metrics.sample_count, Some(144_224));
}
