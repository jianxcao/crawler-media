//! Minimal bounded EBML/Matroska binary primitives for remote Cluster extraction.
use std::io::Read;

pub(super) const ID_EBML: u32 = 0x1A45_DFA3;
pub(super) const ID_SEGMENT: u32 = 0x1853_8067;
pub(super) const ID_SEEK_HEAD: u32 = 0x114D_9B74;
pub(super) const ID_SEEK: u32 = 0x4DBB;
pub(super) const ID_SEEK_ID: u32 = 0x53AB;
pub(super) const ID_SEEK_POSITION: u32 = 0x53AC;
pub(super) const ID_INFO: u32 = 0x1549_A966;
pub(super) const ID_TIMESTAMP_SCALE: u32 = 0x002A_D7B1;
pub(super) const ID_TRACKS: u32 = 0x1654_AE6B;
pub(super) const ID_TRACK_ENTRY: u32 = 0xAE;
pub(super) const ID_TRACK_NUMBER: u32 = 0xD7;
pub(super) const ID_CODEC_DELAY: u32 = 0x56AA;
pub(super) const ID_CUES: u32 = 0x1C53_BB6B;
pub(super) const ID_CUE_POINT: u32 = 0xBB;
pub(super) const ID_CUE_TIME: u32 = 0xB3;
pub(super) const ID_CUE_TRACK_POSITIONS: u32 = 0xB7;
pub(super) const ID_CUE_CLUSTER_POSITION: u32 = 0xF1;
pub(super) const ID_CLUSTER: u32 = 0x1F43_B675;
pub(super) const ID_CLUSTER_TIMESTAMP: u32 = 0xE7;
pub(super) const ID_SIMPLE_BLOCK: u32 = 0xA3;
pub(super) const ID_BLOCK_GROUP: u32 = 0xA0;
pub(super) const ID_BLOCK: u32 = 0xA1;

pub(super) fn read_vint_id(buf: &[u8]) -> Option<(u32, usize)> {
    let first = *buf.first()?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    if len > 4 || buf.len() < len {
        return None;
    }
    let mut id = 0u32;
    for &b in &buf[..len] {
        id = (id << 8) | u32::from(b);
    }
    Some((id, len))
}

pub(super) fn read_vint_size(buf: &[u8]) -> Option<(Option<u64>, usize)> {
    let first = *buf.first()?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || buf.len() < len {
        return None;
    }
    let mask = if len == 8 { 0 } else { (1u8 << (8 - len)) - 1 };
    let mut val = u64::from(first & mask);
    for &b in &buf[1..len] {
        val = (val << 8) | u64::from(b);
    }
    let unknown = (1u64 << (7 * len)) - 1;
    Some(((val != unknown).then_some(val), len))
}

pub(super) fn read_vint_uint(buf: &[u8]) -> Option<(u64, usize)> {
    let (val, len) = read_vint_size(buf)?;
    Some((val?, len))
}

pub(super) fn decode_uint(bytes: &[u8]) -> Option<u64> {
    if bytes.len() > 8 {
        return None;
    }
    let mut val = 0u64;
    for &b in bytes {
        val = (val << 8) | u64::from(b);
    }
    Some(val)
}

pub(super) fn encode_id(id: u32) -> Vec<u8> {
    let bytes = id.to_be_bytes();
    let start = bytes.iter().position(|&b| b != 0).unwrap_or(3);
    bytes[start..].to_vec()
}

pub(super) fn encode_size(length: usize) -> Result<Vec<u8>, String> {
    for count in 1..=8 {
        if (length as u64) < (1u64 << (7 * count)) - 1 {
            let encoded = (length as u64) | (1u64 << (7 * count));
            return Ok(encoded.to_be_bytes()[8 - count..].to_vec());
        }
    }
    Err("EBML element size overflow".into())
}

pub(super) fn encode_uint_element(id: u32, value: u64) -> Result<Vec<u8>, String> {
    let bytes = value.to_be_bytes();
    let start = bytes.iter().position(|&b| b != 0).unwrap_or(7);
    encode_element(id, &bytes[start..])
}

pub(super) fn encode_element(id: u32, payload: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = encode_id(id);
    out.extend_from_slice(&encode_size(payload.len())?);
    out.extend_from_slice(payload);
    Ok(out)
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ElemHeader {
    pub id: u32,
    pub header_len: usize,
    pub size: Option<u64>,
}

pub(super) fn parse_elem_header(buf: &[u8]) -> Option<ElemHeader> {
    let (id, id_len) = read_vint_id(buf)?;
    let (size, size_len) = read_vint_size(&buf[id_len..])?;
    Some(ElemHeader {
        id,
        header_len: id_len + size_len,
        size,
    })
}

pub(super) fn iter_children(buf: &[u8]) -> Vec<(u32, usize, usize)> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < buf.len() {
        let Some(hdr) = parse_elem_header(&buf[at..]) else {
            break;
        };
        let data_start = at + hdr.header_len;
        let Some(sz) = hdr.size.and_then(|s| usize::try_from(s).ok()) else {
            break;
        };
        let Some(data_end) = data_start.checked_add(sz) else {
            break;
        };
        if data_end > buf.len() {
            break;
        }
        out.push((hdr.id, at, data_end));
        at = data_end;
    }
    out
}

pub(super) fn is_top_level_segment_id(id: u32) -> bool {
    matches!(
        id,
        ID_SEEK_HEAD
            | ID_INFO
            | ID_TRACKS
            | ID_CUES
            | ID_CLUSTER
            | 0x1941_A469 // Attachments
            | 0x1043_A770 // Chapters
            | 0x1254_C367 // Tags
    )
}

fn read_exact_checked<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<(), String> {
    let mut done = 0usize;
    while done < buf.len() {
        match reader.read(&mut buf[done..]) {
            Ok(0) => return Err("unexpected EOF in EBML element header".into()),
            Ok(n) => done += n,
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

pub(super) fn read_elem_header_stream<R: Read>(
    reader: &mut R,
) -> Result<Option<ElemHeader>, String> {
    let mut first = [0u8; 1];
    match reader.read(&mut first) {
        Ok(0) => return Ok(None),
        Ok(_) => {}
        Err(e) => return Err(e.to_string()),
    }
    if first[0] == 0 {
        return Err("invalid EBML element ID".into());
    }
    let id_len = first[0].leading_zeros() as usize + 1;
    if id_len > 4 {
        return Err("invalid EBML element ID length".into());
    }
    let mut id_buf = [0u8; 4];
    id_buf[0] = first[0];
    if id_len > 1 {
        read_exact_checked(reader, &mut id_buf[1..id_len])?;
    }
    let (id, _) = read_vint_id(&id_buf[..id_len]).ok_or("invalid EBML element ID")?;

    let mut sfirst = [0u8; 1];
    read_exact_checked(reader, &mut sfirst)?;
    if sfirst[0] == 0 {
        return Err("invalid EBML element size".into());
    }
    let size_len = sfirst[0].leading_zeros() as usize + 1;
    if size_len > 8 {
        return Err("invalid EBML element size length".into());
    }
    let mut size_buf = [0u8; 8];
    size_buf[0] = sfirst[0];
    if size_len > 1 {
        read_exact_checked(reader, &mut size_buf[1..size_len])?;
    }
    let (size, _) = read_vint_size(&size_buf[..size_len]).ok_or("invalid EBML element size")?;
    Ok(Some(ElemHeader {
        id,
        header_len: id_len + size_len,
        size,
    }))
}

pub(super) fn block_header_info(payload: &[u8]) -> Option<(u64, i16, usize)> {
    let (track_num, tlen) = read_vint_uint(payload)?;
    if payload.len() < tlen + 3 {
        return None;
    }
    let rel_ts = i16::from_be_bytes([payload[tlen], payload[tlen + 1]]);
    let flags = payload[tlen + 2];
    let lacing = (flags >> 1) & 0x03;
    let frames = if lacing == 0 {
        1usize
    } else {
        usize::from(*payload.get(tlen + 3)?) + 1
    };
    Some((track_num, rel_ts, frames))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct CancelMidHeaderReader {
        step: usize,
        err_kind: std::io::ErrorKind,
    }

    impl Read for CancelMidHeaderReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.step += 1;
            if self.step == 1 {
                // First byte of 4-byte Cluster ID 0x1F43B675
                buf[0] = 0x1F;
                return Ok(1);
            }
            if self.step > 5 {
                panic!("read_elem_header_stream looped indefinitely on cancellation error");
            }
            Err(std::io::Error::new(self.err_kind, "capture cancelled"))
        }
    }

    #[test]
    fn read_elem_header_stream_stops_immediately_on_mid_header_cancel_or_interrupted() {
        for kind in [std::io::ErrorKind::Interrupted, std::io::ErrorKind::Other] {
            let mut reader = CancelMidHeaderReader {
                step: 0,
                err_kind: kind,
            };
            let err = read_elem_header_stream(&mut reader).unwrap_err();
            assert!(err.contains("capture cancelled"), "{err}");
            assert_eq!(reader.step, 2);
        }
    }
}
