use std::path::{Path, PathBuf};

/// A save-path prefix mapping: any completed file whose path starts with
/// `from` is re-rooted under `to`. This bridges container downloaders whose
/// reported save path (`/downloads/...`) is not visible on the host running
/// the transfer worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathMap {
    pub from: String,
    pub to: PathBuf,
}

impl PathMap {
    pub fn new(from: impl Into<String>, to: impl Into<PathBuf>) -> Self {
        Self {
            from: from.into(),
            to: to.into(),
        }
    }

    pub fn remap(&self, path: &Path) -> Option<PathBuf> {
        let rest = path.strip_prefix(Path::new(&self.from)).ok()?;
        Some(self.to.join(rest))
    }

    /// Convert a host-visible path back to the downloader's path namespace.
    pub fn remap_to_downloader(&self, path: &Path) -> Option<String> {
        let rest = path.strip_prefix(&self.to).ok()?;
        let mut remote = PathBuf::from(&self.from);
        remote.push(rest);
        Some(remote.to_string_lossy().into_owned())
    }
}

/// A concrete host mount for a daemon's absolute path. Do not guess a map
/// from its destination or treat an unmapped remote spelling as a local path.
fn matched_absolute_disk_path<'a>(path: &Path, maps: &'a [PathMap]) -> Option<(&'a Path, PathBuf)> {
    use std::path::Component::ParentDir;

    let clean_absolute =
        |p: &Path| p.is_absolute() && !p.components().any(|part| part == ParentDir);
    if !clean_absolute(path) {
        return None;
    }
    let (mount, target) = maps
        .iter()
        .find_map(|map| map.remap(path).map(|target| (map.to.as_path(), target)))?;
    (clean_absolute(mount) && clean_absolute(&target)).then_some((mount, target))
}

pub(crate) fn mapped_disk_path(path: &Path, maps: &[PathMap]) -> Option<PathBuf> {
    matched_absolute_disk_path(path, maps).map(|(_, target)| target)
}

pub(crate) fn verified_mapped_disk_path(path: &Path, maps: &[PathMap]) -> Option<PathBuf> {
    let (mount, target) = matched_absolute_disk_path(path, maps)?;
    let mount = mount.canonicalize().ok()?;
    let target = target.canonicalize().ok()?;
    (mount.parent().is_some() && target.is_dir() && target.starts_with(mount)).then_some(target)
}

/// Apply the first matching mapping; return the path unchanged when none match.
pub fn apply_maps(path: &Path, maps: &[PathMap]) -> PathBuf {
    maps.iter()
        .find_map(|map| map.remap(path))
        .unwrap_or_else(|| path.to_path_buf())
}

/// Parse `from=to,from2=to2` path-mapping pairs from an environment value.
pub fn parse_path_maps(raw: &str) -> Vec<PathMap> {
    raw.split(',')
        .filter_map(|pair| {
            let (from, to) = pair.split_once('=')?;
            let from = from.trim();
            let to = to.trim();
            if from.is_empty() || to.is_empty() {
                return None;
            }
            Some(PathMap::new(from, to))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remap_reroots_matching_prefix() {
        let map = PathMap::new("/downloads", "/host/qb");
        let mapped = map.remap(Path::new("/downloads/Show/S01E01.mkv")).unwrap();
        assert_eq!(mapped, PathBuf::from("/host/qb/Show/S01E01.mkv"));
    }

    #[test]
    fn remap_keeps_unmatched_paths() {
        let map = PathMap::new("/downloads", "/host/qb");
        assert!(map.remap(Path::new("/elsewhere/Show.mkv")).is_none());
    }

    #[test]
    fn apply_maps_uses_first_match() {
        let maps = vec![
            PathMap::new("/downloads", "/host/qb"),
            PathMap::new("/downloads", "/ignored"),
        ];
        let out = apply_maps(Path::new("/downloads/a/b.mkv"), &maps);
        assert_eq!(out, PathBuf::from("/host/qb/a/b.mkv"));
    }

    #[test]
    fn apply_maps_passthrough_without_match() {
        let maps = vec![PathMap::new("/downloads", "/host/qb")];
        let out = apply_maps(Path::new("/local/file.mkv"), &maps);
        assert_eq!(out, PathBuf::from("/local/file.mkv"));
    }

    #[test]
    fn remap_to_downloader_translates_host_path_and_rejects_prefix_siblings() {
        let map = PathMap::new("/downloads", "/host/qb");
        assert_eq!(
            map.remap_to_downloader(Path::new("/host/qb/Movies/Dune")),
            Some("/downloads/Movies/Dune".into())
        );
        assert_eq!(
            map.remap_to_downloader(Path::new("/host/qb2/Movies/Dune")),
            None
        );
    }
}
