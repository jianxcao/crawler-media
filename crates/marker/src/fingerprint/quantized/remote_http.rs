//! Bounded HTTP Range transport for remote Matroska extraction.
use std::io::{BufReader, Read};
use std::time::Instant;

use super::remaining_ms;
use crate::redirect::ResolveError;

pub(super) const MAX_META_ELEMENT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_REMOTE_SCAN_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ContentRange {
    start: u64,
    end: u64,
    total: Option<u64>,
}

pub(super) enum InitialHeadResponse {
    RangeCapable(Vec<u8>),
    Sequential200(Box<StreamCursor<BufReader<RangeStreamReader>>>),
}

pub(super) struct RemoteHttpClient {
    resolved_url: String,
    user_agent: String,
    file_size: Option<u64>,
}

impl RemoteHttpClient {
    pub(super) fn new(
        url: &str,
        deadline_at: Instant,
        control: &crate::WorkControl,
    ) -> Result<Self, String> {
        let resolved_url = crate::redirect::resolve_remote_controlled(url, deadline_at, control)
            .map_err(|err| match err {
                ResolveError::Cancelled => "capture cancelled".to_string(),
                ResolveError::Timeout => "capture deadline exceeded".to_string(),
            })?;
        Ok(Self {
            resolved_url,
            user_agent: crate::target::active_probe_ua(),
            file_size: None,
        })
    }

    fn agent(&self, deadline_at: Instant, control: &crate::WorkControl) -> ureq::Agent {
        crate::cancellable_http::build_cancellable_agent(deadline_at, control.clone(), 10)
    }

    pub(super) fn file_size(&self) -> Option<u64> {
        self.file_size
    }

    pub(super) fn open_initial_head(
        &mut self,
        max_head_bytes: usize,
        deadline_at: Instant,
        control: &crate::WorkControl,
    ) -> Result<InitialHeadResponse, String> {
        let _ = remaining_ms(deadline_at, control)?;
        let max_len = (max_head_bytes as u64).min(MAX_META_ELEMENT_BYTES) as usize;
        let req_end = (max_len as u64).saturating_sub(1);
        let response = self
            .agent(deadline_at, control)
            .get(&self.resolved_url)
            .header("User-Agent", &self.user_agent)
            .header("Range", &format!("bytes=0-{req_end}"))
            .call()
            .map_err(|e| map_ureq_err(e, deadline_at, control))?;
        let status = response.status().as_u16();
        if status == 200 {
            let content_len = parse_content_length(response.headers());
            if let Some(cl) = content_len {
                update_file_size(&mut self.file_size, cl)?;
            }
            let reader = RangeStreamReader {
                resolved_url: self.resolved_url.clone(),
                user_agent: self.user_agent.clone(),
                initial_start: 0,
                next_offset: 0,
                file_size: self.file_size,
                body: Some(Box::new(response.into_body().into_reader())),
                seg_remaining: content_len,
                is_full_200: true,
                eof: false,
                total_fetched: 0,
                deadline_at,
                control: control.clone(),
            };
            return Ok(InitialHeadResponse::Sequential200(Box::new(StreamCursor {
                inner: BufReader::with_capacity(64 * 1024, reader),
                file_pos: 0,
                bytes_read: 0,
                deadline_at,
                control: control.clone(),
            })));
        }
        if status != 206 {
            return Err(format!("remote range request returned HTTP {status}"));
        }
        let cr = parse_required_content_range(response.headers())?;
        if cr.start != 0 {
            return Err(format!(
                "remote range response offset mismatch: expected 0, got {}",
                cr.start
            ));
        }
        if let Some(total) = cr.total {
            update_file_size(&mut self.file_size, total)?;
        }
        let declared_len = cr
            .end
            .checked_sub(cr.start)
            .and_then(|d| d.checked_add(1))
            .ok_or("invalid remote Content-Range length")?;
        let expect_bytes = declared_len.min(max_len as u64);
        let mut out = Vec::with_capacity(expect_bytes as usize);
        let mut reader = response.into_body().into_reader();
        let mut chunk = [0u8; 16_384];
        let mut got_part = 0u64;
        while got_part < expect_bytes {
            let _ = remaining_ms(deadline_at, control)?;
            let want = ((expect_bytes - got_part) as usize).min(chunk.len());
            let n = reader
                .read(&mut chunk[..want])
                .map_err(|e| map_io_err(e, deadline_at, control))?;
            if n == 0 {
                return Err("remote range response truncated before Content-Range end".into());
            }
            out.extend_from_slice(&chunk[..n]);
            got_part += n as u64;
        }
        if got_part == 0 {
            return Err("remote range response made zero progress".into());
        }
        if out.len() < max_len && self.file_size.is_none_or(|sz| (out.len() as u64) < sz) {
            let prefix_end = out.len() as u64;
            let rest = self.fetch_range_inner(
                prefix_end,
                req_end,
                Some(prefix_end),
                deadline_at,
                control,
            )?;
            out.extend_from_slice(&rest);
        }
        Ok(InitialHeadResponse::RangeCapable(out))
    }

    pub(super) fn fetch_range(
        &mut self,
        start: u64,
        end_inclusive: u64,
        deadline_at: Instant,
        control: &crate::WorkControl,
    ) -> Result<Vec<u8>, String> {
        self.fetch_range_inner(start, end_inclusive, None, deadline_at, control)
    }

    fn fetch_range_inner(
        &mut self,
        start: u64,
        end_inclusive: u64,
        verified_prefix_end: Option<u64>,
        deadline_at: Instant,
        control: &crate::WorkControl,
    ) -> Result<Vec<u8>, String> {
        let _ = remaining_ms(deadline_at, control)?;
        let initial_end = self
            .file_size
            .map(|sz| end_inclusive.min(sz.saturating_sub(1)))
            .unwrap_or(end_inclusive);
        if initial_end < start {
            return Ok(Vec::new());
        }
        let max_len = (initial_end - start + 1).min(MAX_META_ELEMENT_BYTES) as usize;
        let target_end = start.saturating_add(max_len as u64 - 1);
        let mut out = Vec::new();
        let mut cursor = start;
        let mut chunk = [0u8; 16_384];

        while out.len() < max_len {
            let cur_req_end = self
                .file_size
                .map(|sz| target_end.min(sz.saturating_sub(1)))
                .unwrap_or(target_end);
            if cursor > cur_req_end {
                break;
            }
            let _ = remaining_ms(deadline_at, control)?;
            let response = self
                .agent(deadline_at, control)
                .get(&self.resolved_url)
                .header("User-Agent", &self.user_agent)
                .header("Range", &format!("bytes={cursor}-{cur_req_end}"))
                .call()
                .map_err(|e| map_ureq_err(e, deadline_at, control))?;
            let status = response.status().as_u16();
            if status == 206 {
                let cr = parse_required_content_range(response.headers())?;
                if cr.start != cursor {
                    return Err(format!(
                        "remote range response offset mismatch: expected {cursor}, got {}",
                        cr.start
                    ));
                }
                if let Some(total) = cr.total {
                    update_file_size(&mut self.file_size, total)?;
                }
                let declared_len = cr
                    .end
                    .checked_sub(cr.start)
                    .and_then(|d| d.checked_add(1))
                    .ok_or("invalid remote Content-Range length")?;
                let remaining_need = (max_len - out.len()) as u64;
                let expect_bytes = declared_len.min(remaining_need);
                let mut reader = response.into_body().into_reader();
                let mut got_part = 0u64;
                while got_part < expect_bytes {
                    let _ = remaining_ms(deadline_at, control)?;
                    let want = ((expect_bytes - got_part) as usize).min(chunk.len());
                    let n = reader
                        .read(&mut chunk[..want])
                        .map_err(|e| map_io_err(e, deadline_at, control))?;
                    if n == 0 {
                        return Err(
                            "remote range response truncated before Content-Range end".into()
                        );
                    }
                    out.extend_from_slice(&chunk[..n]);
                    got_part += n as u64;
                }
                if got_part == 0 {
                    return Err("remote range response made zero progress".into());
                }
                cursor = cursor.saturating_add(got_part);
                if self.file_size.is_some_and(|sz| cursor >= sz) {
                    break;
                }
            } else if status == 200 && cursor == 0 && start == 0 {
                let content_len = parse_content_length(response.headers());
                if let Some(cl) = content_len {
                    update_file_size(&mut self.file_size, cl)?;
                }
                let mut reader = response.into_body().into_reader();
                while out.len() < max_len {
                    let _ = remaining_ms(deadline_at, control)?;
                    let want = (max_len - out.len()).min(chunk.len());
                    let n = reader
                        .read(&mut chunk[..want])
                        .map_err(|e| map_io_err(e, deadline_at, control))?;
                    if n == 0 {
                        break;
                    }
                    out.extend_from_slice(&chunk[..n]);
                }
                if let Some(cl) = content_len {
                    let expected = cl.min(max_len as u64);
                    if (out.len() as u64) < expected {
                        return Err("remote response truncated before Content-Length".into());
                    }
                }
                break;
            } else if status == 416
                && (cursor > start
                    || verified_prefix_end
                        .is_some_and(|prefix_end| prefix_end > 0 && prefix_end == cursor))
                && parse_unsatisfied_total(response.headers()) == Some(cursor)
            {
                update_file_size(&mut self.file_size, cursor)?;
                break;
            } else {
                return Err(format!("remote range request returned HTTP {status}"));
            }
        }
        Ok(out)
    }

    pub(super) fn open_stream(
        &mut self,
        start: u64,
        deadline_at: Instant,
        control: &crate::WorkControl,
    ) -> Result<StreamCursor<BufReader<RangeStreamReader>>, String> {
        let _ = remaining_ms(deadline_at, control)?;
        let mut reader = RangeStreamReader {
            resolved_url: self.resolved_url.clone(),
            user_agent: self.user_agent.clone(),
            initial_start: start,
            next_offset: start,
            file_size: self.file_size,
            body: None,
            seg_remaining: None,
            is_full_200: false,
            eof: false,
            total_fetched: 0,
            deadline_at,
            control: control.clone(),
        };
        reader.open_next_segment().map_err(|e| e.to_string())?;
        if let Some(sz) = reader.file_size {
            self.file_size = Some(sz);
        }
        Ok(StreamCursor {
            inner: BufReader::with_capacity(64 * 1024, reader),
            file_pos: start,
            bytes_read: 0,
            deadline_at,
            control: control.clone(),
        })
    }
}

pub(super) struct RangeStreamReader {
    resolved_url: String,
    user_agent: String,
    initial_start: u64,
    next_offset: u64,
    file_size: Option<u64>,
    body: Option<Box<dyn Read + Send + 'static>>,
    seg_remaining: Option<u64>,
    is_full_200: bool,
    eof: bool,
    total_fetched: u64,
    deadline_at: Instant,
    control: crate::WorkControl,
}

impl RangeStreamReader {
    fn open_next_segment(&mut self) -> std::io::Result<()> {
        if self.control.is_cancelled() {
            return Err(std::io::Error::other("capture cancelled"));
        }
        if Instant::now() >= self.deadline_at {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "capture deadline exceeded",
            ));
        }
        if self.file_size.is_some_and(|sz| self.next_offset >= sz) {
            self.eof = true;
            return Ok(());
        }
        let agent = crate::cancellable_http::build_cancellable_agent(
            self.deadline_at,
            self.control.clone(),
            10,
        );
        let response = agent
            .get(&self.resolved_url)
            .header("User-Agent", &self.user_agent)
            .header("Range", &format!("bytes={}-", self.next_offset))
            .call()
            .map_err(|e| map_ureq_io_err(e, self.deadline_at, &self.control))?;
        let status = response.status().as_u16();
        if status == 206 {
            let cr =
                parse_required_content_range(response.headers()).map_err(std::io::Error::other)?;
            if cr.start != self.next_offset {
                return Err(std::io::Error::other(format!(
                    "remote range stream offset mismatch: expected {}, got {}",
                    self.next_offset, cr.start
                )));
            }
            if let Some(total) = cr.total {
                update_file_size(&mut self.file_size, total).map_err(std::io::Error::other)?;
            }
            let seg_len = cr
                .end
                .checked_sub(cr.start)
                .and_then(|d| d.checked_add(1))
                .ok_or_else(|| std::io::Error::other("invalid remote Content-Range length"))?;
            self.seg_remaining = Some(seg_len);
            self.is_full_200 = false;
            self.body = Some(Box::new(response.into_body().into_reader()));
            Ok(())
        } else if status == 200 && self.next_offset == 0 && self.initial_start == 0 {
            let content_len = parse_content_length(response.headers());
            if let Some(cl) = content_len {
                update_file_size(&mut self.file_size, cl).map_err(std::io::Error::other)?;
            }
            self.seg_remaining = content_len;
            self.is_full_200 = true;
            self.body = Some(Box::new(response.into_body().into_reader()));
            Ok(())
        } else if status == 416
            && self.next_offset > self.initial_start
            && parse_unsatisfied_total(response.headers()) == Some(self.next_offset)
        {
            update_file_size(&mut self.file_size, self.next_offset)
                .map_err(std::io::Error::other)?;
            self.eof = true;
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "remote cluster range returned HTTP {status}"
            )))
        }
    }
}

impl Read for RangeStreamReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.eof {
                return Ok(0);
            }
            if self.control.is_cancelled() {
                return Err(std::io::Error::other("capture cancelled"));
            }
            if Instant::now() >= self.deadline_at {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "capture deadline exceeded",
                ));
            }
            if self.total_fetched >= MAX_REMOTE_SCAN_BYTES {
                return Err(std::io::Error::other("remote cluster scan exceeded limit"));
            }
            if self.body.is_none() {
                self.open_next_segment()?;
                if self.eof {
                    return Ok(0);
                }
            }
            let max_scan_left = (MAX_REMOTE_SCAN_BYTES - self.total_fetched) as usize;
            let want = buf.len().min(max_scan_left);
            let body = self
                .body
                .as_mut()
                .ok_or_else(|| std::io::Error::other("missing remote range body"))?;
            let n = match body.read(&mut buf[..want]) {
                Ok(n) => n,
                Err(err) => {
                    if self.control.is_cancelled() {
                        return Err(std::io::Error::other("capture cancelled"));
                    }
                    if Instant::now() >= self.deadline_at
                        || err.kind() == std::io::ErrorKind::TimedOut
                    {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "capture deadline exceeded",
                        ));
                    }
                    return Err(err);
                }
            };
            if n > 0 {
                if let Some(rem) = self.seg_remaining.as_mut() {
                    if (n as u64) > *rem {
                        return Err(std::io::Error::other(
                            "remote range stream exceeded declared Content-Range",
                        ));
                    }
                    *rem -= n as u64;
                }
                self.next_offset = self.next_offset.saturating_add(n as u64);
                self.total_fetched = self.total_fetched.saturating_add(n as u64);
                if self.seg_remaining == Some(0) {
                    self.body = None;
                    if self.is_full_200 || self.file_size.is_some_and(|sz| self.next_offset >= sz) {
                        self.eof = true;
                    }
                }
                return Ok(n);
            }
            self.body = None;
            if self.seg_remaining.is_some_and(|rem| rem > 0) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "remote range stream truncated before Content-Range end",
                ));
            }
            if self.is_full_200
                || self.seg_remaining.is_none()
                || self.file_size.is_some_and(|sz| self.next_offset >= sz)
            {
                self.eof = true;
                return Ok(0);
            }
        }
    }
}

pub(super) struct StreamCursor<R: Read> {
    inner: R,
    pub(super) file_pos: u64,
    bytes_read: u64,
    deadline_at: Instant,
    control: crate::WorkControl,
}

impl<R: Read> StreamCursor<R> {
    pub(super) fn skip_exact(&mut self, mut count: u64) -> Result<(), String> {
        let mut scratch = [0u8; 32_768];
        while count > 0 {
            let want = (count as usize).min(scratch.len());
            let n = self.read(&mut scratch[..want]).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("unexpected EOF while skipping remote Matroska element".into());
            }
            count -= n as u64;
        }
        Ok(())
    }

    pub(super) fn read_exact_vec(&mut self, len: usize) -> Result<Vec<u8>, String> {
        let mut buf = vec![0u8; len];
        let mut done = 0usize;
        while done < len {
            let n = self.read(&mut buf[done..]).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("unexpected EOF while reading remote Matroska block".into());
            }
            done += n;
        }
        Ok(buf)
    }
}

impl<R: Read> Read for StreamCursor<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.control.is_cancelled() {
            return Err(std::io::Error::other("capture cancelled"));
        }
        if Instant::now() >= self.deadline_at {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "capture deadline exceeded",
            ));
        }
        if self.bytes_read >= MAX_REMOTE_SCAN_BYTES {
            return Err(std::io::Error::other("remote cluster scan exceeded limit"));
        }
        let max_left = (MAX_REMOTE_SCAN_BYTES - self.bytes_read) as usize;
        let want = buf.len().min(max_left);
        let n = match self.inner.read(&mut buf[..want]) {
            Ok(n) => n,
            Err(err) => {
                if self.control.is_cancelled() {
                    return Err(std::io::Error::other("capture cancelled"));
                }
                if Instant::now() >= self.deadline_at || err.kind() == std::io::ErrorKind::TimedOut
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "capture deadline exceeded",
                    ));
                }
                return Err(err);
            }
        };
        self.file_pos = self.file_pos.saturating_add(n as u64);
        self.bytes_read = self.bytes_read.saturating_add(n as u64);
        Ok(n)
    }
}

fn update_file_size(slot: &mut Option<u64>, total: u64) -> Result<(), String> {
    if let Some(prev) = *slot
        && prev != total
    {
        return Err(format!(
            "remote file size changed mid-read: {prev} -> {total}"
        ));
    }
    *slot = Some(total);
    Ok(())
}

fn parse_required_content_range(headers: &ureq::http::HeaderMap) -> Result<ContentRange, String> {
    let raw = headers
        .get("content-range")
        .and_then(|v| v.to_str().ok())
        .ok_or("remote 206 response missing Content-Range header")?;
    parse_content_range(raw).ok_or_else(|| format!("malformed remote Content-Range: {raw}"))
}

fn parse_content_range(header: &str) -> Option<ContentRange> {
    let trimmed = header.trim();
    let (unit, rest) = trimmed.split_once(char::is_whitespace)?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range_part, total_part) = rest.trim().split_once('/')?;
    let (start_s, end_s) = range_part.trim().split_once('-')?;
    let start = start_s.trim().parse::<u64>().ok()?;
    let end = end_s.trim().parse::<u64>().ok()?;
    if start > end {
        return None;
    }
    let total = match total_part.trim() {
        "*" => None,
        s => {
            let t = s.parse::<u64>().ok()?;
            if end >= t {
                return None;
            }
            Some(t)
        }
    };
    Some(ContentRange { start, end, total })
}

fn parse_unsatisfied_total(headers: &ureq::http::HeaderMap) -> Option<u64> {
    let raw = headers.get("content-range")?.to_str().ok()?.trim();
    let (unit, rest) = raw.split_once(char::is_whitespace)?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range_part, total_part) = rest.trim().split_once('/')?;
    if range_part.trim() != "*" {
        return None;
    }
    total_part.trim().parse::<u64>().ok()
}

fn parse_content_length(headers: &ureq::http::HeaderMap) -> Option<u64> {
    headers
        .get("content-length")?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
}

fn map_ureq_err(err: ureq::Error, deadline_at: Instant, control: &crate::WorkControl) -> String {
    if control.is_cancelled() {
        "capture cancelled".into()
    } else if Instant::now() >= deadline_at || matches!(err, ureq::Error::Timeout(_)) {
        "capture deadline exceeded".into()
    } else {
        format!("remote range read failed: {err}")
    }
}

fn map_ureq_io_err(
    err: ureq::Error,
    deadline_at: Instant,
    control: &crate::WorkControl,
) -> std::io::Error {
    if control.is_cancelled() {
        std::io::Error::other("capture cancelled")
    } else if Instant::now() >= deadline_at || matches!(err, ureq::Error::Timeout(_)) {
        std::io::Error::new(std::io::ErrorKind::TimedOut, "capture deadline exceeded")
    } else {
        std::io::Error::other(format!("remote range read failed: {err}"))
    }
}

fn map_io_err(err: std::io::Error, deadline_at: Instant, control: &crate::WorkControl) -> String {
    if control.is_cancelled() {
        "capture cancelled".into()
    } else if Instant::now() >= deadline_at || err.kind() == std::io::ErrorKind::TimedOut {
        "capture deadline exceeded".into()
    } else {
        format!("remote range stream failed: {err}")
    }
}
