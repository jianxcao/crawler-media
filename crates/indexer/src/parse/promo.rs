use domain::Site;
use scraper::{ElementRef, Html, Selector};

use crate::profile::{Field, Profile};
use crate::tz::parse_site_datetime;

const FREE_2X_SELECTOR: &str = "img.pro_free2up, [class*='free2up'], img[alt*='2X免费'], img[title*='2X免费'], img[alt*='2X Free'], img[title*='2X Free'], img[alt*='2xFree'], img[title*='2xFree'], font.twoupfree";
const EXPLICIT_PROMO_ATTR_SELECTOR: &str = "img.pro_free[title], img.pro_free2up[title], [class*='pro_free'][title], [class*='free2up'][title], font.free[title], font.twoupfree[title], span.free[title], time.free-until[datetime], [data-free-until]";
const TEXT_OR_ATTR_PROMO_SELECTOR: &str = "span[title], font[title], time[datetime], font, span, b";

pub(crate) fn detect_free_2x(item: ElementRef<'_>) -> bool {
    let Ok(sel) = Selector::parse(FREE_2X_SELECTOR) else {
        return false;
    };
    item.select(&sel).next().is_some()
}

pub(crate) fn extract_free_until(
    item: ElementRef<'_>,
    site: &Site,
    profile: &Profile,
    free: bool,
    upload_time_raw: Option<&str>,
    now: i64,
) -> Option<i64> {
    if !free {
        return None;
    }
    let upload_trim = upload_time_raw.map(str::trim).filter(|s| !s.is_empty());

    // 1. Direct attributes on the matched free field element (or siblings/parent container).
    if let Some(field) = profile.fields.free.as_ref()
        && let Ok(free_sel) = Selector::parse(&field.selector)
    {
        for el in item.select(&free_sel) {
            for attr in ["data-free-until", "datetime", "title"] {
                if let Some(ts) = el
                    .value()
                    .attr(attr)
                    .filter(|raw| upload_trim.is_none_or(|u| u != raw.trim()))
                    .and_then(|raw| parse_promo_value(raw, &site.timezone, now))
                {
                    return Some(ts);
                }
            }
            if let Some(parent) = el.parent().and_then(ElementRef::wrap)
                && let Some(ts) = find_promo_in_subtree(parent, &site.timezone, upload_trim, now)
            {
                return Some(ts);
            }
        }
    }

    // 2. Known promo classes with explicit timestamp/countdown attributes.
    if let Ok(sel) = Selector::parse(EXPLICIT_PROMO_ATTR_SELECTOR) {
        for el in item.select(&sel) {
            for attr in ["data-free-until", "datetime", "title"] {
                if let Some(ts) = el
                    .value()
                    .attr(attr)
                    .filter(|raw| upload_trim.is_none_or(|u| u != raw.trim()))
                    .and_then(|raw| parse_promo_value(raw, &site.timezone, now))
                {
                    return Some(ts);
                }
            }
        }
    }

    // 3. Elements carrying explicit promo wording (`剩余`, `限时`, `Free`, `免费`, `优惠`, `到期`).
    find_promo_in_subtree(item, &site.timezone, upload_trim, now)
}

fn find_promo_in_subtree(
    root: ElementRef<'_>,
    site_timezone: &str,
    upload_trim: Option<&str>,
    now: i64,
) -> Option<i64> {
    let Ok(sel) = Selector::parse(TEXT_OR_ATTR_PROMO_SELECTOR) else {
        return None;
    };
    for el in root.select(&sel) {
        let visible = el.text().collect::<String>();
        let trimmed_text = visible.trim();
        let has_promo_cue = contains_promo_cue(trimmed_text)
            || el.value().attr("title").is_some_and(contains_promo_cue)
            || el
                .value()
                .attr("class")
                .is_some_and(|c| c.contains("free") || c.contains("promo"));
        if !has_promo_cue {
            continue;
        }
        for attr in ["data-free-until", "datetime", "title"] {
            if let Some(raw) = el.value().attr(attr) {
                let candidate = raw.trim();
                if upload_trim.is_some_and(|u| u == candidate) {
                    continue;
                }
                if let Some(ts) = parse_promo_value(candidate, site_timezone, now) {
                    return Some(ts);
                }
            }
        }
        if let Some(ts) = parse_promo_value(trimmed_text, site_timezone, now) {
            return Some(ts);
        }
    }
    None
}

fn contains_promo_cue(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    text.contains("剩余")
        || text.contains("限时")
        || text.contains("免费")
        || text.contains("优惠")
        || text.contains("到期")
        || lower.contains("free")
        || lower.contains("until")
        || lower.contains("2x")
}

pub(crate) fn parse_promo_value(raw: &str, site_timezone: &str, now: i64) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(ts) = parse_site_datetime(trimmed, site_timezone) {
        return Some(ts);
    }
    if let Some(embedded) = extract_embedded_datetime(trimmed)
        && let Some(ts) = parse_site_datetime(embedded, site_timezone)
    {
        return Some(ts);
    }
    parse_relative_duration_secs(trimmed).map(|secs| now.saturating_add(secs))
}

fn extract_embedded_datetime(raw: &str) -> Option<&str> {
    let bytes = raw.as_bytes();
    for start in 0..bytes.len() {
        if start + 16 <= bytes.len()
            && bytes[start..start + 4].iter().all(u8::is_ascii_digit)
            && bytes[start + 4] == b'-'
            && bytes[start + 5..start + 7].iter().all(u8::is_ascii_digit)
            && bytes[start + 7] == b'-'
        {
            let tail = &raw[start..];
            let mut end = tail
                .find(|c: char| {
                    !c.is_ascii_digit()
                        && !matches!(c, '-' | ':' | '.' | ' ' | 'T' | 't' | 'Z' | 'z' | '+')
                })
                .unwrap_or(tail.len());
            let rem = &tail[end..];
            let has_tz_word = rem.len() >= 3
                && (rem.as_bytes()[..3].eq_ignore_ascii_case(b"UTC")
                    || rem.as_bytes()[..3].eq_ignore_ascii_case(b"GMT"))
                && !rem
                    .as_bytes()
                    .get(3)
                    .is_some_and(|b| b.is_ascii_alphabetic());
            if has_tz_word {
                end += 3;
                let after_tz = &tail[end..];
                if after_tz.starts_with(['+', '-']) {
                    let off_len = after_tz[1..]
                        .find(|c: char| !c.is_ascii_digit() && c != ':')
                        .unwrap_or(after_tz.len() - 1);
                    end += 1 + off_len;
                }
            }
            let candidate = tail[..end].trim().trim_end_matches('.');
            if candidate.len() >= 16 {
                return Some(candidate);
            }
        }
    }
    None
}

fn is_duration_start_boundary(prev: Option<char>, prev_was_unit: bool) -> bool {
    prev_was_unit
        || match prev {
            None => true,
            Some(c) => !c.is_ascii_alphanumeric() && c != '.',
        }
}

fn match_duration_unit(chars: &[char], allow_cn_day_ri: bool) -> Option<(usize, i64)> {
    let rest: String = chars.iter().collect();
    for (tok, secs) in [("小时", 3600i64), ("分钟", 60), ("秒钟", 1)] {
        if rest.starts_with(tok) {
            return Some((tok.chars().count(), secs));
        }
    }
    match chars.first().copied()? {
        '天' => return Some((1, 86_400)),
        '日' if allow_cn_day_ri => return Some((1, 86_400)),
        '时' => return Some((1, 3600)),
        '分' => return Some((1, 60)),
        '秒' => return Some((1, 1)),
        _ => {}
    }
    let word_len = chars.iter().take_while(|c| c.is_ascii_alphabetic()).count();
    if word_len == 0 {
        return None;
    }
    let word: String = chars[..word_len].iter().collect();
    let secs = match word.as_str() {
        "d" => 86_400,
        "h" => 3600,
        "m" => 60,
        "s" => 1,
        _ => match word.to_ascii_lowercase().as_str() {
            "day" | "days" => 86_400,
            "hr" | "hrs" | "hour" | "hours" => 3600,
            "min" | "mins" | "minute" | "minutes" => 60,
            "sec" | "secs" | "second" | "seconds" => 1,
            _ => return None,
        },
    };
    Some((word_len, secs))
}

fn parse_relative_duration_secs(raw: &str) -> Option<i64> {
    let clean = raw
        .trim()
        .trim_start_matches("剩余")
        .trim_start_matches([':', '：', ' ']);
    let allow_cn_day_ri = !clean.contains('年') && !clean.contains('月');
    let chars: Vec<char> = clean.chars().collect();
    let mut total = 0i64;
    let mut matched = false;
    let mut prev_was_unit = false;
    let mut i = 0;
    while i < chars.len() {
        if !chars[i].is_ascii_digit() {
            prev_was_unit = false;
            i += 1;
            continue;
        }
        let prev = (i > 0).then(|| chars[i - 1]);
        let start = i;
        while i < chars.len() && chars[i].is_ascii_digit() {
            i += 1;
        }
        if !is_duration_start_boundary(prev, prev_was_unit) {
            prev_was_unit = false;
            continue;
        }
        let num_str: String = chars[start..i].iter().collect();
        let Ok(val) = num_str.parse::<i64>() else {
            prev_was_unit = false;
            continue;
        };
        let mut u = i;
        while u < chars.len() && chars[u].is_whitespace() {
            u += 1;
        }
        if let Some((unit_len, mul)) = match_duration_unit(&chars[u..], allow_cn_day_ri) {
            total = total.saturating_add(val.saturating_mul(mul));
            matched = true;
            prev_was_unit = true;
            i = u + unit_len;
        } else {
            prev_was_unit = false;
        }
    }
    matched.then_some(total)
}

#[allow(dead_code)]
pub(crate) fn _check_html_field_anchor(_: &Html, _: &Field) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_duration_skips_spaces_and_rejects_non_duration_tokens() {
        assert_eq!(parse_relative_duration_secs("100MB Free"), None);
        assert_eq!(parse_relative_duration_secs("3D Free"), None);
        assert_eq!(parse_relative_duration_secs("2024年05月01日"), None);
        assert_eq!(parse_relative_duration_secs("2024年 05月 01日"), None);
        assert_eq!(parse_relative_duration_secs("50M Free"), None);
        assert_eq!(parse_relative_duration_secs("H.264 1080p Free"), None);

        assert_eq!(
            parse_relative_duration_secs("剩余：2天3小时"),
            Some(2 * 86_400 + 3 * 3600)
        );
        assert_eq!(
            parse_relative_duration_secs("剩余: 2 天 3 小时 15 分钟"),
            Some(2 * 86_400 + 3 * 3600 + 15 * 60)
        );
        assert_eq!(
            parse_relative_duration_secs("2 d 12 h 30 m 10 s"),
            Some(2 * 86_400 + 12 * 3600 + 30 * 60 + 10)
        );
        assert_eq!(
            parse_relative_duration_secs("2d12h"),
            Some(2 * 86_400 + 12 * 3600)
        );
        assert_eq!(
            parse_relative_duration_secs("1 day 2 hours 30 mins"),
            Some(86_400 + 7200 + 1800)
        );

        let now = 1_700_000_000i64;
        assert_eq!(parse_promo_value("100MB Free", "UTC", now), None);
        assert_eq!(parse_promo_value("3D Free", "UTC", now), None);
        assert_eq!(parse_promo_value("2024年05月01日", "UTC", now), None);
        assert_eq!(
            parse_promo_value("剩余 2 天 3 小时", "UTC", now),
            Some(now + 2 * 86_400 + 3 * 3600)
        );
        assert_eq!(
            parse_promo_value("免费剩余2天3小时", "UTC", now),
            Some(now + 2 * 86_400 + 3 * 3600)
        );
        assert_eq!(
            parse_promo_value("限时2天3小时", "UTC", now),
            Some(now + 2 * 86_400 + 3 * 3600)
        );
        assert_eq!(parse_promo_value("x2d Free", "UTC", now), None);

        let expected_utc = 1_709_294_400i64; // 2024-03-01T12:00:00Z
        assert_eq!(
            parse_promo_value("Free until 2024-03-01T12:00:00.000Z", "Asia/Shanghai", now),
            Some(expected_utc)
        );
        assert_eq!(
            parse_promo_value("Free until 2024-03-01 12:00:00 UTC", "Asia/Shanghai", now),
            Some(expected_utc)
        );
        assert_eq!(
            parse_promo_value("Free until 2024-03-01 20:00:00 UTC+08:00", "UTC", now),
            Some(expected_utc)
        );
        assert_eq!(
            parse_promo_value("Free until 2024-03-01 12:00:00 GMT", "Asia/Shanghai", now),
            Some(expected_utc)
        );
    }
}
