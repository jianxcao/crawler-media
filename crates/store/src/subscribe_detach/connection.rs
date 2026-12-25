//! SQL on one explicitly borrowed database connection.
use super::*;

impl crate::SubscribeConnection<'_> {
    pub fn detach_subscribes_from_library(&self, library: LibraryId) -> Result<usize, StoreError> {
        let tx = crate::write_tx(self.subscribe)?;
        let lib_str = library.to_string();
        tx.execute(
            "INSERT INTO subscribe_library_fences(library_id) VALUES(?1) ON CONFLICT DO NOTHING",
            [&lib_str],
        )?;
        tx.execute(
            "UPDATE subscribe_deferred_candidates
             SET state = 'invalidated', revision = revision + 1, updated_at = ?2
             WHERE state = 'deferred'
               AND subscribe_id IN (SELECT id FROM subscribes WHERE library_id = ?1)",
            rusqlite::params![&lib_str, crate::time::unix_now()],
        )?;
        tx.execute(
            "UPDATE subscribe_completion_pending AS p
             SET library_id = NULL, policy_revision = policy_revision + 1
             WHERE EXISTS (
                 SELECT 1 FROM subscribes s
                 WHERE s.id = p.subscribe_id
                   AND s.library_id = ?1
                   AND s.library_id IS p.library_id
                   AND s.tracking_state = 'completed'
                   AND s.wash_cut = 0
                   AND s.policy_revision = p.policy_revision
                   AND s.media_id = p.media_id
                   AND s.season IS p.season
                   AND s.episode_from IS p.episode_from
                   AND s.episode_to IS p.episode_to
             )",
            [&lib_str],
        )?;
        tx.execute(
            "INSERT INTO detached_subscribe_reviews(subscribe_id, policy_revision, ready_at_ms)
             SELECT id, policy_revision + 1, 0
               FROM subscribes
              WHERE library_id = ?1 AND tracking_state = 'completed' AND wash_cut = 0
             ON CONFLICT(subscribe_id) DO UPDATE SET
                 policy_revision = excluded.policy_revision,
                 ready_at_ms = 0",
            [&lib_str],
        )?;
        let detached = tx.execute(
            "UPDATE subscribes SET library_id=NULL, policy_revision = policy_revision + 1 WHERE library_id=?1",
            [lib_str],
        )?;
        tx.commit()?;
        tracing::info!(library_id = %library, detached, "已清除被删除 Library 的 Subscribe 绑定");
        Ok(detached)
    }
}
