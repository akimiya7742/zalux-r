//! Giao diện điều khiển cuộc gọi cho tầng UI, uỷ quyền xử lý cho [`crate::call_engine`].

use std::sync::Arc;

use serde_json::{json, Value};

use crate::call_engine;
use crate::core::AppCore;

pub use crate::call_engine::{CallManager, IncomingCall, SessionSnapshot};

// Bin crate chỉ phụ thuộc `zalo-app` (không trực tiếp `zalo-media`), nên các
// API media cho Cài đặt được re-export qua facade này: bản chất vẫn là
// `zalo_media::audio::set_noise_suppression_enabled`,
// `zalo_media::audio_test::*` và `zalo_media::video::WebcamFilter`.
pub use zalo_media::audio::set_noise_suppression_enabled;
pub use zalo_media::audio_test::{
    play_pcm_sample, play_test_tone, record_mic_sample, LiveMicLoopback, MicSample,
};
pub use zalo_media::bg_effect::WebcamBackground;
pub use zalo_media::video::WebcamFilter;

fn call_id_of(raw: &str) -> Result<u64, String> {
    raw.trim()
        .parse::<u64>()
        .map_err(|_| "call_id không hợp lệ".to_string())
}

/// Bắt đầu gọi đi. Trả `{call_id}`; trạng thái tiếp theo qua event `call-state`.
pub async fn invite(core: &Arc<AppCore>, peer_uid: &str, video: bool) -> Result<Value, String> {
    let id = call_engine::invite(core, peer_uid, video)?;
    Ok(json!({"call_id": id}))
}

pub async fn accept(core: &Arc<AppCore>, call_id: &str) -> Result<Value, String> {
    call_engine::accept(core, call_id_of(call_id)?)?;
    Ok(json!({"ok": true}))
}

pub async fn accept_with_options(
    core: &Arc<AppCore>,
    call_id: &str,
    cam_start_off: bool,
) -> Result<Value, String> {
    call_engine::accept_with_options(core, call_id_of(call_id)?, cam_start_off)?;
    Ok(json!({"ok": true}))
}

pub async fn decline(core: &Arc<AppCore>, call_id: &str) -> Result<Value, String> {
    call_engine::decline(core, call_id_of(call_id)?);
    Ok(json!({"ok": true}))
}

pub async fn hangup(core: &AppCore, _call_id: &str) -> Result<Value, String> {
    Ok(json!({"ok": call_engine::hangup(core)}))
}

pub async fn mute(core: &AppCore, call_id: &str, muted: bool) -> Result<Value, String> {
    Ok(json!({
        "ok": call_engine::mute(core, call_id_of(call_id).unwrap_or(0), muted),
    }))
}

pub async fn set_speaker_off(core: &Arc<AppCore>, off: bool) -> Result<Value, String> {
    Ok(json!({"ok": call_engine::set_speaker_off(core, off)}))
}

pub async fn set_camera(core: &Arc<AppCore>, on: bool) -> Result<Value, String> {
    Ok(json!({"ok": call_engine::set_camera(core, on)}))
}

pub async fn set_audio_device(
    core: &Arc<AppCore>,
    input: Option<String>,
    output: Option<String>,
) -> Result<Value, String> {
    Ok(json!({"ok": call_engine::set_audio_device(core, input, output)}))
}

pub fn list_audio_devices() -> (Vec<(String, String)>, Vec<(String, String)>) {
    call_engine::list_audio_devices()
}

pub fn default_audio_devices(core: &AppCore) -> (String, String) {
    call_engine::preferred_audio_devices(&core.data_dir)
}

pub fn saved_audio_device_prefs(core: &AppCore) -> (String, String) {
    call_engine::saved_audio_device_prefs(&core.data_dir)
}

pub fn saved_video_device_pref(core: &AppCore) -> String {
    call_engine::saved_camera_device_pref(&core.data_dir)
}

pub fn list_video_devices() -> Vec<(String, String, bool)> {
    crate::call_video::list_video_devices()
        .into_iter()
        .map(|d| (d.path, d.label, d.is_ir))
        .collect()
}

pub fn default_video_device(core: &AppCore) -> String {
    call_engine::preferred_camera_device(&core.data_dir)
}

pub fn set_video_device(core: &AppCore, path: &str) {
    call_engine::save_camera_device_pref(&core.data_dir, path);
}

pub use crate::call_video::SETTINGS_CAM_PREVIEW_SLOT;
pub use crate::call_video::SettingsCameraPreview;

pub fn saved_camera_filter_pref(core: &AppCore) -> (String, bool) {
    call_engine::saved_camera_filter_pref(&core.data_dir)
}

pub fn set_camera_filter_pref(core: &AppCore, filter: &str, mirror: bool) {
    call_engine::save_camera_filter_pref(&core.data_dir, filter, mirror);
}

pub fn saved_camera_background_pref(core: &AppCore) -> (String, String) {
    call_engine::saved_camera_background_pref(&core.data_dir)
}

pub fn set_camera_background_pref(core: &AppCore, mode: &str, image_path: &str) {
    call_engine::save_camera_background_pref(&core.data_dir, mode, image_path);
}

pub fn start_settings_camera_preview(
    device: &str,
    filter: &str,
    mirror: bool,
) -> Result<SettingsCameraPreview, String> {
    crate::call_video::start_settings_camera_preview(device, filter, mirror)
}

pub fn start_settings_camera_preview_with_bg(
    core: &AppCore,
    device: &str,
    filter: &str,
    mirror: bool,
    bg_mode: &str,
    bg_image: &str,
) -> Result<SettingsCameraPreview, String> {
    crate::call_video::start_settings_camera_preview_with_bg(
        &core.data_dir,
        device,
        filter,
        mirror,
        bg_mode,
        bg_image,
    )
}

/// Cuộc gọi đến đang đổ chuông (nếu có).
pub fn incoming(core: &AppCore) -> Option<Value> {
    call_engine::incoming(core)
}
