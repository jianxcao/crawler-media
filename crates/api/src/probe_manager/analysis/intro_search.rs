//! Finite independent captures; no PCM or timeline is joined across windows.
use marker::{SampleWindow, SegmentKind};
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(in crate::probe_manager) struct KindSearch {
    pub kind: SegmentKind,
    pub windows: Vec<SampleWindow>,
    /// Distinct windows already attempted/consumed (including out-of-bounds
    /// windows from earlier durations or previous jobs).
    #[serde(default)]
    pub consumed_windows: Vec<SampleWindow>,
    /// Physical attempts from previous jobs that owned this same search.
    #[serde(default)]
    pub prior_attempts: usize,
    pub pending: Option<SampleWindow>,
    #[serde(default)]
    pub pending_phase: Option<String>,
    pub terminal_reason: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deferred_for_siblings: bool,
}
impl KindSearch {
    pub fn new(kind: SegmentKind, window: SampleWindow, phase: &str) -> Self {
        Self {
            kind,
            windows: vec![],
            consumed_windows: vec![],
            prior_attempts: 0,
            pending: Some(window),
            pending_phase: Some(phase.to_string()),
            terminal_reason: None,
            deferred_for_siblings: false,
        }
    }
    pub fn record(&mut self, window: SampleWindow) {
        if !self.windows.contains(&window) {
            self.windows.push(window);
        }
    }
    pub fn record_consumed(&mut self, window: SampleWindow) {
        if !self.consumed_windows.contains(&window) {
            self.consumed_windows.push(window);
        }
    }
    pub fn distinct_window_count(&self) -> usize {
        self.consumed_windows
            .iter()
            .chain(self.windows.iter())
            .map(|w| (w.start_ms, w.end_ms))
            .collect::<std::collections::HashSet<_>>()
            .len()
    }
    pub fn next(&self, duration: Option<i64>, max_windows: usize) -> Option<SampleWindow> {
        if self.pending.is_some() || self.distinct_window_count() >= max_windows {
            return None;
        }
        let bound = duration.filter(|d| *d > 0).unwrap_or(600_000).min(600_000);
        [(0, 180_000), (120_000, 420_000), (300_000, 600_000)]
            .into_iter()
            .map(|(start, end)| SampleWindow::new(start, end.min(bound)))
            .find(|window| {
                window.end_ms > window.start_ms
                    && !self
                        .windows
                        .iter()
                        .any(|old| old.start_ms <= window.start_ms && old.end_ms >= window.end_ms)
            })
    }
}
pub(super) fn name(kind: SegmentKind) -> &'static str {
    match kind {
        SegmentKind::Intro => "intro",
        SegmentKind::Outro => "outro",
    }
}
pub(in crate::probe_manager) fn complete_or_clean_eof_pcm(
    capture: &marker::CapturedFingerprint,
    duration_ms: Option<i64>,
) -> bool {
    marker::boundary::evidence::complete_eof_pcm(capture, duration_ms)
}
pub(super) fn eligible(evidence: &marker::EpisodeEvidence) -> bool {
    let capture = &evidence.capture;
    matches!(capture.metrics.time_mapping_version, 3 | 4)
        && capture.metrics.pcm_timeline == marker::PcmTimeline::Contiguous
        && capture.metrics.source_facts.is_some()
        && marker::boundary::evidence::candidate_pcm_coverage(capture).is_some()
        && if capture.metrics.time_mapping_version == 3 {
            capture
                .metrics
                .contiguous_pcm_start_ms
                .is_some_and(|start| {
                    start >= capture.window.start_ms
                        && start - capture.window.start_ms
                            <= marker::boundary::evidence::MAX_START_PACKET_SKEW_MS
                })
                && complete_or_clean_eof_pcm(capture, evidence.duration_ms)
        } else {
            marker::boundary::evidence::capture_origin_covers_request_start(capture)
                && complete_or_clean_eof_pcm(capture, evidence.duration_ms)
        }
}
