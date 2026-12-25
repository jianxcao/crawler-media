use indexer::{FetchRequest, Fetcher, Indexer, IndexerError, RegistrySnapshot};

use super::*;

struct NoNetwork;

impl Fetcher for NoNetwork {
    fn fetch(&self, _: &FetchRequest) -> Result<String, IndexerError> {
        panic!("registry publication must never search a site")
    }
}

fn local_registry() -> Indexer {
    Indexer::new(RegistrySnapshot::builtin().unwrap(), Arc::new(NoNetwork))
}

#[test]
fn registry_publication_rebuilds_after_a_newer_snapshot_is_published() {
    let indexer = local_registry();
    let baseline = indexer.snapshot();
    let mut attempts = 0;
    rebuild_and_publish_registry(&indexer, |observed| {
        attempts += 1;
        if attempts == 1 {
            assert_eq!(observed.generation(), baseline.generation());
            // Simulate a newer writer winning while the older in-memory
            // candidate is being prepared. Neither writer calls a provider.
            indexer
                .publish(RegistryCandidate::from_builtin().unwrap())
                .unwrap();
            Ok(Some(RegistryCandidate::empty()))
        } else {
            assert!(observed.generation() > baseline.generation());
            assert!(observed.indexer("demo").is_some());
            Ok(Some(RegistryCandidate::from_builtin().unwrap()))
        }
    })
    .unwrap();

    assert!(
        indexer.snapshot().indexer("demo").is_some(),
        "an older unpublished candidate replaced the latest snapshot"
    );
    assert_eq!(attempts, 2);
}

#[test]
fn registry_build_failure_keeps_the_last_published_snapshot() {
    let indexer = local_registry();
    let baseline = indexer.snapshot();
    let failed = rebuild_and_publish_registry(&indexer, |_| {
        Err(PluginServiceError::conflict(
            "plugin.registry_collision",
            "fixture registry candidate unavailable",
        ))
    });
    assert_eq!(
        failed.unwrap_err().status_and_code(),
        (409, "plugin.registry_collision")
    );
    assert!(Arc::ptr_eq(&baseline, &indexer.snapshot()));
}

fn local_api_state(dir: &tempfile::TempDir) -> ApiState {
    ApiState::new(
        Store::open(dir.path().join("store")).unwrap(),
        "registry-drain-fixture".into(),
        RegistrySnapshot::builtin().unwrap(),
        Arc::new(NoNetwork),
        Arc::new(downloader::MemoryDownloader::new(dir.path().join("stage"))),
    )
    .unwrap()
}

fn start_unfinished_drain(
    state: &ApiState,
    plugin_id: &str,
) -> super::super::in_flight::OwnedInFlightGuard {
    let plugin = state.store.get_plugin(plugin_id).unwrap().unwrap();
    let invocation = plugin_host::Invocation::new(plugin_id, std::time::Duration::from_secs(30));
    let lease = state
        .plugins
        .in_flight()
        .try_enter_owned(plugin_id, plugin.generation, &invocation)
        .unwrap();
    state
        .store
        .begin_plugin_lifecycle(plugin_id, plugin.revision, uuid::Uuid::new_v4(), false)
        .unwrap();
    lease
}

#[test]
fn draining_plugin_without_a_published_provider_does_not_republish_the_registry() {
    use super::super::builtins::{
        BUILTIN_NEXUSPHP_MAINTENANCE_PLUGIN_ID as PLUGIN,
        BUILTIN_NEXUSPHP_MAINTENANCE_PROVIDER_ID as PROVIDER,
    };
    let dir = tempfile::tempdir().unwrap();
    let state = local_api_state(&dir);
    state
        .indexer
        .publish(RegistryCandidate::from_builtin().unwrap())
        .unwrap();
    assert!(state.indexer.snapshot().maintenance(PROVIDER).is_none());
    let _worker = start_unfinished_drain(&state, PLUGIN);
    let initial = state.indexer.snapshot();
    super::super::reconcile::reconcile_pending(&state, 0).unwrap();

    assert_eq!(
        state.store.get_plugin(PLUGIN).unwrap().unwrap().lifecycle,
        PluginLifecycle::Draining,
    );
    assert_eq!(state.indexer.snapshot().generation(), initial.generation());
}

#[test]
fn draining_provider_is_removed_once_without_invalidating_other_admissions_every_tick() {
    use super::super::builtins::{
        BUILTIN_NEXUSPHP_MAINTENANCE_PLUGIN_ID as PLUGIN,
        BUILTIN_NEXUSPHP_MAINTENANCE_PROVIDER_ID as PROVIDER,
    };
    let dir = tempfile::tempdir().unwrap();
    let state = local_api_state(&dir);
    assert!(state.indexer.snapshot().maintenance(PROVIDER).is_some());
    let _worker = start_unfinished_drain(&state, PLUGIN);
    super::super::reconcile::reconcile_pending(&state, 0).unwrap();
    let removed = state.indexer.snapshot();
    assert!(removed.maintenance(PROVIDER).is_none());
    super::super::reconcile::reconcile_pending(&state, 1).unwrap();

    assert_eq!(
        state.store.get_plugin(PLUGIN).unwrap().unwrap().lifecycle,
        PluginLifecycle::Draining,
    );
    assert!(state.indexer.snapshot().maintenance(PROVIDER).is_none());
    assert_eq!(state.indexer.snapshot().generation(), removed.generation());
}
