//! Exercise the read-only authorization decision. No adapter mutation is implemented.
use std::path::PathBuf;

use domain::{DownloaderId, Torrent};
use downloader::{ClientSubmitResult, ClientTaskQuery, SubmitOptions, SubmitPayload};
use store::{BoostProtectionState, BoostTaskState, DownloadOwnershipState, DownloadProvenanceKind};

use super::*;
use crate::download_service::delete_manifest::verified_matches_intent_instance;
use crate::download_service::task_delete_boost::DeleteTaskIntent;

const HASH: &str = "1111111111111111111111111111111111111111";
const TAG: &str = "cm-op:verify-boost-task";
const TRANSMISSION: &str = "transmission|fixture";
const QBIT: &str = "qbittorrent|fixture";

struct Observation(&'static str, ClientTaskQuery);

impl Downloader for Observation {
    fn endpoint(&self) -> Option<String> {
        Some(self.0.into())
    }

    fn query_task_status(&self, _: &str, _: &str) -> Result<ClientTaskQuery, DownloaderError> {
        Ok(self.1.clone())
    }

    fn submit_verified(
        &self,
        _: &SubmitPayload,
        _: &SubmitOptions,
    ) -> Result<ClientSubmitResult, DownloaderError> {
        unreachable!("identity-only fixture")
    }

    fn completed_files(&self, _: &Torrent) -> Result<Vec<PathBuf>, DownloaderError> {
        unreachable!("identity-only fixture")
    }
}

fn fixture(endpoint: &str) -> (BoostTaskFactRecord, DownloadOwnershipRecord) {
    let dl = DownloaderId::new();
    let fact = BoostTaskFactRecord {
        task_fact_id: "boost-test".into(),
        plugin_id: "builtin.boost".into(),
        quota_key: dl.to_string(),
        downloader_id: dl,
        ownership_tag: TAG.into(),
        info_hash: HASH.into(),
        site_id: None,
        state: BoostTaskState::Seeding,
        occupied_bytes: 100,
        retained_bytes: 0,
        hr_active: Some(false),
        hr_until: None,
        hold_until: None,
        free_until: None,
        protection_state: BoostProtectionState::Eligible,
        protection_reason: None,
        cleanup_plan_handle: None,
        cleanup_plan_expires_at: None,
        cleanup_plan_json: None,
        cleanup_progress_json: None,
        cleanup_reconfirm_required: false,
        observed_at: 0,
        revision: 1,
        created_at: 0,
        updated_at: 0,
    };
    let own = DownloadOwnershipRecord {
        downloader_id: dl,
        ownership_tag: TAG.into(),
        info_hash: Some(HASH.into()),
        operation_id: "test-op".into(),
        subscribe_id: None,
        plugin_id: Some("builtin.boost".into()),
        subject: "builtin.boost".into(),
        site_id: None,
        enclosure: "fixture".into(),
        ownership_state: DownloadOwnershipState::Owned,
        provenance_kind: DownloadProvenanceKind::CreatedFresh,
        verified_bytes: Some(100),
        bytes_digest: None,
        endpoint_fingerprint: Some(endpoint.into()),
        session_id: (endpoint == TRANSMISSION).then_some("test-session".into()),
        task_instance_id: (endpoint == TRANSMISSION).then_some("17".into()),
        revision: 1,
        created_at: 0,
        updated_at: 0,
    };
    (fact, own)
}

fn observation(id: Option<&str>, session: Option<&str>) -> ClientTaskQuery {
    ClientTaskQuery {
        exists: true,
        info_hash: Some(HASH.into()),
        owned_by_tag: true,
        task_instance_id: id.map(str::to_string),
        session_id: session.map(str::to_string),
        ..Default::default()
    }
}

#[test]
fn transmission_requires_a_positive_live_instance_and_nonempty_session_despite_matching_label() {
    let (fact, own) = fixture(TRANSMISSION);
    for (id, session) in [
        (None, Some("test-session")),
        (Some("0"), Some("test-session")),
        (Some("17"), None),
        (Some("17"), Some(" ")),
    ] {
        let client = Observation(TRANSMISSION, observation(id, session));
        assert!(
            matches!(
                verify_remote_boost_target(&client, &fact, &own),
                Err(ExternalEffectStep::Rejected { phase })
                    if phase == "downloader-task-unverifiable"
            ),
            "live instance {id:?} + session {session:?} is not a pin"
        );
    }
}

#[test]
fn transmission_preserves_verified_pin_and_distinguishes_confirmed_absence() {
    let (fact, own) = fixture(TRANSMISSION);
    let client = Observation(TRANSMISSION, observation(Some("17"), Some("test-session")));
    let verified = verify_remote_boost_target(&client, &fact, &own).expect("valid pin");
    assert_eq!(verified.task_instance_id(), Some("17"));
    assert_eq!(verified.session_id(), Some("test-session"));

    let absent = Observation(TRANSMISSION, ClientTaskQuery::default());
    assert!(matches!(
        verify_remote_boost_target(&absent, &fact, &own),
        Err(ExternalEffectStep::Rejected { phase }) if phase == "downloader-task-missing"
    ));
}

#[test]
fn qbit_ownership_can_still_be_verified_by_its_unique_label() {
    let (fact, own) = fixture(QBIT);
    let client = Observation(QBIT, observation(None, None));
    let verified = verify_remote_boost_target(&client, &fact, &own).expect("label verified");
    assert_eq!(verified.task_instance_id(), None);
    assert_eq!(verified.session_id(), None);
}

#[test]
fn pending_boost_delete_cannot_match_without_its_previously_proven_instance() {
    let intent = DeleteTaskIntent {
        status: "pending".into(),
        delete_files: false,
        clear_hold_protection: false,
        expected_retained_bytes: 100,
        ownership_tag: TAG.into(),
        info_hash: HASH.into(),
        endpoint_fingerprint: Some(TRANSMISSION.into()),
        session_id: Some("test-session".into()),
        task_instance_id: Some("17".into()),
        host_evidence: None,
    };

    let missing_instance = VerifiedRemoteTarget {
        task_instance_id: None,
        session_id: Some("test-session".into()),
    };
    assert!(!verified_matches_intent_instance(
        &missing_instance,
        &intent
    ));

    let missing_session = VerifiedRemoteTarget {
        task_instance_id: Some("17".into()),
        session_id: None,
    };
    assert!(!verified_matches_intent_instance(&missing_session, &intent));

    let exact = VerifiedRemoteTarget {
        task_instance_id: Some("17".into()),
        session_id: Some("test-session".into()),
    };
    assert!(verified_matches_intent_instance(&exact, &intent));
}
