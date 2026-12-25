//! Host-managed Notification & Messaging Hub.

mod dedupe;
pub mod default_image;
pub mod driver;
pub mod drivers;
pub mod events;
pub mod hub;
mod hub_lifecycle;
pub mod interactive;
pub mod pairing;
mod worker;

pub use default_image::{
    BUILTIN_BANNER_BYTES, DEFAULT_IMAGE_MAX_UPLOAD_BYTES, DefaultImageError, DefaultImageFetcher,
    REMOTE_IMAGE_MAX_BYTES, SETTINGS_KEY as DEFAULT_IMAGE_SETTINGS_KEY,
};
pub use driver::{
    BoxFuture, ChannelAccountRuntime, ChannelConfigError, ChannelDriver, ChannelRegistry,
    DeliveryOutcome, InboundCallback, InboundContext, InboundHandler, InboundMessage,
    OutboundButton, OutboundTarget, PosterImage, RenderedOutbound, SendContext,
    StateUpdateCallback, StatusChangeCallback,
};
pub use drivers::weixin_ilink_binding::WeixinBindingManager;
pub use hub::{NotificationError, NotificationHub};
pub use interactive::{InteractiveDeps, InteractiveReply, InteractiveRouter, StoreHandle};
pub use pairing::{PairingCodeView, PairingManager, PairingOutcome};
