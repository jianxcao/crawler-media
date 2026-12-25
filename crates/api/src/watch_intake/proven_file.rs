//! Only a recorded destination may use this cross-filesystem recovery proof.
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;

pub(super) fn observe_pending_destination(
    source: &library::WatchIntakeCandidate,
    destination: &Path,
    control: &library::WorkControl,
) -> Result<String, String> {
    control.check().map_err(|error| error.to_string())?;
    let fail = || {
        format!(
            "Watch intake 无法验证上次放置的目标: {}",
            destination.display()
        )
    };
    if !source.source_is_current()
        || !destination
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file())
    {
        return Err(fail());
    }
    let dest = fs::File::open(destination).map_err(|e| e.to_string())?;
    let dest_meta = dest.metadata().map_err(|e| e.to_string())?;
    let placement =
        library::observe_open_source(destination, &dest, &dest_meta).map_err(|e| e.to_string())?;
    let (_, version) = source.source_identity();
    if source.is_hardlinked_at(destination) {
        if placement.source_version != version {
            return Err(fail());
        }
    } else {
        // A rejected, incomplete or unrelated copy must not become a receipt.
        // This rare retry compares all bytes, not just size or timestamps.
        let input = fs::File::open(&source.source_path).map_err(|e| e.to_string())?;
        let input_meta = input.metadata().map_err(|e| e.to_string())?;
        let observed = library::observe_open_source(&source.source_path, &input, &input_meta)
            .map_err(|e| e.to_string())?;
        if observed.source_version != version
            || input_meta.len() != dest_meta.len()
            || !same_bytes(input, dest, control)?
        {
            return Err(fail());
        }
    }
    let current = destination
        .symlink_metadata()
        .is_ok_and(|meta| meta.is_file())
        && library::current_source_version(destination) == placement.source_version;
    if !source.source_is_current() || !current {
        return Err(fail());
    }
    Ok(placement.source_version)
}

fn same_bytes(
    mut left: fs::File,
    mut right: fs::File,
    control: &library::WorkControl,
) -> Result<bool, String> {
    use std::io::Seek;
    // STRM observations read through the same descriptors.
    left.rewind()
        .and_then(|_| right.rewind())
        .map_err(|e| e.to_string())?;
    let mut left = BufReader::new(left);
    let mut right = BufReader::new(right);
    loop {
        control.check().map_err(|error| error.to_string())?;
        let a = left.fill_buf().map_err(|e| e.to_string())?;
        let b = right.fill_buf().map_err(|e| e.to_string())?;
        if a.is_empty() || b.is_empty() {
            return Ok(a.is_empty() && b.is_empty());
        }
        let n = a.len().min(b.len());
        if a[..n] != b[..n] {
            return Ok(false);
        }
        left.consume(n);
        right.consume(n);
    }
}
