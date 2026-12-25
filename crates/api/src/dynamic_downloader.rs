//! Runtime-resolved Downloader proxy.
//!
//! The selected Downloader is configuration, not process identity: users may
//! edit or switch the default without restarting the API. This proxy resolves
//! the current effective config before each operation and caches the connected
//! client until that config changes.

use std::path::Path;
use std::sync::Arc;

use domain::Torrent;
use downloader::{
    Downloader, DownloaderError, MemoryDownloader, QbitDownloader, TransmissionDownloader,
};
use parking_lot::Mutex;

use crate::Store;
use crate::runtime_downloader::{
    ChosenDownloader, DownloaderEnv, choose_downloader, choose_downloader_from_default_row,
};

type CachedClient = Option<(ChosenDownloader, Arc<dyn Downloader>)>;

pub struct DynamicDownloader {
    store: Arc<Store>,
    env: DownloaderEnv,
    memory: Arc<MemoryDownloader>,
    cached: Mutex<CachedClient>,
}

impl DynamicDownloader {
    pub fn new(store: Arc<Store>, env: DownloaderEnv, data_dir: &Path) -> Self {
        Self {
            store,
            env,
            memory: Arc::new(MemoryDownloader::new(data_dir.join("stage"))),
            cached: Mutex::new(None),
        }
    }

    pub(crate) fn env(&self) -> &DownloaderEnv {
        &self.env
    }

    pub(crate) fn connect_for_default_row(
        &self,
        default_row: Option<store::DownloaderRow>,
    ) -> Result<Arc<dyn Downloader>, DownloaderError> {
        let chosen = choose_downloader_from_default_row(default_row, &self.env)
            .map_err(|error| DownloaderError::Message(error.to_string()))?;
        self.client_for_chosen(chosen)
    }

    fn client(&self) -> Result<Arc<dyn Downloader>, DownloaderError> {
        let chosen = choose_downloader(self.store.as_ref(), &self.env)
            .map_err(|error| DownloaderError::Message(error.to_string()))?;
        self.client_for_chosen(chosen)
    }

    fn client_for_chosen(
        &self,
        chosen: ChosenDownloader,
    ) -> Result<Arc<dyn Downloader>, DownloaderError> {
        if let Some((cached_config, client)) = self.cached.lock().as_ref()
            && cached_config == &chosen
        {
            return Ok(client.clone());
        }
        let client = connect_chosen(&chosen, self.memory.clone())?;
        *self.cached.lock() = Some((chosen, client.clone()));
        Ok(client)
    }
}

/// Connect one concrete runtime config. Explicitly selected downloaders use
/// this path too; connection failures are returned rather than silently
/// pretending the in-memory fallback accepted the task.
pub fn connect_chosen(
    chosen: &ChosenDownloader,
    memory: Arc<MemoryDownloader>,
) -> Result<Arc<dyn Downloader>, DownloaderError> {
    match chosen {
        ChosenDownloader::Qbittorrent(config) => QbitDownloader::connect(config.clone())
            .map(|client| Arc::new(client) as Arc<dyn Downloader>),
        ChosenDownloader::Transmission(config) => TransmissionDownloader::connect(config.clone())
            .map(|client| Arc::new(client) as Arc<dyn Downloader>),
        ChosenDownloader::Memory => Ok(memory),
        ChosenDownloader::Unavailable => Err(DownloaderError::Message(
            "Downloader 配置不可用，未接受下载".into(),
        )),
    }
}

macro_rules! delegate {
    ($self:ident, $method:ident ( $($arg:expr),* )) => {{
        $self.client()?.$method($($arg),*)
    }};
}

impl Downloader for DynamicDownloader {
    fn remember_identity(&self, torrent: &Torrent, hash: &str) -> Result<(), DownloaderError> {
        delegate!(self, remember_identity(torrent, hash))
    }

    fn select_files(
        &self,
        target: &downloader::SelectionTarget<'_>,
        keep: &dyn Fn(&str) -> bool,
        still_current: &dyn Fn() -> bool,
    ) -> Result<Option<usize>, DownloaderError> {
        delegate!(self, select_files(target, keep, still_current))
    }

    fn submit_verified(
        &self,
        payload: &downloader::SubmitPayload,
        options: &downloader::SubmitOptions,
    ) -> Result<downloader::ClientSubmitResult, DownloaderError> {
        delegate!(self, submit_verified(payload, options))
    }

    fn query_task_status(
        &self,
        info_hash: &str,
        ownership_tag: &str,
    ) -> Result<downloader::ClientTaskQuery, DownloaderError> {
        delegate!(self, query_task_status(info_hash, ownership_tag))
    }

    fn supports_labels(&self) -> bool {
        self.client().is_ok_and(|c| c.supports_labels())
    }

    fn completed_files(
        &self,
        torrent: &Torrent,
    ) -> Result<Vec<std::path::PathBuf>, DownloaderError> {
        delegate!(self, completed_files(torrent))
    }

    fn is_claimed(&self, torrent: &Torrent) -> Result<bool, DownloaderError> {
        delegate!(self, is_claimed(torrent))
    }

    fn collectable_files(
        &self,
        torrent: &Torrent,
    ) -> Result<(Vec<std::path::PathBuf>, bool), DownloaderError> {
        delegate!(self, collectable_files(torrent))
    }

    fn uploaded_by_category(&self, category: &str) -> Result<u64, DownloaderError> {
        delegate!(self, uploaded_by_category(category))
    }

    fn remove(&self, torrent: &Torrent, delete_files: bool) -> Result<(), DownloaderError> {
        delegate!(self, remove(torrent, delete_files))
    }

    fn remove_owned(&self, torrent: &Torrent, delete_files: bool) -> Result<(), DownloaderError> {
        delegate!(self, remove_owned(torrent, delete_files))
    }

    fn owned_identity(&self, torrent: &Torrent) -> Result<Option<String>, DownloaderError> {
        delegate!(self, owned_identity(torrent))
    }

    fn endpoint(&self) -> Option<String> {
        // Report the endpoint of the client actually selected right now: this
        // carries the startup-parsed configuration, including secret files.
        match self.client() {
            Ok(client) => client.endpoint(),
            Err(error) => {
                tracing::error!(%error, "无法解析当前下载器端点");
                None
            }
        }
    }

    fn snapshot_client(&self) -> Result<Option<Arc<dyn Downloader>>, DownloaderError> {
        self.client().map(Some)
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn delete_task(&self, info_hash: &str, delete_files: bool) -> Result<(), DownloaderError> {
        delegate!(self, delete_task(info_hash, delete_files))
    }

    fn submitted_task_instance_id(&self, info_hash: &str, ownership_tag: &str) -> Option<String> {
        self.client()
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
        delegate!(
            self,
            delete_task_instance(info_hash, task_instance_id, session_id, delete_files)
        )
    }

    fn pause_task(&self, info_hash: &str) -> Result<(), DownloaderError> {
        delegate!(self, pause_task(info_hash))
    }

    fn pause_task_instance(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        session_id: Option<&str>,
    ) -> Result<(), DownloaderError> {
        delegate!(
            self,
            pause_task_instance(info_hash, task_instance_id, session_id)
        )
    }

    fn resume_task(&self, info_hash: &str) -> Result<(), DownloaderError> {
        delegate!(self, resume_task(info_hash))
    }

    fn resume_task_instance(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        session_id: Option<&str>,
    ) -> Result<(), DownloaderError> {
        delegate!(
            self,
            resume_task_instance(info_hash, task_instance_id, session_id)
        )
    }

    fn get_speed_limits(&self) -> Result<(u64, u64), DownloaderError> {
        delegate!(self, get_speed_limits())
    }

    fn set_speed_limits(
        &self,
        download_limit: u64,
        upload_limit: u64,
    ) -> Result<(), DownloaderError> {
        delegate!(self, set_speed_limits(download_limit, upload_limit))
    }

    fn task_snapshots(&self) -> Result<Vec<downloader::TaskSnapshot>, DownloaderError> {
        delegate!(self, task_snapshots())
    }

    fn task_files_by_hash(
        &self,
        info_hash: &str,
    ) -> Result<Option<downloader::TaskFileSet>, DownloaderError> {
        delegate!(self, task_files_by_hash(info_hash))
    }

    fn task_files_by_instance(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        session_id: Option<&str>,
    ) -> Result<Option<downloader::TaskFileSet>, DownloaderError> {
        delegate!(
            self,
            task_files_by_instance(info_hash, task_instance_id, session_id)
        )
    }

    fn set_task_tags(&self, info_hash: &str, tags: &[String]) -> Result<(), DownloaderError> {
        delegate!(self, set_task_tags(info_hash, tags))
    }

    fn set_task_tags_instance(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        session_id: Option<&str>,
        tags: &[String],
    ) -> Result<(), DownloaderError> {
        delegate!(
            self,
            set_task_tags_instance(info_hash, task_instance_id, session_id, tags)
        )
    }

    fn set_task_category(&self, info_hash: &str, category: &str) -> Result<(), DownloaderError> {
        delegate!(self, set_task_category(info_hash, category))
    }

    fn set_task_limits(
        &self,
        info_hash: &str,
        upload_limit: Option<u64>,
        download_limit: Option<u64>,
    ) -> Result<(), DownloaderError> {
        delegate!(
            self,
            set_task_limits(info_hash, upload_limit, download_limit)
        )
    }

    fn set_task_limits_instance(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        session_id: Option<&str>,
        upload_limit: Option<u64>,
        download_limit: Option<u64>,
    ) -> Result<(), DownloaderError> {
        delegate!(
            self,
            set_task_limits_instance(
                info_hash,
                task_instance_id,
                session_id,
                upload_limit,
                download_limit
            )
        )
    }

    fn ensure_task_instance_labels(
        &self,
        info_hash: &str,
        task_instance_id: &str,
        session_id: Option<&str>,
        required_labels: &[String],
    ) -> Result<(), DownloaderError> {
        delegate!(
            self,
            ensure_task_instance_labels(info_hash, task_instance_id, session_id, required_labels)
        )
    }

    fn disk_free_space_for_submit(
        &self,
        save_path: Option<&str>,
        category: Option<&str>,
    ) -> Result<Vec<downloader::DiskSpaceInfo>, DownloaderError> {
        delegate!(self, disk_free_space_for_submit(save_path, category))
    }

    fn disk_free_space(&self) -> Result<downloader::DiskSpaceInfo, DownloaderError> {
        delegate!(self, disk_free_space())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dynamic_downloader_rejects_submit_without_configured_downloader() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(tmp.path().join("data")).unwrap());
        let dynamic = DynamicDownloader::new(store, DownloaderEnv::default(), tmp.path());

        let payload = downloader::SubmitPayload::Magnet {
            uri: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into(),
            info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
        };
        let opts = downloader::SubmitOptions {
            ownership_tag: "cm-op:test".into(),
            save_path: Some("/custom/path".into()),
            ..Default::default()
        };

        assert!(
            dynamic.submit_verified(&payload, &opts).is_err(),
            "未配置生产 Downloader 时不得写入内存暂存"
        );
        assert!(dynamic.memory.destinations().is_empty());
    }
}
