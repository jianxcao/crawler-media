use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use tar::Archive;

use super::config::{
    effective_obscura_sha256, effective_obscura_version, fetch_release_sha256,
    parse_sha256sums_entry, resolve_target_asset,
};
use crate::obscura_manager::InstallPolicy;

pub const OBSCURA_VERSION: &str = "v0.2.8";
pub const MAX_ARCHIVE_BYTES: u64 = 200 * 1024 * 1024;
pub const OBSCURA_ASSETS: &[(&str, &str, &str, &str, u64)] = &[
    (
        "linux",
        "x86_64",
        "obscura-x86_64-linux.tar.gz",
        "f651a7f478affbc386d2b1a64b8583893b7d81760fb00de7b1ce75a7f8c244ec",
        72_326_697,
    ),
    (
        "linux",
        "aarch64",
        "obscura-aarch64-linux.tar.gz",
        "8992da970524571f6d41973b66f0f868098db78078e9268118e2d903608a905f",
        70_227_002,
    ),
    (
        "macos",
        "x86_64",
        "obscura-x86_64-macos.tar.gz",
        "f17d82c2f1389126e327f9eaf4b7952499fd28cf0e3000814eee025462323dbe",
        70_121_418,
    ),
    (
        "macos",
        "aarch64",
        "obscura-aarch64-macos.tar.gz",
        "399c1359e164a15818af3fc7b4d6831b2ad1ee9b43151e60f30881db96b03736",
        67_900_088,
    ),
];
pub const EXPECTED_ENTRIES: &[&str] = &["obscura", "obscura-worker"];

#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    #[error("binary is not preinstalled")]
    NotInstalled,
    #[error("hash mismatch: expected {expected}, actual {actual}")]
    HashMismatch { expected: String, actual: String },
    #[error("unsupported platform: os={os}, arch={arch}")]
    Unsupported { os: String, arch: String },
    #[error("download failed: {0}")]
    Download(String),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid archive: {0}")]
    InvalidArchive(String),
}

pub struct ReleaseInstaller {
    base_url: Option<String>,
    version_override: Option<String>,
    custom_assets: Option<&'static [(&'static str, &'static str, &'static str, &'static str, u64)]>,
    max_archive_bytes: u64,
}

impl Default for ReleaseInstaller {
    fn default() -> Self {
        Self::new()
    }
}

impl ReleaseInstaller {
    pub fn new() -> Self {
        Self {
            base_url: None,
            version_override: None,
            custom_assets: None,
            max_archive_bytes: MAX_ARCHIVE_BYTES,
        }
    }

    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = Some(url.into());
        self
    }

    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version_override = Some(version.into());
        self
    }

    pub fn with_assets(
        mut self,
        assets: &'static [(&'static str, &'static str, &'static str, &'static str, u64)],
    ) -> Self {
        self.custom_assets = Some(assets);
        self
    }

    pub fn with_max_bytes(mut self, bytes: u64) -> Self {
        self.max_archive_bytes = bytes;
        self
    }

    fn effective_base_url(&self, version: &str) -> String {
        self.base_url.clone().unwrap_or_else(|| {
            format!("https://github.com/h4ckf0r0day/obscura/releases/download/{version}")
        })
    }
}

impl crate::obscura_manager::ObscuraInstaller for ReleaseInstaller {
    fn ensure_installed(
        &self,
        bin_dir: &Path,
        policy: InstallPolicy,
    ) -> Result<PathBuf, InstallError> {
        let paths = InstallPaths::new(bin_dir);
        let os = std::env::consts::OS;
        let arch = std::env::consts::ARCH;
        let version = self
            .version_override
            .clone()
            .unwrap_or_else(effective_obscura_version);
        let env_sha = effective_obscura_sha256()?;
        let spec =
            resolve_target_asset(os, arch, &version, env_sha.as_deref(), self.custom_assets)?;
        let asset_name = spec.asset_name.as_str();
        let base_url = self.effective_base_url(&version);
        let expected_hash =
            resolve_expected_hash(spec.expected_hash, policy, &paths.manifest, asset_name);

        // 1. Fast path for already-installed verified binaries.
        if check_existing_install(&paths, policy, expected_hash.as_deref(), env_sha.is_some()) {
            return Ok(paths.binary);
        }

        fs::create_dir_all(bin_dir)?;

        // 2. Obtain archive and expected SHA-256 depending on policy.
        let (archive_source_path, resolved_hash) = match policy {
            InstallPolicy::PreinstalledOnly => {
                match resolve_preinstalled(
                    &paths,
                    &version,
                    asset_name,
                    expected_hash,
                    env_sha.is_some(),
                )? {
                    PreinstalledOutcome::Ready => return Ok(paths.binary),
                    PreinstalledOutcome::Archive(path, hash) => (path, hash),
                }
            }
            InstallPolicy::Download => {
                match self.resolve_download(
                    bin_dir,
                    &paths,
                    &version,
                    &base_url,
                    asset_name,
                    expected_hash,
                    spec.expected_size,
                    env_sha.is_some(),
                )? {
                    DownloadOutcome::Ready => return Ok(paths.binary),
                    DownloadOutcome::Archive(path, hash) => (path, hash),
                }
            }
        };

        let _archive_reader = verify_archive(
            &archive_source_path,
            &paths.preinstalled_archive,
            &resolved_hash,
        )?;
        let (temp_unpack_dir, _archive) =
            unpack_archive(bin_dir, &archive_source_path, &paths.preinstalled_archive)?;
        publish_staged_archive(
            bin_dir,
            &temp_unpack_dir,
            &archive_source_path,
            &paths.preinstalled_archive,
        )?;

        let marker = format!(
            "archive={}\nversion={}\nobscura={}\nobscura-worker={}\n",
            resolved_hash,
            version,
            sha256_file(&paths.binary)?,
            sha256_file(&paths.worker)?,
        );
        fs::write(&paths.hash, marker)?;
        tracing::info!(path = %paths.binary.display(), "Obscura daemon verified and installed");
        Ok(paths.binary)
    }
}

struct InstallPaths {
    bin_dir: PathBuf,
    binary: PathBuf,
    worker: PathBuf,
    hash: PathBuf,
    preinstalled_archive: PathBuf,
    manifest: PathBuf,
}

impl InstallPaths {
    fn new(bin_dir: &Path) -> Self {
        Self {
            bin_dir: bin_dir.to_path_buf(),
            binary: bin_dir.join(if cfg!(windows) {
                "obscura.exe"
            } else {
                "obscura"
            }),
            worker: bin_dir.join(if cfg!(windows) {
                "obscura-worker.exe"
            } else {
                "obscura-worker"
            }),
            hash: bin_dir.join(".obscura.sha256"),
            preinstalled_archive: bin_dir.join("obscura.tar.gz"),
            manifest: bin_dir.join(PREINSTALLED_MANIFEST),
        }
    }

    fn has_installed_files(&self) -> bool {
        self.binary.is_file() && self.worker.is_file() && self.hash.is_file()
    }
}

enum PreinstalledOutcome {
    Ready,
    Archive(PathBuf, String),
}

enum DownloadOutcome {
    Ready,
    Archive(PathBuf, String),
}

fn resolve_expected_hash(
    spec_hash: Option<String>,
    policy: InstallPolicy,
    manifest: &Path,
    asset_name: &str,
) -> Option<String> {
    match spec_hash {
        Some(h) => Some(h),
        None if policy == InstallPolicy::PreinstalledOnly => manifest
            .is_file()
            .then(|| fs::read_to_string(manifest).ok())
            .flatten()
            .and_then(|text| {
                parse_sha256sums_entry(&text, asset_name)
                    .or_else(|| parse_sha256sums_entry(&text, "obscura.tar.gz"))
            }),
        None => None,
    }
}

fn check_existing_install(
    paths: &InstallPaths,
    policy: InstallPolicy,
    expected_hash: Option<&str>,
    has_env_sha: bool,
) -> bool {
    if !paths.has_installed_files() {
        return false;
    }
    if let Some(h) = expected_hash
        && installed_marker_matches(&paths.hash, h, &paths.binary, &paths.worker)
    {
        return true;
    }
    if policy == InstallPolicy::PreinstalledOnly
        && !paths.preinstalled_archive.is_file()
        && !has_env_sha
        && paths.manifest.is_file()
        && installed_manifest_marker_matches(
            &paths.hash,
            &paths.manifest,
            &paths.binary,
            &paths.worker,
        )
    {
        return true;
    }
    if expected_hash.is_some() || policy == InstallPolicy::PreinstalledOnly {
        tracing::warn!(path = %paths.bin_dir.display(), "Obscura install marker or binary hash mismatch; reinstalling");
    }
    false
}

fn resolve_preinstalled(
    paths: &InstallPaths,
    version: &str,
    asset_name: &str,
    expected_hash: Option<String>,
    has_env_sha: bool,
) -> Result<PreinstalledOutcome, InstallError> {
    if !paths.preinstalled_archive.is_file() {
        if !has_env_sha
            && paths.binary.is_file()
            && paths.worker.is_file()
            && paths.manifest.is_file()
        {
            verify_manifest(&paths.manifest, &paths.binary, &paths.worker)?;
            let marker = format!(
                "archive={MANIFEST_MARKER}\nmanifest={}\nobscura={}\nobscura-worker={}\n",
                sha256_file(&paths.manifest)?,
                sha256_file(&paths.binary)?,
                sha256_file(&paths.worker)?,
            );
            fs::write(&paths.hash, marker)?;
            tracing::info!(path = %paths.binary.display(), "Preinstalled Obscura binaries verified against manifest");
            return Ok(PreinstalledOutcome::Ready);
        }
        return Err(InstallError::NotInstalled);
    }
    let hash = expected_hash.ok_or_else(|| {
        InstallError::InvalidArchive(format!(
            "custom Obscura version {version} requires CRAWLER_MEDIA_OBSCURA_SHA256 or {PREINSTALLED_MANIFEST} entry for {asset_name}"
        ))
    })?;
    Ok(PreinstalledOutcome::Archive(
        paths.preinstalled_archive.clone(),
        hash,
    ))
}

impl ReleaseInstaller {
    #[allow(clippy::too_many_arguments)]
    fn resolve_download(
        &self,
        bin_dir: &Path,
        paths: &InstallPaths,
        version: &str,
        base_url: &str,
        asset_name: &str,
        expected_hash: Option<String>,
        expected_size: Option<u64>,
        has_env_sha: bool,
    ) -> Result<DownloadOutcome, InstallError> {
        let hash = match expected_hash {
            Some(h) => h,
            None => match fetch_release_sha256(base_url, asset_name) {
                Ok(h) => {
                    if paths.has_installed_files()
                        && installed_marker_matches(&paths.hash, &h, &paths.binary, &paths.worker)
                    {
                        return Ok(DownloadOutcome::Ready);
                    }
                    h
                }
                Err(err @ (InstallError::Download(_) | InstallError::Io(_)))
                    if !has_env_sha
                        && paths.has_installed_files()
                        && installed_version_marker_matches(
                            &paths.hash,
                            version,
                            &paths.binary,
                            &paths.worker,
                        ) =>
                {
                    tracing::warn!(
                        %version,
                        error = %err,
                        path = %paths.binary.display(),
                        "Failed to fetch Obscura SHA256SUMS; using previously verified on-disk binary for version"
                    );
                    return Ok(DownloadOutcome::Ready);
                }
                Err(err) => return Err(err),
            },
        };
        let part = self.download_archive(bin_dir, base_url, asset_name, &hash, expected_size)?;
        Ok(DownloadOutcome::Archive(part, hash))
    }
}

/// Manifest for preinstalled binaries (`sha256sum` format: `<hex>  <name>`).
pub const PREINSTALLED_MANIFEST: &str = "obscura.sha256sums";
const MANIFEST_MARKER: &str = "preinstalled-manifest";

fn verify_manifest(manifest: &Path, bin: &Path, worker: &Path) -> Result<(), InstallError> {
    let text = fs::read_to_string(manifest)?;
    for (name, path) in [("obscura", bin), ("obscura-worker", worker)] {
        let expected = text
            .lines()
            .filter_map(|l| {
                let mut it = l.split_whitespace();
                Some((it.next()?, it.next()?.trim_start_matches('*')))
            })
            .find(|(_, n)| *n == name)
            .map(|(h, _)| h.to_ascii_lowercase())
            .ok_or_else(|| {
                InstallError::InvalidArchive(format!(
                    "{PREINSTALLED_MANIFEST} has no entry for {name}"
                ))
            })?;
        let actual = sha256_file(path)?;
        if actual != expected {
            return Err(InstallError::HashMismatch { expected, actual });
        }
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String, std::io::Error> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn marker_field(text: &str, key: &str) -> Option<String> {
    text.lines()
        .find_map(|l| l.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
        .map(|v| v.trim().to_string())
}

fn marker_binaries_match(text: &str, bin: &Path, worker: &Path) -> bool {
    let (Some(b), Some(w)) = (
        marker_field(text, "obscura").map(|v| v.to_ascii_lowercase()),
        marker_field(text, "obscura-worker").map(|v| v.to_ascii_lowercase()),
    ) else {
        return false;
    };
    sha256_file(bin).is_ok_and(|h| h == b) && sha256_file(worker).is_ok_and(|h| h == w)
}

/// Marker format: `archive=<sha>\nversion=<tag>\nobscura=<sha>\nobscura-worker=<sha>\n`.
fn installed_marker_matches(
    marker: &Path,
    expected_archive: &str,
    bin: &Path,
    worker: &Path,
) -> bool {
    let Ok(text) = fs::read_to_string(marker) else {
        return false;
    };
    let Some(archive) = marker_field(&text, "archive") else {
        return false;
    };
    archive.eq_ignore_ascii_case(expected_archive) && marker_binaries_match(&text, bin, worker)
}

fn installed_manifest_marker_matches(
    marker: &Path,
    manifest: &Path,
    bin: &Path,
    worker: &Path,
) -> bool {
    let Ok(text) = fs::read_to_string(marker) else {
        return false;
    };
    let (Some(archive), Some(recorded_manifest)) = (
        marker_field(&text, "archive"),
        marker_field(&text, "manifest").map(|v| v.to_ascii_lowercase()),
    ) else {
        return false;
    };
    archive.eq_ignore_ascii_case(MANIFEST_MARKER)
        && sha256_file(manifest).is_ok_and(|h| h == recorded_manifest)
        && marker_binaries_match(&text, bin, worker)
}

fn installed_version_marker_matches(
    marker: &Path,
    expected_version: &str,
    bin: &Path,
    worker: &Path,
) -> bool {
    let Ok(text) = fs::read_to_string(marker) else {
        return false;
    };
    let (Some(archive), Some(version)) = (
        marker_field(&text, "archive"),
        marker_field(&text, "version"),
    ) else {
        return false;
    };
    archive.len() == 64
        && archive.bytes().all(|b| b.is_ascii_hexdigit())
        && version == expected_version
        && marker_binaries_match(&text, bin, worker)
}

impl ReleaseInstaller {
    fn download_archive(
        &self,
        bin_dir: &Path,
        base_url: &str,
        asset_name: &str,
        expected_hash: &str,
        expected_size: Option<u64>,
    ) -> Result<PathBuf, InstallError> {
        let download_url = format!("{}/{}", base_url.trim_end_matches('/'), asset_name);
        tracing::info!(url = %download_url, "Downloading Obscura browser daemon");

        let agent = ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(300)))
            .build()
            .new_agent();

        let response = agent
            .get(&download_url)
            .call()
            .map_err(|e| InstallError::Download(e.to_string()))?;

        if let Some(len_header) = response.headers().get("content-length")
            && let Ok(len_str) = len_header.to_str()
            && let Ok(content_len) = len_str.parse::<u64>()
            && (content_len > self.max_archive_bytes
                || expected_size.is_some_and(|exp| content_len != exp))
        {
            return Err(InstallError::InvalidArchive(format!(
                "Content-Length mismatch: expected {:?}, got {content_len}",
                expected_size
            )));
        }

        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let part_path = bin_dir.join(format!(".obscura-{nonce}.tar.gz.part"));
        let mut reader = response.into_body().into_reader();
        let mut part_file = File::create(&part_path)?;

        let mut hasher = Sha256::new();
        let mut buf = [0u8; 8192];
        let mut total_read = 0u64;

        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            total_read += n as u64;
            if total_read > self.max_archive_bytes {
                let _ = fs::remove_file(&part_path);
                return Err(InstallError::InvalidArchive(
                    "Archive exceeds maximum allowed size".into(),
                ));
            }
            hasher.update(&buf[..n]);
            part_file.write_all(&buf[..n])?;
        }
        part_file.flush()?;
        drop(part_file);

        let actual_hash = format!("{:x}", hasher.finalize());
        if !actual_hash.eq_ignore_ascii_case(expected_hash) {
            let _ = fs::remove_file(&part_path);
            return Err(InstallError::HashMismatch {
                expected: expected_hash.to_string(),
                actual: actual_hash,
            });
        }
        Ok(part_path)
    }
}

fn verify_archive(
    archive_source_path: &Path,
    preinstalled_archive: &Path,
    expected_hash: &str,
) -> Result<BufReader<File>, InstallError> {
    // 3. Verify and unpack archive
    let file = File::open(archive_source_path).map_err(|e| {
        InstallError::Io(std::io::Error::new(
            e.kind(),
            format!("open archive_source_path: {e}"),
        ))
    })?;
    let mut hasher = Sha256::new();
    let mut buf_reader = BufReader::new(file);
    let mut buf = [0u8; 8192];
    loop {
        let n = buf_reader.read(&mut buf).map_err(|e| {
            InstallError::Io(std::io::Error::new(
                e.kind(),
                format!("buf_reader.read: {e}"),
            ))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual_hash = format!("{:x}", hasher.finalize());
    if !actual_hash.eq_ignore_ascii_case(expected_hash) {
        if archive_source_path != preinstalled_archive {
            let _ = fs::remove_file(archive_source_path);
        }
        return Err(InstallError::HashMismatch {
            expected: expected_hash.to_string(),
            actual: actual_hash,
        });
    }

    Ok(buf_reader)
}

fn unpack_archive(
    bin_dir: &Path,
    archive_source_path: &Path,
    preinstalled_archive: &Path,
) -> Result<(PathBuf, Archive<GzDecoder<BufReader<File>>>), InstallError> {
    // Unpack into temporary staging directory
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let temp_unpack_dir = bin_dir.join(format!(".obscura-unpack-{nonce}"));
    fs::create_dir_all(&temp_unpack_dir).map_err(|e| {
        InstallError::Io(std::io::Error::new(
            e.kind(),
            format!("create temp_unpack_dir: {e}"),
        ))
    })?;

    let tar_gz = File::open(archive_source_path).map_err(|e| {
        InstallError::Io(std::io::Error::new(e.kind(), format!("open tar_gz: {e}")))
    })?;
    let tar = GzDecoder::new(BufReader::new(tar_gz));
    let mut archive = Archive::new(tar);

    let entries = archive.entries().map_err(|e| {
        InstallError::Io(std::io::Error::new(
            e.kind(),
            format!("archive.entries: {e}"),
        ))
    })?;
    for entry in entries {
        let mut entry = entry.map_err(|e| {
            InstallError::Io(std::io::Error::new(e.kind(), format!("entry item: {e}")))
        })?;
        let path = entry
            .path()
            .map_err(|e| {
                InstallError::Io(std::io::Error::new(e.kind(), format!("entry.path: {e}")))
            })?
            .to_path_buf();
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| InstallError::InvalidArchive("invalid entry filename".into()))?;
        // Full-path match: only top-level `obscura` / `obscura-worker` (an
        // optional leading `./` is tolerated); `x/obscura` is rejected.
        let top_level = path
            .components()
            .filter(|c| !matches!(c, std::path::Component::CurDir))
            .count()
            == 1;

        if !top_level
            || !EXPECTED_ENTRIES.contains(&file_name)
            || !entry.header().entry_type().is_file()
        {
            let _ = fs::remove_dir_all(&temp_unpack_dir);
            if archive_source_path != preinstalled_archive {
                let _ = fs::remove_file(archive_source_path);
            }
            return Err(InstallError::InvalidArchive(format!(
                "unexpected or non-regular archive entry: {file_name}"
            )));
        }
        entry
            .unpack_in(&temp_unpack_dir)
            .map_err(|e| InstallError::InvalidArchive(format!("unpack_in '{file_name}': {e}")))?;
    }

    Ok((temp_unpack_dir, archive))
}

fn publish_staged_archive(
    bin_dir: &Path,
    temp_unpack_dir: &Path,
    archive_source_path: &Path,
    preinstalled_archive: &Path,
) -> Result<(), InstallError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for entry_name in EXPECTED_ENTRIES {
            let staged = temp_unpack_dir.join(entry_name);
            if staged.exists() {
                let _ = fs::set_permissions(&staged, fs::Permissions::from_mode(0o755));
            }
        }
    }

    // Move to final destination
    for entry_name in EXPECTED_ENTRIES {
        let staged = temp_unpack_dir.join(entry_name);
        let target = bin_dir.join(entry_name);
        fs::rename(&staged, &target).map_err(|e| {
            InstallError::Io(std::io::Error::new(
                e.kind(),
                format!("rename {:?} to {:?}: {e}", staged, target),
            ))
        })?;
    }
    let _ = fs::remove_dir_all(temp_unpack_dir);

    if archive_source_path != preinstalled_archive {
        let _ = fs::remove_file(archive_source_path);
    }

    Ok(())
}
