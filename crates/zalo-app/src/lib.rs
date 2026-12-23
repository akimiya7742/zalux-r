//! `zalo-app` — tầng nghiệp vụ trung tâm tách biệt hoàn toàn khỏi giao diện đồ hoạ.
//!
//! Quản lý phiên đăng nhập, kho SQLCipher cục bộ, WebSocket realtime, đồng bộ lịch sử và cuộc gọi.

pub mod call;
pub mod call_debug;
pub mod call_engine;
pub mod call_video;
pub mod chat;
pub mod core;
pub mod db;
pub mod group_call;
pub mod group_engine;
pub mod group_media;
pub mod live;
pub mod media;
pub mod media_lock;
pub mod profile;
pub mod rich;
pub mod rtf;
pub mod screen_portal;
pub mod session;
pub mod stickers;
pub mod sync;
pub mod vault;
pub mod video_decode;

pub use core::{data_dir_from, default_data_dir, root_data_dir, AppCore, EventTx};
pub use zalo_media::video::resolve_media_tool;

/// Thông báo chung cho các module chưa port ở G0.
pub const NOT_SUPPORTED_G0: &str = "chưa hỗ trợ G0";

#[allow(dead_code)]
pub(crate) fn not_supported() -> String {
    NOT_SUPPORTED_G0.to_string()
}
