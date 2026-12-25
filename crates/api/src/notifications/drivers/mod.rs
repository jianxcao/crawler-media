//! Built-in notification channel drivers.

pub mod notify;
pub mod telegram;
mod telegram_http;
mod telegram_inbound;
pub mod telegram_text;
mod url_guard;
pub mod wecom_app;
mod wecom_app_config;
mod wecom_app_http;
mod wecom_app_menu;
pub mod wecom_bot;
mod wecom_bot_gateway;
mod wecom_bot_protocol;
mod wecom_bot_tls;
pub mod wecom_crypto;
pub mod weixin_ilink;
pub mod weixin_ilink_binding;
mod weixin_ilink_media;
mod weixin_ilink_protocol;

use std::sync::Arc;

use super::driver::ChannelRegistry;
use crate::NotifyTransport;

pub fn register_builtins(
    registry: &mut ChannelRegistry,
    notify_transport: Arc<dyn NotifyTransport>,
) {
    registry.register(Arc::new(notify::NotifyDriver::new(notify_transport)));
    registry.register(Arc::new(telegram::TelegramDriver::new()));
    registry.register(Arc::new(wecom_app::WecomAppDriver::new()));
    registry.register(Arc::new(wecom_bot::WecomBotDriver::new()));
    registry.register(Arc::new(weixin_ilink::WeixinIlinkDriver::new()));
}
