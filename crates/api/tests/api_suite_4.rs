//! Consolidated integration test suite to reduce redundant linker artifacts.
#![allow(clippy::duplicate_mod, clippy::module_inception)]

#[path = "arrivals_runtime.rs"]
mod arrivals_runtime;
#[path = "bounded_work_acceptance.rs"]
mod bounded_work_acceptance;
#[path = "brushflow_boost.rs"]
mod brushflow_boost;
#[path = "builtin_boost_cycle.rs"]
mod builtin_boost_cycle;
#[path = "catalog_refresh_unified.rs"]
mod catalog_refresh_unified;
#[path = "collections_api_reads.rs"]
mod collections_api_reads;
#[path = "facets_budget.rs"]
mod facets_budget;
#[path = "fingerprint_comparison_measurement.rs"]
mod fingerprint_comparison_measurement;
#[path = "jellyfin_coarse_routes.rs"]
mod jellyfin_coarse_routes;
#[path = "jellyfin_paged_metadata.rs"]
mod jellyfin_paged_metadata;
#[path = "jellyfin_stream_binding.rs"]
mod jellyfin_stream_binding;
#[path = "jobs_layout.rs"]
mod jobs_layout;
#[path = "library_artwork_deletion.rs"]
mod library_artwork_deletion;
#[path = "library_optional_probe_switches.rs"]
mod library_optional_probe_switches;
#[path = "library_read_concurrency.rs"]
mod library_read_concurrency;
#[path = "library_removal_cover_purge.rs"]
mod library_removal_cover_purge;
#[path = "library_safety_acceptance.rs"]
mod library_safety_acceptance;
#[path = "maintenance_config.rs"]
mod maintenance_config;
#[path = "maintenance_reporting.rs"]
mod maintenance_reporting;
#[path = "maintenance_writer_isolation.rs"]
mod maintenance_writer_isolation;
#[path = "marker_standalone_control.rs"]
mod marker_standalone_control;
#[path = "metadata_language_operation.rs"]
mod metadata_language_operation;
#[path = "notification_api_and_plugins.rs"]
mod notification_api_and_plugins;
#[path = "notification_hub.rs"]
mod notification_hub;
#[path = "notification_interactive.rs"]
mod notification_interactive;
#[path = "notification_telegram.rs"]
mod notification_telegram;
#[path = "notification_wecom_app.rs"]
mod notification_wecom_app;
#[path = "notification_wecom_bot.rs"]
mod notification_wecom_bot;
#[path = "notification_wecom_bot_lifecycle.rs"]
mod notification_wecom_bot_lifecycle;
#[path = "notification_weixin_ilink.rs"]
mod notification_weixin_ilink;
#[path = "playback_history_page.rs"]
mod playback_history_page;
#[path = "plugin_browser_adapter.rs"]
mod plugin_browser_adapter;
#[path = "plugin_core_slice_c_r11.rs"]
mod plugin_core_slice_c_r11;
#[path = "plugin_core_slice_c_r4.rs"]
mod plugin_core_slice_c_r4;
#[path = "plugin_core_slice_c_r8.rs"]
mod plugin_core_slice_c_r8;
#[path = "plugin_hook_catalog.rs"]
mod plugin_hook_catalog;
#[path = "plugin_http_lifecycle_upgrade.rs"]
mod plugin_http_lifecycle_upgrade;
#[path = "plugin_lifecycle_races.rs"]
mod plugin_lifecycle_races;
#[path = "plugin_p1c_recovery.rs"]
mod plugin_p1c_recovery;
#[path = "plugin_remote_repository.rs"]
mod plugin_remote_repository;
#[path = "plugin_security_remediation.rs"]
mod plugin_security_remediation;
#[path = "plugin_slice_d_r2.rs"]
mod plugin_slice_d_r2;
#[path = "plugin_slice_d_r9.rs"]
mod plugin_slice_d_r9;
#[path = "plugin_slice_e_r12.rs"]
mod plugin_slice_e_r12;
#[path = "plugin_slice_e_r9.rs"]
mod plugin_slice_e_r9;
#[path = "plugin_ui_review_remediation.rs"]
mod plugin_ui_review_remediation;
#[path = "poster_cache_capacity.rs"]
mod poster_cache_capacity;
#[path = "process_plugin_proxy.rs"]
mod process_plugin_proxy;
#[path = "process_plugin_supervisor.rs"]
mod process_plugin_supervisor;
#[path = "protocol_paging_totals.rs"]
mod protocol_paging_totals;
#[path = "read_paths_bounded.rs"]
mod read_paths_bounded;
#[path = "removal_contracts.rs"]
mod removal_contracts;
#[path = "review_remediation_downloader.rs"]
mod review_remediation_downloader;
#[path = "scan_budget_recovery.rs"]
mod scan_budget_recovery;
#[path = "scan_scope.rs"]
mod scan_scope;
#[path = "search_presets_and_categories.rs"]
mod search_presets_and_categories;
#[path = "site_maintenance_eof_challenge.rs"]
mod site_maintenance_eof_challenge;
#[path = "source_observation_liveness.rs"]
mod source_observation_liveness;
#[path = "storage_subscription_runtime.rs"]
mod storage_subscription_runtime;
#[path = "strm_transition.rs"]
mod strm_transition;
#[path = "studio_brands_contract.rs"]
mod studio_brands_contract;
#[path = "subscribe_search_keywords.rs"]
mod subscribe_search_keywords;
#[path = "sync_http_runtime.rs"]
mod sync_http_runtime;
#[path = "ui.rs"]
mod ui;
#[path = "users.rs"]
mod users;
#[path = "watch_strm_source.rs"]
mod watch_strm_source;
