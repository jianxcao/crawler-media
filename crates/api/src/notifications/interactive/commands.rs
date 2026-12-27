//! Deterministic command and callback dispatcher for `InteractiveRouter`.

use std::collections::HashMap;
use std::time::Instant;

use domain::{Coverage, Media, MediaId, MediaKind, Subscribe, User, redact_notification_text};

use super::buttons::{
    EXPIRED_BUTTON_REPLY, ParsedCallback, action_download_callback, action_subscribe_callback,
    download_callback, mint_token, parse_callback, select_callback,
};
use super::{
    ChatSession, InteractiveDeps, InteractiveReply, MAX_CATALOG_CANDIDATES, MAX_TORRENT_CANDIDATES,
};
use crate::notifications::driver::{InboundMessage, OutboundButton};

const RECENT_JOBS_LIMIT: usize = 8;

pub(super) async fn dispatch(
    deps: &InteractiveDeps,
    user: &User,
    msg: &InboundMessage,
    session: &mut ChatSession,
) -> InteractiveReply {
    if let Some(cb) = msg.callback.as_ref() {
        return handle_callback(deps, user, cb.data.trim(), session).await;
    }
    let text = msg.text.as_deref().unwrap_or("").trim();
    if text.is_empty() {
        return help_reply(user);
    }
    handle_text(deps, user, text, session).await
}

async fn handle_callback(
    deps: &InteractiveDeps,
    user: &User,
    data: &str,
    session: &mut ChatSession,
) -> InteractiveReply {
    let Some(parsed) = parse_callback(data) else {
        return InteractiveReply::text(EXPIRED_BUTTON_REPLY);
    };
    match parsed {
        ParsedCallback::Select { token, index } => {
            if session.catalog_token.as_deref() != Some(token) {
                return InteractiveReply::text(EXPIRED_BUTTON_REPLY);
            }
            select_candidate(index, session)
        }
        ParsedCallback::ActionSubscribe { token } => {
            if session.selection_token.as_deref() != Some(token) {
                return InteractiveReply::text(EXPIRED_BUTTON_REPLY);
            }
            create_subscribe_for_selected(deps, user, None, session).await
        }
        ParsedCallback::ActionDownload { token } => {
            if session.selection_token.as_deref() != Some(token) {
                return InteractiveReply::text(EXPIRED_BUTTON_REPLY);
            }
            search_torrents_for_selected(deps, session).await
        }
        ParsedCallback::Download { token, index } => {
            if session.torrent_token.as_deref() != Some(token) {
                return InteractiveReply::text(EXPIRED_BUTTON_REPLY);
            }
            submit_torrent(deps, user, index, session).await
        }
    }
}

async fn handle_text(
    deps: &InteractiveDeps,
    user: &User,
    text: &str,
    session: &mut ChatSession,
) -> InteractiveReply {
    let lower = text.to_ascii_lowercase();
    let cmd_base = lower
        .split_whitespace()
        .next()
        .map(|s| s.split('@').next().unwrap_or(s))
        .unwrap_or("");

    match cmd_base {
        "/help" | "/start" | "帮助" => return help_reply(user),
        "/subs" | "订阅" => return list_subs(deps, user).await,
        "/jobs" | "任务" => return list_jobs(deps).await,
        "/checkin" | "签到" => return trigger_checkin(deps, user).await,
        "/search" => {
            let query = text
                .split_once(char::is_whitespace)
                .map(|(_, rest)| rest.trim())
                .unwrap_or("");
            if query.is_empty() {
                return InteractiveReply::text("请输入片名，例如：/search 三体");
            }
            return search_catalog(deps, query, session).await;
        }
        _ => {}
    }

    if let Some(idx) = parse_selection_index(text) {
        if session.catalog_candidates.is_empty() {
            return InteractiveReply::text("当前没有可选的影片候选，请先搜索影片。");
        }
        return select_candidate(idx, session);
    }

    if let Some(season_opt) = parse_subscribe_shortcut(text)
        && session.selected.is_some()
    {
        return create_subscribe_for_selected(deps, user, season_opt, session).await;
    }

    if text.eq_ignore_ascii_case("d") && session.selected.is_some() {
        return search_torrents_for_selected(deps, session).await;
    }

    if let Some(idx) = parse_download_index(text)
        && !session.torrent_candidates.is_empty()
    {
        return submit_torrent(deps, user, idx, session).await;
    }

    search_catalog(deps, text, session).await
}

fn help_reply(user: &User) -> InteractiveReply {
    InteractiveReply::text(format!(
        "当前绑定身份：{}（管理员）\n\
         可用指令：\n\
         /help 或 帮助 — 显示本帮助\n\
         /subs 或 订阅 — 查看活跃订阅\n\
         /jobs 或 任务 — 查看最近任务\n\
         /checkin 或 签到 — 触发已启用站点签到\n\
         /search <片名> 或直接发送片名 — 搜索影片\n\
         1~8 — 选择候选；s [季号] 添加订阅；d 搜索种子；d1~d5 提交下载",
        user.login
    ))
}

async fn list_subs(deps: &InteractiveDeps, _user: &User) -> InteractiveReply {
    let Some(store) = deps.store.resolve() else {
        return InteractiveReply::text("实例已停止。");
    };
    let result = tokio::task::spawn_blocking(move || {
        let subs = store.list_all_subscribes()?;
        let mut lines = Vec::new();
        let mut media_cache: HashMap<MediaId, Media> = HashMap::new();
        for sub in subs.into_iter().filter(|s| s.tracking_state == "active") {
            let title = if let Some(m) = media_cache.get(&sub.media_id) {
                m.title.clone()
            } else {
                match store.get_media(sub.media_id) {
                    Ok(Some(m)) => {
                        let t = m.title.clone();
                        media_cache.insert(sub.media_id, m);
                        t
                    }
                    _ => sub.media_id.to_string(),
                }
            };
            let facts = store.load_subscribe_facts(sub.id).unwrap_or_default();
            let have_count = facts
                .entries()
                .filter(|(_, fact)| fact.path.is_some())
                .count();
            let progress = format_progress(&sub, have_count);
            let scope = match sub.coverage {
                Coverage::Movie => "电影".to_string(),
                Coverage::Tv { season, .. } => format!("S{season:02}"),
            };
            lines.push(format!(
                "• {title} [{scope}] {progress} ({})",
                sub.tracking_state
            ));
        }
        Ok::<_, store::StoreError>(lines)
    })
    .await;

    match result {
        Ok(Ok(lines)) if lines.is_empty() => InteractiveReply::text("当前没有活跃订阅。"),
        Ok(Ok(lines)) => InteractiveReply::text(format!(
            "活跃订阅（{}）：\n{}",
            lines.len(),
            lines.join("\n")
        )),
        Ok(Err(err)) => InteractiveReply::text(format!(
            "读取订阅失败：{}",
            redact_notification_text(&err.to_string())
        )),
        Err(err) => InteractiveReply::text(format!("读取订阅失败：{err}")),
    }
}

fn format_progress(sub: &Subscribe, have_count: usize) -> String {
    match sub.coverage {
        Coverage::Movie => {
            if have_count > 0 {
                "已入库".to_string()
            } else {
                "待下载".to_string()
            }
        }
        Coverage::Tv {
            episode_from,
            episode_to,
            ..
        } => match episode_to {
            Some(to) => {
                let target = to.saturating_sub(episode_from).saturating_add(1);
                format!("{have_count}/{target} 集")
            }
            None => format!("{have_count} 集"),
        },
    }
}

async fn list_jobs(deps: &InteractiveDeps) -> InteractiveReply {
    match deps.jobs_lister.list_recent(RECENT_JOBS_LIMIT).await {
        Ok(jobs) if jobs.is_empty() => InteractiveReply::text("暂无近期任务记录。"),
        Ok(jobs) => {
            let lines: Vec<String> = jobs
                .iter()
                .map(|j| {
                    let summary = redact_notification_text(&j.summary);
                    format!("• [{}] {} — {summary}", j.kind, j.status)
                })
                .collect();
            InteractiveReply::text(format!(
                "最近 {} 条任务：\n{}",
                lines.len(),
                lines.join("\n")
            ))
        }
        Err(err) => {
            InteractiveReply::text(format!("读取任务失败：{}", redact_notification_text(&err)))
        }
    }
}

async fn trigger_checkin(deps: &InteractiveDeps, user: &User) -> InteractiveReply {
    match deps.checkin_trigger.trigger_checkin(user.id).await {
        Ok(summary) => InteractiveReply::text(format!(
            "站点签到完成：{}/{} 成功，{} 失败\n{}",
            summary.succeeded, summary.total_sites, summary.failed, summary.detail
        )),
        Err(err) => {
            InteractiveReply::text(format!("触发签到失败：{}", redact_notification_text(&err)))
        }
    }
}

async fn search_catalog(
    deps: &InteractiveDeps,
    query: &str,
    session: &mut ChatSession,
) -> InteractiveReply {
    let candidates = match deps
        .catalog_search
        .search(query, MAX_CATALOG_CANDIDATES)
        .await
    {
        Ok(mut list) => {
            list.truncate(MAX_CATALOG_CANDIDATES);
            list
        }
        Err(err) => {
            return InteractiveReply::text(format!(
                "搜索影片失败：{}",
                redact_notification_text(&err)
            ));
        }
    };
    if candidates.is_empty() {
        session.clear_all_results();
        session.touch(Instant::now());
        return InteractiveReply::text(format!("未找到与「{query}」相关的影片。"));
    }

    let catalog_token = mint_token();
    let mut lines = vec![format!(
        "搜索「{query}」结果（回复序号 1~{} 选择）：",
        candidates.len()
    )];
    let mut buttons: Vec<Vec<OutboundButton>> = Vec::new();
    let mut row: Vec<OutboundButton> = Vec::new();
    for (i, item) in candidates.iter().enumerate() {
        let idx = i + 1;
        let kind_label = media_kind_label(item.media.kind);
        let year = item
            .media
            .year
            .map(|y| format!(" ({y})"))
            .unwrap_or_default();
        lines.push(format!(
            "{idx}. [{}] {}{}",
            kind_label, item.media.title, year
        ));
        row.push(OutboundButton {
            label: format!("{idx}. {}", truncate_label(&item.media.title, 10)),
            callback_data: select_callback(&catalog_token, idx),
        });
        if row.len() == 2 {
            buttons.push(std::mem::take(&mut row));
        }
    }
    if !row.is_empty() {
        buttons.push(row);
    }

    session.catalog_token = Some(catalog_token);
    session.catalog_candidates = candidates;
    session.clear_downstream_selection();
    session.touch(Instant::now());

    InteractiveReply::text(lines.join("\n")).with_buttons(buttons)
}

fn select_candidate(idx: usize, session: &mut ChatSession) -> InteractiveReply {
    let Some(candidate) = idx
        .checked_sub(1)
        .and_then(|i| session.catalog_candidates.get(i))
        .cloned()
    else {
        return InteractiveReply::text("候选序号超出范围，请重新选择。");
    };
    let kind_label = media_kind_label(candidate.media.kind);
    let year = candidate
        .media
        .year
        .map(|y| format!(" ({y})"))
        .unwrap_or_default();
    let overview = candidate
        .overview
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(|s| format!("\n简介：{}", truncate_label(s.trim(), 120)))
        .unwrap_or_default();
    let prompt = match candidate.media.kind {
        MediaKind::Tv => "\n回复 s（或 s <季号>）添加订阅，回复 d 搜索种子。",
        MediaKind::Movie | MediaKind::Video => "\n回复 s 添加订阅，回复 d 搜索种子。",
    };
    let selection_token = mint_token();
    session.selection_token = Some(selection_token.clone());
    session.selected = Some(candidate.clone());
    session.torrent_token = None;
    session.torrent_candidates.clear();
    session.touch(Instant::now());

    let buttons = vec![vec![
        OutboundButton {
            label: "添加订阅".to_string(),
            callback_data: action_subscribe_callback(&selection_token),
        },
        OutboundButton {
            label: "搜索种子".to_string(),
            callback_data: action_download_callback(&selection_token),
        },
    ]];
    InteractiveReply::text(format!(
        "已选择：[{kind_label}] {}{year}{overview}{prompt}",
        candidate.media.title
    ))
    .with_buttons(buttons)
}

async fn create_subscribe_for_selected(
    deps: &InteractiveDeps,
    user: &User,
    season_override: Option<u32>,
    session: &mut ChatSession,
) -> InteractiveReply {
    let Some(selected) = session.selected.clone() else {
        return InteractiveReply::text("请先搜索并选择一部影片。");
    };
    let coverage = match selected.media.kind {
        MediaKind::Movie | MediaKind::Video => Coverage::Movie,
        MediaKind::Tv => Coverage::Tv {
            season: season_override.unwrap_or(1),
            episode_from: 1,
            episode_to: None,
        },
    };
    session.touch(Instant::now());
    match deps
        .subscribe_creator
        .create_subscribe(user.id, selected.media.clone(), coverage.clone())
        .await
    {
        Ok(sub) => {
            let scope = match sub.coverage {
                Coverage::Movie => "电影".to_string(),
                Coverage::Tv { season, .. } => format!("第 {season} 季"),
            };
            InteractiveReply::text(format!(
                "已添加订阅：{}（{scope}）\n回复 d 可立即搜索种子下载。",
                selected.media.title
            ))
        }
        Err(err) => {
            InteractiveReply::text(format!("创建订阅失败：{}", redact_notification_text(&err)))
        }
    }
}

async fn search_torrents_for_selected(
    deps: &InteractiveDeps,
    session: &mut ChatSession,
) -> InteractiveReply {
    let Some(selected) = session.selected.clone() else {
        return InteractiveReply::text("请先搜索并选择一部影片。");
    };
    let query = selected.media.title.clone();
    let results = match deps
        .torrent_search
        .search(&query, MAX_TORRENT_CANDIDATES)
        .await
    {
        Ok(mut list) => {
            list.truncate(MAX_TORRENT_CANDIDATES);
            list
        }
        Err(err) => {
            return InteractiveReply::text(format!(
                "搜索种子失败：{}",
                redact_notification_text(&err)
            ));
        }
    };
    if results.is_empty() {
        session.torrent_token = None;
        session.torrent_candidates.clear();
        session.touch(Instant::now());
        return InteractiveReply::text(format!("未找到「{query}」的可用种子。"));
    }

    let torrent_token = mint_token();
    let mut lines = vec![format!(
        "「{query}」种子结果（回复 d1~d{} 下载）：",
        results.len()
    )];
    let mut buttons: Vec<Vec<OutboundButton>> = Vec::new();
    for (i, cand) in results.iter().enumerate() {
        let idx = i + 1;
        let parsed = release::parse(&cand.torrent.title);
        let quality = parsed.resolution.as_deref().unwrap_or("未知清晰度");
        let size = format_size(cand.torrent.size_bytes.unwrap_or(0));
        let seeders = cand
            .torrent
            .seeders
            .map(|n| n.to_string())
            .unwrap_or_else(|| "?".to_string());
        let free_flag = if cand.torrent.free { " [Free]" } else { "" };
        lines.push(format!(
            "d{idx}. [{}] {size} | {seeders}种 | {quality}{free_flag}\n    {}",
            cand.site_name, cand.torrent.title
        ));
        buttons.push(vec![OutboundButton {
            label: format!("下载 d{idx}（{} / {size}）", cand.site_name),
            callback_data: download_callback(&torrent_token, idx),
        }]);
    }

    session.torrent_token = Some(torrent_token);
    session.torrent_candidates = results;
    session.touch(Instant::now());
    InteractiveReply::text(lines.join("\n")).with_buttons(buttons)
}

async fn submit_torrent(
    deps: &InteractiveDeps,
    user: &User,
    idx: usize,
    session: &mut ChatSession,
) -> InteractiveReply {
    let Some(cand) = idx
        .checked_sub(1)
        .and_then(|i| session.torrent_candidates.get(i))
        .cloned()
    else {
        return InteractiveReply::text("种子编号超出范围，请先搜索种子。");
    };
    session.touch(Instant::now());
    match deps
        .download_submitter
        .submit_download(user.id, cand.torrent)
        .await
    {
        Ok(msg) => InteractiveReply::text(msg),
        Err(err) => {
            InteractiveReply::text(format!("提交下载失败：{}", redact_notification_text(&err)))
        }
    }
}

fn parse_selection_index(text: &str) -> Option<usize> {
    let idx: usize = text.parse().ok()?;
    (1..=MAX_CATALOG_CANDIDATES).contains(&idx).then_some(idx)
}

fn parse_subscribe_shortcut(text: &str) -> Option<Option<u32>> {
    if text.eq_ignore_ascii_case("s") {
        return Some(None);
    }
    let mut parts = text.split_whitespace();
    let head = parts.next()?;
    if !head.eq_ignore_ascii_case("s") {
        return None;
    }
    let season: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || season == 0 {
        return None;
    }
    Some(Some(season))
}

fn parse_download_index(text: &str) -> Option<usize> {
    let rest = text.strip_prefix('d').or_else(|| text.strip_prefix('D'))?;
    let idx: usize = rest.parse().ok()?;
    (1..=MAX_TORRENT_CANDIDATES).contains(&idx).then_some(idx)
}

fn truncate_label(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => format!("{}…", &s[..idx]),
        None => s.to_string(),
    }
}

fn media_kind_label(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Movie => "电影",
        MediaKind::Tv => "剧集",
        MediaKind::Video => "视频",
    }
}

fn format_size(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB)
    } else {
        format!("{:.0} MiB", bytes as f64 / MIB)
    }
}
