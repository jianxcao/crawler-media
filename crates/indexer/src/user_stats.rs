use scraper::node::Node;
use scraper::{ElementRef, Html, Selector};

use crate::IndexerError;

/// Parsed user account statistics from a site homepage or profile API.
/// Unknown or unavailable fields remain `None` (never fabricated as `0`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SiteUserStatsDetail {
    pub uploaded: Option<u64>,
    pub downloaded: Option<u64>,
    pub ratio: Option<f64>,
    pub bonus: Option<f64>,
    pub seeding: Option<u32>,
    pub seeding_size: Option<u64>,
    pub username: Option<String>,
    pub user_level: Option<String>,
}

/// Parse full NexusPHP user statistics from `index.php` HTML.
pub(crate) fn parse_nexusphp_user_stats_detail(
    html: &str,
) -> Result<Option<SiteUserStatsDetail>, IndexerError> {
    let doc = Html::parse_document(html);
    if looks_like_login_page(&doc, html) {
        return Err(IndexerError::Parse(
            "站点 Cookie 已过期或失效，无法读取用户统计".into(),
        ));
    }

    let structured = extract_uploader_stats_from_dom(&doc);
    let icon_metrics = extract_icon_labeled_metrics(&doc);
    let (container_text_opt, is_dedicated_container) = extract_stats_container_text(&doc);
    let container_text = container_text_opt
        .unwrap_or_else(|| doc.root_element().text().collect::<Vec<_>>().join(" "));
    let compact = normalize_whitespace(&container_text);

    let uploaded = structured
        .as_ref()
        .and_then(|s| s.uploaded)
        .or(icon_metrics.uploaded)
        .or_else(|| find_metric_bytes(&compact, &["上传量", "上传", "Uploaded", "Up:", "上行"]));
    let mut downloaded = structured
        .as_ref()
        .and_then(|s| s.downloaded)
        .or(icon_metrics.downloaded)
        .or_else(|| {
            find_metric_bytes(&compact, &["下载量", "下载", "Downloaded", "Down:", "下行"])
        });
    if downloaded.is_none()
        && uploaded.is_some()
        && (compact.contains("下载") || compact.contains("Downloaded"))
    {
        downloaded = Some(0);
    }
    let (parsed_ratio, ratio_is_infinite) = find_metric_ratio(&compact, &["分享率", "Ratio"]);
    let mut ratio = icon_metrics.ratio.or(parsed_ratio);
    if ratio.is_none()
        && !ratio_is_infinite
        && let (Some(u), Some(d)) = (uploaded, downloaded)
        && d > 0
    {
        ratio = Some(((u as f64 / d as f64) * 1000.0).round() / 1000.0);
    }
    let bonus = structured
        .as_ref()
        .and_then(|s| s.bonus)
        .or(icon_metrics.bonus)
        .or_else(|| {
            find_metric_number(
                &compact,
                &[
                    "魔力值",
                    "猫粮",
                    "爆米花",
                    "憨豆",
                    "魔力",
                    "做种积分",
                    "Bonus",
                ],
            )
        });
    let seeding_size = find_metric_bytes(&compact, &["当前做种体积", "做种体积", "Seeding Size"]);
    let seeding = structured
        .as_ref()
        .and_then(|s| s.seeding)
        .or(icon_metrics.seeding)
        .or_else(|| extract_seeding_count_from_dom(&doc))
        .or_else(|| {
            find_metric_u32(
                &compact,
                &["当前做种", "做种数", "Seeding"],
                seeding_size.is_some(),
            )
        });
    let (dom_username, dom_level) = extract_user_identity(&doc);
    let username = structured
        .as_ref()
        .and_then(|s| s.username.clone())
        .or(dom_username);
    let label_level = is_dedicated_container
        .then(|| find_colon_label_text(&compact, &["等级", "Class", "Level"]))
        .flatten();
    let user_level = structured
        .as_ref()
        .and_then(|s| s.user_level.clone())
        .or(label_level)
        .or(dom_level);

    if uploaded.is_none()
        && downloaded.is_none()
        && ratio.is_none()
        && bonus.is_none()
        && seeding.is_none()
        && seeding_size.is_none()
        && username.is_none()
    {
        return Ok(None);
    }

    Ok(Some(SiteUserStatsDetail {
        uploaded,
        downloaded,
        ratio,
        bonus,
        seeding,
        seeding_size,
        username,
        user_level,
    }))
}

/// Parse M-Team `/api/member/profile` JSON response into `SiteUserStatsDetail`.
pub(crate) fn parse_mteam_user_stats_detail(
    body: &str,
) -> Result<Option<SiteUserStatsDetail>, IndexerError> {
    let value: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| IndexerError::Parse(format!("M-Team 用户统计 JSON 解析失败: {e}")))?;
    let code = value
        .get("code")
        .and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
        .unwrap_or_default();
    if code != "0" {
        let msg = value
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown");
        return Err(IndexerError::Parse(format!(
            "M-Team 用户统计接口返回异常 ({code}): {msg}"
        )));
    }
    let Some(data) = value.get("data").and_then(serde_json::Value::as_object) else {
        return Ok(None);
    };
    let member_count = data
        .get("memberCount")
        .and_then(serde_json::Value::as_object);
    let uploaded = member_count.and_then(|mc| json_as_u64(mc.get("uploaded")));
    let downloaded = member_count.and_then(|mc| json_as_u64(mc.get("downloaded")));
    let ratio = member_count
        .and_then(|mc| json_as_f64(mc.get("shareRate")))
        .filter(|r| r.is_finite() && *r >= 0.0);
    let bonus = member_count
        .and_then(|mc| json_as_f64(mc.get("bonus")))
        .filter(|b| b.is_finite() && *b >= 0.0);
    let username = data
        .get("username")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let user_level = data.get("role").and_then(|v| {
        v.as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| v.as_i64().map(|n| n.to_string()))
    });
    Ok(Some(SiteUserStatsDetail {
        uploaded,
        downloaded,
        ratio,
        bonus,
        seeding: None,
        seeding_size: None,
        username,
        user_level,
    }))
}

fn json_as_u64(val: Option<&serde_json::Value>) -> Option<u64> {
    let v = val?;
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    if let Some(f) = v.as_f64()
        && f.is_finite()
        && f >= 0.0
    {
        return Some(f.round() as u64);
    }
    let s = v.as_str()?.trim();
    if let Ok(n) = s.parse::<u64>() {
        return Some(n);
    }
    s.parse::<f64>()
        .ok()
        .filter(|f| f.is_finite() && *f >= 0.0)
        .map(|f| f.round() as u64)
}

fn json_as_f64(val: Option<&serde_json::Value>) -> Option<f64> {
    let v = val?;
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
}

fn looks_like_login_page(doc: &Html, body: &str) -> bool {
    if body.contains("logout.php") || body.contains("data-uploader-actions") {
        return false;
    }
    if let Ok(sel) = Selector::parse("form[action*='login'], form[action*='takelogin']")
        && doc.select(&sel).next().is_some()
    {
        return true;
    }
    false
}

fn extract_uploader_stats_from_dom(doc: &Html) -> Option<SiteUserStatsDetail> {
    let sel = Selector::parse("[data-uploader-stats]").ok()?;
    let el = doc.select(&sel).next()?;
    let raw_json = el.value().attr("data-uploader-stats")?;
    let items: Vec<serde_json::Value> = serde_json::from_str(raw_json).ok()?;
    let mut out = SiteUserStatsDetail::default();
    let mut seeding_bonus: Option<f64> = None;

    for item in items {
        let label = item
            .get("label")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim();
        let value = item
            .get("value")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim();
        let tone = item
            .get("tone")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim();
        if tone == "uploaded" || label.contains("上传") {
            if out.uploaded.is_none() {
                out.uploaded = parse_size_prefix(value);
            }
        } else if tone == "downloaded" || label.contains("下载") {
            if out.downloaded.is_none() {
                out.downloaded = parse_size_prefix(value);
            }
        } else if tone == "bonus"
            || label.contains("爆米花")
            || label.contains("魔力")
            || label.contains("猫粮")
        {
            if out.bonus.is_none() {
                out.bonus = parse_f64_prefix(value);
            }
        } else if tone == "seeding-bonus" || label.contains("做种积分") {
            if seeding_bonus.is_none() {
                seeding_bonus = parse_f64_prefix(value);
            }
        } else if (tone == "active" || label.contains("活跃"))
            && out.seeding.is_none()
            && let Some(idx) = value.find('↑')
        {
            let tail = value[idx + '↑'.len_utf8()..].trim_start();
            out.seeding = parse_u32_prefix(tail);
        }
    }
    if out.bonus.is_none() {
        out.bonus = seeding_bonus;
    }
    out.username = el
        .value()
        .attr("data-uploader-label")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    out.user_level = el
        .value()
        .attr("data-uploader-badge")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            el.value().attr("data-uploader-accent").and_then(|cls| {
                cls.split_whitespace()
                    .find_map(|tok| tok.strip_suffix("_Name"))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
        });
    Some(out)
}

fn extract_icon_labeled_metrics(doc: &Html) -> SiteUserStatsDetail {
    let mut out = SiteUserStatsDetail::default();
    let Ok(sel) =
        Selector::parse("#user-info-scroll img[alt], #info_block img[alt], .user-info img[alt]")
    else {
        return out;
    };
    for img in doc.select(&sel) {
        let Some(alt) = img.value().attr("alt").map(str::trim) else {
            continue;
        };
        let Some(parent) = img.parent().and_then(ElementRef::wrap) else {
            continue;
        };
        let text = normalize_whitespace(&parent.text().collect::<Vec<_>>().join(" "));
        match alt {
            "上传" | "上传量" if out.uploaded.is_none() => {
                out.uploaded = parse_size_prefix(text.trim());
            }
            "下载" | "下载量" if out.downloaded.is_none() => {
                out.downloaded = parse_size_prefix(text.trim());
            }
            "做种数" | "当前做种" if out.seeding.is_none() => {
                out.seeding = parse_u32_prefix(text.trim());
            }
            "憨豆" | "魔力值" | "魔力" | "爆米花" | "猫粮" if out.bonus.is_none() => {
                out.bonus = parse_f64_prefix(text.trim());
            }
            "分享率" if out.ratio.is_none() => {
                let (r, _) = find_metric_ratio(&text, &["分享率", "Ratio"]);
                out.ratio = r.or_else(|| parse_f64_prefix(text.trim()));
            }
            _ => {}
        }
    }
    out
}

fn extract_stats_container_text(doc: &Html) -> (Option<String>, bool) {
    for selector_str in [
        "#info_block",
        "#user-info-scroll",
        ".user-info",
        ".site-userbar",
        "#outer",
    ] {
        if let Ok(sel) = Selector::parse(selector_str)
            && let Some(el) = doc.select(&sel).next()
        {
            let text = el.text().collect::<Vec<_>>().join(" ");
            if text.contains("上传")
                || text.contains("Uploaded")
                || text.contains("下载")
                || text.contains("Downloaded")
            {
                return (Some(text), selector_str != "#outer");
            }
        }
    }
    (None, false)
}

fn extract_user_identity(doc: &Html) -> (Option<String>, Option<String>) {
    for selector_str in [
        "#info_block a[href*='userdetails.php']",
        ".user-info a[href*='userdetails.php']",
        ".site-userbar a[href*='userdetails.php']",
        "a[href*='userdetails.php']",
    ] {
        let Ok(sel) = Selector::parse(selector_str) else {
            continue;
        };
        if let Some(el) = doc.select(&sel).next() {
            let name = el.text().collect::<Vec<_>>().join(" ").trim().to_string();
            let username = (!name.is_empty()).then_some(name);
            let level = el.value().attr("class").and_then(|cls| {
                cls.split_whitespace()
                    .find_map(|tok| tok.strip_suffix("_Name"))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            });
            return (username, level);
        }
    }
    (None, None)
}

fn extract_seeding_count_from_dom(doc: &Html) -> Option<u32> {
    if let Ok(sel) = Selector::parse("a[href*='type=seeding'], a[href*='seeding']") {
        for el in doc.select(&sel) {
            let text = el.text().collect::<Vec<_>>().join(" ");
            if let Some(n) = parse_u32_prefix(text.trim()) {
                return Some(n);
            }
        }
    }
    let sel = Selector::parse(
        "img.arrowup, img[title*='当前做种'], img[alt*='Torrents seeding'], font[title*='当前做种'], span[title*='当前做种']",
    )
    .ok()?;
    for el in doc.select(&sel) {
        let text = el.text().collect::<Vec<_>>().join(" ");
        if let Some(n) = parse_u32_prefix(text.trim()) {
            return Some(n);
        }
        for sib in el.next_siblings() {
            match sib.value() {
                Node::Text(t) => {
                    let trimmed = t.replace('\u{a0}', " ");
                    let trimmed = trimmed.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Some(n) = parse_u32_prefix(trimmed) {
                        return Some(n);
                    }
                    break;
                }
                Node::Element(_) => break,
                _ => {}
            }
        }
    }
    None
}

fn normalize_whitespace(input: &str) -> String {
    input
        .replace('\u{a0}', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn find_metric_bytes(text: &str, labels: &[&str]) -> Option<u64> {
    for label in labels {
        let mut search_from = 0usize;
        while let Some(pos) = find_case_insensitive(&text[search_from..], label) {
            let after_idx = search_from + pos + label.len();
            let tail = text[after_idx..]
                .trim_start_matches([' ', ':', '：', '\t', '[', ']'])
                .trim_start();
            if let Some(bytes) = parse_size_prefix(tail) {
                return Some(bytes);
            }
            search_from = after_idx;
        }
    }
    None
}

fn skip_inline_annotations(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if s.starts_with('(') {
            if let Some(end) = s.find(')')
                && end <= 64
            {
                s = &s[end + 1..];
                continue;
            }
        } else if s.starts_with('（') {
            if let Some(end) = s.find('）')
                && end <= 64
            {
                s = &s[end + '）'.len_utf8()..];
                continue;
            }
        } else if s.starts_with('[') {
            if let Some(end) = s.find(']')
                && end <= 64
            {
                s = &s[end + 1..];
                continue;
            }
        } else if s.starts_with('【')
            && let Some(end) = s.find('】')
            && end <= 64
        {
            s = &s[end + '】'.len_utf8()..];
            continue;
        }
        break;
    }
    s.trim_start_matches([' ', ':', '：', '\t', '[', ']'])
        .trim_start()
}

fn find_metric_ratio(text: &str, labels: &[&str]) -> (Option<f64>, bool) {
    for label in labels {
        let mut search_from = 0usize;
        while let Some(pos) = find_case_insensitive(&text[search_from..], label) {
            let after_idx = search_from + pos + label.len();
            let tail = text[after_idx..]
                .trim_start_matches([' ', ':', '：', '\t', '[', ']'])
                .trim_start();
            if tail.starts_with("无限")
                || tail.starts_with('∞')
                || tail.to_ascii_lowercase().starts_with("inf")
            {
                return (None, true);
            }
            if let Some(val) = parse_f64_prefix(tail) {
                return (Some(val), false);
            }
            search_from = after_idx;
        }
    }
    (None, false)
}

fn find_metric_number(text: &str, labels: &[&str]) -> Option<f64> {
    for label in labels {
        let mut search_from = 0usize;
        while let Some(pos) = find_case_insensitive(&text[search_from..], label) {
            let after_idx = search_from + pos + label.len();
            let tail = skip_inline_annotations(&text[after_idx..]);
            if tail.starts_with("无限")
                || tail.starts_with('∞')
                || tail.to_ascii_lowercase().starts_with("inf")
            {
                return None;
            }
            if let Some(val) = parse_f64_prefix(tail) {
                return Some(val);
            }
            search_from = after_idx;
        }
    }
    None
}

fn find_metric_u32(text: &str, labels: &[&str], has_seeding_size: bool) -> Option<u32> {
    for label in labels {
        let mut search_from = 0usize;
        while let Some(pos) = find_case_insensitive(&text[search_from..], label) {
            let after_idx = search_from + pos + label.len();
            let tail = text[after_idx..].trim_start();
            if *label == "做种"
                && (tail.starts_with("积分") || (has_seeding_size && tail.starts_with("体积")))
            {
                search_from = after_idx;
                continue;
            }
            let num_tail = tail
                .trim_start_matches([' ', ':', '：', '\t', '[', ']'])
                .trim_start();
            if let Some(n) = parse_u32_prefix(num_tail)
                && !is_size_unit_after_number(num_tail)
            {
                return Some(n);
            }
            search_from = after_idx;
        }
    }
    None
}

fn find_colon_label_text(text: &str, labels: &[&str]) -> Option<String> {
    for label in labels {
        let mut search_from = 0usize;
        while let Some(pos) = find_case_insensitive(&text[search_from..], label) {
            let after_idx = search_from + pos + label.len();
            let after = text[after_idx..].trim_start_matches([' ', '\t']);
            let Some(tail) = after
                .strip_prefix(':')
                .or_else(|| after.strip_prefix('：'))
                .map(str::trim_start)
            else {
                search_from = after_idx;
                continue;
            };
            if tail.is_empty() {
                search_from = after_idx;
                continue;
            }
            let mut parts = Vec::new();
            for tok in tail.split_whitespace().take(3) {
                if is_next_metric_label(tok) {
                    break;
                }
                parts.push(tok);
            }
            if !parts.is_empty() {
                return Some(parts.join(" "));
            }
            search_from = after_idx;
        }
    }
    None
}

fn is_next_metric_label(tok: &str) -> bool {
    let clean = tok.trim_end_matches([':', '：']);
    matches!(
        clean,
        "魔力值"
            | "魔力"
            | "分享率"
            | "上传量"
            | "上传"
            | "下载量"
            | "下载"
            | "当前做种"
            | "做种数"
            | "做种体积"
            | "做种积分"
            | "Bonus"
            | "Ratio"
            | "Uploaded"
            | "Downloaded"
            | "Seeding"
    )
}

fn is_size_unit_after_number(text: &str) -> bool {
    let mut num_end = 0usize;
    for (idx, ch) in text.char_indices() {
        if ch.is_ascii_digit() || matches!(ch, '.' | ',') {
            num_end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    let unit_tail = text[num_end..].trim_start();
    let unit_end = unit_tail
        .char_indices()
        .find(|(_, ch)| !ch.is_ascii_alphabetic())
        .map(|(i, _)| i)
        .unwrap_or(unit_tail.len());
    let unit = unit_tail[..unit_end].to_ascii_uppercase();
    matches!(
        unit.as_str(),
        "B" | "BYTES"
            | "K"
            | "KB"
            | "KIB"
            | "M"
            | "MB"
            | "MIB"
            | "G"
            | "GB"
            | "GIB"
            | "T"
            | "TB"
            | "TIB"
            | "P"
            | "PB"
            | "PIB"
    )
}

fn find_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_ascii() {
        haystack
            .to_ascii_lowercase()
            .find(&needle.to_ascii_lowercase())
    } else {
        haystack.find(needle)
    }
}

fn parse_f64_prefix(text: &str) -> Option<f64> {
    let mut num_end = 0usize;
    let mut saw_digit = false;
    for (idx, ch) in text.char_indices() {
        if ch.is_ascii_digit() {
            saw_digit = true;
            num_end = idx + ch.len_utf8();
        } else if matches!(ch, '.' | ',') && saw_digit {
            num_end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    if !saw_digit {
        return None;
    }
    let clean = text[..num_end].replace(',', "");
    clean
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
}

fn parse_u32_prefix(text: &str) -> Option<u32> {
    let mut num_end = 0usize;
    let mut saw_digit = false;
    for (idx, ch) in text.char_indices() {
        if ch.is_ascii_digit() {
            saw_digit = true;
            num_end = idx + ch.len_utf8();
        } else if ch == ',' && saw_digit {
            num_end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    if !saw_digit {
        return None;
    }
    let clean = text[..num_end].replace(',', "");
    clean.parse::<u32>().ok()
}

pub(crate) fn parse_size_prefix(text: &str) -> Option<u64> {
    let mut num_end = 0usize;
    let mut saw_digit = false;
    for (idx, ch) in text.char_indices() {
        if ch.is_ascii_digit() {
            saw_digit = true;
            num_end = idx + ch.len_utf8();
        } else if matches!(ch, '.' | ',') && saw_digit {
            num_end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    if !saw_digit {
        return None;
    }
    let clean_num = text[..num_end].replace(',', "");
    let n: f64 = clean_num.parse().ok()?;
    let unit_tail = text[num_end..].trim_start();
    let unit_end = unit_tail
        .char_indices()
        .find(|(_, ch)| !ch.is_ascii_alphabetic())
        .map(|(i, _)| i)
        .unwrap_or(unit_tail.len());
    let unit = unit_tail[..unit_end].to_ascii_uppercase();
    let mul = match unit.as_str() {
        "B" | "BYTES" => 1.0,
        "K" | "KB" | "KIB" => 1024.0,
        "M" | "MB" | "MIB" => 1024.0_f64.powi(2),
        "G" | "GB" | "GIB" => 1024.0_f64.powi(3),
        "T" | "TB" | "TIB" => 1024.0_f64.powi(4),
        "P" | "PB" | "PIB" => 1024.0_f64.powi(5),
        _ => return None,
    };
    Some((n * mul).round() as u64)
}
