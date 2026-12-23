//! Popup văn bản OCR dùng chung cho Lightbox và Screenshot Editor (Slice S9).
//!
//! Hiển thị kết quả OCR trong `TextareaState` đa dòng để người dùng bôi chọn
//! tự do từng từ/dòng/số và `Ctrl/Cmd+C` tuỳ ý, kèm đủ trạng thái
//! Loading / NeedsDownload (tải mô hình + tự chạy lại khi xong) / Ready /
//! Error. Popup chặn lan truyền chuột/cuộn (`occlude` + `stop_propagation`)
//! để thao tác chọn chữ không ảnh hưởng zoom/pan Lightbox hay canvas chụp.

use std::sync::Arc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _,
    IntoElement, MouseButton, ParentElement, StatefulInteractiveElement as _,
    Styled as _, Window, div,
};
use gpui_component::input::{Textarea, TextareaState};
use gpui_component::tooltip::Tooltip;

use crate::app::ocr_actions;
use crate::app::AppStore;
use crate::i18n::{Lang, t};
use crate::system::ocr::{self, OcrLangChoice, OcrLangPack, OcrLine, OcrResult};
use crate::ui::icons::{IconKind, icon};
use crate::ui::theme::{Palette, hexa};
use crate::ui::zoom::px;

/// Bề ngang chuẩn của popup OCR (tự co gọn trên màn nhỏ qua [`ocr_popup_width`]).
pub const OCR_POPUP_W: f32 = 436.0;
/// Chiều cao tối đa của popup OCR.
pub const OCR_POPUP_MAX_H: f32 = 380.0;

/// Trạng thái hiển thị của popup OCR dùng chung.
#[derive(Clone, Debug, PartialEq)]
pub enum OcrPopupPhase {
    Hidden,
    Loading,
    NeedsDownload { size_mb: u16 },
    Ready(OcrResult),
    Error(String),
}

/// Bộ điều khiển trạng thái popup OCR (gắn vào từng view chủ: Lightbox /
/// Screenshot Editor). Việc tạo/cập nhật `TextareaState` được hoãn tới lúc
/// render (nơi có `Window`) nhờ cờ `textarea_dirty`.
pub struct OcrPopupController {
    pub phase: OcrPopupPhase,
    pub textarea: Option<Entity<TextareaState>>,
    pub show_bboxes: bool,
    pub highlighted_line: Option<usize>,
    pub waiting_model_download: bool,
    /// Lựa chọn ngôn ngữ hiện tại của thanh pill (mặc định Tự động).
    pub lang_choice: OcrLangChoice,
    /// Gói đang chờ tải để tự quét lại đúng gói đó ngay khi tải xong.
    pub pending_download_pack: Option<OcrLangPack>,
    textarea_dirty: bool,
}

impl Default for OcrPopupController {
    fn default() -> Self {
        Self::new()
    }
}

impl OcrPopupController {
    pub fn new() -> Self {
        Self {
            phase: OcrPopupPhase::Hidden,
            textarea: None,
            show_bboxes: true,
            highlighted_line: None,
            waiting_model_download: false,
            lang_choice: OcrLangChoice::Auto,
            pending_download_pack: None,
            textarea_dirty: false,
        }
    }

    pub fn is_open(&self) -> bool {
        self.phase != OcrPopupPhase::Hidden
    }

    /// Đóng popup và huỷ trạng thái chờ tải mô hình / highlight dòng.
    pub fn close(&mut self) {
        self.phase = OcrPopupPhase::Hidden;
        self.waiting_model_download = false;
        self.pending_download_pack = None;
        self.highlighted_line = None;
        self.textarea_dirty = false;
    }

    pub fn set_loading(&mut self) {
        self.phase = OcrPopupPhase::Loading;
        self.highlighted_line = None;
    }

    /// Mở popup ở chế độ cần tải mô hình và đánh dấu đang chờ tải để view chủ
    /// tự chạy OCR ngay khi `ocr_model_rev` tăng và mô hình sẵn sàng.
    pub fn set_needs_download(&mut self, size_mb: u16) {
        self.phase = OcrPopupPhase::NeedsDownload { size_mb };
        self.waiting_model_download = true;
        self.highlighted_line = None;
    }

    pub fn set_ready(&mut self, result: OcrResult) {
        self.phase = OcrPopupPhase::Ready(result);
        self.waiting_model_download = false;
        self.pending_download_pack = None;
        self.highlighted_line = None;
        self.textarea_dirty = true;
    }

    pub fn set_error(&mut self, message: String) {
        self.phase = OcrPopupPhase::Error(message);
        self.waiting_model_download = false;
        self.pending_download_pack = None;
        self.highlighted_line = None;
    }

    pub fn result(&self) -> Option<&OcrResult> {
        match &self.phase {
            OcrPopupPhase::Ready(res) => Some(res),
            _ => None,
        }
    }
}

/// Chiều rộng popup theo viewport: tối đa 420px, co gọn trừ lề 2 bên.
pub fn ocr_popup_width(vp_w: f32) -> f32 {
    (vp_w - 24.0).min(OCR_POPUP_W).clamp(160.0, OCR_POPUP_W)
}

/// Kẹp vị trí neo popup vào trong viewport `[8, vp - size - 8]`.
pub fn compute_ocr_popup_anchor(
    anchor_x: f32,
    anchor_y: f32,
    popup_w: f32,
    popup_h: f32,
    vp_w: f32,
    vp_h: f32,
) -> (f32, f32) {
    let max_x = (vp_w - popup_w - 8.0).max(8.0);
    let max_y = (vp_h - popup_h - 8.0).max(8.0);
    (anchor_x.clamp(8.0, max_x), anchor_y.clamp(8.0, max_y))
}

/// Kẹp hộp chuẩn hoá `(x, y, w, h)` vào `[0, 1]` (không tràn biên phải/dưới).
pub fn clamp_bbox_norm(bbox: (f32, f32, f32, f32)) -> (f32, f32, f32, f32) {
    let x = bbox.0.clamp(0.0, 1.0);
    let y = bbox.1.clamp(0.0, 1.0);
    let w = bbox.2.clamp(0.0, 1.0 - x);
    let h = bbox.3.clamp(0.0, 1.0 - y);
    (x, y, w, h)
}

/// Vẽ các hộp `bbox_norm` bán trong suốt trên ảnh (con của hộp ảnh Lightbox,
/// tự khớp pan/zoom 1:1). Hover nổi viền; click chép ngay dòng đó vào
/// clipboard và bật highlight qua callback của view chủ.
pub fn render_ocr_bbox_overlays<F>(
    lines: &[OcrLine],
    fit_w: f32,
    fit_h: f32,
    highlighted: Option<usize>,
    pal: Palette,
    on_line_click: F,
) -> Vec<AnyElement>
where
    F: Fn(usize, String, &mut App) + Clone + 'static,
{
    let mut out = Vec::with_capacity(lines.len());
    for (i, line) in lines.iter().enumerate() {
        let (x, y, w, h) = clamp_bbox_norm(line.bbox_norm);
        if w <= 0.0 || h <= 0.0 {
            continue;
        }
        let is_hl = highlighted == Some(i);
        let cb = on_line_click.clone();
        let text = line.text.clone();
        let text_tip = line.text.clone();
        out.push(
            div()
                .id(("ocr-bbox-line", i))
                .absolute()
                .left(px(x * fit_w))
                .top(px(y * fit_h))
                .w(px(w * fit_w))
                .h(px(h * fit_h))
                .rounded(px(3.0))
                .bg(hexa(pal.accent_rgb, if is_hl { 0.30 } else { 0.14 }))
                .border_1()
                .border_color(hexa(pal.accent_rgb, if is_hl { 0.95 } else { 0.55 }))
                .cursor_pointer()
                .hover(|s| {
                    s.bg(hexa(pal.accent_rgb, 0.32))
                        .border_color(hexa(pal.accent_rgb, 0.90))
                })
                .tooltip(move |window, cx| Tooltip::new(text_tip.clone()).build(window, cx))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    cb(i, text.clone(), cx);
                })
                .into_any_element(),
        );
    }
    out
}

fn popup_action_btn(
    id: &'static str,
    kind: IconKind,
    label: String,
    pal: Palette,
    primary: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let (bg, hover_bg, fg, border) = if primary {
        (pal.accent, pal.accent2, pal.accent_ink, pal.accent)
    } else {
        (pal.surface2, pal.hover_subtle, pal.text, pal.border_strong)
    };
    div()
        .id(id)
        .h(px(30.0))
        .px(px(10.0))
        .rounded(px(8.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .flex()
        .items_center()
        .gap(px(6.0))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            on_click(window, cx);
        })
        .whitespace_nowrap()
        .flex_shrink_0()
        .child(icon(kind, 14.0, fg))
        .child(
            div()
                .whitespace_nowrap()
                .flex_shrink_0()
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .child(label),
        )
        .into_any_element()
}

/// Dựng popup OCR dùng chung. View chủ truyền entity của chính nó cùng các
/// callback thao tác trên controller của mình (đóng / thử lại / chèn vào ô
/// chat / bật tắt khung chữ / bắt đầu tải mô hình).
#[allow(clippy::too_many_arguments)]
pub fn render_ocr_popup<V, FClose, FRetry, FInsert, FToggle, FDownload, FSelectLang>(
    view: Entity<V>,
    controller: &mut OcrPopupController,
    store: Entity<AppStore>,
    pal: Palette,
    lang: Lang,
    window: &mut Window,
    cx: &mut Context<V>,
    vp_w: f32,
    has_bboxes: bool,
    on_close: FClose,
    on_retry: FRetry,
    on_insert: FInsert,
    on_toggle_bboxes: FToggle,
    on_download_start: FDownload,
    on_select_lang: FSelectLang,
) -> AnyElement
where
    V: 'static,
    FClose: Fn(&mut V, &mut Context<V>) + 'static,
    FRetry: Fn(&mut V, &mut Context<V>) + 'static,
    FInsert: Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    FToggle: Fn(&mut V, &mut Context<V>) + 'static,
    FDownload: Fn(&mut V, &mut Context<V>) + 'static,
    FSelectLang: Fn(&mut V, OcrLangChoice, &mut Context<V>) + 'static,
{
    let on_close: Arc<FClose> = Arc::new(on_close);
    let on_retry: Arc<FRetry> = Arc::new(on_retry);
    let on_insert: Arc<FInsert> = Arc::new(on_insert);
    let on_toggle_bboxes: Arc<FToggle> = Arc::new(on_toggle_bboxes);
    let on_download_start: Arc<FDownload> = Arc::new(on_download_start);
    let on_select_lang: Arc<FSelectLang> = Arc::new(on_select_lang);

    // Tạo/cập nhật TextareaState đúng một lần khi có kết quả mới (render là
    // nơi sẵn Window); các lần render sau giữ nguyên lựa chọn/chỉnh sửa của
    // người dùng.
    if controller.textarea_dirty {
        if let Some(res) = controller.result().cloned() {
            let text = res.full_text.clone();
            if let Some(state) = controller.textarea.clone() {
                state.update(cx, |s, cx| s.set_value(text.clone(), window, cx));
            } else {
                let created = cx.new(|cx| {
                    TextareaState::new(window, cx)
                        .auto_grow(1, 8)
                        .soft_wrap(true)
                        .submit_on_enter(false)
                });
                created.update(cx, |s, cx| s.set_value(text.clone(), window, cx));
                controller.textarea = Some(created);
            }
        }
        controller.textarea_dirty = false;
    }

    let popup_w = ocr_popup_width(vp_w);
    let phase = controller.phase.clone();
    let show_bboxes_now = controller.show_bboxes;
    let lang_choice_now = controller.lang_choice;
    let pending_pack_now = controller.pending_download_pack;
    let textarea_state = controller.textarea.clone();

    let view_close = view.clone();
    let cb_close = on_close.clone();
    let close_btn = div()
        .id("ocr-popup-close")
        .w(px(28.0))
        .h(px(28.0))
        .rounded(px(8.0))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|s| s.bg(pal.hover_subtle))
        .tooltip(move |window, cx| {
            Tooltip::new(t(lang, "Đóng (Esc)", "Close (Esc)")).build(window, cx)
        })
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            view_close.update(cx, |this, cx| cb_close(this, cx));
        })
        .child(icon(IconKind::Close, 14.0, pal.text2));

    // Badge 1 dòng gọn: chỉ số dòng + thời gian; tên engine vào tooltip
    // để header không bao giờ rớt dòng.
    let badge: Option<AnyElement> = match &phase {
        OcrPopupPhase::Ready(res) => {
            let engine_tip = res.engine_name.to_string();
            Some(
                div()
                    .id("ocr-popup-badge")
                    .px(px(7.0))
                    .py(px(2.0))
                    .rounded_full()
                    .bg(pal.accent_soft)
                    .text_size(px(10.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(pal.accent_fg)
                    .whitespace_nowrap()
                    .flex_shrink_0()
                    .tooltip(move |window, cx| Tooltip::new(engine_tip.clone()).build(window, cx))
                    .child(format!(
                        "{} {} · {} ms",
                        res.lines.len(),
                        t(lang, "dòng", "lines"),
                        res.elapsed_ms
                    ))
                    .into_any_element(),
            )
        }
        _ => None,
    };

    let header = div()
        .flex()
        .items_center()
        .gap(px(8.0))
        .px(px(12.0))
        .pt(px(10.0))
        .pb(px(8.0))
        .child(icon(IconKind::ScanText, 16.0, pal.accent))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .whitespace_nowrap()
                .truncate()
                .text_size(px(13.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.text)
                .child(t(lang, "Văn bản từ ảnh", "Image text").to_string()),
        )
        .when_some(badge, |el, b| el.child(b))
        .child(close_btn);

    // Thanh chọn ngôn ngữ 1 hàng ngay dưới header (chỉ khi popup đang mở):
    // pill mini không rớt dòng; gói chưa tải hiện chấm muted + tooltip dung
    // lượng, bấm vào sẽ mở trạng thái NeedsDownload đúng gói đó.
    let lang_bar: Option<AnyElement> = if phase != OcrPopupPhase::Hidden {
        let mut bar = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(3.5))
            .px(px(12.0))
            .pb(px(6.0));
        let choices: [(OcrLangChoice, String, Option<OcrLangPack>); 6] = [
            (
                OcrLangChoice::Auto,
                t(lang, "Tự động", "Auto").to_string(),
                None,
            ),
            (
                OcrLangChoice::Pack(OcrLangPack::ViLatin),
                OcrLangPack::ViLatin.short_label(lang.is_en()).to_string(),
                Some(OcrLangPack::ViLatin),
            ),
            (
                OcrLangChoice::Pack(OcrLangPack::CjkJa),
                OcrLangPack::CjkJa.short_label(lang.is_en()).to_string(),
                Some(OcrLangPack::CjkJa),
            ),
            (
                OcrLangChoice::Pack(OcrLangPack::Korean),
                OcrLangPack::Korean.short_label(lang.is_en()).to_string(),
                Some(OcrLangPack::Korean),
            ),
            (
                OcrLangChoice::Pack(OcrLangPack::Cyrillic),
                OcrLangPack::Cyrillic.short_label(lang.is_en()).to_string(),
                Some(OcrLangPack::Cyrillic),
            ),
            (
                OcrLangChoice::Pack(OcrLangPack::Thai),
                OcrLangPack::Thai.short_label(lang.is_en()).to_string(),
                Some(OcrLangPack::Thai),
            ),
        ];
        for (choice, label, pack) in choices {
            let selected = choice == lang_choice_now;
            let installed = pack.is_none_or(ocr::is_pack_installed);
            let not_installed = !installed;
            let tip = match pack {
                None => t(
                    lang,
                    "Tự động chọn gói tốt nhất đã cài",
                    "Auto-pick the best installed pack",
                )
                .to_string(),
                Some(p) if not_installed => format!(
                    "{} (~{} MB) — {}",
                    t(lang, "Chưa tải", "Not downloaded"),
                    p.download_size_mb(),
                    t(lang, "Bấm để tải & quét", "Click to download & scan"),
                ),
                Some(p) => p.full_label(lang.is_en()).to_string(),
            };
            let view_lang = view.clone();
            let cb_lang = on_select_lang.clone();
            let fg = if selected {
                pal.accent_fg
            } else if not_installed {
                pal.muted
            } else {
                pal.text2
            };
            let mut pill = div()
                .id(match pack {
                    None => "ocr-popup-lang-auto".to_string(),
                    Some(p) => format!("ocr-popup-lang-{}", p.code()),
                })
                .px(px(6.5))
                .py(px(3.0))
                .rounded_full()
                .bg(if selected { pal.accent_soft } else { pal.surface2 })
                .border_1()
                .border_color(if selected {
                    pal.accent_border
                } else {
                    pal.border
                })
                .flex()
                .items_center()
                .gap(px(3.5))
                .whitespace_nowrap()
                .flex_shrink_0()
                .cursor_pointer()
                .hover(move |s| s.bg(pal.hover_subtle))
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    view_lang.update(cx, |this, cx| cb_lang(this, choice, cx));
                })
                .child(
                    div()
                        .whitespace_nowrap()
                        .flex_shrink_0()
                        .text_size(px(10.5))
                        .font_weight(if selected {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(fg)
                        .child(label),
                );
            if not_installed {
                pill = pill.child(
                    div()
                        .size(px(5.0))
                        .rounded_full()
                        .bg(pal.muted)
                        .flex_shrink_0(),
                );
            }
            bar = bar.child(pill);
        }
        Some(bar.into_any_element())
    } else {
        None
    };

    // Factory cho nút tải mô hình (dùng chung nút "Tải ngay" và "Thử lại"):
    // tải đúng gói đang chờ nếu có, mặc định gói Tiếng Việt.
    let download_now = {
        let store_dl = store.clone();
        let view_dl = view.clone();
        let cb_dl = on_download_start.clone();
        move |window: &mut Window, cx: &mut App| {
            let _ = window;
            view_dl.update(cx, |this, cx| cb_dl(this, cx));
            ocr_actions::download_ocr_pack_now(
                store_dl.clone(),
                pending_pack_now.unwrap_or(OcrLangPack::ViLatin),
                cx,
            );
        }
    };

    let body: AnyElement = match &phase {
        OcrPopupPhase::Hidden => div().into_any_element(),
        OcrPopupPhase::Loading => div()
            .flex()
            .items_center()
            .gap(px(10.0))
            .px(px(14.0))
            .py(px(16.0))
            .child(icon(IconKind::ScanText, 18.0, pal.accent))
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(pal.text2)
                    .child(
                        t(
                            lang,
                            "Đang nhận diện chữ trên thiết bị…",
                            "Recognizing text on device…",
                        )
                        .to_string(),
                    ),
            )
            .into_any_element(),
        OcrPopupPhase::NeedsDownload { size_mb } => {
            let size_mb = *size_mb;
            let dl = store.read(cx).ocr_download.clone();
            match dl {
                Some(p) if p.failed.is_none() => {
                    let pct = if p.total_bytes > 0 {
                        (p.downloaded_bytes as f32 / p.total_bytes as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let pct_i = (pct * 100.0).round() as u32;
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .px(px(14.0))
                        .pb(px(12.0))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(pal.text2)
                                .child(format!(
                                    "{} · {}% · {}",
                                    t(lang, "Đang tải mô hình…", "Downloading model…"),
                                    pct_i,
                                    p.file_name
                                )),
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(6.0))
                                .rounded_full()
                                .bg(pal.surface3)
                                .overflow_hidden()
                                .child(
                                    div()
                                        .h_full()
                                        .w(gpui::relative(pct))
                                        .rounded_full()
                                        .bg(pal.accent),
                                ),
                        )
                        .into_any_element()
                }
                Some(p) => {
                    let err = p.failed.clone().unwrap_or_default();
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .px(px(14.0))
                        .pb(px(12.0))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(pal.danger)
                                .child(err),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(px(8.0))
                                .child(popup_action_btn(
                                    "ocr-popup-download-retry",
                                    IconKind::Download,
                                    t(lang, "Thử lại", "Retry").to_string(),
                                    pal,
                                    true,
                                    download_now,
                                )),
                        )
                        .into_any_element()
                }
                None => {
                    let view_cancel = view.clone();
                    let cb_cancel = on_close.clone();
                    let need_msg = match pending_pack_now {
                        Some(p) => format!(
                            "{} {} (~{} MB · SHA-256 · {})",
                            t(lang, "Cần tải gói OCR", "OCR pack required"),
                            p.full_label(lang.is_en()),
                            size_mb,
                            t(lang, "chạy 100% cục bộ", "runs 100% on-device"),
                        ),
                        None => format!(
                            "{} (~{} MB · SHA-256 · {})",
                            t(
                                lang,
                                "Cần tải mô hình OCR tiếng Việt",
                                "Vietnamese OCR model required"
                            ),
                            size_mb,
                            t(lang, "chạy 100% cục bộ", "runs 100% on-device"),
                        ),
                    };
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .px(px(14.0))
                        .pb(px(12.0))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(pal.text2)
                                .child(need_msg),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(px(8.0))
                                .child(popup_action_btn(
                                    "ocr-popup-download",
                                    IconKind::Download,
                                    format!(
                                        "{} (~{} MB)",
                                        t(lang, "Tải ngay", "Download now"),
                                        size_mb,
                                    ),
                                    pal,
                                    true,
                                    download_now,
                                ))
                                .child(popup_action_btn(
                                    "ocr-popup-download-cancel",
                                    IconKind::Close,
                                    t(lang, "Huỷ", "Cancel").to_string(),
                                    pal,
                                    false,
                                    move |_, cx| {
                                        view_cancel.update(cx, |this, cx| cb_cancel(this, cx));
                                    },
                                )),
                        )
                        .into_any_element()
                }
            }
        }
        OcrPopupPhase::Ready(res) => {
            // Banner amber nhẹ gợi ý tải thêm gói khi độ tin cậy thấp.
            let hint_banner: Option<AnyElement> = if res.low_confidence_hint {
                Some(
                    div()
                        .mx(px(12.0))
                        .mb(px(8.0))
                        .px(px(8.0))
                        .py(px(6.0))
                        .rounded(px(8.0))
                        .bg(hexa(0xf59e0b, 0.14))
                        .text_size(px(11.0))
                        .text_color(pal.amber)
                        .child(
                            t(
                                lang,
                                "Độ tin cậy thấp — ảnh có thể chứa ngôn ngữ khác, chọn gói phía trên để tải & quét lại.",
                                "Low confidence — this image may use another language; pick a pack above to download & rescan.",
                            )
                            .to_string(),
                        )
                        .into_any_element(),
                )
            } else {
                None
            };
            if res.full_text.trim().is_empty() {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .pb(px(12.0))
                    .child(
                        div()
                            .px(px(14.0))
                            .text_size(px(12.5))
                            .text_color(pal.muted)
                            .child(
                                t(
                                    lang,
                                    "Không phát hiện chữ trong ảnh",
                                    "No text detected in image",
                                )
                                .to_string(),
                            ),
                    )
                    .when_some(hint_banner, |el, b| el.child(b))
                    .into_any_element()
            } else {
                let full_text = res.full_text.clone();
                let store_copy = store.clone();
                let copy_text = full_text.clone();
                let copy_btn = popup_action_btn(
                    "ocr-popup-copy-all",
                    IconKind::Copy,
                    t(lang, "Chép hết", "Copy all").to_string(),
                    pal,
                    false,
                    move |_, cx| {
                        let txt = copy_text.clone();
                        let st = store_copy.clone();
                        cx.spawn(async move |cx: &mut gpui::AsyncApp| {
                            let ok = crate::app::spawn_bg(async move {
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
                                    let msg = if ok {
                                        t(
                                            lang,
                                            "Đã sao chép toàn bộ chữ OCR",
                                            "Copied all OCR text",
                                        )
                                    } else {
                                        t(
                                            lang,
                                            "Không sao chép được vào clipboard",
                                            "Could not copy to clipboard",
                                        )
                                    };
                                    s.show_toast(msg.to_string(), !ok, cx);
                                });
                            });
                        })
                        .detach();
                    },
                );

                let view_ins = view.clone();
                let cb_ins = on_insert.clone();
                let insert_btn = popup_action_btn(
                    "ocr-popup-insert",
                    IconKind::Send,
                    t(lang, "Chèn vào chat", "Insert into chat").to_string(),
                    pal,
                    true,
                    move |window, cx| {
                        view_ins.update(cx, |this, cx| cb_ins(this, window, cx));
                    },
                );

                let ta_el: AnyElement = match &textarea_state {
                    Some(state) => div()
                        .mx(px(12.0))
                        .mb(px(8.0))
                        .h(px(180.0))
                        .rounded(px(9.0))
                        .bg(pal.surface)
                        .border_1()
                        .border_color(pal.border)
                        .overflow_hidden()
                        .child(
                            Textarea::new(state)
                                .w_full()
                                .h_full()
                                .text_size(px(13.0))
                                .appearance(false)
                                .bordered(false),
                        )
                        .into_any_element(),
                    None => div().into_any_element(),
                };

                // Footer ĐÚNG 1 hàng ngang (không wrap): trái = Chép hết +
                // Khung chữ, phải = Chèn vào chat (primary).
                let mut left_group = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(copy_btn);
                if has_bboxes {
                    let view_tgl = view.clone();
                    let cb_tgl = on_toggle_bboxes.clone();
                    let (eye_kind, eye_label) = if show_bboxes_now {
                        (
                            IconKind::Eye,
                            t(lang, "Khung chữ", "Text boxes").to_string(),
                        )
                    } else {
                        (
                            IconKind::EyeOff,
                            t(lang, "Khung chữ", "Text boxes").to_string(),
                        )
                    };
                    left_group = left_group.child(popup_action_btn(
                        "ocr-popup-toggle-bboxes",
                        eye_kind,
                        eye_label,
                        pal,
                        false,
                        move |_, cx| {
                            view_tgl.update(cx, |this, cx| cb_tgl(this, cx));
                        },
                    ));
                }
                let actions = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .px(px(12.0))
                    .pb(px(12.0))
                    .child(left_group)
                    .child(insert_btn);

                div()
                    .flex()
                    .flex_col()
                    .child(ta_el)
                    .when_some(hint_banner, |el, b| el.child(b))
                    .child(actions)
                    .into_any_element()
            }
        }
        OcrPopupPhase::Error(msg) => {
            let msg = msg.clone();
            let view_retry = view.clone();
            let cb_retry = on_retry.clone();
            let view_close2 = view.clone();
            let cb_close2 = on_close.clone();
            div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .px(px(14.0))
                .pb(px(12.0))
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(pal.danger)
                        .child(msg),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(8.0))
                        .child(popup_action_btn(
                            "ocr-popup-retry",
                            IconKind::RotateCw,
                            t(lang, "Thử lại", "Retry").to_string(),
                            pal,
                            true,
                            move |_, cx| {
                                view_retry.update(cx, |this, cx| cb_retry(this, cx));
                            },
                        ))
                        .child(popup_action_btn(
                            "ocr-popup-error-close",
                            IconKind::Close,
                            t(lang, "Đóng", "Close").to_string(),
                            pal,
                            false,
                            move |_, cx| {
                                view_close2.update(cx, |this, cx| cb_close2(this, cx));
                            },
                        )),
                )
                .into_any_element()
        }
    };

    div()
        .id("ocr-popup")
        .w(px(popup_w))
        .max_h(px(OCR_POPUP_MAX_H))
        .rounded(px(12.0))
        .bg(pal.glass)
        .border_1()
        .border_color(pal.border_strong)
        .shadow_lg()
        .occlude()
        .flex()
        .flex_col()
        .overflow_hidden()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_scroll(|_, _, cx| cx.stop_propagation())
        .child(header)
        .when_some(lang_bar, |el, b| el.child(b))
        .child(body)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_result() -> OcrResult {
        OcrResult {
            lines: vec![
                OcrLine {
                    text: "Xin chào".to_string(),
                    bbox_norm: (0.1, 0.2, 0.4, 0.1),
                    confidence: 0.95,
                },
                OcrLine {
                    text: "0901234567".to_string(),
                    bbox_norm: (0.05, 0.4, 0.3, 0.08),
                    confidence: 0.9,
                },
            ],
            full_text: "Xin chào\n0901234567".to_string(),
            engine_name: "PP-OCRv5 Vi",
            elapsed_ms: 42,
            low_confidence_hint: false,
        }
    }

    #[test]
    fn compute_ocr_popup_anchor_clamps_inside_viewport() {
        // Neo ngoài góc trái-trên -> kẹp về (8, 8).
        assert_eq!(
            compute_ocr_popup_anchor(-50.0, -20.0, 360.0, 340.0, 1200.0, 800.0),
            (8.0, 8.0)
        );
        // Neo vượt phải/dưới -> kẹp sát biên trong viewport.
        assert_eq!(
            compute_ocr_popup_anchor(5000.0, 5000.0, 360.0, 340.0, 1200.0, 800.0),
            (1200.0 - 360.0 - 8.0, 800.0 - 340.0 - 8.0)
        );
        // Neo hợp lệ giữ nguyên.
        assert_eq!(
            compute_ocr_popup_anchor(100.0, 120.0, 360.0, 340.0, 1200.0, 800.0),
            (100.0, 120.0)
        );
        // Viewport nhỏ hơn popup vẫn kẹp an toàn về (8, 8), không panic.
        assert_eq!(
            compute_ocr_popup_anchor(100.0, 100.0, 360.0, 340.0, 300.0, 200.0),
            (8.0, 8.0)
        );
    }

    #[test]
    fn ocr_popup_phase_transitions_and_bbox_clamping() {
        let mut ctl = OcrPopupController::new();
        assert!(!ctl.is_open());
        assert_eq!(ctl.phase, OcrPopupPhase::Hidden);
        assert!(ctl.show_bboxes);
        assert_eq!(ctl.lang_choice, OcrLangChoice::Auto);
        assert_eq!(ctl.pending_download_pack, None);

        ctl.set_loading();
        assert!(ctl.is_open());
        assert_eq!(ctl.phase, OcrPopupPhase::Loading);

        ctl.set_needs_download(13);
        assert_eq!(ctl.phase, OcrPopupPhase::NeedsDownload { size_mb: 13 });
        assert!(ctl.waiting_model_download);

        ctl.set_ready(dummy_result());
        assert!(!ctl.waiting_model_download);
        match &ctl.phase {
            OcrPopupPhase::Ready(res) => {
                assert_eq!(res.lines.len(), 2);
                assert_eq!(res.elapsed_ms, 42);
            }
            other => panic!("kỳ vọng Ready, nhận {other:?}"),
        }
        assert_eq!(ctl.result().map(|r| r.full_text.as_str()), Some("Xin chào\n0901234567"));

        ctl.set_error("lỗi thử".to_string());
        assert_eq!(ctl.phase, OcrPopupPhase::Error("lỗi thử".to_string()));

        ctl.close();
        assert!(!ctl.is_open());
        assert!(!ctl.waiting_model_download);
        assert_eq!(ctl.highlighted_line, None);

        // BBox hợp lệ giữ nguyên; tràn biên bị kẹp về [0, 1].
        let (x, y, w, h) = clamp_bbox_norm((0.1, 0.2, 0.4, 0.1));
        assert!((x - 0.1).abs() < 1e-6 && (y - 0.2).abs() < 1e-6);
        assert!((w - 0.4).abs() < 1e-6 && (h - 0.1).abs() < 1e-6);
        let (x, y, w, h) = clamp_bbox_norm((-0.5, 0.9, 2.0, 2.0));
        assert_eq!(x, 0.0);
        assert!((y - 0.9).abs() < 1e-6);
        assert!((w - 1.0).abs() < 1e-6 && (h - 0.1).abs() < 1e-6);
    }
}
