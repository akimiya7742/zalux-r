//! Lớp vẽ phủ của editor chụp màn hình bằng `gpui::canvas` + `PathBuilder`:
//! bóng tối 4 dải quanh vùng chọn, vector preview realtime, tay cầm vùng
//! chọn, đầu đuôi bong bóng/tem, kính lúp pixel và nhãn chữ GPUI.
//!
//! Mọi toạ độ ở đây là logical viewport; chuyển đổi từ pixel ảnh gốc qua
//! `EditorState::img_to_log`. Tuyệt đối không gọi hàm chuyển pixel trực
//! tiếp của GPUI (clippy cấm trong `src/ui/**`) — chỉ dùng `crate::ui::zoom::px`.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Hsla, InteractiveElement as _, IntoElement, ParentElement, Path, PathBuilder, Pixels, Point,
    Styled, div, point,
};

use crate::app::screenshot_raster::{
    Annotation, AnnotationKind, BubbleStyle, CropRect, arrow_geometry, contrast_ink_rgb,
    font_size, highlighter_width, speech_bubble_contour, step_radius, stroke_width,
};
use crate::i18n::Lang;
use crate::ui::screenshot_editor::state::EditorState;
use crate::ui::theme::{Palette, hex, hexa};
use crate::ui::zoom::px;

fn pt(origin: Point<Pixels>, x: f32, y: f32) -> Point<Pixels> {
    point(origin.x + px(x), origin.y + px(y))
}

fn fill_rect(origin: Point<Pixels>, x: f32, y: f32, w: f32, h: f32, color: Hsla, window: &mut gpui::Window) {
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    let mut pb = PathBuilder::fill();
    pb.move_to(pt(origin, x, y));
    pb.line_to(pt(origin, x + w, y));
    pb.line_to(pt(origin, x + w, y + h));
    pb.line_to(pt(origin, x, y + h));
    pb.close();
    if let Ok(path) = pb.build() {
        window.paint_path(path, color);
    }
}

fn stroke_path(
    origin: Point<Pixels>,
    pts: &[(f32, f32)],
    close: bool,
    width: f32,
    color: Hsla,
    window: &mut gpui::Window,
) {
    if pts.len() < 2 {
        return;
    }
    let mut pb = PathBuilder::stroke(px(width.max(0.5)));
    pb.move_to(pt(origin, pts[0].0, pts[0].1));
    for p in &pts[1..] {
        pb.line_to(pt(origin, p.0, p.1));
    }
    if close {
        pb.close();
    }
    if let Ok(path) = pb.build() {
        window.paint_path(path, color);
    }
}

fn fill_polygon(origin: Point<Pixels>, pts: &[(f32, f32)], color: Hsla, window: &mut gpui::Window) {
    if pts.len() < 3 {
        return;
    }
    let mut pb = PathBuilder::fill();
    pb.move_to(pt(origin, pts[0].0, pts[0].1));
    for p in &pts[1..] {
        pb.line_to(pt(origin, p.0, p.1));
    }
    pb.close();
    if let Ok(path) = pb.build() {
        window.paint_path(path, color);
    }
}

fn circle_points(cx: f32, cy: f32, r: f32, segments: usize) -> Vec<(f32, f32)> {
    (0..segments)
        .map(|i| {
            let a = (i as f32) * std::f32::consts::TAU / (segments as f32);
            (cx + a.cos() * r, cy + a.sin() * r)
        })
        .collect()
}

/// Đường chữ nhật bo góc (cubic Bezier tại 4 góc).
fn rounded_rect_path(
    origin: Point<Pixels>,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    fill: bool,
) -> Option<Path> {
    let r = r.min(w * 0.5).min(h * 0.5).max(0.0);
    let mut pb = if fill {
        PathBuilder::fill()
    } else {
        PathBuilder::stroke(px(1.5))
    };
    let k = 0.5523 * r;
    pb.move_to(pt(origin, x + r, y));
    pb.line_to(pt(origin, x + w - r, y));
    pb.cubic_bezier_to(
        pt(origin, x + w - r + k, y),
        pt(origin, x + w, y + r - k),
        pt(origin, x + w, y + r),
    );
    pb.line_to(pt(origin, x + w, y + h - r));
    pb.cubic_bezier_to(
        pt(origin, x + w, y + h - r + k),
        pt(origin, x + w - r + k, y + h),
        pt(origin, x + w - r, y + h),
    );
    pb.line_to(pt(origin, x + r, y + h));
    pb.cubic_bezier_to(
        pt(origin, x + r - k, y + h),
        pt(origin, x, y + h - r + k),
        pt(origin, x, y + h - r),
    );
    pb.line_to(pt(origin, x, y + r));
    pb.cubic_bezier_to(
        pt(origin, x, y + r - k),
        pt(origin, x + r - k, y),
        pt(origin, x + r, y),
    );
    pb.close();
    pb.build().ok()
}

/// Màu `(nền, viền, chữ)` của bong bóng theo kiểu — dùng chung với rasterizer.
pub fn bubble_colors(style: BubbleStyle, color_rgb: u32) -> (Hsla, Hsla, Hsla) {
    let (bg, border, ink) = style.palette(color_rgb);
    (hex(bg), hex(border), hex(ink))
}

/// Dữ liệu vẽ đã chuyển sang logical, chụp một lần cho closure `canvas`.
struct PaintAnn {
    kind: PaintKind,
}

enum PaintKind {
    Rect { x: f32, y: f32, w: f32, h: f32, width: f32, color: Hsla },
    Ellipse { x: f32, y: f32, w: f32, h: f32, width: f32, color: Hsla },
    Segment { a: (f32, f32), b: (f32, f32), width: f32, color: Hsla },
    Arrow { a: (f32, f32), b: (f32, f32), width: f32, color: Hsla },
    Polyline { pts: Vec<(f32, f32)>, width: f32, color: Hsla },
    Bubble {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        tail: (f32, f32),
        bg: Hsla,
        border: Hsla,
    },
    Step {
        c: (f32, f32),
        r: f32,
        tail: Option<(f32, f32)>,
        width: f32,
        color: Hsla,
    },
    BlurRect { x: f32, y: f32, w: f32, h: f32 },
}

fn to_paint(ann: &Annotation, ox: f32, oy: f32, rx: f32, ry: f32) -> Option<PaintAnn> {
    let col = hex(ann.color_rgb);
    let sw = stroke_width(ann.size_level) * rx;
    let p = |x: f32, y: f32| (ox + x * rx, oy + y * ry);
    let kind = match &ann.kind {
        AnnotationKind::Blur { x1, y1, x2, y2, .. } => PaintKind::BlurRect {
            x: ox + x1.min(*x2) * rx,
            y: oy + y1.min(*y2) * ry,
            w: (x2 - x1).abs() * rx,
            h: (y2 - y1).abs() * ry,
        },
        AnnotationKind::Rect { x1, y1, x2, y2 } => PaintKind::Rect {
            x: ox + x1.min(*x2) * rx,
            y: oy + y1.min(*y2) * ry,
            w: (x2 - x1).abs() * rx,
            h: (y2 - y1).abs() * ry,
            width: sw,
            color: col,
        },
        AnnotationKind::Ellipse { x1, y1, x2, y2 } => PaintKind::Ellipse {
            x: ox + x1.min(*x2) * rx,
            y: oy + y1.min(*y2) * ry,
            w: (x2 - x1).abs() * rx,
            h: (y2 - y1).abs() * ry,
            width: sw,
            color: col,
        },
        AnnotationKind::Line { x1, y1, x2, y2 } => PaintKind::Segment {
            a: p(*x1, *y1),
            b: p(*x2, *y2),
            width: sw,
            color: col,
        },
        AnnotationKind::Arrow { x1, y1, x2, y2 } => PaintKind::Arrow {
            a: p(*x1, *y1),
            b: p(*x2, *y2),
            width: sw,
            color: col,
        },
        AnnotationKind::Pen { points } => PaintKind::Polyline {
            pts: points.iter().map(|q| p(q.0, q.1)).collect(),
            width: sw,
            color: col,
        },
        AnnotationKind::Highlighter { points } => PaintKind::Polyline {
            pts: points.iter().map(|q| p(q.0, q.1)).collect(),
            width: highlighter_width(ann.size_level) * rx,
            color: hexa(ann.color_rgb, 0.36),
        },
        AnnotationKind::SpeechBubble { x, y, w, h, tail_x, tail_y, style, .. } => {
            let (bg, border, _) = bubble_colors(*style, ann.color_rgb);
            PaintKind::Bubble {
                x: ox + x * rx,
                y: oy + y * ry,
                w: w * rx,
                h: h * ry,
                tail: p(*tail_x, *tail_y),
                bg,
                border,
            }
        }
        AnnotationKind::StepNumber { cx, cy, tail, .. } => PaintKind::Step {
            c: p(*cx, *cy),
            r: step_radius(ann.size_level) * rx,
            tail: tail.map(|t| p(t.0, t.1)),
            width: sw,
            color: col,
        },
        AnnotationKind::Text { .. } => return None,
    };
    Some(PaintAnn { kind })
}

/// Dựng lớp canvas phủ toàn cửa sổ editor.
///
/// Thứ tự vẽ: bóng tối 4 dải → annotation (kèm draft) → viền vùng chọn →
/// 8 tay cầm → tay cầm đuôi của annotation đang chọn.
pub fn build_canvas(
    state: &EditorState,
    vp_w: f32,
    vp_h: f32,
    pal: Palette,
) -> gpui::AnyElement {
    let (ox, oy, rw, rh) = state.image_rect(vp_w, vp_h);
    let rx = if state.img_w > 0.0 { rw / state.img_w } else { 1.0 };
    let ry = if state.img_h > 0.0 { rh / state.img_h } else { 1.0 };
    let sel = state.visible_selection_log(vp_w, vp_h);
    let sel_xywh = sel.map(|s| (s.x, s.y, s.w, s.h));
    let has_final_sel = state.selection.is_some();
    let handles: Vec<(f32, f32)> = if has_final_sel {
        state
            .handle_points()
            .unwrap_or_default()
            .into_iter()
            .map(|(_, hx, hy)| (ox + hx * rx, oy + hy * ry))
            .collect()
    } else {
        Vec::new()
    };
    let mut anns: Vec<PaintAnn> = state
        .annotations
        .iter()
        .filter_map(|a| to_paint(a, ox, oy, rx, ry))
        .collect();
    if let Some(draft) = &state.draft {
        if let Some(p) = to_paint(draft, ox, oy, rx, ry) {
            anns.push(p);
        }
    }
    // Tay cầm đuôi chỉ hiện cho annotation đang chọn.
    let tail_handle: Option<(f32, f32)> = state.selected_ann_id.and_then(|id| {
        state
            .annotation(id)
            .and_then(|ann| match &ann.kind {
                AnnotationKind::SpeechBubble { tail_x, tail_y, .. } => {
                    Some((ox + *tail_x * rx, oy + *tail_y * ry))
                }
                AnnotationKind::StepNumber { tail: Some(t), .. } => {
                    Some((ox + t.0 * rx, oy + t.1 * ry))
                }
                _ => None,
            })
    });
    let accent = pal.accent;
    // Viền nhấn quanh bong bóng đang nhập chữ inline (T1) và khung chọn +
    // tay cầm đổi cỡ góc dưới-phải của bong bóng đang chọn khi không sửa chữ (T2).
    let bubble_rect = |id: u64| {
        state.annotation(id).and_then(|ann| match &ann.kind {
            AnnotationKind::SpeechBubble { x, y, w, h, .. } => {
                Some((ox + *x * rx, oy + *y * ry, *w * rx, *h * ry))
            }
            _ => None,
        })
    };
    let editing_bubble_rect = state.editing_text_id.and_then(bubble_rect);
    let selected_bubble_rect = if state.editing_text_id.is_none() {
        state.selected_ann_id.and_then(bubble_rect)
    } else {
        None
    };

    gpui::canvas(
        move |_bounds, _window, _cx| {},
        move |bounds, _window, window, _cx| {
            let origin = bounds.origin;
            let shade = hexa(0x000000, 0.52);
            match sel_xywh {
                Some((sx, sy, sw2, sh2)) => {
                    fill_rect(origin, 0.0, 0.0, vp_w, sy, shade, window);
                    fill_rect(origin, 0.0, sy + sh2, vp_w, (vp_h - sy - sh2).max(0.0), shade, window);
                    fill_rect(origin, 0.0, sy, sx, sh2, shade, window);
                    fill_rect(origin, sx + sw2, sy, (vp_w - sx - sw2).max(0.0), sh2, shade, window);
                }
                None => {
                    fill_rect(origin, 0.0, 0.0, vp_w, vp_h, hexa(0x000000, 0.28), window);
                }
            }

            for ann in &anns {
                match &ann.kind {
                    PaintKind::Rect { x, y, w, h, width, color } => {
                        stroke_path(
                            origin,
                            &[
                                (*x, *y),
                                (*x + *w, *y),
                                (*x + *w, *y + *h),
                                (*x, *y + *h),
                            ],
                            true,
                            *width,
                            *color,
                            window,
                        );
                    }
                    PaintKind::Ellipse { x, y, w, h, width, color } => {
                        let pts: Vec<(f32, f32)> = (0..48)
                            .map(|i| {
                                let a = (i as f32) * std::f32::consts::TAU / 48.0;
                                (x + w * 0.5 + a.cos() * w * 0.5, y + h * 0.5 + a.sin() * h * 0.5)
                            })
                            .collect();
                        stroke_path(origin, &pts, true, *width, *color, window);
                    }
                    PaintKind::Segment { a, b, width, color } => {
                        stroke_path(origin, &[*a, *b], false, *width, *color, window);
                    }
                    PaintKind::Arrow { a, b, width, color } => {
                        let (shaft_end, p1, p2) = arrow_geometry(*a, *b, *width);
                        stroke_path(origin, &[*a, shaft_end], false, *width, *color, window);
                        fill_polygon(origin, &[*b, p1, p2], *color, window);
                    }
                    PaintKind::Polyline { pts, width, color } => {
                        if pts.len() == 1 {
                            let dot = circle_points(pts[0].0, pts[0].1, width * 0.5, 12);
                            fill_polygon(origin, &dot, *color, window);
                        } else {
                            stroke_path(origin, pts, false, *width, *color, window);
                        }
                    }
                    PaintKind::Bubble { x, y, w, h, tail, bg, border } => {
                        // Một contour khép kín duy nhất dùng chung với
                        // rasterizer: thân + đuôi liền mạch, không còn
                        // tam giác rời / cạnh cắt ngang chân đuôi.
                        let contour = speech_bubble_contour(*x, *y, *w, *h, *tail, 10.0);
                        fill_polygon(origin, &contour, *bg, window);
                        stroke_path(origin, &contour, true, 1.8, *border, window);
                    }
                    PaintKind::Step { c, r, tail, width, color } => {
                        if let Some(t) = tail {
                            stroke_path(origin, &[*c, *t], false, (*width * 0.7).max(2.0), *color, window);
                        }
                        let ring = circle_points(c.0, c.1, r + 2.5, 32);
                        fill_polygon(origin, &ring, hex(0xffffff), window);
                        let disc = circle_points(c.0, c.1, *r, 32);
                        fill_polygon(origin, &disc, *color, window);
                    }
                    PaintKind::BlurRect { x, y, w, h } => {
                        stroke_path(
                            origin,
                            &[(*x, *y), (*x + *w, *y), (*x + *w, *y + *h), (*x, *y + *h)],
                            true,
                            1.5,
                            hexa(0xffffff, 0.85),
                            window,
                        );
                    }
                }
            }

            if let Some((sx, sy, sw2, sh2)) = sel_xywh {
                if has_final_sel {
                    stroke_path(
                        origin,
                        &[(sx, sy), (sx + sw2, sy), (sx + sw2, sy + sh2), (sx, sy + sh2)],
                        true,
                        1.5,
                        accent,
                        window,
                    );
                    let hs = 9.0;
                    for &(hx, hy) in &handles {
                        fill_rect(origin, hx - hs * 0.5, hy - hs * 0.5, hs, hs, hex(0xffffff), window);
                        stroke_path(
                            origin,
                            &[
                                (hx - hs * 0.5, hy - hs * 0.5),
                                (hx + hs * 0.5, hy - hs * 0.5),
                                (hx + hs * 0.5, hy + hs * 0.5),
                                (hx - hs * 0.5, hy + hs * 0.5),
                            ],
                            true,
                            1.0,
                            hex(0x111827),
                            window,
                        );
                    }
                }
            }

            if let Some((tx, ty)) = tail_handle {
                let disc = circle_points(tx, ty, 6.0, 20);
                fill_polygon(origin, &disc, accent, window);
                let ring_pts = circle_points(tx, ty, 6.0, 20);
                stroke_path(origin, &ring_pts, true, 2.0, hex(0xffffff), window);
            }

            // Bong bóng đang sửa chữ: viền nhấn mỏng màu accent quanh thân.
            if let Some((bx, by, bw, bh)) = editing_bubble_rect {
                if let Some(path) = rounded_rect_path(origin, bx, by, bw, bh, 10.0, false) {
                    window.paint_path(path, accent);
                }
            }

            // Bong bóng đang chọn (không sửa chữ): khung chọn mảnh + tay cầm
            // vuông 9×9 đổi cỡ ở góc dưới-phải (đuôi vẫn kéo độc lập ở trên).
            if let Some((bx, by, bw, bh)) = selected_bubble_rect {
                stroke_path(
                    origin,
                    &[(bx, by), (bx + bw, by), (bx + bw, by + bh), (bx, by + bh)],
                    true,
                    1.5,
                    accent,
                    window,
                );
                let hs = 9.0;
                let (hx, hy) = (bx + bw, by + bh);
                fill_rect(origin, hx - hs * 0.5, hy - hs * 0.5, hs, hs, hex(0xffffff), window);
                stroke_path(
                    origin,
                    &[
                        (hx - hs * 0.5, hy - hs * 0.5),
                        (hx + hs * 0.5, hy - hs * 0.5),
                        (hx + hs * 0.5, hy + hs * 0.5),
                        (hx - hs * 0.5, hy + hs * 0.5),
                    ],
                    true,
                    1.0,
                    accent,
                    window,
                );
            }
        },
    )
    .absolute()
    .left_0()
    .top_0()
    .w(px(vp_w))
    .h(px(vp_h))
    .into_any_element()
}

/// Nhãn chữ GPUI cho Text/Bong bóng/Tem số (bỏ qua annotation đang sửa inline).
pub fn annotation_labels(
    state: &EditorState,
    vp_w: f32,
    vp_h: f32,
) -> Vec<gpui::AnyElement> {
    let (ox, oy, rw, rh) = state.image_rect(vp_w, vp_h);
    let rx = if state.img_w > 0.0 { rw / state.img_w } else { 1.0 };
    let ry = if state.img_h > 0.0 { rh / state.img_h } else { 1.0 };
    let mut out: Vec<gpui::AnyElement> = Vec::new();
    let editing = state.editing_text_id;
    for ann in &state.annotations {
        if Some(ann.id) == editing {
            continue;
        }
        match &ann.kind {
            AnnotationKind::Text { x, y, text } => {
                if text.trim().is_empty() {
                    continue;
                }
                let fs = font_size(ann.size_level) * rx;
                out.push(
                    div()
                        .absolute()
                        .left(px(ox + x * rx))
                        .top(px(oy + y * ry))
                        .child(
                            div()
                                .text_size(px(fs))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(hex(ann.color_rgb))
                                .child(text.clone()),
                        )
                        .into_any_element(),
                );
            }
            AnnotationKind::SpeechBubble {
                x,
                y,
                w,
                h,
                text,
                style,
                ..
            } => {
                if text.trim().is_empty() {
                    continue;
                }
                let (_, _, ink) = bubble_colors(*style, ann.color_rgb);
                let fs = font_size(ann.size_level) * rx;
                let pad = 10.0 * rx;
                out.push(
                    div()
                        .absolute()
                        .left(px(ox + x * rx + pad))
                        .top(px(oy + y * ry + pad))
                        .w(px((w * rx - pad * 2.0).max(24.0)))
                        .child(
                            div()
                                .text_size(px(fs))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(ink)
                                .child(text.clone()),
                        )
                        .into_any_element(),
                );
                let _ = h;
            }
            AnnotationKind::StepNumber { cx, cy, number, .. } => {
                let r = step_radius(ann.size_level) * rx;
                let mut fs = font_size(ann.size_level) * rx;
                if *number >= 10 {
                    fs *= 0.78;
                }
                out.push(
                    div()
                        .absolute()
                        .left(px(ox + cx * rx - r))
                        .top(px(oy + cy * ry - r))
                        .w(px(r * 2.0))
                        .h(px(r * 2.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .text_size(px(fs.min(r * 1.15).max(8.0)))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(hex(contrast_ink_rgb(ann.color_rgb)))
                                .child(number.to_string()),
                        )
                        .into_any_element(),
                );
            }
            _ => {}
        }
    }
    out
}

/// Mãàu hex `#RRGGBB` tại pixel ảnh `(ix, iy)` (đã kẹp trong ảnh).
pub fn pixel_hex(screen: &image::RgbaImage, ix: f32, iy: f32) -> (u32, i32, i32) {
    if screen.width() == 0 || screen.height() == 0 {
        return (0, 0, 0);
    }
    let x = (ix.round() as i32).clamp(0, screen.width() as i32 - 1);
    let y = (iy.round() as i32).clamp(0, screen.height() as i32 - 1);
    let p = screen.get_pixel(x as u32, y as u32);
    (((p[0] as u32) << 16) | ((p[1] as u32) << 8) | p[2] as u32, x, y)
}

/// Kính lúp pixel phóng đại quanh con trỏ: lưới pixel thật + dòng info
/// `(x, y) · #RRGGBB · {zoom}×`, tự lật sang góc đối diện khi sát mép.
pub fn build_loupe(
    state: &EditorState,
    screen: &image::RgbaImage,
    vp_w: f32,
    vp_h: f32,
    pal: Palette,
    lang: Lang,
) -> Option<gpui::AnyElement> {
    if screen.width() == 0 || screen.height() == 0 {
        return None;
    }
    let (cx, cy, rgb, px_i, py_i) = {
        let (rgb, x, y) = pixel_hex(screen, state.cursor_img.0, state.cursor_img.1);
        (state.cursor_img.0, state.cursor_img.1, rgb, x, y)
    };
    let _ = (cx, cy);
    let cell: f32 = match state.loupe_zoom {
        2 => 6.0,
        3 => 7.0,
        4 => 8.0,
        6 => 10.0,
        8 => 12.0,
        12 => 14.0,
        _ => 16.0,
    };
    let cols: i32 = 15;
    let half = cols / 2;
    let grid_w = cell * cols as f32;
    let info_h = 22.0;
    let box_w = grid_w + 12.0;
    let box_h = grid_w + info_h + 14.0;

    // Vị trí logic của con trỏ.
    let (cur_lx, cur_ly) = state.img_to_log(px_i as f32, py_i as f32, vp_w, vp_h);
    let mut bx = cur_lx + 18.0;
    let mut by = cur_ly + 18.0;
    if bx + box_w > vp_w - 4.0 {
        bx = cur_lx - box_w - 18.0;
    }
    if by + box_h > vp_h - 4.0 {
        by = cur_ly - box_h - 18.0;
    }
    bx = bx.clamp(4.0, (vp_w - box_w - 4.0).max(4.0));
    by = by.clamp(4.0, (vp_h - box_h - 4.0).max(4.0));

    let mut grid = div().flex().flex_col().gap(px(0.0));
    for dy in -half..=half {
        let mut row = div().flex().flex_row().gap(px(0.0));
        for dx in -half..=half {
            let sx = (px_i + dx).clamp(0, screen.width() as i32 - 1);
            let sy = (py_i + dy).clamp(0, screen.height() as i32 - 1);
            let p = screen.get_pixel(sx as u32, sy as u32);
            let cell_rgb = ((p[0] as u32) << 16) | ((p[1] as u32) << 8) | p[2] as u32;
            let center = dx == 0 && dy == 0;
            row = row.child(
                div()
                    .w(px(cell))
                    .h(px(cell))
                    .flex_shrink_0()
                    .bg(hex(cell_rgb))
                    .when(center, |d| d.border_2().border_color(hex(0xffffff))),
            );
        }
        grid = grid.child(row);
    }

    let info = format!(
        "({}, {}) · #{rgb:06X} · {}×",
        px_i, py_i, state.loupe_zoom
    );
    let _ = lang;
    Some(
        div()
            .absolute()
            .left(px(bx))
            .top(px(by))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .p(px(6.0))
            .rounded(px(8.0))
            .bg(pal.glass)
            .border_1()
            .border_color(pal.border_strong)
            .shadow_lg()
            .occlude()
            .child(grid)
            .child(
                div()
                    .h(px(info_h))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(pal.text)
                    .child(info),
            )
            .into_any_element(),
    )
}

/// Vùng chữ nhật logic của vùng chọn (tiện cho caller vẽ khung tham chiếu).
pub fn selection_log_rect(state: &EditorState, vp_w: f32, vp_h: f32) -> Option<CropRect> {
    state.selection_log(vp_w, vp_h)
}
