//! Resolve Torrent download URLs and keep each pending task on its Downloader.

use std::collections::HashMap;
use std::sync::Arc;

use domain::{DownloaderId, Subscribe, Torrent};
use downloader::{Downloader, DownloaderError, QbitDownloader, TransmissionDownloader};
use parking_lot::Mutex;

use crate::management::ApiState;
use crate::runtime_downloader::{ChosenDownloader, DownloaderEnv, row_to_chosen};

fn error(message: impl ToString) -> DownloaderError {
    DownloaderError::Message(message.to_string())
}

/// A persisted id is used only while it remains enabled for new deliveries.
/// Existing pending tasks can still use a Downloader that was later disabled.
fn enabled_id(
    store: &crate::Store,
    id: DownloaderId,
) -> Result<Option<DownloaderId>, DownloaderError> {
    match store.get_downloader(id).map_err(error)? {
        Some(row) if row.enabled => Ok(Some(id)),
        _ => {
            tracing::warn!(%id, "配置的下载器不可用，改用下一个符合条件的下载目标");
            Ok(None)
        }
    }
}

pub(crate) fn target_id(
    state: &ApiState,
    subscribe: Option<&Subscribe>,
    torrent: &Torrent,
) -> Result<Option<DownloaderId>, DownloaderError> {
    let store = state.store.clone();
    target_id_from_store(&store, subscribe, torrent)
}

pub(crate) fn target_id_from_store(
    store: &crate::Store,
    subscribe: Option<&Subscribe>,
    torrent: &Torrent,
) -> Result<Option<DownloaderId>, DownloaderError> {
    if let Some(id) = subscribe.and_then(|sub| sub.downloader_id)
        && let Some(id) = enabled_id(&store, id)?
    {
        return Ok(Some(id));
    }
    if let Some(id) = store
        .get_site(torrent.site_id)
        .map_err(error)?
        .and_then(|site| site.downloader_id)
        && let Some(id) = enabled_id(&store, id)?
    {
        return Ok(Some(id));
    }
    Ok(store.default_downloader().map_err(error)?.map(|row| row.id))
}

fn dynamic_downloader(
    dl: &Arc<dyn Downloader>,
) -> Option<&crate::dynamic_downloader::DynamicDownloader> {
    dl.as_any()
        .and_then(|any| any.downcast_ref::<crate::dynamic_downloader::DynamicDownloader>())
}

fn connect_downloader_row(
    row: store::DownloaderRow,
) -> Result<Arc<dyn Downloader>, DownloaderError> {
    let id = row.id;
    match row_to_chosen(row, &DownloaderEnv::default()) {
        ChosenDownloader::Qbittorrent(config) => {
            QbitDownloader::connect(config).map(|client| Arc::new(client) as Arc<dyn Downloader>)
        }
        ChosenDownloader::Transmission(config) => TransmissionDownloader::connect(config)
            .map(|client| Arc::new(client) as Arc<dyn Downloader>),
        ChosenDownloader::Memory | ChosenDownloader::Unavailable => {
            Err(error(format!("Downloader {id} is incomplete")))
        }
    }
}

pub(crate) fn client_for_store_id(
    store: &crate::Store,
    default_dl: &Arc<dyn Downloader>,
    id: Option<DownloaderId>,
) -> Result<Arc<dyn Downloader>, DownloaderError> {
    let Some(id) = id else {
        return Ok(default_dl.clone());
    };
    if id.as_uuid().is_nil() {
        return Ok(default_dl.clone());
    }
    let row = {
        let default_row = store.default_downloader().map_err(error)?;
        if default_row.as_ref().is_some_and(|row| row.id == id) {
            return Ok(default_dl.clone());
        }
        store
            .get_downloader(id)
            .map_err(error)?
            .ok_or_else(|| error(format!("Downloader {id} no longer exists")))?
    };
    connect_downloader_row(row)
}

/// Resolve the logical `DownloaderId` for admission acquisition without opening any client.
pub(crate) fn resolve_frozen_action_id(
    state: &ApiState,
    requested_id: Option<DownloaderId>,
) -> Result<DownloaderId, DownloaderError> {
    if let Some(id) = requested_id.filter(|id| !id.as_uuid().is_nil()) {
        return Ok(id);
    }
    Ok(state
        .store
        .default_downloader()
        .map_err(error)?
        .map(|row| row.id)
        .unwrap_or_else(|| DownloaderId::from_uuid(uuid::Uuid::nil())))
}

/// Resolve `(effective_downloader_id, frozen_client)` once before a side-effecting task
/// action so pre-flight queries, remote RPC, and post-RPC accounting always target the
/// exact same effective downloader as `GET /downloaders/tasks`, even when `DownloaderEnv`
/// overrides the DB default or the default downloader changes mid-flight.
pub(crate) fn resolve_frozen_action_target(
    state: &ApiState,
    requested_id: Option<DownloaderId>,
) -> Result<(DownloaderId, Arc<dyn Downloader>), DownloaderError> {
    let default_row = state.store.default_downloader().map_err(error)?;
    let req_non_nil = requested_id.filter(|id| !id.as_uuid().is_nil());
    let dynamic = dynamic_downloader(&state.downloader);

    let targets_effective_default = match req_non_nil {
        None => true,
        Some(id) => default_row.as_ref().is_some_and(|def| def.id == id),
    };
    if targets_effective_default {
        let logical_id = req_non_nil
            .or_else(|| default_row.as_ref().map(|row| row.id))
            .unwrap_or_else(|| DownloaderId::from_uuid(uuid::Uuid::nil()));
        let client = if let Some(dyn_dl) = dynamic {
            dyn_dl.connect_for_default_row(default_row)?
        } else {
            state
                .downloader
                .snapshot_client()?
                .unwrap_or_else(|| state.downloader.clone())
        };
        return Ok((logical_id, client));
    }

    let Some(id) = req_non_nil else {
        return Err(error("default downloader target unexpectedly missing"));
    };
    let row = state
        .store
        .get_downloader(id)
        .map_err(error)?
        .ok_or_else(|| error(format!("Downloader {id} no longer exists")))?;
    let client = connect_downloader_row(row)?;
    Ok((id, client))
}

pub(crate) fn frozen_client_for_store_id(
    store: &crate::Store,
    default_dl: &Arc<dyn Downloader>,
    id: Option<DownloaderId>,
) -> Result<Arc<dyn Downloader>, DownloaderError> {
    let client = client_for_store_id(store, default_dl, id)?;
    Ok(client.snapshot_client()?.unwrap_or(client))
}

pub(crate) fn client_for_id(
    state: &ApiState,
    id: Option<DownloaderId>,
) -> Result<Arc<dyn Downloader>, DownloaderError> {
    client_for_store_id(&state.store, &state.downloader, id)
}

/// Concrete client for a route, frozen at this moment.
///
/// The default route may be a runtime proxy that re-selects configuration on
/// every call. Cleanup must snapshot the underlying connection so a later
/// switch cannot retarget a planned delete.
pub(crate) fn frozen_client_for_id(
    state: &ApiState,
    id: Option<DownloaderId>,
) -> Result<Arc<dyn Downloader>, DownloaderError> {
    let client = client_for_id(state, id)?;
    Ok(client.snapshot_client()?.unwrap_or(client))
}

pub(crate) struct RoutedDownloader<'a> {
    state: &'a ApiState,
    subscribe: Option<&'a Subscribe>,
    pending: HashMap<String, Option<DownloaderId>>,
    observed: Option<&'a HashMap<String, store::ObservedPending>>,
    used: Mutex<HashMap<String, Option<DownloaderId>>>,
    clients: Mutex<HashMap<Option<DownloaderId>, Arc<dyn Downloader>>>,
}

impl<'a> RoutedDownloader<'a> {
    pub(crate) fn new(state: &'a ApiState, subscribe: Option<&'a Subscribe>) -> Self {
        Self {
            state,
            subscribe,
            pending: HashMap::new(),
            observed: None,
            used: Mutex::new(HashMap::new()),
            clients: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn with_pending(
        state: &'a ApiState,
        subscribe: &'a Subscribe,
        pending: &[(i32, crate::store::PendingDownload)],
    ) -> Self {
        let targets = pending
            .iter()
            .map(|(_, item)| (item.torrent.enclosure.clone(), item.downloader_id))
            .collect();
        Self {
            state,
            subscribe: Some(subscribe),
            pending: targets,
            observed: None,
            used: Mutex::new(HashMap::new()),
            clients: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn with_observed_pending(
        state: &'a ApiState,
        subscribe: &'a Subscribe,
        observed: &'a HashMap<String, store::ObservedPending>,
    ) -> Self {
        let mut routed = Self::new(state, Some(subscribe));
        routed.pending = observed
            .iter()
            .map(|(enc, row)| (enc.clone(), row.pending.downloader_id))
            .collect();
        routed.observed = Some(observed);
        routed
    }

    fn collection_is_current(
        &self,
        torrent: &Torrent,
        client: &dyn Downloader,
    ) -> Result<bool, DownloaderError> {
        let Some(observed) = self.observed else {
            return Ok(true);
        };
        let (Some(subscribe), Some(row)) = (self.subscribe, observed.get(&torrent.enclosure))
        else {
            return Ok(false);
        };
        if !crate::download_service::client_matches_expected_endpoint(
            client,
            row.endpoint.as_deref(),
        ) {
            return Ok(false);
        }
        self.state
            .store
            .observed_pending_is_current(subscribe.id, row)
            .map_err(error)
    }

    fn observed_hash(&self, torrent: &Torrent) -> Option<&str> {
        self.observed?.get(&torrent.enclosure)?.info_hash.as_deref()
    }

    fn collect_confirmed_pending(
        &self,
        torrent: &Torrent,
        client: &dyn Downloader,
        endpoint: &str,
    ) -> Result<(Vec<std::path::PathBuf>, bool), DownloaderError> {
        let Some((subscribe, row)) = self
            .subscribe
            .zip(self.observed.and_then(|rows| rows.get(&torrent.enclosure)))
        else {
            return Ok((Vec::new(), false));
        };
        let Some((owner, hash)) = row.operation_id.as_deref().zip(row.info_hash.as_deref()) else {
            return Ok((Vec::new(), false));
        };
        let store = &self.state.store;
        let Some(op) = store
            .get_download_operation(owner)
            .map_err(error)?
            .filter(|op| {
                op.state == store::DownloadOperationState::Submitted
                    && op.downloader_retired_at.is_none()
                    && op.subscribe_id == Some(subscribe.id)
                    && op.enclosure == torrent.enclosure
                    && op.downloader_id == row.pending.downloader_id
                    && op.endpoint_fingerprint.as_deref() == Some(endpoint)
                    && op.info_hash.as_deref() == Some(hash)
            })
        else {
            return Ok((Vec::new(), false));
        };
        let reused_qbit_owner = op.qbit_reused_owner_for_collection();
        let result = client.collectable_files_for_confirmed_task(
            torrent,
            &downloader::SelectionTarget {
                hash,
                task_instance_id: op.task_instance_id.as_deref(),
                session_id: op.session_id.as_deref(),
                ownership_tag: Some(reused_qbit_owner.as_deref().unwrap_or(&op.ownership_tag)),
            },
        )?;
        if store
            .get_download_operation(owner)
            .map_err(error)?
            .is_some_and(|current| current.revision == op.revision)
        {
            Ok(result)
        } else {
            Ok((Vec::new(), false))
        }
    }

    pub(crate) fn record_submitted_route(
        &self,
        enclosure: &str,
        downloader_id: Option<DownloaderId>,
    ) {
        self.used
            .lock()
            .insert(enclosure.to_string(), downloader_id);
    }

    pub(crate) fn imported_destinations(
        &self,
    ) -> Result<Vec<subscribe::collection_destinations::DestinationMapping>, DownloaderError> {
        let Some(subscribe) = self.subscribe else {
            return Ok(Vec::new());
        };
        let store = self.state.store.clone();
        let media = store
            .get_media(subscribe.media_id)
            .map_err(error)?
            .ok_or_else(|| error("Media not found"))?;
        let library_id = subscribe.library_id.map(|id| id.to_string());
        // The transfer root still decides *where* a new file lands and guards a
        // Library that is being deleted; the sources are the target Library's
        // recorded files, never the files whose path happens to match. A root
        // rename cannot retarget a delivery this way.
        let _ =
            crate::directory::transfer_plan_for_library(&store, media.kind, library_id.as_deref())
                .map_err(error)?;
        let target_library = match subscribe.library_id {
            Some(id) => id,
            None => store
                .default_library(media.kind)
                .map_err(error)?
                .ok_or_else(|| error("target Library not found"))?
                .id
                .parse::<domain::LibraryId>()
                .map_err(error)?,
        };
        let mut sources = Vec::new();
        for coverage in store
            .file_coverage_in_library(
                target_library,
                Some(subscribe.media_id),
                crate::store::FileReadScope::AllRecorded,
            )
            .map_err(error)?
        {
            append_coverage_destinations(&store, &coverage, &mut sources)?;
        }
        Ok(sources)
    }

    fn client_for(&self, torrent: &Torrent) -> Result<Arc<dyn Downloader>, DownloaderError> {
        let id = self
            .pending
            .get(&torrent.enclosure)
            .copied()
            .or_else(|| self.used.lock().get(&torrent.enclosure).copied())
            .unwrap_or(None);
        if let Some(client) = self.clients.lock().get(&id) {
            return Ok(client.clone());
        }
        let client = if self.observed.is_some() {
            frozen_client_for_id(self.state, id)?
        } else {
            client_for_id(self.state, id)?
        };
        self.clients.lock().insert(id, client.clone());
        Ok(client)
    }
}

fn append_coverage_destinations(
    store: &crate::Store,
    coverage: &domain::FileCoverage,
    sources: &mut Vec<subscribe::collection_destinations::DestinationMapping>,
) -> Result<(), DownloaderError> {
    let path = coverage.file.path.as_path();
    let Some(source) = coverage.file.source_path.as_deref() else {
        return Ok(());
    };
    let mut file_quality = release::parse(
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default(),
    );
    if coverage.file.resolution.is_some() {
        file_quality.resolution = coverage.file.resolution.clone();
    }
    if coverage.file.codec.is_some() {
        file_quality.codec = coverage.file.codec.clone();
    }
    if coverage.file.hdr.is_some() {
        file_quality.hdr = coverage.file.hdr.clone();
    }
    let transfer_pending = store
        .transfer_pending(coverage.file.path.to_string_lossy().as_ref())
        .map_err(error)?;
    for unit in &coverage.units {
        let mut slots = Vec::new();
        if let Some((from, to)) = file_quality.episode_span() {
            for ep in from..=to {
                slots.push((file_quality.season, Some(ep)));
            }
        }
        if slots.is_empty() {
            slots.push(match unit.episode_coordinates() {
                Some((season, episode)) => (Some(season), Some(episode)),
                None => (None, None),
            });
        }
        let mut mapping =
            subscribe::collection_destinations::DestinationMapping::with_slots_and_quality(
                source.to_string_lossy().into_owned(),
                path,
                slots,
                Some(file_quality.clone()),
            );
        mapping.transfer_pending = transfer_pending;
        sources.push(mapping);
    }
    Ok(())
}

impl Downloader for RoutedDownloader<'_> {
    fn remember_identity(&self, torrent: &Torrent, hash: &str) -> Result<(), DownloaderError> {
        self.client_for(torrent)?.remember_identity(torrent, hash)
    }

    fn submit_verified(
        &self,
        payload: &downloader::SubmitPayload,
        options: &downloader::SubmitOptions,
    ) -> Result<downloader::ClientSubmitResult, DownloaderError> {
        client_for_id(self.state, None)?.submit_verified(payload, options)
    }

    fn query_task_status(
        &self,
        info_hash: &str,
        ownership_tag: &str,
    ) -> Result<downloader::ClientTaskQuery, DownloaderError> {
        client_for_id(self.state, None)?.query_task_status(info_hash, ownership_tag)
    }

    fn supports_labels(&self) -> bool {
        client_for_id(self.state, None).is_ok_and(|c| c.supports_labels())
    }

    fn submitted_task_instance_id(&self, info_hash: &str, ownership_tag: &str) -> Option<String> {
        client_for_id(self.state, None)
            .ok()
            .and_then(|c| c.submitted_task_instance_id(info_hash, ownership_tag))
    }

    fn delete_task_instance(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        session_id: Option<&str>,
        delete_files: bool,
    ) -> Result<(), DownloaderError> {
        client_for_id(self.state, None)?.delete_task_instance(
            info_hash,
            task_instance_id,
            session_id,
            delete_files,
        )
    }

    fn completed_files(
        &self,
        torrent: &Torrent,
    ) -> Result<Vec<std::path::PathBuf>, DownloaderError> {
        // Keep source identities visible to collection. Persisted destinations
        // deduplicate video writes there and identify the matching sidecars.
        self.client_for(torrent)?.completed_files(torrent)
    }

    fn is_claimed(&self, torrent: &Torrent) -> Result<bool, DownloaderError> {
        let client = self.client_for(torrent)?;
        match self.observed_hash(torrent) {
            Some(hash) => client.is_claimed_by_hash(torrent, hash),
            None => client.is_claimed(torrent),
        }
    }

    fn collectable_files(
        &self,
        torrent: &Torrent,
    ) -> Result<(Vec<std::path::PathBuf>, bool), DownloaderError> {
        let client = self.client_for(torrent)?;
        if !self.collection_is_current(torrent, client.as_ref())? {
            return Ok((Vec::new(), false));
        }
        let files = if self.observed.is_some()
            && let Some(endpoint) = client.endpoint()
            && (endpoint.starts_with("transmission|") || endpoint.starts_with("qbittorrent|"))
        {
            self.collect_confirmed_pending(torrent, client.as_ref(), &endpoint)
        } else {
            match self.observed_hash(torrent) {
                Some(hash) => client.collectable_files_by_hash(torrent, hash),
                None => client.collectable_files(torrent),
            }
        };
        if self.collection_is_current(torrent, client.as_ref())? {
            files
        } else {
            tracing::info!(torrent = %torrent.title, "待处理下载已替换，跳过旧的收集结果");
            Ok((Vec::new(), false))
        }
    }

    fn remove(&self, torrent: &Torrent, delete_files: bool) -> Result<(), DownloaderError> {
        self.client_for(torrent)?.remove(torrent, delete_files)
    }

    fn remove_owned(&self, torrent: &Torrent, delete_files: bool) -> Result<(), DownloaderError> {
        self.client_for(torrent)?
            .remove_owned(torrent, delete_files)
    }

    fn owned_identity(&self, torrent: &Torrent) -> Result<Option<String>, DownloaderError> {
        self.client_for(torrent)?.owned_identity(torrent)
    }

    fn endpoint(&self) -> Option<String> {
        // Route-specific clients differ per Torrent; report the default route.
        match client_for_id(self.state, None) {
            Ok(client) => client.endpoint(),
            Err(error) => {
                tracing::error!(%error, "无法解析默认下载器端点");
                None
            }
        }
    }

    fn task_files_by_hash(
        &self,
        info_hash: &str,
    ) -> Result<Option<downloader::TaskFileSet>, DownloaderError> {
        client_for_id(self.state, None)?.task_files_by_hash(info_hash)
    }

    fn task_files_by_instance(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        session_id: Option<&str>,
    ) -> Result<Option<downloader::TaskFileSet>, DownloaderError> {
        client_for_id(self.state, None)?.task_files_by_instance(
            info_hash,
            task_instance_id,
            session_id,
        )
    }

    fn pause_task_instance(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        session_id: Option<&str>,
    ) -> Result<(), DownloaderError> {
        client_for_id(self.state, None)?.pause_task_instance(
            info_hash,
            task_instance_id,
            session_id,
        )
    }

    fn resume_task_instance(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        session_id: Option<&str>,
    ) -> Result<(), DownloaderError> {
        client_for_id(self.state, None)?.resume_task_instance(
            info_hash,
            task_instance_id,
            session_id,
        )
    }

    fn set_task_tags(&self, info_hash: &str, tags: &[String]) -> Result<(), DownloaderError> {
        client_for_id(self.state, None)?.set_task_tags(info_hash, tags)
    }

    fn set_task_tags_instance(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        session_id: Option<&str>,
        tags: &[String],
    ) -> Result<(), DownloaderError> {
        client_for_id(self.state, None)?.set_task_tags_instance(
            info_hash,
            task_instance_id,
            session_id,
            tags,
        )
    }

    fn set_task_category(&self, info_hash: &str, category: &str) -> Result<(), DownloaderError> {
        client_for_id(self.state, None)?.set_task_category(info_hash, category)
    }

    fn set_task_limits(
        &self,
        info_hash: &str,
        upload_limit: Option<u64>,
        download_limit: Option<u64>,
    ) -> Result<(), DownloaderError> {
        client_for_id(self.state, None)?.set_task_limits(info_hash, upload_limit, download_limit)
    }

    fn set_task_limits_instance(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        session_id: Option<&str>,
        upload_limit: Option<u64>,
        download_limit: Option<u64>,
    ) -> Result<(), DownloaderError> {
        client_for_id(self.state, None)?.set_task_limits_instance(
            info_hash,
            task_instance_id,
            session_id,
            upload_limit,
            download_limit,
        )
    }

    fn ensure_task_instance_labels(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        session_id: Option<&str>,
        required_labels: &[String],
    ) -> Result<(), DownloaderError> {
        client_for_id(self.state, None)?.ensure_task_instance_labels(
            info_hash,
            task_instance_id,
            session_id,
            required_labels,
        )
    }

    fn disk_free_space_for_submit(
        &self,
        save_path: Option<&str>,
        category: Option<&str>,
    ) -> Result<Vec<downloader::DiskSpaceInfo>, DownloaderError> {
        client_for_id(self.state, None)?.disk_free_space_for_submit(save_path, category)
    }

    fn disk_free_space(&self) -> Result<downloader::DiskSpaceInfo, DownloaderError> {
        client_for_id(self.state, None)?.disk_free_space()
    }
}

#[cfg(test)]
#[path = "delivery_tests.rs"]
mod tests;
