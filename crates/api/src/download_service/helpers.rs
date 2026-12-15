use std::collections::{HashMap, HashSet};

use domain::{DownloaderId, Torrent};
use downloader::{DownloadOutcome, DownloadSubmitError, FrozenDownloadPlan, SubmissionPurpose};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use store::{DownloadOperationRecord, DownloadOperationState, StoreError};

#[derive(Clone, Debug)]
pub(crate) struct PersistedManualReceipt {
    pub(crate) score: i32,
    pub(crate) torrent: Torrent,
}

#[derive(Serialize, Deserialize)]
struct PersistedManualReceiptWire {
    score: i32,
    site_id: String,
    title: String,
    enclosure: String,
    size_bytes: Option<u64>,
    seeders: Option<u32>,
    free: bool,
    hr: Option<bool>,
    imdb_id: Option<String>,
    id: Option<String>,
    leechers: Option<u32>,
    snatched: Option<u32>,
    upload_time: Option<String>,
    detail_url: Option<String>,
    category: Option<String>,
    poster_url: Option<String>,
}

pub(crate) fn encode_manual_receipt(
    receipt: &PersistedManualReceipt,
) -> Result<String, serde_json::Error> {
    let wire = PersistedManualReceiptWire {
        score: receipt.score,
        site_id: receipt.torrent.site_id.to_string(),
        title: receipt.torrent.title.clone(),
        enclosure: receipt.torrent.enclosure.clone(),
        size_bytes: receipt.torrent.size_bytes,
        seeders: receipt.torrent.seeders,
        free: receipt.torrent.free,
        hr: receipt.torrent.hr,
        imdb_id: receipt.torrent.imdb_id.clone(),
        id: receipt.torrent.id.clone(),
        leechers: receipt.torrent.leechers,
        snatched: receipt.torrent.snatched,
        upload_time: receipt.torrent.upload_time.clone(),
        detail_url: receipt.torrent.detail_url.clone(),
        category: receipt.torrent.category.clone(),
        poster_url: receipt.torrent.poster_url.clone(),
    };
    serde_json::to_string(&wire)
}

pub(crate) fn parse_manual_receipt(raw: Option<&str>) -> Option<PersistedManualReceipt> {
    let wire: PersistedManualReceiptWire = serde_json::from_str(raw?).ok()?;
    let site_id = wire.site_id.parse().ok()?;
    Some(PersistedManualReceipt {
        score: wire.score,
        torrent: Torrent {
            site_id,
            title: wire.title,
            enclosure: wire.enclosure,
            size_bytes: wire.size_bytes,
            seeders: wire.seeders,
            free: wire.free,
            free_2x: false,
            free_until: None,
            hr: wire.hr,
            imdb_id: wire.imdb_id,
            id: wire.id,
            leechers: wire.leechers,
            snatched: wire.snatched,
            upload_time: wire.upload_time,
            detail_url: wire.detail_url,
            category: wire.category,
            poster_url: wire.poster_url,
        },
    })
}

pub(super) struct SnapshotData {
    pub(super) site: Option<domain::Site>,
    pub(super) pending_replacement: Option<store::PendingReplacementObservation>,
    pub(super) site_provider: Option<String>,
    pub(super) allowed_downloaders: Vec<String>,
    pub(super) endpoint_by_id: HashMap<DownloaderId, String>,
    pub(super) resolved_downloader_id: DownloaderId,
}

pub(super) fn map_store_error(err: StoreError) -> DownloadSubmitError {
    match err {
        StoreError::WriteBusy | StoreError::ReadBusy | StoreError::ReadDeadline => {
            DownloadSubmitError::Busy(err.to_string())
        }
        StoreError::Plugin(store::plugins::PluginError::Conflict) => {
            DownloadSubmitError::Conflict(err.to_string())
        }
        other => DownloadSubmitError::Storage(other.to_string()),
    }
}

pub(super) fn purpose_label(p: SubmissionPurpose) -> &'static str {
    match p {
        SubmissionPurpose::Subscribe => "subscribe",
        SubmissionPurpose::Manual => "manual",
        SubmissionPurpose::Admit => "admit",
        SubmissionPurpose::Boost => "boost",
        SubmissionPurpose::Plugin => "plugin",
    }
}

pub(super) fn dedup_tags(tags: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(tags.len());
    for tag in tags {
        if !tag.is_empty() && seen.insert(tag.clone()) {
            out.push(tag.clone());
        }
    }
    out
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn compute_request_digest_for_parts(
    plan: &FrozenDownloadPlan,
    explicit_downloader_id: Option<DownloaderId>,
    raw_save_path: Option<&str>,
    auto_route: bool,
) -> String {
    let rel = plan.release_override.as_ref().map(|r| {
        format!(
            "{}:{:?}:{:?}:{:?}:{:?}:{:?}:{:?}:{:?}",
            r.title, r.year, r.season, r.episode, r.resolution, r.source, r.codec, r.hdr
        )
    });
    let normalized_save_path = raw_save_path.filter(|s| !s.trim().is_empty());
    let summary = format!(
        "{}:{}:{}:{:?}:{}:{:?}:{}:{:?}:{}:{:?}:{}:{:?}:{:?}",
        purpose_label(plan.purpose),
        plan.torrent.enclosure,
        plan.torrent.site_id,
        plan.subscribe_id,
        plan.torrent.title,
        explicit_downloader_id,
        plan.paused,
        normalized_save_path,
        auto_route,
        plan.category,
        plan.force,
        plan.tags,
        rel
    );
    sha256_hex(summary.as_bytes())
}

pub(crate) fn compute_request_digest(plan: &FrozenDownloadPlan) -> String {
    if let Some(digest) = plan.plan_digest.as_deref().filter(|s| !s.is_empty()) {
        return digest.to_string();
    }
    compute_request_digest_for_parts(plan, plan.downloader_id, plan.save_path.as_deref(), false)
}

pub(crate) fn compute_manual_request_digest(
    plan: &FrozenDownloadPlan,
    explicit_downloader_id: Option<DownloaderId>,
    raw_save_path: Option<&str>,
    auto_route: bool,
) -> String {
    let base =
        compute_request_digest_for_parts(plan, explicit_downloader_id, raw_save_path, auto_route);
    let pref_category = plan
        .torrent
        .category
        .as_deref()
        .filter(|c| !c.trim().is_empty());
    let has_manual_meta = pref_category.is_some()
        || plan.torrent.size_bytes.is_some()
        || plan.torrent.id.is_some()
        || plan.torrent.upload_time.is_some();
    if !has_manual_meta {
        return base;
    }
    let encoded = serde_json::json!({
        "base": base,
        "category": pref_category,
        "size_bytes": plan.torrent.size_bytes,
        "torrent_id": plan.torrent.id.as_deref(),
        "publish_time": plan.torrent.upload_time.as_deref(),
    })
    .to_string();
    sha256_hex(encoded.as_bytes())
}

pub(crate) fn replay_outcome(op: &DownloadOperationRecord) -> Option<DownloadOutcome> {
    let op_id = op.operation_id.parse().ok()?;
    match op.state {
        DownloadOperationState::Submitted => Some(DownloadOutcome::Submitted {
            operation_id: op_id,
            downloader_id: op.downloader_id,
            info_hash: op.info_hash.clone(),
            bytes_digest: op.bytes_digest.clone(),
            verified_total_bytes: op.verified_bytes,
            already_owned: op.outcome_code.as_deref() == Some("existing_owned"),
        }),
        DownloadOperationState::Rejected => Some(DownloadOutcome::Rejected {
            operation_id: op_id,
            reason: op
                .error_message
                .clone()
                .unwrap_or_else(|| "rejected".to_string()),
            broken_task_hash: (op.outcome_code.as_deref() == Some("existing_broken"))
                .then(|| op.info_hash.clone())
                .flatten(),
        }),
        DownloadOperationState::Unknown => Some(DownloadOutcome::Unknown {
            operation_id: op_id,
            downloader_id: op.downloader_id,
            reason: op
                .error_message
                .clone()
                .unwrap_or_else(|| "unknown".to_string()),
        }),
        DownloadOperationState::Intent | DownloadOperationState::Reserved => {
            Some(DownloadOutcome::Unknown {
                operation_id: op_id,
                downloader_id: op.downloader_id,
                reason: "operation is currently in progress".to_string(),
            })
        }
        DownloadOperationState::Submitting => Some(DownloadOutcome::Unknown {
            operation_id: op_id,
            downloader_id: op.downloader_id,
            reason: "operation is currently submitting".to_string(),
        }),
        _ => None,
    }
}

pub(super) fn resolve_active_subscribe_defer(
    store: &store::Store,
    subscribe_id: domain::SubscribeId,
    enclosure: &str,
    now_utc: i64,
) {
    let Ok(defers) = store.list_subscribe_defers(subscribe_id, 100) else {
        return;
    };
    for defer in defers {
        if defer.enclosure == enclosure
            && defer.state == store::SubscribeDeferState::Deferred
            && let Err(err) =
                store.resolve_subscribe_defer(&defer.defer_id, defer.revision, now_utc)
        {
            tracing::warn!(
                %err,
                subscribe_id = %subscribe_id,
                defer_id = %defer.defer_id,
                "failed to resolve active subscribe defer"
            );
        }
    }
}

pub(super) fn validate_initial_plan_inputs(
    plan: &FrozenDownloadPlan,
) -> Result<(), DownloadSubmitError> {
    let allowed_sub_tag = plan.subscribe_id.map(|sub_id| format!("cm-sub:{sub_id}"));
    for tag in &plan.tags {
        if tag.trim() != tag
            || tag.is_empty()
            || tag.contains(',')
            || tag.chars().any(char::is_control)
        {
            return Err(DownloadSubmitError::InvalidPlan(format!(
                "invalid download tag `{tag}`"
            )));
        }
        if allowed_sub_tag.as_deref() != Some(tag.as_str())
            && downloader::is_reserved_system_tag(tag)
        {
            return Err(DownloadSubmitError::InvalidPlan(format!(
                "reserved system download tag `{tag}` is not permitted"
            )));
        }
    }
    if let Some(cat) = &plan.category
        && let Err(reason) = downloader::validate_category_name(cat)
    {
        return Err(DownloadSubmitError::InvalidPlan(reason.into()));
    }
    if matches!(
        plan.purpose,
        SubmissionPurpose::Plugin | SubmissionPurpose::Boost
    ) && let Some(raw_dir) = plan.save_path.as_deref().filter(|s| !s.trim().is_empty())
    {
        validate_plugin_relative_dir(raw_dir)?;
    }
    Ok(())
}

fn validate_plugin_relative_dir(raw: &str) -> Result<(), DownloadSubmitError> {
    use std::path::{Component, Path};

    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.chars().any(char::is_control)
        || trimmed.contains('\\')
        || trimmed.starts_with('/')
        || trimmed.ends_with('/')
    {
        return Err(DownloadSubmitError::InvalidPlan(
            "invalid relative_directory".into(),
        ));
    }
    let mut has_seg = false;
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(seg) if seg.to_str().is_some() => has_seg = true,
            _ => {
                return Err(DownloadSubmitError::InvalidPlan(
                    "unsafe path component in relative_directory".into(),
                ));
            }
        }
    }
    if !has_seg {
        return Err(DownloadSubmitError::InvalidPlan(
            "empty relative_directory".into(),
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LabellessEvidenceMatch<'a, T> {
    Matched(&'a T),
    ExplicitMismatch,
    MissingOrUnverifiable,
}

fn norm_opt(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|v| !v.is_empty())
}

pub(crate) fn compare_receipt_against_live(
    cand_endpoint: Option<&str>,
    cand_session: Option<&str>,
    cand_instance: Option<&str>,
    actual_endpoint: Option<&str>,
    actual_session: Option<&str>,
    actual_instance: Option<&str>,
) -> LabellessEvidenceMatch<'static, ()> {
    let (Some(ce), Some(ae)) = (norm_opt(cand_endpoint), norm_opt(actual_endpoint)) else {
        return LabellessEvidenceMatch::MissingOrUnverifiable;
    };
    if ce != ae {
        return LabellessEvidenceMatch::ExplicitMismatch;
    }
    match (
        norm_opt(cand_session),
        norm_opt(actual_session),
        norm_opt(cand_instance),
        norm_opt(actual_instance),
    ) {
        (Some(cs), Some(as_), Some(ci), Some(ai)) if cs == as_ => {
            if ci == ai {
                LabellessEvidenceMatch::Matched(&())
            } else {
                LabellessEvidenceMatch::ExplicitMismatch
            }
        }
        _ => LabellessEvidenceMatch::MissingOrUnverifiable,
    }
}

pub(super) fn match_labelless_candidates<'a>(
    candidates: &'a [store::DownloadOwnershipRecord],
    actual_endpoint: Option<&str>,
    actual_session: Option<&str>,
    actual_instance: Option<&str>,
) -> LabellessEvidenceMatch<'a, store::DownloadOwnershipRecord> {
    let mut saw_unverifiable = false;
    for cand in candidates {
        match compare_receipt_against_live(
            cand.endpoint_fingerprint.as_deref(),
            cand.session_id.as_deref(),
            cand.task_instance_id.as_deref(),
            actual_endpoint,
            actual_session,
            actual_instance,
        ) {
            LabellessEvidenceMatch::Matched(_) => {
                return LabellessEvidenceMatch::Matched(cand);
            }
            LabellessEvidenceMatch::MissingOrUnverifiable => saw_unverifiable = true,
            LabellessEvidenceMatch::ExplicitMismatch => {}
        }
    }
    if saw_unverifiable {
        LabellessEvidenceMatch::MissingOrUnverifiable
    } else {
        LabellessEvidenceMatch::ExplicitMismatch
    }
}

pub(super) fn apply_rpc_below16_owned_fallback(
    client: &dyn downloader::Downloader,
    ownership_tag: &str,
    resolved_endpoint: Option<&str>,
    existing_owned_rows: &[store::DownloadOwnershipRecord],
    requested_paused: bool,
    submit_res: Result<downloader::ClientSubmitResult, downloader::DownloaderError>,
) -> (
    Result<downloader::ClientSubmitResult, downloader::DownloaderError>,
    Option<String>,
) {
    let Ok(downloader::ClientSubmitResult::ForeignDuplicate {
        info_hash: resolved_hash,
    }) = submit_res
    else {
        return (submit_res, None);
    };
    if client.supports_labels() || existing_owned_rows.is_empty() {
        return (
            Ok(downloader::ClientSubmitResult::ForeignDuplicate {
                info_hash: resolved_hash,
            }),
            None,
        );
    }
    let query = match client.query_task_status(&resolved_hash, ownership_tag) {
        Ok(q) if q.exists => q,
        Ok(_) => {
            return (
                Ok(downloader::ClientSubmitResult::UnknownOutcome {
                    reason: "labelless duplicate vanished during ownership verification".into(),
                    receipt: None,
                }),
                None,
            );
        }
        Err(err) => {
            return (
                Ok(downloader::ClientSubmitResult::UnknownOutcome {
                    reason: format!("failed to verify labelless duplicate instance: {err}"),
                    receipt: None,
                }),
                None,
            );
        }
    };
    let live_endpoint = client.endpoint();
    let actual_endpoint = live_endpoint.as_deref().or(resolved_endpoint);
    match match_labelless_candidates(
        existing_owned_rows,
        actual_endpoint,
        query.session_id.as_deref(),
        query.task_instance_id.as_deref(),
    ) {
        LabellessEvidenceMatch::Matched(cand) => {
            if query.broken {
                (
                    Ok(downloader::ClientSubmitResult::ExistingBroken {
                        info_hash: resolved_hash,
                    }),
                    Some(cand.ownership_tag.clone()),
                )
            } else {
                if query.paused && !requested_paused {
                    let Some(instance_id) = query
                        .task_instance_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        return (
                            Ok(downloader::ClientSubmitResult::UnknownOutcome {
                                reason: "missing instance_id to resume verified labelless task"
                                    .into(),
                                receipt: None,
                            }),
                            None,
                        );
                    };
                    if let Err(err) = client.resume_task_instance(
                        &resolved_hash,
                        instance_id,
                        query.session_id.as_deref(),
                    ) {
                        return (
                            Ok(downloader::ClientSubmitResult::UnknownOutcome {
                                reason: format!(
                                    "failed to resume verified paused labelless task: {err}"
                                ),
                                receipt: None,
                            }),
                            None,
                        );
                    }
                }
                (
                    Ok(downloader::ClientSubmitResult::Added {
                        already_owned: true,
                        info_hash: resolved_hash,
                        // Reuse has verified this exact instance. Persist the
                        // observation without granting fresh rollback authority.
                        receipt: Some(downloader::CreationReceipt {
                            endpoint: actual_endpoint.map(str::to_string),
                            session_id: query.session_id,
                            task_instance_id: query.task_instance_id,
                        }),
                    }),
                    Some(cand.ownership_tag.clone()),
                )
            }
        }
        LabellessEvidenceMatch::ExplicitMismatch => (
            Ok(downloader::ClientSubmitResult::ForeignDuplicate {
                info_hash: resolved_hash,
            }),
            None,
        ),
        LabellessEvidenceMatch::MissingOrUnverifiable => (
            Ok(downloader::ClientSubmitResult::UnknownOutcome {
                reason: "labelless duplicate ownership evidence missing or unverifiable".into(),
                receipt: None,
            }),
            None,
        ),
    }
}
