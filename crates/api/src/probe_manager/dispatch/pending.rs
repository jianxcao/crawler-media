use store::{ProbeDispatchId, ProbeDispatchStage};

use super::ProbeManager;

impl ProbeManager {
    pub(super) fn pending_stage_ids(
        &self,
        stage: ProbeDispatchStage,
        window: usize,
    ) -> Option<Vec<ProbeDispatchId>> {
        let remote_paused = self.remote_reads_are_paused();
        if stage == ProbeDispatchStage::Metadata {
            return self.pending_metadata_stage_ids(remote_paused, window);
        }
        if self.fingerprint_dispatch_paused() {
            return self.pending_exempt_stage_ids(stage, remote_paused, window);
        }
        self.pending_unpaused_stage_ids(stage, remote_paused, window)
    }

    fn pending_metadata_stage_ids(
        &self,
        remote_paused: bool,
        window: usize,
    ) -> Option<Vec<ProbeDispatchId>> {
        let meta_paused = self.background_is_paused();
        let fp_paused = self.fingerprint_dispatch_paused();
        if !meta_paused && !fp_paused {
            return self.pending_unpaused_stage_ids(
                ProbeDispatchStage::Metadata,
                remote_paused,
                window,
            );
        }
        let mut combined = Vec::new();
        if !meta_paused || !fp_paused {
            match self.store.pending_metadata_dispatch_ids_by_queue(
                !meta_paused,
                !fp_paused,
                remote_paused,
                window + 1,
            ) {
                Ok(ids) => combined.extend(ids),
                Err(error) => {
                    tracing::error!(%error, "读取分队列派发窗口失败");
                    return None;
                }
            }
        }
        if let Some(exempt_ids) =
            self.pending_exempt_stage_ids(ProbeDispatchStage::Metadata, remote_paused, window)
        {
            for id in exempt_ids {
                if !combined.iter().any(|existing| {
                    existing.job_id == id.job_id && existing.ledger_id == id.ledger_id
                }) {
                    combined.push(id);
                }
            }
        }
        (!combined.is_empty()).then_some(combined)
    }

    fn pending_exempt_stage_ids(
        &self,
        stage: ProbeDispatchStage,
        remote_paused: bool,
        window: usize,
    ) -> Option<Vec<ProbeDispatchId>> {
        let exempt_jobs = self.paused_exempt_job_ids();
        let exempt_units = self.paused_exempt_unit_pairs();
        if exempt_jobs.is_empty() && exempt_units.is_empty() {
            return None;
        }
        match self.store.library_read_snapshot(|conn| {
            conn.pending_probe_dispatch_ids_for_exemptions(
                stage,
                &exempt_jobs,
                &exempt_units,
                remote_paused,
                window + 1,
            )
        }) {
            Ok(Ok((ids, active_jobs, active_units))) => {
                self.prune_inactive_exempt_jobs(&exempt_jobs, &active_jobs);
                self.prune_inactive_exempt_units(&exempt_units, &active_units);
                Some(ids)
            }
            Ok(Err(error)) | Err(error) => {
                tracing::error!(%error, ?stage, "读取暂停豁免派发窗口失败");
                None
            }
        }
    }

    fn pending_unpaused_stage_ids(
        &self,
        stage: ProbeDispatchStage,
        remote_paused: bool,
        window: usize,
    ) -> Option<Vec<ProbeDispatchId>> {
        let result = if remote_paused {
            self.store
                .pending_local_probe_dispatch_ids(stage, window + 1)
        } else {
            self.store.pending_probe_dispatch_ids(stage, window + 1)
        };
        match result {
            Ok(ids) => Some(ids),
            Err(error) => {
                tracing::error!(%error, ?stage, "读取派发窗口失败");
                None
            }
        }
    }
}
