//! The single source-content token encoder.
//!
//! Every consumer (Store CAS, Probe, fingerprints, subtitles, Playback) compares
//! against [`current_source_version`]. The token describes *content identity*,
//! never the path: the path is a locator, so rename / re-parent keep the token.
//!
//! * `.strm`: `strm:<sha256>` — for HTTP(S) URLs (≤ 64 KiB), hashes the
//!   origin-stripped target (`path[?query][#fragment]`) so changing only
//!   scheme/host/port/whitespace does not invalidate derived media facts; falls
//!   back to streaming exact raw bytes for non-HTTP or oversized files.
//! * other files: `file:<size>:<mtime_ns>:<dev>:<ino>` — a same-filesystem
//!   rename keeps every field; a cross-filesystem move is a copy with a new
//!   inode and is conservatively a new source (no byte-identity proof).
//! * unreadable: `missing`.
//!
//! Built from one `stat` (plus one read for `.strm`); no hashing for regular files.
use std::fs;
use std::io::{Read, Seek};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use marker::target::{MAX_STRM_PARSE_BYTES, parse_strm_url};
use sha2::{Digest, Sha256};

use crate::LibraryError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceObservation {
    pub source_version: String,
    pub size_bytes: Option<u64>,
    pub modified_ns: Option<i64>,
    pub created_ns: Option<i64>,
    pub content_digest: Option<String>,
}

/// Token for an unreadable source; never equals a real observation.
pub const MISSING_SOURCE_VERSION: &str = "missing";

fn is_strm(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("strm"))
}

/// Normalize an HTTP(S) `.strm` URL to its origin-independent target
/// (`path[?query][#fragment]`), ignoring scheme, userinfo, host, port, and
/// surrounding whitespace/BOM.
pub fn normalize_strm_target(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim().trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let mut normalized = String::from(parsed.path());
    if let Some(query) = parsed.query() {
        normalized.push('?');
        normalized.push_str(query);
    }
    if let Some(fragment) = parsed.fragment() {
        normalized.push('#');
        normalized.push_str(fragment);
    }
    Some(normalized)
}

/// Compare two `.strm` URLs by their normalized target identity (ignoring origin
/// differences such as scheme/host/port). Non-HTTP strings compare trimmed text.
pub fn strm_urls_equivalent(a: &str, b: &str) -> bool {
    match (normalize_strm_target(a), normalize_strm_target(b)) {
        (Some(left), Some(right)) => left == right,
        (None, None) => a.trim() == b.trim(),
        _ => false,
    }
}

fn modified_ns(metadata: &fs::Metadata) -> i64 {
    metadata.mtime_nsec() + metadata.mtime() * 1_000_000_000
}

fn hash_strm_reader(mut reader: impl Read) -> Result<(String, Option<String>), LibraryError> {
    let mut prefix = Vec::new();
    reader
        .by_ref()
        .take((MAX_STRM_PARSE_BYTES + 1) as u64)
        .read_to_end(&mut prefix)?;
    let normalized_target = parse_strm_url(&prefix).and_then(|url| normalize_strm_target(&url));
    let digest = if let Some(target) = normalized_target {
        // `url::Url::path()` for `http`/`https` always begins with `/`, so it is
        // disjoint from the `raw\0`-prefixed fallback domain below while keeping
        // existing HTTP STRM digests stable.
        format!("{:x}", Sha256::digest(target.as_bytes()))
    } else {
        let mut hasher = Sha256::new();
        hasher.update(b"raw\0");
        hasher.update(&prefix);
        if prefix.len() > MAX_STRM_PARSE_BYTES {
            std::io::copy(&mut reader, &mut hasher)?;
        }
        format!("{:x}", hasher.finalize())
    };
    Ok((format!("strm:{digest}"), Some(digest)))
}

/// Observe an open `.strm` handle strictly requiring a playable HTTP(S) target URL.
///
/// Returns `Ok(None)` if the file is unreadable or does not contain a valid,
/// normalizable HTTP(S) URL (never falling back to the `raw\0` content hash).
pub fn observe_playable_strm_open_source(
    path: &Path,
    mut file: &fs::File,
    metadata: &fs::Metadata,
) -> Result<Option<SourceObservation>, LibraryError> {
    if !is_strm(path) {
        return Ok(None);
    }
    let mut prefix = Vec::new();
    file.by_ref()
        .take((MAX_STRM_PARSE_BYTES + 1) as u64)
        .read_to_end(&mut prefix)?;
    let Some(target) = parse_strm_url(&prefix).and_then(|url| normalize_strm_target(&url)) else {
        return Ok(None);
    };
    let digest = format!("{:x}", Sha256::digest(target.as_bytes()));
    Ok(Some(SourceObservation {
        source_version: format!("strm:{digest}"),
        content_digest: Some(digest),
        size_bytes: Some(metadata.len()),
        created_ns: metadata.created().ok().and_then(|time| {
            time.duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|dur| dur.as_nanos() as i64)
        }),
        modified_ns: Some(modified_ns(metadata)),
    }))
}

/// Compute the canonical content digest for a `.strm` file (matching
/// [`observe_source`]'s `content_digest`). Returns `None` for non-`.strm` paths
/// or unreadable files.
pub fn strm_content_digest(path: &Path) -> Option<String> {
    if !is_strm(path) {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    hash_strm_reader(file).ok().and_then(|(_, digest)| digest)
}

fn encode_regular(metadata: &fs::Metadata) -> (String, Option<String>) {
    (
        format!(
            "file:{}:{}:{}:{}",
            metadata.len(),
            modified_ns(metadata),
            metadata.dev(),
            metadata.ino()
        ),
        None,
    )
}

fn encode(path: &Path, metadata: &fs::Metadata) -> Result<(String, Option<String>), LibraryError> {
    if is_strm(path) {
        let file = fs::File::open(path)?;
        return hash_strm_reader(file);
    }
    Ok(encode_regular(metadata))
}

/// The production content token for `path` (see module docs).
pub fn current_source_version(path: &Path) -> String {
    fs::metadata(path)
        .ok()
        .and_then(|metadata| encode(path, &metadata).ok())
        .map(|(version, _)| version)
        .unwrap_or_else(|| MISSING_SOURCE_VERSION.to_owned())
}

pub fn observe_source(path: &Path) -> Result<SourceObservation, LibraryError> {
    let metadata = fs::metadata(path)?;
    let (source_version, content_digest) = encode(path, &metadata)?;
    Ok(build_observation(&metadata, source_version, content_digest))
}

/// Observe a source from an already-opened file and its `fstat` metadata so
/// identity verification and content token generation bind to the same file.
pub fn observe_open_source(
    path: &Path,
    mut file: &fs::File,
    metadata: &fs::Metadata,
) -> Result<SourceObservation, LibraryError> {
    let (source_version, content_digest) = if is_strm(path) {
        file.rewind()?;
        hash_strm_reader(file)?
    } else {
        encode_regular(metadata)
    };
    Ok(build_observation(metadata, source_version, content_digest))
}

fn build_observation(
    metadata: &fs::Metadata,
    source_version: String,
    content_digest: Option<String>,
) -> SourceObservation {
    SourceObservation {
        source_version,
        size_bytes: Some(metadata.len()),
        modified_ns: Some(modified_ns(metadata)),
        created_ns: metadata
            .created()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|duration| i64::try_from(duration.as_nanos()).ok()),
        content_digest,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strm_hash_separates_http_target_domain_from_raw_path() {
        let http_hash =
            hash_strm_reader(std::io::Cursor::new(b"https://nas.example/media/movie.mkv")).unwrap();
        let raw_hash = hash_strm_reader(std::io::Cursor::new(b"/media/movie.mkv")).unwrap();
        assert_ne!(
            http_hash, raw_hash,
            "HTTP STRM target and raw non-HTTP path must not collide"
        );
    }
}
