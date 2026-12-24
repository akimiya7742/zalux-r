//! Phân mục "Thiết bị & Cuộc gọi" (0) của tab Âm thanh & Cuộc gọi:
//! chọn micro/loa/webcam, thử loa, ghi thử 4 giây nghe lại A/B gốc vs lọc ồn
//! RNNoise, nghe trực tiếp (live loopback), xem trước webcam và bộ lọc Pha 1.
//! Mọi thao tác mở thiết bị / ffmpeg / cpal đều chạy ở nền
//! (`crate::app::spawn_bg` + `spawn_blocking`); luồng UI GPUI không bao giờ bị chặn.
//! Toàn bộ thiết bị phải tắt khi đóng Cài đặt, rời tab/phân mục, có cuộc gọi
//! thật hoặc view bị drop — xem `AudioCallState::stop_all_tests`.

use super::*;
use gpui::AnimationExt as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

pub(super) const MIC_RECORD_MS: u64 = 4000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DeviceDropdown {
    Input,
    Output,
    Video,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SamplePlaybackMode {
    Original,
    Denoised,
}

fn webcam_filter_label(filter: crate::api::WebcamFilter, lang: Lang) -> &'static str {
    match filter {
        crate::api::WebcamFilter::None => t(lang, "Tự nhiên", "Natural"),
        crate::api::WebcamFilter::Bright => t(lang, "Sáng dịu", "Soft Bright"),
        crate::api::WebcamFilter::Warm => t(lang, "Ấm áp", "Warm"),
        crate::api::WebcamFilter::Cool => t(lang, "Trong trẻo", "Crisp"),
        crate::api::WebcamFilter::SoftSkin => t(lang, "Mịn nhẹ", "Soft Skin"),
        crate::api::WebcamFilter::Mono => t(lang, "Đen trắng", "Mono"),
    }
}

fn webcam_background_label(bg: crate::api::WebcamBackground, lang: Lang) -> &'static str {
    match bg {
        crate::api::WebcamBackground::None => t(lang, "Tắt", "Off"),
        crate::api::WebcamBackground::BlurSoft => t(lang, "Mờ nhẹ", "Soft Blur"),
        crate::api::WebcamBackground::BlurStrong => t(lang, "Mờ mạnh", "Strong Blur"),
        crate::api::WebcamBackground::Office => t(lang, "Văn phòng", "Office"),
        crate::api::WebcamBackground::Studio => t(lang, "Studio", "Studio"),
        crate::api::WebcamBackground::Cafe => t(lang, "Quán cà phê", "Cafe"),
        crate::api::WebcamBackground::Gradient => t(lang, "Trừu tượng", "Abstract"),
        crate::api::WebcamBackground::Custom => t(lang, "Ảnh nền", "Custom"),
    }
}

/// Giải mã ảnh thu nhỏ (tối đa 220px) của 4 phông nền chủ đề thật nhúng sẵn (chạy off-thread).
fn decode_preset_bg_thumbs(
) -> std::collections::HashMap<crate::api::WebcamBackground, Arc<gpui::RenderImage>> {
    let mut map = std::collections::HashMap::new();
    for bg in crate::api::WebcamBackground::ALL {
        if let Some(bytes) = bg.preset_webp_bytes() {
            if let Some(img) = media_cache::decode_bytes_to_render_image_sized(bytes, 220, 0) {
                map.insert(*bg, img);
            }
        }
    }
    map
}

/// Giải mã ảnh thu nhỏ (tối đa 220px) cho ảnh nền tự chọn từ đĩa (chạy off-thread, giới hạn 16 MiB).
fn decode_custom_bg_thumb(path: &str) -> Option<(String, Arc<gpui::RenderImage>)> {
    const MAX_CUSTOM_BG_BYTES: u64 = 16 * 1024 * 1024;
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let meta = std::fs::metadata(trimmed).ok()?;
    if !meta.is_file() || meta.len() > MAX_CUSTOM_BG_BYTES {
        return None;
    }
    let bytes = std::fs::read(trimmed).ok()?;
    let img = media_cache::decode_bytes_to_render_image_sized(&bytes, 220, 0)?;
    Some((trimmed.to_string(), img))
}

/// Số giây đếm ngược còn lại của lần ghi thử, luôn kẹp trong `[0, duration]`.
fn countdown_secs_left(elapsed_ms: u64, duration_ms: u64) -> u32 {
    let remaining_ms = duration_ms.saturating_sub(elapsed_ms);
    let secs = remaining_ms.div_ceil(1000);
    secs.min(u32::MAX as u64) as u32
}

/// Chuẩn hoá thiết bị đang chọn: giữ nguyên nếu chọn `"default"` hoặc còn trong
/// danh sách, ngược lại rơi về `fallback` (mặc định hệ thống) nếu có, rồi tới
/// thiết bị đầu tiên; danh sách rỗng thì giữ nguyên giá trị cũ.
fn normalize_selected_device(selected: &str, available_ids: &[String], fallback: &str) -> String {
    if selected == "default" {
        return "default".to_string();
    }
    if available_ids.iter().any(|id| id == selected) {
        return selected.to_string();
    }
    if available_ids.iter().any(|id| id == fallback) {
        return fallback.to_string();
    }
    if let Some(first) = available_ids.first() {
        return first.clone();
    }
    selected.to_string()
}

fn is_system_default(id: &str) -> bool {
    id.is_empty() || id == "default"
}

fn audio_device_label(list: &[(String, String)], selected: &str, lang: Lang) -> String {
    if is_system_default(selected) {
        return t(lang, "Mặc định hệ thống", "System default").to_string();
    }
    list.iter()
        .find(|(id, _)| id == selected)
        .map(|(_, label)| label.clone())
        .unwrap_or_else(|| selected.to_string())
}

fn video_device_label(list: &[(String, String, bool)], selected: &str, lang: Lang) -> String {
    list.iter()
        .find(|(path, _, _)| path == selected)
        .map(|(_, label, _)| label.clone())
        .unwrap_or_else(|| {
            if selected.is_empty() {
                t(lang, "Mặc định hệ thống", "System default").to_string()
            } else {
                selected.to_string()
            }
        })
}

fn video_is_ir(list: &[(String, String, bool)], selected: &str) -> bool {
    list.iter()
        .find(|(path, _, _)| path == selected)
        .map(|(_, _, is_ir)| *is_ir)
        .unwrap_or(false)
}

fn device_or_default(selected: &str) -> String {
    if selected.trim().is_empty() {
        "default".to_string()
    } else {
        selected.to_string()
    }
}

/// Tính kích thước `(w, h)` vừa khít bên trong khung `(max_w, max_h)` giữ nguyên
/// tỉ lệ khung hình camera `(frame_w, frame_h)` để không bao giờ cắt mặt hay méo hình.
fn fit_preview_rect(max_w: f32, max_h: f32, frame_w: u32, frame_h: u32) -> (f32, f32) {
    let mw = max_w.max(1.0);
    let mh = max_h.max(1.0);
    let aspect = if frame_w > 0 && frame_h > 0 {
        (frame_w as f32 / frame_h as f32).clamp(0.4, 2.5)
    } else {
        4.0 / 3.0
    };
    let mut h = mh;
    let mut w = h * aspect;
    if w > mw {
        w = mw;
        h = w / aspect;
    }
    (w.round().max(1.0), h.round().max(1.0))
}

// ---------------------------------------------------------------------------
// AudioCallState: trạng thái kiểm tra thiết bị của phân mục 0
// ---------------------------------------------------------------------------

pub(super) struct AudioCallState {
    pub(super) inputs: Vec<(String, String)>,
    pub(super) outputs: Vec<(String, String)>,
    pub(super) videos: Vec<(String, String, bool)>,
    pub(super) selected_input: String,
    pub(super) selected_output: String,
    pub(super) selected_video: String,
    pub(super) selected_filter: String,
    pub(super) camera_mirror: bool,
    pub(super) selected_bg_mode: String,
    pub(super) selected_bg_image: String,
    pub(super) bg_preset_thumbs:
        std::collections::HashMap<crate::api::WebcamBackground, Arc<gpui::RenderImage>>,
    pub(super) bg_custom_thumb: Option<(String, Arc<gpui::RenderImage>)>,
    pub(super) bg_model_installed: bool,
    pub(super) bg_model_downloading: bool,
    pub(super) bg_download_gen: u64,
    pub(super) devices_loaded: bool,
    pub(super) devices_loading: bool,
    pub(super) device_load_gen: u64,
    pub(super) open_dropdown: Option<DeviceDropdown>,
    pub(super) dropdown_closed_at: Option<Instant>,

    pub(super) speaker_testing: bool,
    pub(super) speaker_stop: Option<Arc<AtomicBool>>,
    pub(super) mic_recording: bool,
    pub(super) mic_record_stop: Option<Arc<AtomicBool>>,
    pub(super) mic_record_started: Option<Instant>,
    pub(super) recorded_sample: Option<Arc<crate::api::MicSample>>,
    pub(super) playback_mode: Option<SamplePlaybackMode>,
    pub(super) playback_stop: Option<Arc<AtomicBool>>,
    pub(super) live_loopback: Option<crate::api::LiveMicLoopback>,
    pub(super) live_loopback_starting: bool,
    pub(super) live_denoise_flag: Arc<AtomicBool>,
    pub(super) vu_level_bits: Arc<AtomicU32>,
    pub(super) vu_smoothed: f32,
    pub(super) audio_error: Option<String>,

    pub(super) cam_preview: Option<zalo_app::call_video::SettingsCameraPreview>,
    pub(super) cam_preview_active: bool,
    pub(super) cam_preview_starting: bool,
    pub(super) cam_preview_gen: u64,
    pub(super) cam_frame_seq: u64,
    pub(super) cam_frame_size: (u32, u32),
    pub(super) cam_render_image: Option<Arc<gpui::RenderImage>>,
    pub(super) stale_preview_images: Vec<Arc<gpui::RenderImage>>,
    pub(super) cam_error: Option<String>,

    loopback_gen: u64,
    vu_poll_active: bool,
    cam_poll_active: bool,
}

impl Default for AudioCallState {
    fn default() -> Self {
        Self {
            inputs: Vec::new(),
            outputs: Vec::new(),
            videos: Vec::new(),
            selected_input: String::new(),
            selected_output: String::new(),
            selected_video: String::new(),
            selected_filter: crate::api::WebcamFilter::None.as_key().to_string(),
            camera_mirror: false,
            selected_bg_mode: crate::api::WebcamBackground::None.as_key().to_string(),
            selected_bg_image: String::new(),
            bg_preset_thumbs: std::collections::HashMap::new(),
            bg_custom_thumb: None,
            bg_model_installed: false,
            bg_model_downloading: false,
            bg_download_gen: 0,
            devices_loaded: false,
            devices_loading: false,
            device_load_gen: 0,
            open_dropdown: None,
            dropdown_closed_at: None,
            speaker_testing: false,
            speaker_stop: None,
            mic_recording: false,
            mic_record_stop: None,
            mic_record_started: None,
            recorded_sample: None,
            playback_mode: None,
            playback_stop: None,
            live_loopback: None,
            live_loopback_starting: false,
            live_denoise_flag: Arc::new(AtomicBool::new(true)),
            vu_level_bits: Arc::new(AtomicU32::new(0.0f32.to_bits())),
            vu_smoothed: 0.0,
            audio_error: None,
            cam_preview: None,
            cam_preview_active: false,
            cam_preview_starting: false,
            cam_preview_gen: 0,
            cam_frame_seq: 0,
            cam_frame_size: (640, 480),
            cam_render_image: None,
            stale_preview_images: Vec::new(),
            cam_error: None,
            loopback_gen: 0,
            vu_poll_active: false,
            cam_poll_active: false,
        }
    }
}

impl AudioCallState {
    fn stop_speaker_test(&mut self) {
        if let Some(stop) = self.speaker_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        self.speaker_testing = false;
    }

    fn stop_mic_record(&mut self) {
        if let Some(stop) = self.mic_record_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        self.mic_recording = false;
        self.mic_record_started = None;
    }

    fn stop_playback(&mut self) {
        if let Some(stop) = self.playback_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        self.playback_mode = None;
    }

    pub(super) fn stop_live_loopback(&mut self) {
        self.loopback_gen = self.loopback_gen.wrapping_add(1);
        self.live_loopback_starting = false;
        if let Some(mut lb) = self.live_loopback.take() {
            // `.stop()` không chặn UI: việc join luồng nền được đẩy sang thread riêng.
            lb.stop();
        }
    }

    pub(super) fn stop_cam_preview(&mut self) {
        self.cam_preview_gen = self.cam_preview_gen.wrapping_add(1);
        self.cam_preview_active = false;
        self.cam_preview_starting = false;
        self.cam_frame_seq = 0;
        if let Some(img) = self.cam_render_image.take() {
            self.stale_preview_images.push(img);
        }
        if let Some(preview) = self.cam_preview.take() {
            // Giải phóng ffmpeg/V4L2 (tắt đèn LED) ở nền, không chặn luồng UI.
            std::thread::spawn(move || drop(preview));
        }
    }

    /// Dừng mọi kiểm tra âm thanh (loa thử, ghi thử, nghe lại, loopback).
    pub(super) fn stop_audio_tests(&mut self) {
        self.stop_speaker_test();
        self.stop_mic_record();
        self.stop_playback();
        self.stop_live_loopback();
        self.vu_level_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        self.vu_smoothed = 0.0;
    }

    /// Dừng triệt để mọi kiểm tra thiết bị, kể cả webcam: gọi khi đóng Cài đặt,
    /// rời tab/phân mục, có cuộc gọi thật hoặc view bị drop.
    pub(super) fn stop_all_tests(&mut self) {
        self.stop_audio_tests();
        self.stop_cam_preview();
        self.vu_level_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        self.vu_smoothed = 0.0;
        self.speaker_testing = false;
        self.mic_recording = false;
        self.playback_mode = None;
        self.live_loopback_starting = false;
    }

    /// Đưa toàn bộ thumbnail phông nền vào hàng đợi xả GPU atlas khi đóng Cài đặt
    /// để `flush_stale_images(window)` giải phóng sạch texture trên cửa sổ.
    pub(super) fn release_bg_thumbs(&mut self) {
        for (_, img) in self.bg_preset_thumbs.drain() {
            self.stale_preview_images.push(img);
        }
        if let Some((_, img)) = self.bg_custom_thumb.take() {
            self.stale_preview_images.push(img);
        }
        self.devices_loaded = false;
    }

    pub(super) fn flush_stale_images(&mut self, window: &mut Window) {
        for old in self.stale_preview_images.drain(..) {
            let _ = window.drop_image(old);
        }
    }
}

// ---------------------------------------------------------------------------
// SettingsModalView: vòng đời phân mục, tải thiết bị ở nền, các kiểm tra
// ---------------------------------------------------------------------------

impl SettingsModalView {
    pub(super) fn audio_call_segmented(
        &self,
        lang: Lang,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let view_devices = cx.entity().clone();
        let view_ringtones = cx.entity().clone();
        div()
            .w_full()
            .flex()
            .items_center()
            .gap(px(4.0))
            .p(px(3.5))
            .rounded(px(11.0))
            .bg(pal.control_track)
            .border_1()
            .border_color(pal.border)
            .child(seg_btn(
                "set-audio-call-sec-devices",
                Some(IconKind::Mic),
                t(lang, "Thiết bị & Cuộc gọi", "Devices & Calls"),
                self.audio_call_section == 0,
                pal,
                move |_, cx| {
                    view_devices.update(cx, |this, cx| {
                        this.select_audio_call_section(0, cx);
                    });
                },
            ))
            .child(seg_btn(
                "set-audio-call-sec-ringtones",
                Some(IconKind::Volume),
                t(lang, "Nhạc chuông & Thông báo", "Ringtones & Alerts"),
                self.audio_call_section == 1,
                pal,
                move |_, cx| {
                    view_ringtones.update(cx, |this, cx| {
                        this.select_audio_call_section(1, cx);
                    });
                },
            ))
            .into_any_element()
    }

    pub(super) fn select_audio_call_section(&mut self, section: usize, cx: &mut Context<Self>) {
        if section == self.audio_call_section {
            if section == 1 {
                self.trigger_sound_focus_scroll(cx);
            } else {
                cx.notify();
            }
            return;
        }
        if section == 1 {
            self.audio_call.stop_all_tests();
            self.trigger_sound_focus_scroll(cx);
        }
        self.audio_call_section = section;
        if section == 0 {
            sound::stop_preview();
            self.playing_file = None;
            self.refresh_audio_call_devices(cx);
        }
        cx.notify();
    }

    pub(super) fn refresh_audio_call_devices(&mut self, cx: &mut Context<Self>) {
        if self.audio_call.devices_loading {
            return;
        }
        self.audio_call.devices_loading = true;
        self.audio_call.device_load_gen = self.audio_call.device_load_gen.wrapping_add(1);
        let gen = self.audio_call.device_load_gen;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = crate::app::spawn_bg(async move {
                tokio::task::spawn_blocking(move || {
                    let (inputs, outputs) = crate::api::list_audio_devices();
                    let (saved_in, saved_out) = crate::api::saved_audio_device_prefs();
                    let (def_in, def_out) = crate::api::default_audio_devices();
                    let videos = crate::api::list_video_devices();
                    let saved_vid = crate::api::saved_video_device_pref();
                    let def_vid = crate::api::default_video_device();
                    let (filter, mirror) = crate::api::saved_camera_filter();
                    let (bg_mode, bg_image) = crate::api::saved_camera_background();
                    let bg_model_ok = crate::system::webcam_bg::is_model_installed();
                    let bg_thumbs = decode_preset_bg_thumbs();
                    let custom_thumb = decode_custom_bg_thumb(&bg_image);
                    (
                        inputs, outputs, saved_in, saved_out, def_in, def_out, videos, saved_vid,
                        def_vid, filter, mirror, bg_mode, bg_image, bg_model_ok, bg_thumbs,
                        custom_thumb,
                    )
                })
                .await
            })
            .await;
            let collected = match res {
                Ok(Ok(v)) => Some(v),
                _ => None,
            };
            let _ = this.update(cx, |view, cx| {
                if view.audio_call.device_load_gen != gen {
                    return;
                }
                view.audio_call.devices_loading = false;
                if let Some((
                    inputs,
                    outputs,
                    saved_in,
                    saved_out,
                    def_in,
                    def_out,
                    videos,
                    saved_vid,
                    def_vid,
                    filter,
                    mirror,
                    bg_mode,
                    bg_image,
                    bg_model_ok,
                    bg_thumbs,
                    custom_thumb,
                )) = collected
                {
                    let input_ids: Vec<String> =
                        inputs.iter().map(|(id, _)| id.clone()).collect();
                    let output_ids: Vec<String> =
                        outputs.iter().map(|(id, _)| id.clone()).collect();
                    let video_ids: Vec<String> =
                        videos.iter().map(|(path, _, _)| path.clone()).collect();
                    let cand_in = if saved_in.is_empty() {
                        def_in.clone()
                    } else {
                        saved_in
                    };
                    let cand_out = if saved_out.is_empty() {
                        def_out.clone()
                    } else {
                        saved_out
                    };
                    let cand_vid = if saved_vid.is_empty() {
                        def_vid.clone()
                    } else {
                        saved_vid
                    };
                    view.audio_call.selected_input =
                        normalize_selected_device(&cand_in, &input_ids, &def_in);
                    view.audio_call.selected_output =
                        normalize_selected_device(&cand_out, &output_ids, &def_out);
                    view.audio_call.selected_video =
                        normalize_selected_device(&cand_vid, &video_ids, &def_vid);
                    view.audio_call.inputs = inputs;
                    view.audio_call.outputs = outputs;
                    view.audio_call.videos = videos;
                    view.audio_call.selected_filter =
                        crate::api::WebcamFilter::from_key(&filter)
                            .as_key()
                            .to_string();
                    view.audio_call.camera_mirror = mirror;
                    view.audio_call.selected_bg_mode =
                        crate::api::WebcamBackground::from_key(&bg_mode)
                            .as_key()
                            .to_string();
                    view.audio_call.selected_bg_image = bg_image;
                    view.audio_call.bg_model_installed = bg_model_ok;
                    view.audio_call.bg_preset_thumbs = bg_thumbs;
                    view.audio_call.bg_custom_thumb = custom_thumb;
                    view.audio_call.devices_loaded = true;
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn save_audio_device_prefs_bg(&self, cx: &mut Context<Self>) {
        let input = self.audio_call.selected_input.clone();
        let output = self.audio_call.selected_output.clone();
        cx.spawn(async move |_, _cx| {
            let _ = crate::app::spawn_bg(async move {
                tokio::task::spawn_blocking(move || {
                    crate::api::set_audio_device_prefs(Some(&input), Some(&output));
                })
                .await
            })
            .await;
        })
        .detach();
    }

    fn save_video_device_bg(&self, cx: &mut Context<Self>) {
        let path = self.audio_call.selected_video.clone();
        cx.spawn(async move |_, _cx| {
            let _ = crate::app::spawn_bg(async move {
                tokio::task::spawn_blocking(move || {
                    crate::api::set_video_device(&path);
                })
                .await
            })
            .await;
        })
        .detach();
    }

    fn save_camera_filter_bg(&self, cx: &mut Context<Self>) {
        let filter = self.audio_call.selected_filter.clone();
        let mirror = self.audio_call.camera_mirror;
        cx.spawn(async move |_, _cx| {
            let _ = crate::app::spawn_bg(async move {
                tokio::task::spawn_blocking(move || {
                    crate::api::set_camera_filter(&filter, mirror);
                })
                .await
            })
            .await;
        })
        .detach();
    }

    fn save_camera_background_bg(&self, cx: &mut Context<Self>) {
        let mode = self.audio_call.selected_bg_mode.clone();
        let image = self.audio_call.selected_bg_image.clone();
        cx.spawn(async move |_, _cx| {
            let _ = crate::app::spawn_bg(async move {
                tokio::task::spawn_blocking(move || {
                    crate::api::set_camera_background(&mode, &image);
                })
                .await
            })
            .await;
        })
        .detach();
    }

    fn ensure_vu_poll(&mut self, cx: &mut Context<Self>) {
        if self.audio_call.vu_poll_active {
            return;
        }
        self.audio_call.vu_poll_active = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
                let keep = this
                    .update(cx, |view, cx| {
                        if view.audio_call.mic_recording
                            || view.audio_call.live_loopback.is_some()
                            || view.audio_call.live_loopback_starting
                        {
                            let raw = f32::from_bits(
                                view.audio_call.vu_level_bits.load(Ordering::Relaxed),
                            );
                            let clamped = if raw.is_finite() {
                                raw.clamp(0.0, 1.0)
                            } else {
                                0.0
                            };
                            // Làm mượt spring-decay kiểu đồng hồ VU phòng thu (lên nhanh, xuống êm).
                            let prev = view.audio_call.vu_smoothed;
                            let next = if clamped > prev {
                                prev * 0.35 + clamped * 0.65
                            } else {
                                prev * 0.72 + clamped * 0.28
                            };
                            view.audio_call.vu_smoothed = if next < 0.004 { 0.0 } else { next };
                            cx.notify();
                            true
                        } else {
                            view.audio_call.vu_poll_active = false;
                            view.audio_call.vu_smoothed = 0.0;
                            cx.notify();
                            false
                        }
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    fn ensure_cam_poll(&mut self, cx: &mut Context<Self>) {
        if self.audio_call.cam_poll_active {
            return;
        }
        self.audio_call.cam_poll_active = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(55))
                    .await;
                let keep = this
                    .update(cx, |view, cx| {
                        if !view.audio_call.cam_preview_active
                            && !view.audio_call.cam_preview_starting
                        {
                            view.audio_call.cam_poll_active = false;
                            return false;
                        }
                        if view.audio_call.cam_preview_active {
                            if let Some(live) = zalo_app::call_video::get_live_frame(
                                zalo_app::call::SETTINGS_CAM_PREVIEW_SLOT,
                            ) {
                                if live.seq != view.audio_call.cam_frame_seq {
                                    view.audio_call.cam_frame_seq = live.seq;
                                    if live.width > 0 && live.height > 0 {
                                        view.audio_call.cam_frame_size = (live.width, live.height);
                                    }
                                    let decoded = if let Some(rgb) = live.rgb.as_deref() {
                                        media_cache::render_image_from_rgb24(
                                            live.width,
                                            live.height,
                                            rgb,
                                        )
                                    } else if !live.jpeg.is_empty() {
                                        media_cache::decode_bytes_to_render_image(&live.jpeg, 0)
                                    } else {
                                        None
                                    };
                                    if let Some(img) = decoded {
                                        if let Some(old) =
                                            view.audio_call.cam_render_image.replace(img)
                                        {
                                            view.audio_call.stale_preview_images.push(old);
                                        }
                                        cx.notify();
                                    }
                                }
                            }
                        }
                        true
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    fn toggle_speaker_test(&mut self, cx: &mut Context<Self>) {
        if self.audio_call.speaker_testing {
            self.audio_call.stop_speaker_test();
            cx.notify();
            return;
        }
        self.audio_call.stop_audio_tests();
        self.audio_call.audio_error = None;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let stop_check = stop.clone();
        self.audio_call.speaker_stop = Some(stop);
        self.audio_call.speaker_testing = true;
        let out_device = device_or_default(&self.audio_call.selected_output);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = crate::app::spawn_bg(async move {
                tokio::task::spawn_blocking(move || {
                    crate::api::play_test_tone(&out_device, stop_bg)
                })
                .await
            })
            .await;
            let result: Result<(), String> = match res {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => Err(e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            let _ = this.update(cx, |view, cx| {
                let is_current = view
                    .audio_call
                    .speaker_stop
                    .as_ref()
                    .is_some_and(|s| Arc::ptr_eq(s, &stop_check));
                if is_current {
                    view.audio_call.speaker_testing = false;
                    view.audio_call.speaker_stop = None;
                    if let Err(e) = result {
                        if !stop_check.load(Ordering::Relaxed) {
                            view.audio_call.audio_error = Some(e);
                        }
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn toggle_mic_record_test(&mut self, cx: &mut Context<Self>) {
        if self.audio_call.mic_recording {
            // Dừng sớm: bản ghi dở dang vẫn được giao về khi tác vụ nền kết thúc.
            if let Some(stop) = self.audio_call.mic_record_stop.as_ref() {
                stop.store(true, Ordering::Relaxed);
            }
            cx.notify();
            return;
        }
        self.audio_call.stop_audio_tests();
        self.audio_call.audio_error = None;
        self.audio_call.recorded_sample = None;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let stop_check = stop.clone();
        let level_bits = self.audio_call.vu_level_bits.clone();
        self.audio_call.mic_record_stop = Some(stop);
        self.audio_call.mic_recording = true;
        self.audio_call.mic_record_started = Some(Instant::now());
        let in_device = device_or_default(&self.audio_call.selected_input);
        self.ensure_vu_poll(cx);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = crate::app::spawn_bg(async move {
                tokio::task::spawn_blocking(move || {
                    crate::api::record_mic_sample(
                        &in_device,
                        MIC_RECORD_MS as u32,
                        level_bits,
                        stop_bg,
                    )
                })
                .await
            })
            .await;
            let result: Result<crate::api::MicSample, String> = match res {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => Err(e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            let _ = this.update(cx, |view, cx| {
                let is_current = view
                    .audio_call
                    .mic_record_stop
                    .as_ref()
                    .is_some_and(|s| Arc::ptr_eq(s, &stop_check));
                if is_current {
                    view.audio_call.mic_recording = false;
                    view.audio_call.mic_record_started = None;
                    view.audio_call.mic_record_stop = None;
                    view.audio_call
                        .vu_level_bits
                        .store(0.0f32.to_bits(), Ordering::Relaxed);
                    match result {
                        Ok(sample) => {
                            view.audio_call.recorded_sample = Some(Arc::new(sample));
                        }
                        Err(e) => {
                            if !stop_check.load(Ordering::Relaxed) {
                                view.audio_call.audio_error = Some(e);
                            }
                        }
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn toggle_sample_playback(&mut self, mode: SamplePlaybackMode, cx: &mut Context<Self>) {
        if self.audio_call.playback_mode == Some(mode) {
            self.audio_call.stop_playback();
            cx.notify();
            return;
        }
        let Some(sample) = self.audio_call.recorded_sample.clone() else {
            return;
        };
        let pcm = match mode {
            SamplePlaybackMode::Original => sample.raw_pcm.clone(),
            SamplePlaybackMode::Denoised => sample.denoised_pcm.clone(),
        };
        self.audio_call.stop_audio_tests();
        self.audio_call.audio_error = None;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let stop_check = stop.clone();
        self.audio_call.playback_stop = Some(stop);
        self.audio_call.playback_mode = Some(mode);
        let out_device = device_or_default(&self.audio_call.selected_output);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = crate::app::spawn_bg(async move {
                tokio::task::spawn_blocking(move || {
                    crate::api::play_pcm_sample(&out_device, &pcm, stop_bg)
                })
                .await
            })
            .await;
            let result: Result<(), String> = match res {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => Err(e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            let _ = this.update(cx, |view, cx| {
                let is_current = view
                    .audio_call
                    .playback_stop
                    .as_ref()
                    .is_some_and(|s| Arc::ptr_eq(s, &stop_check));
                if is_current {
                    view.audio_call.playback_mode = None;
                    view.audio_call.playback_stop = None;
                    if let Err(e) = result {
                        if !stop_check.load(Ordering::Relaxed) {
                            view.audio_call.audio_error = Some(e);
                        }
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn set_live_loopback(&mut self, want: bool, denoise: bool, cx: &mut Context<Self>) {
        if !want {
            self.audio_call.stop_live_loopback();
            cx.notify();
            return;
        }
        if self.audio_call.live_loopback.is_some() || self.audio_call.live_loopback_starting {
            return;
        }
        self.audio_call.stop_audio_tests();
        self.audio_call.audio_error = None;
        self.audio_call
            .live_denoise_flag
            .store(denoise, Ordering::Relaxed);
        self.audio_call.live_loopback_starting = true;
        self.audio_call.loopback_gen = self.audio_call.loopback_gen.wrapping_add(1);
        let gen = self.audio_call.loopback_gen;
        let in_device = device_or_default(&self.audio_call.selected_input);
        let out_device = device_or_default(&self.audio_call.selected_output);
        let denoise_flag = self.audio_call.live_denoise_flag.clone();
        let level_bits = self.audio_call.vu_level_bits.clone();
        self.ensure_vu_poll(cx);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = crate::app::spawn_bg(async move {
                tokio::task::spawn_blocking(move || {
                    crate::api::LiveMicLoopback::start(
                        &in_device,
                        &out_device,
                        denoise_flag,
                        level_bits,
                    )
                })
                .await
            })
            .await;
            let result: Result<crate::api::LiveMicLoopback, String> = match res {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => Err(e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            let _ = this.update(cx, |view, cx| {
                let still_wanted = view.audio_call.loopback_gen == gen
                    && view.audio_call.live_loopback_starting
                    && view.tab == SettingsTab::Sound
                    && view.audio_call_section == 0;
                match result {
                    Ok(lb) => {
                        if still_wanted {
                            view.audio_call.live_loopback_starting = false;
                            view.audio_call.live_loopback = Some(lb);
                        } else {
                            // Đã đóng tab/tắt trong lúc mở thiết bị: thả ngay ở nền.
                            std::thread::spawn(move || drop(lb));
                        }
                    }
                    Err(e) => {
                        if view.audio_call.loopback_gen == gen
                            && view.audio_call.live_loopback_starting
                        {
                            view.audio_call.live_loopback_starting = false;
                            view.audio_call.audio_error = Some(e);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn apply_cam_start_result(
        &mut self,
        gen: u64,
        result: Result<zalo_app::call_video::SettingsCameraPreview, String>,
        cx: &mut Context<Self>,
    ) {
        if self.audio_call.cam_preview_gen != gen {
            // Thế hệ cũ về muộn (đã đổi filter/camera hoặc đã tắt): thả ở nền.
            if let Ok(preview) = result {
                std::thread::spawn(move || drop(preview));
            }
            return;
        }
        self.audio_call.cam_preview_starting = false;
        match result {
            Ok(preview) => {
                self.audio_call.cam_preview = Some(preview);
                self.audio_call.cam_preview_active = true;
                self.audio_call.cam_frame_seq = 0;
                self.ensure_cam_poll(cx);
            }
            Err(e) => {
                self.audio_call.cam_preview_active = false;
                self.audio_call.cam_error = Some(e);
            }
        }
        cx.notify();
    }

    fn start_cam_preview(&mut self, cx: &mut Context<Self>) {
        if self.audio_call.cam_preview_active || self.audio_call.cam_preview_starting {
            return;
        }
        self.audio_call.cam_error = None;
        self.audio_call.cam_preview_starting = true;
        self.audio_call.cam_preview_gen = self.audio_call.cam_preview_gen.wrapping_add(1);
        let gen = self.audio_call.cam_preview_gen;
        let device = self.audio_call.selected_video.clone();
        let filter = self.audio_call.selected_filter.clone();
        let mirror = self.audio_call.camera_mirror;
        let bg_mode = self.audio_call.selected_bg_mode.clone();
        let bg_image = self.audio_call.selected_bg_image.clone();
        let needs_model = crate::api::WebcamBackground::from_key(&bg_mode).needs_segmentation()
            && !self.audio_call.bg_model_installed;
        if needs_model {
            self.audio_call.bg_model_downloading = true;
        }
        self.ensure_cam_poll(cx);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = crate::app::spawn_bg(async move {
                if needs_model {
                    crate::system::webcam_bg::ensure_model_installed().await?;
                }
                tokio::task::spawn_blocking(move || {
                    crate::api::start_settings_camera_preview_with_bg(
                        &device, &filter, mirror, &bg_mode, &bg_image,
                    )
                })
                .await
                .map_err(|e| e.to_string())?
            })
            .await;
            let result = match res {
                Ok(Ok(p)) => Ok(p),
                Ok(Err(e)) => Err(e),
                Err(e) => Err(e.to_string()),
            };
            let _ = this.update(cx, |view, cx| {
                if needs_model {
                    view.audio_call.bg_model_downloading = false;
                    if result.is_ok() {
                        view.audio_call.bg_model_installed = true;
                    }
                }
                view.apply_cam_start_result(gen, result, cx);
            });
        })
        .detach();
    }

    /// Đổi camera/filter/mirror/phông nền khi đang xem trước: dừng preview cũ ngay trên
    /// luồng nền trước rồi mới mở preview mới (tránh `EBUSY` trên V4L2/DirectShow,
    /// tự thử lại 1 lần sau 150ms nếu driver vừa nhả thiết bị) và giữ khung hình cũ
    /// trong lúc chuyển để không bị chớp đen.
    fn restart_cam_preview(&mut self, cx: &mut Context<Self>) {
        if !self.audio_call.cam_preview_active && !self.audio_call.cam_preview_starting {
            return;
        }
        let old = self.audio_call.cam_preview.take();
        self.audio_call.cam_frame_seq = 0;
        self.audio_call.cam_preview_active = false;
        self.audio_call.cam_preview_starting = true;
        self.audio_call.cam_error = None;
        self.audio_call.cam_preview_gen = self.audio_call.cam_preview_gen.wrapping_add(1);
        let gen = self.audio_call.cam_preview_gen;
        let device = self.audio_call.selected_video.clone();
        let filter = self.audio_call.selected_filter.clone();
        let mirror = self.audio_call.camera_mirror;
        let bg_mode = self.audio_call.selected_bg_mode.clone();
        let bg_image = self.audio_call.selected_bg_image.clone();
        let needs_model = crate::api::WebcamBackground::from_key(&bg_mode).needs_segmentation()
            && !self.audio_call.bg_model_installed;
        if needs_model {
            self.audio_call.bg_model_downloading = true;
        }
        self.ensure_cam_poll(cx);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = crate::app::spawn_bg(async move {
                if needs_model {
                    crate::system::webcam_bg::ensure_model_installed().await?;
                }
                tokio::task::spawn_blocking(move || {
                    drop(old);
                    match crate::api::start_settings_camera_preview_with_bg(
                        &device, &filter, mirror, &bg_mode, &bg_image,
                    ) {
                        Ok(p) => Ok(p),
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(150));
                            crate::api::start_settings_camera_preview_with_bg(
                                &device, &filter, mirror, &bg_mode, &bg_image,
                            )
                        }
                    }
                })
                .await
                .map_err(|e| e.to_string())?
            })
            .await;
            let result = match res {
                Ok(Ok(p)) => Ok(p),
                Ok(Err(e)) => Err(e),
                Err(e) => Err(e.to_string()),
            };
            let _ = this.update(cx, |view, cx| {
                if needs_model {
                    view.audio_call.bg_model_downloading = false;
                    if result.is_ok() {
                        view.audio_call.bg_model_installed = true;
                    }
                }
                view.apply_cam_start_result(gen, result, cx);
            });
        })
        .detach();
    }

    fn select_audio_device(
        &mut self,
        kind: DeviceDropdown,
        device_id: String,
        cx: &mut Context<Self>,
    ) {
        self.audio_call.stop_audio_tests();
        match kind {
            DeviceDropdown::Input => self.audio_call.selected_input = device_id,
            DeviceDropdown::Output => self.audio_call.selected_output = device_id,
            DeviceDropdown::Video => {}
        }
        self.audio_call.open_dropdown = None;
        self.save_audio_device_prefs_bg(cx);
        cx.notify();
    }

    fn select_video_device(&mut self, path: String, cx: &mut Context<Self>) {
        self.audio_call.selected_video = path;
        self.audio_call.open_dropdown = None;
        self.audio_call.cam_error = None;
        self.save_video_device_bg(cx);
        if self.audio_call.cam_preview_active || self.audio_call.cam_preview_starting {
            self.restart_cam_preview(cx);
        }
        cx.notify();
    }

    fn set_camera_filter_key(&mut self, key: &str, cx: &mut Context<Self>) {
        self.audio_call.selected_filter = key.to_string();
        self.save_camera_filter_bg(cx);
        if self.audio_call.cam_preview_active || self.audio_call.cam_preview_starting {
            self.restart_cam_preview(cx);
        }
        cx.notify();
    }

    fn toggle_camera_mirror(&mut self, cx: &mut Context<Self>) {
        self.audio_call.camera_mirror = !self.audio_call.camera_mirror;
        self.save_camera_filter_bg(cx);
        if self.audio_call.cam_preview_active || self.audio_call.cam_preview_starting {
            self.restart_cam_preview(cx);
        }
        cx.notify();
    }

    fn ensure_bg_model_ready_then_apply(&mut self, cx: &mut Context<Self>) {
        if self.audio_call.bg_model_installed {
            if self.audio_call.cam_preview_active || self.audio_call.cam_preview_starting {
                self.restart_cam_preview(cx);
            }
            cx.notify();
            return;
        }
        if self.audio_call.bg_model_downloading {
            cx.notify();
            return;
        }
        self.audio_call.bg_model_downloading = true;
        self.audio_call.cam_error = None;
        self.audio_call.bg_download_gen = self.audio_call.bg_download_gen.wrapping_add(1);
        let gen = self.audio_call.bg_download_gen;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = crate::app::spawn_bg(async move {
                crate::system::webcam_bg::ensure_model_installed().await
            })
            .await;
            let outcome = match res {
                Ok(r) => r,
                Err(e) => Err(e.to_string()),
            };
            let _ = this.update(cx, |view, cx| {
                if view.audio_call.bg_download_gen != gen {
                    return;
                }
                view.audio_call.bg_model_downloading = false;
                match outcome {
                    Ok(_) => {
                        view.audio_call.bg_model_installed = true;
                        view.audio_call.cam_error = None;
                        if view.audio_call.cam_preview_active
                            || view.audio_call.cam_preview_starting
                        {
                            view.restart_cam_preview(cx);
                        }
                    }
                    Err(err) => {
                        view.audio_call.cam_error = Some(err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn set_camera_background_key(&mut self, key: &str, cx: &mut Context<Self>) {
        let mode = crate::api::WebcamBackground::from_key(key);
        if mode == crate::api::WebcamBackground::Custom
            && self.audio_call.selected_bg_image.trim().is_empty()
        {
            self.pick_custom_background_image(cx);
            return;
        }
        self.audio_call.selected_bg_mode = mode.as_key().to_string();
        self.audio_call.cam_error = None;
        self.save_camera_background_bg(cx);
        if mode.needs_segmentation() {
            self.ensure_bg_model_ready_then_apply(cx);
        } else if self.audio_call.cam_preview_active || self.audio_call.cam_preview_starting {
            self.restart_cam_preview(cx);
        }
        cx.notify();
    }

    fn pick_custom_background_image(&mut self, cx: &mut Context<Self>) {
        let lang = self.store.read(cx).lang();
        let title = t(lang, "Chọn ảnh phông nền webcam", "Choose webcam background image");
        cx.spawn(async move |this, cx| {
            let picked = rfd::AsyncFileDialog::new()
                .set_title(title)
                .add_filter("Images", &["png", "jpg", "jpeg", "webp"])
                .pick_file()
                .await;
            let Some(handle) = picked else {
                return;
            };
            let path_str = handle.path().to_string_lossy().to_string();
            let path_for_thumb = path_str.clone();
            let custom_thumb = crate::app::spawn_bg(async move {
                tokio::task::spawn_blocking(move || decode_custom_bg_thumb(&path_for_thumb))
                    .await
                    .ok()
                    .flatten()
            })
            .await
            .ok()
            .flatten();
            let _ = this.update(cx, |view, cx| {
                view.audio_call.selected_bg_image = path_str;
                if let Some(old) = view.audio_call.bg_custom_thumb.take() {
                    view.audio_call.stale_preview_images.push(old.1);
                }
                view.audio_call.bg_custom_thumb = custom_thumb;
                view.audio_call.selected_bg_mode =
                    crate::api::WebcamBackground::Custom.as_key().to_string();
                view.audio_call.cam_error = None;
                view.save_camera_background_bg(cx);
                view.ensure_bg_model_ready_then_apply(cx);
            });
        })
        .detach();
    }

    // -- Render ---------------------------------------------------------------

    fn render_audio_device_selector(
        &self,
        kind: DeviceDropdown,
        lang: Lang,
        pal: Palette,
        is_wide: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (icon_kind, title, selected, list): (
            IconKind,
            &'static str,
            String,
            Vec<(String, String)>,
        ) = match kind {
            DeviceDropdown::Input => (
                IconKind::Mic,
                t(lang, "Micro", "Microphone"),
                self.audio_call.selected_input.clone(),
                self.audio_call.inputs.clone(),
            ),
            DeviceDropdown::Output => (
                IconKind::Volume,
                t(lang, "Loa / Tai nghe", "Speaker / Headphones"),
                self.audio_call.selected_output.clone(),
                self.audio_call.outputs.clone(),
            ),
            DeviceDropdown::Video => unreachable!(),
        };
        let is_open = self.audio_call.open_dropdown == Some(kind);
        let selected_label = audio_device_label(&list, &selected, lang);
        let row_id = match kind {
            DeviceDropdown::Input => "set-audio-input-selector",
            DeviceDropdown::Output => "set-audio-output-selector",
            DeviceDropdown::Video => "set-video-selector",
        };
        let dd_w = px(if is_wide { 248.0 } else { 200.0 });
        let pop_w = px(if is_wide { 290.0 } else { 240.0 });
        let view_toggle = cx.entity().clone();
        let view_out = cx.entity().clone();

        let mut dd_wrap = div().relative().flex_shrink_0().child(
            div()
                .id(row_id)
                .w(dd_w)
                .h(px(30.0))
                .px(px(10.0))
                .rounded(px(8.0))
                .bg(pal.control_track)
                .border_1()
                .border_color(if is_open { pal.accent } else { pal.border })
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .cursor_pointer()
                .hover(move |s| s.border_color(pal.accent))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    view_toggle.update(cx, |this, cx| {
                        let just_closed = this
                            .audio_call
                            .dropdown_closed_at
                            .is_some_and(|t0| t0.elapsed() < Duration::from_millis(180));
                        this.audio_call.dropdown_closed_at = None;
                        if just_closed && this.audio_call.open_dropdown.is_none() {
                            return;
                        }
                        this.audio_call.open_dropdown =
                            if this.audio_call.open_dropdown == Some(kind) {
                                None
                            } else {
                                Some(kind)
                            };
                        cx.notify();
                    });
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(pal.text)
                        .whitespace_nowrap()
                        .truncate()
                        .child(selected_label),
                )
                .child(icon(
                    if is_open {
                        IconKind::ChevronUp
                    } else {
                        IconKind::ChevronDown
                    },
                    14.0,
                    pal.muted,
                )),
        );

        if is_open {
            let mut list_box = div()
                .id(SharedString::from(format!("{row_id}-lov-list")))
                .max_h(px(210.0))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(2.0));

            // Mục "Mặc định hệ thống" (sentinel "default") luôn có sẵn.
            {
                let item_id = SharedString::from(format!("set-audio-{row_id}-default"));
                let is_sel = is_system_default(&selected);
                let default_id = "default".to_string();
                let view_sel = cx.entity().clone();
                list_box = list_box.child(
                    div()
                        .id(item_id)
                        .flex_shrink_0()
                        .w_full()
                        .px(px(9.0))
                        .py(px(6.5))
                        .rounded(px(7.0))
                        .bg(if is_sel {
                            pal.accent_soft
                        } else {
                            gpui::transparent_black()
                        })
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.surface2))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            view_sel.update(cx, |this, cx| {
                                this.select_audio_device(kind, default_id.clone(), cx);
                            });
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.0))
                                .font_weight(if is_sel {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(if is_sel { pal.accent_fg } else { pal.text })
                                .whitespace_nowrap()
                                .truncate()
                                .child(t(lang, "Mặc định hệ thống", "System default")),
                        )
                        .when(is_sel, |d| {
                            d.child(icon(IconKind::Check, 13.5, pal.accent_fg))
                        }),
                );
            }

            for (idx, (dev_id, label)) in list.iter().enumerate() {
                let is_sel = &selected == dev_id;
                let dev_id_clone = dev_id.clone();
                let item_id = SharedString::from(format!("set-audio-{row_id}-{idx}"));
                let view_sel = cx.entity().clone();
                list_box = list_box.child(
                    div()
                        .id(item_id)
                        .flex_shrink_0()
                        .w_full()
                        .px(px(9.0))
                        .py(px(6.5))
                        .rounded(px(7.0))
                        .bg(if is_sel {
                            pal.accent_soft
                        } else {
                            gpui::transparent_black()
                        })
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.surface2))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            view_sel.update(cx, |this, cx| {
                                this.select_audio_device(kind, dev_id_clone.clone(), cx);
                            });
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.0))
                                .font_weight(if is_sel {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(if is_sel { pal.accent_fg } else { pal.text })
                                .whitespace_nowrap()
                                .truncate()
                                .child(label.clone()),
                        )
                        .when(is_sel, |d| {
                            d.child(icon(IconKind::Check, 13.5, pal.accent_fg))
                        }),
                );
            }

            if self.audio_call.devices_loaded && list.is_empty() {
                list_box = list_box.child(
                    div()
                        .px(px(9.0))
                        .py(px(6.0))
                        .text_size(px(11.5))
                        .text_color(pal.muted)
                        .child(t(
                            lang,
                            "Không tìm thấy thiết bị — cắm thiết bị rồi bấm Làm mới.",
                            "No device found — plug it in and tap Refresh.",
                        )),
                );
            }

            let popup = div()
                .id(SharedString::from(format!("{row_id}-lov-popup")))
                .occlude()
                .w(pop_w)
                .p(px(4.5))
                .rounded(px(11.0))
                .bg(pal.surface)
                .border_1()
                .border_color(pal.border_strong)
                .shadow_lg()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down_out(move |_, _, cx| {
                    view_out.update(cx, |this, cx| {
                        if this.audio_call.open_dropdown == Some(kind) {
                            this.audio_call.open_dropdown = None;
                            this.audio_call.dropdown_closed_at = Some(Instant::now());
                            cx.notify();
                        }
                    });
                })
                .child(list_box)
                .with_animation(
                    ElementId::Name(SharedString::from(format!("{row_id}-lov-enter"))),
                    gpui::Animation::new(Duration::from_millis(140))
                        .with_easing(gpui::ease_out_quint()),
                    |el, delta| el.opacity(0.25 + 0.75 * delta).mt(px((1.0 - delta) * 4.0)),
                );

            dd_wrap = dd_wrap.child(picker_overlay(popup, px(34.0), 72));
        }

        let mut right_ctrl = div().flex().items_center().gap(px(8.0)).flex_shrink_0();
        if kind == DeviceDropdown::Output {
            let testing = self.audio_call.speaker_testing;
            right_ctrl = right_ctrl.child(
                div()
                    .id("set-audio-output-test")
                    .h(px(30.0))
                    .px(px(10.0))
                    .rounded(px(8.0))
                    .bg(if testing { pal.accent } else { pal.surface2 })
                    .border_1()
                    .border_color(if testing {
                        pal.accent_border
                    } else {
                        pal.border
                    })
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .flex_shrink_0()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if testing { pal.accent_ink } else { pal.text2 })
                    .whitespace_nowrap()
                    .cursor_pointer()
                    .hover(move |s| {
                        if testing {
                            s
                        } else {
                            s.bg(pal.surface3)
                        }
                    })
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.toggle_speaker_test(cx);
                    }))
                    .child(icon(IconKind::Volume, 12.0, if testing {
                        pal.accent_ink
                    } else {
                        pal.muted
                    }))
                    .child(t(
                        lang,
                        if testing { "Đang phát…" } else { "Thử loa" },
                        if testing { "Playing…" } else { "Test speaker" },
                    )),
            );
        }
        right_ctrl = right_ctrl.child(dd_wrap);

        div()
            .w_full()
            .px(px(12.0))
            .py(px(7.0))
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .min_w(px(0.0))
                    .child(
                        div()
                            .size(px(26.0))
                            .rounded(px(7.5))
                            .bg(pal.accent_soft)
                            .border_1()
                            .border_color(pal.accent_border)
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .child(icon(icon_kind, 14.0, pal.accent_fg)),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text)
                            .child(title),
                    ),
            )
            .child(right_ctrl)
            .into_any_element()
    }

    fn render_video_device_selector(
        &self,
        lang: Lang,
        pal: Palette,
        is_wide: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected = self.audio_call.selected_video.clone();
        let list = self.audio_call.videos.clone();
        let is_open = self.audio_call.open_dropdown == Some(DeviceDropdown::Video);
        let selected_label = video_device_label(&list, &selected, lang);
        let selected_ir = video_is_ir(&list, &selected);
        let dd_w = px(if is_wide { 270.0 } else { 210.0 });
        let pop_w = px(if is_wide { 310.0 } else { 250.0 });
        let view_toggle = cx.entity().clone();
        let view_out = cx.entity().clone();

        let mut trigger_label = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(pal.text)
                    .whitespace_nowrap()
                    .truncate()
                    .child(selected_label),
            );
        if selected_ir {
            trigger_label = trigger_label.child(
                div()
                    .px(px(5.5))
                    .py(px(1.0))
                    .rounded(px(4.5))
                    .bg(pal.surface3)
                    .border_1()
                    .border_color(pal.border_strong)
                    .flex_shrink_0()
                    .text_size(px(9.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(pal.muted)
                    .child("IR"),
            );
        }

        let mut dd_wrap = div().relative().flex_shrink_0().child(
            div()
                .id("set-video-selector")
                .w(dd_w)
                .h(px(30.0))
                .px(px(10.0))
                .rounded(px(8.0))
                .bg(pal.control_track)
                .border_1()
                .border_color(if is_open { pal.accent } else { pal.border })
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .cursor_pointer()
                .hover(move |s| s.border_color(pal.accent))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    view_toggle.update(cx, |this, cx| {
                        let just_closed = this
                            .audio_call
                            .dropdown_closed_at
                            .is_some_and(|t0| t0.elapsed() < Duration::from_millis(180));
                        this.audio_call.dropdown_closed_at = None;
                        if just_closed && this.audio_call.open_dropdown.is_none() {
                            return;
                        }
                        this.audio_call.open_dropdown =
                            if this.audio_call.open_dropdown == Some(DeviceDropdown::Video) {
                                None
                            } else {
                                Some(DeviceDropdown::Video)
                            };
                        cx.notify();
                    });
                })
                .child(trigger_label)
                .child(icon(
                    if is_open {
                        IconKind::ChevronUp
                    } else {
                        IconKind::ChevronDown
                    },
                    14.0,
                    pal.muted,
                )),
        );

        if is_open {
            let mut list_box = div()
                .id("set-video-lov-list")
                .max_h(px(210.0))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(2.0));
            for (idx, (path, label, is_ir)) in list.iter().enumerate() {
                let is_sel = &selected == path;
                let path_clone = path.clone();
                let view_sel = cx.entity().clone();
                let mut item = div()
                    .id(SharedString::from(format!("set-video-item-{idx}")))
                    .flex_shrink_0()
                    .w_full()
                    .px(px(9.0))
                    .py(px(6.5))
                    .rounded(px(7.0))
                    .bg(if is_sel {
                        pal.accent_soft
                    } else {
                        gpui::transparent_black()
                    })
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface2))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        view_sel.update(cx, |this, cx| {
                            this.select_video_device(path_clone.clone(), cx);
                        });
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.0))
                            .font_weight(if is_sel {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(if is_sel { pal.accent_fg } else { pal.text })
                            .whitespace_nowrap()
                            .truncate()
                            .child(label.clone()),
                    );
                if *is_ir {
                    item = item.child(
                        div()
                            .px(px(5.5))
                            .py(px(1.0))
                            .rounded(px(4.5))
                            .bg(pal.surface3)
                            .border_1()
                            .border_color(pal.border_strong)
                            .flex_shrink_0()
                            .text_size(px(9.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(pal.muted)
                            .child("IR"),
                    );
                }
                if is_sel {
                    item = item.child(icon(IconKind::Check, 13.5, pal.accent_fg));
                }
                list_box = list_box.child(item);
            }
            if self.audio_call.devices_loaded && list.is_empty() {
                list_box = list_box.child(
                    div()
                        .px(px(9.0))
                        .py(px(6.0))
                        .text_size(px(11.5))
                        .text_color(pal.muted)
                        .child(t(
                            lang,
                            "Không tìm thấy webcam — cắm thiết bị rồi bấm Làm mới.",
                            "No webcam found — plug it in and tap Refresh.",
                        )),
                );
            }

            let popup = div()
                .id("set-video-lov-popup")
                .occlude()
                .w(pop_w)
                .p(px(4.5))
                .rounded(px(11.0))
                .bg(pal.surface)
                .border_1()
                .border_color(pal.border_strong)
                .shadow_lg()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down_out(move |_, _, cx| {
                    view_out.update(cx, |this, cx| {
                        if this.audio_call.open_dropdown == Some(DeviceDropdown::Video) {
                            this.audio_call.open_dropdown = None;
                            this.audio_call.dropdown_closed_at = Some(Instant::now());
                            cx.notify();
                        }
                    });
                })
                .child(list_box)
                .with_animation(
                    ElementId::Name(SharedString::from("set-video-lov-enter")),
                    gpui::Animation::new(Duration::from_millis(140))
                        .with_easing(gpui::ease_out_quint()),
                    |el, delta| el.opacity(0.25 + 0.75 * delta).mt(px((1.0 - delta) * 4.0)),
                );

            dd_wrap = dd_wrap.child(picker_overlay(popup, px(34.0), 72));
        }

        div()
            .w_full()
            .px(px(12.0))
            .py(px(7.0))
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .min_w(px(0.0))
                    .child(
                        div()
                            .size(px(26.0))
                            .rounded(px(7.5))
                            .bg(pal.accent_soft)
                            .border_1()
                            .border_color(pal.accent_border)
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .child(icon(IconKind::Video, 14.0, pal.accent_fg)),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text)
                            .child(t(lang, "Webcam", "Webcam")),
                    ),
            )
            .child(dd_wrap)
            .into_any_element()
    }

    pub(super) fn render_audio_call_section(
        &self,
        lang: Lang,
        cfg: &window_state::ShellSettings,
        pal: Palette,
        is_wide: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // --- Card 1: Âm thanh cuộc gọi & Kiểm tra lọc ồn ---
        let st_noise = self.store.clone();
        let view_noise = cx.entity().clone();
        let noise_row = grouped_toggle_row(
            "set-call-noise",
            IconKind::Sparkles,
            t(lang, "Lọc ồn micro", "Mic noise suppression"),
            t(
                lang,
                "Giảm tiếng quạt, gõ phím và tạp âm nền khi gọi",
                "Reduce fan, keyboard, and background noise during calls",
            ),
            cfg.call_noise_suppression,
            false,
            true,
            pal,
            move |v, window, cx| {
                apply_shell_patch(
                    &st_noise,
                    json!({ "call_noise_suppression": v }),
                    Some(window),
                    cx,
                );
                view_noise.update(cx, |this, cx| {
                    this.audio_call.live_denoise_flag.store(v, Ordering::Relaxed);
                    cx.notify();
                });
            },
        );

        let vu_level = self.audio_call.vu_smoothed.clamp(0.0, 1.0);
        const VU_BARS: usize = 24;
        let active_bars = (vu_level * VU_BARS as f32).round() as usize;
        let mut vu_strip = div()
            .flex_1()
            .min_w(px(0.0))
            .h(px(14.0))
            .flex()
            .items_center()
            .gap(px(2.5));
        for idx in 0..VU_BARS {
            let lit = idx < active_bars;
            let bar_color = if !lit {
                pal.control_track
            } else if idx >= 20 {
                pal.danger
            } else if idx >= 15 {
                pal.amber
            } else {
                pal.green
            };
            let bar_h = if lit { 11.0 } else { 7.0 };
            vu_strip = vu_strip.child(
                div()
                    .flex_1()
                    .h(px(bar_h))
                    .rounded_full()
                    .bg(bar_color),
            );
        }

        let recording = self.audio_call.mic_recording;
        let loopback_on = self.audio_call.live_loopback.is_some()
            || self.audio_call.live_loopback_starting;
        let denoise_cfg = cfg.call_noise_suppression;
        let record_secs = match self.audio_call.mic_record_started {
            Some(started) => countdown_secs_left(
                started.elapsed().as_millis() as u64,
                MIC_RECORD_MS,
            ),
            None => 0,
        };
        let record_label = if recording {
            format!("{} {}s", t(lang, "Đang ghi…", "Recording…"), record_secs)
        } else {
            t(lang, "Ghi thử 4 giây", "Record 4s test").to_string()
        };

        let live_dot = div()
            .size(px(7.0))
            .rounded_full()
            .bg(if loopback_on {
                hex(0xffffff)
            } else {
                pal.green
            })
            .with_animation(
                ElementId::Name(SharedString::from("set-live-lb-pulse")),
                gpui::Animation::new(Duration::from_millis(1200)).repeat(),
                |el, delta| {
                    let wave = 0.45 + 0.55 * (0.5 - 0.5 * (delta * std::f32::consts::TAU).cos());
                    el.opacity(wave)
                },
            );

        let mut test_area = div()
            .w_full()
            .px(px(14.0))
            .py(px(12.0))
            .flex()
            .flex_col()
            .gap(px(11.0))
            .border_t_1()
            .border_color(pal.line_soft)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.muted)
                            .child(t(lang, "Mức micro", "Mic level")),
                    )
                    .child(vu_strip),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("set-mic-record-test")
                            .h(px(32.0))
                            .px(px(12.0))
                            .rounded(px(9.0))
                            .bg(if recording { pal.accent } else { pal.surface2 })
                            .border_1()
                            .border_color(if recording {
                                pal.accent_border
                            } else {
                                pal.border
                            })
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .flex_shrink_0()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if recording {
                                pal.accent_ink
                            } else {
                                pal.text
                            })
                            .whitespace_nowrap()
                            .cursor_pointer()
                            .hover(move |s| {
                                if recording {
                                    s
                                } else {
                                    s.bg(pal.surface3)
                                }
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.toggle_mic_record_test(cx);
                            }))
                            .child(icon(
                                IconKind::Mic,
                                13.0,
                                if recording { pal.accent_ink } else { pal.muted },
                            ))
                            .child(record_label),
                    )
                    .child(
                        div()
                            .id("set-live-loopback-btn")
                            .h(px(32.0))
                            .px(px(12.0))
                            .rounded(px(9.0))
                            .bg(if loopback_on {
                                pal.danger
                            } else {
                                pal.surface2
                            })
                            .border_1()
                            .border_color(if loopback_on {
                                pal.danger
                            } else {
                                pal.border
                            })
                            .flex()
                            .items_center()
                            .gap(px(6.5))
                            .flex_shrink_0()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if loopback_on {
                                hex(0xffffff)
                            } else {
                                pal.text
                            })
                            .whitespace_nowrap()
                            .cursor_pointer()
                            .hover(move |s| {
                                if loopback_on {
                                    s.opacity(0.92)
                                } else {
                                    s.bg(pal.surface3)
                                }
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.set_live_loopback(!loopback_on, denoise_cfg, cx);
                            }))
                            .when(loopback_on, |d| d.child(live_dot))
                            .when(!loopback_on, |d| {
                                d.child(icon(IconKind::Volume, 13.0, pal.muted))
                            })
                            .child(if loopback_on {
                                t(lang, "Dừng nghe trực tiếp", "Stop live listen")
                            } else {
                                t(lang, "Nghe trực tiếp", "Live listen")
                            }),
                    ),
            );

        if self.audio_call.recorded_sample.is_some() && !recording {
            let mode = self.audio_call.playback_mode;
            let orig_active = mode == Some(SamplePlaybackMode::Original);
            let den_active = mode == Some(SamplePlaybackMode::Denoised);
            test_area = test_area.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.0))
                    .p(px(8.0))
                    .rounded(px(10.0))
                    .bg(pal.control_track)
                    .border_1()
                    .border_color(pal.line_soft)
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.muted)
                            .mr(px(2.0))
                            .child(t(lang, "So sánh bản ghi:", "Compare sample:")),
                    )
                    .child(
                        div()
                            .id("set-mic-play-original")
                            .h(px(29.0))
                            .px(px(11.0))
                            .rounded(px(8.0))
                            .bg(if orig_active { pal.accent } else { pal.surface })
                            .border_1()
                            .border_color(if orig_active {
                                pal.accent_border
                            } else {
                                pal.border
                            })
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .flex_shrink_0()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if orig_active {
                                pal.accent_ink
                            } else {
                                pal.text2
                            })
                            .whitespace_nowrap()
                            .cursor_pointer()
                            .hover(move |s| {
                                if orig_active {
                                    s
                                } else {
                                    s.bg(pal.surface2)
                                }
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.toggle_sample_playback(SamplePlaybackMode::Original, cx);
                            }))
                            .child(icon(
                                if orig_active {
                                    IconKind::Pause
                                } else {
                                    IconKind::Play
                                },
                                11.0,
                                if orig_active {
                                    pal.accent_ink
                                } else {
                                    pal.muted
                                },
                            ))
                            .child(if orig_active {
                                t(lang, "Dừng nghe", "Stop")
                            } else {
                                t(lang, "Nghe bản gốc", "Play original")
                            }),
                    )
                    .child(
                        div()
                            .id("set-mic-play-denoised")
                            .h(px(29.0))
                            .px(px(11.0))
                            .rounded(px(8.0))
                            .bg(if den_active {
                                pal.accent
                            } else {
                                pal.accent_soft
                            })
                            .border_1()
                            .border_color(pal.accent_border)
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .flex_shrink_0()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if den_active {
                                pal.accent_ink
                            } else {
                                pal.accent_fg
                            })
                            .whitespace_nowrap()
                            .cursor_pointer()
                            .hover(move |s| {
                                if den_active {
                                    s
                                } else {
                                    s.bg(hexa(pal.accent_rgb, 0.28))
                                }
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.toggle_sample_playback(SamplePlaybackMode::Denoised, cx);
                            }))
                            .child(icon(
                                if den_active {
                                    IconKind::Pause
                                } else {
                                    IconKind::Sparkles
                                },
                                11.0,
                                if den_active {
                                    pal.accent_ink
                                } else {
                                    pal.accent_fg
                                },
                            ))
                            .child(if den_active {
                                t(lang, "Dừng nghe", "Stop")
                            } else {
                                t(lang, "Nghe sau lọc ồn", "Play denoised")
                            }),
                    )
                    .with_animation(
                        ElementId::Name(SharedString::from("set-mic-ab-enter")),
                        gpui::Animation::new(Duration::from_millis(180))
                            .with_easing(gpui::ease_out_quint()),
                        |el, delta| el.opacity(0.2 + 0.8 * delta).mt(px((1.0 - delta) * 4.0)),
                    ),
            );
        }

        test_area = test_area.child(
            div()
                .w_full()
                .text_size(px(11.2))
                .text_color(pal.muted)
                .whitespace_normal()
                .child(t(
                    lang,
                    "Nên đeo tai nghe khi dùng Nghe trực tiếp để tránh hú loa; gạt công tắc Lọc ồn ở trên để so sánh ngay.",
                    "Use headphones with Live listen to avoid feedback; toggle Noise suppression above to hear changes immediately.",
                )),
        );

        if let Some(err) = self.audio_call.audio_error.clone() {
            test_area = test_area.child(
                div()
                    .w_full()
                    .text_size(px(11.5))
                    .text_color(pal.danger)
                    .whitespace_normal()
                    .child(err),
            );
        }

        let loading = self.audio_call.devices_loading;
        let mut card1 = div()
            .w_full()
            .rounded(px(14.0))
            .bg(pal.surface)
            .border_1()
            .border_color(pal.border)
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .w_full()
                    .px(px(12.0))
                    .py(px(10.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text)
                            .child(t(lang, "Âm thanh cuộc gọi", "Call audio")),
                    )
                    .child(
                        div()
                            .id("set-audio-call-refresh")
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(8.0))
                            .bg(pal.surface2)
                            .border_1()
                            .border_color(pal.border)
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .flex_shrink_0()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text2)
                            .whitespace_nowrap()
                            .cursor_pointer()
                            .hover(move |s| s.bg(pal.surface3).text_color(pal.text))
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.refresh_audio_call_devices(cx);
                            }))
                            .child(icon(IconKind::Refresh, 12.0, pal.muted))
                            .child(if loading {
                                t(lang, "Đang quét…", "Scanning…")
                            } else {
                                t(lang, "Làm mới", "Refresh")
                            }),
                    ),
            );
        if loading {
            card1 = card1.child(
                div()
                    .w_full()
                    .px(px(12.0))
                    .pb(px(8.0))
                    .text_size(px(11.5))
                    .text_color(pal.muted)
                    .child(t(lang, "Đang quét thiết bị…", "Scanning devices…")),
            );
        }
        card1 = card1
            .child(self.render_audio_device_selector(DeviceDropdown::Input, lang, pal, is_wide, cx))
            .child(
                div()
                    .w_full()
                    .border_t_1()
                    .border_color(pal.line_soft)
                    .child(self.render_audio_device_selector(
                        DeviceDropdown::Output,
                        lang,
                        pal,
                        is_wide,
                        cx,
                    )),
            )
            .child(noise_row)
            .child(test_area);

        // --- Card 2: Camera & Bộ lọc ---
        let cam_active = self.audio_call.cam_preview_active;
        let cam_starting = self.audio_call.cam_preview_starting;
        let render_img = self.audio_call.cam_render_image.clone();
        let current_filter = crate::api::WebcamFilter::from_key(&self.audio_call.selected_filter);
        let current_bg = crate::api::WebcamBackground::from_key(&self.audio_call.selected_bg_mode);
        let bg_downloading = self.audio_call.bg_model_downloading;
        let bg_custom_name = std::path::Path::new(self.audio_call.selected_bg_image.trim())
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string);
        let mirror_active = self.audio_call.camera_mirror;
        let stage_h = if is_wide { 320.0 } else { 250.0 };
        let max_stage_w = if is_wide { 540.0 } else { 380.0 };
        let (fw, fh) = self.audio_call.cam_frame_size;
        let (fit_w, fit_h) = fit_preview_rect(max_stage_w, stage_h, fw, fh);

        let mut frame_inner: gpui::Div = div()
            .w_full()
            .h_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(8.0))
            .px(px(12.0));
        if cam_active || cam_starting {
            frame_inner = frame_inner
                .child(icon(IconKind::Camera, 26.0, pal.muted))
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(pal.muted)
                        .text_center()
                        .child(t(
                            lang,
                            "Đang mở camera, chờ khung hình đầu tiên…",
                            "Opening camera, waiting for the first frame…",
                        )),
                );
        } else {
            frame_inner = frame_inner
                .child(icon(IconKind::CameraOff, 26.0, pal.muted))
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(pal.muted)
                        .text_center()
                        .child(t(
                            lang,
                            "Camera đang tắt — chỉ bật khi bạn bấm Xem trước",
                            "Camera is off — it only turns on when you tap Preview",
                        )),
                )
                .child(
                    div()
                        .id("set-cam-preview-start")
                        .mt(px(2.0))
                        .px(px(12.0))
                        .py(px(6.5))
                        .rounded(px(8.0))
                        .bg(pal.accent)
                        .border_1()
                        .border_color(pal.accent_border)
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .flex_shrink_0()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.accent_ink)
                        .whitespace_nowrap()
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.accent2))
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.start_cam_preview(cx);
                        }))
                        .child(icon(IconKind::Camera, 12.5, pal.accent_ink))
                        .child(t(lang, "Bật xem trước", "Turn on preview")),
                );
        }

        let mut frame = div()
            .relative()
            .w_full()
            .h(px(stage_h))
            .rounded(px(10.0))
            .bg(if cam_active || cam_starting {
                hex(0x0b0e14)
            } else {
                pal.control_track
            })
            .border_1()
            .border_color(pal.border)
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center();
        if let Some(img_arc) = render_img.filter(|_| cam_active || cam_starting) {
            frame = frame.child(
                img(ImageSource::Render(img_arc))
                    .w(px(fit_w))
                    .h(px(fit_h))
                    .object_fit(ObjectFit::Contain),
            );
        } else {
            frame = frame.child(frame_inner);
        }
        if cam_active || cam_starting {
            let mut live_badge = String::from("LIVE");
            if mirror_active {
                live_badge.push_str(" · ");
                live_badge.push_str(t(lang, "Lật gương", "Mirror"));
            }
            if current_filter != crate::api::WebcamFilter::None {
                live_badge.push_str(" · ");
                live_badge.push_str(webcam_filter_label(current_filter, lang));
            }
            if current_bg != crate::api::WebcamBackground::None {
                live_badge.push_str(" · ");
                live_badge.push_str(webcam_background_label(current_bg, lang));
            }
            let cam_live_dot = div()
                .size(px(7.0))
                .rounded_full()
                .bg(pal.green)
                .with_animation(
                    ElementId::Name(SharedString::from("set-cam-live-pulse")),
                    gpui::Animation::new(Duration::from_millis(1400)).repeat(),
                    |el, delta| {
                        let wave = 0.45 + 0.55 * (0.5 - 0.5 * (delta * std::f32::consts::TAU).cos());
                        el.opacity(wave)
                    },
                );
            frame = frame.child(
                div()
                    .absolute()
                    .top(px(8.0))
                    .left(px(8.0))
                    .px(px(9.0))
                    .py(px(4.5))
                    .rounded_full()
                    .bg(hexa(0x000000, 0.62))
                    .border_1()
                    .border_color(hexa(0xffffff, 0.14))
                    .flex()
                    .items_center()
                    .gap(px(5.5))
                    .flex_shrink_0()
                    .child(cam_live_dot)
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(hex(0xffffff))
                            .child(live_badge),
                    ),
            );
            frame = frame.child(
                div()
                    .id("set-cam-preview-stop")
                    .absolute()
                    .top(px(8.0))
                    .right(px(8.0))
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(8.0))
                    .bg(hexa(0x000000, 0.55))
                    .border_1()
                    .border_color(hexa(0xffffff, 0.25))
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .flex_shrink_0()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hex(0xffffff))
                    .whitespace_nowrap()
                    .cursor_pointer()
                    .hover(move |s| s.bg(hexa(0x000000, 0.75)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.audio_call.stop_cam_preview();
                        cx.notify();
                    }))
                    .child(icon(IconKind::CameraOff, 12.0, hex(0xffffff)))
                    .child(t(lang, "Tắt xem trước", "Turn off preview")),
            );
        }

        let mut chips = div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .id("set-cam-mirror")
                    .px(px(10.0))
                    .py(px(5.5))
                    .rounded(px(999.0))
                    .bg(if mirror_active {
                        pal.accent
                    } else {
                        pal.surface2
                    })
                    .border_1()
                    .border_color(if mirror_active {
                        pal.accent_border
                    } else {
                        pal.border
                    })
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .flex_shrink_0()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if mirror_active {
                        pal.accent_ink
                    } else {
                        pal.text2
                    })
                    .whitespace_nowrap()
                    .cursor_pointer()
                    .hover(move |s| {
                        if mirror_active {
                            s
                        } else {
                            s.bg(pal.surface3)
                        }
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.toggle_camera_mirror(cx);
                    }))
                    .child(icon(
                        IconKind::Refresh,
                        11.5,
                        if mirror_active {
                            pal.accent_ink
                        } else {
                            pal.muted
                        },
                    ))
                    .child(t(lang, "Lật gương", "Mirror")),
            );
        for filter in crate::api::WebcamFilter::ALL {
            let is_active = *filter == current_filter;
            let key = filter.as_key();
            chips = chips.child(
                div()
                    .id(format!("set-cam-filter-{key}"))
                    .px(px(10.0))
                    .py(px(5.5))
                    .rounded(px(999.0))
                    .bg(if is_active {
                        pal.accent_soft
                    } else {
                        pal.surface2
                    })
                    .border_1()
                    .border_color(if is_active {
                        pal.accent_border
                    } else {
                        pal.border
                    })
                    .flex()
                    .items_center()
                    .flex_shrink_0()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if is_active { pal.accent_fg } else { pal.text2 })
                    .whitespace_nowrap()
                    .cursor_pointer()
                    .hover(move |s| {
                        if is_active {
                            s
                        } else {
                            s.bg(pal.surface3)
                        }
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.set_camera_filter_key(key, cx);
                    }))
                    .child(webcam_filter_label(*filter, lang)),
            );
        }

        let tile_w = if is_wide { 112.0 } else { 94.0 };
        let tile_h = if is_wide { 68.0 } else { 58.0 };
        let mut bg_grid = div().w_full().flex().flex_wrap().items_center().gap(px(8.0));
        for bg in crate::api::WebcamBackground::ALL {
            let is_active = *bg == current_bg;
            let key = bg.as_key();
            let label = webcam_background_label(*bg, lang);
            let thumb_opt = match bg {
                crate::api::WebcamBackground::Custom => self
                    .audio_call
                    .bg_custom_thumb
                    .as_ref()
                    .map(|(_, im)| im.clone()),
                _ => self.audio_call.bg_preset_thumbs.get(bg).cloned(),
            };
            let has_photo = thumb_opt.is_some();

            let mut tile = div()
                .id(format!("set-cam-bg-{key}"))
                .relative()
                .w(px(tile_w))
                .h(px(tile_h))
                .rounded(px(10.0))
                .overflow_hidden()
                .bg(if has_photo {
                    hex(0x0f141d)
                } else if *bg == crate::api::WebcamBackground::BlurSoft {
                    if pal.is_dark { hex(0x1f2937) } else { hex(0xe2e8f0) }
                } else if *bg == crate::api::WebcamBackground::BlurStrong {
                    if pal.is_dark { hex(0x172033) } else { hex(0xdbe4f0) }
                } else {
                    pal.surface2
                })
                .border_2()
                .border_color(if is_active {
                    pal.accent
                } else if pal.is_dark {
                    hexa(0xffffff, 0.10)
                } else {
                    hexa(0x0f172a, 0.10)
                })
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .cursor_pointer()
                .hover(move |s| {
                    if is_active {
                        s
                    } else {
                        s.border_color(pal.accent_border)
                    }
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.set_camera_background_key(key, cx);
                }));

            if let Some(thumb) = thumb_opt {
                tile = tile
                    .child(
                        img(ImageSource::Render(thumb))
                            .size_full()
                            .object_fit(ObjectFit::Cover),
                    )
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .bottom_0()
                            .px(px(6.0))
                            .py(px(3.5))
                            .bg(hexa(0x000000, 0.56))
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hex(0xffffff))
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(label),
                    );
            } else {
                // Minh hoạ trực quan cho Tắt / Mờ nhẹ / Mờ mạnh / Ảnh nền trống.
                match bg {
                    crate::api::WebcamBackground::BlurSoft
                    | crate::api::WebcamBackground::BlurStrong => {
                        let strong = *bg == crate::api::WebcamBackground::BlurStrong;
                        tile = tile
                            .child(
                                div()
                                    .absolute()
                                    .top(px(if strong { -6.0 } else { 4.0 }))
                                    .left(px(if strong { 8.0 } else { 14.0 }))
                                    .size(px(if strong { 46.0 } else { 30.0 }))
                                    .rounded_full()
                                    .bg(hexa(0x60a5fa, if strong { 0.30 } else { 0.24 })),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .bottom(px(if strong { -4.0 } else { 8.0 }))
                                    .right(px(if strong { 6.0 } else { 12.0 }))
                                    .size(px(if strong { 42.0 } else { 26.0 }))
                                    .rounded_full()
                                    .bg(hexa(0x818cf8, if strong { 0.28 } else { 0.20 })),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .gap(px(3.0))
                                    .child(icon(
                                        IconKind::BlurGrid,
                                        if strong { 17.0 } else { 15.0 },
                                        if is_active { pal.accent_fg } else { pal.text2 },
                                    ))
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(if is_active { pal.accent_fg } else { pal.text })
                                            .child(label),
                                    ),
                            );
                    }
                    crate::api::WebcamBackground::Custom => {
                        tile = tile.child(
                            div()
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap(px(3.5))
                                .child(icon(
                                    IconKind::Image,
                                    16.0,
                                    if is_active { pal.accent_fg } else { pal.muted },
                                ))
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if is_active { pal.accent_fg } else { pal.text2 })
                                        .child(label),
                                ),
                        );
                    }
                    _ => {
                        tile = tile.child(
                            div()
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap(px(3.5))
                                .child(icon(
                                    IconKind::CameraOff,
                                    15.0,
                                    if is_active { pal.accent_fg } else { pal.muted },
                                ))
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if is_active { pal.accent_fg } else { pal.text2 })
                                        .child(label),
                                ),
                        );
                    }
                }
            }

            if is_active {
                tile = tile.child(
                    div()
                        .absolute()
                        .top(px(5.0))
                        .right(px(5.0))
                        .size(px(16.0))
                        .rounded_full()
                        .bg(pal.accent)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon(IconKind::Check, 10.0, pal.accent_ink)),
                );
            }

            if *bg == crate::api::WebcamBackground::Custom && bg_custom_name.is_some() {
                tile = tile.child(
                    div()
                        .id("set-cam-bg-pick-other")
                        .absolute()
                        .top(px(5.0))
                        .left(px(5.0))
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(6.0))
                        .bg(hexa(0x000000, 0.62))
                        .text_size(px(9.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(hex(0xffffff))
                        .cursor_pointer()
                        .hover(move |s| s.bg(hexa(0x000000, 0.82)))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.pick_custom_background_image(cx);
                        }))
                        .child(t(lang, "Đổi", "Edit")),
                );
            }

            bg_grid = bg_grid.child(tile);
        }

        let mut bg_header = div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(pal.text2)
                    .child(t(lang, "Phông nền", "Background")),
            );
        if bg_downloading {
            bg_header = bg_header.child(
                div()
                    .text_size(px(11.0))
                    .text_color(pal.accent_fg)
                    .whitespace_nowrap()
                    .child(t(lang, "Đang tải…", "Downloading…")),
            );
        }

        let bg_section = div()
            .w_full()
            .pt(px(8.0))
            .border_t_1()
            .border_color(pal.line_soft)
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(bg_header)
            .child(bg_grid);

        let mut card2 = div()
            .w_full()
            .rounded(px(14.0))
            .bg(pal.surface)
            .border_1()
            .border_color(pal.border)
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .w_full()
                    .px(px(12.0))
                    .py(px(10.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text)
                            .child(t(lang, "Camera & Bộ lọc", "Camera & Filters")),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .border_t_1()
                    .border_color(pal.line_soft)
                    .child(self.render_video_device_selector(lang, pal, is_wide, cx)),
            )
            .child(div().w_full().px(px(12.0)).pt(px(10.0)).pb(px(12.0)).child(frame))
            .child(
                div()
                    .w_full()
                    .px(px(12.0))
                    .pb(px(12.0))
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(chips)
                    .child(bg_section),
            );
        if let Some(err) = self.audio_call.cam_error.clone() {
            card2 = card2.child(
                div()
                    .w_full()
                    .px(px(12.0))
                    .pb(px(12.0))
                    .text_size(px(11.5))
                    .text_color(pal.danger)
                    .whitespace_normal()
                    .child(err),
            );
        }

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(card1)
            .child(card2)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webcam_filter_labels_cover_all_variants_in_vi_and_en() {
        assert_eq!(crate::api::WebcamFilter::ALL.len(), 6);
        for filter in crate::api::WebcamFilter::ALL {
            let vi = webcam_filter_label(*filter, Lang::Vi);
            let en = webcam_filter_label(*filter, Lang::En);
            assert!(!vi.is_empty(), "missing VI label for {filter:?}");
            assert!(!en.is_empty(), "missing EN label for {filter:?}");
        }
        assert_eq!(
            webcam_filter_label(crate::api::WebcamFilter::None, Lang::Vi),
            "Tự nhiên"
        );
        assert_eq!(
            webcam_filter_label(crate::api::WebcamFilter::None, Lang::En),
            "Natural"
        );
        assert_eq!(
            webcam_filter_label(crate::api::WebcamFilter::Bright, Lang::Vi),
            "Sáng dịu"
        );
        assert_eq!(
            webcam_filter_label(crate::api::WebcamFilter::Bright, Lang::En),
            "Soft Bright"
        );
        assert_eq!(
            webcam_filter_label(crate::api::WebcamFilter::Warm, Lang::En),
            "Warm"
        );
        assert_eq!(
            webcam_filter_label(crate::api::WebcamFilter::Cool, Lang::En),
            "Crisp"
        );
        assert_eq!(
            webcam_filter_label(crate::api::WebcamFilter::SoftSkin, Lang::Vi),
            "Mịn nhẹ"
        );
        assert_eq!(
            webcam_filter_label(crate::api::WebcamFilter::Mono, Lang::En),
            "Mono"
        );
    }

    #[test]
    fn webcam_background_labels_cover_all_variants_in_vi_and_en() {
        assert_eq!(crate::api::WebcamBackground::ALL.len(), 8);
        for bg in crate::api::WebcamBackground::ALL {
            assert!(!webcam_background_label(*bg, Lang::Vi).is_empty());
            assert!(!webcam_background_label(*bg, Lang::En).is_empty());
        }
        assert_eq!(
            webcam_background_label(crate::api::WebcamBackground::BlurSoft, Lang::Vi),
            "Mờ nhẹ"
        );
        assert_eq!(
            webcam_background_label(crate::api::WebcamBackground::BlurStrong, Lang::En),
            "Strong Blur"
        );
        assert_eq!(
            webcam_background_label(crate::api::WebcamBackground::Office, Lang::Vi),
            "Văn phòng"
        );
        assert_eq!(
            webcam_background_label(crate::api::WebcamBackground::Cafe, Lang::Vi),
            "Quán cà phê"
        );
        assert_eq!(
            webcam_background_label(crate::api::WebcamBackground::Gradient, Lang::Vi),
            "Trừu tượng"
        );
    }

    #[test]
    fn countdown_label_clamps_between_zero_and_duration() {
        assert_eq!(countdown_secs_left(0, 4_000), 4);
        assert_eq!(countdown_secs_left(1, 4_000), 4);
        assert_eq!(countdown_secs_left(1_000, 4_000), 3);
        assert_eq!(countdown_secs_left(3_999, 4_000), 1);
        assert_eq!(countdown_secs_left(4_000, 4_000), 0);
        assert_eq!(countdown_secs_left(99_999, 4_000), 0);
        assert_eq!(countdown_secs_left(0, 0), 0);
        assert_eq!(countdown_secs_left(500, 0), 0);
        for elapsed in [0u64, 999, 2_500, 4_000, 60_000] {
            let v = countdown_secs_left(elapsed, 4_000);
            assert!(v <= 4, "countdown {v} vượt thời lượng 4s tại elapsed={elapsed}");
        }
    }

    #[test]
    fn normalize_selected_device_falls_back_cleanly() {
        let ids: Vec<String> = vec![
            "mic-a".to_string(),
            "mic-b".to_string(),
            "mic-c".to_string(),
        ];
        // Còn tồn tại → giữ nguyên.
        assert_eq!(normalize_selected_device("mic-b", &ids, "mic-a"), "mic-b");
        // Đã rút thiết bị → rơi về mặc định nếu mặc định có trong danh sách.
        assert_eq!(normalize_selected_device("mic-gone", &ids, "mic-b"), "mic-b");
        // Cả chọn lẫn mặc định đều lạ → thiết bị đầu tiên.
        assert_eq!(normalize_selected_device("mic-gone", &ids, "nope"), "mic-a");
        // Rỗng → mặc định, rồi đầu tiên.
        assert_eq!(normalize_selected_device("", &ids, "mic-c"), "mic-c");
        assert_eq!(normalize_selected_device("", &ids, "nope"), "mic-a");
        // Danh sách rỗng → giữ nguyên giá trị cũ (kể cả sentinel mặc định hệ thống).
        let empty: Vec<String> = Vec::new();
        assert_eq!(normalize_selected_device("default", &empty, "default"), "default");
        assert_eq!(normalize_selected_device("mic-a", &empty, "mic-b"), "mic-a");
    }

    #[test]
    fn fit_preview_rect_preserves_aspect_without_clipping() {
        // 4:3 trong khung 540x320 → fit theo chiều cao: 427x320.
        let (w, h) = fit_preview_rect(540.0, 320.0, 640, 480);
        assert_eq!(h, 320.0);
        assert!((w - 427.0).abs() <= 1.0);
        // 16:9 trong khung hẹp 380x250 → fit theo chiều rộng: 380x214.
        let (w16, h16) = fit_preview_rect(380.0, 250.0, 1280, 720);
        assert_eq!(w16, 380.0);
        assert!((h16 - 214.0).abs() <= 1.0);
        // 0x0 → fallback 4:3 an toàn.
        let (w0, h0) = fit_preview_rect(540.0, 320.0, 0, 0);
        assert!(w0 <= 540.0 && h0 <= 320.0);
    }
}
