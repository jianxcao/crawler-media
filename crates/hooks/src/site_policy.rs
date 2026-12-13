use domain::Site;
use scraper::{ElementRef, Html, Selector};

use crate::plugins::PluginError;

/// Successful attendance and a verified idempotent repeat are both business success.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckInOutcome {
    Completed,
    AlreadyCompleted,
}

/// Per-profile evidence, independent of HTTP transport or Browser page acquisition.
pub trait SiteResponsePolicy {
    fn authenticated(&self, site: &Site, body: &str) -> Result<(), PluginError>;
    fn check_in(&self, site: &Site, body: &str) -> Result<CheckInOutcome, PluginError>;
}

/// Conservative NexusPHP policy. A profile can provide its existing login-success CSS.
#[derive(Default)]
pub struct NexusPhpPolicy {
    login_success_css: Option<String>,
    index_addbonus_check_in: bool,
}

impl NexusPhpPolicy {
    pub const fn new(login_success_css: Option<String>) -> Self {
        Self {
            login_success_css,
            index_addbonus_check_in: false,
        }
    }

    pub fn with_check_in_path(mut self, path: &str) -> Self {
        self.index_addbonus_check_in = path.to_ascii_lowercase().contains("action=addbonus");
        self
    }
}

impl SiteResponsePolicy for NexusPhpPolicy {
    fn authenticated(&self, _: &Site, body: &str) -> Result<(), PluginError> {
        reject_challenge(body)?;
        let css = self
            .login_success_css
            .as_deref()
            .unwrap_or("a[href*='logout.php'], a[data-url*='logout.php'], #logout-confirm");
        if has_element(body, css)? {
            Ok(())
        } else {
            Err(PluginError::Fetch(
                "无法验证 Site 登录状态；请更新 Cookie 或人工登录后重试".into(),
            ))
        }
    }

    fn check_in(&self, site: &Site, body: &str) -> Result<CheckInOutcome, PluginError> {
        reject_challenge(body)?;
        // Keep inline markup in its containing clause; a child span is not independent evidence.
        let document = Html::parse_document(body);
        let mut containers = Vec::new();
        collect_clause_containers(document.root_element(), &mut containers);
        if containers.iter().any(|(_, text)| {
            [
                "签到失败",
                "签到未成功",
                "未签到成功",
                "登录失败",
                "未登录",
                "未登入",
                "请先登录",
                "请登录后",
                "您尚未登录",
                "Attendance failed",
                "Check-in failed",
                "Login required",
            ]
            .iter()
            .any(|failure| text.contains(&normalize(failure)))
        }) {
            return Err(PluginError::Fetch(
                "Site 返回认证或 Check-in 失败；请检查 Cookie 后重试".into(),
            ));
        }
        let already = [
            "您今天已经签到过了",
            "您今天已签到",
            "今天已经签到",
            "已经签到过",
            "拒绝访问：已签到，无需再签",
            "拒绝访问:已签到,无需再签",
            "拒絕訪問：已簽到，無需再簽",
            "已签到，无需再签",
            "已签到,无需再签",
            "已簽到，無需再簽",
            "已签到",
            "已簽到",
            "You have already attended",
        ];
        let success = [
            "签到成功",
            "簽到成功",
            "Attendance successful",
            "Check-in successful",
        ];
        let confirmed = |markers: &[&str], suffix_ok: fn(&str) -> bool| {
            containers.iter().any(|(element, text)| {
                markers
                    .iter()
                    .any(|marker| text.strip_prefix(&normalize(marker)).is_some_and(suffix_ok))
                    && !has_nested_clause_or_help(*element)
                    && !instructional_context(*element)
            })
        };
        let confirmed_nth_summary = containers.iter().any(|(element, text)| {
            (is_nth_checkin_summary(text) || is_bonus_award_summary(text))
                && !has_nested_clause_or_help(*element)
                && !instructional_context(*element)
        });
        if confirmed(&already, already_confirmation_suffix) {
            Ok(CheckInOutcome::AlreadyCompleted)
        } else if confirmed(&success, confirmation_suffix) || confirmed_nth_summary {
            Ok(CheckInOutcome::Completed)
        } else if self.index_addbonus_check_in
            && self.authenticated(site, body).is_ok()
            && is_btschool_index_settled(&document, body)
        {
            // BTSchool removes the `index.php?action=addbonus` link from index.php
            // once the user has already checked in for the day.
            Ok(CheckInOutcome::AlreadyCompleted)
        } else {
            Err(PluginError::Fetch(
                "无法验证 Site Check-in 成功或已签到；请检查 Cookie 与站点签到响应".into(),
            ))
        }
    }
}

fn normalize(text: &str) -> String {
    text.chars()
        .filter(|character| !character.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

fn is_clause_container(name: &str) -> bool {
    matches!(
        name,
        "body"
            | "div"
            | "p"
            | "td"
            | "th"
            | "li"
            | "section"
            | "article"
            | "main"
            | "aside"
            | "h1"
            | "h2"
            | "h3"
            | "blockquote"
            | "pre"
    )
}

fn has_nested_clause_or_help(element: ElementRef<'_>) -> bool {
    element
        .descendants()
        .skip(1)
        .filter_map(ElementRef::wrap)
        .any(|child| is_clause_container(child.value().name()) || help_semantics(child))
}

fn is_self_excluded(element: ElementRef<'_>) -> bool {
    let raw = element.value();
    let style = normalize(raw.attr("style").unwrap_or_default());
    matches!(raw.name(), "script" | "style" | "noscript" | "template")
        || raw.attr("hidden").is_some()
        || raw
            .attr("aria-hidden")
            .is_some_and(|value| value.eq_ignore_ascii_case("true"))
        || style.contains("display:none")
        || style.contains("visibility:hidden")
}

fn collect_clause_containers<'a>(
    element: ElementRef<'a>,
    out: &mut Vec<(ElementRef<'a>, String)>,
) -> String {
    if is_self_excluded(element) {
        return String::new();
    }
    let mut combined = String::new();
    for child in element.children() {
        if let Some(text) = child.value().as_text() {
            combined.push_str(&normalize(text));
        } else if let Some(child_el) = ElementRef::wrap(child) {
            combined.push_str(&collect_clause_containers(child_el, out));
        }
    }
    if is_clause_container(element.value().name()) {
        out.push((element, combined.clone()));
    }
    combined
}

fn collect_visible_normalized(element: ElementRef<'_>, out: &mut String) {
    if is_self_excluded(element) {
        return;
    }
    for child in element.children() {
        if let Some(text) = child.value().as_text() {
            out.push_str(&normalize(text));
        } else if let Some(child_el) = ElementRef::wrap(child) {
            collect_visible_normalized(child_el, out);
        }
    }
}

fn visible_normalized(element: ElementRef<'_>) -> String {
    let mut out = String::new();
    collect_visible_normalized(element, &mut out);
    out
}

fn collect_context_text(element: ElementRef<'_>, out: &mut String) {
    for child in element.children() {
        if let Some(text) = child.value().as_text() {
            out.push_str(&normalize(text));
            continue;
        }
        let Some(child_el) = ElementRef::wrap(child) else {
            continue;
        };
        if is_clause_container(child_el.value().name())
            || matches!(child_el.value().name(), "footer" | "nav" | "header")
            || is_self_excluded(child_el)
            || matches!(visible_normalized(child_el).as_str(), "帮助" | "help")
        {
            continue;
        }
        collect_context_text(child_el, out);
    }
}

fn context_text(element: ElementRef<'_>) -> String {
    let mut out = String::new();
    collect_context_text(element, &mut out);
    out
}

fn help_semantics(element: ElementRef<'_>) -> bool {
    let semantic = format!(
        "{} {} {}",
        element.value().name(),
        element.value().attr("class").unwrap_or_default(),
        element.value().attr("id").unwrap_or_default(),
    )
    .to_lowercase();
    ["help", "instruction", "example", "tooltip", "faq"]
        .iter()
        .any(|marker| semantic.contains(marker))
}

fn instructional_context(element: ElementRef<'_>) -> bool {
    // Explicit semantics only: arbitrary prose cannot reliably be classified without a
    // profile contract. Ancestors matter when an instruction wraps a nested result block.
    std::iter::once(element)
        .chain(element.ancestors().filter_map(ElementRef::wrap))
        .any(|ancestor| {
            // Parent context uses only its own prose/inline text, not sibling
            // result blocks or footer navigation elsewhere on the page.
            let text = if ancestor.id() == element.id() {
                visible_normalized(ancestor)
            } else {
                context_text(ancestor)
            };
            help_semantics(ancestor)
                || text.starts_with("if")
                || [
                    "如果",
                    "若",
                    "假如",
                    "帮助",
                    "說明",
                    "说明",
                    "示例",
                    "例如",
                    "成功后",
                    "成功後",
                    "表示",
                    "将会",
                    "將會",
                    "会显示",
                    "會顯示",
                    "ifattendance",
                    "ifcheck-in",
                    "ifyou",
                    "help",
                    "example",
                    "instructions",
                    "would",
                    "willshow",
                    "willsee",
                    "notattendance",
                    "notcheck-in",
                    "未签到",
                    "未簽到",
                ]
                .iter()
                .any(|marker| text.contains(marker))
        })
}

fn strip_clause_punctuation(suffix: &str) -> Option<&str> {
    let punctuation =
        |character| matches!(character, '！' | '!' | '，' | ',' | '。' | '.' | '：' | ':');
    if !suffix.is_empty() && !suffix.starts_with(punctuation) {
        return None;
    }
    Some(suffix.trim_matches(punctuation))
}

fn already_confirmation_suffix(suffix: &str) -> bool {
    if confirmation_suffix(suffix) {
        return true;
    }
    let Some(stripped) = strip_clause_punctuation(suffix) else {
        return false;
    };
    matches!(
        stripped,
        "请勿重复刷新"
            | "请勿重复签到"
            | "无需再签"
            | "无需重复签到"
            | "请明天再来"
            | "明天再来"
            | "明日再来"
            | "请明日再来"
    )
}

fn is_nth_checkin_summary(text: &str) -> bool {
    let Some(rest) = text.strip_prefix("这是您的第") else {
        return false;
    };
    let digits = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(0);
    if digits == 0 || !rest[digits..].starts_with("次签到") {
        return false;
    }
    let Some((_, reward_tail)) = rest[digits..].split_once("本次签到获得") else {
        return false;
    };
    reward_tail.starts_with(|c: char| c.is_ascii_digit())
}

fn is_bonus_award_summary(text: &str) -> bool {
    ["今天签到您获得", "今日签到您获得"]
        .iter()
        .filter_map(|prefix| text.strip_prefix(prefix))
        .any(|reward| {
            let number_end = reward
                .find(|c: char| !c.is_ascii_digit() && c != '.')
                .unwrap_or(reward.len());
            let (number, unit) = reward.split_at(number_end);
            let unit = unit
                .split(['，', ',', '。', '.', '！', '!', '；', ';'])
                .next()
                .unwrap_or("");
            !number.is_empty()
                && number.chars().any(|c| c.is_ascii_digit())
                && number.parse::<f64>().is_ok_and(|v| v.is_finite())
                && matches!(unit, "点魔力值" | "魔力值" | "点魔力" | "魔力")
        })
}

fn confirmation_suffix(suffix: &str) -> bool {
    let Some(suffix) = strip_clause_punctuation(suffix) else {
        return false;
    };
    if suffix.is_empty() {
        return true;
    }
    // Do not accept arbitrary prose after punctuation: only a bounded reward fact.
    ["获得", "獲得", "已获得", "已獲得", "奖励", "獎勵"]
        .iter()
        .filter_map(|prefix| suffix.strip_prefix(prefix))
        .any(|reward| {
            let number_end = reward
                .find(|character: char| !character.is_ascii_digit() && character != '.')
                .unwrap_or(reward.len());
            let (number, unit) = reward.split_at(number_end);
            !number.is_empty()
                && number.chars().any(|character| character.is_ascii_digit())
                && number.parse::<f64>().is_ok_and(|value| value.is_finite())
                && matches!(
                    unit,
                    "魔力" | "魔力值" | "积分" | "積分" | "点魔力" | "點魔力"
                )
        })
}

pub fn reject_challenge(body: &str) -> Result<(), PluginError> {
    let css = "input[type='password' i], input[name='password' i], form[action*='login' i], input[name*='captcha' i], input[id*='captcha' i], img[src*='captcha' i], iframe[src*='captcha' i], .g-recaptcha, .h-captcha, #challenge-form, #cf-challenge-running";
    if has_element(body, css)?
        || [
            "cf-chl-",
            "Checking your browser",
            "Just a moment",
            "请输入验证码",
            "验证码错误",
        ]
        .iter()
        .any(|marker| body.contains(marker))
    {
        return Err(PluginError::Fetch(
            "Site 返回登录表单或验证码；请更新 Cookie 或完成人工认证".into(),
        ));
    }
    Ok(())
}

fn has_element(body: &str, css: &str) -> Result<bool, PluginError> {
    let selector = Selector::parse(css)
        .map_err(|e| PluginError::Fetch(format!("invalid Site success selector: {e}")))?;
    Ok(Html::parse_document(body)
        .select(&selector)
        .next()
        .is_some())
}

fn doc_has_selector(document: &Html, css: &str) -> bool {
    Selector::parse(css).is_ok_and(|sel| document.select(&sel).next().is_some())
}

fn has_nexusphp_error_or_notice(document: &Html) -> bool {
    const HEADING_ERRORS: &[&str] = &[
        "错误",
        "錯誤",
        "出错",
        "出錯",
        "失败",
        "失敗",
        "限制",
        "频繁",
        "頻繁",
        "禁止",
        "警告",
        "维护",
        "維護",
        "抱歉",
        "error",
        "warning",
        "forbidden",
        "denied",
        "ratelimit",
        "maintenance",
    ];
    const BOX_ERRORS: &[&str] = &[
        "错误",
        "錯誤",
        "出错",
        "出錯",
        "失败",
        "失敗",
        "限制",
        "频繁",
        "頻繁",
        "禁止",
        "警告",
        "维护",
        "維護",
        "ratelimit",
        "toomanyrequests",
        "forbidden",
        "accessdenied",
        "maintenance",
    ];
    if let Ok(sel) = Selector::parse("h1, h2, h3, td.colhead")
        && document.select(&sel).any(|el| {
            let text = visible_normalized(el);
            HEADING_ERRORS.iter().any(|marker| text.contains(marker))
        })
    {
        return true;
    }
    if let Ok(sel) =
        Selector::parse("td.embedded td.text, .stdmsg, .notice, .error, .warning, .alert")
        && document.select(&sel).any(|el| {
            let text = visible_normalized(el);
            BOX_ERRORS.iter().any(|marker| text.contains(marker))
        })
    {
        return true;
    }
    false
}

fn has_nexusphp_index_markers(document: &Html) -> bool {
    let has_nav = doc_has_selector(document, "a[href*='torrents.php']");
    let has_userinfo = doc_has_selector(
        document,
        "#info_block, a[href*='userdetails.php'], a[href*='mybonus.php']",
    );
    if !has_nav || !has_userinfo {
        return false;
    }
    if doc_has_selector(
        document,
        "#knews, #news, .news, #shoutbox, iframe[src*='shoutbox'], a[href*='shoutbox'], #polls, #funbox, #kstats",
    ) {
        return true;
    }
    Selector::parse("h1, h2, h3, td.colhead").is_ok_and(|sel| {
        document.select(&sel).any(|el| {
            let text = visible_normalized(el);
            ["最近消息", "群聊区", "站点统计", "趣味盒"]
                .iter()
                .any(|marker| text.contains(marker))
        })
    })
}

fn is_btschool_index_settled(document: &Html, body: &str) -> bool {
    !body.to_ascii_lowercase().contains("action=addbonus")
        && !has_nexusphp_error_or_notice(document)
        && has_nexusphp_index_markers(document)
}
