use std::collections::HashMap;
use std::path::Path;

use domain::{
    DownloaderId, FileCoverage, FileSource, Filter, LibraryId, Media, MediaId, Subscribe,
    SubscribeFacts, SubscribeId, Torrent,
};
use downloader::{
    DownloadOpContext, DownloadOutcome, DownloadSubmitError, Downloader, FrozenDownloadPlan,
};
use hooks::{Gate, HookPipeline, PluginError, RescoreBudget};
use library::TransferMode;
use plugin_api::Candidate;

pub trait SyncDownloadSubmitter: Send + Sync {
    fn submit_sync(
        &self,
        plan: FrozenDownloadPlan,
        op: DownloadOpContext,
    ) -> Result<DownloadOutcome, DownloadSubmitError>;
}

pub trait SubscribePolicyHooks: Send + Sync {
    fn filter_after(
        &self,
        subscribe_id: SubscribeId,
        candidates: &mut Vec<Candidate>,
        admitted: &mut Vec<String>,
        budget: &mut RescoreBudget,
    );

    fn score(
        &self,
        subscribe_id: SubscribeId,
        media_id: MediaId,
        candidates: &mut Vec<Candidate>,
        admitted: &mut Vec<String>,
        budget: &mut RescoreBudget,
    );

    fn select(
        &self,
        subscribe_id: SubscribeId,
        media_id: MediaId,
        candidates: &mut Vec<Candidate>,
        admitted: &mut Vec<String>,
    ) -> Gate;
}

#[derive(Debug, thiserror::Error)]
pub enum SubscribeError {
    #[error(transparent)]
    Downloader(#[from] downloader::DownloaderError),
    #[error(transparent)]
    Library(#[from] library::LibraryError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Hook(#[from] PluginError),
    /// A file reached publication without the destination identity that makes a
    /// row meaningful (the owning Library or its root).
    #[error("publication needs a real {0}: the Transfer has no destination identity")]
    MissingPublicationTarget(&'static str),
}

pub struct RunInput<'a, D: Downloader + ?Sized> {
    pub subscribe: &'a Subscribe,
    pub media: &'a Media,
    pub filter: &'a Filter,
    /// 洗版目标规则组（wash_cut_filter_id 对应；None = 复用 filter）。
    /// choose 读它的 UpgradeLadder / WashTarget 原子决定替换判定。
    pub wash_filter: Option<&'a Filter>,
    pub torrents: Vec<Torrent>,
    /// 搜索候选时使用的关键词（原语种 + 显示语种）。命中关键词即视为
    /// 与 Media 相关——中英文标题无需互相包含也能匹配。
    pub search_keywords: Vec<String>,
    pub facts: SubscribeFacts,
    pub downloader: &'a D,
    pub library_root: &'a Path,
    pub library_id: Option<LibraryId>,
    pub root_id: Option<String>,
    pub config_revision: Option<i64>,
    pub transfer_mode: Option<TransferMode>,
    pub scrape: bool,
    pub hooks: Option<&'a HookPipeline>,
    pub policy_hooks: Option<&'a dyn SubscribePolicyHooks>,
    pub submitter: Option<&'a dyn SyncDownloadSubmitter>,
    /// 入库命名模板（该 Media 类型的完整合成模式）；None = 内置默认。
    pub naming: Option<&'a str>,
    /// 洗版替换时保留被替换文件（不删除），交由调用方决定去处（回收站）。
    pub preserve_removed: bool,
    /// M1: how overlapping range packs and single episodes are resolved.
    pub overlap: crate::choose::OverlapPolicy,
    /// G-H2b: catalog season lengths for mapping absolute episode numbers.
    pub absolute: Option<&'a crate::AbsoluteEpisodes>,
    /// Pre-computed destination paths from off-lock `transfer.rename` hooks keyed by source path.
    pub renamed_destinations: std::collections::HashMap<std::path::PathBuf, std::path::PathBuf>,
}

#[derive(Clone)]
pub struct SubmittedMeta {
    pub downloader_id: Option<DownloaderId>,
    pub info_hash: Option<String>,
    /// Absent only for a direct magnet submit without a submitter.
    pub operation_id: Option<String>,
}

pub struct RunOutcome {
    pub facts: SubscribeFacts,
    /// The files this round published into the Library: the authoritative
    /// coverage (identity, path, facts, units) every caller persists from.
    pub files: Vec<FileCoverage>,
    /// Where each published file came from, keyed by `FileSource::file_id`.
    pub file_sources: Vec<FileSource>,
    pub removed_paths: Vec<String>,
    pub completed: bool,
    /// Enclosures whose completed files were transferred into the Library.
    pub transferred_enclosures: Vec<String>,
    /// Wash-cut arrivals whose actual (probed) quality vetoed the replacement
    /// (H2). Persisted as `rejected` so automatic rounds never pick them again.
    pub rejected_enclosures: Vec<String>,
    /// Review N-1: wash-cut arrivals whose source could not be probed yet;
    /// nothing was published. The API caps how long they may wait.
    pub awaiting_probe_enclosures: Vec<String>,
    /// Failures that occurred while collecting a multi-file download. Successful
    /// files remain in the outcome so callers can persist them before retrying.
    pub collection_errors: Vec<String>,
    /// Failures submitting selected torrents to the Downloader.
    pub submission_errors: Vec<String>,
    /// All torrents added to downloader during this run along with their scores.
    pub torrents_added: Vec<(i32, Torrent)>,
    /// Enclosures deferred by policy hooks for retry on a future tick.
    pub deferred_enclosures: Vec<String>,
    /// Enclosures with Unknown downloader outcome awaiting reconciliation.
    pub unknown_enclosures: Vec<String>,
    /// Resolved downloader_id & info_hash keyed by enclosure for submitted/unknown items.
    pub submitted_meta: HashMap<String, SubmittedMeta>,
}
