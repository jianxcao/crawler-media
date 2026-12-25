//! Typed business and plugin notification event builders covering all 7 categories.

use std::collections::BTreeMap;

use domain::{
    FileCoverage, MediaId, NotificationCategory, NotificationMessage, NotificationSeverity,
    PosterSource, SiteId, SubscribeId, UserId, redact_notification_text,
};
use uuid::Uuid;

fn now_ms() -> i64 {
    crate::plugins::events::unix_now_ms_fallback()
}

fn new_event(
    category: NotificationCategory,
    event_kind: &str,
    severity: NotificationSeverity,
    title: impl Into<String>,
    body: impl Into<String>,
) -> NotificationMessage {
    NotificationMessage {
        event_id: Uuid::new_v4().to_string(),
        category,
        event_kind: event_kind.to_string(),
        severity,
        title: title.into(),
        body: body.into(),
        poster: None,
        deep_link: None,
        owner_user_id: None,
        source_plugin_id: None,
        dedupe_key: None,
        occurred_at_ms: now_ms(),
    }
}

// ── Subscribe ───────────────────────────────────────────────────────────────

#[allow(dead_code)]
pub fn subscribe_created(
    subscribe_id: SubscribeId,
    title: &str,
    season_label: Option<&str>,
    media_id: Option<MediaId>,
    owner_user_id: Option<UserId>,
) -> NotificationMessage {
    let body = match season_label.filter(|s| !s.is_empty()) {
        Some(season) => format!("已创建订阅：「{title}」（{season}）"),
        None => format!("已创建订阅：「{title}」"),
    };
    let mut msg = new_event(
        NotificationCategory::Subscribe,
        "subscribe.created",
        NotificationSeverity::Info,
        "新建订阅",
        body,
    );
    msg.poster = media_id.map(PosterSource::Media);
    msg.deep_link = media_id.map(|id| format!("/media/{id}"));
    msg.owner_user_id = owner_user_id;
    msg.dedupe_key = Some(format!("subscribe:{subscribe_id}:created"));
    msg
}

pub fn subscribe_completed(
    subscribe_id: SubscribeId,
    title: &str,
    media_id: Option<MediaId>,
    owner_user_id: Option<UserId>,
) -> NotificationMessage {
    let mut msg = new_event(
        NotificationCategory::Subscribe,
        "subscribe.completed",
        NotificationSeverity::Info,
        "订阅已完成",
        format!("「{title}」已全部入库，订阅目标达成"),
    );
    msg.poster = media_id.map(PosterSource::Media);
    msg.deep_link = media_id.map(|id| format!("/media/{id}"));
    msg.owner_user_id = owner_user_id;
    msg.dedupe_key = Some(format!("subscribe:{subscribe_id}:complete"));
    msg
}

pub fn subscribe_wash_cut_completed(
    subscribe_id: SubscribeId,
    title: &str,
    media_id: Option<MediaId>,
    detail: &str,
    owner_user_id: Option<UserId>,
) -> NotificationMessage {
    let mut msg = new_event(
        NotificationCategory::Subscribe,
        "subscribe.wash_cut_completed",
        NotificationSeverity::Info,
        "洗版已完成",
        format!("「{title}」{detail}"),
    );
    msg.poster = media_id.map(PosterSource::Media);
    msg.deep_link = media_id.map(|id| format!("/media/{id}"));
    msg.owner_user_id = owner_user_id;
    msg.dedupe_key = Some(format!("subscribe:{subscribe_id}:wash_cut_complete"));
    msg
}

pub fn subscribe_next_season_created(
    subscribe_id: SubscribeId,
    next_subscribe_id: SubscribeId,
    title: &str,
    season: u32,
    media_id: Option<MediaId>,
    owner_user_id: Option<UserId>,
) -> NotificationMessage {
    let mut msg = new_event(
        NotificationCategory::Subscribe,
        "subscribe.next_season_created",
        NotificationSeverity::Info,
        "已自动订阅下一季",
        format!("「{title}」第 {season} 季已创建订阅（{next_subscribe_id}）"),
    );
    msg.poster = media_id.map(PosterSource::Media);
    msg.deep_link = media_id.map(|id| format!("/media/{id}"));
    msg.owner_user_id = owner_user_id;
    msg.dedupe_key = Some(format!("subscribe:{subscribe_id}:next_season:{season}"));
    msg
}

pub fn subscribe_probe_exhausted(
    enclosure: &str,
    owner_user_id: Option<UserId>,
    media_id: Option<MediaId>,
    media_title: Option<&str>,
) -> NotificationMessage {
    let safe = redact_notification_text(enclosure);
    let subject = media_title
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| format!("「{t}」"))
        .unwrap_or_default();
    let mut msg = new_event(
        NotificationCategory::Subscribe,
        "subscribe.probe_exhausted",
        NotificationSeverity::Warning,
        "洗版文件无法识别质量",
        format!(
            "{subject}下载完成的文件多次 probe 失败（请检查 ffprobe 或文件是否损坏），已放弃替换在位版本：{safe}"
        ),
    );
    msg.owner_user_id = owner_user_id;
    msg.poster = media_id.map(PosterSource::Media);
    msg.deep_link = media_id.map(|id| format!("/media/{id}"));
    msg
}

// ── Download ────────────────────────────────────────────────────────────────

pub fn download_started(
    title: &str,
    site_name: &str,
    size_bytes: Option<u64>,
    quality: Option<String>,
    subscribe_id: Option<SubscribeId>,
) -> NotificationMessage {
    let mut details = vec![format!("种子：{title}")];
    if !site_name.trim().is_empty() {
        details.push(format!("站点：{site_name}"));
    }
    if let Some(bytes) = size_bytes.filter(|b| *b > 0) {
        details.push(format!("大小：{}", format_bytes(bytes)));
    }
    if let Some(q) = quality.filter(|s| !s.trim().is_empty()) {
        details.push(format!("规格：{q}"));
    }
    if let Some(id) = subscribe_id {
        details.push(format!("关联订阅：{id}"));
    }
    new_event(
        NotificationCategory::Download,
        "download.started",
        NotificationSeverity::Info,
        "开始下载",
        details.join("\n"),
    )
}

pub fn download_failed(title: &str, reason: &str, operation_id: &str) -> NotificationMessage {
    let safe_reason = redact_notification_text(reason);
    let mut msg = new_event(
        NotificationCategory::Download,
        "download.failed",
        NotificationSeverity::Error,
        "下载提交失败",
        format!("种子：{title}\n原因：{safe_reason}"),
    );
    msg.dedupe_key = Some(format!("download:{operation_id}:failed"));
    msg
}

pub fn download_unknown_entered(
    title: &str,
    reason: &str,
    operation_id: &str,
) -> NotificationMessage {
    let safe_reason = redact_notification_text(reason);
    let mut msg = new_event(
        NotificationCategory::Download,
        "download.unknown_entered",
        NotificationSeverity::Warning,
        "下载状态待确认",
        format!("种子：{title}\n说明：{safe_reason}"),
    );
    msg.dedupe_key = Some(format!("download:{operation_id}:unknown"));
    msg
}

pub fn download_unknown_reconciled(
    title: &str,
    resolved_state: &str,
    reason: &str,
    operation_id: &str,
) -> NotificationMessage {
    let safe_reason = redact_notification_text(reason);
    let (severity, state_label) = match resolved_state {
        "submitted" => (NotificationSeverity::Info, "已提交"),
        "rejected" => (NotificationSeverity::Warning, "已拒绝"),
        "failed" => (NotificationSeverity::Error, "失败"),
        other => (NotificationSeverity::Info, other),
    };
    let mut msg = new_event(
        NotificationCategory::Download,
        "download.unknown_reconciled",
        severity,
        format!("下载状态已确认：{state_label}"),
        format!("种子：{title}\n状态：{state_label}\n说明：{safe_reason}"),
    );
    msg.dedupe_key = Some(format!(
        "download:{operation_id}:reconciled:{resolved_state}"
    ));
    msg
}

#[allow(dead_code)]
pub fn downloader_error(downloader_name: &str, reason: &str) -> NotificationMessage {
    let safe_reason = redact_notification_text(reason);
    new_event(
        NotificationCategory::Download,
        "downloader.error",
        NotificationSeverity::Error,
        "下载器异常",
        format!("下载器：{downloader_name}\n原因：{safe_reason}"),
    )
}

pub fn downloader_deleted(orphaned_count: usize) -> NotificationMessage {
    new_event(
        NotificationCategory::Download,
        "downloader.deleted",
        NotificationSeverity::Warning,
        "下载器已删除",
        format!(
            "{orphaned_count} 个在途订阅任务失去下载器，已停止跟踪，可重新搜索提交到其它下载器"
        ),
    )
}

// ── Transfer ────────────────────────────────────────────────────────────────

pub fn transfer_completed(
    media_id: MediaId,
    title: &str,
    episode_range: Option<String>,
    file_count: usize,
    quality_summary: Option<String>,
    owner_user_id: Option<UserId>,
) -> NotificationMessage {
    let mut lines = vec![format!("作品：「{title}」")];
    if let Some(ep) = episode_range.filter(|s| !s.trim().is_empty()) {
        lines.push(format!("范围：{ep}"));
    }
    lines.push(format!("文件：{file_count} 个已入库"));
    if let Some(q) = quality_summary.filter(|s| !s.trim().is_empty()) {
        lines.push(format!("画质：{q}"));
    }
    let mut msg = new_event(
        NotificationCategory::Transfer,
        "transfer.completed",
        NotificationSeverity::Info,
        "入库完成",
        lines.join("\n"),
    );
    msg.poster = Some(PosterSource::Media(media_id));
    msg.deep_link = Some(format!("/media/{media_id}"));
    msg.owner_user_id = owner_user_id;
    msg
}

pub fn transfer_failed(media_id: MediaId, title: &str, errors: &[String]) -> NotificationMessage {
    let summary = errors
        .iter()
        .take(3)
        .map(|e| format!("• {}", redact_notification_text(e)))
        .collect::<Vec<_>>()
        .join("\n");
    let mut msg = new_event(
        NotificationCategory::Transfer,
        "transfer.failed",
        NotificationSeverity::Error,
        "入库转移失败",
        format!("「{title}」出现 {} 项错误：\n{summary}", errors.len()),
    );
    msg.poster = Some(PosterSource::Media(media_id));
    msg.deep_link = Some(format!("/media/{media_id}"));
    msg
}

pub fn transfer_hardlink_fallback(
    media_id: MediaId,
    title: &str,
    fallback_count: u64,
) -> NotificationMessage {
    let mut msg = new_event(
        NotificationCategory::Transfer,
        "transfer.hardlink_fallback",
        NotificationSeverity::Warning,
        "硬链接回退为复制",
        format!(
            "「{title}」有 {fallback_count} 个文件无法硬链接（下载目录与媒体库可能不在同一设备），已改为复制"
        ),
    );
    msg.poster = Some(PosterSource::Media(media_id));
    msg.deep_link = Some(format!("/media/{media_id}"));
    msg
}

#[allow(dead_code)]
pub fn transfer_unidentified(path_summary: &str, count: usize) -> NotificationMessage {
    new_event(
        NotificationCategory::Transfer,
        "transfer.unidentified",
        NotificationSeverity::Warning,
        "发现待认领文件",
        format!("新增 {count} 个未识别文件，请在媒体库中手动认领：{path_summary}"),
    )
}

// ── Library ─────────────────────────────────────────────────────────────────

#[allow(dead_code)]
pub fn library_items_added(
    library_name: &str,
    count: usize,
    sample_titles: &[String],
) -> NotificationMessage {
    let samples = if sample_titles.is_empty() {
        String::new()
    } else {
        format!(
            "\n示例：{}",
            sample_titles
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join("、")
        )
    };
    new_event(
        NotificationCategory::Library,
        "library.items_added",
        NotificationSeverity::Info,
        "媒体库新增内容",
        format!("媒体库「{library_name}」新增 {count} 项媒体{samples}"),
    )
}

pub fn library_deleted(library_id: &str, library_name: &str) -> NotificationMessage {
    let mut msg = new_event(
        NotificationCategory::Library,
        "library.deleted",
        NotificationSeverity::Info,
        "媒体库已删除",
        format!("媒体库「{library_name}」（{library_id}）及其关联索引已清理完成"),
    );
    msg.dedupe_key = Some(format!("library:{library_id}:deleted"));
    msg
}

pub fn library_files_deleted(count: usize, paths: &[String]) -> NotificationMessage {
    let sample = paths
        .iter()
        .take(3)
        .map(|p| format!("• {p}"))
        .collect::<Vec<_>>()
        .join("\n");
    let body = if sample.is_empty() {
        format!("已删除 {count} 个媒体文件")
    } else {
        format!("已删除 {count} 个媒体文件：\n{sample}")
    };
    new_event(
        NotificationCategory::Library,
        "library.files_deleted",
        NotificationSeverity::Info,
        "媒体文件已删除",
        body,
    )
}

// ── Site ────────────────────────────────────────────────────────────────────

pub fn site_checkin_completed(
    site_id: SiteId,
    site_name: &str,
    window_key: &str,
    already_completed: bool,
) -> NotificationMessage {
    let status_text = if already_completed {
        "今日已签到"
    } else {
        "签到成功"
    };
    let mut msg = new_event(
        NotificationCategory::Site,
        "site.checkin_completed",
        NotificationSeverity::Info,
        "站点签到完成",
        format!("站点「{site_name}」{status_text}（周期：{window_key}）"),
    );
    msg.dedupe_key = Some(format!("site:{site_id}:checkin:{window_key}:ok"));
    msg
}

pub fn site_checkin_failed(
    site_id: SiteId,
    site_name: &str,
    window_key: &str,
    reason: &str,
) -> NotificationMessage {
    let safe_reason = redact_notification_text(reason);
    let mut msg = new_event(
        NotificationCategory::Site,
        "site.checkin_failed",
        NotificationSeverity::Error,
        "站点签到失败",
        format!("站点「{site_name}」签到失败（周期：{window_key}）\n原因：{safe_reason}"),
    );
    msg.dedupe_key = Some(format!("site:{site_id}:checkin:{window_key}:fail"));
    msg
}

pub fn site_auth_failed(site_id: SiteId, site_name: &str, reason: &str) -> NotificationMessage {
    let safe_reason = redact_notification_text(reason);
    let mut msg = new_event(
        NotificationCategory::Site,
        "site.auth_failed",
        NotificationSeverity::Error,
        "站点凭据失效",
        format!("站点「{site_name}」登录状态失效或触发验证挑战\n详情：{safe_reason}"),
    );
    msg.dedupe_key = Some(format!("site:{site_id}:auth_failed"));
    msg
}

// ── Plugin ──────────────────────────────────────────────────────────────────

fn sanitize_deep_link(raw: &str) -> Option<String> {
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
    if !cleaned.starts_with('/') || cleaned.starts_with("//") {
        return None;
    }
    let redacted = redact_notification_text(&cleaned);
    let capped: String = redacted.chars().take(512).collect();
    (capped.starts_with('/') && !capped.starts_with("//")).then_some(capped)
}

pub fn plugin_message(
    plugin_id: &str,
    title: impl Into<String>,
    body: impl Into<String>,
    severity: NotificationSeverity,
    deep_link: Option<String>,
) -> NotificationMessage {
    let mut msg = new_event(
        NotificationCategory::Plugin,
        "plugin.message",
        severity,
        redact_notification_text(&title.into()),
        redact_notification_text(&body.into()),
    );
    msg.deep_link = deep_link.and_then(|s| sanitize_deep_link(&s));
    msg.source_plugin_id = Some(plugin_id.to_string());
    msg
}

pub fn plugin_alert(
    plugin_id: &str,
    event_kind: &str,
    title: impl Into<String>,
    body: impl Into<String>,
) -> NotificationMessage {
    let mut msg = new_event(
        NotificationCategory::Plugin,
        event_kind,
        NotificationSeverity::Warning,
        redact_notification_text(&title.into()),
        redact_notification_text(&body.into()),
    );
    msg.source_plugin_id = Some(plugin_id.to_string());
    msg
}

pub fn plugin_alert_deduped(
    plugin_id: &str,
    event_kind: &str,
    title: impl Into<String>,
    body: impl Into<String>,
    dedupe_key: impl Into<String>,
) -> NotificationMessage {
    let mut msg = plugin_alert(plugin_id, event_kind, title, body);
    msg.dedupe_key = Some(dedupe_key.into());
    msg
}

// ── Other ───────────────────────────────────────────────────────────────────

#[allow(dead_code)]
pub fn other_system(title: impl Into<String>, body: impl Into<String>) -> NotificationMessage {
    new_event(
        NotificationCategory::Other,
        "other.system",
        NotificationSeverity::Info,
        title,
        body,
    )
}

// ── Transfer Formatting Helpers ─────────────────────────────────────────────

pub fn format_episode_range(files: &[FileCoverage]) -> Option<String> {
    let mut by_season: BTreeMap<i32, Vec<i32>> = BTreeMap::new();
    for coverage in files {
        for unit in &coverage.units {
            if !unit.is_whole() && unit.season >= 0 && unit.episode > 0 {
                by_season.entry(unit.season).or_default().push(unit.episode);
            }
        }
    }
    if by_season.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for (season, mut eps) in by_season {
        eps.sort_unstable();
        eps.dedup();
        parts.push(format_season_episodes(season, &eps));
    }
    Some(parts.join(" "))
}

fn format_season_episodes(season: i32, eps: &[i32]) -> String {
    if eps.is_empty() {
        return format!("S{season:02}");
    }
    let mut ranges = Vec::new();
    let mut start = eps[0];
    let mut end = eps[0];
    for &ep in &eps[1..] {
        if ep == end + 1 {
            end = ep;
        } else {
            ranges.push((start, end));
            start = ep;
            end = ep;
        }
    }
    ranges.push((start, end));
    ranges
        .into_iter()
        .map(|(s, e)| {
            if s == e {
                format!("S{season:02}E{s:02}")
            } else {
                format!("S{season:02}E{s:02}-E{e:02}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn extract_quality_summary(files: &[FileCoverage]) -> Option<String> {
    let mut tokens: Vec<String> = Vec::new();
    let push_unique = |tokens: &mut Vec<String>, val: &str| {
        let trimmed = val.trim();
        if !trimmed.is_empty() && !tokens.iter().any(|t| t.eq_ignore_ascii_case(trimmed)) {
            tokens.push(trimmed.to_string());
        }
    };
    for coverage in files {
        if let Some(res) = coverage.file.resolution.as_deref() {
            push_unique(&mut tokens, res);
        }
        if let Some(hdr) = coverage.file.hdr.as_deref() {
            push_unique(&mut tokens, hdr);
        }
    }
    if tokens.is_empty() {
        for coverage in files {
            if let Some(q) = coverage.file.release_quality.as_deref() {
                push_unique(&mut tokens, q);
            }
        }
    }
    (!tokens.is_empty()).then(|| tokens.join(" / "))
}

fn format_bytes(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= GIB {
        format!("{:.2} GiB", bytes as f64 / GIB)
    } else if bytes as f64 >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_message_sanitizes_deep_link_control_chars_secrets_and_length() {
        let dirty = format!(
            "/plugins/foo?token=secret_123\r\nInjected:1{}",
            "a".repeat(600)
        );
        let msg = plugin_message(
            "org.test",
            "t",
            "b",
            NotificationSeverity::Info,
            Some(dirty),
        );
        let link = msg.deep_link.expect("valid leading slash link");
        assert!(!link.contains('\r') && !link.contains('\n'));
        assert!(!link.contains("secret_123"));
        assert!(link.chars().count() <= 512, "len={}", link.chars().count());
    }

    #[test]
    fn download_messages_use_seed_terminology() {
        let s = download_started("Dune", "Demo", None, None, None);
        assert!(s.body.contains("种子：Dune"), "body={}", s.body);
        assert!(!s.body.contains("资源："), "body={}", s.body);
        let f = download_failed("Dune", "err", "op-1");
        assert!(f.body.contains("种子：Dune"), "body={}", f.body);
        assert!(!f.body.contains("资源："), "body={}", f.body);
        let u = download_unknown_entered("Dune", "timeout", "op-1");
        assert_eq!(u.event_kind, "download.unknown_entered");
        assert_eq!(u.title, "下载状态待确认");
        assert_eq!(u.dedupe_key.as_deref(), Some("download:op-1:unknown"));
        assert!(u.body.contains("种子：Dune"), "body={}", u.body);
        let r = download_unknown_reconciled("Dune", "submitted", "confirmed", "op-1");
        assert_eq!(r.event_kind, "download.unknown_reconciled");
        assert_eq!(
            r.dedupe_key.as_deref(),
            Some("download:op-1:reconciled:submitted")
        );
        assert!(r.title.contains("已提交"), "title={}", r.title);
    }

    #[test]
    fn subscribe_probe_exhausted_attaches_owner_and_media() {
        let owner = UserId::new();
        let media = MediaId::new();
        let msg = subscribe_probe_exhausted(
            "https://example.com/dl?passkey=secret_pw",
            Some(owner),
            Some(media),
            Some("Dune"),
        );
        assert_eq!(msg.owner_user_id, Some(owner));
        assert_eq!(msg.poster, Some(PosterSource::Media(media)));
        assert_eq!(
            msg.deep_link.as_deref(),
            Some(format!("/media/{media}")).as_deref()
        );
        assert!(msg.body.contains("Dune"));
        assert!(!msg.body.contains("secret_pw"));
        let alert = plugin_alert_deduped(
            "org.demo",
            "plugin.event.download.after",
            "t",
            "b",
            "plugin:org.demo:outbox:evt-1",
        );
        assert_eq!(
            alert.dedupe_key.as_deref(),
            Some("plugin:org.demo:outbox:evt-1")
        );
    }
}
