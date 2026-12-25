//! Bounded HTTP Range extraction of raw Matroska Clusters for quantized AAC proof.
//!
//! Uses `matroska_headers` to read container headers/SeekHead/Info/Tracks/Cues via
//! bounded HTTP Range requests, seeks to the covering `Cluster`, streams through raw
//! Clusters discarding non-target tracks on the fly (never buffering video), and
//! reassembles a local single-track Matroska stream preserving verbatim original
//! `SimpleBlock` / `BlockGroup` lacing, timestamps, and `DiscardPadding` together with
//! an exact `local_pos -> orig_pos` position map.

use std::collections::VecDeque;
use std::io::Read;
use std::time::Instant;

use super::ebml::{
    self, ElemHeader, ID_BLOCK, ID_BLOCK_GROUP, ID_CLUSTER, ID_CLUSTER_TIMESTAMP, ID_SEGMENT,
    ID_SIMPLE_BLOCK, ID_TRACKS,
};
use super::ledger::{BlockPosMap, BlockPosSpan};
use super::matroska_headers::{
    INITIAL_HEADER_BYTES, ParsedHeaders, choose_cluster_start, load_headers_from_head,
    load_headers_sequential,
};
use super::remote_http::{InitialHeadResponse, RemoteHttpClient, StreamCursor};
use crate::CaptureSourceFacts;

const MAX_AUDIO_BLOCK_BYTES: usize = 128 * 1024;
const MAX_LOCAL_AUDIO_BYTES: usize = 16 * 1024 * 1024;
const MAX_KEPT_PACKETS: usize = 16_384;

#[cfg(test)]
#[path = "matroska_remote_tests.rs"]
mod tests;

pub(super) struct RemoteMatroskaSlice {
    pub local_mkv: Vec<u8>,
    pub pos_map: BlockPosMap,
}

struct KeptBlock {
    cluster_ts: u64,
    orig_data_start: i64,
    element_id: u32,
    payload: Vec<u8>,
    frames: usize,
}

fn codec_delay_samples(codec_delay_ns: u64, rate: u32) -> u64 {
    if codec_delay_ns == 0 || rate == 0 {
        return 0;
    }
    ((u128::from(codec_delay_ns) * u128::from(rate) + 500_000_000) / 1_000_000_000) as u64
}

struct BlockCollector {
    start_us: i64,
    end_us: i64,
    codec_delay_ms: i64,
    priming_samples: u64,
    rate: u32,
    preroll_blocks: VecDeque<(i64, i64, KeptBlock)>,
    kept: Vec<KeptBlock>,
    retained_bytes: usize,
    retained_packets: usize,
    max_bytes: usize,
    max_packets: usize,
    reached_end: bool,
}

impl BlockCollector {
    fn new(start_us: i64, end_us: i64, codec_delay_ns: u64, rate: u32) -> Self {
        Self {
            start_us,
            end_us,
            codec_delay_ms: (codec_delay_ns / 1_000_000) as i64,
            priming_samples: codec_delay_samples(codec_delay_ns, rate),
            rate,
            preroll_blocks: VecDeque::new(),
            kept: Vec::new(),
            retained_bytes: 0,
            retained_packets: 0,
            max_bytes: MAX_LOCAL_AUDIO_BYTES,
            max_packets: MAX_KEPT_PACKETS,
            reached_end: false,
        }
    }

    fn trim_preroll_before_append(&mut self) {
        debug_assert!(self.kept.is_empty());
        let extra_phase_blocks = usize::from(self.priming_samples > 0 && self.rate == 48_000) * 2;
        // The incoming last block is reserved for possible overlap with the
        // window, not priming. The existing suffix can drop its first block
        // if there is still enough priming after the two older phase blocks.
        let priming_frames = self.priming_samples.div_ceil(1024);
        while !self.preroll_blocks.is_empty() {
            let prefix_frames: usize = self
                .preroll_blocks
                .iter()
                .take(1 + extra_phase_blocks)
                .map(|(_, _, block)| block.frames)
                .sum();
            if ((self.retained_packets - prefix_frames) as u64) < priming_frames {
                break;
            }
            self.discard_preroll_front();
        }
    }

    fn discard_preroll_front(&mut self) {
        if let Some((_, _, block)) = self.preroll_blocks.pop_front() {
            self.retained_bytes -= block.payload.len() + 16;
            self.retained_packets -= block.frames;
        }
    }

    fn flush_preroll(&mut self) {
        let total = self.preroll_blocks.len();
        if total == 0 {
            return;
        }
        let last_straddles = self
            .preroll_blocks
            .back()
            .is_some_and(|(pts, dur, _)| pts + dur > self.start_us);
        let mut keep_from = if last_straddles { total - 1 } else { total };
        if self.priming_samples > 0 {
            let mut priming_kept = 0u64;
            while keep_from > 0 {
                let enough = priming_kept >= self.priming_samples
                    && (self.rate != 48_000
                        || (priming_kept - self.priming_samples).is_multiple_of(3));
                if enough {
                    break;
                }
                keep_from -= 1;
                priming_kept = priming_kept
                    .saturating_add(self.preroll_blocks[keep_from].2.frames as u64 * 1024);
            }
        }
        for _ in 0..keep_from {
            self.discard_preroll_front();
        }
        // Ownership moves; retained blocks are already charged.
        self.kept
            .extend(self.preroll_blocks.drain(..).map(|(_, _, b)| b));
    }

    fn push(&mut self, block: KeptBlock, rel_ts: i16) -> Result<(), String> {
        let pts_us_wide = (i128::from(block.cluster_ts) + i128::from(rel_ts)
            - i128::from(self.codec_delay_ms))
            * 1000;
        let pts_us = i64::try_from(pts_us_wide).map_err(|_| "Matroska block timestamp overflow")?;
        let block_dur_us = (block.frames as i64 * 1024 * 1_000_000) / i64::from(self.rate);
        if self.kept.is_empty() && pts_us < self.start_us {
            self.trim_preroll_before_append();
            self.reserve_block(&block)?;
            self.preroll_blocks.push_back((pts_us, block_dur_us, block));
            return Ok(());
        }
        if self.kept.is_empty() {
            self.flush_preroll();
        }
        if pts_us > self.end_us {
            self.reached_end = true;
            return Ok(());
        }
        self.reserve_block(&block)?;
        self.kept.push(block);
        if pts_us + block_dur_us >= self.end_us {
            self.reached_end = true;
        }
        Ok(())
    }

    fn reserve_block(&mut self, block: &KeptBlock) -> Result<(), String> {
        let bytes = self.retained_bytes.saturating_add(block.payload.len() + 16);
        let packets = self.retained_packets.saturating_add(block.frames);
        if bytes > self.max_bytes || packets > self.max_packets {
            return Err("packet proof outside bounded capacity".into());
        }
        self.retained_bytes = bytes;
        self.retained_packets = packets;
        Ok(())
    }

    fn finish(mut self) -> Vec<KeptBlock> {
        if self.kept.is_empty() {
            self.kept
                .extend(self.preroll_blocks.into_iter().map(|(_, _, b)| b));
        }
        self.kept
    }
}

fn parse_block_group_audio(
    payload: &[u8],
    group_data_start: u64,
    target_track: u64,
) -> Option<(i64, i16, usize)> {
    for (id, start, end) in ebml::iter_children(payload) {
        if id != ID_BLOCK {
            continue;
        }
        let bh = ebml::parse_elem_header(&payload[start..end])?;
        let bbody = &payload[start + bh.header_len..end];
        let (track, rel_ts, frames) = ebml::block_header_info(bbody)?;
        if track != target_track {
            return None;
        }
        let orig_block_data_start =
            i64::try_from(group_data_start.checked_add((start + bh.header_len) as u64)?).ok()?;
        return Some((orig_block_data_start, rel_ts, frames));
    }
    None
}

fn stream_cluster_blocks<R: Read>(
    cursor: &mut StreamCursor<R>,
    headers: &ParsedHeaders,
    cluster_size: Option<u64>,
    collector: &mut BlockCollector,
) -> Result<Option<ElemHeader>, String> {
    let cluster_end = cluster_size.and_then(|s| cursor.file_pos.checked_add(s));
    let mut cluster_ts: Option<u64> = None;

    while !collector.reached_end {
        if cluster_end.is_some_and(|end| cursor.file_pos >= end)
            || headers
                .segment_end
                .is_some_and(|end| cursor.file_pos >= end)
        {
            return Ok(None);
        }
        let Some(child) = ebml::read_elem_header_stream(cursor)? else {
            return Ok(None);
        };
        if cluster_end.is_none() && ebml::is_top_level_segment_id(child.id) {
            return Ok(Some(child));
        }
        let Some(sz) = child.size else {
            return Err("unknown-size element inside Matroska Cluster".into());
        };
        match child.id {
            ID_CLUSTER_TIMESTAMP => {
                let len = usize::try_from(sz).map_err(|_| "invalid Cluster Timestamp")?;
                if len > 8 {
                    return Err("invalid Cluster Timestamp length".into());
                }
                let bytes = cursor.read_exact_vec(len)?;
                cluster_ts = Some(ebml::decode_uint(&bytes).ok_or("invalid Cluster Timestamp")?);
            }
            ID_SIMPLE_BLOCK => {
                let orig_data_start =
                    i64::try_from(cursor.file_pos).map_err(|_| "block offset overflow")?;
                let prefix_len = (sz as usize).min(12);
                if prefix_len < 4 {
                    cursor.skip_exact(sz)?;
                    continue;
                }
                let prefix = cursor.read_exact_vec(prefix_len)?;
                let Some((track, rel_ts, frames)) = ebml::block_header_info(&prefix) else {
                    cursor.skip_exact(sz - prefix_len as u64)?;
                    continue;
                };
                if track != headers.target_track_number {
                    cursor.skip_exact(sz - prefix_len as u64)?;
                    continue;
                }
                let total_len = usize::try_from(sz).map_err(|_| "audio block too large")?;
                if total_len > MAX_AUDIO_BLOCK_BYTES {
                    return Err("audio SimpleBlock exceeds bounded capacity".into());
                }
                let mut payload = Vec::with_capacity(total_len);
                payload.extend_from_slice(&prefix);
                let rest = cursor.read_exact_vec(total_len - prefix_len)?;
                payload.extend_from_slice(&rest);
                let ts = cluster_ts.ok_or("Matroska SimpleBlock missing Cluster Timestamp")?;
                collector.push(
                    KeptBlock {
                        cluster_ts: ts,
                        orig_data_start,
                        element_id: ID_SIMPLE_BLOCK,
                        payload,
                        frames,
                    },
                    rel_ts,
                )?;
            }
            ID_BLOCK_GROUP => {
                let group_data_start = cursor.file_pos;
                if sz > MAX_AUDIO_BLOCK_BYTES as u64 {
                    cursor.skip_exact(sz)?;
                    continue;
                }
                let payload = cursor.read_exact_vec(sz as usize)?;
                if let Some((orig_data_start, rel_ts, frames)) =
                    parse_block_group_audio(&payload, group_data_start, headers.target_track_number)
                {
                    let ts = cluster_ts.ok_or("Matroska BlockGroup missing Cluster Timestamp")?;
                    collector.push(
                        KeptBlock {
                            cluster_ts: ts,
                            orig_data_start,
                            element_id: ID_BLOCK_GROUP,
                            payload,
                            frames,
                        },
                        rel_ts,
                    )?;
                }
            }
            _ => cursor.skip_exact(sz)?,
        }
    }
    Ok(None)
}

fn assemble_local_mkv(
    headers: &ParsedHeaders,
    kept: Vec<KeptBlock>,
) -> Result<RemoteMatroskaSlice, String> {
    if kept.is_empty() {
        return Err("no audio blocks in selected remote Matroska window".into());
    }
    let mut out = Vec::with_capacity(64 * 1024);
    out.extend_from_slice(&headers.ebml_element);
    out.extend_from_slice(&ebml::encode_id(ID_SEGMENT));
    out.extend_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
    out.extend_from_slice(&headers.info_element);
    out.extend_from_slice(&ebml::encode_element(
        ID_TRACKS,
        &headers.track_entry_element,
    )?);

    let mut spans = Vec::with_capacity(kept.len());
    let mut idx = 0usize;
    while idx < kept.len() {
        let cluster_ts = kept[idx].cluster_ts;
        let mut cluster_body = ebml::encode_uint_element(ID_CLUSTER_TIMESTAMP, cluster_ts)?;
        let mut block_offsets = Vec::new();
        while idx < kept.len() && kept[idx].cluster_ts == cluster_ts {
            let block = &kept[idx];
            let rel_start = cluster_body.len();
            let elem = ebml::encode_element(block.element_id, &block.payload)?;
            cluster_body.extend_from_slice(&elem);
            let rel_end = cluster_body.len();
            block_offsets.push((rel_start, rel_end, block.orig_data_start));
            idx += 1;
        }
        out.extend_from_slice(&ebml::encode_id(ID_CLUSTER));
        let size_bytes = ebml::encode_size(cluster_body.len())?;
        out.extend_from_slice(&size_bytes);
        let body_base = out.len();
        out.extend_from_slice(&cluster_body);
        for (rel_start, rel_end, orig_pos) in block_offsets {
            spans.push(BlockPosSpan {
                local_start: (body_base + rel_start) as i64,
                local_end: (body_base + rel_end) as i64,
                orig_pos,
            });
        }
    }

    Ok(RemoteMatroskaSlice {
        local_mkv: out,
        pos_map: BlockPosMap::new(spans)?,
    })
}

fn collect_clusters_and_assemble<R: Read>(
    cursor: &mut StreamCursor<R>,
    headers: &ParsedHeaders,
    mut pending_header: Option<ElemHeader>,
    start_us: i64,
    end_us: i64,
    rate: u32,
) -> Result<RemoteMatroskaSlice, String> {
    let mut collector = BlockCollector::new(start_us, end_us, headers.codec_delay_ns, rate);

    while !collector.reached_end {
        if headers
            .segment_end
            .is_some_and(|end| cursor.file_pos >= end)
        {
            break;
        }
        let elem = match pending_header.take() {
            Some(h) => h,
            None => match ebml::read_elem_header_stream(cursor)? {
                Some(h) => h,
                None => break,
            },
        };
        if elem.id == ID_CLUSTER {
            pending_header = stream_cluster_blocks(cursor, headers, elem.size, &mut collector)?;
        } else if let Some(sz) = elem.size {
            cursor.skip_exact(sz)?;
        } else {
            break;
        }
    }

    assemble_local_mkv(headers, collector.finish())
}

pub(super) fn extract_remote_window(
    url: &str,
    source: &CaptureSourceFacts,
    bounds_us: (i64, i64),
    deadline_at: Instant,
    control: &crate::WorkControl,
) -> Result<RemoteMatroskaSlice, String> {
    let (start_us, end_us) = bounds_us;
    let rate = source
        .native_sample_rate
        .filter(|&r| r > 0)
        .unwrap_or(48_000);
    let mut http = RemoteHttpClient::new(url, deadline_at, control)?;
    match http.open_initial_head(INITIAL_HEADER_BYTES as usize, deadline_at, control)? {
        InitialHeadResponse::RangeCapable(head) => {
            let headers =
                load_headers_from_head(&mut http, head, source, start_us, deadline_at, control)?;
            let cluster_start = choose_cluster_start(&headers, start_us)?;
            let mut cursor = http.open_stream(cluster_start, deadline_at, control)?;
            collect_clusters_and_assemble(&mut cursor, &headers, None, start_us, end_us, rate)
        }
        InitialHeadResponse::Sequential200(mut cursor) => {
            let (headers, first_cluster_elem) = load_headers_sequential(&mut cursor, source)?;
            collect_clusters_and_assemble(
                &mut cursor,
                &headers,
                Some(first_cluster_elem),
                start_us,
                end_us,
                rate,
            )
        }
    }
}
