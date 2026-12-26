//! Lightbox toàn màn hình thuần GPUI để xem ảnh và phát video trực tiếp.
//!
//! Tính năng:
//! - Sân khấu tràn màn hình (ảnh fit toàn cửa sổ trừ rail phải); thanh trên/dưới là overlay.
//! - Thanh công cụ trên (gọn): bộ đếm `index+1 / total`, Thu nhỏ / Đặt lại 100% / Phóng to
//!   (`0.5x..3.0x`), Xoay 90°, Đóng (`×`). Các thao tác còn lại (sao chép, lưu Cloud, tải xuống,
//!   mở ngoài, chuyển tiếp, trả lời) nằm ở menu chuột phải trên ảnh và dock cảm xúc dưới sân khấu.
//! - Sân khấu chính:
//!   - Ảnh tải bất đồng bộ qua `media_cache::request_image` với xoay 0/90/180/270° và thu phóng,
//!     hỗ trợ kéo pan khi đang phóng to, cuộn chuột để zoom, bấm nền đen để đóng.
//!   - Video hiển thị poster + nút "Mở video bằng trình phát hệ thống" (`open_or_download_file`)
//!     và nút mở trình duyệt (`open_external`).
//! - Mũi tên Trước / Sau ở hai bên + dải filmstrip thumbnail cửa sổ trượt bên dưới.
//! - Phím tắt đầy đủ: `Escape`, `Left`, `Right`, `+`/`=`, `-`/`_`, `0`, `r`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui::prelude::*;
use gpui::AnimationExt as _;
use crate::ui::zoom::{logical, px};
use gpui::{
    AnyElement, App, AsyncApp, Context, Entity, FocusHandle, Focusable, FontWeight, ImageSource,
    KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit,
    RenderImage, ScrollDelta, ScrollEvent, SharedString, Subscription, Window, div, img,
    relative,
};
use gpui_component::tooltip::Tooltip;

use crate::ui::common::{
    day_of, fmt_time, render_async_img, render_avatar, render_inline_preview_text,
};

use crate::api;
use crate::app::{
    AppEvent, AppStore, SideCtxMenu, SideCtxTarget, SideMediaKind, chat_actions, media_cache,
    ocr_actions, spawn_bg,
};
use crate::system::ocr::{self, OcrCapability};
use crate::ui::ocr_popup::{
    OcrPopupController, compute_ocr_popup_anchor, ocr_popup_width, render_ocr_bbox_overlays,
    render_ocr_popup,
};
use crate::app::video_player::{VideoPlayer, VideoTickState, fmt_video_time, probe_video};
use crate::i18n::t;
use crate::ui::icons::{IconKind, icon};
use crate::ui::media as m;
use crate::ui::reaction as rx_ui;
use crate::ui::theme::{hex, hexa, palette};

const ZOOM_MIN: f64 = 0.5;
const ZOOM_MAX: f64 = 3.0;
const WHEEL_FACTOR: f64 = 1.15;
const BUTTON_FACTOR: f64 = 1.25;
const FILMSTRIP_WINDOW: usize = 15;

/// Tính lát cắt cửa sổ trượt `[start..end)` tối đa `window` mục căn giữa quanh `index`.
pub(crate) fn filmstrip_window(total: usize, index: usize, window: usize) -> (usize, usize) {
    if total == 0 || window == 0 {
        return (0, 0);
    }
    if total <= window {
        return (0, total);
    }
    let idx = index.min(total - 1);
    let half = window / 2;
    let mut start = idx.saturating_sub(half);
    let mut end = start + window;
    if end > total {
        end = total;
        start = total - window;
    }
    (start, end)
}

fn clamp_lb_zoom(next: f64) -> f64 {
    let rounded = (next * 100.0).round() / 100.0;
    rounded.clamp(ZOOM_MIN, ZOOM_MAX)
}

fn request_lb_image(
    store: &Entity<AppStore>,
    src: &str,
    width_hint: u32,
    rot: u32,
    cx: &mut App,
) -> Option<Arc<RenderImage>> {
    let clean = src.trim();
    if clean.is_empty() {
        return None;
    }
    if let Some(hit) = media_cache::get_cached(clean, width_hint, rot) {
        return Some(hit);
    }
    if media_cache::is_in_fail_backoff(clean, width_hint, rot, false) {
        return None;
    }
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    if let Some(hit) = media_cache::request_image(clean.to_string(), width_hint, rot, move |key| {
        let _ = tx.send(key);
    }) {
        return Some(hit);
    }
    let weak = store.downgrade();
    cx.spawn(async move |cx: &mut AsyncApp| {
        if let Ok(key) = rx.await {
            let _ = weak.update(cx, |s, cx| {
                s.media_cache_rev = s.media_cache_rev.wrapping_add(1);
                cx.emit(AppEvent::MediaCacheUpdated(key));
                cx.notify();
            });
        }
    })
    .detach();
    None
}

/// View GPUI độc lập hiển thị Lightbox toàn cửa sổ.
pub struct LightboxView {
    store: Entity<AppStore>,
    focus_handle: FocusHandle,
    zoom: f64,
    pan_x: f64,
    pan_y: f64,
    pan_drag: Option<(f64, f64, f64, f64)>,
    down_on_media: bool,
    /// Đã kéo pan quá ngưỡng trong lượt nhấn hiện tại (click sau drag không toggle play/zoom).
    drag_moved: bool,
    backdrop_down_pos: Option<(f64, f64)>,
    last_slide_key: String,
    was_open: bool,
    video_player: VideoPlayer,
    video_url: String,
    video_tick_running: bool,
    video_fullscreen: bool,
    close_reclaim_seq: u64,
    cached_matched_msg_idx: Option<(String, Option<usize>)>,
    /// Ô nhập trả lời nhanh ngay trong lightbox (dùng chung luồng quote/gửi với khung chat).
    /// Composer thật dùng chung với khung chat chính (quote bar + ô nhập + nút gửi giống 100%).
    composer: Option<Entity<crate::ui::composer::ComposerView>>,
    /// Picker Sticker/Emoji/GIF dùng chung, vẽ trong cửa sổ lightbox phía trên composer trả lời.
    picker: Option<Entity<crate::ui::picker::PickerView>>,
    reply_open: bool,
    /// Chuột đang hover trên chrome (thanh trên/dock/thanh chuyển ảnh) — giữ chrome rõ dù đang zoom.
    chrome_hover: bool,
    /// Tin đích đang trích dẫn trong thanh trả lời (mặc định: tin ảnh hiện tại).
    reply_target: Option<api::Message>,
    /// Khóa tin đích đã tiêu thụ từ `store.reply_to` (tránh mở lại thanh sau khi gửi/đóng).
    reply_seen_key: String,
    /// Chuỗi debounce lưu hình học cửa sổ lightbox (mẫu như cửa sổ chính ở `ui/mod.rs`).
    geom_seq: u64,
    pending_geom: Option<(f32, f32, f32, f32, bool)>,
    /// Các tin đã quote/trả lời ảnh hiện tại (tải từ DB khi chuyển slide).
    related: Vec<api::Message>,
    related_for: String,
    related_loading: bool,
    /// Rail phản hồi liên quan đang bung (hover vào chip cạnh nút Bình luận).
    rail_expanded: bool,
    /// Click vào chip/panel để ghim mở, không tự tắt khi rời chuột.
    rail_pinned: bool,
    /// Chuột đang trên chip / trên panel (panel chỉ đóng khi rời cả hai, trễ 140ms).
    rail_hover_chip: bool,
    rail_hover_panel: bool,
    /// Chuỗi chống nháy khi di chuột từ chip sang panel (đóng trễ 140ms).
    rail_close_seq: u64,
    /// Chữ ký dữ liệu hội thoại để tự nạp lại phản hồi liên quan realtime.
    related_sig: String,
    related_refresh_seq: u64,
    /// Popup OCR dùng chung (Slice S9) + trạng thái auto-detect/corner pill.
    ocr_popup: OcrPopupController,
    ocr_detect_key: String,
    ocr_detect_seq: u64,
    ocr_session_gen: u64,
    ocr_has_text: bool,
    ocr_pill_gen: u64,
    ocr_run_seq: u64,
    ocr_pending_run: bool,
    ocr_last_model_rev: u64,
    ocr_current_arc: Option<Arc<RenderImage>>,
    /// Bitmask vùng mép đang hover khi zoom/kéo: 1=trên, 2=trái, 4=phải, 8=dưới.
    mouse_edges: u8,
    /// Chiều cao vùng chrome đáy (để tính vùng hover mép dưới).
    edge_bottom_h: f32,
    _subs: Vec<Subscription>,
}

impl Focusable for LightboxView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl LightboxView {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>, separate_window: bool) -> Self {
        let focus_handle = cx.focus_handle();
        let sub = cx.observe(&store, |this, store, cx| {
            let open = store.read(cx).lightbox.is_some();
            if !open {
                let was = this.was_open;
                let had_reply = this.reply_open || this.reply_target.is_some();
                this.was_open = false;
                this.zoom = 1.0;
                this.pan_x = 0.0;
                this.pan_y = 0.0;
                this.pan_drag = None;
                this.down_on_media = false;
                this.drag_moved = false;
                this.backdrop_down_pos = None;
                this.last_slide_key.clear();
                this.cached_matched_msg_idx = None;
                this.reply_open = false;
                this.reply_target = None;
                this.reply_seen_key.clear();
                if had_reply {
                    chat_actions::clear_reply_and_draft(this.store.clone(), cx);
                }
                // Chỉ dọn picker khi chính view này vừa đóng lightbox VÀ picker thuộc về
                // lightbox. Entity overlay trong cửa sổ chính (was luôn false) không được
                // đóng picker của khung chat chính mỗi khi store thay đổi.
                if was && store.read(cx).picker_in_lightbox {
                    store.update(cx, |s, cx| {
                        s.sticker_open = false;
                        s.sticker_keep_open = false;
                        s.picker_in_lightbox = false;
                        cx.notify();
                    });
                }
                this.related.clear();
                this.related_for.clear();
                this.related_loading = false;
                this.rail_expanded = false;
                this.rail_pinned = false;
                this.rail_hover_chip = false;
                this.rail_hover_panel = false;
                this.rail_close_seq = 0;
                this.related_sig.clear();
                this.ocr_popup.close();
                this.ocr_has_text = false;
                this.ocr_detect_key.clear();
                this.ocr_detect_seq = this.ocr_detect_seq.wrapping_add(1);
                this.ocr_run_seq = this.ocr_run_seq.wrapping_add(1);
                this.ocr_session_gen = this.ocr_session_gen.wrapping_add(1);
                this.ocr_pending_run = false;
                this.ocr_current_arc = None;
                this.mouse_edges = 0;
                this.video_fullscreen = false;
                this.stop_video();
                if was {
                    media_cache::release_after_lightbox();
                    let _ = media_cache::flush_dropped_images(cx);
                    this.schedule_post_close_reclaim(cx);
                }
            } else {
                // Realtime: mỗi khi hội thoại của ảnh có tin mới / đổi preview thì nạp lại
                // danh sách phản hồi liên quan (debounce 220ms) để chip đếm số và panel
                // cập nhật ngay cả khi đang hover/mở.
                let info = {
                    let s = store.read(cx);
                    if let Some(it) = s.lightbox.as_ref().and_then(|lb| lb.current()) {
                        let tid = it.thread_id.clone();
                        let mid = it.msg_id.clone();
                        let cid = it.cli_id.clone();
                        let mut sig = String::new();
                        if let Some(th) = s.threads.iter().find(|t| t.id == tid) {
                            sig.push_str(&format!("t:{}:{}:{};", th.last_ts, th.last, th.unread));
                        }
                        if s.active.as_deref() == Some(tid.as_str()) {
                            if let Some(last) = s.messages.last() {
                                sig.push_str(&format!(
                                    "m:{}:{}:{}:{};",
                                    s.messages.len(),
                                    last.id,
                                    last.cli_id,
                                    last.ts
                                ));
                            }
                        }
                        Some((tid, mid, cid, sig))
                    } else {
                        None
                    }
                };
                if let Some((tid, mid, cid, sig)) = info {
                    if !tid.is_empty()
                        && (!mid.is_empty() || !cid.is_empty())
                        && this.related_sig != sig
                    {
                        this.related_sig = sig;
                        this.related_refresh_seq = this.related_refresh_seq.wrapping_add(1);
                        let seq = this.related_refresh_seq;
                        let slide_key_now = this.last_slide_key.clone();
                        cx.spawn(async move |weak, cx| {
                            cx.background_executor()
                                .timer(Duration::from_millis(220))
                                .await;
                            let still_same = weak
                                .update(cx, |this, _cx| {
                                    this.related_refresh_seq == seq
                                        && this.last_slide_key == slide_key_now
                                })
                                .unwrap_or(false);
                            if !still_same {
                                return;
                            }
                            let rows = spawn_bg(async move {
                                api::related_replies(&tid, &mid, &cid)
                            })
                            .await
                            .unwrap_or_default();
                            let _ = weak.update(cx, |this, cx| {
                                if this.related_refresh_seq == seq
                                    && this.last_slide_key == slide_key_now
                                {
                                    this.related = rows;
                                    cx.notify();
                                }
                            });
                        })
                        .detach();
                    }
                }
            }
            cx.notify();
        });
        // Menu chuột phải ảnh (Slice S9) yêu cầu quét chữ: đặt cờ chờ, render()
        // sẽ chạy OCR thật trên bản HD hiện tại của slide đang xem.
        let ocr_sub = cx.subscribe(&store, |this, _, event, cx| {
            if matches!(event, AppEvent::LightboxRunOcr) {
                this.ocr_pending_run = true;
                cx.notify();
            }
        });
        // Lưu hình học cửa sổ liên tục (debounce 400ms) như cửa sổ chính: chỉ lần đóng
        // cuối là chưa đủ vì `window_bounds()` lúc đóng trên Wayland có thể chưa kịp
        // phản ánh lần resize/move cuối — và tuyệt đối bỏ qua khung < mức tối thiểu
        // để không ghi đè kích thước tốt bằng khung 1×1 lúc cửa sổ chưa configure xong.
        // Chỉ entity thuộc cửa sổ lightbox riêng mới được lưu hình học: entity overlay
        // trong cửa sổ chính (separate_window=false) đăng ký observer sẽ ghi hình học
        // cửa sổ chính vào setting lightbox mỗi khi cửa sổ chính thay đổi kích thước.
        let bounds_sub = if separate_window {
            cx.observe_window_bounds(window, |this, window, cx| {
            if !this.store.read(cx).lightbox_in_window {
                return;
            }
            let b = window.window_bounds().get_bounds();
            let (w, h) = (f32::from(b.size.width), f32::from(b.size.height));
            if w < 640.0 || h < 420.0 {
                return;
            }
            let geom = (
                f32::from(b.origin.x),
                f32::from(b.origin.y),
                w,
                h,
                window.is_maximized(),
            );
            this.pending_geom = Some(geom);
            this.geom_seq = this.geom_seq.wrapping_add(1);
            let seq = this.geom_seq;
            cx.spawn(async move |weak, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(400))
                    .await;
                let to_save = weak
                    .update(cx, |this, _cx| {
                        if this.geom_seq == seq {
                            this.pending_geom.take()
                        } else {
                            None
                        }
                    })
                    .ok()
                    .flatten();
                if let Some((x, y, w, h, mx)) = to_save {
                    let _ = crate::app::spawn_bg(async move {
                        crate::api::save_lightbox_window_bounds(x, y, w, h, mx);
                    })
                    .await;
                }
            })
            .detach();
            })
        } else {
            cx.observe(&store, |_, _, _| {})
        };
        Self {
            store,
            focus_handle,
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            pan_drag: None,
            down_on_media: false,
            drag_moved: false,
            backdrop_down_pos: None,
            last_slide_key: String::new(),
            was_open: false,
            video_player: VideoPlayer::new(),
            video_url: String::new(),
            video_tick_running: false,
            video_fullscreen: false,
            close_reclaim_seq: 0,
            cached_matched_msg_idx: None,
            composer: None,
            picker: None,
            reply_open: false,
            chrome_hover: false,
            reply_target: None,
            reply_seen_key: String::new(),
            geom_seq: 0,
            pending_geom: None,
            related: Vec::new(),
            related_for: String::new(),
            related_loading: false,
            rail_expanded: false,
            rail_pinned: false,
            rail_hover_chip: false,
            rail_hover_panel: false,
            rail_close_seq: 0,
            related_sig: String::new(),
            related_refresh_seq: 0,
            ocr_popup: OcrPopupController::new(),
            ocr_detect_key: String::new(),
            ocr_detect_seq: 0,
            ocr_session_gen: 0,
            ocr_has_text: false,
            ocr_pill_gen: 0,
            ocr_run_seq: 0,
            ocr_pending_run: false,
            ocr_last_model_rev: 0,
            ocr_current_arc: None,
            mouse_edges: 0,
            edge_bottom_h: 0.0,
            _subs: vec![sub, bounds_sub, ocr_sub],
        }
    }

    /// Xả RAM/VRAM 2 nhịp trễ sau khi đóng Lightbox:
    /// - Nhịp 1 (~140ms): sau khi GPUI vẽ xong khung không còn Lightbox (`finish_frame` đã xoá texture
    ///   khỏi `WgpuAtlas`), luồng `wgpu-atlas-reclaim` đã poll GPU và `ffmpeg` đã thoát + thả `scratch`.
    /// - Nhịp 2 (+400ms): quét nốt phần driver/allocator hoàn trả muộn để đưa RSS về mức nền.
    fn schedule_post_close_reclaim(&mut self, cx: &mut Context<Self>) {
        self.close_reclaim_seq = self.close_reclaim_seq.wrapping_add(1);
        let my_seq = self.close_reclaim_seq;
        cx.spawn(async move |this, cx| {
            for delay_ms in [140u64, 400u64] {
                cx.background_executor()
                    .timer(Duration::from_millis(delay_ms))
                    .await;
                let keep_going = this
                    .update(cx, |view, cx| {
                        if view.close_reclaim_seq != my_seq
                            || view.was_open
                            || view.store.read(cx).lightbox.is_some()
                        {
                            return false;
                        }
                        let _ = media_cache::flush_dropped_images(cx);
                        media_cache::purge_allocator_memory();
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    fn stop_video(&mut self) {
        self.video_player.stop();
        self.video_url.clear();
        self.video_fullscreen = false;
    }

    fn start_video_for_url(&mut self, url: String, cx: &mut Context<Self>) {
        self.video_player.stop();
        self.video_url = url.clone();
        if url.trim().is_empty() {
            return;
        }
        self.video_player.set_loading(true);
        self.ensure_video_tick(cx);

        let hint = m::file_name_hint("video", "", &url);
        let url_check = url.clone();
        cx.spawn(async move |this, cx| {
            let local_res = if PathBuf::from(&url).is_file() {
                Ok(PathBuf::from(&url))
            } else {
                spawn_bg(async move { api::save_media(&url, &hint).await })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()))
                    .map(PathBuf::from)
            };
            // Dò thông số video (`ffprobe`) trên luồng nền thay vì chặn luồng UI GPUI.
            let probed_res = match local_res {
                Ok(path) => {
                    let path_probe = path.clone();
                    let probe = spawn_bg(async move {
                        tokio::task::spawn_blocking(move || probe_video(&path_probe))
                            .await
                            .unwrap_or_default()
                    })
                    .await
                    .unwrap_or_default();
                    Ok((path, probe))
                }
                Err(err) => Err(err),
            };
            let _ = this.update(cx, |view, cx| {
                if view.video_url != url_check {
                    return;
                }
                match probed_res {
                    Ok((path, probe)) => {
                        view.video_player.open_file_probed(path, probe, 0.0);
                        view.ensure_video_tick(cx);
                    }
                    Err(err) => {
                        view.video_player.set_error(err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn ensure_video_tick(&mut self, cx: &mut Context<Self>) {
        if self.video_tick_running {
            return;
        }
        self.video_tick_running = true;
        cx.spawn(async move |this, cx| {
            let mut last_state = VideoTickState::default();
            let mut sleep_ms = 30u64;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(sleep_ms))
                    .await;
                let next_step = this
                    .update(cx, |view, cx| {
                        if view.video_url.is_empty() {
                            view.video_tick_running = false;
                            return None;
                        }
                        let st = view.video_player.tick_state();
                        if st != last_state {
                            last_state = st;
                            cx.notify();
                        }
                        // Khi tạm dừng hoặc đã kết thúc, hạ tần suất kiểm tra xuống ~6Hz (~0% CPU).
                        let next_ms = if st.playing || st.loading { 30 } else { 150 };
                        Some(next_ms)
                    })
                    .ok()
                    .flatten();
                match next_step {
                    Some(ms) => sleep_ms = ms,
                    None => break,
                }
            }
        })
        .detach();
    }

    /// Tạo ComposerView dùng chung với khung chat chính ngay trong lightbox (một lần duy nhất).
    fn ensure_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.composer.is_some() {
            return;
        }
        let store = self.store.clone();
        let comp = cx.new(|cx| crate::ui::composer::ComposerView::new(store, window, cx, true));
        self.composer = Some(comp);
    }

    fn focus_composer(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(comp) = self.composer.clone() {
            comp.update(cx, |c, cx| c.focus_draft(window, cx));
        }
    }

    /// Tạo PickerView dùng chung ngay trong cửa sổ lightbox (một lần duy nhất).
    fn ensure_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.picker.is_some() {
            return;
        }
        let store = self.store.clone();
        let picker = cx.new(|cx| crate::ui::picker::PickerView::new(store, window, cx));
        self.picker = Some(picker);
    }

    /// Nạp các tin đã quote/trả lời tin ảnh hiện tại từ DB (một lần cho mỗi slide).
    fn fetch_related(&mut self, tid: String, msg_id: String, cli_id: String, cx: &mut Context<Self>) {
        let key = self.last_slide_key.clone();
        if self.related_for == key || self.related_loading {
            return;
        }
        self.related_for = key.clone();
        self.related_loading = true;
        self.related.clear();
        // Dùng chung sequence với refresh realtime: kết quả cũ hơn không được
        // ghi đè danh sách mới hơn khi hai lần nạp về lệch thứ tự.
        self.related_refresh_seq = self.related_refresh_seq.wrapping_add(1);
        let seq = self.related_refresh_seq;
        cx.spawn(async move |this, cx| {
            let rows = spawn_bg(async move { api::related_replies(&tid, &msg_id, &cli_id) })
                .await
                .unwrap_or_default();
            this.update(cx, |this, cx| {
                if this.related_refresh_seq == seq && this.last_slide_key == key {
                    this.related = rows;
                    this.related_loading = false;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        // Chỉ xoá nháp khi chính lightbox đang mở khung trả lời; reply đặt ở khung
        // chính (chưa mở trong lightbox) không bị đụng vào khi đóng ảnh.
        let had_reply = self.reply_open || self.reply_target.is_some();
        self.stop_video();
        self.zoom = 1.0;
        self.pan_x = 0.0;
        self.pan_y = 0.0;
        self.pan_drag = None;
        self.was_open = false;
        self.last_slide_key.clear();
        self.cached_matched_msg_idx = None;
        self.reply_open = false;
        self.reply_target = None;
        self.reply_seen_key.clear();
        self.rail_expanded = false;
        self.rail_pinned = false;
        self.rail_hover_chip = false;
        self.rail_hover_panel = false;
        self.rail_close_seq = 0;
        self.related_sig.clear();
        self.mouse_edges = 0;
        if had_reply {
            chat_actions::clear_reply_and_draft(self.store.clone(), cx);
        }
        self.store.update(cx, |s, cx| {
            s.close_popovers();
            s.lightbox = None;
            cx.notify();
        });
        media_cache::release_after_lightbox();
        let _ = media_cache::flush_dropped_images(cx);
        self.schedule_post_close_reclaim(cx);
    }

    /// Đóng khung chat trả lời đang hiển thị (xoá reply + nháp), giữ nguyên panel phản hồi.
    fn close_reply_composer_quick(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.reply_open {
            return false;
        }
        chat_actions::clear_reply_and_draft(self.store.clone(), cx);
        self.reply_open = false;
        self.reply_target = None;
        self.reply_seen_key.clear();
        true
    }

    /// Bấm ra ngoài để bỏ nhanh từng lớp overlay (picker → huỷ reply → tắt panel ghim).
    /// Lightbox vẫn mở — chỉ nút X cửa sổ hoặc Esc mới đóng hẳn.
    fn dismiss_overlays_quick(&mut self, cx: &mut Context<Self>) -> bool {
        if self.store.read(cx).sticker_open {
            self.store.update(cx, |s, cx| {
                s.sticker_open = false;
                s.sticker_keep_open = false;
                s.picker_in_lightbox = false;
                cx.notify();
            });
            return true;
        }
        if self.store.read(cx).react_for.is_some() {
            self.store.update(cx, |s, cx| {
                s.close_popovers();
                cx.notify();
            });
            return true;
        }
        if self.reply_open {
            chat_actions::clear_reply_and_draft(self.store.clone(), cx);
            self.reply_open = false;
            self.reply_target = None;
            self.reply_seen_key.clear();
            return true;
        }
        if self.rail_expanded || self.rail_pinned {
            self.rail_pinned = false;
            self.rail_expanded = false;
            self.rail_hover_chip = false;
            self.rail_hover_panel = false;
            self.rail_close_seq = self.rail_close_seq.wrapping_add(1);
            return true;
        }
        false
    }

    /// Chuyển media: tắt ghim panel phản hồi và đóng khung chat trả lời đang hiển thị.
    fn reset_overlays_for_slide_change(&mut self, cx: &mut Context<Self>) {
        let had_reply = self.reply_open || self.reply_target.is_some();
        self.reply_open = false;
        self.reply_target = None;
        self.reply_seen_key.clear();
        self.rail_pinned = false;
        self.rail_expanded = false;
        self.rail_hover_chip = false;
        self.rail_hover_panel = false;
        self.rail_close_seq = self.rail_close_seq.wrapping_add(1);
        if had_reply {
            chat_actions::clear_reply_and_draft(self.store.clone(), cx);
        }
        if self.store.read(cx).sticker_open {
            self.store.update(cx, |s, cx| {
                s.sticker_open = false;
                s.sticker_keep_open = false;
                s.picker_in_lightbox = false;
                cx.notify();
            });
        }
    }

    fn step(&mut self, delta: i64, cx: &mut Context<Self>) {
        let changed = self.store.update(cx, |s, cx| {
            let Some(lb) = s.lightbox.as_mut() else {
                return false;
            };
            if lb.items.is_empty() {
                return false;
            }
            let next = lb.clamp_index((lb.index as i64 + delta).max(0) as usize);
            if next != lb.index {
                lb.index = next;
                s.close_popovers();
                cx.notify();
                true
            } else {
                false
            }
        });
        if changed {
            self.reset_overlays_for_slide_change(cx);
            cx.notify();
        }
    }

    fn jump_to_index(&mut self, target: usize, cx: &mut Context<Self>) {
        let changed = self.store.update(cx, |s, cx| {
            let Some(lb) = s.lightbox.as_mut() else {
                return false;
            };
            if target < lb.items.len() && target != lb.index {
                lb.index = target;
                s.close_popovers();
                cx.notify();
                true
            } else {
                false
            }
        });
        if changed {
            self.reset_overlays_for_slide_change(cx);
            cx.notify();
        }
    }

    fn zoom_by(&mut self, factor: f64, cx: &mut Context<Self>) {
        let next = clamp_lb_zoom(self.zoom * factor);
        self.zoom = next;
        if m::pan_reset_at_neutral(next) {
            self.pan_x = 0.0;
            self.pan_y = 0.0;
        }
        cx.notify();
    }

    fn reset_zoom(&mut self, cx: &mut Context<Self>) {
        self.zoom = 1.0;
        self.pan_x = 0.0;
        self.pan_y = 0.0;
        self.pan_drag = None;
        cx.notify();
    }

    fn rotate_current(&mut self, cx: &mut Context<Self>) {
        let (url, cur_rot) = {
            let s = self.store.read(cx);
            let Some(item) = s.lightbox.as_ref().and_then(|lb| lb.current()) else {
                return;
            };
            if item.video || item.url.is_empty() {
                return;
            }
            let rot = m::rot_get(&s.media_rot, &item.url);
            (item.url.clone(), rot)
        };
        let next_rot = m::add_deg(cur_rot, 1);
        chat_actions::media_rot_store(self.store.clone(), &url, next_rot, cx);
    }

    fn prefetch_neighbors(&self, cx: &mut App) {
        let mut jobs: Vec<(String, u32, u32)> = Vec::with_capacity(4);
        {
            let s = self.store.read(cx);
            let Some(state) = s.lightbox.as_ref() else {
                return;
            };
            let len = state.items.len();
            let cur_i = state.index;

            // Nạp trước tối đa 1 ảnh kế tiếp ở độ phân giải gốc (`width = 0`) trùng đúng khoá `#orig`
            // với stage chính để lật trang hiển thị sắc nét tức thì.
            if let Some(next_it) = state.items.get(cur_i.saturating_add(1)) {
                if !next_it.video && !next_it.url.is_empty() {
                    let rot = m::rot_get(&s.media_rot, &next_it.url);
                    jobs.push((next_it.url.clone(), 0, rot));
                } else if next_it.video && !next_it.thumb.is_empty() {
                    jobs.push((next_it.thumb.clone(), 640, 0));
                }
            }
            let (ws, we) = filmstrip_window(len, cur_i, FILMSTRIP_WINDOW);
            for extra_i in [we, we.saturating_add(1), ws.saturating_sub(1)] {
                if extra_i < len && (extra_i < ws || extra_i >= we) {
                    let it = &state.items[extra_i];
                    let tsrc = if !it.thumb.is_empty() {
                        &it.thumb
                    } else if !it.video {
                        &it.url
                    } else {
                        ""
                    };
                    if !tsrc.is_empty() {
                        let rot = if it.video {
                            0
                        } else {
                            m::rot_get(&s.media_rot, &it.url)
                        };
                        jobs.push((tsrc.to_string(), 160, rot));
                    }
                }
            }
        }
        for (src, w, rot) in jobs {
            let _ = request_lb_image(&self.store, &src, w, rot, cx);
        }
    }

    fn close_ocr_popup(&mut self) {
        self.ocr_popup.close();
        // Huỷ hiệu lực kết quả đang chạy nền để không tự mở lại popup đã đóng.
        self.ocr_run_seq = self.ocr_run_seq.wrapping_add(1);
    }

    /// Auto-detect chữ (debounce 180ms, chỉ khi capability Ready) + tiêu thụ
    /// yêu cầu chạy OCR (corner pill / menu chuột phải / tải mô hình xong).
    /// Chỉ gọi khi ảnh HD đã nạp xong (`!loading_hd`, không phải video).
    fn maybe_ocr_detect_and_pending(
        &mut self,
        arc_img: Arc<RenderImage>,
        slide_key: &str,
        rot: u32,
        url: &str,
        cx: &mut Context<Self>,
    ) {
        let (rev, ocr_enabled, auto_detect) = {
            let s = self.store.read(cx);
            (
                s.ocr_model_rev,
                s.shell_settings.ocr_enabled,
                s.shell_settings.ocr_auto_detect_lightbox,
            )
        };
        // Tự chạy OCR ngay khi tải mô hình xong trong lúc popup đang chờ:
        // kiểm tra đúng gói đang chờ (mặc định ViLatin) đã cài xong.
        if rev != self.ocr_last_model_rev {
            let was_waiting = self.ocr_popup.waiting_model_download;
            let pending_pack = self
                .ocr_popup
                .pending_download_pack
                .unwrap_or(ocr::OcrLangPack::ViLatin);
            self.ocr_last_model_rev = rev;
            if was_waiting && ocr::is_pack_installed(pending_pack) {
                self.ocr_pending_run = true;
            }
        }
        self.ocr_current_arc = Some(arc_img.clone());
        let cache_key =
            ocr_actions::cache_key_for_lang(url, rot, self.ocr_popup.lang_choice);

        // --- Auto-detect: chỉ một lần cho mỗi slide, debounce 180ms ---
        if ocr_enabled && auto_detect && self.ocr_detect_key != slide_key
            && matches!(ocr::capability(), OcrCapability::Ready { .. }) {
                self.ocr_detect_key = slide_key.to_string();
                self.ocr_detect_seq = self.ocr_detect_seq.wrapping_add(1);
                let seq = self.ocr_detect_seq;
                let session = self.ocr_session_gen;
                if let Some(cached) = ocr_actions::cached_result(&cache_key) {
                    self.ocr_has_text = !cached.lines.is_empty();
                    if self.ocr_has_text {
                        self.ocr_pill_gen = self.ocr_pill_gen.wrapping_add(1);
                    }
                } else {
                    let slide_owned = slide_key.to_string();
                    let arc_det = arc_img.clone();
                    cx.spawn(async move |weak, cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(180))
                            .await;
                        let still = weak
                            .update(cx, |this, _cx| {
                                this.ocr_detect_seq == seq
                                    && this.ocr_session_gen == session
                                    && this.last_slide_key == slide_owned
                            })
                            .unwrap_or(false);
                        if !still {
                            return;
                        }
                        let det = spawn_bg(async move {
                            let rgba = tokio::task::spawn_blocking(move || {
                                ocr_actions::render_image_to_rgba(&arc_det)
                            })
                            .await
                            .ok()
                            .flatten();
                            match rgba {
                                Some(r) => ocr::detect_has_text(r).await,
                                None => Ok(false),
                            }
                        })
                        .await;
                        let _ = weak.update(cx, |this, cx| {
                            if this.ocr_detect_seq == seq
                                && this.ocr_session_gen == session
                                && this.last_slide_key == slide_owned
                                && matches!(det, Ok(Ok(true)))
                            {
                                this.ocr_has_text = true;
                                this.ocr_pill_gen = this.ocr_pill_gen.wrapping_add(1);
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                }
            }

        // --- Tiêu thụ yêu cầu chạy OCR thật ---
        if !self.ocr_pending_run {
            return;
        }
        // Gói cụ thể chưa cài -> mở NeedsDownload đúng gói đó, chờ tải xong
        // tự quét lại (pending_download_pack + waiting_model_download).
        if let ocr::OcrLangChoice::Pack(p) = self.ocr_popup.lang_choice {
            if !ocr::is_pack_installed(p) {
                self.ocr_pending_run = false;
                self.ocr_popup.pending_download_pack = Some(p);
                self.ocr_popup.set_needs_download(p.download_size_mb());
                return;
            }
        }
        match ocr::capability() {
            OcrCapability::NeedsModelDownload { size_mb } => {
                self.ocr_pending_run = false;
                self.ocr_popup.set_needs_download(size_mb);
            }
            OcrCapability::Unsupported(msg) => {
                self.ocr_pending_run = false;
                self.ocr_popup.set_error(msg);
            }
            OcrCapability::Ready { .. } => {
                self.ocr_pending_run = false;
                if let Some(cached) = ocr_actions::cached_result(&cache_key) {
                    self.ocr_has_text = !cached.lines.is_empty();
                    self.ocr_popup.set_ready(cached);
                    return;
                }
                self.ocr_run_seq = self.ocr_run_seq.wrapping_add(1);
                let seq = self.ocr_run_seq;
                let session = self.ocr_session_gen;
                let slide_owned = slide_key.to_string();
                let ck = cache_key.clone();
                let ocr_choice = self.ocr_popup.lang_choice;
                let lang = self.store.read(cx).lang();
                let lang_err = lang;
                let arc_run = arc_img.clone();
                self.ocr_popup.set_loading();
                cx.spawn(async move |weak, cx| {
                    let result = spawn_bg(async move {
                        let rgba = tokio::task::spawn_blocking(move || {
                            ocr_actions::render_image_to_rgba(&arc_run)
                        })
                        .await
                        .ok()
                        .flatten();
                        match rgba {
                            Some(r) => ocr::recognize_rgba_with_lang(r, ocr_choice).await,
                            None => Err(t(
                                lang,
                                "Không đọc được khung hình ảnh để quét chữ",
                                "Could not read the image frame for OCR",
                            )
                            .to_string()),
                        }
                    })
                    .await;
                    let result: Result<ocr::OcrResult, String> = match result {
                        Ok(r) => r,
                        Err(e) => Err(t(
                            lang_err,
                            "Tác vụ quét chữ bị gián đoạn",
                            "OCR task was interrupted",
                        )
                        .to_string()
                        + &format!(": {e}")),
                    };
                    let _ = weak.update(cx, |this, cx| {
                        if this.ocr_run_seq == seq
                            && this.ocr_session_gen == session
                            && this.last_slide_key == slide_owned
                        {
                            match result {
                                Ok(res) => {
                                    this.ocr_has_text = !res.lines.is_empty();
                                    ocr_actions::put_cached_result(ck, res.clone());
                                    this.ocr_popup.set_ready(res);
                                }
                                Err(e) => this.ocr_popup.set_error(e),
                            }
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
        }
    }

    fn handle_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = ev.keystroke.key.as_str();
        let ch = ev.keystroke.key_char.as_deref().unwrap_or("");
        match key {
            "escape" => {
                cx.stop_propagation();
                if self.ocr_popup.is_open() {
                    // Esc đóng CHỈ popup OCR, không đóng Lightbox.
                    self.close_ocr_popup();
                    window.focus(&self.focus_handle, cx);
                    cx.notify();
                } else if self.video_fullscreen {
                    self.video_fullscreen = false;
                    if window.is_fullscreen() {
                        window.toggle_fullscreen();
                    }
                    cx.notify();
                } else {
                    self.close(cx);
                }
            }
            "f" | "F" => {
                if !self.video_url.is_empty() {
                    cx.stop_propagation();
                    self.video_fullscreen = !self.video_fullscreen;
                    window.toggle_fullscreen();
                    cx.notify();
                }
            }
            "space" => {
                if !self.video_url.is_empty() {
                    cx.stop_propagation();
                    self.video_player.toggle_play();
                    cx.notify();
                }
            }
            "left" => {
                cx.stop_propagation();
                self.step(-1, cx);
            }
            "right" => {
                cx.stop_propagation();
                self.step(1, cx);
            }
            "+" | "=" => {
                cx.stop_propagation();
                self.zoom_by(BUTTON_FACTOR, cx);
            }
            "-" | "_" => {
                cx.stop_propagation();
                self.zoom_by(1.0 / BUTTON_FACTOR, cx);
            }
            "0" => {
                cx.stop_propagation();
                self.reset_zoom(cx);
            }
            "r" | "R" => {
                cx.stop_propagation();
                self.rotate_current(cx);
            }
            "c" | "C" if ev.keystroke.modifiers.control || ev.keystroke.modifiers.platform => {
                cx.stop_propagation();
                let copy_target = {
                    let s = self.store.read(cx);
                    s.lightbox
                        .as_ref()
                        .and_then(|lb| lb.current())
                        .filter(|it| !it.video)
                        .map(|it| {
                            let rot = m::rot_get(&s.media_rot, &it.url);
                            (it.url.clone(), rot)
                        })
                };
                if let Some((u, rot)) = copy_target {
                    chat_actions::copy_image_url_now(self.store.clone(), u, rot, cx);
                }
            }
            _ => match ch {
                "+" | "=" => {
                    cx.stop_propagation();
                    self.zoom_by(BUTTON_FACTOR, cx);
                }
                "-" | "_" => {
                    cx.stop_propagation();
                    self.zoom_by(1.0 / BUTTON_FACTOR, cx);
                }
                "0" => {
                    cx.stop_propagation();
                    self.reset_zoom(cx);
                }
                "r" | "R" => {
                    cx.stop_propagation();
                    self.rotate_current(cx);
                }
                _ => {}
            },
        }
    }
}

fn lb_tool_btn(
    id: impl Into<gpui::ElementId>,
    tooltip: &'static str,
    kind: IconKind,
    label: Option<&str>,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let mut btn = div()
        .id(id)
        .h(px(34.0))
        .min_w(px(34.0))
        .px(px(if label.is_some() { 10.0 } else { 0.0 }))
        .rounded(px(9.0))
        .bg(hexa(0xffffff, 0.10))
        .border_1()
        .border_color(hexa(0xffffff, 0.14))
        .flex()
        .items_center()
        .justify_center()
        .gap(px(5.0))
        .cursor_pointer()
        .hover(|s| s.bg(hexa(0xffffff, 0.20)))
        .tooltip(move |window, cx| Tooltip::new(tooltip).build(window, cx))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            on_click(window, cx);
        })
        .child(icon(kind, 16.0, hex(0xffffff)));

    if let Some(lbl) = label {
        btn = btn.child(
            div()
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(hex(0xffffff))
                .child(lbl.to_string()),
        );
    }
    btn.into_any_element()
}

impl Render for LightboxView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Giải phóng ngay GPU Texture Atlas của khung hình video cũ / ảnh HD đã bị đuổi ở MỖI nhịp render
        // để giữ mức VRAM & RAM ổn định ở ~1–2 khung hình (< 10 MB) bất kể xem bao nhiêu video.
        let _ = media_cache::flush_dropped_images_in_window(window, cx);

        // Chỉ trích đúng mục hiện hành và lát cắt filmstrip (~15 mục), KHÔNG clone toàn bộ danh sách
        // 1.000–3.000 LightboxItem hay HashMap media_rot ở mỗi khung hình video 30fps!
        let (lang, pal, meta_opt) = {
            let s = self.store.read(cx);
            let meta = s.lightbox.as_ref().map(|lb| {
                let total = lb.items.len();
                let index = lb.index;
                let cur = lb.current().cloned();
                let rot = cur
                    .as_ref()
                    .filter(|it| !it.video)
                    .map(|it| m::rot_get(&s.media_rot, &it.url))
                    .unwrap_or(0);
                (total, index, cur, rot)
            });
            (s.lang(), palette(&s.shell_settings.theme), meta)
        };

        let Some((total, index, item_opt, rot)) = meta_opt else {
            return div().into_any_element();
        };
        let Some(item) = item_opt else {
            self.close(cx);
            return div().into_any_element();
        };

        // Tự focus khi Lightbox vừa mở để phím tắt (Esc/←/→/+/−/r) hoạt động tức thì.
        if !self.was_open {
            self.was_open = true;
            window.focus(&self.focus_handle, cx);
        }

        // Reset zoom/pan khi chuyển sang ảnh/video khác (kể cả cùng index/url ở hội thoại
        // mới — đổi chat người/nhóm rồi mở ảnh phải nạp lại reply liên quan mới).
        let slide_key = format!(
            "{}:{}:{}:{}:{}:{}",
            item.thread_id, item.msg_id, item.cli_id, index, item.video, item.url
        );
        if self.last_slide_key != slide_key {
            self.last_slide_key = slide_key.clone();
            self.cached_matched_msg_idx = None;
            self.zoom = 1.0;
            self.pan_x = 0.0;
            self.pan_y = 0.0;
            self.pan_drag = None;
            self.related.clear();
            self.related_for.clear();
            self.related_loading = false;
            // Sang ảnh khác: tắt pin, tắt khung chat trả lời trên ảnh cũ và trả focus
            // về lightbox để phím tắt điều hướng hoạt động ngay.
            let had_reply_overlay = self.reply_open || self.reply_target.is_some();
            self.reset_overlays_for_slide_change(cx);
            if had_reply_overlay {
                window.focus(&self.focus_handle, cx);
            }
            self.related_sig.clear();
            self.related_refresh_seq = self.related_refresh_seq.wrapping_add(1);
            // Đổi slide: đóng popup OCR và reset toàn bộ trạng thái detect/run cũ.
            self.ocr_has_text = false;
            self.ocr_detect_key.clear();
            self.ocr_detect_seq = self.ocr_detect_seq.wrapping_add(1);
            self.ocr_run_seq = self.ocr_run_seq.wrapping_add(1);
            self.ocr_session_gen = self.ocr_session_gen.wrapping_add(1);
            self.ocr_pending_run = false;
            self.ocr_current_arc = None;
            self.ocr_popup.close();
            self.mouse_edges = 0;
            if item.video {
                self.start_video_for_url(item.url.clone(), cx);
            } else {
                self.stop_video();
            }
            let _ = media_cache::flush_dropped_images_in_window(window, cx);
            self.prefetch_neighbors(cx);
            if let Some(th) = self
                .store
                .read(cx)
                .threads
                .iter()
                .find(|t| t.id == item.thread_id)
            {
                window.set_window_title(&th.name);
            }
        }

        // Tiêu thụ trạng thái trả lời dùng chung (`store.reply_to`): dock cảm xúc, rail
        // liên quan và menu chuột phải đều đặt đích vào đây — có đích mới thì mở thanh
        // trả lời ngay trong lightbox; đích bị xoá (gửi xong/đóng chip ở khung chính) thì đóng.
        {
            let rt = self.store.read(cx).reply_to.clone();
            match rt {
                Some(m) => {
                    let key = format!("{}:{}:{}", m.id, m.cli_id, m.ts);
                    // Không chiếm reply của khung chat chính khi đổi hội thoại khác:
                    // chỉ mở thanh trả lời trong lightbox nếu reply_to thuộc hội thoại ảnh
                    // hoặc không nằm trong hội thoại đang mở ở khung chính.
                    let open_in_lb = {
                        let s = self.store.read(cx);
                        let active_tid = s.active.clone().unwrap_or_default();
                        let in_active = s.messages.iter().any(|x| {
                            (!m.id.is_empty() && x.id == m.id)
                                || (!m.cli_id.is_empty() && x.cli_id == m.cli_id)
                        });
                        item.thread_id.is_empty()
                            || active_tid == item.thread_id
                            || !in_active
                    };
                    if open_in_lb && key != self.reply_seen_key {
                        self.reply_seen_key = key;
                        self.reply_target = Some(m);
                        self.reply_open = true;
                        // Đích trích dẫn thuộc hội thoại của item — chuyển khung chính sang
                        // đúng hội thoại trước khi soạn để composer gửi đúng chỗ.
                        if !item.thread_id.is_empty()
                            && self.store.read(cx).active.as_deref()
                                != Some(item.thread_id.as_str())
                        {
                            chat_actions::select_thread(
                                self.store.clone(),
                                item.thread_id.clone(),
                                cx,
                            );
                        }
                        self.ensure_composer(window, cx);
                        self.focus_composer(window, cx);
                    }
                }
                None => {
                    self.reply_seen_key.clear();
                    if self.reply_open && self.reply_target.is_some() {
                        self.reply_open = false;
                        self.reply_target = None;
                    }
                }
            }
        }
        // Yêu cầu xoay 90° từ menu chuột phải (nút trên thanh công cụ đã gỡ).
        if self.store.read(cx).lightbox_rotate_request {
            self.store.update(cx, |s, cx| {
                s.lightbox_rotate_request = false;
                cx.notify();
            });
            self.rotate_current(cx);
        }

        let multi = total > 1;
        let url = item.url.clone();
        let thumb = item.thumb.clone();
        let is_video = item.video;
        let zoom_val = self.zoom;
        let zoom_pct = (zoom_val * 100.0).round() as i32;
        let pan_x = self.pan_x;
        let pan_y = self.pan_y;

        // Tính kích thước khung sân khấu từ viewport thực tế của cửa sổ.
        let vp = window.viewport_size();
        let vw = logical(vp.width).max(1.0);
        let vh = logical(vp.height).max(1.0);
        let vid_fs = is_video && self.video_fullscreen;
        // Thanh mỏng hơn để chừa tối đa vùng giữa cho ảnh; ảnh fit vừa vùng an toàn
        // giữa thanh trên và chồng dưới, không bị thanh nào che lúc mới nạp.
        let top_bar_h = if vid_fs { 0.0_f32 } else { 48.0_f32 };
        let strip_h = if vid_fs || !multi { 0.0_f32 } else { 76.0_f32 };
        // Vùng dành cho ảnh cố định (chỉ người gửi + filmstrip) để mở composer trả lời
        // không làm ảnh co giãn hay đẩy đáy Zalo lên.
        let bottom_reserved = if vid_fs {
            0.0_f32
        } else {
            ((if is_video { 0.0 } else { 50.0 }) + strip_h)
                .min((vh - top_bar_h - 140.0).max(0.0))
        };
        let zoomed = !vid_fs
            && (self.zoom > 1.01
                || self.pan_drag.is_some()
                || self.pan_x.abs() > 0.5
                || self.pan_y.abs() > 0.5);
        let stage_w = vw;
        // Khi zoom/kéo: ảnh dùng trọn chiều cao cửa sổ (kể cả vùng sau thanh trên/dưới
        // trong suốt) để hình xuyên qua, không bị cắt thành dải đen.
        let stage_h = if vid_fs || zoomed {
            vh
        } else {
            (vh - top_bar_h - bottom_reserved).max(120.0)
        };
        self.edge_bottom_h = if vid_fs { 0.0 } else { bottom_reserved };
        let edges = if zoomed { self.mouse_edges } else { 0 };
        // Thanh trên luôn hiển thị để thấy mức zoom; các chrome khác ẩn khi zoom/kéo
        // và chỉ hiện lại khi rê tới mép trái/phải/dưới tương ứng.
        let show_top = !vid_fs;
        let show_left = !zoomed || (edges & 2) != 0;
        let show_right = !zoomed || (edges & 4) != 0;
        // Đang zoom mà ghim panel phản hồi thì vẫn giữ overlay để thao tác; bỏ ghim mới ẩn.
        let show_bottom = !zoomed || (edges & 8) != 0 || self.rail_pinned;
        let chrome_op = 1.0_f32;

        // --- Thanh công cụ trên ---
        let mut tools = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

        {
            let view_zo = cx.entity().clone();
            tools = tools.child(lb_tool_btn(
                "lb-zoom-out",
                t(lang, "Thu nhỏ (-)", "Zoom out (-)"),
                IconKind::ZoomOut,
                None,
                move |_, cx| {
                    view_zo.update(cx, |this, cx| this.zoom_by(1.0 / BUTTON_FACTOR, cx));
                },
            ));

            let view_zr = cx.entity().clone();
            let pct_label = format!("{zoom_pct}%");
            tools = tools.child(
                div()
                    .id("lb-zoom-reset")
                    .h(px(34.0))
                    .px(px(10.0))
                    .rounded(px(9.0))
                    .bg(hexa(0xffffff, if (zoom_val - 1.0).abs() > 0.01 { 0.16 } else { 0.09 }))
                    .border_1()
                    .border_color(hexa(0xffffff, 0.14))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hex(0xffffff))
                    .cursor_pointer()
                    .hover(|s| s.bg(hexa(0xffffff, 0.22)))
                    .tooltip(move |window, cx| {
                        Tooltip::new(t(lang, "Đặt lại 100% (0)", "Reset 100% (0)"))
                            .build(window, cx)
                    })
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        view_zr.update(cx, |this, cx| this.reset_zoom(cx));
                    })
                    .child(pct_label),
            );

            let view_zi = cx.entity().clone();
            tools = tools.child(lb_tool_btn(
                "lb-zoom-in",
                t(lang, "Phóng to (+)", "Zoom in (+)"),
                IconKind::ZoomIn,
                None,
                move |_, cx| {
                    view_zi.update(cx, |this, cx| this.zoom_by(BUTTON_FACTOR, cx));
                },
            ));

            if !is_video {
                let view_rot = cx.entity().clone();
                tools = tools.child(lb_tool_btn(
                    "lb-rotate",
                    t(lang, "Xoay 90° (R)", "Rotate 90° (R)"),
                    IconKind::RotateCw,
                    None,
                    move |_, cx| {
                        view_rot.update(cx, |this, cx| this.rotate_current(cx));
                    },
                ));
            }
        }

        // Các thao tác còn lại (sao chép/lưu cloud/tải xuống/mở ngoài/trả lời) nằm ở
        // menu chuột phải trên ảnh và dock cảm xúc. Không có nút X trong cửa sổ vì
        // titlebar hệ điều hành đã có nút đóng; Esc và click nền vẫn đóng được.

        let counter_text = if multi {
            format!("{} / {}", index + 1, total)
        } else {
            String::new()
        };

        let top_bar = div()
            .id("lb-top-bar")
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .w_full()
            .h(px(top_bar_h))
            .px(px(18.0))
            .flex()
            .items_center()
            .justify_between()
            .bg(hexa(0x000000, 0.24))
            .border_b_1()
            .border_color(hexa(0xffffff, 0.08))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    if this.dismiss_overlays_quick(cx) {
                        cx.notify();
                    }
                }),
            )
            .on_click(|_, _, cx| cx.stop_propagation())
            .opacity(chrome_op)
            .on_hover(cx.listener(|this, hovered, _, cx| {
                if this.chrome_hover != *hovered {
                    this.chrome_hover = *hovered;
                    cx.notify();
                }
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hex(0xeef3fb))
                            .child(counter_text),
                    )
                    .when(rot != 0, |el| {
                        el.child(
                            div()
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded_full()
                                .bg(hexa(0xffffff, 0.12))
                                .text_size(px(11.0))
                                .text_color(hex(0xbcc7d9))
                                .child(format!("{rot}°")),
                        )
                    }),
            )
            .child(tools);

        // --- Sân khấu chính (Ảnh hoặc Trình phát Video trực tiếp đa nền tảng) ---
        let stage_inner: AnyElement = if is_video {
            let snap = self.video_player.snapshot();
            let poster_img = if snap.frame.is_none() && !thumb.is_empty() {
                request_lb_image(&self.store, &thumb, 960, 0, cx)
            } else {
                None
            };
            let avail_w = (vw - if vid_fs { 16.0 } else { 88.0 }).max(1.0);
            // Trừ thanh điều khiển + khe nhỏ để thanh nằm sát filmstrip, nhường phần lớn
            // chiều cao cho khung video; video cũng hỗ trợ zoom/pan như ảnh.
            let ctrl_h_est = 46.0_f32;
            let gap_est = 8.0_f32;
            let fit_base_h = if vid_fs {
                (vh - ctrl_h_est - gap_est - 18.0).max(1.0)
            } else {
                (vh - top_bar_h - strip_h - ctrl_h_est - gap_est - 14.0).max(1.0)
            };
            let (vid_base_w, vid_base_h) = if snap.width > 0 && snap.height > 0 {
                let fw = snap.width as f32;
                let fh = snap.height as f32;
                let scale = (avail_w / fw).min(fit_base_h / fh);
                (
                    (fw * scale).round().max(220.0).min(avail_w),
                    (fh * scale).round().max(220.0).min(fit_base_h).max(160.0),
                )
            } else {
                (avail_w, fit_base_h)
            };
            let vid_w = (vid_base_w * zoom_val as f32).max(1.0);
            let vid_h = (vid_base_h * zoom_val as f32).max(1.0);
            let progress = if snap.duration > 0.0 {
                (snap.position / snap.duration).clamp(0.0, 1.0) as f32
            } else {
                0.0
            };

            let view_toggle = cx.entity().clone();
            let view_btn_play = cx.entity().clone();
            let view_mute = cx.entity().clone();
            let view_fs = cx.entity().clone();
            let view_seek_back = cx.entity().clone();
            let view_seek_fwd = cx.entity().clone();
            let url_browser = url.clone();
            let st_sys = self.store.clone();
            let url_sys = url.clone();
            let cur_pos = snap.position;
            let total_dur = snap.duration;

            let display_frame = snap.frame.or(poster_img);
            let vid_radius = if vid_fs || zoom_val > 1.01 { 0.0 } else { 12.0 };
            let mut canvas = div()
                .id("lb-video-canvas")
                .relative()
                .left(px(pan_x as f32))
                .top(px(pan_y as f32))
                .w(px(vid_w))
                .h(px(vid_h))
                .flex_shrink_0()
                .rounded(px(vid_radius))
                .overflow_hidden()
                .bg(hex(0x06090f))
                .border_1()
                .border_color(hexa(0xffffff, if vid_fs { 0.0 } else { 0.14 }))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, _| {
                        this.down_on_media = true;
                    }),
                )
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    view_toggle.update(cx, |this, cx| {
                        if this.drag_moved {
                            this.drag_moved = false;
                            return;
                        }
                        this.video_player.toggle_play();
                        cx.notify();
                    });
                });

            if let Some(arc_img) = display_frame {
                canvas = canvas.child(
                    img(ImageSource::Render(arc_img))
                        .size_full()
                        .rounded(px(vid_radius))
                        .object_fit(ObjectFit::Contain),
                );
            } else {
                canvas = canvas.child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(10.0))
                        .child(icon(IconKind::Video, 36.0, pal.accent_fg))
                        .child(
                            div()
                                .text_size(px(13.0))
                                .text_color(hex(0xbcc7d9))
                                .child(if snap.loading {
                                    t(lang, "Đang tải video…", "Loading video…")
                                } else {
                                    t(lang, "Video đính kèm", "Video attachment")
                                }),
                        ),
                );
            }

            // Lớp phủ Play / Loading / Lỗi ngay giữa khung video
            if let Some(err) = snap.error.as_ref() {
                let st_retry = self.store.clone();
                let this_lb = cx.entity();
                let url_retry = self.video_url.clone();
                canvas = canvas.child(
                    div()
                        .absolute()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(8.0))
                        .px(px(16.0))
                        .py(px(10.0))
                        .rounded(px(10.0))
                        .bg(hexa(0x080c14, 0.86))
                        .border_1()
                        .border_color(hexa(0xf05d67, 0.45))
                        .text_size(px(12.5))
                        .text_color(hex(0xffb8be))
                        .child(err.clone())
                        // #84: nút "Tải lại" — xoá cache hỏng + tải lại từ CDN rồi phát lại ngay
                        .child(
                            div()
                                .id("video-retry-btn")
                                .px(px(12.0))
                                .py(px(5.0))
                                .rounded(px(8.0))
                                .bg(hexa(0xf05d67, 0.18))
                                .border_1()
                                .border_color(hexa(0xf05d67, 0.55))
                                .text_color(hex(0xffe2e4))
                                .cursor_pointer()
                                .hover(|s| s.bg(hexa(0xf05d67, 0.32)))
                                .child(t(lang, "Tải lại", "Redownload"))
                                .on_click(move |_, _, cx| {
                                    let st = st_retry.clone();
                                    let this = this_lb.clone();
                                    let url_dl = url_retry.clone();
                                    let url_play = url_retry.clone();
                                    // #0110: dừng pipeline ffmpeg + nhả file cache TRƯỚC khi
                                    // xoá (Windows khoá file đang phát) và hiện trạng thái tải lại.
                                    this.update(cx, |lb, _| {
                                        lb.video_player.stop();
                                        lb.video_player.set_loading(true);
                                    });
                                    cx.spawn(async move |cx: &mut AsyncApp| {
                                        // Hint tên file thực tế — path URL Zalo kiểu `/download?...`
                                        // không có đuôi, hint rỗng làm sanitize_download_name trả rỗng → retry fail.
                                        let hint = m::file_name_hint("video", "", &url_dl);
                                        let res = spawn_bg(async move {
                                            api::redownload_media(&url_dl, &hint).await
                                        })
                                        .await
                                        .map_err(|e| e.to_string())
                                        .and_then(|r| r);
                                        match res {
                                            Err(e) => {
                                                this.update(cx, |lb, _| {
                                                    // Chỉ gắn lỗi lại nếu vẫn đang xem đúng video này;
                                                    // user đã chuyển media/đóng lightbox thì không phá state mới.
                                                    if lb.video_url == url_play {
                                                        lb.video_player.set_error(e.clone());
                                                    }
                                                });
                                                st.update(cx, |s, cx| {
                                                    s.show_toast(e, true, cx);
                                                });
                                            }
                                            Ok(_) => {
                                                this.update(cx, |lb, cx| {
                                                    // #0110: lightbox đã đóng (`video_url` rỗng) hoặc
                                                    // user chuyển sang media khác trong lúc tải →
                                                    // không phát lại video cũ khi cửa sổ đã ẩn.
                                                    if lb.video_url != url_play {
                                                        return;
                                                    }
                                                    lb.video_player.stop();
                                                    lb.start_video_for_url(url_play, cx);
                                                });
                                            }
                                        }
                                    })
                                    .detach();
                                }),
                        ),
                );
            } else if snap.loading {
                canvas = canvas.child(
                    div()
                        .absolute()
                        .px(px(14.0))
                        .py(px(7.0))
                        .rounded_full()
                        .bg(hexa(0x080c14, 0.78))
                        .border_1()
                        .border_color(hexa(0xffffff, 0.16))
                        .text_size(px(12.0))
                        .text_color(hex(0xeef3fb))
                        .child(t(lang, "Đang tải & giải mã video…", "Buffering video…")),
                );
            } else if !snap.playing {
                canvas = canvas.child(
                    div()
                        .absolute()
                        .size(px(64.0))
                        .rounded_full()
                        .bg(hexa(0x000000, 0.62))
                        .border_2()
                        .border_color(hexa(0xffffff, 0.82))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon(
                            if snap.ended {
                                IconKind::Refresh
                            } else {
                                IconKind::Play
                            },
                            28.0,
                            hex(0xffffff),
                        )),
                );
            }

            // Thanh điều khiển trực tiếp (Play/Pause · -5s/+5s · Thanh tiến trình tua được · Thời lượng · Mute · Phóng to · Tải · Mở ngoài)
            let bar_w = if vid_fs {
                (avail_w * 0.92).clamp(420.0, 980.0)
            } else {
                avail_w.min(860.0).max(420.0).min(avail_w)
            };
            let mut seek_segments = div()
                .flex_1()
                .h(px(22.0))
                .flex()
                .items_center()
                .relative();
            // Chia 24 vùng bấm nhanh trên thanh tiến trình để tua chính xác bằng 1 click mà không cần đo toạ độ tuyệt đối
            let mut hit_row = div()
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .bottom_0()
                .flex()
                .items_center();
            for step_i in 0..24usize {
                let view_sk = cx.entity().clone();
                let frac = (step_i as f64 + 0.5) / 24.0;
                hit_row = hit_row.child(
                    div()
                        .id(SharedString::from(format!("lb-vseek-{step_i}")))
                        .flex_1()
                        .h_full()
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            if total_dur > 0.0 {
                                view_sk.update(cx, |this, cx| {
                                    this.video_player.seek(total_dur * frac);
                                    cx.notify();
                                });
                            }
                        }),
                );
            }
            seek_segments = seek_segments
                .child(
                    div()
                        .w_full()
                        .h(px(5.0))
                        .rounded_full()
                        .bg(hexa(0xffffff, 0.22))
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(relative(progress))
                                .rounded_full()
                                .bg(pal.accent),
                        ),
                )
                .child(hit_row);

            let time_txt = if total_dur > 0.0 {
                format!(
                    "{} / {}",
                    fmt_video_time(cur_pos),
                    fmt_video_time(total_dur)
                )
            } else {
                fmt_video_time(cur_pos)
            };

            let ctrl_bar = div()
                .id("lb-video-ctrl-bar")
                .w(px(bar_w))
                .px(px(12.0))
                .py(px(8.0))
                .rounded(px(12.0))
                .bg(hexa(0x0b101b, 0.88))
                .border_1()
                .border_color(hexa(0xffffff, 0.14))
                .flex()
                .items_center()
                .gap(px(8.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .id("lb-vplay-btn")
                        .size(px(32.0))
                        .rounded_full()
                        .bg(pal.accent)
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.accent2))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            view_btn_play.update(cx, |this, cx| {
                                this.video_player.toggle_play();
                                cx.notify();
                            });
                        })
                        .child(icon(
                            if snap.playing {
                                IconKind::Pause
                            } else if snap.ended {
                                IconKind::Refresh
                            } else {
                                IconKind::Play
                            },
                            15.0,
                            pal.accent_ink,
                        )),
                )
                .child(
                    div()
                        .id("lb-vback-5s")
                        .px(px(7.0))
                        .py(px(4.0))
                        .rounded(px(7.0))
                        .bg(hexa(0xffffff, 0.08))
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(hex(0xdbe6f6))
                        .cursor_pointer()
                        .hover(|s| s.bg(hexa(0xffffff, 0.16)))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            view_seek_back.update(cx, |this, cx| {
                                this.video_player.seek((cur_pos - 5.0).max(0.0));
                                cx.notify();
                            });
                        })
                        .child("-5s"),
                )
                .child(
                    div()
                        .id("lb-vfwd-5s")
                        .px(px(7.0))
                        .py(px(4.0))
                        .rounded(px(7.0))
                        .bg(hexa(0xffffff, 0.08))
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(hex(0xdbe6f6))
                        .cursor_pointer()
                        .hover(|s| s.bg(hexa(0xffffff, 0.16)))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            view_seek_fwd.update(cx, |this, cx| {
                                this.video_player.seek(cur_pos + 5.0);
                                cx.notify();
                            });
                        })
                        .child("+5s"),
                )
                .child(seek_segments)
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(hex(0xcbd5e1))
                        .whitespace_nowrap()
                        .child(time_txt),
                )
                .child(
                    div()
                        .id("lb-vmute-btn")
                        .size(px(30.0))
                        .rounded(px(8.0))
                        .bg(hexa(0xffffff, 0.08))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(hexa(0xffffff, 0.18)))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            view_mute.update(cx, |this, cx| {
                                this.video_player.toggle_mute();
                                cx.notify();
                            });
                        })
                        .child(icon(
                            if snap.muted {
                                IconKind::VolumeOff
                            } else {
                                IconKind::Volume
                            },
                            15.0,
                            hex(0xeef3fb),
                        )),
                )
                .child(
                    div()
                        .id("lb-vfullscreen-btn")
                        .size(px(30.0))
                        .rounded(px(8.0))
                        .bg(if vid_fs {
                            pal.accent_soft
                        } else {
                            hexa(0xffffff, 0.08)
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(hexa(0xffffff, 0.18)))
                        .tooltip(move |window, cx| {
                            Tooltip::new(if vid_fs {
                                t(lang, "Thu nhỏ video (F / Esc)", "Exit fullscreen (F / Esc)")
                            } else {
                                t(lang, "Phóng to toàn màn hình (F)", "Fullscreen (F)")
                            })
                            .build(window, cx)
                        })
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            view_fs.update(cx, |this, cx| {
                                this.video_fullscreen = !this.video_fullscreen;
                                window.toggle_fullscreen();
                                cx.notify();
                            });
                        })
                        .child(icon(
                            if vid_fs {
                                IconKind::Minimize
                            } else {
                                IconKind::Maximize
                            },
                            15.0,
                            hex(0xeef3fb),
                        )),
                )
                .child(
                    div()
                        .id("lb-video-open-sys")
                        .size(px(30.0))
                        .rounded(px(8.0))
                        .bg(hexa(0xffffff, 0.08))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(hexa(0xffffff, 0.18)))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            let name = m::file_name_hint("video", "", &url_sys);
                            chat_actions::open_or_download_file(
                                st_sys.clone(),
                                url_sys.clone(),
                                name,
                                String::new(),
                                true,
                                cx,
                            );
                        })
                        .child(icon(IconKind::Download, 14.0, hex(0xeef3fb))),
                )
                .child(
                    div()
                        .id("lb-video-open-ext")
                        .size(px(30.0))
                        .rounded(px(8.0))
                        .bg(hexa(0xffffff, 0.08))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(hexa(0xffffff, 0.18)))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            crate::app::open_external(&url_browser);
                        })
                        .child(icon(IconKind::ExternalLink, 14.0, hex(0xeef3fb))),
                );

            div()
                .id("lb-video-stage")
                .w_full()
                .h(px(stage_h))
                .flex()
                .flex_col()
                .items_center()
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .flex_1()
                        .w_full()
                        .min_h(px(0.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .overflow_hidden()
                        .child(canvas),
                )
                .when(!zoomed || show_bottom, |el| {
                    el.child(
                        div()
                            .w_full()
                            .flex()
                            .justify_center()
                            .pt(px(4.0))
                            .pb(px(if zoomed && !vid_fs {
                                strip_h + 8.0
                            } else {
                                8.0
                            }))
                            .child(ctrl_bar),
                    )
                })
                .into_any_element()
        } else {
            // Tải bản gốc 100% độ phân giải (`width = 0` → bucket `#orig`, KHÔNG downscale).
            // Trong lúc bản gốc đang giải mã (~20-80ms), hiện tức thì bản preview từ RAM cache
            // (nếu đã mở trong chat) kèm nhãn nhỏ "Đang tải bản gốc…" thay vì khung trống.
            let loaded_orig = request_lb_image(&self.store, &url, 0, rot, cx);
            let orig_failed = loaded_orig.is_none()
                && media_cache::is_in_fail_backoff(&url, 0, rot, false);
            let (display_img, loading_hd) = if let Some(img) = loaded_orig {
                (Some(img), false)
            } else {
                let preview = media_cache::get_cached(&url, 960, rot)
                    .or_else(|| {
                        if !thumb.is_empty() && thumb != url {
                            media_cache::get_cached(&thumb, 960, rot)
                        } else {
                            None
                        }
                    })
                    .or_else(|| media_cache::get_cached(&url, 160, rot))
                    .or_else(|| {
                        if !thumb.is_empty() {
                            media_cache::get_cached(&thumb, 160, rot)
                        } else {
                            None
                        }
                    });
                (preview, !orig_failed)
            };
            if let Some(arc_img) = display_img {
                let sz = arc_img.size(0);
                let nat_w = (sz.width.0 as f32).max(1.0);
                let nat_h = (sz.height.0 as f32).max(1.0);
                // Giới hạn hệ số phóng mặc định tối đa 2.0x khi đã nạp xong bản gốc để ảnh nhỏ
                // (như avatar 120–240px) không bị kéo giãn vỡ hạt; khi đang tải bản gốc tạm thời
                // vẫn cho preview fill đều khung để tránh giật kích thước khi ảnh HD về.
                let fit_h = if vid_fs {
                    vh
                } else {
                    (vh - top_bar_h - bottom_reserved).max(120.0)
                };
                let raw_fit = (stage_w / nat_w).min(fit_h / nat_h);
                let fit_scale = if loading_hd { raw_fit } else { raw_fit.min(2.0) };
                let fit_w = (nat_w * fit_scale * zoom_val as f32).max(1.0);
                let fit_h = (nat_h * fit_scale * zoom_val as f32).max(1.0);
                let img_radius = if zoom_val <= 1.01 { 10.0 } else { 0.0 };
                if !loading_hd {
                    self.maybe_ocr_detect_and_pending(arc_img.clone(), &slide_key, rot, &url, cx);
                }
                let ocr_overlays: Vec<AnyElement> = if !loading_hd && self.ocr_popup.show_bboxes {
                    match self.ocr_popup.result().cloned() {
                        Some(res) => {
                            let view_ent = cx.entity().clone();
                            let hl = self.ocr_popup.highlighted_line;
                            render_ocr_bbox_overlays(
                                &res.lines,
                                fit_w,
                                fit_h,
                                hl,
                                pal,
                                move |idx, text, cx| {
                                    view_ent.update(cx, |this, cx| {
                                        this.ocr_popup.highlighted_line = Some(idx);
                                        let txt = text.clone();
                                        let st = this.store.clone();
                                        cx.spawn(async move |weak, cx| {
                                            let ok = spawn_bg(async move {
                                                tokio::task::spawn_blocking(move || {
                                                    crate::app::copy_to_clipboard(&txt)
                                                })
                                                .await
                                                .unwrap_or(false)
                                            })
                                            .await
                                            .unwrap_or(false);
                                            cx.update(|cx| {
                                                st.update(cx, |s, cx| {
                                                    let lang = s.lang();
                                                    let m = if ok {
                                                        t(
                                                            lang,
                                                            "Đã sao chép dòng chữ OCR",
                                                            "Copied OCR line",
                                                        )
                                                    } else {
                                                        t(
                                                            lang,
                                                            "Không sao chép được dòng chữ",
                                                            "Could not copy the line",
                                                        )
                                                    };
                                                    s.show_toast(m.to_string(), !ok, cx);
                                                });
                                            });
                                            cx.background_executor()
                                                .timer(Duration::from_millis(1200))
                                                .await;
                                            let _ = weak.update(cx, |this, cx| {
                                                if this.ocr_popup.highlighted_line == Some(idx) {
                                                    this.ocr_popup.highlighted_line = None;
                                                    cx.notify();
                                                }
                                            });
                                        })
                                        .detach();
                                        cx.notify();
                                    });
                                },
                            )
                        }
                        None => Vec::new(),
                    }
                } else {
                    Vec::new()
                };
                div()
                    .relative()
                    .w(px(stage_w))
                    .h(px(stage_h))
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .id("lb-photo-box")
                            .relative()
                            .left(px(pan_x as f32))
                            .top(px(pan_y as f32))
                            .w(px(fit_w))
                            .h(px(fit_h))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, _| {
                                    this.down_on_media = true;
                                }),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                if !this.drag_moved {
                                    this.dismiss_overlays_quick(cx);
                                }
                                this.drag_moved = false;
                            }))
                            .child(
                                img(ImageSource::Render(arc_img))
                                    .w(px(fit_w))
                                    .h(px(fit_h))
                                    .rounded(px(img_radius))
                                    .object_fit(ObjectFit::Contain),
                            )
                            .children(ocr_overlays),
                    )
                    .when(loading_hd, |el| {
                        el.child(
                            div()
                                .absolute()
                                .bottom(px(12.0))
                                .right(px(14.0))
                                .px(px(10.0))
                                .py(px(5.0))
                                .rounded_full()
                                .bg(hexa(0x0b1019, 0.78))
                                .border_1()
                                .border_color(hexa(0xffffff, 0.14))
                                .text_size(px(11.5))
                                .text_color(hex(0xdce6f5))
                                .child(t(lang, "Đang tải bản gốc HD…", "Loading HD original…")),
                        )
                    })
                    .into_any_element()
            } else {
                div()
                    .w(px(280.0))
                    .h(px(190.0))
                    .rounded(px(14.0))
                    .bg(hexa(0xffffff, 0.06))
                    .border_1()
                    .border_color(hexa(0xffffff, 0.12))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(10.0))
                    .child(icon(IconKind::Image, 30.0, hex(0x8a97ad)))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(hex(0x8a97ad))
                            .child(t(lang, "Đang tải ảnh…", "Loading photo…")),
                    )
                    .into_any_element()
            }
        };

        // Container sân khấu hỗ trợ cuộn chuột zoom, double-click zoom 2x, kéo pan và chuột phải mở menu giản lược.
        let st_rctx = self.store.clone();
        let rctx_url = url.clone();
        let rctx_thumb = thumb.clone();
        let rctx_tid = item.thread_id.clone();
        let rctx_mid = item.msg_id.clone();
        let rctx_cid = item.cli_id.clone();
        let rctx_ts = item.ts;
        let stage = div()
            .id("lb-stage")
            .relative()
            .flex_1()
            .w_full()
            .min_h(px(0.0))
            .flex()
            .items_center()
            .justify_center()
            .overflow_hidden()
            .on_mouse_down(MouseButton::Right, move |ev, _, cx| {
                cx.stop_propagation();
                let x = logical(ev.position.x) as f64;
                let y = logical(ev.position.y) as f64;
                let u = rctx_url.clone();
                let th = rctx_thumb.clone();
                let tid = rctx_tid.clone();
                let mid = rctx_mid.clone();
                let cid = rctx_cid.clone();
                st_rctx.update(cx, |s, cx| {
                    let eff_tid = if tid.is_empty() {
                        s.active.clone().unwrap_or_default()
                    } else {
                        tid
                    };
                    s.side_ctx = Some(SideCtxMenu {
                        target: SideCtxTarget::MediaItem {
                            kind: if is_video {
                                SideMediaKind::Video
                            } else {
                                SideMediaKind::Photo
                            },
                            url: u,
                            thumb: th,
                            title: String::new(),
                            local_path: String::new(),
                            thread_id: eff_tid,
                            msg_id: mid,
                            cli_id: cid,
                            ts: rctx_ts,
                            from_lightbox: true,
                        },
                        x,
                        y,
                    });
                    cx.notify();
                });
            })
            .on_scroll(cx.listener(move |this, ev: &ScrollEvent, _window, cx| {
                cx.stop_propagation();
                let dy = match ev.delta {
                    ScrollDelta::Lines(p) => p.y as f64,
                    ScrollDelta::Pixels(p) => f32::from(p.y) as f64,
                };
                if dy.abs() < f64::EPSILON {
                    return;
                }
                let factor = if dy > 0.0 {
                    WHEEL_FACTOR
                } else {
                    1.0 / WHEEL_FACTOR
                };
                this.zoom_by(factor, cx);
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, _window, cx| {
                    cx.stop_propagation();
                    this.drag_moved = false;
                    let on_media = std::mem::take(&mut this.down_on_media);
                    let mx = logical(ev.position.x) as f64;
                    let my = logical(ev.position.y) as f64;
                    this.backdrop_down_pos = if !on_media && this.zoom <= 1.01 {
                        Some((mx, my))
                    } else {
                        None
                    };
                    if ev.click_count >= 2 {
                        this.backdrop_down_pos = None;
                        if this.zoom > 1.05 {
                            this.reset_zoom(cx);
                        } else {
                            this.zoom = 2.0;
                            cx.notify();
                        }
                        return;
                    }
                    if this.zoom > 1.01 {
                        this.pan_drag = Some((mx, my, this.pan_x, this.pan_y));
                    }
                }),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _window, cx| {
                let Some((sx, sy, tx0, ty0)) = this.pan_drag else {
                    return;
                };
                // Chỉ di chuyển khi người dùng ĐANG GIỮ chuột trái — thả chuột ở bất kỳ đâu là dừng ngay.
                if ev.pressed_button != Some(MouseButton::Left) {
                    this.pan_drag = None;
                    cx.notify();
                    return;
                }
                let mx = logical(ev.position.x) as f64;
                let my = logical(ev.position.y) as f64;
                if (mx - sx).abs() + (my - sy).abs() > 6.0 {
                    this.drag_moved = true;
                }
                this.pan_x = m::clamp_pan(tx0 + (mx - sx));
                this.pan_y = m::clamp_pan(ty0 + (my - sy));
                cx.notify();
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _ev: &MouseUpEvent, _window, cx| {
                    if this.pan_drag.is_some() {
                        this.pan_drag = None;
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _ev: &MouseUpEvent, _window, cx| {
                    if this.pan_drag.is_some() {
                        this.pan_drag = None;
                        cx.notify();
                    }
                }),
            )
            .on_click(cx.listener(|this, ev: &gpui::ClickEvent, window, cx| {
                cx.stop_propagation();
                let down = this.backdrop_down_pos.take();
                let moved = this.drag_moved;
                this.drag_moved = false;
                // Click nền không đóng lightbox (tránh nhầm thao tác); chỉ đóng bằng
                // nút X cửa sổ hoặc Esc. Video fullscreen thì click để thoát fullscreen.
                // Còn lại: bấm ra ngoài (click sạch, không kéo pan) bỏ nhanh overlay
                // như nút Bỏ — picker → huỷ reply → tắt panel ghim.
                if this.video_fullscreen {
                    this.video_fullscreen = false;
                    if window.is_fullscreen() {
                        window.toggle_fullscreen();
                    }
                    cx.notify();
                    return;
                }
                let clean = !moved
                    && (down.is_none()
                        || down.is_some_and(|(x0, y0)| {
                            let x1 = logical(ev.position().x) as f64;
                            let y1 = logical(ev.position().y) as f64;
                            (x1 - x0).abs() <= 6.0 && (y1 - y0).abs() <= 6.0
                        }));
                if clean && this.dismiss_overlays_quick(cx) {
                    cx.notify();
                }
            }))
            .child(stage_inner);

        // --- Mũi tên Prev / Next hai bên ---
        let mut stage_wrap = div()
            .relative()
            .flex_1()
            .w_full()
            .min_h(px(0.0))
            .flex()
            .items_center()
            .justify_center()
            .when(!vid_fs && !zoomed, |el| {
                el.pt(px(top_bar_h)).pb(px(bottom_reserved))
            })
            .child(stage);

        if multi && !vid_fs {
            let can_prev = index > 0;
            let can_next = index + 1 < total;
            // Thanh chuyển ảnh dọc tràn chiều cao ở hai mép màn hình: gradient mờ
            // từ mép vào trong (nhiều lớp alpha chồng), hover/click rõ nét, mỏng vừa click.
            let mkbar = |id: &'static str,
                         left: bool,
                         can: bool,
                         delta: i64,
                         view: Entity<LightboxView>|
             -> AnyElement {
                let view_hov = view.clone();
                let mut bar = div()
                    .id(id)
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .w(px(52.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .bg(hexa(0x000000, if can { 0.14 } else { 0.05 }))
                    .hover(|s| s.bg(hexa(0x000000, 0.32)))
                    .opacity(chrome_op * if can { 1.0 } else { 0.4 })
                    .on_hover(move |hovered, _, cx| {
                        view_hov.update(cx, |this, cx| {
                            if this.chrome_hover != *hovered {
                                this.chrome_hover = *hovered;
                                cx.notify();
                            }
                        });
                    });
                if left {
                    bar = bar.left_0();
                } else {
                    bar = bar.right_0();
                }
                for (w, a) in [(52.0_f32, 0.10_f32), (38.0, 0.09), (26.0, 0.07), (14.0, 0.06)] {
                    let mut strip = div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .w(px(w))
                        .bg(hexa(0x000000, a));
                    if left {
                        strip = strip.left_0();
                    } else {
                        strip = strip.right_0();
                    }
                    bar = bar.child(strip);
                }
                if can {
                    bar = bar
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            view.update(cx, |this, cx| this.step(delta, cx));
                        });
                }
                bar.child(icon(
                    if left { IconKind::ChevronLeft } else { IconKind::ChevronRight },
                    24.0,
                    hex(0xffffff),
                ))
                .into_any_element()
            };
            let view_prev = cx.entity().clone();
            let view_next = cx.entity().clone();
            if show_left {
                stage_wrap = stage_wrap
                    .child(mkbar("lb-prev", true, can_prev, -1, view_prev));
            }
            if show_right {
                stage_wrap = stage_wrap
                    .child(mkbar("lb-next", false, can_next, 1, view_next));
            }
        }

        // --- Thanh cảm xúc dùng chung (pill tổng số + nút thả nhanh + mở popup chung đồng bộ realtime) ---
        // Dùng chỉ mục đệm O(1) theo `slide_key` để tránh quét tuyến tính `s.messages` 30 lần/giây khi phát video.
        let matched_msg: Option<(usize, api::Message)> = if vid_fs {
            None
        } else {
            let matches_item = |msg: &api::Message| -> bool {
                if (!item.msg_id.is_empty() && msg.id == item.msg_id)
                    || (!item.cli_id.is_empty() && msg.cli_id == item.cli_id)
                {
                    return true;
                }
                msg.attachment.as_ref().is_some_and(|a| {
                    (!item.url.is_empty()
                        && (a.url == item.url || a.href == item.url || a.thumb == item.url))
                        || (!item.thumb.is_empty()
                            && (a.thumb == item.thumb || a.url == item.thumb))
                })
            };
            let s = self.store.read(cx);
            let cached_idx = self
                .cached_matched_msg_idx
                .as_ref()
                .filter(|(k, _)| k == &self.last_slide_key)
                .map(|(_, idx)| *idx);
            let resolved_idx = match cached_idx {
                Some(Some(i)) if s.messages.get(i).is_some_and(matches_item) => Some(i),
                Some(None) => None,
                _ => {
                    let found_idx = if !item.msg_id.is_empty() || !item.cli_id.is_empty() {
                        s.messages.iter().position(|msg| {
                            (!item.msg_id.is_empty() && msg.id == item.msg_id)
                                || (!item.cli_id.is_empty() && msg.cli_id == item.cli_id)
                        })
                    } else {
                        None
                    }
                    .or_else(|| {
                        s.messages.iter().rposition(|msg| {
                            msg.attachment.as_ref().is_some_and(|a| {
                                (!item.url.is_empty()
                                    && (a.url == item.url
                                        || a.href == item.url
                                        || a.thumb == item.url))
                                    || (!item.thumb.is_empty()
                                        && (a.thumb == item.thumb || a.url == item.thumb))
                            })
                        })
                    });
                    self.cached_matched_msg_idx = Some((self.last_slide_key.clone(), found_idx));
                    found_idx
                }
            };
            resolved_idx.and_then(|i| s.messages.get(i).map(|msg| (i, msg.clone())))
        };

        // Nạp các tin đã quote/trả lời ảnh này từ DB (một lần cho mỗi slide) — kể cả khi
        // tin ảnh gốc chưa nằm trong cửa sổ đã nạp của khung chat (lấy id từ item).
        if !item.thread_id.is_empty() && (!item.msg_id.is_empty() || !item.cli_id.is_empty()) {
            let (mid, cid) = match matched_msg.as_ref() {
                Some((_, m)) => (m.id.clone(), m.cli_id.clone()),
                None => (item.msg_id.clone(), item.cli_id.clone()),
            };
            self.fetch_related(item.thread_id.clone(), mid, cid, cx);
        }
        // Dữ liệu hàng người gửi + chú thích: (avatar, tên, giờ, caption thật).
        let sender_meta: Option<(String, String, String, String)> =
            matched_msg.as_ref().map(|(_, msg)| {
                let s = self.store.read(cx);
                let (avatar, name) = if msg.mine {
                    (s.me.avatar.clone(), s.me.name.clone())
                } else {
                    let av = s
                        .threads
                        .iter()
                        .find(|t| t.id == item.thread_id)
                        .map(|t| t.avatar.clone())
                        .filter(|a| !a.is_empty())
                        .or_else(|| {
                            s.friends
                                .iter()
                                .find(|f| f.uid == msg.sender_uid)
                                .map(|f| f.avatar.clone())
                        })
                        .unwrap_or_default();
                    let nm = if !msg.sender.trim().is_empty() {
                        msg.sender.clone()
                    } else {
                        msg.sender_uid.clone()
                    };
                    (av, nm)
                };
                let caption = {
                    let c = api::photo_caption_of(msg);
                    if !c.trim().is_empty()
                        && !matches!(c.trim(), "[Ảnh]" | "[Hình ảnh]" | "[Tin nhắn]")
                    {
                        c
                    } else if matches!(msg.text.trim(), "[Ảnh]" | "[Hình ảnh]" | "[Tin nhắn]" | "") {
                        String::new()
                    } else {
                        msg.text.clone()
                    }
                };
                (avatar, name, fmt_time(msg.ts), caption)
            });

        // Chiều cao chồng dưới (người gửi + composer trả lời + filmstrip) để dock cảm xúc nổi lên trên.
        let bottom_stack_h = if vid_fs {
            0.0
        } else {
            (if sender_meta.is_some() && !is_video { 50.0 } else { 0.0 }) + strip_h
        };

        if !vid_fs {
            if let Some((msg_idx, msg)) = matched_msg.clone() {
                let lb_pal = palette("dark");
                let pills_opt =
                    rx_ui::render_reaction_pills(&self.store, msg_idx, &msg, true, lb_pal, true, cx);
                let bursts_opt = rx_ui::render_heart_bursts(&self.store, &msg, lb_pal, cx);

                {
                    // Dock cảm xúc + Bình luận + chip Phản hồi liên quan: capsule gọn, icon to hơn.
                    let mut rx_dock = div()
                        .id("lb-react-dock")
                        .relative()
                        .flex()
                        .items_center()
                        .gap(px(5.0))
                        .px(px(6.0))
                        .py(px(4.0))
                        .rounded_full()
                        .bg(hexa(0x0b1220, 0.68))
                        .border_1()
                        .border_color(hexa(0xffffff, 0.16))
                        .shadow_lg()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                if this.dismiss_overlays_quick(cx) {
                                    cx.notify();
                                }
                            }),
                        )
                        .on_click(|_, _, cx| cx.stop_propagation());

                    if let Some((pills_el, _)) = pills_opt {
                        rx_dock = rx_dock.child(pills_el);
                    }

                    // Nút Bình luận: mở quote + composer; đang mở thì đổi thành nút Bỏ.
                    {
                        let st_reply_dock = self.store.clone();
                        let reply_msg = msg.clone();
                        let reply_key = format!("{}:{}:{}", msg.id, msg.cli_id, msg.ts);
                        let is_open = self.reply_open;
                        let label = if is_open {
                            t(lang, "Bỏ", "Cancel")
                        } else {
                            t(lang, "Bình luận", "Comment")
                        };
                        let btn = div()
                            .id("lb-reply-toggle-btn")
                            .h(px(32.0))
                            .px(px(10.0))
                            .rounded_full()
                            .bg(if is_open {
                                hexa(0xf05d67, 0.24)
                            } else {
                                hexa(0xffffff, 0.10)
                            })
                            .border_1()
                            .border_color(if is_open {
                                hexa(0xf05d67, 0.55)
                            } else {
                                hexa(0xffffff, 0.16)
                            })
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .cursor_pointer()
                            .hover(|s| s.bg(hexa(0xffffff, 0.22)))
                            .tooltip(move |window, cx| {
                                Tooltip::new(if is_open {
                                    t(lang, "Bỏ bình luận", "Cancel comment")
                                } else {
                                    t(lang, "Bình luận", "Comment")
                                })
                                .build(window, cx)
                            })
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                if is_open {
                                    chat_actions::clear_reply_and_draft(st_reply_dock.clone(), cx);
                                } else {
                                    let m = reply_msg.clone();
                                    let key = reply_key.clone();
                                    st_reply_dock.update(cx, |s, cx| {
                                        let cur_key = s.reply_to.as_ref().map(|x| {
                                            format!("{}:{}:{}", x.id, x.cli_id, x.ts)
                                        });
                                        if cur_key.as_deref() == Some(key.as_str()) {
                                            s.reply_to = None;
                                        } else {
                                            s.reply_to = Some(m);
                                        }
                                        cx.notify();
                                    });
                                }
                            })
                            .child(icon(
                                if is_open { IconKind::Close } else { IconKind::Reply },
                                17.0,
                                hex(0xeef3fb),
                            ))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(hex(0xeef3fb))
                                    .child(label),
                            )
                            .with_animation(
                                ("lb-reply-toggle", is_open as u64),
                                gpui::Animation::new(Duration::from_millis(170))
                                    .with_easing(gpui::ease_out_quint()),
                                |el, d| el.opacity(0.55 + 0.45 * d),
                            );
                        rx_dock = rx_dock.child(btn);
                    }

                    // Chip Phản hồi liên quan ngay cạnh nút Bình luận: avatar nhỏ + tin cuối + "+N".
                    if !self.related.is_empty() {
                        let n = self.related.len();
                        let last = self.related.last().cloned();
                        let mut chip_inner = div()
                            .w(px(250.0))
                            .h(px(32.0))
                            .px(px(8.0))
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .overflow_hidden();
                        let mut seen_uids: Vec<String> = Vec::new();
                        let mut avas: Vec<(String, String)> = Vec::new();
                        for m in self.related.iter().rev() {
                            let who = if m.mine {
                                self.store.read(cx).my_uid.clone()
                            } else if !m.sender_uid.is_empty() {
                                m.sender_uid.clone()
                            } else {
                                m.sender.clone()
                            };
                            if who.is_empty() || seen_uids.iter().any(|x| x == &who) {
                                continue;
                            }
                            seen_uids.push(who);
                            let (av, nm) = if m.mine {
                                let s = self.store.read(cx);
                                (s.me.avatar.clone(), s.me.name.clone())
                            } else {
                                let s = self.store.read(cx);
                                let av = s
                                    .friends
                                    .iter()
                                    .find(|f| f.uid == m.sender_uid)
                                    .map(|f| f.avatar.clone())
                                    .filter(|a| !a.is_empty())
                                    .or_else(|| {
                                        s.threads
                                            .iter()
                                            .find(|t| t.id == item.thread_id)
                                            .map(|t| t.avatar.clone())
                                            .filter(|a| !a.is_empty())
                                    })
                                    .unwrap_or_default();
                                let nm = if !m.sender.trim().is_empty() {
                                    m.sender.clone()
                                } else {
                                    m.sender_uid.clone()
                                };
                                (av, nm)
                            };
                            avas.push((av, nm));
                            if avas.len() >= 2 {
                                break;
                            }
                        }
                        if avas.len() == 1 {
                            chip_inner = chip_inner.child(render_avatar(
                                &self.store,
                                &avas[0].0,
                                &avas[0].1,
                                20.0,
                                false,
                                lb_pal,
                                cx,
                            ));
                        } else if avas.len() >= 2 {
                            chip_inner = chip_inner.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .child(
                                        div().mr(px(-7.0)).child(render_avatar(
                                            &self.store,
                                            &avas[1].0,
                                            &avas[1].1,
                                            20.0,
                                            false,
                                            lb_pal,
                                            cx,
                                        )),
                                    )
                                    .child(render_avatar(
                                        &self.store,
                                        &avas[0].0,
                                        &avas[0].1,
                                        20.0,
                                        false,
                                        lb_pal,
                                        cx,
                                    )),
                            );
                        }
                        let last_txt = last.as_ref().map(api::preview_text).unwrap_or_default();
                        let last_disp = if last_txt.trim().is_empty() {
                            t(lang, "[Ảnh]", "[Photo]").to_string()
                        } else {
                            last_txt
                        };
                        chip_inner = chip_inner.child(render_inline_preview_text(
                            &self.store,
                            &last_disp,
                            12.0,
                            hex(0xdbe4f5),
                            FontWeight::NORMAL,
                            cx,
                        ));
                        if n > 1 {
                            chip_inner = chip_inner.child(
                                div()
                                    .px(px(5.0))
                                    .rounded_full()
                                    .bg(hexa(0xffffff, 0.14))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(hex(0xeef3fb))
                                    .child(format!("+{}", n)),
                            );
                        }
                        let chip = div()
                            .id("lb-related-chip")
                            .h(px(32.0))
                            .rounded_full()
                            .bg(if self.rail_expanded {
                                hexa(0x3f9bff, 0.20)
                            } else {
                                hexa(0xffffff, 0.10)
                            })
                            .border_1()
                            .border_color(hexa(0xffffff, 0.16))
                            .overflow_hidden()
                            .cursor_pointer()
                            .tooltip(move |window, cx| {
                                Tooltip::new(t(lang, "Phản hồi liên quan", "Related replies"))
                                    .build(window, cx)
                            })
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, _, cx| {
                                // Click chip để ghim mở panel, không tự tắt khi rời chuột;
                                // đồng thời bỏ khung chat trả lời đang hiển thị.
                                this.rail_pinned = !this.rail_pinned;
                                this.rail_expanded = this.rail_pinned
                                    || this.rail_hover_chip
                                    || this.rail_hover_panel;
                                this.close_reply_composer_quick(cx);
                                cx.notify();
                            }))
                            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                                this.rail_close_seq = this.rail_close_seq.wrapping_add(1);
                                this.rail_hover_chip = *hovered;
                                if *hovered {
                                    if !this.rail_expanded {
                                        this.rail_expanded = true;
                                    }
                                    cx.notify();
                                } else if !this.rail_hover_panel && !this.rail_pinned {
                                    let seq = this.rail_close_seq;
                                    cx.spawn(async move |weak, cx| {
                                        cx.background_executor()
                                            .timer(Duration::from_millis(140))
                                            .await;
                                        let _ = weak.update(cx, |this, cx| {
                                            if this.rail_close_seq == seq
                                                && !this.rail_hover_chip
                                                && !this.rail_hover_panel
                                                && !this.rail_pinned
                                                && this.rail_expanded
                                            {
                                                this.rail_expanded = false;
                                                cx.notify();
                                            }
                                        });
                                    })
                                    .detach();
                                }
                            }))
                            .child(chip_inner)
                            .with_animation(
                                ("lb-related-chip-in", n as u64),
                                gpui::Animation::new(Duration::from_millis(240))
                                    .with_easing(gpui::ease_out_quint()),
                                |el, d| el.w(px(250.0 * d)).opacity(0.25 + 0.75 * d),
                            );
                        rx_dock = rx_dock.child(chip);
                    }
                    if let Some(bursts) = bursts_opt {
                        rx_dock = rx_dock.child(bursts);
                    }

                    if show_bottom {
                        stage_wrap = stage_wrap.child(
                            div()
                                .id("lb-react-wrap")
                                .absolute()
                                .right(px(20.0))
                                .bottom(px(bottom_stack_h + 14.0))
                                .child(rx_dock),
                        );
                    }
                }
            }
        }

        // Hàng người gửi + chú thích dưới sân khấu (ẩn khi zoom trừ lúc hover mép dưới;
        // video không có hàng này để thanh điều khiển nằm sát filmstrip, video to hơn).
        let sender_row: Option<AnyElement> = if !show_bottom || is_video {
            None
        } else {
            let view_sender_dismiss = cx.entity().clone();
            sender_meta.as_ref().map(|(avatar, name, timelabel, caption)| {
            let mut meta = div()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .flex_col()
                .gap(px(1.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(hex(0xeef3fb))
                                .child(name.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(hexa(0xffffff, 0.55))
                                .child(timelabel.clone()),
                        ),
                );
            if !caption.trim().is_empty() {
                meta = meta.child(
                    div()
                        .text_size(px(13.0))
                        .line_height(px(18.0))
                        .text_color(hex(0xdbe4f5))
                        .truncate()
                        .child(caption.clone()),
                );
            }
            div()
                .id("lb-sender-row")
                .w_full()
                .px(px(18.0))
                .py(px(5.0))
                .flex()
                .items_center()
                .gap(px(10.0))
                .bg(hexa(0x000000, 0.36))
                .border_t_1()
                .border_color(hexa(0xffffff, 0.08))
                .on_mouse_down(MouseButton::Left, {
                    let v = view_sender_dismiss.clone();
                    move |_, _, cx| {
                        cx.stop_propagation();
                        v.update(cx, |this, cx| {
                            if this.dismiss_overlays_quick(cx) {
                                cx.notify();
                            }
                        });
                    }
                })
                .on_click(|_, _, cx| cx.stop_propagation())
                .opacity(chrome_op)
                .child(render_avatar(&self.store, avatar, name, 34.0, false, pal, cx))
                .child(meta)
                .into_any_element()
            })
        };

        // Panel "Phản hồi liên quan": bung lên từ chip cạnh nút Bình luận, nằm bên phải
        // với bề rộng tối đa 360px (không trải hết hình), overlay trong suốt không làm
        // co ảnh; ẩn khi zoom trừ lúc hover mép dưới.
        let rail_active = !vid_fs
            && show_bottom
            && self.rail_expanded
            && (!self.related.is_empty() || self.related_loading);
        let rail: Option<AnyElement> = if !rail_active {
            None
        } else {
            let rail_w = 360.0_f32;
            // Bám sát ngay trên dock/chip (6px), không chừa khoảng trống để panel
            // không bị tách rời lên cao; cao tối đa vừa vùng phía trên.
            let rail_bottom = bottom_stack_h + 62.0;
            let rail_h_full = (vh - top_bar_h - rail_bottom - 12.0)
                .clamp(160.0, 620.0);
            let hdr = div()
                .id("lb-related-hdr")
                .w_full()
                .h(px(38.0))
                .px(px(12.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, _, cx| {
                    this.rail_pinned = false;
                    this.rail_expanded = false;
                    this.close_reply_composer_quick(cx);
                    cx.notify();
                }))
                .child(icon(IconKind::Reply, 14.0, hex(0xeef3fb)))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(hex(0xeef3fb))
                        .truncate()
                        .child(format!(
                            "{} ({})",
                            t(lang, "Phản hồi liên quan", "Related replies"),
                            self.related.len()
                        )),
                )
                .child(icon(IconKind::Close, 13.0, hex(0x94a3b8)));
            let mut panel = div()
                .id("lb-related-rail")
                .absolute()
                .right(px(20.0))
                .bottom(px(rail_bottom))
                .w(px(rail_w))
                .h(px(rail_h_full))
                .rounded(px(14.0))
                .bg(hexa(0x05070c, 0.58))
                .border_1()
                .border_color(hexa(0xffffff, 0.14))
                .flex()
                .flex_col()
                .overflow_hidden()
                .occlude()
                .on_scroll(|_, _, cx| cx.stop_propagation())
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        let mut changed = false;
                        if !this.rail_pinned {
                            this.rail_pinned = true;
                            this.rail_expanded = true;
                            changed = true;
                        }
                        // Click vào vùng phản hồi liên quan cũng bỏ khung chat trả lời.
                        if this.close_reply_composer_quick(cx) {
                            changed = true;
                        }
                        if changed {
                            cx.notify();
                        }
                    }),
                )
                .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                    this.rail_close_seq = this.rail_close_seq.wrapping_add(1);
                    this.rail_hover_panel = *hovered;
                    if *hovered {
                        if !this.rail_expanded {
                            this.rail_expanded = true;
                        }
                        cx.notify();
                    } else if !this.rail_hover_chip && !this.rail_pinned {
                        let seq = this.rail_close_seq;
                        cx.spawn(async move |weak, cx| {
                            cx.background_executor()
                                .timer(Duration::from_millis(140))
                                .await;
                            let _ = weak.update(cx, |this, cx| {
                                if this.rail_close_seq == seq
                                    && !this.rail_hover_chip
                                    && !this.rail_hover_panel
                                    && !this.rail_pinned
                                    && this.rail_expanded
                                {
                                    this.rail_expanded = false;
                                    cx.notify();
                                }
                            });
                        })
                        .detach();
                    }
                }))
                .child(hdr);
            {
                let mut inner = div()
                    .id("lb-related-scroll")
                    .flex_1()
                    .min_h(px(0.0))
                    .w_full()
                    .px(px(6.0))
                    .py(px(4.0))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            if this.close_reply_composer_quick(cx) {
                                cx.notify();
                            }
                        }),
                    );
                crate::ui::bubbles::set_bubble_pane_width_override(Some(360.0));
                crate::ui::bubbles::set_bubble_quote_image_target(&item.msg_id, &item.cli_id);
                let is_group = {
                    let s = self.store.read(cx);
                    s.threads
                        .iter()
                        .find(|t| t.id == item.thread_id)
                        .map(|t| t.group)
                        .unwrap_or(false)
                };
                let mut last_day = (0, 0, 0);
                let mut last_ts = i64::MIN;
                let related_snapshot: Vec<api::Message> = self.related.clone();
                for (pos, m) in related_snapshot.iter().enumerate() {
                    if day_of(m.ts) != last_day {
                        last_day = day_of(m.ts);
                        inner = inner.child(crate::ui::bubbles::render_message_row(
                            &self.store,
                            &crate::ui::rows::Row::Day { ts: m.ts },
                            is_group,
                            pal,
                            window,
                            cx,
                        ));
                    } else if m.ts - last_ts >= 30 * 60 * 1000 {
                        inner = inner.child(crate::ui::bubbles::render_message_row(
                            &self.store,
                            &crate::ui::rows::Row::Time { ts: m.ts },
                            is_group,
                            pal,
                            window,
                            cx,
                        ));
                    }
                    last_ts = m.ts;
                    let gidx = {
                        let s = self.store.read(cx);
                        s.messages.iter().position(|x| {
                            (!m.id.is_empty() && x.id == m.id)
                                || (!m.cli_id.is_empty() && x.cli_id == m.cli_id)
                        })
                    };
                    match gidx {
                        Some(gi) => {
                            let same_side = |a: &api::Message, b: &api::Message| {
                                a.sender_uid == b.sender_uid
                                    && a.mine == b.mine
                                    && day_of(a.ts) == day_of(b.ts)
                                    && (b.ts - a.ts).abs() < 5 * 60 * 1000
                            };
                            let first = pos == 0
                                || !same_side(&related_snapshot[pos - 1], m);
                            let last = pos + 1 >= related_snapshot.len()
                                || !same_side(m, &related_snapshot[pos + 1]);
                            let row_el = crate::ui::bubbles::render_message_row(
                                &self.store,
                                &crate::ui::rows::Row::Msg {
                                    idx: gi,
                                    run: vec![gi],
                                    mine: m.mine,
                                    system: false,
                                    show_avatar: !m.mine && first,
                                    show_sender: !m.mine && is_group && first,
                                    first_of_group: first,
                                    last_of_group: last,
                                },
                                is_group,
                                pal,
                                window,
                                cx,
                            );
                            inner = inner.child(row_el);
                        }
                        None => {
                            let row_sender = if m.mine {
                                self.store.read(cx).me.name.clone()
                            } else {
                                m.sender.clone()
                            };
                            let row_text = api::preview_text(m);
                            let row_ts = m.ts;
                            let row_tid = item.thread_id.clone();
                            let st_jump = self.store.clone();
                            let st_row_reply = self.store.clone();
                            let reply_msg = m.clone();
                            let mut row = div()
                                .id(SharedString::from(format!("lb-rel-{}-{}", m.ts, m.cli_id)))
                                .w_full()
                                .px(px(8.0))
                                .py(px(6.0))
                                .rounded(px(9.0))
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .cursor_pointer()
                                .hover(|s| s.bg(hexa(0xffffff, 0.08)))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    st_jump.update(cx, |s, cx| {
                                        s.flash_ts = row_ts;
                                        s.lightbox = None;
                                        cx.emit(AppEvent::FocusMainWindow);
                                        cx.notify();
                                    });
                                    chat_actions::select_thread(st_jump.clone(), row_tid.clone(), cx);
                                });
                            if let Some(att) = m.attachment.as_ref() {
                                let tsrc = if !att.thumb.trim().is_empty() {
                                    att.thumb.clone()
                                } else {
                                    att.href.clone()
                                };
                                if !tsrc.trim().is_empty() {
                                    row = row.child(render_async_img(&self.store, &tsrc, 120, 0, 44.0, 44.0, 6.0, pal, cx));
                                }
                            }
                            row = row
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .flex()
                                        .flex_col()
                                        .gap(px(1.0))
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(6.0))
                                                .child(
                                                    div()
                                                        .text_size(px(12.0))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(hex(0xeef3fb))
                                                        .truncate()
                                                        .child(row_sender),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(11.0))
                                                        .text_color(hexa(0xffffff, 0.55))
                                                        .child(fmt_time(row_ts)),
                                                ),
                                        )
                                        .child(render_inline_preview_text(
                                            &self.store,
                                            &row_text,
                                            12.5,
                                            hex(0xdbe4f5),
                                            FontWeight::NORMAL,
                                            cx,
                                        )),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("lb-rel-reply-{}-{}", m.ts, m.cli_id)))
                                        .size(px(28.0))
                                        .rounded_full()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(hexa(0xffffff, 0.16)))
                                        .tooltip(move |window, cx| {
                                            Tooltip::new(t(lang, "Trả lời", "Reply")).build(window, cx)
                                        })
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                        .on_click(move |_, _, cx| {
                                            cx.stop_propagation();
                                            st_row_reply.update(cx, |s, cx| {
                                                s.reply_to = Some(reply_msg.clone());
                                                cx.notify();
                                            });
                                        })
                                        .child(icon(IconKind::Reply, 14.0, hex(0xe2e8f0))),
                                );
                            inner = inner.child(row);
                        }
                    }
                }
                crate::ui::bubbles::set_bubble_pane_width_override(None);
                crate::ui::bubbles::set_bubble_quote_image_target("", "");
                if self.related_loading && self.related.is_empty() {
                    inner = inner.child(
                        div()
                            .text_size(px(12.0))
                            .text_color(hexa(0xffffff, 0.55))
                            .child(t(lang, "Đang tải phản hồi liên quan…", "Loading related replies…")),
                    );
                }
                panel = panel.child(inner);
            }
            let full_h = rail_h_full;
            Some(
                panel
                    .with_animation(
                        ("lb-related-panel-in", self.related.len() as u64),
                        gpui::Animation::new(Duration::from_millis(190))
                            .with_easing(gpui::ease_out_quint()),
                        move |el, delta| {
                            let h = 120.0 + (full_h - 120.0) * delta;
                            el.h(px(h)).opacity(0.35 + 0.65 * delta)
                        },
                    )
                    .into_any_element(),
            )
        };

        // Thanh trả lời nhanh ngay trong lightbox: composer thật dùng chung với khung
        // chat chính (quote bar + ô nhập + nút gửi giống hệt), đích trích dẫn theo
        // `store.reply_to` như dock/rail/menu chuột phải đã đặt.
        // Composer trả lời: overlay nổi bên phải phía trên dock, không đẩy dock/filmstrip/
        // người gửi lên và không làm vùng ảnh co lại khi mở.
        let reply_bar: Option<AnyElement> = if self.reply_open && show_bottom {
            self.ensure_composer(window, cx);
            // Composer căn phải và chèn lên trên panel phản hồi (render sau panel trong
            // stage-area) thay vì né sang trái làm panel bị đẩy/tránh chỗ.
            let bar_w = (vw - 32.0).clamp(260.0, 620.0);
            self.composer.clone().map(|comp| {
                div()
                    .id("lb-reply-bar")
                    .absolute()
                    .right(px(16.0))
                    .bottom(px(bottom_stack_h + 64.0))
                    .w(px(bar_w))
                    .rounded(px(14.0))
                    .overflow_hidden()
                    .occlude()
                    .on_scroll(|_, _, cx| cx.stop_propagation())
                    .bg(hexa(0x0b1220, 0.86))
                    .border_1()
                    .border_color(hexa(0xffffff, 0.12))
                    .shadow_lg()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(comp.into_any_element())
                    .with_animation(
                        ("lb-reply-bar-in", 1u64),
                        gpui::Animation::new(Duration::from_millis(190))
                            .with_easing(gpui::ease_out_quint()),
                        |el, delta| {
                            el.opacity(0.15 + 0.85 * delta)
                                .pb(px((1.0 - delta) * 10.0))
                        },
                    )
                    .into_any_element()
            })
        } else {
            None
        };

        // --- Dải Filmstrip thumbnail bên dưới ---
        let mut strip_wrap_opt: Option<AnyElement> = None;
        if multi && !vid_fs && show_bottom {
            let (win_start, win_end) = filmstrip_window(total, index, FILMSTRIP_WINDOW);
            let hidden_left = win_start;
            let hidden_right = total.saturating_sub(win_end);

            let mut strip_row = div()
                .id("lb-strip-row")
                .flex()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .px(px(14.0))
                .py(px(10.0))
                .overflow_x_scroll();

            if hidden_left > 0 {
                let view_ml = cx.entity().clone();
                let jump = -((FILMSTRIP_WINDOW as i64 / 2).max(1));
                strip_row = strip_row.child(
                    div()
                        .id("lb-strip-left")
                        .h(px(54.0))
                        .px(px(10.0))
                        .rounded(px(8.0))
                        .bg(hexa(0xffffff, 0.10))
                        .border_1()
                        .border_color(hexa(0xffffff, 0.14))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(hex(0xdbe4f5))
                        .cursor_pointer()
                        .hover(|s| s.bg(hexa(0xffffff, 0.18)))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            view_ml.update(cx, |this, cx| this.step(jump, cx));
                        })
                        .child(format!("‹ +{hidden_left}")),
                );
            }

            let filmstrip_entries: Vec<(usize, bool, String, u32)> = {
                let s = self.store.read(cx);
                if let Some(lb) = s.lightbox.as_ref() {
                    let end = win_end.min(lb.items.len());
                    let start = win_start.min(end);
                    (start..end)
                        .map(|i| {
                            let it = &lb.items[i];
                            let thumb_rot = if it.video {
                                0
                            } else {
                                m::rot_get(&s.media_rot, &it.url)
                            };
                            let thumb_src = if !it.thumb.is_empty() {
                                it.thumb.clone()
                            } else if !it.video {
                                it.url.clone()
                            } else {
                                String::new()
                            };
                            (i, it.video, thumb_src, thumb_rot)
                        })
                        .collect()
                } else {
                    Vec::new()
                }
            };

            for (i, is_vid_item, thumb_src, thumb_rot) in filmstrip_entries {
                let active = i == index;
                let thumb_img = if !thumb_src.is_empty() {
                    request_lb_image(&self.store, &thumb_src, 160, thumb_rot, cx)
                } else {
                    None
                };
                let view_t = cx.entity().clone();
                let mut cell = div()
                    .id(SharedString::from(format!("lb-thumb-{i}")))
                    .relative()
                    .size(px(56.0))
                    .flex_shrink_0()
                    .rounded(px(8.0))
                    .overflow_hidden()
                    .bg(hexa(0xffffff, 0.08))
                    .border_2()
                    .border_color(if active {
                        pal.accent
                    } else {
                        hexa(0xffffff, 0.14)
                    })
                    .opacity(if active { 1.0 } else { 0.68 })
                    .cursor_pointer()
                    .hover(|s| s.opacity(1.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        view_t.update(cx, |this, cx| this.jump_to_index(i, cx));
                    })
                    .flex()
                    .items_center()
                    .justify_center();

                if let Some(arc_t) = thumb_img {
                    cell = cell.child(
                        img(ImageSource::Render(arc_t))
                            .size(px(56.0))
                            .object_fit(ObjectFit::Cover),
                    );
                } else {
                    cell = cell.child(icon(
                        if is_vid_item {
                            IconKind::Play
                        } else {
                            IconKind::Image
                        },
                        18.0,
                        hex(0x94a3b8),
                    ));
                }

                if is_vid_item {
                    cell = cell.child(
                        div()
                            .absolute()
                            .inset_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                div()
                                    .size(px(24.0))
                                    .rounded_full()
                                    .bg(hexa(0x000000, 0.64))
                                    .border_1()
                                    .border_color(hexa(0xffffff, 0.82))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .pl(px(1.5))
                                    .child(icon(IconKind::Play, 11.0, hex(0xffffff))),
                            ),
                    );
                }

                strip_row = strip_row.child(cell);
            }

            if hidden_right > 0 {
                let view_mr = cx.entity().clone();
                let jump = (FILMSTRIP_WINDOW as i64 / 2).max(1);
                strip_row = strip_row.child(
                    div()
                        .id("lb-strip-right")
                        .h(px(54.0))
                        .px(px(10.0))
                        .rounded(px(8.0))
                        .bg(hexa(0xffffff, 0.10))
                        .border_1()
                        .border_color(hexa(0xffffff, 0.14))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(hex(0xdbe4f5))
                        .cursor_pointer()
                        .hover(|s| s.bg(hexa(0xffffff, 0.18)))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            view_mr.update(cx, |this, cx| this.step(jump, cx));
                        })
                        .child(format!("+{hidden_right} ›")),
                );
            }

            strip_wrap_opt = Some(div()
                .id("lb-strip-wrap")
                .w_full()
                .h(px(strip_h))
                .bg(hexa(0x000000, 0.42))
                .border_t_1()
                .border_color(hexa(0xffffff, 0.08))
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        if this.dismiss_overlays_quick(cx) {
                            cx.notify();
                        }
                    }),
                )
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(strip_row).into_any_element());

        }


        let reply_bar = if vid_fs { None } else { reply_bar };

        // Corner pill "Đọc chữ" (auto-detect) neo dưới thanh công cụ trên bên phải.
        let ocr_pill_el: Option<AnyElement> = if !is_video
            && self.store.read(cx).shell_settings.ocr_enabled
            && (self.ocr_has_text || self.ocr_popup.is_open())
        {
            let view_pill = cx.entity().clone();
            let pill_open = self.ocr_popup.is_open();
            let pill_gen = self.ocr_pill_gen;
            let pill = div()
                .id("lb-ocr-corner-pill")
                .absolute()
                .top(px(62.0))
                .right(px(16.0))
                .h(px(34.0))
                .px(px(12.0))
                .rounded_full()
                .bg(if pill_open { pal.accent_soft } else { pal.glass })
                .border_1()
                .border_color(if pill_open { pal.accent } else { pal.border_strong })
                .shadow_lg()
                .flex()
                .items_center()
                .gap(px(6.0))
                .cursor_pointer()
                .hover(|s| s.bg(pal.hover_subtle))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    view_pill.update(cx, |this, cx| {
                        if this.ocr_popup.is_open() {
                            this.close_ocr_popup();
                        } else {
                            this.ocr_pending_run = true;
                        }
                        cx.notify();
                    });
                })
                .child(icon(
                    IconKind::ScanText,
                    15.0,
                    if pill_open { pal.accent_fg } else { pal.accent },
                ))
                .child(
                    div()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.text)
                        .child(t(lang, "Đọc chữ", "Read text").to_string()),
                );
            let el: AnyElement = if cx.reduce_motion() {
                pill.into_any_element()
            } else {
                pill.with_animation(
                    ("lb-ocr-corner-pill-anim", pill_gen),
                    gpui::Animation::new(Duration::from_millis(180))
                        .with_easing(gpui::ease_out_quint()),
                    |el, delta| el.opacity(delta).top(px(66.0 - 4.0 * delta)),
                )
                .into_any_element()
            };
            Some(el)
        } else {
            None
        };

        // Popup OCR nổi bên phải ảnh, ngay dưới corner pill (kẹp trong viewport).
        let ocr_popup_el: Option<AnyElement> = if !is_video && self.ocr_popup.is_open() {
            let pw = ocr_popup_width(vw);
            let (pop_x, pop_y) = compute_ocr_popup_anchor(
                vw - 16.0 - pw,
                106.0,
                pw,
                crate::ui::ocr_popup::OCR_POPUP_MAX_H,
                vw,
                vh,
            );
            Some(
                div()
                    .absolute()
                    .left(px(pop_x))
                    .top(px(pop_y))
                    .child(render_ocr_popup(
                        cx.entity().clone(),
                        &mut self.ocr_popup,
                        self.store.clone(),
                        pal,
                        lang,
                        window,
                        cx,
                        vw,
                        true,
                        |this, cx| {
                            this.close_ocr_popup();
                            cx.notify();
                        },
                        |this, cx| {
                            this.ocr_pending_run = true;
                            cx.notify();
                        },
                        |this, _window, cx| {
                            let Some(res) = this.ocr_popup.result().cloned() else {
                                return;
                            };
                            let text = res.full_text;
                            if text.trim().is_empty() {
                                return;
                            }
                            let lang = this.store.read(cx).lang();
                            this.store.update(cx, |s, cx| {
                                cx.emit(AppEvent::ComposerInsertText(text.clone()));
                                cx.emit(AppEvent::FocusComposer);
                                s.show_toast(
                                    t(lang, "Đã chèn chữ vào ô chat", "Inserted text into chat")
                                        .to_string(),
                                    false,
                                    cx,
                                );
                                cx.notify();
                            });
                            this.close_ocr_popup();
                            cx.notify();
                        },
                        |this, cx| {
                            this.ocr_popup.show_bboxes = !this.ocr_popup.show_bboxes;
                            cx.notify();
                        },
                        |this, cx| {
                            this.ocr_popup.waiting_model_download = true;
                            cx.notify();
                        },
                        |this, choice, cx| {
                            this.ocr_popup.lang_choice = choice;
                            match choice {
                                ocr::OcrLangChoice::Pack(p)
                                    if !ocr::is_pack_installed(p) =>
                                {
                                    this.ocr_popup.pending_download_pack = Some(p);
                                    this.ocr_popup
                                        .set_needs_download(p.download_size_mb());
                                }
                                _ => {
                                    this.ocr_popup.pending_download_pack = None;
                                    this.ocr_pending_run = true;
                                }
                            }
                            cx.notify();
                        },
                    ))
                    .into_any_element(),
            )
        } else {
            None
        };

        let bottom_stack = div()
            .id("lb-bottom-stack")
            .absolute()
            .bottom_0()
            .left_0()
            .right_0()
            .flex()
            .flex_col()
            .when_some(sender_row, |el, r| el.child(r))
            .when_some(strip_wrap_opt, |el, s| el.child(s));

        let mut root = div()
            .id("lb-root")
            .occlude()
            .track_focus(&self.focus_handle)
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .bottom_0()
            .bg(hexa(0x03060c, 0.94))
            .flex()
            .flex_col()
            .on_key_down(cx.listener(Self::handle_key_down))
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key.eq_ignore_ascii_case("escape") {
                    cx.stop_propagation();
                    window.prevent_default();
                    if this.ocr_popup.is_open() {
                        // Esc đóng CHỈ popup OCR trước, không đóng Lightbox.
                        this.close_ocr_popup();
                        window.focus(&this.focus_handle, cx);
                        cx.notify();
                    } else if this.video_fullscreen {
                        this.video_fullscreen = false;
                        if window.is_fullscreen() {
                            window.toggle_fullscreen();
                        }
                        cx.notify();
                    } else if this.dismiss_overlays_quick(cx) {
                        // Esc đóng từng lớp overlay (picker sticker/cảm xúc → huỷ reply
                        // → tắt panel ghim) trước khi đóng hẳn lightbox.
                        cx.notify();
                    } else {
                        this.close(cx);
                    }
                }
            }))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                let vp = window.viewport_size();
                let vw = logical(vp.width);
                let vh = logical(vp.height);
                let mx = logical(ev.position.x);
                let my = logical(ev.position.y);
                let mut mask = 0u8;
                if mx <= 64.0 {
                    mask |= 2;
                }
                if mx >= vw - 64.0 {
                    mask |= 4;
                }
                let bottom_zone = (this.edge_bottom_h + 72.0).max(140.0);
                if my >= vh - bottom_zone {
                    mask |= 8;
                }
                let zoomed = this.zoom > 1.01
                    || this.pan_drag.is_some()
                    || this.pan_x.abs() > 0.5
                    || this.pan_y.abs() > 0.5;
                if zoomed && this.mouse_edges != mask {
                    this.mouse_edges = mask;
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _ev: &MouseUpEvent, _window, cx| {
                    if this.pan_drag.is_some() {
                        this.pan_drag = None;
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _ev: &MouseUpEvent, _window, cx| {
                    if this.pan_drag.is_some() {
                        this.pan_drag = None;
                        cx.notify();
                    }
                }),
            )
            .on_click(cx.listener(|this, _, window, cx| {
                cx.stop_propagation();
                // Chỉ nút X cửa sổ hoặc Esc mới đóng lightbox.
                if this.video_fullscreen {
                    this.video_fullscreen = false;
                    if window.is_fullscreen() {
                        window.toggle_fullscreen();
                    }
                    cx.notify();
                }
            }))
            .child(
                div()
                    .id("lb-stage-area")
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.0))
                    .w_full()
                    .child(stage_wrap.min_w(px(0.0)))
                    .when(!vid_fs && show_top, |el| {
                        el.child(top_bar.with_animation(
                            ("lb-top-bar-anim", show_top as u64),
                            gpui::Animation::new(Duration::from_millis(150))
                                .with_easing(gpui::ease_out_quint()),
                            |el, delta| el.opacity(0.25 + 0.75 * delta),
                        ))
                    })
                    .when_some(ocr_pill_el, |el, p| el.child(p))
                    .when_some(ocr_popup_el, |el, p| el.child(p))
                    .when_some(rail, |el, r| el.child(r))
                    .when_some(reply_bar, |el, b| el.child(b))
                    .child(bottom_stack),
            );

        // --- Tầng overlay như cửa sổ chính: menu tin nhắn (rail), menu chuột phải ảnh,
        // picker cảm xúc đầy đủ — trước đây chỉ cửa sổ chính vẽ nên ở cửa sổ riêng bị mất.
        if window.is_window_active() {
            if let Some(m) = crate::ui::menu::render_message_menu(&self.store, window, cx) {
                root = root.child(m);
            }
            if let Some(m) = crate::ui::menu::render_side_context_menu(&self.store, window, cx) {
                root = root.child(gpui::deferred(m).with_priority(65));
            }
            if let Some(m) = crate::ui::menu::render_quick_react_bar(&self.store, window, cx) {
                root = root.child(gpui::deferred(m).with_priority(65));
            }
        }

        // Picker Sticker/Emoji/GIF trong lightbox: vẽ ngay phía trên composer trả lời
        // (căn phải như composer) thay vì ở cửa sổ chính phía sau; gửi sticker xong vẫn
        // giữ picker mở để chọn/gửi tiếp (`sticker_keep_open`).
        {
            let (picker_open, in_window, keep_open) = {
                let s = self.store.read(cx);
                (
                    s.sticker_open && s.picker_in_lightbox,
                    s.lightbox_in_window,
                    s.sticker_keep_open,
                )
            };
            if picker_open && in_window && window.is_window_active() {
                if !keep_open {
                    self.store.update(cx, |s, cx| {
                        s.sticker_keep_open = true;
                        cx.notify();
                    });
                }
                self.ensure_picker(window, cx);
                if let Some(p) = self.picker.clone() {
                    let picker_bottom = bottom_stack_h
                        + 64.0
                        + if self.reply_open { 196.0 } else { 0.0 };
                    root = root.child(gpui::deferred(
                        div()
                            .id("lb-picker-wrap")
                            .absolute()
                            .right(px(16.0))
                            .bottom(px(picker_bottom))
                            .occlude()
                            .on_scroll(|_, _, cx| cx.stop_propagation())
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation()
                            })
                            .child(p.into_any_element()),
                    )
                    .with_priority(66));
                }
            } else if (keep_open || self.store.read(cx).picker_in_lightbox)
                && in_window
                && !self.store.read(cx).sticker_open
            {
                self.store.update(cx, |s, cx| {
                    s.sticker_keep_open = false;
                    s.picker_in_lightbox = false;
                    cx.notify();
                });
            }
        }

        root.into_any_element()
    }
}

/// Hàm tiện ích dựng `LightboxView` ở tầng gốc của Shell.
pub fn render_lightbox(view: &Entity<LightboxView>) -> AnyElement {
    view.clone().into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{clamp_lb_zoom, filmstrip_window};

    #[test]
    fn filmstrip_window_centers_and_clamps_smoothly() {
        assert_eq!(filmstrip_window(0, 0, 15), (0, 0));
        assert_eq!(filmstrip_window(10, 4, 15), (0, 10));
        assert_eq!(filmstrip_window(129, 0, 15), (0, 15));
        assert_eq!(filmstrip_window(129, 8, 15), (1, 16));
        assert_eq!(filmstrip_window(129, 60, 15), (53, 68));
        assert_eq!(filmstrip_window(129, 128, 15), (114, 129));
    }

    #[test]
    fn clamp_lb_zoom_bounds_between_half_and_3x() {
        assert_eq!(clamp_lb_zoom(0.1), 0.5);
        assert_eq!(clamp_lb_zoom(1.25), 1.25);
        assert_eq!(clamp_lb_zoom(5.0), 3.0);
    }
}
