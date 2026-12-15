use downloader::{DownloadOpContext, DownloadOutcome, DownloadSubmitError, FrozenDownloadPlan};

use super::{ApiDownloadService, SubmissionFence};
use crate::management::ApiState;

pub(crate) struct LibraryCancelSubmitter {
    inner: ApiDownloadService,
    library_id: String,
    subscribe_id: domain::SubscribeId,
    expected_subscribe: Option<domain::Subscribe>,
    control: Option<library::WorkControl>,
}

impl LibraryCancelSubmitter {
    pub(crate) fn new(
        state: ApiState,
        library_id: String,
        subscribe_id: domain::SubscribeId,
        control: Option<library::WorkControl>,
    ) -> Self {
        Self {
            inner: ApiDownloadService::new(state),
            library_id,
            subscribe_id,
            expected_subscribe: None,
            control,
        }
    }

    pub(crate) fn with_expected_subscribe(
        mut self,
        expected_subscribe: Option<domain::Subscribe>,
    ) -> Self {
        self.expected_subscribe = expected_subscribe;
        self
    }
}

impl subscribe::SyncDownloadSubmitter for LibraryCancelSubmitter {
    fn submit_sync(
        &self,
        plan: FrozenDownloadPlan,
        op: DownloadOpContext,
    ) -> Result<DownloadOutcome, DownloadSubmitError> {
        self.inner
            .clone()
            .with_fence(SubmissionFence {
                library_id: Some(self.library_id.clone()),
                subscribe_id: Some(self.subscribe_id),
                expected_subscribe: self.expected_subscribe.clone(),
                control: self.control.clone(),
                exclude_hook_plugin: None,
            })
            .submit_sync(plan, op)
    }
}
