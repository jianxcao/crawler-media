use domain::{FileVersion, LibraryFile, LibraryId, UnitKey};

pub mod artwork;
pub mod delete;
pub mod demote;
pub(crate) mod orphan_media;
pub(crate) mod presence;
pub mod probe;
pub mod publish;
mod publish_batch;
pub(crate) mod publish_checked;
pub mod reassign;
pub mod reduce;
pub mod reduce_incremental;
pub mod rename;
mod rename_completion;
pub mod rename_disk;
mod rename_durable;
pub(crate) mod rename_guard;
mod rename_intent;
mod rename_phases;
mod rename_receipt;
mod rename_record;
pub mod rename_sidecars;
mod root_ownership;
pub mod source;
pub mod strm_transition;
pub mod transfer;

pub use artwork::*;
pub use strm_transition::{
    DeferredLocalDeletion, PendingPluginActionReceipt, PendingStrmActionSource,
    PendingStrmFactRewrite, PendingStrmPhase, PendingStrmTransition, RegisterPendingStrmTransition,
    StrmTransitionLookup, StrmTransitionResult,
};

#[cfg(feature = "test-support")]
pub use publish::PublishStats;
pub(crate) use publish::{
    enqueue_probe, ensure_config_revision, ensure_library_writable, ensure_media_writable,
    insert_file_row, sync_coverage,
};
pub use reassign::*;
pub(crate) use reduce::*;
pub use rename_completion::{ObservedRenameCompletion, RenameCompletionPlan};
pub use rename_durable::{
    FileRenameRequest, MAX_FILE_RENAME_ATTEMPTS, RenameSidecar, RenameSourceEvidence,
    SidecarAction, SidecarSourceIdentity,
};
pub use rename_intent::{ObservedRenameIntent, RenameIntentPlan};
pub use rename_phases::{
    AppliedRenameSidecars, DecidedRenameSidecars, ObservedRenameSidecars, RenameSidecarPlan,
};
pub use rename_receipt::{RenameDiskReceipt, execute_rename_disk, execute_rename_disk_copying};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteScope {
    pub library_id: LibraryId,
    pub config_revision: i64,
}

pub struct FilePublication<'a> {
    pub file: &'a LibraryFile,
    pub units: &'a [UnitKey],
    pub expected_version: Option<&'a FileVersion>,
    /// 本次发布要落库的 NFO 观察：一个视频文件可能同时观察多份 sidecar（作品/季/集）。
    pub nfo_observation: Option<&'a [crate::metadata::NfoObservation]>,
    pub probe_required: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PublishReport {
    pub inserted: usize,
    pub updated: usize,
    pub unchanged: usize,
}
