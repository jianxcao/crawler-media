//! Automatic custom menu synchronization for Enterprise WeChat self-built apps (`wecom_app`).

use std::net::SocketAddr;

use serde_json::{Value, json};

use super::telegram_http::SEND_TIMEOUT;
use super::wecom_app_config::WecomAppConfig;
use super::wecom_app_http::{
    build_token_url, build_wecom_agent, format_errcode_reason, is_token_expired_code,
    read_response_text, redact_wecom,
};

pub(super) enum MenuSyncResult {
    Synced,
    TokenExpired(String),
    Failed(String),
}

pub(super) fn default_wecom_menu_payload() -> Value {
    json!({
        "button": [
            { "type": "click", "name": "订阅", "key": "cmd:/subs" },
            { "type": "click", "name": "任务", "key": "cmd:/jobs" },
            {
                "name": "更多",
                "sub_button": [
                    { "type": "click", "name": "站点签到", "key": "cmd:/checkin" },
                    { "type": "click", "name": "使用帮助", "key": "cmd:/help" }
                ]
            }
        ]
    })
}

pub(super) fn create_menu_sync(
    cfg: &WecomAppConfig,
    self_listen: Option<SocketAddr>,
    access_token: &str,
) -> MenuSyncResult {
    let agent = match build_wecom_agent(cfg, SEND_TIMEOUT, self_listen) {
        Ok(a) => a,
        Err(reason) => return MenuSyncResult::Failed(reason),
    };
    let agent_id_str = cfg.agent_id.to_string();
    let url = match build_token_url(
        &cfg.api_base_url,
        "/cgi-bin/menu/create",
        access_token,
        &[("agentid", &agent_id_str)],
    ) {
        Ok(u) => u,
        Err(reason) => return MenuSyncResult::Failed(reason),
    };
    let payload = default_wecom_menu_payload();
    let mut response = match agent
        .post(&url)
        .header("Content-Type", "application/json")
        .send(payload.to_string())
    {
        Ok(r) => r,
        Err(err) => {
            return MenuSyncResult::Failed(redact_wecom(
                &format!("menu/create transport error: {err}"),
                &cfg.app_secret,
                Some(access_token),
            ));
        }
    };
    let status = response.status().as_u16();
    let body_text = read_response_text(&mut response);
    if !(200..300).contains(&status) {
        return MenuSyncResult::Failed(redact_wecom(
            &format!("menu/create HTTP {status}"),
            &cfg.app_secret,
            Some(access_token),
        ));
    }
    let Ok(val) = serde_json::from_str::<Value>(&body_text) else {
        return MenuSyncResult::Failed("menu/create returned invalid JSON".to_string());
    };
    let errcode = val.get("errcode").and_then(Value::as_i64).unwrap_or(0);
    if errcode == 0 {
        return MenuSyncResult::Synced;
    }
    let reason = format_errcode_reason(errcode, &val, &cfg.app_secret, Some(access_token));
    if is_token_expired_code(errcode) {
        MenuSyncResult::TokenExpired(reason)
    } else {
        MenuSyncResult::Failed(reason)
    }
}
