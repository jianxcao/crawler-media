// CaptureFailure carries in-depth diagnostic CaptureMetrics; boxed variants are deferred
// to prevent breaking serialized telemetry across crate boundaries.
#![allow(clippy::result_large_err)]

pub mod adaptive;
pub mod boundary;
mod cancellable_dns;
mod cancellable_http;
mod candidate_quality;
pub mod capture_profile;
pub mod chapter;
pub mod fingerprint;
pub mod matcher;
pub mod media_read;
pub mod redirect;
pub mod target;
pub mod types;
mod work_control;
pub use work_control::WorkControl;

pub use adaptive::{
    EpisodeDescriptor, EpisodeEvidence, SamplingMode, SamplingPolicy, SegmentKind,
    SourceCostSummary, TemplateContext, TemplateModel, TemplateReference, VerificationOutcome,
    VerifiedInterval, WindowDecision, build_season_models, plan_episode_window,
    select_seed_episodes, verify_template_window,
};

pub use chapter::{
    annotate_chapters, build_complete_timeline_chapters, classify_chapter_title, probe_chapters,
    probe_chapters_controlled,
};
pub use fingerprint::{
    AudioFingerprint, CaptureFailure, CaptureFailureKind, CaptureMetrics, CaptureRequest,
    CaptureSourceFacts, CapturedFingerprint, ChromaprintEngine, FINGERPRINT_ALGORITHM_VERSION,
    FingerprintCaptureEngine, FingerprintEngine, InputBytesSource, MAX_MATCH_DURATION_SECS,
    MIN_MATCH_DURATION_SECS, PairFingerprintDecision, PcmTimeline, QuantizedPcmMapping,
    SampleWindow, extract_audio_fingerprint, extract_audio_fingerprint_at,
    extract_audio_fingerprint_at_with, find_common_segment, find_common_segment_with,
};
pub use matcher::{
    match_episodes_fingerprints, match_episodes_fingerprints_with, match_episodes_outros,
    match_episodes_outros_with,
};
pub use target::{
    DEFAULT_PROBE_UA, ProbeTarget, active_probe_ua, read_strm_url, set_custom_probe_ua,
};
pub use types::{Chapter, ChapterMarker, CommonSegment, DetectedIntro, DetectedOutro, MarkerType};

#[doc(hidden)]
pub mod http_test_hooks {
    pub use crate::cancellable_dns::{
        DnsLookupHook, DnsPoolStats, dns_pool_stats_for_test, set_dns_lookup_hook_for_test,
    };
    #[cfg(unix)]
    pub use crate::cancellable_http::{
        PendingTcpHandshake, PendingTcpHandshakeRelease, TcpConnectHook,
        set_tcp_connect_hook_for_test,
    };
}
