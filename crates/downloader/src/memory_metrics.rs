#[derive(Clone, Debug, Default)]
pub struct MemoryTaskMetrics {
    pub progress: f64,
    pub state: Option<String>,
    pub downloaded_bytes: u64,
    pub uploaded_bytes: u64,
    pub download_speed: u64,
    pub upload_speed: u64,
    pub seeding_secs: u64,
    pub added_at: Option<i64>,
    pub completed_at: Option<i64>,
    pub last_activity_at: Option<i64>,
}

pub(crate) fn queued_snapshot(
    title: String,
    size_bytes: u64,
    enc_tag: &str,
) -> crate::TaskSnapshot {
    crate::TaskSnapshot {
        tag: crate::TASK_TAG.to_string(),
        name: title,
        progress: 0.0,
        state: "queued".into(),
        size_bytes,
        downloaded_bytes: 0,
        uploaded_bytes: 0,
        download_speed: 0,
        upload_speed: 0,
        info_hash: String::new(),
        owned_tags: crate::owned_tags_from([enc_tag]),
        ratio: 0.0,
        seeding_secs: 0,
        added_at: None,
        completed_at: None,
        last_activity_at: None,
        category: None,
        user_tags: Vec::new(),
    }
}
