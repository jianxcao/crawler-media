//! System-of-record store for crawler-media (ADR-0008).
//! Backed by 4 SQLite files in the data directory.

#![allow(
    clippy::type_complexity,
    clippy::too_many_arguments,
    clippy::cloned_ref_to_slice_refs,
    clippy::needless_borrows_for_generic_args
)]

mod app_write;
mod scrape_settings;
mod transfer_settings;
pub use scrape_settings::RawScrapeSettings;
pub use transfer_settings::{TransferSettings, TransferSettingsPatch};
mod catalog;
mod chapter_frame_tasks;
mod file_reads;
mod instance_lock;
pub use instance_lock::AppHeartbeat;
mod app_auth;
mod connections;
mod progress;
mod read_scope;
mod writer_rank;
mod writers;
pub use connections::{LibraryConnection, SubscribeConnection};
pub use writer_rank::{WriterRank, WriterRankGuard};
pub use writers::{App, Db, Writers};
mod pending_file_deletions;
mod pending_progress;
pub use pending_progress::{
    DeferredFileSelection, PendingSelectionCheck, PendingSelectionEvidence,
};
mod protocol_index;
mod query_projection;
pub use chapter_frame_tasks::{
    ChapterFrameArtifact, ChapterFrameClaim, ChapterFrameReconcile, ChapterFrameState,
    ChapterFrameTargetResult, ChapterFrameTargetSnapshot, ChapterFrameTask, ChapterFrameTaskCounts,
    ChapterFrameTaskSnapshot, ChapterFrameTaskStatus, chapter_frame_generation,
};
mod collections;
pub use collections::{CollectionItemFacts, CollectionItemPage, CollectionRead, UserCollection};
mod data_retention;
pub mod download_operations;
pub use download_operations::*;
mod downloaders;
pub use downloaders::DeleteDownloaderStatus;
mod episode_panorama;
pub use episode_panorama::{
    EpisodeAvailability, EpisodeAvailabilityStatus, EpisodePanorama, OwnedEpisodeTarget,
    SeasonAvailabilitySummary,
};
mod fingerprint_attempts;
mod fingerprint_cache;
mod fingerprint_models;
mod fingerprint_samples;
mod ledger;
pub use ledger::{
    FileReadScope, LedgerRow, TransferFileRow, TransferGroupRow, TransferKindFilter,
    TransferModeFilter, TransferPage, TransferPageQuery, TransferSummary, TransferViewMode,
};
pub use library_query::{
    ContinueEntry, ContinuePage, ContinueQuery, FavoriteOrder, HomeEntry, HomeQuery, HomeWindow,
    HydratedFile, PageSnapshot, PageValidation, PlaybackViewPage, PlaybackViewQuery,
    PlaybackViewRow,
};
mod ledger_cleanup;
mod ledger_presence;
mod ledger_quality;
pub use ledger_presence::{
    AppliedLedgerPresence, FilePresence, LedgerPresenceMode, LedgerPresenceObservation,
    LedgerPresenceOutcome, LedgerPresenceResult,
};
mod libraries;
mod library_statistics;
mod library_stats;
pub use library_stats::LibraryRosterStats;
pub mod files;
mod library;
mod library_read;
pub use library_read::{
    LibraryReadContext, LibraryReadError, LibraryReadRequest, LibraryReadResult, QueryBudget,
    ReadCredential, ReaderLease, ReaderPool,
};
mod unidentified;
pub use unidentified::UnidentifiedRow;
mod library_covers;
mod library_deletion;
pub mod library_query;
mod library_search;
pub use library_search::{LibrarySearchHit, LibrarySearchPage};
pub mod library_write;
pub use library_deletion::LibraryRemoval;
mod library_key_owner;
mod library_ownership;
mod library_paths;
pub use library_paths::path_under_root;
mod library_scope;
pub use library_scope::{LibraryPathResolver, LibraryPathScope, StrictOwner};
mod subscribe_completion;
pub use subscribe_completion::{SubscribeCompletionCatalog, SubscribeCompletionEvent};
mod subscribe_coverage_reviews;
pub use subscribe_coverage_reviews::{DefaultLibraryReview, SubscribeCoverageReview};
mod subscribe_coverage_rechecks;
pub use subscribe_coverage_rechecks::SubscribeCoverageRecheck;
mod path_registration_reviews;
pub use path_registration_reviews::{PathRegistrationReview, PublishedCoverage};
mod root_ownership_reviews;
pub use root_ownership_reviews::RootOwnershipReview;
mod subscribe_library_snapshot;
pub use pending_file_deletions::{
    FileDeletionScope, MAX_FILE_DELETION_ATTEMPTS, QueuedFileDeletion, RequiredDeletionTarget,
    file_identity,
};
pub use subscribe_library_snapshot::SubscribeLibrarySnapshot;
mod subscribe_library;
pub use subscribe_library::{
    EvaluatedSubscribeFacts, ResolvedSubscribeFacts, SubscribePathPresence, SubscribeUnit,
    resolve_subscribe_facts, resolve_subscribe_facts_with,
};
mod maps;
mod media;
pub use media::CatalogRefreshCandidate;
mod media_operations;
pub mod metadata;
mod open;
mod operations_retention;
pub use operations_retention::PruneCounts;
pub mod path_key;
pub mod playback;
mod playback_devices;
mod probe_analysis;
mod probe_dispatch;
pub use probe_analysis::{
    ProbeAnalysisClaim, ProbeAnalysisCommit, ProbeAnalysisContext, ProbeAnalysisCursor,
    ProbeAnalysisFile, ProbeAnalysisFollowups, ProbeAnalysisOutput, ProbeAnalysisParticipant,
    ProbeAnalysisRead, ProbeAnalysisReconcile, ProbeAnalysisRefreshState, ProbeAnalysisRequest,
    ReferenceAudioSelection, ReusedStageEvidence,
};
mod probe_tasks;
pub use probe_dispatch::{ProbeDispatchId, ProbeDispatchSnapshot, ProbeDispatchStage};
pub mod library_operations;
mod roots;
pub use library_operations::LibraryReconfiguration;
pub use roots::RootReassignment;
mod scan_context;
mod scan_operations;
mod scan_probe_obligations;
mod scan_seen;
pub use scan_context::ScanWriteContext;
mod scanned_ledger;
pub mod schema;
pub use scan_operations::{
    PluginRefreshAcceptanceEntry, PluginRefreshActionOutcome, PluginRefreshActionRecord,
    PluginScanAcceptanceResult, ScanOperation, ScanOperationStatus,
};
mod auto_fingerprint;
pub use auto_fingerprint::{AutoFingerprintBackfill, AutoFingerprintObligation};
pub use scan_probe_obligations::ScannedLedger;
pub use scan_probe_obligations::{
    MAX_SCAN_BATCH, ScanProbeFingerprint, ScanProbeObligation, WATCH_INTAKE_PUBLICATION_REVISION,
    WatchIntakeProof, WatchIntakeReservation, WatchIntakeSource,
};
mod search_history;
pub use search_history::{HistoryDeleteOutcome, HistoryDeletePlan};
mod site_maintenance_receipts;
pub use site_maintenance_receipts::*;
mod sites;
pub use sites::{CredentialEpoch, ManualCredentialWrite, SiteObservation};
pub mod plugin_events;
pub mod plugins;
pub use plugin_events::*;
mod subscribe_compensation;
mod subscribe_detach;
pub use subscribe_detach::DetachedSubscribeReview;
mod subscribe_edit;
pub use subscribe_edit::SubscribeEdit;
mod subscribe_job_sync;
mod subscribe_retention;
pub use subscribe_retention::SubscribeCreation;
mod subscribe_wanted;
mod subscribes;
pub use subscribe_job_sync::SubscribeJobSync;
mod users;
pub mod work_counters;
mod write_tx;
pub(crate) use write_tx::{read_tx, write_tx};

pub mod password;
pub mod probe_state;
/// Explicit SQL diagnostic scopes. No tracer is installed until a caller opts in.
#[doc(hidden)]
pub mod stats;
/// Test-only seams (fixtures, diagnostics, the bounded test gate). Compiled for this
/// crate's own tests or when a dependent enables `test-support` from its
/// `[dev-dependencies]`; never part of the published surface, so `cargo doc` does
/// not list it.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;

pub use file_reads::PlaybackUnitSnapshot;
mod read_freshness;
pub use catalog::CatalogCacheRow;
pub use data_retention::{DataRetentionBatch, DataRetentionCursor, RetentionClass};
pub use downloaders::DownloaderRow;
pub use fingerprint_attempts::StoredFingerprintAttempt;
pub use fingerprint_cache::{
    FingerprintCacheEntry, FingerprintCacheRead, MediaInfoCacheVersion, PreparedFingerprintCache,
};
pub use fingerprint_models::{
    FingerprintModelBundleData, FingerprintModelRead, StoredFingerprintModel,
    StoredFingerprintModelBundle, StoredFingerprintModelMember, StoredFingerprintModelSet,
};
pub use fingerprint_samples::{
    CachedSampleInsert, FingerprintSampleQuery, FingerprintSampleRead, StoredFingerprintSample,
};
pub use libraries::{Library, PreparedLibraryRoots};
pub use library::{
    DirectCloudMarkerGuard, MarkerAnalysisScope, MarkerResultReplacement, MissingFile,
    SourceObservation, SourceSnapshot, StoredFileMarker, observe_sources, observe_sources_with,
};
pub use library_ownership::{LibraryOwnership, classify_new_file};
pub use playback::{
    PlayLogRow, PlaySessionBinding, PlaySessionIdState, PlaybackLogPage, PlaybackLogScope,
    PlaybackRetentionBatch, PlaybackRetentionPreview, ResolvedResume, ResumeStatus, SessionRow,
    UNIT_WHOLE, UnitRow, UnitState, UserLibrarySummary, WatchClient, WatchDay, WatchMedia,
    WatchMember, WatchReport, WatchTotals, WatchWindow,
};
pub use probe_state::{
    CaptureStageClaim, CoveredStageEvidence, PlanSyncOutcome, ProbeRetryCursor, ProbeRetryTarget,
    ProbeStage, ProbeStageCompletion, ProbeStageKey, ProbeStageState, ProbeStageStatus,
    UnitRetryLease, retry_delay_ms,
};
pub use probe_tasks::{
    BatchMarkerDiagnostics, DIAGNOSTICS_BATCH_CHUNK, FingerprintCancelScope,
    FingerprintCancelSummary, FingerprintQueueCounts, MarkerDiagnosticTarget, ProbeCancelSummary,
    ProbeJob, ProbeJobUnit, ProbeJobUnitSpec, ProbeLibraryQueueSummary, ProbeQueueSummary,
};
pub use read_freshness::{FileReadRevision, ReadFingerprint};
pub use roots::LibraryRoot;
pub use subscribe_wanted::WantedHistory;
pub use subscribes::{
    ObservedPending, ObservedSubscribeFact, PendingDownload, RegisteredFact, ReplayedPendingInput,
    ReplayedPendingOutcome, SubscribeViewInput,
};

mod error;
mod handle;
mod time;

pub use error::StoreError;
pub use handle::Store;
pub use time::{now_rfc3339, rfc3339_from_secs, unix_now, unix_now_ms};

mod metadata_language;
pub use metadata_language::{MetadataLanguageOperation, MetadataLanguageState};
mod notifications;
pub use notifications::{
    DeliveryLogFilter, NewNotificationChannel, NewNotificationDelivery, NotificationBindingRecord,
    NotificationChannelPatchOutcome, NotificationChannelRecord, NotificationDeliveryRecord,
    UpdateNotificationChannel, UpsertNotificationBinding,
};

pub use library_query::protocol::{
    ProtocolCounts, ProtocolEntity, ProtocolEntityKind, ProtocolEntityPage, ProtocolEntityQuery,
    ProtocolPerson, ProtocolSeason,
};
