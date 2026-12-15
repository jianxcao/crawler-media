use store::download_operations::{BoostTaskFactRecord, BoostTaskState};

use super::task_delete_boost::parse_delete_intent;

pub(crate) fn has_pending_delete_intent(tf: &BoostTaskFactRecord) -> bool {
    parse_delete_intent(tf).is_some_and(|(_, intent)| {
        intent.status == "pending"
            || (tf.state == BoostTaskState::RetainedOnly
                && intent.delete_files
                && intent.status == "awaiting_file_removal")
    })
}
