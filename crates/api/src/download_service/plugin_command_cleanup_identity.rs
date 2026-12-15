#[cfg(unix)]
pub(super) fn extract_disk_identity(meta: &std::fs::Metadata) -> (Option<u64>, Option<u64>, i64) {
    use std::os::unix::fs::MetadataExt;
    let mtime_ns = meta
        .mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.mtime_nsec());
    (Some(meta.dev()), Some(meta.ino()), mtime_ns)
}

#[cfg(not(unix))]
pub(super) fn extract_disk_identity(meta: &std::fs::Metadata) -> (Option<u64>, Option<u64>, i64) {
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_nanos()).ok())
        .unwrap_or(0);
    (None, None, mtime_ns)
}

pub(super) fn classify_file_kind(meta: &std::fs::Metadata) -> Result<&'static str, &'static str> {
    if meta.is_dir() {
        return Err("directory-entry-refused");
    }
    let ft = meta.file_type();
    if ft.is_symlink() {
        Ok("symlink")
    } else if ft.is_file() {
        Ok("regular_file")
    } else {
        Err("unsupported-file-kind")
    }
}
