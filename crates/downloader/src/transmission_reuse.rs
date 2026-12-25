use serde_json::Value;

use crate::{ClientSubmitResult, CreationReceipt, Downloader, DownloaderError, SubmitOptions};

use super::{TransmissionDownloader, is_transmission_local_error};

impl TransmissionDownloader {
    pub(super) fn check_existing_task_before_add(
        &self,
        info_hash: &str,
        options: &SubmitOptions,
    ) -> Result<Option<ClientSubmitResult>, DownloaderError> {
        let (Some(row), session_id) = self.fetch_task_row_with_session(info_hash)? else {
            return Ok(None);
        };
        let hash = info_hash.to_string();
        if self.labels_supported {
            let expected_tag = options.ownership_tag.trim();
            let labels = row["labels"].as_array();
            let matched =
                labels.and_then(|ls| options.match_owned_tag(ls.iter().filter_map(Value::as_str)));
            let exact_owned = matched.is_some();
            let reused_historical = matched.flatten().is_some();
            let instance_owned = exact_owned
                || labels.is_some_and(|ls| {
                    ls.iter()
                        .filter_map(Value::as_str)
                        .any(|t| crate::is_instance_owned_tag(t, expected_tag))
                });
            if !instance_owned {
                return Ok(Some(ClientSubmitResult::ForeignDuplicate {
                    info_hash: hash,
                }));
            }
            if is_transmission_local_error(&row) {
                return Ok(Some(ClientSubmitResult::ExistingBroken { info_hash: hash }));
            }
            if exact_owned {
                let instance = row["id"]
                    .as_i64()
                    .filter(|id| *id > 0)
                    .zip(session_id.as_deref());
                self.tr_merge_missing_instance_labels(
                    instance,
                    labels,
                    options,
                    !reused_historical,
                )?;
                if row["status"].as_i64() == Some(0) && !options.paused {
                    let (id, session) = instance.ok_or_else(|| {
                        crate::unproven("missing Transmission task instance for owned resume")
                    })?;
                    self.tr_resume_task_instance(info_hash, &id.to_string(), Some(session))?;
                }
                return Ok(Some(ClientSubmitResult::Added {
                    already_owned: true,
                    info_hash: hash,
                    // This pins reuse to the observed task, without claiming a
                    // creation or allowing a rollback of the incumbent.
                    receipt: instance.map(|(id, session)| CreationReceipt {
                        endpoint: self.endpoint(),
                        session_id: Some(session.into()),
                        task_instance_id: Some(id.to_string()),
                    }),
                }));
            }
            return Ok(Some(ClientSubmitResult::ForeignDuplicate {
                info_hash: hash,
            }));
        }
        if is_transmission_local_error(&row) {
            return Ok(Some(ClientSubmitResult::ExistingBroken { info_hash: hash }));
        }
        Ok(Some(ClientSubmitResult::ForeignDuplicate {
            info_hash: hash,
        }))
    }
}
