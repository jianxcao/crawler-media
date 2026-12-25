//! Downloader operations and failures.
use crate::{TaskSnapshot, magnet_info_hash};
use domain::Torrent;
use std::{path::PathBuf, sync::Arc};

#[derive(Debug, thiserror::Error)]
pub enum DownloaderError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Message(String),
    /// G-M2: an owned task for this enclosure exists but is unusable
    /// (`error` / `missingFiles`); callers must switch source.
    #[error("existing downloader task {0} is broken")]
    ExistingTaskBroken(String),
    /// Fetching or validating the `.torrent` from the source definitively failed
    /// (HTTP 404/410 or non-`.torrent` body such as an HTML login page); callers
    /// persist this source as rejected and fall back to another candidate.
    /// Transient fetch errors (DNS, timeout, 5xx, 429) and qBittorrent `Fails.`
    /// replies use [`DownloaderError::Message`] so the source can be retried.
    #[error("torrent source rejected: {0}")]
    SourceRejected(String),
    /// Transmission rejected a session-pinned RPC before executing the command
    /// (local cached session mismatch or HTTP 409 session challenge carrying a
    /// valid replacement token). Callers must not auto-retry with the new session.
    #[error("transmission rejected the pinned session")]
    PinnedSessionRejected,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubmitPayload {
    TorrentBytes {
        bytes: Vec<u8>,
        bytes_digest: String,
        info_hash: String,
    },
    Magnet {
        uri: String,
        info_hash: String,
    },
}

impl SubmitPayload {
    pub fn info_hash(&self) -> &str {
        match self {
            Self::TorrentBytes { info_hash, .. } | Self::Magnet { info_hash, .. } => info_hash,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubmitOptions {
    pub ownership_tag: String,
    /// Historical owned tags for the same info_hash that adapters may match when
    /// an existing task is already present on the downloader. Newly created tasks
    /// always write `ownership_tag`, never a historical tag.
    pub existing_owned_tags: Vec<String>,
    pub save_path: Option<String>,
    pub category: Option<String>,
    pub extra_tags: Vec<String>,
    pub paused: bool,
    pub upload_limit: Option<u64>,
    pub download_limit: Option<u64>,
    pub sequential: bool,
    pub first_last_piece: bool,
}

impl SubmitOptions {
    /// Return `Some(None)` if `remote_tags` contains `self.ownership_tag`,
    /// `Some(Some(hist_tag))` if `remote_tags` contains one of `self.existing_owned_tags`,
    /// or `None` if neither matched.
    pub fn match_owned_tag<'a, I>(&self, remote_tags: I) -> Option<Option<&str>>
    where
        I: IntoIterator<Item = &'a str> + Clone,
    {
        let own = self.ownership_tag.trim();
        if !own.is_empty() && remote_tags.clone().into_iter().any(|t| t.trim() == own) {
            return Some(None);
        }
        for hist in &self.existing_owned_tags {
            let h = hist.trim();
            if !h.is_empty() && remote_tags.clone().into_iter().any(|t| t.trim() == h) {
                return Some(Some(h));
            }
        }
        None
    }
}

/// Verifiable remote task creation evidence captured by a downloader adapter
/// when a task is newly created on a remote daemon (endpoint, daemon session ID,
/// and adapter-assigned task instance ID).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CreationReceipt {
    pub endpoint: Option<String>,
    pub session_id: Option<String>,
    pub task_instance_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientSubmitResult {
    Added {
        already_owned: bool,
        info_hash: String,
        receipt: Option<CreationReceipt>,
    },
    /// The adapter observed this exact prior ownership tag on a live task.
    /// Reuse does not confer creation, rollback or removal authority.
    ReusedOwned {
        info_hash: String,
        ownership_tag: String,
    },
    ForeignDuplicate {
        info_hash: String,
    },
    ExistingBroken {
        info_hash: String,
    },
    UnknownOutcome {
        reason: String,
        receipt: Option<CreationReceipt>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskSpaceStatus {
    Available,
    Unavailable,
    Unknown,
}

impl DiskSpaceStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Unavailable => "unavailable",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskSpaceInfo {
    pub available_bytes: Option<u64>,
    pub root_path: Option<PathBuf>,
    pub status: DiskSpaceStatus,
}

/// Per-file fact reported by a downloader adapter inside `TaskFileSet`.
///
/// - `path`: absolute entries are already host-mapped once by the adapter;
///   relative entries are relative to `TaskFileSet.save_path` and must be joined
///   with `save_path` and mapped once by the caller.
/// - `length`: declared byte length of the file in the torrent metainfo.
/// - `complete`: whether the downloader reports this file as fully downloaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskFileEntry {
    pub path: PathBuf,
    pub length: u64,
    pub complete: bool,
}

/// File manifest reported by a downloader adapter for one torrent task.
///
/// - `save_path`: raw directory reported by the downloader (not host-mapped).
/// - `files`: per-file paths together with declared lengths and completion state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskFileSet {
    pub save_path: String,
    pub files: Vec<TaskFileEntry>,
    pub total_bytes: u64,
    pub claimed_by_app: bool,
    pub tags: Vec<String>,
    pub category: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClientTaskQuery {
    pub exists: bool,
    pub info_hash: Option<String>,
    pub owned_by_tag: bool,
    pub broken: bool,
    pub state: Option<String>,
    pub paused: bool,
    /// Adapter-specific task instance identity (e.g. Transmission numeric torrent ID)
    /// used to verify task identity when labels are unavailable or for instance-bound delete.
    pub task_instance_id: Option<String>,
    /// Adapter-specific daemon session identity (e.g. Transmission `X-Transmission-Session-Id`)
    /// observed on the same RPC exchange that produced `task_instance_id`.
    pub session_id: Option<String>,
}

/// The exact confirmed task on the frozen Downloader. A hash identifies
/// content, while a receipt or a unique operation tag identifies its owner.
#[derive(Clone, Copy, Debug)]
pub struct SelectionTarget<'a> {
    pub hash: &'a str,
    pub session_id: Option<&'a str>,
    pub task_instance_id: Option<&'a str>,
    pub ownership_tag: Option<&'a str>,
}

pub trait Downloader: Send + Sync {
    /// Mapping attached to this concrete connection. Runtime proxies and injected
    /// downloaders without a frozen mapping return `None`.
    fn path_maps(&self) -> Option<&[crate::PathMap]> {
        None
    }

    fn submit_verified(
        &self,
        payload: &SubmitPayload,
        options: &SubmitOptions,
    ) -> Result<ClientSubmitResult, DownloaderError>;

    fn query_task_status(
        &self,
        info_hash: &str,
        ownership_tag: &str,
    ) -> Result<ClientTaskQuery, DownloaderError> {
        let _ = (info_hash, ownership_tag);
        Err(DownloaderError::Message(
            "query_task_status unsupported".into(),
        ))
    }

    fn supports_labels(&self) -> bool {
        true
    }

    /// D-M3: re-teach a client the info hash persisted for `torrent` (e.g.
    /// after a restart). Clients that identify tasks by tags ignore it.
    fn remember_identity(&self, _torrent: &Torrent, _hash: &str) -> Result<(), DownloaderError> {
        Ok(())
    }
    fn completed_files(&self, torrent: &Torrent) -> Result<Vec<PathBuf>, DownloaderError>;

    /// Review H-3: whether the task for `torrent` is a claimed user task.
    fn is_claimed(&self, _torrent: &Torrent) -> Result<bool, DownloaderError> {
        Ok(false)
    }

    /// D-L1: files finished so far (even while other files of the task are
    /// still downloading) and whether the task's wanted files are all done.
    /// The default keeps the whole-task behaviour of `completed_files`.
    fn collectable_files(
        &self,
        torrent: &Torrent,
    ) -> Result<(Vec<PathBuf>, bool), DownloaderError> {
        let files = self.completed_files(torrent)?;
        let done = !files.is_empty();
        Ok((files, done))
    }

    /// A Transfer with a confirmed hash must not re-resolve an enclosure
    /// against newer tasks. In-process adapters can use the Torrent directly.
    fn collectable_files_by_hash(
        &self,
        torrent: &Torrent,
        _hash: &str,
    ) -> Result<(Vec<PathBuf>, bool), DownloaderError> {
        self.collectable_files(torrent)
    }

    /// Read completed paths and completion only when the adapter can validate
    /// the confirmed owner alongside the file observation. A hash alone must
    /// not be used as a fallback on this path.
    fn collectable_files_for_confirmed_task(
        &self,
        _torrent: &Torrent,
        _target: &SelectionTarget<'_>,
    ) -> Result<(Vec<PathBuf>, bool), DownloaderError> {
        Ok((Vec::new(), false))
    }

    fn is_claimed_by_hash(&self, torrent: &Torrent, _hash: &str) -> Result<bool, DownloaderError> {
        self.is_claimed(torrent)
    }

    /// Uploaded bytes for torrents in a category (boost/刷流 stats).
    /// Downloaders without upload telemetry return 0.
    fn uploaded_by_category(&self, _category: &str) -> Result<u64, DownloaderError> {
        Ok(0)
    }

    /// 从客户端删除该种子的下载任务（季清理 / 退订联动）。
    /// `delete_files: false` 保留做种文件——Library 侧清理由调用方负责
    /// （wash-cut 语义：删除旧 Library 文件不影响下载器继续做种）。
    /// 默认不支持；qBittorrent / Transmission 已实现。
    fn remove(&self, _torrent: &Torrent, _delete_files: bool) -> Result<(), DownloaderError> {
        Err(DownloaderError::Message("remove not supported".into()))
    }

    /// Destructive Subscribe cleanup must prove exact identity. Never falls back
    /// to `remove`, whose implementations may match names and sizes.
    fn remove_owned(&self, _torrent: &Torrent, _delete_files: bool) -> Result<(), DownloaderError> {
        Err(DownloaderError::Message(
            "exact owned removal unsupported; refusing unsafe cleanup".into(),
        ))
    }

    /// Mark files of the already identified task as not-to-download when
    /// `keep(name)` is false. The caller supplies the confirmed info hash.
    /// Returns how many files were skipped, or `None` when the task or its
    /// file list (magnet metadata) is not known yet, or the client cannot
    /// select files. An adapter must call the ownership guard after reading
    /// the file list and defer if the guard can no longer prove ownership.
    fn select_files(
        &self,
        _target: &SelectionTarget<'_>,
        _keep: &dyn Fn(&str) -> bool,
        _still_current: &dyn Fn() -> bool,
    ) -> Result<Option<usize>, DownloaderError> {
        Ok(None)
    }

    /// Canonical actual task identity, not a title-derived snapshot match.
    /// None means ownership cannot be proven (an HTTP delivery has no info hash).
    fn owned_identity(&self, torrent: &Torrent) -> Result<Option<String>, DownloaderError> {
        Ok(magnet_info_hash(&torrent.enclosure))
    }

    /// The endpoint this connected client actually talks to, as
    /// `"<kind>|<normalized url>"`. Ownership routing compares this instead of
    /// re-deriving configuration, so a runtime override (including secrets
    /// resolved from files) is reflected exactly. None means "cannot report".
    fn endpoint(&self) -> Option<String> {
        None
    }

    /// If this value is a runtime proxy, return the concrete client selected
    /// right now. Cleanup freezes that snapshot so a later configuration
    /// change cannot retarget a planned delete. Concrete clients return None.
    fn snapshot_client(&self) -> Result<Option<Arc<dyn Downloader>>, DownloaderError> {
        Ok(None)
    }

    /// Optional downcast hook so callers in `api` can inspect runtime proxies
    /// (such as `DynamicDownloader`) without leaking `api` types into `downloader`.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }

    /// Delete a task by info hash. `delete_files`: remove downloaded data too.
    fn delete_task(&self, _info_hash: &str, _delete_files: bool) -> Result<(), DownloaderError> {
        Err(DownloaderError::Message("delete_task not supported".into()))
    }

    /// Adapter-specific instance identity captured when `submit_verified` created a task
    /// (for example Transmission's numeric torrent ID when RPC < 16 lacks labels).
    fn submitted_task_instance_id(&self, _info_hash: &str, _ownership_tag: &str) -> Option<String> {
        None
    }

    /// Delete a task bound to a specific adapter-assigned instance identity (and,
    /// when applicable, daemon session token) so a replacement task with the same
    /// info hash or a reused numeric ID in a newer daemon session cannot be removed.
    fn delete_task_instance(
        &self,
        _info_hash: &str,
        _task_instance_id: &str,
        _session_id: Option<&str>,
        _delete_files: bool,
    ) -> Result<(), DownloaderError> {
        Err(DownloaderError::Message(
            "delete_task_instance not supported".into(),
        ))
    }

    /// Pause a task by info hash.
    fn pause_task(&self, _info_hash: &str) -> Result<(), DownloaderError> {
        Err(DownloaderError::Message("pause_task not supported".into()))
    }

    /// Pause a specific verified remote task instance (pinned to session when supported).
    fn pause_task_instance(
        &self,
        info_hash: &str,
        _task_instance_id: &str,
        _session_id: Option<&str>,
    ) -> Result<(), DownloaderError> {
        self.pause_task(info_hash)
    }

    /// Resume a task by info hash.
    fn resume_task(&self, _info_hash: &str) -> Result<(), DownloaderError> {
        Err(DownloaderError::Message("resume_task not supported".into()))
    }

    /// Resume a specific verified remote task instance (pinned to session when supported).
    fn resume_task_instance(
        &self,
        info_hash: &str,
        _task_instance_id: &str,
        _session_id: Option<&str>,
    ) -> Result<(), DownloaderError> {
        self.resume_task(info_hash)
    }

    /// Get global speed limits. Returns (download_limit_bytes_per_sec, upload_limit_bytes_per_sec).
    /// 0 = unlimited.
    fn get_speed_limits(&self) -> Result<(u64, u64), DownloaderError> {
        Ok((0, 0))
    }

    /// Set global speed limits. 0 = unlimited.
    fn set_speed_limits(
        &self,
        _download_limit: u64,
        _upload_limit: u64,
    ) -> Result<(), DownloaderError> {
        Err(DownloaderError::Message(
            "set_speed_limits not supported".into(),
        ))
    }

    /// Live snapshot of every task the client knows about.
    ///
    /// Used by the task center to report real progress and lifecycle state for
    /// subscription-delivered tasks (which have no info hash in our store).
    /// Clients that cannot enumerate return Err; callers must not confuse
    /// unsupported snapshotting with an empty client.
    fn task_snapshots(&self) -> Result<Vec<TaskSnapshot>, DownloaderError> {
        Err(DownloaderError::Message(
            "task snapshots unsupported".into(),
        ))
    }

    fn task_files_by_hash(&self, _info_hash: &str) -> Result<Option<TaskFileSet>, DownloaderError> {
        Ok(None)
    }

    fn task_files_by_instance(
        &self,
        info_hash: &str,
        _task_instance_id: &str,
        _session_id: Option<&str>,
    ) -> Result<Option<TaskFileSet>, DownloaderError> {
        self.task_files_by_hash(info_hash)
    }

    fn set_task_tags(&self, _info_hash: &str, _tags: &[String]) -> Result<(), DownloaderError> {
        Err(DownloaderError::Message(
            "set_task_tags not supported".into(),
        ))
    }

    fn set_task_tags_instance(
        &self,
        info_hash: &str,
        _task_instance_id: &str,
        _session_id: Option<&str>,
        tags: &[String],
    ) -> Result<(), DownloaderError> {
        self.set_task_tags(info_hash, tags)
    }

    fn set_task_category(&self, _info_hash: &str, _category: &str) -> Result<(), DownloaderError> {
        Err(DownloaderError::Message(
            "set_task_category not supported".into(),
        ))
    }

    fn set_task_limits(
        &self,
        _info_hash: &str,
        _upload_limit: Option<u64>,
        _download_limit: Option<u64>,
    ) -> Result<(), DownloaderError> {
        Err(DownloaderError::Message(
            "set_task_limits not supported".into(),
        ))
    }

    fn set_task_limits_instance(
        &self,
        info_hash: &str,
        _task_instance_id: &str,
        _session_id: Option<&str>,
        upload_limit: Option<u64>,
        download_limit: Option<u64>,
    ) -> Result<(), DownloaderError> {
        self.set_task_limits(info_hash, upload_limit, download_limit)
    }

    /// Merge and verify required system/operation labels onto a verified remote task instance
    /// (used for RPC 16 post-add label repair during reconciliation while preserving user labels).
    fn ensure_task_instance_labels(
        &self,
        _info_hash: &str,
        _task_instance_id: &str,
        _session_id: Option<&str>,
        _required_labels: &[String],
    ) -> Result<(), DownloaderError> {
        Err(DownloaderError::Message(
            "ensure_task_instance_labels not supported".into(),
        ))
    }

    /// Space observations for every disk this exact submission may write to.
    /// An empty list means the destination cannot be determined; each reading
    /// must identify its remote path or a matched host mount. Unlike the
    /// default-volume snapshot, an override may not borrow another disk's space.
    fn disk_free_space_for_submit(
        &self,
        save_path: Option<&str>,
        category: Option<&str>,
    ) -> Result<Vec<DiskSpaceInfo>, DownloaderError> {
        if save_path.is_some() || category.is_some() {
            return Ok(Vec::new());
        }
        self.disk_free_space().map(|reading| vec![reading])
    }

    fn disk_free_space(&self) -> Result<DiskSpaceInfo, DownloaderError> {
        Ok(DiskSpaceInfo {
            available_bytes: None,
            root_path: None,
            status: DiskSpaceStatus::Unknown,
        })
    }
}
