//! Public Transfer completion rejects stale Subscribe and Library observations.
use super::support::*;
use axum::http::StatusCode;
use downloader::{Downloader, DownloaderError};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

struct CompletionDownloader {
    observed: Arc<AtomicBool>,
}
impl Downloader for CompletionDownloader {
    fn submit_verified(
        &self,
        payload: &downloader::SubmitPayload,
        _options: &downloader::SubmitOptions,
    ) -> Result<downloader::ClientSubmitResult, DownloaderError> {
        Ok(downloader::ClientSubmitResult::Added {
            already_owned: false,
            info_hash: payload.info_hash().to_string(),
            receipt: None,
        })
    }
    fn completed_files(&self, _: &domain::Torrent) -> Result<Vec<PathBuf>, DownloaderError> {
        self.observed.store(true, Ordering::Release);
        Ok(Vec::new())
    }
}

struct CompletionFileRead {
    observed: Arc<AtomicBool>,
    blocked: AtomicBool,
    path: PathBuf,
    gate: Arc<Gate>,
}
impl api::file_stat_read::FileStatRead for CompletionFileRead {
    fn read_nfo(&self, path: &Path) -> Option<library::NfoMeta> {
        library::read_nfo(path)
    }
    fn metadata(&self, path: &Path) -> std::io::Result<std::fs::Metadata> {
        let result = std::fs::metadata(path);
        // Capture a successful result before the concurrent mutation. The
        // Library snapshot, not a second stat after completion, must fence it.
        if path == self.path
            && self.observed.load(Ordering::Acquire)
            && !self.blocked.swap(true, Ordering::AcqRel)
        {
            self.gate.block();
        }
        result
    }
}

#[test]
fn transfer_completion_observation_does_not_overwrite_pause() {
    assert_stale_completion_rejected(false);
}

#[test]
fn transfer_completion_does_not_publish_after_library_ledger_changes() {
    assert_stale_completion_rejected(true);
}

fn assert_stale_completion_rejected(remove_ledger: bool) {
    let observed = Arc::new(AtomicBool::new(false));
    let gate = Arc::new(Gate::default());
    let mut fixture = Fixture::new(Arc::new(CompletionDownloader {
        observed: observed.clone(),
    }));
    let path = fixture.root.join("The.Matrix.1999.mkv");
    std::fs::write(&path, b"complete local Library fixture").unwrap();
    let file = store::test_support::publish_fixture_file(
        &fixture.state.store(),
        &store::test_support::FixtureFile {
            media_id: fixture.media,
            path: path.display().to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    fixture.pending();
    fixture.state = fixture
        .state
        .with_file_stat_read(Arc::new(CompletionFileRead {
            observed,
            blocked: AtomicBool::new(false),
            path,
            gate: gate.clone(),
        }));
    let _release = ReleaseOnDrop(gate.clone());
    runtime().block_on(async {
        let state = fixture.state.clone();
        let id = fixture.subscribe;
        let transfer = tokio::task::spawn_blocking(move || api::worker::transfer_one(&state, id));
        gate.entered().await;
        let store = fixture.state.store();
        if remove_ledger {
            assert_eq!(
                store
                    .delete_files(file.library_id, &[file.file_id])
                    .unwrap(),
                1
            );
            assert!(
                file.path.is_file(),
                "the prior file observation still reports present"
            );
        } else {
            let (status, body) = tokio::time::timeout(
                POSITIVE_SLO,
                fixture.request(
                    "PATCH",
                    &format!("/api/v1/subscriptions/{id}"),
                    json!({"tracking_state": "paused"}),
                ),
            )
            .await
            .expect("completion disk observation must release Subscribe guard");
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        gate.release();
        transfer.await.unwrap().unwrap();
        assert_eq!(
            store.get_subscribe(id).unwrap().unwrap().tracking_state,
            if remove_ledger { "active" } else { "paused" },
            "an observation taken before this mutation cannot publish completion"
        );
        assert!(
            store
                .get_setting(&format!("subscribe.completed:{id}"))
                .unwrap()
                .is_none(),
            "stale completion must not publish a completion notice marker"
        );
    });
}
