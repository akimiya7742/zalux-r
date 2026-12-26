//! Cửa sổ overlay chỉnh sửa chụp màn hình toàn màn hình tích hợp
//! (Slice S7, 100% Pure Rust + GPUI).
//!
//! Vòng đời: mở từ `sync_screenshot_window` trong `src/main.rs` với
//! `ScreenshotSession` đã chụp; đóng luôn gọi
//! `screenshot_actions::close_screenshot_session` (khôi phục cửa sổ chính
//! khi ẩn Zalux) và giải phóng `RenderImage` nền khỏi VRAM. Mọi rasterize
//! xuất ảnh chạy trên `spawn_bg` + `spawn_blocking`, không chặn UI.

pub mod canvas;
pub mod state;
pub mod toolbar;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AnyElement, App, AppContext, Context, Entity, FocusHandle, Focusable, FontWeight,
    ImageSource, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ObjectFit, ParentElement, Render, RenderImage, ScrollDelta,
    ScrollEvent, Styled, StyledImage as _, Subscription, Window, div, img,
};
use gpui_component::input::{InputEvent, Textarea, TextareaState};

use crate::app::media_cache;
use crate::app::screenshot_raster::{
    Annotation, AnnotationKind, BubbleStyle, BlurMode, CropRect, DrawTool, font_size,
};
use crate::app::{AppEvent, AppStore, ScreenshotSession};
use crate::i18n::t;
use crate::system::ocr::{self, OcrCapability};
use crate::ui::ocr_popup::{
    OCR_POPUP_MAX_H, OcrPopupController, compute_ocr_popup_anchor, ocr_popup_width,
    render_ocr_popup,
};
use crate::ui::screenshot_editor::state::{Corner, EditorState, Handle, compute_corner_anchor};
use crate::ui::theme::{hex, hexa, palette};
use crate::ui::zoom::{logical, px};

/// Hành động kết thúc phiên editor (nút hoặc phím tắt).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinishAction {
    Save,
    Copy,
    Attach,
    Send,
}

/// Kéo-thả đang diễn ra trong editor.
#[derive(Clone)]
enum Drag {
    CreateSelection { start_img: (f32, f32), start_log: (f32, f32) },
    Resize { handle: Handle, start_log: (f32, f32) },
    MoveSelection { start_img: (f32, f32), orig: CropRect },
    MoveAnn { id: u64, start_img: (f32, f32), orig: Annotation },
    MoveTail { id: u64 },
    ResizeBubble { id: u64 },
    /// Đang vẽ Rect/Ellipse/Arrow/Line/Blur (draft trong state).
    DrawShape { start_img: (f32, f32) },
    /// Đang vẽ Pen/Highlighter tự do.
    DrawFree,
    BubbleDrag { id: u64, start_img: (f32, f32), start_log: (f32, f32) },
    NumberDrag { id: u64, start_img: (f32, f32), start_log: (f32, f32) },
}

/// View cửa sổ editor chụp màn hình.
pub struct ScreenshotEditorView {
    store: Entity<AppStore>,
    session: ScreenshotSession,
    focus_handle: FocusHandle,
    state: EditorState,
    bg_image: Option<Arc<RenderImage>>,
    drag: Option<Drag>,
    hover_log: Option<(f32, f32)>,
    text_input: Option<Entity<TextareaState>>,
    text_backup: String,
    text_is_new: bool,
    text_sub: Option<Subscription>,
    blur_cache: HashMap<u64, (String, Arc<RenderImage>)>,
    chip: Option<(String, u64)>,
    chip_seq: u64,
    finishing: bool,
    finished: bool,
    focused_once: bool,
    /// Popup OCR dùng chung (Slice S9) + bộ đếm phiên chạy nền của nó.
    ocr_popup: OcrPopupController,
    ocr_seq: u64,
    ocr_last_model_rev: u64,
    ocr_pending_run: bool,
    _subs: Vec<Subscription>,
}

impl Focusable for ScreenshotEditorView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Drop for ScreenshotEditorView {
    fn drop(&mut self) {
        // Giải phóng toàn bộ VRAM (ảnh nền + mọi preview Blur/Mosaic) qua hàng đợi
        // dùng chung khi entity bị huỷ đột ngột để 0 MB rò rỉ texture GPU.
        if let Some(img) = self.bg_image.take() {
            media_cache::queue_drop_image(img);
        }
        for (_, (_, img)) in self.blur_cache.drain() {
            media_cache::queue_drop_image(img);
        }
    }
}

impl ScreenshotEditorView {
    pub fn new(
        store: Entity<AppStore>,
        session: ScreenshotSession,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let (img_w, img_h) = (
            session.screen.width.max(1) as f32,
            session.screen.height.max(1) as f32,
        );
        // Bản preview GPU đã dựng ở nền (`main.rs` spawn_blocking, tối đa
        // 4096) — dùng trực tiếp, không resize/swizzle ảnh lớn trên luồng UI.
        // Chỉ khi thiếu (session cũ) mới fallback dựng tại đây.
        let bg_image = match session.bg_preview.clone() {
            Some(img) => Some(img),
            None => {
                let (bg_w, bg_h, bg_raw) = {
                    let w = session.screen.width;
                    let h = session.screen.height;
                    if w.max(h) > 4096 {
                        let s = 4096.0 / w.max(h) as f32;
                        let nw = ((w as f32 * s).round() as u32).max(1);
                        let nh = ((h as f32 * s).round() as u32).max(1);
                        let raw = image::imageops::resize(
                            &session.screen.rgba,
                            nw,
                            nh,
                            image::imageops::FilterType::Triangle,
                        )
                        .into_raw();
                        (nw, nh, raw)
                    } else {
                        (w, h, session.screen.rgba.clone().into_raw())
                    }
                };
                media_cache::render_image_from_rgba(bg_w, bg_h, bg_raw)
            }
        };

        let mut subs: Vec<Subscription> = Vec::new();
        // Esc trong lúc gõ chữ inline: ô Input đang giữ focus nên keydown
        // không tới root — chặn ở tầng app qua weak-entity (tự gỡ khi đóng).
        let weak = cx.entity().downgrade();
        subs.push(
            cx.intercept_keystrokes(move |event, window, cx| {
                if !event.keystroke.key.eq_ignore_ascii_case("escape") {
                    return;
                }
                let Some(entity) = weak.upgrade() else {
                    return;
                };
                let handled = entity.update(cx, |this, cx| this.handle_escape_intercept(window, cx));
                if handled {
                    cx.stop_propagation();
                    window.prevent_default();
                }
            }),
        );
        let _ = window;
        // Theo dõi store để tiến độ tải mô hình OCR + tự chạy lại khi tải xong
        // (Slice S9) re-render ngay thay vì chờ tương tác chuột tiếp theo.
        subs.push(cx.observe(&store, |_, _, cx| cx.notify()));

        Self {
            store,
            session,
            focus_handle,
            state: EditorState::new(img_w, img_h),
            bg_image,
            drag: None,
            hover_log: None,
            text_input: None,
            text_backup: String::new(),
            text_is_new: false,
            text_sub: None,
            blur_cache: HashMap::new(),
            chip: None,
            chip_seq: 0,
            finishing: false,
            finished: false,
            focused_once: false,
            ocr_popup: OcrPopupController::new(),
            ocr_seq: 0,
            ocr_last_model_rev: 0,
            ocr_pending_run: false,
            _subs: subs,
        }
    }

    // -- Helpers toạ độ ----------------------------------------------------

    fn vp_dims(window: &Window) -> (f32, f32) {
        let vp = window.viewport_size();
        (logical(vp.width).max(1.0), logical(vp.height).max(1.0))
    }

    fn log_pos(ev_pos: gpui::Point<gpui::Pixels>) -> (f32, f32) {
        (logical(ev_pos.x), logical(ev_pos.y))
    }

    fn img_pos(&self, lp: (f32, f32), vp_w: f32, vp_h: f32) -> (f32, f32) {
        let (x, y) = self.state.log_to_img(lp.0, lp.1, vp_w, vp_h);
        (x.clamp(0.0, self.state.img_w), y.clamp(0.0, self.state.img_h))
    }

    /// Dung sai bắt tay cầm/annotation theo pixel ảnh (10px logical).
    fn tol_img(&self, vp_w: f32, vp_h: f32) -> f32 {
        let (_, _, rw, _) = self.state.image_rect(vp_w, vp_h);
        10.0 * (self.state.img_w / rw.max(1.0))
    }

    fn point_in_toolbar_rects(&self, lp: (f32, f32), vp_w: f32, vp_h: f32, ocr_enabled: bool) -> bool {
        let Some(sel) = self.state.selection_log(vp_w, vp_h) else {
            return false;
        };
        let bar_h = toolbar::bottom_bar_height(toolbar::shows_attr_row(&self.state));
        let bar_w = toolbar::BAR_W.min((vp_w - 8.0).max(10.0));
        let (bx, by) = compute_corner_anchor(sel, vp_w, vp_h, bar_w, bar_h, Corner::BottomRight);
        if lp.0 >= bx && lp.0 <= bx + bar_w && lp.1 >= by && lp.1 <= by + bar_h {
            return true;
        }
        let (ox, oy) = compute_corner_anchor(sel, vp_w, vp_h, toolbar::OCR_W, toolbar::OCR_H, Corner::TopRight);
        if ocr_enabled
            && lp.0 >= ox
            && lp.0 <= ox + toolbar::OCR_W
            && lp.1 >= oy
            && lp.1 <= oy + toolbar::OCR_H
        {
            return true;
        }
        // Popup OCR đang mở cũng là vùng "trừ" để kính lúp không đè lên và
        // cuộn chuột trong Textarea không đổi zoom kính lúp.
        if ocr_enabled && self.ocr_popup.is_open() {
            let pw = ocr_popup_width(vp_w);
            let (pxx, pyy) = compute_ocr_popup_anchor(
                ox + toolbar::OCR_W - pw,
                oy + toolbar::OCR_H + 8.0,
                pw,
                OCR_POPUP_MAX_H,
                vp_w,
                vp_h,
            );
            return lp.0 >= pxx && lp.0 <= pxx + pw && lp.1 >= pyy && lp.1 <= pyy + OCR_POPUP_MAX_H;
        }
        false
    }

    // -- Inline text --------------------------------------------------------

    fn open_edit_text(&mut self, id: u64, is_new: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (text, lang) = {
            let lang = self.store.read(cx).lang();
            let Some(ann) = self.state.annotation(id) else {
                return;
            };
            let text = match &ann.kind {
                AnnotationKind::Text { text, .. } => text.clone(),
                AnnotationKind::SpeechBubble { text, .. } => text.clone(),
                _ => return,
            };
            (text, lang)
        };
        self.text_backup = text.clone();
        self.text_is_new = is_new;
        self.state.editing_text_id = Some(id);
        self.state.selected_ann_id = Some(id);
        let placeholder = t(lang, "Nhập chữ…", "Type text…").to_string();
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 6)
                .soft_wrap(true)
                .submit_on_enter(true)
                .placeholder(placeholder)
        });
        if !text.is_empty() {
            input.update(cx, |s, cx| s.set_value(text.clone(), window, cx));
        }
        self.text_sub = Some(cx.subscribe_in(
            &input,
            window,
            |this, input, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { shift, .. } => {
                    if !*shift {
                        this.commit_text(window, cx);
                    }
                }
                InputEvent::Change => {
                    let value = input.read(cx).value().to_string();
                    this.sync_editing_text_live(value, cx);
                }
                _ => {}
            },
        ));
        self.text_input = Some(input.clone());
        // Defer focus tới sau khi Textarea được mount vào cây GPUI (giống composer/chat)
        // để tránh mất focus khi vừa mở ô nhập inline trên bong bóng/chữ.
        let input_focus = input.clone();
        cx.defer_in(window, move |_, window, cx| {
            input_focus.update(cx, |inp, cx| inp.focus(window, cx));
        });
        cx.notify();
    }

    /// Đồng bộ nội dung đang gõ vào annotation ngay lập tức; với bong bóng
    /// thì tự mở rộng chiều cao (không co nhỏ hơn chiều cao hiện tại) khi
    /// số dòng ước lượng vượt vùng lọt lòng `h - 2*pad`, kẹp trong ảnh.
    fn sync_editing_text_live(&mut self, value: String, cx: &mut Context<Self>) {
        let Some(id) = self.state.editing_text_id else {
            return;
        };
        let size_level = self
            .state
            .annotation(id)
            .map(|ann| ann.size_level)
            .unwrap_or(self.state.size_level);
        let (img_h, is_bubble) = {
            let ann = self.state.annotation(id);
            let bubble = ann.and_then(|a| match &a.kind {
                AnnotationKind::SpeechBubble { x, y, w, h, .. } => {
                    Some((*x, *y, *w, *h))
                }
                _ => None,
            });
            (self.state.img_h, bubble)
        };
        if let Some(ann) = self.state.annotation_mut(id) {
            match &mut ann.kind {
                AnnotationKind::Text { text, .. } => *text = value,
                AnnotationKind::SpeechBubble { text, .. } => *text = value,
                _ => {}
            }
        }
        if let Some((_x, y, w, h)) = is_bubble {
            let fs = font_size(size_level);
            let pad_img = 10.0;
            let inner_w = (w - pad_img * 2.0).max(fs);
            let chars_per_line = (inner_w / (fs * 0.55)).max(1.0).floor();
            let typed = self
                .state
                .annotation(id)
                .map(|a| match &a.kind {
                    AnnotationKind::SpeechBubble { text, .. } => text.clone(),
                    _ => String::new(),
                })
                .unwrap_or_default();
            let lines: f32 = typed
                .split('\n')
                .map(|line| {
                    let n = line.chars().count() as f32;
                    (n / chars_per_line).ceil().max(1.0)
                })
                .sum();
            let needed_h = lines * fs * 1.3 + pad_img * 2.0;
            if needed_h > h {
                let max_h = (img_h - y).max(h);
                if let Some(ann) = self.state.annotation_mut(id) {
                    if let AnnotationKind::SpeechBubble { h: bh, .. } = &mut ann.kind {
                        *bh = (*bh).max(needed_h.min(max_h));
                    }
                }
            }
        }
        cx.notify();
    }

    /// Chốt chữ đang sửa (không đụng focus — dùng khi đổi công cụ/undo).
    fn commit_text_inner(&mut self, cx: &mut App) {
        let Some(id) = self.state.editing_text_id else {
            return;
        };
        let value = self
            .text_input
            .as_ref()
            .map(|i| i.read(cx).value().to_string())
            .unwrap_or_else(|| self.text_backup.clone());
        self.state.editing_text_id = None;
        self.text_input = None;
        self.text_sub = None;
        if value.trim().is_empty() && (self.text_is_new || self.text_backup.trim().is_empty()) {
            self.state.remove_annotation(id);
        } else if let Some(ann) = self.state.annotation_mut(id) {
            match &mut ann.kind {
                AnnotationKind::Text { text, .. } => *text = value,
                AnnotationKind::SpeechBubble { text, .. } => *text = value,
                _ => {}
            }
            // Giữ chọn bong bóng/chữ vừa chốt để kéo, kéo đuôi, đổi cỡ ngay.
            self.state.selected_ann_id = Some(id);
        }
        self.text_is_new = false;
        self.text_backup.clear();
    }

    fn commit_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_text_inner(cx);
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn cancel_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.state.editing_text_id else {
            return;
        };
        self.state.editing_text_id = None;
        self.text_input = None;
        self.text_sub = None;
        if self.text_is_new {
            self.state.remove_annotation(id);
        } else if let Some(ann) = self.state.annotation_mut(id) {
            match &mut ann.kind {
                AnnotationKind::Text { text, .. } => text.clone_from(&self.text_backup),
                AnnotationKind::SpeechBubble { text, .. } => {
                    text.clone_from(&self.text_backup)
                }
                _ => {}
            }
        }
        self.text_is_new = false;
        self.text_backup.clear();
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// Esc khi đang sửa chữ: huỷ sửa và khôi phục chữ cũ. Trả lời đã xử lý.
    fn handle_escape_intercept(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.ocr_popup.is_open() {
            // Esc đóng CHỈ popup OCR (kể khi focus nằm trong Textarea của
            // popup), không đóng cửa sổ chụp.
            self.ocr_popup.close();
            self.ocr_seq = self.ocr_seq.wrapping_add(1);
            self.state.ocr_busy = false;
            window.focus(&self.focus_handle, cx);
            cx.notify();
            return true;
        }
        if self.state.editing_text_id.is_some() {
            self.cancel_text(window, cx);
            true
        } else {
            false
        }
    }

    // -- Toolbar API (toolbar.rs gọi qua Entity) -----------------------------

    pub fn set_tool(&mut self, tool: DrawTool, cx: &mut Context<Self>) {
        if self.state.editing_text_id.is_some() {
            self.commit_text_inner(cx);
        }
        self.state.set_tool(tool);
        cx.notify();
    }

    pub fn undo(&mut self, cx: &mut Context<Self>) {
        if self.state.editing_text_id.is_some() {
            self.commit_text_inner(cx);
        }
        self.state.undo();
        cx.notify();
    }

    pub fn redo(&mut self, cx: &mut Context<Self>) {
        if self.state.editing_text_id.is_some() {
            self.commit_text_inner(cx);
        }
        self.state.redo();
        cx.notify();
    }

    pub fn clear_all(&mut self, cx: &mut Context<Self>) {
        if self.state.editing_text_id.is_some() {
            self.commit_text_inner(cx);
        }
        self.state.clear_annotations();
        cx.notify();
    }

    pub fn set_color(&mut self, rgb: u32, cx: &mut Context<Self>) {
        if self.state.selected_ann_id.is_some() {
            self.state.snapshot();
        }
        self.state.set_color(rgb);
        cx.notify();
    }

    pub fn set_size_level(&mut self, level: u8, cx: &mut Context<Self>) {
        if self.state.selected_ann_id.is_some() {
            self.state.snapshot();
        }
        self.state.set_size_level(level);
        cx.notify();
    }

    pub fn set_blur_mode(&mut self, mode: BlurMode, cx: &mut Context<Self>) {
        self.state.blur_mode = mode;
        if let Some(id) = self.state.selected_ann_id {
            let is_blur = matches!(
                self.state.annotation(id).map(|a| &a.kind),
                Some(AnnotationKind::Blur { .. })
            );
            if is_blur {
                self.state.snapshot();
                if let Some(ann) = self.state.annotation_mut(id) {
                    if let AnnotationKind::Blur { mode: m, .. } = &mut ann.kind {
                        *m = mode;
                    }
                }
            }
        }
        cx.notify();
    }

    pub fn set_blur_strength(&mut self, strength: u8, cx: &mut Context<Self>) {
        self.state.blur_strength = strength.min(2);
        if let Some(id) = self.state.selected_ann_id {
            let is_blur = matches!(
                self.state.annotation(id).map(|a| &a.kind),
                Some(AnnotationKind::Blur { .. })
            );
            if is_blur {
                self.state.snapshot();
                if let Some(ann) = self.state.annotation_mut(id) {
                    if let AnnotationKind::Blur { strength: s, .. } = &mut ann.kind {
                        *s = strength.min(2);
                    }
                }
            }
        }
        cx.notify();
    }

    pub fn set_bubble_style(&mut self, style: BubbleStyle, cx: &mut Context<Self>) {
        self.state.bubble_style = style;
        if let Some(id) = self.state.selected_ann_id {
            let is_bubble = matches!(
                self.state.annotation(id).map(|a| &a.kind),
                Some(AnnotationKind::SpeechBubble { .. })
            );
            if is_bubble {
                self.state.snapshot();
                if let Some(ann) = self.state.annotation_mut(id) {
                    if let AnnotationKind::SpeechBubble { style: s, .. } = &mut ann.kind {
                        *s = style;
                    }
                }
            }
        }
        cx.notify();
    }

    pub fn reset_step(&mut self, cx: &mut Context<Self>) {
        self.state.reset_step_counter();
        cx.notify();
    }

    /// Nút OCR góc trên-phải: mở popup và chạy OCR thật (đặt cờ chờ, render
    /// tiêu thụ để có Window dựng Textarea). Bấm lại khi popup đang mở thì
    /// đóng popup (toggle).
    pub fn trigger_ocr(&mut self, cx: &mut Context<Self>) {
        if !self.store.read(cx).shell_settings.ocr_enabled {
            return;
        }
        if self.state.selection.is_none() {
            return;
        }
        if self.ocr_popup.is_open() {
            self.ocr_popup.close();
            self.ocr_seq = self.ocr_seq.wrapping_add(1);
            self.state.ocr_busy = false;
            cx.notify();
            return;
        }
        if self.state.ocr_busy {
            return;
        }
        self.ocr_pending_run = true;
        cx.notify();
    }

    /// Chạy OCR thật trên đúng vùng chọn hiện tại: cắt vùng trên
    /// `spawn_bg` + `spawn_blocking`, nhận diện bằng `ocr::recognize_rgba_with_lang`,
    /// mở popup dùng chung; thiếu mô hình thì mở trạng thái NeedsDownload
    /// và tự chạy ngay khi tải xong (render theo dõi `ocr_model_rev`).
    fn start_screenshot_ocr(&mut self, cx: &mut Context<Self>) {
        let Some(sel) = self.state.selection else {
            return;
        };
        let sel = sel.clamped(self.state.img_w, self.state.img_h);
        if sel.w < 1.0 || sel.h < 1.0 {
            return;
        }
        // Gói cụ thể chưa cài -> mở NeedsDownload đúng gói đó và chờ tải
        // xong tự quét lại (pending_download_pack + waiting_model_download).
        if let ocr::OcrLangChoice::Pack(p) = self.ocr_popup.lang_choice {
            if !ocr::is_pack_installed(p) {
                self.state.ocr_busy = false;
                self.ocr_popup.pending_download_pack = Some(p);
                self.ocr_popup.set_needs_download(p.download_size_mb());
                cx.notify();
                return;
            }
        }
        match ocr::capability() {
            OcrCapability::NeedsModelDownload { size_mb } => {
                self.state.ocr_busy = false;
                self.ocr_popup.set_needs_download(size_mb);
                cx.notify();
            }
            OcrCapability::Unsupported(msg) => {
                self.state.ocr_busy = false;
                self.ocr_popup.set_error(msg);
                cx.notify();
            }
            OcrCapability::Ready { .. } => {
                self.state.ocr_busy = true;
                self.ocr_popup.set_loading();
                self.ocr_seq = self.ocr_seq.wrapping_add(1);
                let seq = self.ocr_seq;
                let screen = self.session.screen.clone();
                let (bx, by, bw, bh) = sel.to_u32_bounds(screen.width, screen.height);
                if bw == 0 || bh == 0 {
                    self.state.ocr_busy = false;
                    self.ocr_popup.set_error(
                        t(
                            self.store.read(cx).lang(),
                            "Vùng chọn quá nhỏ để đọc chữ",
                            "Selection is too small for OCR",
                        )
                        .to_string(),
                    );
                    cx.notify();
                    return;
                }
                let ocr_choice = self.ocr_popup.lang_choice;
                let bg_handle = crate::app::spawn_bg(async move {
                    let cropped = tokio::task::spawn_blocking(move || {
                        image::imageops::crop_imm(&screen.rgba, bx, by, bw, bh).to_image()
                    })
                    .await;
                    match cropped {
                        Ok(rgba) => ocr::recognize_rgba_with_lang(rgba, ocr_choice).await,
                        Err(e) => Err(format!("Tác vụ cắt vùng chọn bị gián đoạn: {e}")),
                    }
                });
                cx.spawn(async move |weak, cx| {
                    let result = match bg_handle.await {
                        Ok(r) => r,
                        Err(e) => Err(format!("Tác vụ đọc chữ bị gián đoạn: {e}")),
                    };
                    let _ = weak.update(cx, |this, cx| {
                        if seq == this.ocr_seq && !this.finished {
                            this.state.ocr_busy = false;
                            match result {
                                Ok(res) => this.ocr_popup.set_ready(res),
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

    // -- Kết thúc phiên ------------------------------------------------------

    /// Đóng cửa sổ, giải phóng VRAM nền và khôi phục cửa sổ Zalux nếu phiên
    /// chụp ở chế độ ẩn. Idempotent qua cờ `finished`.
    pub fn cancel_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_and_cleanup(window, cx);
    }

    fn close_and_cleanup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.ocr_popup.close();
        self.ocr_seq = self.ocr_seq.wrapping_add(1);
        self.state.ocr_busy = false;
        self.state.editing_text_id = None;
        self.text_input = None;
        self.text_sub = None;
        if let Some(img) = self.bg_image.take() {
            let _ = window.drop_image(img);
        }
        for (_, (_, img)) in self.blur_cache.drain() {
            let _ = window.drop_image(img);
        }
        crate::app::screenshot_actions::close_screenshot_session(self.store.clone(), cx);
        window.remove_window();
    }

    /// Đóng ngay cửa sổ phủ toàn màn hình rồi xuất ảnh đã rasterize ở nền
    /// theo `action` (tránh giữ bề mặt fullscreen trên Wayland trong lúc xuất/lưu).
    pub fn finish_action(&mut self, action: FinishAction, window: &mut Window, cx: &mut Context<Self>) {
        if self.finished || self.finishing {
            return;
        }
        if self.state.editing_text_id.is_some() {
            self.commit_text_inner(cx);
        }
        self.finishing = true;
        self.finished = true;
        self.ocr_popup.close();
        self.ocr_seq = self.ocr_seq.wrapping_add(1);
        self.state.ocr_busy = false;
        self.state.editing_text_id = None;
        self.text_input = None;
        self.text_sub = None;
        if let Some(img) = self.bg_image.take() {
            let _ = window.drop_image(img);
        }
        for (_, (_, img)) in self.blur_cache.drain() {
            let _ = window.drop_image(img);
        }
        let crop = self.state.selection.unwrap_or(CropRect {
            x: 0.0,
            y: 0.0,
            w: self.state.img_w,
            h: self.state.img_h,
        });
        let anns = self.state.annotations.clone();
        let screen = self.session.screen.clone();
        let scale = screen.scale_factor.max(1.0);
        let expected_session_gen = self.session.session_gen;
        let target_thread_id = self.session.target_thread_id.clone();
        let store = self.store.clone();
        // Gỡ cửa sổ fullscreen và khôi phục Zalux (nếu ẩn) ngay lập tức trước
        // khi chạy rasterize/hộp thoại lưu ở nền.
        crate::app::screenshot_actions::close_screenshot_session(store.clone(), cx);
        window.remove_window();
        cx.spawn(async move |_weak, cx| {
            let raster = crate::app::spawn_bg(async move {
                tokio::task::spawn_blocking(move || {
                    crate::app::screenshot_raster::rasterize_selection(
                        &screen.rgba,
                        crop,
                        &anns,
                        scale,
                    )
                })
                .await
            })
            .await;
            cx.update(|cx| match raster {
                Ok(Ok(img)) => match action {
                    FinishAction::Save => {
                        crate::app::screenshot_actions::save_screenshot_png(
                            store.clone(),
                            img,
                            cx,
                        );
                    }
                    FinishAction::Copy => {
                        crate::app::screenshot_actions::copy_screenshot_to_clipboard(
                            store.clone(),
                            img,
                            cx,
                        );
                    }
                    FinishAction::Attach => {
                        crate::app::screenshot_actions::complete_screenshot_send_or_attach(
                            store.clone(),
                            img,
                            false,
                            expected_session_gen,
                            target_thread_id.clone(),
                            cx,
                        );
                    }
                    FinishAction::Send => {
                        crate::app::screenshot_actions::complete_screenshot_send_or_attach(
                            store.clone(),
                            img,
                            true,
                            expected_session_gen,
                            target_thread_id.clone(),
                            cx,
                        );
                    }
                },
                Ok(Err(join_err)) => {
                    let lang = store.read(cx).lang();
                    store.update(cx, |s, cx| {
                        s.show_toast(
                            t(lang, "Không xuất được ảnh chụp.", "Could not export screenshot.")
                                .to_string(),
                            true,
                            cx,
                        );
                    });
                    let _ = join_err;
                }
                Err(_) => {
                    let lang = store.read(cx).lang();
                    store.update(cx, |s, cx| {
                        s.show_toast(
                            t(lang, "Tác vụ xuất ảnh bị huỷ.", "Screenshot export was cancelled.")
                                .to_string(),
                            true,
                            cx,
                        );
                    });
                }
            });
        })
        .detach();
    }

    fn show_chip(&mut self, msg: String, cx: &mut Context<Self>) {
        self.chip_seq = self.chip_seq.wrapping_add(1);
        let seq = self.chip_seq;
        self.chip = Some((msg, seq));
        cx.notify();
        cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1400))
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.chip_seq == seq {
                    this.chip = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    // -- Chuột ---------------------------------------------------------------

    fn on_mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.finished {
            return;
        }
        let (vp_w, vp_h) = Self::vp_dims(window);
        let lp = Self::log_pos(ev.position);
        let (ix, iy) = self.img_pos(lp, vp_w, vp_h);
        self.hover_log = Some(lp);
        self.state.cursor_img = (ix, iy);

        // Đang sửa chữ: click ra ngoài ô nhập (ô nhập tự chặn lan truyền)
        // thì chốt chữ rồi dừng — một nhịp một hành động.
        if self.state.editing_text_id.is_some() {
            self.commit_text(window, cx);
            return;
        }

        let shift = ev.modifiers.shift;
        let _ = shift;
        let tol = self.tol_img(vp_w, vp_h);

        if self.state.selection.is_none() {
            self.drag = Some(Drag::CreateSelection {
                start_img: (ix, iy),
                start_log: lp,
            });
            self.state.draft_selection = Some(CropRect { x: ix, y: iy, w: 0.0, h: 0.0 });
            cx.notify();
            return;
        }

        if let Some(handle) = self.state.hit_handle(ix, iy, tol) {
            self.drag = Some(Drag::Resize { handle, start_log: lp });
            cx.notify();
            return;
        }

        match self.state.tool {
            DrawTool::Select => {
                if ev.click_count >= 2 {
                    if let Some(id) = self.state.hit_test(ix, iy, tol) {
                        let editable = matches!(
                            self.state.annotation(id).map(|a| &a.kind),
                            Some(AnnotationKind::Text { .. })
                                | Some(AnnotationKind::SpeechBubble { .. })
                        );
                        if editable {
                            self.open_edit_text(id, false, window, cx);
                            return;
                        }
                    }
                }
                if let Some(id) = self.state.hit_test_bubble_resize(ix, iy, tol) {
                    self.state.snapshot();
                    self.drag = Some(Drag::ResizeBubble { id });
                    cx.notify();
                    return;
                }
                if let Some(id) = self.state.hit_test_tail(ix, iy, tol) {
                    self.state.snapshot();
                    self.state.selected_ann_id = Some(id);
                    self.drag = Some(Drag::MoveTail { id });
                    cx.notify();
                    return;
                }
                if let Some(id) = self.state.hit_test(ix, iy, tol) {
                    self.state.snapshot();
                    self.state.selected_ann_id = Some(id);
                    if let Some(orig) = self.state.annotation(id).cloned() {
                        self.drag = Some(Drag::MoveAnn {
                            id,
                            start_img: (ix, iy),
                            orig,
                        });
                    }
                    cx.notify();
                    return;
                }
                self.state.selected_ann_id = None;
                let sel = self.state.selection.unwrap_or(CropRect { x: 0.0, y: 0.0, w: 0.0, h: 0.0 });
                let inside = ix >= sel.x && ix <= sel.x + sel.w && iy >= sel.y && iy <= sel.y + sel.h;
                if inside {
                    self.drag = Some(Drag::MoveSelection {
                        start_img: (ix, iy),
                        orig: sel,
                    });
                } else {
                    self.state.selection = None;
                    self.drag = Some(Drag::CreateSelection {
                        start_img: (ix, iy),
                        start_log: lp,
                    });
                    self.state.draft_selection = Some(CropRect { x: ix, y: iy, w: 0.0, h: 0.0 });
                }
                cx.notify();
            }
            DrawTool::Rect | DrawTool::Ellipse | DrawTool::Arrow | DrawTool::Line | DrawTool::Blur => {
                self.state.snapshot();
                self.state.selected_ann_id = None;
                let kind = match self.state.tool {
                    DrawTool::Rect => AnnotationKind::Rect { x1: ix, y1: iy, x2: ix, y2: iy },
                    DrawTool::Ellipse => AnnotationKind::Ellipse { x1: ix, y1: iy, x2: ix, y2: iy },
                    DrawTool::Arrow => AnnotationKind::Arrow { x1: ix, y1: iy, x2: ix, y2: iy },
                    DrawTool::Line => AnnotationKind::Line { x1: ix, y1: iy, x2: ix, y2: iy },
                    _ => AnnotationKind::Blur {
                        x1: ix,
                        y1: iy,
                        x2: ix,
                        y2: iy,
                        mode: self.state.blur_mode,
                        strength: self.state.blur_strength,
                    },
                };
                self.state.draft = Some(Annotation {
                    id: 0,
                    color_rgb: self.state.current_color,
                    size_level: self.state.size_level,
                    kind,
                });
                self.drag = Some(Drag::DrawShape { start_img: (ix, iy) });
                cx.notify();
            }
            DrawTool::Pen | DrawTool::Highlighter => {
                self.state.snapshot();
                self.state.selected_ann_id = None;
                let kind = if self.state.tool == DrawTool::Pen {
                    AnnotationKind::Pen { points: vec![(ix, iy)] }
                } else {
                    AnnotationKind::Highlighter { points: vec![(ix, iy)] }
                };
                self.state.draft = Some(Annotation {
                    id: 0,
                    color_rgb: self.state.current_color,
                    size_level: self.state.size_level,
                    kind,
                });
                self.drag = Some(Drag::DrawFree);
                cx.notify();
            }
            DrawTool::Text | DrawTool::SpeechBubble => {
                // Trúng annotation sẵn có thì sửa/kéo/resize trực tiếp
                // ngay; CHỈ click vùng trống mới tạo annotation mới.
                if ev.click_count >= 2 {
                    if let Some(id) = self.state.hit_test(ix, iy, tol) {
                        let editable = matches!(
                            self.state.annotation(id).map(|a| &a.kind),
                            Some(AnnotationKind::Text { .. })
                                | Some(AnnotationKind::SpeechBubble { .. })
                        );
                        if editable {
                            self.open_edit_text(id, false, window, cx);
                            return;
                        }
                    }
                }
                if let Some(id) = self.state.hit_test_bubble_resize(ix, iy, tol) {
                    self.state.snapshot();
                    self.drag = Some(Drag::ResizeBubble { id });
                    cx.notify();
                    return;
                }
                if let Some(id) = self.state.hit_test_tail(ix, iy, tol) {
                    self.state.snapshot();
                    self.state.selected_ann_id = Some(id);
                    self.drag = Some(Drag::MoveTail { id });
                    cx.notify();
                    return;
                }
                if let Some(id) = self.state.hit_test(ix, iy, tol) {
                    let editable = matches!(
                        self.state.annotation(id).map(|a| &a.kind),
                        Some(AnnotationKind::Text { .. })
                            | Some(AnnotationKind::SpeechBubble { .. })
                    );
                    if editable {
                        self.state.snapshot();
                        self.state.selected_ann_id = Some(id);
                        if let Some(orig) = self.state.annotation(id).cloned() {
                            self.drag = Some(Drag::MoveAnn {
                                id,
                                start_img: (ix, iy),
                                orig,
                            });
                        }
                        cx.notify();
                        return;
                    }
                }
                if self.state.tool == DrawTool::Text {
                    let id = self.state.add_kind(AnnotationKind::Text {
                        x: ix,
                        y: iy,
                        text: String::new(),
                    });
                    // Mở ô nhập inline ngay tại điểm nhấn (IME tiếng Việt tức thì).
                    self.open_edit_text(id, true, window, cx);
                } else {
                    self.state.snapshot();
                    self.state.selected_ann_id = None;
                    let (_, _, rw, _) = self.state.image_rect(vp_w, vp_h);
                    let s = (self.state.img_w / rw.max(1.0)).max(0.25);
                    let bw = 210.0 * s;
                    let bh = 64.0 * s;
                    let bx = (ix + 10.0 * s).clamp(0.0, (self.state.img_w - bw).max(0.0));
                    let by = (iy - 78.0 * s).clamp(0.0, (self.state.img_h - bh).max(0.0));
                    let id = self.state.commit_kind(AnnotationKind::SpeechBubble {
                        x: bx,
                        y: by,
                        w: bw,
                        h: bh,
                        tail_x: ix,
                        tail_y: iy,
                        text: String::new(),
                        style: self.state.bubble_style,
                    });
                    self.drag = Some(Drag::BubbleDrag {
                        id,
                        start_img: (ix, iy),
                        start_log: lp,
                    });
                    cx.notify();
                }
            }
            DrawTool::StepNumber => {
                self.state.selected_ann_id = None;
                let id = self.state.add_step_number(ix, iy, None);
                self.drag = Some(Drag::NumberDrag {
                    id,
                    start_img: (ix, iy),
                    start_log: lp,
                });
                cx.notify();
            }
        }
    }

    fn on_mouse_move(&mut self, ev: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        let (vp_w, vp_h) = Self::vp_dims(window);
        let lp = Self::log_pos(ev.position);
        let (ix, iy) = self.img_pos(lp, vp_w, vp_h);
        self.hover_log = Some(lp);
        self.state.cursor_img = (ix, iy);
        let shift = ev.modifiers.shift;

        let Some(drag) = self.drag.clone() else {
            cx.notify();
            return;
        };
        match drag {
            Drag::CreateSelection { start_img, .. } => {
                self.state.draft_selection = Some(
                    CropRect {
                        x: start_img.0,
                        y: start_img.1,
                        w: ix - start_img.0,
                        h: iy - start_img.1,
                    }
                    .normalized()
                    .clamped(self.state.img_w, self.state.img_h),
                );
            }
            Drag::Resize { handle, .. } => {
                self.state.resize_selection(handle, ix, iy);
            }
            Drag::MoveSelection { start_img, orig } => {
                self.state.selection = Some(orig);
                self.state
                    .move_selection_by(ix - start_img.0, iy - start_img.1);
            }
            Drag::MoveAnn { id, start_img, orig } => {
                if let Some(ann) = self.state.annotation_mut(id) {
                    *ann = orig.clone();
                }
                self.state
                    .move_annotation_by(id, ix - start_img.0, iy - start_img.1);
            }
            Drag::MoveTail { id } => {
                self.state.set_annotation_tail(id, ix, iy);
            }
            Drag::ResizeBubble { id } => {
                let (_, _, rw, _) = self.state.image_rect(vp_w, vp_h);
                let s = (self.state.img_w / rw.max(1.0)).max(0.25);
                self.state.resize_bubble(id, ix, iy, 84.0 * s, 40.0 * s);
            }
            Drag::DrawShape { start_img } => {
                let (ex, ey) = match self.state.tool {
                    DrawTool::Rect | DrawTool::Ellipse if shift => {
                        state::lock_square(start_img.0, start_img.1, ix, iy)
                    }
                    DrawTool::Arrow | DrawTool::Line if shift => {
                        state::snap_endpoint_45(start_img.0, start_img.1, ix, iy)
                    }
                    _ => (ix, iy),
                };
                if let Some(draft) = self.state.draft.as_mut() {
                    match &mut draft.kind {
                        AnnotationKind::Rect { x2, y2, .. }
                        | AnnotationKind::Ellipse { x2, y2, .. }
                        | AnnotationKind::Arrow { x2, y2, .. }
                        | AnnotationKind::Line { x2, y2, .. }
                        | AnnotationKind::Blur { x2, y2, .. } => {
                            *x2 = ex;
                            *y2 = ey;
                        }
                        _ => {}
                    }
                }
            }
            Drag::DrawFree => {
                if let Some(draft) = self.state.draft.as_mut() {
                    let points = match &mut draft.kind {
                        AnnotationKind::Pen { points } => Some(points),
                        AnnotationKind::Highlighter { points } => Some(points),
                        _ => None,
                    };
                    if let Some(points) = points {
                        let far = points
                            .last()
                            .map(|p| (p.0 - ix).powi(2) + (p.1 - iy).powi(2) > 2.25)
                            .unwrap_or(true);
                        if far {
                            points.push((ix, iy));
                        }
                    }
                }
            }
            Drag::BubbleDrag { id, start_img, start_log } => {
                let dist_log = (lp.0 - start_log.0).hypot(lp.1 - start_log.1);
                if dist_log > 16.0 {
                    let (img_w, img_h) = (self.state.img_w, self.state.img_h);
                    let (_, _, rw, _) = self.state.image_rect(vp_w, vp_h);
                    let s = (img_w / rw.max(1.0)).max(0.25);
                    let x0 = start_img.0.min(ix);
                    let y0 = start_img.1.min(iy);
                    let w = (ix - start_img.0).abs().max(70.0 * s);
                    let h = (iy - start_img.1).abs().max(40.0 * s);
                    if let Some(ann) = self.state.annotation_mut(id) {
                        if let AnnotationKind::SpeechBubble {
                            x,
                            y,
                            w: bw,
                            h: bh,
                            tail_x,
                            tail_y,
                            ..
                        } = &mut ann.kind
                        {
                            *x = x0.clamp(0.0, (img_w - w).max(0.0));
                            *y = y0.clamp(0.0, (img_h - h).max(0.0));
                            *bw = w;
                            *bh = h;
                            *tail_x = (*x + (w * 0.22).min(30.0 * s)).clamp(0.0, img_w);
                            *tail_y = (*y + h + 26.0 * s).min(img_h);
                        }
                    }
                }
            }
            Drag::NumberDrag { id, start_log, .. } => {
                let dist_log = (lp.0 - start_log.0).hypot(lp.1 - start_log.1);
                if dist_log > 14.0 {
                    self.state.set_annotation_tail(id, ix, iy);
                }
            }
        }
        cx.notify();
    }

    fn on_mouse_up(&mut self, ev: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        let _ = ev;
        self.finalize_drag(window, cx);
    }

    fn finalize_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(drag) = self.drag.take() else {
            return;
        };
        let (vp_w, vp_h) = Self::vp_dims(window);
        let lp = self.hover_log.unwrap_or(self.state.cursor_img);
        match drag {
            Drag::CreateSelection { start_log, .. } => {
                let dist = (lp.0 - start_log.0).abs().max((lp.1 - start_log.1).abs());
                if dist < 4.0 {
                    self.state.select_all();
                } else if let Some(d) = self.state.draft_selection.take() {
                    self.state.selection = Some(d);
                }
                self.state.draft_selection = None;
            }
            Drag::DrawShape { .. } | Drag::DrawFree => {
                if let Some(draft) = self.state.draft.take() {
                    let valid = match &draft.kind {
                        AnnotationKind::Rect { x1, y1, x2, y2 }
                        | AnnotationKind::Ellipse { x1, y1, x2, y2 } => {
                            (x2 - x1).abs() >= 4.0 && (y2 - y1).abs() >= 4.0
                        }
                        AnnotationKind::Arrow { x1, y1, x2, y2 }
                        | AnnotationKind::Line { x1, y1, x2, y2 } => {
                            ((x2 - x1).powi(2) + (y2 - y1).powi(2)).sqrt() >= 6.0
                        }
                        AnnotationKind::Pen { points } | AnnotationKind::Highlighter { points } => {
                            points.len() >= 2
                        }
                        AnnotationKind::Blur { x1, y1, x2, y2, .. } => {
                            (x2 - x1).abs() >= 6.0 && (y2 - y1).abs() >= 6.0
                        }
                        _ => true,
                    };
                    if valid {
                        self.state.commit_kind(draft.kind);
                    }
                }
            }
            Drag::BubbleDrag { id, .. } => {
                self.open_edit_text(id, true, window, cx);
            }
            Drag::NumberDrag { id, start_log, .. } => {
                let dist = (lp.0 - start_log.0).hypot(lp.1 - start_log.1);
                if dist <= 14.0 {
                    if let Some(ann) = self.state.annotation_mut(id) {
                        if let AnnotationKind::StepNumber { tail, .. } = &mut ann.kind {
                            *tail = None;
                        }
                    }
                }
            }
            _ => {}
        }
        let _ = (vp_w, vp_h);
        cx.notify();
    }

    fn on_scroll(&mut self, ev: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.editing_text_id.is_some() {
            return;
        }
        let dy = match ev.delta {
            ScrollDelta::Lines(p) => p.y,
            ScrollDelta::Pixels(p) => f32::from(p.y),
        };
        if dy.abs() < f32::EPSILON {
            return;
        }
        let (vp_w, vp_h) = Self::vp_dims(window);
        let ocr_enabled = self.store.read(cx).shell_settings.ocr_enabled;
        if let Some(lp) = self.hover_log {
            if self.point_in_toolbar_rects(lp, vp_w, vp_h, ocr_enabled) {
                return;
            }
        }
        self.state.on_loupe_scroll(dy > 0.0);
        cx.notify();
    }

    // -- Bàn phím ------------------------------------------------------------

    fn on_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.finished || self.state.editing_text_id.is_some() {
            return;
        }
        if self.ocr_popup.is_open() {
            if ev.keystroke.key.eq_ignore_ascii_case("escape") {
                self.ocr_popup.close();
                self.ocr_seq = self.ocr_seq.wrapping_add(1);
                self.state.ocr_busy = false;
                window.focus(&self.focus_handle, cx);
                cx.stop_propagation();
                cx.notify();
            }
            return;
        }
        let key = ev.keystroke.key.clone();
        let lower = key.to_ascii_lowercase();
        let mods = ev.keystroke.modifiers;
        let ctrl = mods.control || mods.platform;
        let shift = mods.shift;

        // Phím mũi tên: dịch 1px (Shift = 10px; Ctrl/Cmd = đổi cỡ 1px).
        let arrow: Option<(f32, f32)> = match lower.as_str() {
            "up" => Some((0.0, -1.0)),
            "down" => Some((0.0, 1.0)),
            "left" => Some((-1.0, 0.0)),
            "right" => Some((1.0, 0.0)),
            _ => None,
        };
        if let Some((ux, uy)) = arrow {
            let step = if shift { 10.0 } else { 1.0 };
            self.state.nudge(ux * step, uy * step, ctrl);
            cx.stop_propagation();
            cx.notify();
            return;
        }

        if lower == "escape" {
            if self.ocr_popup.is_open() {
                // Esc đóng CHỈ popup OCR, không đóng cửa sổ chụp.
                self.ocr_popup.close();
                self.ocr_seq = self.ocr_seq.wrapping_add(1);
                self.state.ocr_busy = false;
                window.focus(&self.focus_handle, cx);
                cx.stop_propagation();
                cx.notify();
            } else if self.state.selected_ann_id.is_some() {
                self.state.selected_ann_id = None;
                cx.stop_propagation();
                cx.notify();
            } else {
                cx.stop_propagation();
                self.cancel_close(window, cx);
            }
            return;
        }

        if ctrl {
            let handled = match lower.as_str() {
                "z" if shift => {
                    self.state.redo();
                    true
                }
                "z" => {
                    self.state.undo();
                    true
                }
                "y" => {
                    self.state.redo();
                    true
                }
                "a" => {
                    self.state.select_all();
                    true
                }
                "c" => {
                    self.finish_action(FinishAction::Copy, window, cx);
                    true
                }
                "s" => {
                    self.finish_action(FinishAction::Save, window, cx);
                    true
                }
                _ => false,
            };
            if handled {
                cx.stop_propagation();
                cx.notify();
            }
            return;
        }

        if lower == "delete" || lower == "backspace" {
            if self.state.delete_selected() {
                cx.stop_propagation();
                cx.notify();
            }
            return;
        }

        if lower == "enter" {
            let send_now = self.store.read(cx).shell_settings.screenshot_default_send;
            cx.stop_propagation();
            if send_now {
                self.finish_action(FinishAction::Send, window, cx);
            } else {
                self.finish_action(FinishAction::Attach, window, cx);
            }
            return;
        }

        if key.chars().count() == 1 && !mods.alt {
            let ch = key.chars().next().unwrap_or(' ');
            if ch.eq_ignore_ascii_case(&'c') && !ctrl && !mods.platform && !mods.control {
                // Chép mã màu #RRGGBB dưới con trỏ (chỉ phím C trần).
                let (rgb, _, _) = canvas::pixel_hex(
                    &self.session.screen.rgba,
                    self.state.cursor_img.0,
                    self.state.cursor_img.1,
                );
                let hex_str = format!("#{rgb:06X}");
                let hex_bg = hex_str.clone();
                drop(crate::app::spawn_bg(async move {
                    let txt = hex_bg;
                    tokio::task::spawn_blocking(move || {
                        crate::app::copy_to_clipboard(&txt);
                    })
                    .await
                }));
                self.show_chip(hex_str, cx);
                cx.stop_propagation();
                return;
            }
            if let Some(tool) = DrawTool::from_shortcut(ch) {
                self.state.set_tool(tool);
                cx.stop_propagation();
                cx.notify();
            }
        }
    }

    // -- Render ---------------------------------------------------------------

    fn inline_text_element(&self, vp_w: f32, vp_h: f32, pal: crate::ui::theme::Palette) -> Option<AnyElement> {
        let id = self.state.editing_text_id?;
        let input = self.text_input.clone()?;
        let ann = self.state.annotation(id)?;
        let (ox, oy, rw, rh) = self.state.image_rect(vp_w, vp_h);
        let rx = rw / self.state.img_w.max(1.0);
        let ry = rh / self.state.img_h.max(1.0);
        match &ann.kind {
            AnnotationKind::SpeechBubble { x, y, w, h, style, .. } => {
                let pad = 10.0 * rx;
                let fs = font_size(ann.size_level) * rx;
                let (_, _, ink) = canvas::bubble_colors(*style, ann.color_rgb);
                Some(
                    div()
                        .absolute()
                        .left(px(ox + x * rx + pad))
                        .top(px(oy + y * ry + pad))
                        .w(px((w * rx - pad * 2.0).max(40.0)))
                        .h(px((h * ry - pad * 2.0).max(24.0)))
                        .bg(gpui::transparent_black())
                        .occlude()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            Textarea::new(&input)
                                .appearance(false)
                                .bordered(false)
                                .w_full()
                                .h_full()
                                .bg(gpui::transparent_black())
                                .text_color(ink)
                                .text_size(px(fs))
                                .font_weight(FontWeight::SEMIBOLD),
                        )
                        .into_any_element(),
                )
            }
            AnnotationKind::Text { x, y, .. } => {
                let fs = font_size(ann.size_level) * rx;
                let w_log = 280.0f32;
                let lx = (ox + x * rx).clamp(4.0, (vp_w - w_log - 4.0).max(4.0));
                let ly = (oy + y * ry).clamp(4.0, (vp_h - 46.0).max(4.0));
                Some(
                    div()
                        .absolute()
                        .left(px(lx))
                        .top(px(ly))
                        .w(px(w_log))
                        .bg(hexa(0x000000, 0.22))
                        .border_1()
                        .border_color(pal.accent_border)
                        .rounded(px(4.0))
                        .occlude()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            Textarea::new(&input)
                                .appearance(false)
                                .bordered(false)
                                .w_full()
                                .bg(gpui::transparent_black())
                                .text_color(hex(ann.color_rgb))
                                .text_size(px(fs))
                                .font_weight(FontWeight::BOLD),
                        )
                        .into_any_element(),
                )
            }
            _ => None,
        }
    }

    /// Ảnh xem trước Blur/Mosaic cho canvas (cache theo annotation + vùng).
    fn blur_preview_elements(
        &mut self,
        vp_w: f32,
        vp_h: f32,
    ) -> Vec<AnyElement> {
        let (ox, oy, rw, rh) = self.state.image_rect(vp_w, vp_h);
        let rx = rw / self.state.img_w.max(1.0);
        let ry = rh / self.state.img_h.max(1.0);
        let scale = self.session.screen.scale_factor.max(1.0);
        let mut out: Vec<AnyElement> = Vec::new();
        let anns: Vec<Annotation> = self.state.annotations.clone();
        // Dọn cache preview của các vùng Blur đã xoá/undo để giải phóng VRAM ngay.
        let active_blur_ids: std::collections::HashSet<u64> = anns
            .iter()
            .filter(|a| matches!(a.kind, AnnotationKind::Blur { .. }))
            .map(|a| a.id)
            .collect();
        self.blur_cache.retain(|id, (_, img)| {
            if active_blur_ids.contains(id) {
                true
            } else {
                media_cache::queue_drop_image(img.clone());
                false
            }
        });
        for ann in &anns {
            let AnnotationKind::Blur { x1, y1, x2, y2, mode, strength } = &ann.kind else {
                continue;
            };
            let rect = CropRect {
                x: (*x1).min(*x2),
                y: (*y1).min(*y2),
                w: (*x2 - *x1).abs(),
                h: (*y2 - *y1).abs(),
            };
            let key = format!(
                "{mode:?}:{strength}:{:.1},{:.1},{:.1},{:.1}:{}",
                rect.x, rect.y, rect.w, rect.h, scale
            );
            let cached = match self.blur_cache.get(&ann.id) {
                Some((k, img)) if *k == key => Some(img.clone()),
                _ => {
                    let computed = crate::app::screenshot_raster::compute_blur_preview_rgba(
                        &self.session.screen.rgba,
                        rect,
                        *mode,
                        *strength,
                        scale,
                    )
                    .and_then(|sub| {
                        let (w, h) = sub.dimensions();
                        media_cache::render_image_from_rgba(w, h, sub.into_raw())
                    });
                    match computed {
                        Some(img) => {
                            if let Some((_, old)) = self.blur_cache.insert(ann.id, (key, img.clone())) {
                                media_cache::queue_drop_image(old);
                            }
                            Some(img)
                        }
                        None => None,
                    }
                }
            };
            if let Some(preview_img) = cached {
                out.push(
                    div()
                        .absolute()
                        .left(px(ox + rect.x * rx))
                        .top(px(oy + rect.y * ry))
                        .child(
                            img(ImageSource::Render(preview_img))
                                .w(px(rect.w * rx))
                                .h(px(rect.h * ry))
                                .object_fit(ObjectFit::Fill),
                        )
                        .into_any_element(),
                );
            }
        }
        out
    }
}

impl Render for ScreenshotEditorView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let _ = media_cache::flush_dropped_images_in_window(window, cx);
        if !self.focused_once {
            self.focused_once = true;
            window.focus(&self.focus_handle, cx);
        }
        let (lang, pal, default_send, show_loupe_pref, ocr_rev, ocr_enabled) = {
            let s = self.store.read(cx);
            (
                s.lang(),
                palette(&s.shell_settings.theme),
                s.shell_settings.screenshot_default_send,
                s.shell_settings.screenshot_show_loupe,
                s.ocr_model_rev,
                s.shell_settings.ocr_enabled,
            )
        };
        if !ocr_enabled
            && (self.ocr_popup.is_open() || self.ocr_pending_run || self.state.ocr_busy)
        {
            self.ocr_popup.close();
            self.ocr_seq = self.ocr_seq.wrapping_add(1);
            self.ocr_pending_run = false;
            self.state.ocr_busy = false;
        }
        let (vp_w, vp_h) = Self::vp_dims(window);
        let view_entity = cx.entity().clone();

        // Tự chạy OCR ngay khi tải mô hình xong trong lúc popup đang chờ,
        // và tiêu thụ yêu cầu mở OCR từ nút góc trên-phải / nút Thử lại.
        if ocr_rev != self.ocr_last_model_rev {
            let was_waiting = self.ocr_popup.waiting_model_download;
            let pending_pack = self
                .ocr_popup
                .pending_download_pack
                .unwrap_or(ocr::OcrLangPack::ViLatin);
            self.ocr_last_model_rev = ocr_rev;
            if was_waiting && ocr::is_pack_installed(pending_pack) {
                self.ocr_pending_run = true;
            }
        }
        if self.ocr_pending_run {
            self.ocr_pending_run = false;
            if self.state.selection.is_some() {
                self.start_screenshot_ocr(cx);
            }
        }

        let mut root = div()
            .id("screenshot-editor-root")
            .relative()
            .size_full()
            .overflow_hidden()
            .track_focus(&self.focus_handle)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    this.on_mouse_down(ev, window, cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                this.on_mouse_move(ev, window, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    this.on_mouse_up(ev, window, cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _ev: &MouseUpEvent, window, cx| {
                    this.finalize_drag(window, cx);
                }),
            )
            .on_mouse_exit({
                let v = view_entity.clone();
                move |_, _, cx| {
                    v.update(cx, |this, cx| {
                        this.hover_log = None;
                        cx.notify();
                    });
                }
            })
            .on_scroll(cx.listener(|this, ev: &ScrollEvent, window, cx| {
                this.on_scroll(ev, window, cx);
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                this.on_key_down(ev, window, cx);
            }))
            .bg(gpui::rgb(0x090b10));

        if self.state.selection.is_none() {
            root = root.cursor(gpui::CursorStyle::Crosshair);
        }

        // Nền ảnh chụp (preview GPU) trong khung contain giữ tỷ lệ.
        let (img_ox, img_oy, img_rw, img_rh) = self.state.image_rect(vp_w, vp_h);
        if let Some(bg) = self.bg_image.clone() {
            root = root.child(
                div()
                    .absolute()
                    .left(px(img_ox))
                    .top(px(img_oy))
                    .w(px(img_rw))
                    .h(px(img_rh))
                    .child(
                        img(ImageSource::Render(bg))
                            .w_full()
                            .h_full()
                            .object_fit(ObjectFit::Fill),
                    ),
            );
        }

        // Xem trước Blur/Mosaic trực tiếp trên overlay.
        for el in self.blur_preview_elements(vp_w, vp_h) {
            root = root.child(el);
        }

        // Lớp vector + bóng tối + tay cầm.
        root = root.child(canvas::build_canvas(&self.state, vp_w, vp_h, pal));

        // Nhãn chữ GPUI (Text/Bong bóng/Tem số).
        for el in canvas::annotation_labels(&self.state, vp_w, vp_h) {
            root = root.child(el);
        }

        // Ô nhập chữ inline tiếng Việt.
        if let Some(el) = self.inline_text_element(vp_w, vp_h, pal) {
            root = root.child(el);
        }

        // Badge kích thước vùng chọn trực tiếp (W × H px) ở góc trên-trái vùng chọn.
        if let Some(sel_img) = self.state.selection.or(self.state.draft_selection) {
            let sel_norm = sel_img.normalized();
            let (bw_i, bh_i) = (
                sel_norm.w.round().max(0.0) as u32,
                sel_norm.h.round().max(0.0) as u32,
            );
            if bw_i > 0 && bh_i > 0 {
                if let Some(sel_log) = self.state.visible_selection_log(vp_w, vp_h) {
                    let dim_x = sel_log.x.clamp(4.0, (vp_w - 110.0).max(4.0));
                    let dim_y = if sel_log.y >= 30.0 {
                        sel_log.y - 26.0
                    } else {
                        (sel_log.y + 6.0).clamp(4.0, (vp_h - 26.0).max(4.0))
                    };
                    root = root.child(
                        div()
                            .absolute()
                            .left(px(dim_x))
                            .top(px(dim_y))
                            .px(px(7.0))
                            .py(px(2.5))
                            .rounded(px(6.0))
                            .bg(pal.glass)
                            .border_1()
                            .border_color(pal.border_strong)
                            .shadow_sm()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text)
                            .child(format!("{bw_i} × {bh_i}")),
                    );
                }
            }
        }

        // Kính lúp pixel theo con trỏ (tôn trọng cài đặt `screenshot_show_loupe`,
        // ẩn khi đang sửa chữ/đang kéo nét vẽ/hover toolbar).
        let show_loupe = show_loupe_pref
            && self.state.editing_text_id.is_none()
            && self.hover_log.is_some()
            && matches!(self.drag, None | Some(Drag::CreateSelection { .. }))
            && !self
                .hover_log
                .map(|lp| self.point_in_toolbar_rects(lp, vp_w, vp_h, ocr_enabled))
                .unwrap_or(false);
        if show_loupe {
            if let Some(el) = canvas::build_loupe(
                &self.state,
                &self.session.screen.rgba,
                vp_w,
                vp_h,
                pal,
                lang,
            ) {
                root = root.child(el);
            }
        }

        // Hai cụm công cụ neo theo 2 góc phải vùng chọn.
        if self.state.selection.is_some() {
            if let Some((ox, oy)) = self.state.corner_anchor(
                Corner::TopRight,
                vp_w,
                vp_h,
                toolbar::OCR_W,
                toolbar::OCR_H,
            ) {
                if ocr_enabled {
                    root = root.child(
                        div()
                            .absolute()
                            .left(px(ox))
                            .top(px(oy))
                            .child(toolbar::render_ocr_pill(
                                view_entity.clone(),
                                pal,
                                lang,
                                self.state.ocr_busy,
                            )),
                    );
                }
                if ocr_enabled && self.ocr_popup.is_open() {
                    let pw = ocr_popup_width(vp_w);
                    let (pop_x, pop_y) = compute_ocr_popup_anchor(
                        ox + toolbar::OCR_W - pw,
                        oy + toolbar::OCR_H + 8.0,
                        pw,
                        OCR_POPUP_MAX_H,
                        vp_w,
                        vp_h,
                    );
                    root = root.child(
                        div()
                            .absolute()
                            .left(px(pop_x))
                            .top(px(pop_y))
                            .child(render_ocr_popup(
                                view_entity.clone(),
                                &mut self.ocr_popup,
                                self.store.clone(),
                                pal,
                                lang,
                                window,
                                cx,
                                vp_w,
                                false,
                                |this, cx| {
                                    this.ocr_popup.close();
                                    this.ocr_seq = this.ocr_seq.wrapping_add(1);
                                    this.state.ocr_busy = false;
                                    cx.notify();
                                },
                                |this, cx| {
                                    this.ocr_pending_run = true;
                                    cx.notify();
                                },
                                |this, window, cx| {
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
                                        s.show_toast(
                                            t(
                                                lang,
                                                "Đã chèn chữ vào ô chat",
                                                "Inserted text into chat",
                                            )
                                            .to_string(),
                                            false,
                                            cx,
                                        );
                                        cx.notify();
                                    });
                                    this.ocr_popup.close();
                                    this.ocr_seq = this.ocr_seq.wrapping_add(1);
                                    this.state.ocr_busy = false;
                                    this.cancel_close(window, cx);
                                },
                                |this, cx| {
                                    this.ocr_popup.show_bboxes =
                                        !this.ocr_popup.show_bboxes;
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
                                            this.state.ocr_busy = false;
                                            this.ocr_popup.pending_download_pack =
                                                Some(p);
                                            this.ocr_popup.set_needs_download(
                                                p.download_size_mb(),
                                            );
                                        }
                                        _ => {
                                            this.ocr_popup.pending_download_pack = None;
                                            this.ocr_pending_run = true;
                                        }
                                    }
                                    cx.notify();
                                },
                            )),
                    );
                }
            }
            let show_attr = toolbar::shows_attr_row(&self.state);
            let bar_h = toolbar::bottom_bar_height(show_attr);
            let bar_w = toolbar::BAR_W.min((vp_w - 8.0).max(10.0));
            if let Some((bx, by)) = self.state.corner_anchor(
                Corner::BottomRight,
                vp_w,
                vp_h,
                bar_w,
                bar_h,
            ) {
                root = root.child(
                    div()
                        .absolute()
                        .left(px(bx))
                        .top(px(by))
                        .child(toolbar::render_bottom_toolbar(
                            view_entity.clone(),
                            &self.state,
                            pal,
                            lang,
                            default_send,
                            cx,
                        )),
                );
            }
        } else {
            // Gợi ý nhanh trước khi kéo chọn vùng.
            root = root.child(
                div()
                    .absolute()
                    .left(px(12.0))
                    .bottom(px(12.0))
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(8.0))
                    .bg(pal.glass)
                    .border_1()
                    .border_color(pal.border_strong)
                    .shadow_lg()
                    .occlude()
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(pal.text2)
                            .child(
                                t(
                                    lang,
                                    "Kéo để chọn vùng · Esc huỷ · Ctrl/Cmd+A chọn toàn màn hình",
                                    "Drag to select a region · Esc cancels · Ctrl/Cmd+A selects all",
                                )
                                .to_string(),
                            ),
                    ),
            );
        }

        // Chip phản hồi chép mã màu.
        if let Some((msg, _)) = &self.chip {
            let msg = msg.clone();
            root = root.child(
                div()
                    .absolute()
                    .left_0()
                    .bottom(px(14.0))
                    .w_full()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .px(px(12.0))
                            .py(px(6.0))
                            .rounded_full()
                            .bg(pal.glass)
                            .border_1()
                            .border_color(pal.border_strong)
                            .shadow_lg()
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.text)
                                    .child(msg),
                            ),
                    ),
            );
        }

        if self.finishing {
            root = root.child(
                div()
                    .absolute()
                    .left_0()
                    .bottom(px(14.0))
                    .w_full()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .px(px(12.0))
                            .py(px(6.0))
                            .rounded_full()
                            .bg(pal.glass)
                            .border_1()
                            .border_color(pal.border_strong)
                            .shadow_lg()
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.text)
                                    .child(
                                        t(lang, "Đang xuất ảnh…", "Exporting image…").to_string(),
                                    ),
                            ),
                    ),
            );
        }

        root
    }
}
