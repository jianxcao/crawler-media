//! Plugin, maintenance, and test-override builder methods on `ApiState`.

use std::sync::Arc;

use super::ApiState;
use crate::poster_fetch::PosterFetch;

impl ApiState {
    pub fn with_maintenance_executor(
        mut self,
        executor: Arc<dyn crate::maintenance::DatabaseExecutor>,
    ) -> Self {
        self.maintenance_executor = executor;
        self
    }

    pub fn with_job_loop_control(mut self, control: Arc<crate::job_loop::JobLoopControl>) -> Self {
        self.job_loop_control = control;
        self
    }

    pub fn with_poster_fetch(mut self, poster_fetch: Arc<dyn PosterFetch>) -> Self {
        self.poster_fetch = poster_fetch;
        self
    }

    pub fn with_torrent_payload_fetcher(
        mut self,
        fetcher: Arc<dyn crate::download_service::fetcher::TorrentPayloadFetcher>,
    ) -> Self {
        self.torrent_payload_fetcher = fetcher;
        self
    }

    pub fn with_plugin_effects(
        mut self,
        adapter: Arc<dyn crate::plugins::PluginEffectAdapter>,
    ) -> Self {
        let mut service = crate::plugins::PluginService::new()
            .with_effects(adapter)
            .with_task_runner(self.plugins.task_runner().clone());
        if let Some(hook) = self.plugins.pre_effect_hook() {
            service = service.with_pre_effect_hook(hook.clone());
        }
        self.plugins = Arc::new(service);
        self.sync_plugin_host_deps();
        self
    }

    pub fn with_plugin_task_runner(
        mut self,
        runner: Arc<dyn crate::plugins::PluginTaskRunner>,
    ) -> Self {
        let mut service = crate::plugins::PluginService::new()
            .with_effects(self.plugins.effects().clone())
            .with_task_runner(runner);
        if let Some(hook) = self.plugins.pre_effect_hook() {
            service = service.with_pre_effect_hook(hook.clone());
        }
        self.plugins = Arc::new(service);
        self.sync_plugin_host_deps();
        self
    }

    pub fn with_plugin_pre_effect_hook(
        mut self,
        hook: Arc<dyn Fn(domain::PluginOperationId) + Send + Sync>,
    ) -> Self {
        self.plugins = Arc::new(
            crate::plugins::PluginService::new()
                .with_effects(self.plugins.effects().clone())
                .with_task_runner(self.plugins.task_runner().clone())
                .with_pre_effect_hook(hook),
        );
        self.sync_plugin_host_deps();
        self
    }
}
