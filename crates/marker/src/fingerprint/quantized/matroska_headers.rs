//! Remote Matroska header, SeekHead, Info, Tracks, Cues, and top-level element walking.

use std::collections::BTreeMap;
use std::io::Read;
use std::time::Instant;

use super::ebml::{
    self, ElemHeader, ID_CLUSTER, ID_CODEC_DELAY, ID_CUE_CLUSTER_POSITION, ID_CUE_POINT,
    ID_CUE_TIME, ID_CUE_TRACK_POSITIONS, ID_CUES, ID_EBML, ID_INFO, ID_SEEK, ID_SEEK_HEAD,
    ID_SEEK_ID, ID_SEEK_POSITION, ID_SEGMENT, ID_TIMESTAMP_SCALE, ID_TRACK_ENTRY, ID_TRACK_NUMBER,
    ID_TRACKS,
};
use super::remote_http::{MAX_META_ELEMENT_BYTES, RemoteHttpClient, StreamCursor};
use crate::CaptureSourceFacts;

pub(super) const INITIAL_HEADER_BYTES: u64 = 64 * 1024;
const CUE_BACKTRACK_US: i64 = 500_000;
const MAX_TOP_LEVEL_WALK_STEPS: usize = 64;

pub(super) struct ParsedHeaders {
    pub ebml_element: Vec<u8>,
    pub info_element: Vec<u8>,
    pub track_entry_element: Vec<u8>,
    pub target_track_number: u64,
    pub codec_delay_ns: u64,
    pub segment_end: Option<u64>,
    pub first_cluster_offset: Option<u64>,
    pub cues: Vec<(u64, u64)>,
}

fn fetch_exact_element(
    http: &mut RemoteHttpClient,
    abs_offset: u64,
    total_len: u64,
    expected_id: u32,
    deadline_at: Instant,
    control: &crate::WorkControl,
) -> Result<Vec<u8>, String> {
    if total_len > MAX_META_ELEMENT_BYTES {
        return Err("Matroska metadata element exceeds bounded capacity".into());
    }
    let total = usize::try_from(total_len).map_err(|_| "metadata element too large")?;
    let raw = http.fetch_range(abs_offset, abs_offset + total_len - 1, deadline_at, control)?;
    if raw.len() < total {
        return Err("truncated Matroska metadata element".into());
    }
    let hdr = ebml::parse_elem_header(&raw).ok_or("malformed remote Matroska element")?;
    if hdr.id != expected_id {
        return Err("unexpected remote Matroska element at offset".into());
    }
    Ok(raw[..total].to_vec())
}

fn fetch_element_at(
    http: &mut RemoteHttpClient,
    abs_offset: u64,
    expected_id: u32,
    deadline_at: Instant,
    control: &crate::WorkControl,
) -> Result<Vec<u8>, String> {
    let probe = http.fetch_range(
        abs_offset,
        abs_offset.saturating_add(65_535),
        deadline_at,
        control,
    )?;
    let hdr = ebml::parse_elem_header(&probe).ok_or("malformed remote Matroska element")?;
    if hdr.id != expected_id {
        return Err("unexpected remote Matroska element at SeekHead position".into());
    }
    let size = hdr
        .size
        .ok_or("unknown-size Matroska metadata element unsupported")?;
    let total = hdr
        .header_len
        .checked_add(usize::try_from(size).map_err(|_| "metadata element too large")?)
        .ok_or("metadata element overflow")?;
    if total as u64 > MAX_META_ELEMENT_BYTES {
        return Err("Matroska metadata element exceeds bounded capacity".into());
    }
    if probe.len() >= total {
        return Ok(probe[..total].to_vec());
    }
    let tail_start = abs_offset
        .checked_add(probe.len() as u64)
        .ok_or("Matroska metadata element offset overflow")?;
    let tail_end = abs_offset
        .checked_add(total as u64)
        .and_then(|end| end.checked_sub(1))
        .ok_or("Matroska metadata element offset overflow")?;
    let tail = http.fetch_range(tail_start, tail_end, deadline_at, control)?;
    let mut full = probe;
    full.extend_from_slice(&tail);
    if full.len() < total {
        return Err("truncated Matroska metadata element".into());
    }
    full.truncate(total);
    Ok(full)
}

fn parse_seek_head(payload: &[u8], seg_offset: u64, out: &mut BTreeMap<u32, Vec<u64>>) {
    for (id, start, end) in ebml::iter_children(payload) {
        if id != ID_SEEK {
            continue;
        }
        let Some(hdr) = ebml::parse_elem_header(&payload[start..end]) else {
            continue;
        };
        let body = &payload[start + hdr.header_len..end];
        let mut seek_id = None;
        let mut seek_pos = None;
        for (cid, cs, ce) in ebml::iter_children(body) {
            let Some(ch) = ebml::parse_elem_header(&body[cs..ce]) else {
                continue;
            };
            let cbody = &body[cs + ch.header_len..ce];
            if cid == ID_SEEK_ID && !cbody.is_empty() && cbody.len() <= 4 {
                let mut v = 0u32;
                for &b in cbody {
                    v = (v << 8) | u32::from(b);
                }
                seek_id = Some(v);
            } else if cid == ID_SEEK_POSITION {
                seek_pos = ebml::decode_uint(cbody);
            }
        }
        if let (Some(sid), Some(pos)) = (seek_id, seek_pos)
            && let Some(abs) = seg_offset.checked_add(pos)
        {
            out.entry(sid).or_default().push(abs);
        }
    }
}

fn parse_cues(cues_elem: &[u8], seg_offset: u64) -> Result<Vec<(u64, u64)>, String> {
    let hdr = ebml::parse_elem_header(cues_elem).ok_or("malformed Cues element")?;
    if hdr.id != ID_CUES {
        return Err("expected Cues element".into());
    }
    let body = &cues_elem[hdr.header_len..];
    let mut points = Vec::new();
    for (id, start, end) in ebml::iter_children(body) {
        if id != ID_CUE_POINT {
            continue;
        }
        let Some(ph) = ebml::parse_elem_header(&body[start..end]) else {
            continue;
        };
        let pbody = &body[start + ph.header_len..end];
        let mut cue_time = None;
        let mut min_cluster_pos: Option<u64> = None;
        for (cid, cs, ce) in ebml::iter_children(pbody) {
            let Some(ch) = ebml::parse_elem_header(&pbody[cs..ce]) else {
                continue;
            };
            let cbody = &pbody[cs + ch.header_len..ce];
            if cid == ID_CUE_TIME {
                cue_time = ebml::decode_uint(cbody);
            } else if cid == ID_CUE_TRACK_POSITIONS {
                for (tid, ts, te) in ebml::iter_children(cbody) {
                    if tid == ID_CUE_CLUSTER_POSITION
                        && let Some(th) = ebml::parse_elem_header(&cbody[ts..te])
                        && let Some(rel) = ebml::decode_uint(&cbody[ts + th.header_len..te])
                    {
                        min_cluster_pos = Some(min_cluster_pos.map_or(rel, |cur| cur.min(rel)));
                    }
                }
            }
        }
        if let (Some(time), Some(rel)) = (cue_time, min_cluster_pos)
            && let Some(abs) = seg_offset.checked_add(rel)
        {
            points.push((time, abs));
        }
    }
    points.sort_by_key(|&(t, pos)| (t, pos));
    Ok(points)
}

fn parse_info_and_verify_scale(info_elem: &[u8]) -> Result<(), String> {
    let hdr = ebml::parse_elem_header(info_elem).ok_or("malformed Info element")?;
    if hdr.id != ID_INFO {
        return Err("expected Info element".into());
    }
    let body = &info_elem[hdr.header_len..];
    let mut scale = 1_000_000u64;
    for (id, start, end) in ebml::iter_children(body) {
        if id == ID_TIMESTAMP_SCALE
            && let Some(ch) = ebml::parse_elem_header(&body[start..end])
        {
            scale = ebml::decode_uint(&body[start + ch.header_len..end])
                .ok_or("invalid TimestampScale")?;
        }
    }
    if scale != 1_000_000 {
        return Err("unsupported Matroska TimestampScale".into());
    }
    Ok(())
}

fn extract_target_track(
    tracks_elem: &[u8],
    stream_index: u32,
) -> Result<(Vec<u8>, u64, u64), String> {
    let hdr = ebml::parse_elem_header(tracks_elem).ok_or("malformed Tracks element")?;
    if hdr.id != ID_TRACKS {
        return Err("expected Tracks element".into());
    }
    let body = &tracks_elem[hdr.header_len..];
    let mut idx = 0u32;
    for (id, start, end) in ebml::iter_children(body) {
        if id != ID_TRACK_ENTRY {
            continue;
        }
        if idx == stream_index {
            let entry_raw = body[start..end].to_vec();
            let eh = ebml::parse_elem_header(&entry_raw).ok_or("malformed TrackEntry")?;
            let ebody = &entry_raw[eh.header_len..];
            let mut track_number = None;
            let mut codec_delay_ns = 0u64;
            for (cid, cs, ce) in ebml::iter_children(ebody) {
                let Some(ch) = ebml::parse_elem_header(&ebody[cs..ce]) else {
                    continue;
                };
                let cbody = &ebody[cs + ch.header_len..ce];
                if cid == ID_TRACK_NUMBER {
                    track_number = ebml::decode_uint(cbody);
                } else if cid == ID_CODEC_DELAY {
                    codec_delay_ns = ebml::decode_uint(cbody).unwrap_or(0);
                }
            }
            let tn = track_number.ok_or("missing Matroska TrackNumber")?;
            return Ok((entry_raw, tn, codec_delay_ns));
        }
        idx += 1;
    }
    Err("audio stream index missing from Matroska Tracks".into())
}

#[derive(Default)]
struct InitialHeadScan {
    seeks: BTreeMap<u32, Vec<u64>>,
    info_elem: Option<Vec<u8>>,
    tracks_elem: Option<Vec<u8>>,
    cues_elem: Option<Vec<u8>>,
    first_cluster_offset: Option<u64>,
    next_top_level_offset: Option<u64>,
    top_level_error: Option<&'static str>,
}

fn scan_initial_segment_head(head: &[u8], segment_data_offset: u64) -> InitialHeadScan {
    let mut scan = InitialHeadScan::default();
    let mut at = segment_data_offset as usize;
    while at < head.len() {
        let Some(hdr) = ebml::parse_elem_header(&head[at..]) else {
            scan.next_top_level_offset = Some(at as u64);
            break;
        };
        if hdr.id == ID_CLUSTER {
            scan.first_cluster_offset = Some(at as u64);
            break;
        }
        let Some(sz_u64) = hdr.size else {
            scan.top_level_error = Some("unknown top-level Matroska element size before Cluster");
            break;
        };
        let Some(end_u64) = (at as u64)
            .checked_add(hdr.header_len as u64)
            .and_then(|s| s.checked_add(sz_u64))
        else {
            scan.top_level_error = Some("Matroska top-level element offset overflow");
            break;
        };
        if end_u64 > head.len() as u64 {
            if matches!(hdr.id, ID_SEEK_HEAD | ID_INFO | ID_TRACKS | ID_CUES) {
                scan.seeks.entry(hdr.id).or_default().push(at as u64);
            }
            scan.next_top_level_offset = Some(end_u64);
            break;
        }
        let end = end_u64 as usize;
        match hdr.id {
            ID_SEEK_HEAD => parse_seek_head(
                &head[at + hdr.header_len..end],
                segment_data_offset,
                &mut scan.seeks,
            ),
            ID_INFO => scan.info_elem = Some(head[at..end].to_vec()),
            ID_TRACKS => scan.tracks_elem = Some(head[at..end].to_vec()),
            ID_CUES => scan.cues_elem = Some(head[at..end].to_vec()),
            _ => {}
        }
        at = end;
    }
    if scan.first_cluster_offset.is_none()
        && scan.next_top_level_offset.is_none()
        && scan.top_level_error.is_none()
        && at == head.len()
    {
        scan.next_top_level_offset = Some(at as u64);
    }
    scan
}

fn walk_top_level_elements(
    http: &mut RemoteHttpClient,
    scan: &mut InitialHeadScan,
    segment_end: Option<u64>,
    deadline_at: Instant,
    control: &crate::WorkControl,
) -> Result<(), String> {
    if let Some(err) = scan.top_level_error {
        return Err(err.into());
    }
    let Some(mut cursor) = scan.next_top_level_offset.take() else {
        return Ok(());
    };
    for _ in 0..MAX_TOP_LEVEL_WALK_STEPS {
        if segment_end.is_some_and(|end| cursor >= end)
            || http.file_size().is_some_and(|sz| cursor >= sz)
        {
            return Err("truncated Matroska segment before first Cluster".into());
        }
        let hdr_bytes =
            http.fetch_range(cursor, cursor.saturating_add(15), deadline_at, control)?;
        if hdr_bytes.is_empty() {
            return Err("truncated Matroska segment before first Cluster".into());
        }
        let hdr = ebml::parse_elem_header(&hdr_bytes)
            .ok_or("truncated or malformed Matroska top-level header")?;
        if hdr.id == ID_CLUSTER {
            scan.first_cluster_offset = Some(cursor);
            return Ok(());
        }
        let sz = hdr
            .size
            .ok_or("unknown top-level Matroska element size before Cluster")?;
        let total_len = (hdr.header_len as u64)
            .checked_add(sz)
            .ok_or("Matroska top-level element offset overflow")?;
        let next = cursor
            .checked_add(total_len)
            .ok_or("Matroska top-level element offset overflow")?;
        if segment_end.is_some_and(|end| next > end) || http.file_size().is_some_and(|fs| next > fs)
        {
            return Err("truncated Matroska element before first Cluster".into());
        }
        match hdr.id {
            ID_INFO if scan.info_elem.is_none() => {
                scan.info_elem = Some(fetch_exact_element(
                    http,
                    cursor,
                    total_len,
                    ID_INFO,
                    deadline_at,
                    control,
                )?);
            }
            ID_TRACKS if scan.tracks_elem.is_none() => {
                scan.tracks_elem = Some(fetch_exact_element(
                    http,
                    cursor,
                    total_len,
                    ID_TRACKS,
                    deadline_at,
                    control,
                )?);
            }
            ID_CUES if scan.cues_elem.is_none() => {
                scan.cues_elem = Some(fetch_exact_element(
                    http,
                    cursor,
                    total_len,
                    ID_CUES,
                    deadline_at,
                    control,
                )?);
            }
            ID_SEEK_HEAD => {
                scan.seeks.entry(ID_SEEK_HEAD).or_default().push(cursor);
            }
            _ => {}
        }
        cursor = next;
    }
    Err("exceeded top-level element walk limit before Matroska Cluster".into())
}

fn follow_seek_heads(
    http: &mut RemoteHttpClient,
    scan: &mut InitialHeadScan,
    segment_data_offset: u64,
    seen: &mut Vec<u64>,
    deadline_at: Instant,
    control: &crate::WorkControl,
) {
    if let Some(sh_positions) = scan.seeks.get(&ID_SEEK_HEAD).cloned() {
        for pos in sh_positions.into_iter().take(2) {
            if seen.contains(&pos) {
                continue;
            }
            seen.push(pos);
            if let Ok(elem) = fetch_element_at(http, pos, ID_SEEK_HEAD, deadline_at, control)
                && let Some(sh) = ebml::parse_elem_header(&elem)
            {
                parse_seek_head(&elem[sh.header_len..], segment_data_offset, &mut scan.seeks);
            }
        }
    }
}

fn resolve_element(
    inline: Option<Vec<u8>>,
    seeks: &BTreeMap<u32, Vec<u64>>,
    id: u32,
    missing_msg: &'static str,
    http: &mut RemoteHttpClient,
    deadline_at: Instant,
    control: &crate::WorkControl,
) -> Result<Vec<u8>, String> {
    if let Some(v) = inline {
        return Ok(v);
    }
    let pos = seeks
        .get(&id)
        .and_then(|v| v.first().copied())
        .ok_or(missing_msg)?;
    fetch_element_at(http, pos, id, deadline_at, control)
}

fn parse_ebml_and_segment_prefix(head: &[u8]) -> Result<(Vec<u8>, u64, Option<u64>), String> {
    let ebml_hdr = ebml::parse_elem_header(head).ok_or("missing EBML header")?;
    if ebml_hdr.id != ID_EBML {
        return Err("remote source is not Matroska/EBML".into());
    }
    let ebml_size = ebml_hdr
        .size
        .and_then(|s| usize::try_from(s).ok())
        .ok_or("invalid EBML header size")?;
    let ebml_end = ebml_hdr
        .header_len
        .checked_add(ebml_size)
        .filter(|&e| e <= head.len())
        .ok_or("truncated EBML header")?;
    let ebml_element = head[..ebml_end].to_vec();

    let seg_hdr = ebml::parse_elem_header(&head[ebml_end..]).ok_or("missing Matroska Segment")?;
    if seg_hdr.id != ID_SEGMENT {
        return Err("expected Matroska Segment element".into());
    }
    let segment_data_offset = (ebml_end + seg_hdr.header_len) as u64;
    let segment_end = seg_hdr
        .size
        .and_then(|sz| segment_data_offset.checked_add(sz));
    Ok((ebml_element, segment_data_offset, segment_end))
}

fn resolve_cues(
    scan: &mut InitialHeadScan,
    segment_data_offset: u64,
    http: &mut RemoteHttpClient,
    deadline_at: Instant,
    control: &crate::WorkControl,
) -> Result<Vec<(u64, u64)>, String> {
    match scan.cues_elem.take() {
        Some(raw) => parse_cues(&raw, segment_data_offset),
        None => match scan.seeks.get(&ID_CUES).and_then(|v| v.first().copied()) {
            Some(pos) => {
                let raw = fetch_element_at(http, pos, ID_CUES, deadline_at, control)?;
                parse_cues(&raw, segment_data_offset)
            }
            None => Ok(Vec::new()),
        },
    }
}

pub(super) fn load_headers_from_head(
    http: &mut RemoteHttpClient,
    head: Vec<u8>,
    source: &CaptureSourceFacts,
    start_us: i64,
    deadline_at: Instant,
    control: &crate::WorkControl,
) -> Result<ParsedHeaders, String> {
    let (ebml_element, segment_data_offset, segment_end) = parse_ebml_and_segment_prefix(&head)?;

    let mut scan = scan_initial_segment_head(&head, segment_data_offset);
    let mut seen_seek_heads = Vec::new();
    if scan.info_elem.is_none() || scan.tracks_elem.is_none() || scan.cues_elem.is_none() {
        follow_seek_heads(
            http,
            &mut scan,
            segment_data_offset,
            &mut seen_seek_heads,
            deadline_at,
            control,
        );
    }

    let missing_info = scan.info_elem.is_none() && !scan.seeks.contains_key(&ID_INFO);
    let missing_tracks = scan.tracks_elem.is_none() && !scan.seeks.contains_key(&ID_TRACKS);
    let need_cluster = scan.first_cluster_offset.is_none()
        && scan.cues_elem.is_none()
        && !scan.seeks.contains_key(&ID_CUES)
        && !scan.seeks.contains_key(&ID_CLUSTER);
    if missing_info || missing_tracks || need_cluster {
        walk_top_level_elements(http, &mut scan, segment_end, deadline_at, control)?;
        if scan.info_elem.is_none() || scan.tracks_elem.is_none() || scan.cues_elem.is_none() {
            follow_seek_heads(
                http,
                &mut scan,
                segment_data_offset,
                &mut seen_seek_heads,
                deadline_at,
                control,
            );
        }
    }

    let info_element = resolve_element(
        scan.info_elem.take(),
        &scan.seeks,
        ID_INFO,
        "Matroska Info element not found",
        http,
        deadline_at,
        control,
    )?;
    parse_info_and_verify_scale(&info_element)?;

    let tracks_element = resolve_element(
        scan.tracks_elem.take(),
        &scan.seeks,
        ID_TRACKS,
        "Matroska Tracks element not found",
        http,
        deadline_at,
        control,
    )?;
    let (track_entry_element, target_track_number, codec_delay_ns) =
        extract_target_track(&tracks_element, source.audio_stream_index)?;

    let cues = resolve_cues(&mut scan, segment_data_offset, http, deadline_at, control)?;

    let mut first_cluster_offset = scan
        .first_cluster_offset
        .or_else(|| scan.seeks.get(&ID_CLUSTER).and_then(|v| v.first().copied()));
    if first_cluster_offset.is_none()
        && find_covering_cue(&cues, codec_delay_ns, start_us).is_none()
    {
        walk_top_level_elements(http, &mut scan, segment_end, deadline_at, control)?;
        first_cluster_offset = scan
            .first_cluster_offset
            .or_else(|| scan.seeks.get(&ID_CLUSTER).and_then(|v| v.first().copied()));
    }

    Ok(ParsedHeaders {
        ebml_element,
        info_element,
        track_entry_element,
        target_track_number,
        codec_delay_ns,
        segment_end,
        first_cluster_offset,
        cues,
    })
}

fn find_covering_cue(cues: &[(u64, u64)], codec_delay_ns: u64, start_us: i64) -> Option<u64> {
    let codec_delay_ms = i128::from(codec_delay_ns / 1_000_000);
    let target_us = i128::from(start_us.saturating_sub(CUE_BACKTRACK_US));
    cues.iter()
        .rev()
        .find(|&&(cue_ms, _)| (i128::from(cue_ms) - codec_delay_ms) * 1000 <= target_us)
        .map(|&(_, pos)| pos)
}

pub(super) fn load_headers_sequential<R: Read>(
    cursor: &mut StreamCursor<R>,
    source: &CaptureSourceFacts,
) -> Result<(ParsedHeaders, ElemHeader), String> {
    let ebml_hdr = ebml::read_elem_header_stream(cursor)?.ok_or("missing EBML header")?;
    if ebml_hdr.id != ID_EBML {
        return Err("remote source is not Matroska/EBML".into());
    }
    let ebml_size = ebml_hdr.size.ok_or("invalid EBML header size")?;
    if ebml_size > MAX_META_ELEMENT_BYTES {
        return Err("Matroska metadata element exceeds bounded capacity".into());
    }
    let ebml_payload = cursor.read_exact_vec(ebml_size as usize)?;
    let ebml_element = ebml::encode_element(ID_EBML, &ebml_payload)?;

    let seg_hdr = ebml::read_elem_header_stream(cursor)?.ok_or("missing Matroska Segment")?;
    if seg_hdr.id != ID_SEGMENT {
        return Err("expected Matroska Segment element".into());
    }
    let segment_end = seg_hdr.size.and_then(|sz| cursor.file_pos.checked_add(sz));

    let mut info_element: Option<Vec<u8>> = None;
    let mut tracks_element: Option<Vec<u8>> = None;
    loop {
        if segment_end.is_some_and(|end| cursor.file_pos >= end) {
            return Err("truncated Matroska segment before first Cluster".into());
        }
        let elem = ebml::read_elem_header_stream(cursor)?
            .ok_or("truncated Matroska segment before first Cluster")?;
        if elem.id == ID_CLUSTER {
            let info_el =
                info_element.ok_or("Matroska Info element not found before first Cluster")?;
            parse_info_and_verify_scale(&info_el)?;
            let tracks_el =
                tracks_element.ok_or("Matroska Tracks element not found before first Cluster")?;
            let (track_entry_element, target_track_number, codec_delay_ns) =
                extract_target_track(&tracks_el, source.audio_stream_index)?;
            return Ok((
                ParsedHeaders {
                    ebml_element,
                    info_element: info_el,
                    track_entry_element,
                    target_track_number,
                    codec_delay_ns,
                    segment_end,
                    first_cluster_offset: None,
                    cues: Vec::new(),
                },
                elem,
            ));
        }
        let sz = elem
            .size
            .ok_or("unknown top-level Matroska element size before Cluster")?;
        match elem.id {
            ID_INFO if info_element.is_none() => {
                if sz > MAX_META_ELEMENT_BYTES {
                    return Err("Matroska metadata element exceeds bounded capacity".into());
                }
                let payload = cursor.read_exact_vec(sz as usize)?;
                info_element = Some(ebml::encode_element(ID_INFO, &payload)?);
            }
            ID_TRACKS if tracks_element.is_none() => {
                if sz > MAX_META_ELEMENT_BYTES {
                    return Err("Matroska metadata element exceeds bounded capacity".into());
                }
                let payload = cursor.read_exact_vec(sz as usize)?;
                tracks_element = Some(ebml::encode_element(ID_TRACKS, &payload)?);
            }
            _ => cursor.skip_exact(sz)?,
        }
    }
}

pub(super) fn choose_cluster_start(headers: &ParsedHeaders, start_us: i64) -> Result<u64, String> {
    if let Some(pos) = find_covering_cue(&headers.cues, headers.codec_delay_ns, start_us) {
        return Ok(pos);
    }
    headers
        .first_cluster_offset
        .ok_or_else(|| "Matroska Cluster start offset not found".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn fetch_element_at_rejects_near_u64_max_offset_without_overflow() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for incoming in listener.incoming() {
                let mut stream = incoming.unwrap();
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.to_ascii_lowercase().contains("range: bytes=0-0") {
                    let resp = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/10\r\nContent-Length: 1\r\nConnection: close\r\n\r\n\0";
                    stream.write_all(resp.as_bytes()).unwrap();
                    stream.flush().unwrap();
                    continue;
                }
                // ID_INFO (0x1549A966) + VINT size 20 (0x94) + 5 bytes of payload (10 bytes total).
                let body: [u8; 10] = [0x15, 0x49, 0xA9, 0x66, 0x94, 0, 0, 0, 0, 0];
                let start = u64::MAX - 10;
                let end = u64::MAX - 1;
                let total = u64::MAX;
                let resp = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
                stream.write_all(&body).unwrap();
                stream.flush().unwrap();
                break;
            }
        });

        let url = format!("http://{addr}/video.mkv");
        let deadline = Instant::now() + Duration::from_secs(5);
        let control = crate::WorkControl::default();
        let mut client = RemoteHttpClient::new(&url, deadline, &control).unwrap();
        let err = fetch_element_at(&mut client, u64::MAX - 10, ID_INFO, deadline, &control)
            .expect_err("near-u64::MAX offset must return overflow error instead of wrapping");
        assert_eq!(err, "Matroska metadata element offset overflow");
        server.join().unwrap();
    }

    #[test]
    fn find_covering_cue_handles_u64_max_without_overflow() {
        let cues = vec![(0, 100), (u64::MAX, 999_999)];
        assert_eq!(find_covering_cue(&cues, u64::MAX, 5_000_000), Some(100));
        assert_eq!(find_covering_cue(&cues, 0, 5_000_000), Some(100));
    }
}
