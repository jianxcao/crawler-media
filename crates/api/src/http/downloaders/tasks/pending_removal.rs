use domain::{DownloaderId, SubscribeId};
use downloader::{Downloader, DownloaderError};
use store::{DownloadOperationRecord, ObservedPending};

use super::DownloaderWorkError;
use crate::http::subscriptions::TaskDeletionSnapshot;
use crate::management::ApiState;

pub(super) struct RemovalTarget {
    pub subscribe_id: SubscribeId,
    pub row: ObservedPending,
    operation: DownloadOperationRecord,
}

pub(super) enum CaptureError {
    InvalidId,
    Stale,
    Store(store::StoreError),
}

impl RemovalTarget {
    /// Called in a single read snapshot before resolving the frozen client.
    pub(super) fn capture(store: &crate::Store, task_id: &str) -> Result<Self, CaptureError> {
        let (subscribe_id, operation_id) =
            super::parse_task_id(task_id).ok_or(CaptureError::InvalidId)?;
        let row = store
            .observe_confirmed_pending_operation(subscribe_id, operation_id)
            .map_err(CaptureError::Store)?
            .ok_or(CaptureError::Stale)?;
        let operation = store
            .get_download_operation(operation_id)
            .map_err(CaptureError::Store)?
            .ok_or(CaptureError::Stale)?;
        Ok(Self {
            subscribe_id,
            row,
            operation,
        })
    }

    pub(super) fn ensure_current(&self, state: &ApiState) -> Result<(), DownloaderWorkError> {
        let current =
            crate::http::store_wait::with_store_read(state, &[store::Db::Subscribe], |store| {
                store.observed_pending_action_is_current(self.subscribe_id, &self.row)
            })
            .map_err(DownloaderWorkError::Admission)?
            .map_err(|error| {
                tracing::error!(%error, "检查任务归属失败");
                DownloaderWorkError::Operation("检查任务归属失败".into())
            })?;
        if !current || state.subscribe_is_deleting(self.subscribe_id) {
            return Err(DownloaderWorkError::StaleTask);
        }
        Ok(())
    }

    pub(super) fn remove(
        &self,
        state: &ApiState,
        dl_id: DownloaderId,
        client: &dyn Downloader,
        delete_files: bool,
    ) -> Result<TaskDeletionSnapshot, DownloaderWorkError> {
        self.ensure_current(state)?;
        let endpoint = client.endpoint();
        if self.row.pending.downloader_id.is_some_and(|id| id != dl_id)
            || endpoint != self.row.endpoint
        {
            return Err(DownloaderWorkError::StaleTask);
        }
        let torrent = &self.row.pending.torrent;
        let hash = self.row.info_hash.as_deref();
        let enclosure = [(self.subscribe_id, torrent.enclosure.as_str())];
        let mut snapshot = crate::http::subscriptions::capture_task_deletion_snapshot(
            &state.store,
            dl_id,
            hash,
            endpoint.as_deref(),
            if hash.is_some() { &[] } else { &enclosure },
        )
        .map_err(DownloaderError::Message)?;
        let verify = || -> Result<RemoteRemoval, DownloaderError> {
            match (hash, endpoint.as_deref()) {
                (Some(hash), Some(_)) => Self::prove_effect(client, &self.operation, hash),
                (None, Some(_)) => Err(downloader::unproven("missing confirmed task hash")),
                // An explicitly injected in-process client has no endpoint,
                // but still uses only the exact confirmed Torrent.
                (_, None) => Ok(RemoteRemoval::OwnedTorrent),
            }
        };
        let remote = verify()?;
        scope_snapshot(&mut snapshot, endpoint.as_deref(), &self.operation, &remote);
        if let Some(hash) = hash
            && remote != RemoteRemoval::Absent
        {
            self.ensure_current(state)?;
            let tags = snapshot
                .owned_records
                .iter()
                .map(|own| own.ownership_tag.as_str())
                .collect();
            snapshot.boost_facts =
                crate::download_service::task_delete_boost::stage_boost_tasks_before_delete(
                    state,
                    client,
                    dl_id,
                    hash,
                    delete_files,
                    crate::job_loop::unix_now(),
                    Some(&tags),
                )?;
            if !snapshot.boost_facts.is_empty() && verify()? != remote {
                return Err(
                    downloader::unproven("remote task changed while preparing removal").into(),
                );
            }
        }
        self.ensure_current(state)?;
        match remote {
            RemoteRemoval::Instance { hash, id, session } => {
                client.delete_task_instance(&hash, &id, Some(&session), delete_files)?;
            }
            RemoteRemoval::Hash(hash) => client.delete_task(&hash, delete_files)?,
            RemoteRemoval::OwnedTorrent => client.remove_owned(torrent, delete_files)?,
            RemoteRemoval::Absent => {}
        }
        Ok(snapshot)
    }

    fn prove_effect(
        client: &dyn Downloader,
        op: &DownloadOperationRecord,
        hash: &str,
    ) -> Result<RemoteRemoval, DownloaderError> {
        let live = client.query_task_status(hash, &op.ownership_tag)?;
        if !live.exists {
            return Ok(RemoteRemoval::Absent);
        }
        if !live
            .info_hash
            .as_deref()
            .is_some_and(|value| value.eq_ignore_ascii_case(hash))
        {
            return Err(downloader::unproven(
                "remote task hash changed before removal",
            ));
        }
        if let (Some(id), Some(session)) = (&op.task_instance_id, &op.session_id) {
            if live.task_instance_id.as_ref() != Some(id)
                || live.session_id.as_ref() != Some(session)
            {
                return Err(downloader::unproven(
                    "remote task instance changed before removal",
                ));
            }
        } else if !live.owned_by_tag {
            // The current caller has no evidence of which task generation was
            // reused. Another same-hash task's label can never stand in for it.
            return Err(downloader::unproven(
                "remote task no longer proves the observed operation",
            ));
        }
        RemoteRemoval::for_live(
            hash,
            live,
            is_transmission(op.endpoint_fingerprint.as_deref()),
        )
    }
}

fn is_transmission(endpoint: Option<&str>) -> bool {
    endpoint.is_some_and(|endpoint| endpoint.starts_with("transmission|"))
}

fn scope_snapshot(
    snapshot: &mut TaskDeletionSnapshot,
    endpoint: Option<&str>,
    operation: &DownloadOperationRecord,
    remote: &RemoteRemoval,
) {
    let matches = |saved_endpoint: Option<&str>,
                   session_id: Option<&str>,
                   task_id: Option<&str>,
                   owner: &str| {
        saved_endpoint == endpoint
            && match remote {
                RemoteRemoval::Instance { id, session, .. } => {
                    operation.operation_id == owner
                        || (task_id == Some(id.as_str()) && session_id == Some(session.as_str()))
                }
                RemoteRemoval::Absent => operation.operation_id == owner,
                _ => true,
            }
    };
    snapshot.owned_records.retain(|own| {
        matches(
            own.endpoint_fingerprint.as_deref(),
            own.session_id.as_deref(),
            own.task_instance_id.as_deref(),
            &own.operation_id,
        )
    });
    snapshot.piggybacked_ops.retain(|op| {
        matches(
            op.endpoint_fingerprint.as_deref(),
            op.session_id.as_deref(),
            op.task_instance_id.as_deref(),
            &op.operation_id,
        )
    });
}

#[derive(PartialEq, Eq)]
enum RemoteRemoval {
    Instance {
        hash: String,
        id: String,
        session: String,
    },
    Hash(String),
    OwnedTorrent,
    Absent,
}

impl RemoteRemoval {
    fn for_live(
        hash: &str,
        query: downloader::ClientTaskQuery,
        requires_instance: bool,
    ) -> Result<Self, DownloaderError> {
        match (query.task_instance_id, query.session_id) {
            (Some(id), Some(session))
                if !requires_instance
                    || (id.parse::<i64>().is_ok_and(|id| id > 0) && !session.trim().is_empty()) =>
            {
                Ok(Self::Instance {
                    hash: hash.into(),
                    id,
                    session,
                })
            }
            _ if requires_instance => Err(downloader::unproven(
                "Transmission task removal requires a live instance ID and session",
            )),
            _ => Ok(Self::Hash(hash.into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use domain::Torrent;
    use downloader::{ClientSubmitResult, ClientTaskQuery, SubmitOptions, SubmitPayload};
    use store::DownloadOperationState;

    use super::*;

    const HASH: &str = "0123456789abcdef0123456789abcdef01234567";
    const TRANSMISSION: &str = "transmission|http://downloader.invalid";
    const QBITTORRENT: &str = "qbittorrent|http://downloader.invalid";

    /// The removal proof reads a synthetic status only. This adapter never
    /// implements a mutating RPC, so even the baseline performs no deletion.
    struct StatusOnly(&'static str, ClientTaskQuery);

    impl Downloader for StatusOnly {
        fn submit_verified(
            &self,
            _: &SubmitPayload,
            _: &SubmitOptions,
        ) -> Result<ClientSubmitResult, DownloaderError> {
            unreachable!("removal proof never submits a torrent")
        }

        fn completed_files(&self, _: &Torrent) -> Result<Vec<PathBuf>, DownloaderError> {
            unreachable!("removal proof never collects files")
        }

        fn endpoint(&self) -> Option<String> {
            Some(self.0.into())
        }

        fn query_task_status(
            &self,
            hash: &str,
            tag: &str,
        ) -> Result<ClientTaskQuery, DownloaderError> {
            assert_eq!(hash, HASH);
            assert_eq!(tag, "test-owner");
            Ok(self.1.clone())
        }
    }

    fn submitted_operation(endpoint: &str) -> DownloadOperationRecord {
        DownloadOperationRecord {
            operation_id: "test-op".into(),
            idempotency_key: "test-idempotency".into(),
            attempt: 1,
            source_kind: "subscribe-manual".into(),
            subscribe_id: None,
            plugin_id: None,
            subject: "test subject".into(),
            cause_id: "test cause".into(),
            site_id: None,
            downloader_id: None,
            endpoint_fingerprint: Some(endpoint.into()),
            session_id: None,
            task_instance_id: None,
            submit_tags: vec!["test-owner".into()],
            requested_paused: None,
            enclosure: "https://tracker.invalid/test.torrent".into(),
            ownership_tag: "test-owner".into(),
            info_hash: Some(HASH.into()),
            bytes_digest: None,
            verified_bytes: None,
            request_digest: "test-digest".into(),
            state: DownloadOperationState::Submitted,
            outcome_code: None,
            error_message: None,
            revision: 2,
            created_at: 10,
            updated_at: 11,
            submitted_at: Some(11),
            reconciled_at: None,
            downloader_retired_at: None,
            admit_receipt_json: None,
        }
    }

    fn live_owned(id: Option<&str>, session: Option<&str>) -> ClientTaskQuery {
        ClientTaskQuery {
            exists: true,
            info_hash: Some(HASH.into()),
            owned_by_tag: true,
            task_instance_id: id.map(str::to_owned),
            session_id: session.map(str::to_owned),
            ..ClientTaskQuery::default()
        }
    }

    #[test]
    fn transmission_removal_requires_a_positive_instance_and_live_session() {
        let mut op = submitted_operation(TRANSMISSION);
        for (id, session) in [
            (None, Some("live-session")),
            (Some("17"), None),
            (Some("0"), Some("live-session")),
            (Some("-2"), Some("live-session")),
            (Some("invalid"), Some("live-session")),
            (Some("17"), Some("   ")),
        ] {
            let client = StatusOnly(TRANSMISSION, live_owned(id, session));
            assert!(
                RemovalTarget::prove_effect(&client, &op, HASH).is_err(),
                "refuse a deletion target for incomplete instance proof ({id:?}, {session:?})"
            );
        }

        op.task_instance_id = Some("0".into());
        op.session_id = Some("live-session".into());
        let client = StatusOnly(TRANSMISSION, live_owned(Some("0"), Some("live-session")));
        assert!(RemovalTarget::prove_effect(&client, &op, HASH).is_err());
    }

    #[test]
    fn transmission_removal_pins_owned_instance_and_preserves_absence() {
        let mut op = submitted_operation(TRANSMISSION);
        let live = live_owned(Some("17"), Some("live-session"));
        let client = StatusOnly(TRANSMISSION, live.clone());
        assert!(matches!(
            RemovalTarget::prove_effect(&client, &op, HASH),
            Ok(RemoteRemoval::Instance { hash, id, session })
                if hash == HASH && id == "17" && session == "live-session"
        ));

        op.task_instance_id = Some("17".into());
        op.session_id = Some("previous-session".into());
        assert!(RemovalTarget::prove_effect(&client, &op, HASH).is_err());
        op.session_id = Some("live-session".into());
        let client = StatusOnly(
            TRANSMISSION,
            ClientTaskQuery {
                owned_by_tag: false,
                ..live
            },
        );
        assert!(matches!(
            RemovalTarget::prove_effect(&client, &op, HASH),
            Ok(RemoteRemoval::Instance { hash, id, session })
                if hash == HASH && id == "17" && session == "live-session"
        ));

        let client = StatusOnly(TRANSMISSION, ClientTaskQuery::default());
        assert!(matches!(
            RemovalTarget::prove_effect(&client, &op, HASH),
            Ok(RemoteRemoval::Absent)
        ));
    }

    #[test]
    fn qbittorrent_removal_keeps_hash_only_ownership_proof() {
        let client = StatusOnly(QBITTORRENT, live_owned(None, None));
        assert!(matches!(
            RemovalTarget::prove_effect(&client, &submitted_operation(QBITTORRENT), HASH),
            Ok(RemoteRemoval::Hash(hash)) if hash == HASH
        ));
    }
}
