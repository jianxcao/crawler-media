use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::StatusCode;
use serde_json::json;
use tower::ServiceExt;

use super::{ControllableFingerprint, common, seed_tv_library_and_episodes, test_state};

static MARKER_READS: AtomicUsize = AtomicUsize::new(0);
static DURATION_READS: AtomicUsize = AtomicUsize::new(0);

fn observe_library_sql(event: rusqlite::trace::TraceEvent<'_>) {
    if let rusqlite::trace::TraceEvent::Stmt(_, sql) = event {
        if sql.contains("FROM file_markers") {
            MARKER_READS.fetch_add(1, Ordering::SeqCst);
        }
        if sql.contains("FROM file_details") {
            DURATION_READS.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[tokio::test]
async fn local_season_detect_skips_cloud_marker_and_duration_queries() {
    let episodes: Vec<u32> = (1..=12).collect();
    for mode in ["recapture", "reuse_valid"] {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let fp = ControllableFingerprint::fast();
        let state = test_state(dir.path(), fp)
            .with_library_read_pool_size(NonZeroUsize::new(1).unwrap())
            .unwrap();
        let (lib_id, media_id, ep_ids, _) =
            seed_tv_library_and_episodes(&state.store(), dir.path(), &episodes, false);
        assert_eq!(ep_ids.len(), 12);

        MARKER_READS.store(0, Ordering::SeqCst);
        DURATION_READS.store(0, Ordering::SeqCst);
        state
            .store()
            .with_read(store::Db::Library, |conn| {
                conn.trace_v2(
                    rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT,
                    Some(observe_library_sql),
                );
                Ok(())
            })
            .unwrap();

        let app = api::router(state.clone());
        let resp = app
            .oneshot(common::request(
                "POST",
                &format!("/api/v1/libraries/{lib_id}/items/{media_id}/markers/detect"),
                Some("management-secret"),
                json!({ "season": 1, "mode": mode }),
            ))
            .await
            .unwrap();
        let status = resp.status();
        let data = common::json_data(resp).await;

        state
            .store()
            .with_read(store::Db::Library, |conn| {
                conn.trace_v2(rusqlite::trace::TraceEventCodes::empty(), None);
                Ok(())
            })
            .unwrap();

        assert_eq!(status, StatusCode::OK, "mode={mode} body={data}");
        assert_eq!(data["queued"], true, "mode={mode} body={data}");
        assert_eq!(data["job"]["total"], 12, "mode={mode} body={data}");
        assert_eq!(
            (
                MARKER_READS.load(Ordering::SeqCst),
                DURATION_READS.load(Ordering::SeqCst),
            ),
            (0, 0),
            "mode={mode}: local season detect must not run cloud marker/duration preparation queries"
        );
    }
}
