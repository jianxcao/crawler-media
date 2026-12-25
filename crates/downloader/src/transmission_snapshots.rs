use serde_json::Value;

fn positive_timestamp(item: &Value, key: &str) -> Option<i64> {
    item.get(key).and_then(Value::as_i64).filter(|&ts| ts > 0)
}

fn snapshot_state(tr_status: i64, progress: f64) -> String {
    // Transmission status: 0=stopped, 1=check_wait, 2=check, 3=download_wait, 4=download, 5=seed_wait, 6=seed
    match tr_status {
        0 if progress >= 1.0 => "pausedUP".into(),
        0 => "pausedDL".into(),
        1 | 2 => "checkingDL".into(),
        3 | 4 => "downloading".into(),
        5 | 6 => "uploading".into(),
        _ => "unknown".into(),
    }
}

pub(super) fn parse_task_snapshot(item: &Value) -> crate::TaskSnapshot {
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let info_hash = item
        .get("hashString")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let size_bytes = item.get("totalSize").and_then(Value::as_u64).unwrap_or(0);
    let labels = item["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    let tag = labels
        .clone()
        .find(|label| *label == crate::TASK_TAG)
        .unwrap_or("")
        .to_string();
    let owned_tags = crate::owned_tags_from(labels.clone());
    let user_tags = crate::user_tags_from(labels);
    let progress = item
        .get("percentDone")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let download_speed = item
        .get("rateDownload")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let upload_speed = item.get("rateUpload").and_then(Value::as_u64).unwrap_or(0);
    let downloaded_bytes = item
        .get("downloadedEver")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let uploaded_bytes = item
        .get("uploadedEver")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let ratio = if downloaded_bytes > 0 {
        uploaded_bytes as f64 / downloaded_bytes as f64
    } else if size_bytes > 0 {
        uploaded_bytes as f64 / size_bytes as f64
    } else {
        0.0
    };
    let seeding_secs = item
        .get("secondsSeeding")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let tr_status = item.get("status").and_then(Value::as_i64).unwrap_or(0);
    crate::TaskSnapshot {
        info_hash,
        name,
        progress,
        size_bytes,
        download_speed,
        upload_speed,
        downloaded_bytes,
        uploaded_bytes,
        state: snapshot_state(tr_status, progress),
        tag,
        owned_tags,
        ratio,
        seeding_secs,
        added_at: positive_timestamp(item, "addedDate"),
        completed_at: positive_timestamp(item, "doneDate"),
        last_activity_at: positive_timestamp(item, "activityDate"),
        category: None,
        user_tags,
    }
}
