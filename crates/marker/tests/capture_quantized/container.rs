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
            return ((length as u64) | (1u64 << (7 * count))).to_be_bytes()[8 - count..].to_vec();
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
