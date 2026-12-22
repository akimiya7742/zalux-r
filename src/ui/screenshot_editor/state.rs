//! Trạng thái thuần của editor chụp màn hình (Slice S7).
//!
//! Mọi `CropRect`/`Annotation` lưu bằng pixel ảnh gốc; chuyển đổi sang
//! logical viewport qua [`log_to_img`]/[`img_to_log`] nên miễn nhiễm Zoom
//! ứng dụng và HiDPI. File này không chạm GPUI để unit-test được toàn bộ
//! hit-testing, undo/redo, nudge 1px/10px, zoom kính lúp và neo toolbar.

use crate::app::screenshot_raster::{
    Annotation, AnnotationKind, BubbleStyle, BlurMode, CropRect, DrawTool, arrow_geometry,
    font_size, highlighter_width, step_radius, stroke_width,
};

/// Các mức phóng đại kính lúp pixel.
pub const LOUPE_ZOOM_LEVELS: [u8; 7] = [2, 3, 4, 6, 8, 12, 16];

/// 8 màu chuẩn của thanh thuộc tính chú thích ảnh chụp.
pub const PRESET_COLORS: [u32; 8] = [
    0xef4444, 0xf97316, 0xeab308, 0x22c55e, 0x0ea5e9, 0x8b5cf6, 0xffffff, 0x111827,
];

/// Tay cầm resize vùng chọn (8 hướng).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handle {
    NW,
    N,
    NE,
    E,
    SE,
    S,
    SW,
    W,
}

/// Góc neo cụm công cụ phía bên phải vùng chọn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Corner {
    TopRight,
    BottomRight,
}

/// Khung hiển thị ảnh trong viewport logical `(ox, oy, rw, rh)`.
/// Nếu tỷ lệ ảnh khớp viewport trong sai số 2%, lấp đầy `(0, 0, vp_w, vp_h)`.
/// Ngược lại (ảnh đa màn hình khác tỷ lệ cửa sổ), căn giữa kiểu Contain
/// để giữ nguyên tỷ lệ 1:1, tránh méo hình.
pub fn image_viewport_rect(vp_w: f32, vp_h: f32, img_w: f32, img_h: f32) -> (f32, f32, f32, f32) {
    let vw = vp_w.max(1.0);
    let vh = vp_h.max(1.0);
    if img_w <= 0.0 || img_h <= 0.0 {
        return (0.0, 0.0, vw, vh);
    }
    let img_aspect = img_w / img_h;
    let vp_aspect = vw / vh;
    if ((img_aspect - vp_aspect) / vp_aspect).abs() <= 0.02 {
        return (0.0, 0.0, vw, vh);
    }
    let scale = (vw / img_w).min(vh / img_h);
    let rw = (img_w * scale).max(1.0);
    let rh = (img_h * scale).max(1.0);
    let ox = (vw - rw) * 0.5;
    let oy = (vh - rh) * 0.5;
    (ox, oy, rw, rh)
}

/// Logical viewport -> pixel ảnh gốc.
pub fn log_to_img(lx: f32, ly: f32, vp_w: f32, vp_h: f32, img_w: f32, img_h: f32) -> (f32, f32) {
    let (ox, oy, rw, rh) = image_viewport_rect(vp_w, vp_h, img_w, img_h);
    let rw = rw.max(1.0);
    let rh = rh.max(1.0);
    ((lx - ox) * img_w / rw, (ly - oy) * img_h / rh)
}

/// Pixel ảnh gốc -> logical viewport.
pub fn img_to_log(ix: f32, iy: f32, vp_w: f32, vp_h: f32, img_w: f32, img_h: f32) -> (f32, f32) {
    let (ox, oy, rw, rh) = image_viewport_rect(vp_w, vp_h, img_w, img_h);
    if img_w <= 0.0 || img_h <= 0.0 {
        return (ix, iy);
    }
    (ox + ix * rw / img_w, oy + iy * rh / img_h)
}

/// Neo cụm công cụ ở góc phải vùng chọn (toạ độ logical của góc trái-trên cụm).
///
/// Bottom-right: ngay dưới mép dưới, căn phải với cạnh phải vùng chọn; tràn
/// cạnh dưới thì lật vào trong. Top-right: ngay trên mép trên; thiếu chỗ thì
/// lật vào trong. Kết quả luôn kẹp trong `[4, vp - bar - 4]`.
pub fn compute_corner_anchor(
    sel_log: CropRect,
    vp_w: f32,
    vp_h: f32,
    bar_w: f32,
    bar_h: f32,
    corner: Corner,
) -> (f32, f32) {
    let sel = sel_log.normalized();
    let right = sel.x + sel.w;
    let mut x = right - bar_w;
    let mut y = match corner {
        Corner::BottomRight => {
            let below = sel.y + sel.h + 8.0;
            if below + bar_h > vp_h - 4.0 {
                sel.y + sel.h - bar_h - 8.0
            } else {
                below
            }
        }
        Corner::TopRight => {
            let above = sel.y - bar_h - 8.0;
            if above < 4.0 {
                sel.y + 8.0
            } else {
                above
            }
        }
    };
    x = x.clamp(4.0, (vp_w - bar_w - 4.0).max(4.0));
    y = y.clamp(4.0, (vp_h - bar_h - 4.0).max(4.0));
    (x, y)
}

/// Khoá điểm cuối Arrow/Line theo bội số 45° khi giữ `Shift`.
pub fn snap_endpoint_45(x1: f32, y1: f32, x2: f32, y2: f32) -> (f32, f32) {
    let dx = x2 - x1;
    let dy = y2 - y1;
    let len = (dx * dx + dy * dy).sqrt();
    if len < 0.5 {
        return (x2, y2);
    }
    let step = std::f32::consts::FRAC_PI_4;
    let snapped = (dy.atan2(dx) / step).round() * step;
    (x1 + snapped.cos() * len, y1 + snapped.sin() * len)
}

/// Khoá vuông 1:1 cho Rect/Ellipse khi giữ `Shift` (giữ dấu hướng kéo).
pub fn lock_square(x1: f32, y1: f32, x2: f32, y2: f32) -> (f32, f32) {
    let dx = x2 - x1;
    let dy = y2 - y1;
    let side = dx.abs().max(dy.abs());
    let sx = if dx < 0.0 { -1.0 } else { 1.0 };
    let sy = if dy < 0.0 { -1.0 } else { 1.0 };
    (x1 + sx * side, y1 + sy * side)
}

/// Dịch mọi toạ độ của một annotation thêm `(dx, dy)`.
pub fn translate_annotation(ann: &mut Annotation, dx: f32, dy: f32) {
    match &mut ann.kind {
        AnnotationKind::Rect { x1, y1, x2, y2 }
        | AnnotationKind::Ellipse { x1, y1, x2, y2 }
        | AnnotationKind::Arrow { x1, y1, x2, y2 }
        | AnnotationKind::Line { x1, y1, x2, y2 } => {
            *x1 += dx;
            *y1 += dy;
            *x2 += dx;
            *y2 += dy;
        }
        AnnotationKind::Pen { points } | AnnotationKind::Highlighter { points } => {
            for p in points.iter_mut() {
                p.0 += dx;
                p.1 += dy;
            }
        }
        AnnotationKind::Text { x, y, .. } => {
            *x += dx;
            *y += dy;
        }
        AnnotationKind::SpeechBubble {
            x,
            y,
            tail_x,
            tail_y,
            ..
        } => {
            *x += dx;
            *y += dy;
            *tail_x += dx;
            *tail_y += dy;
        }
        AnnotationKind::StepNumber { cx, cy, tail, .. } => {
            *cx += dx;
            *cy += dy;
            if let Some(t) = tail {
                t.0 += dx;
                t.1 += dy;
            }
        }
        AnnotationKind::Blur {
            x1,
            y1,
            x2,
            y2,
            ..
        } => {
            *x1 += dx;
            *y1 += dy;
            *x2 += dx;
            *y2 += dy;
        }
    }
}

/// Hộp biên `(x, y, w, h)` xấp xỉ của một annotation (để kẹp khi di chuyển).
pub fn annotation_bounds(ann: &Annotation) -> Option<(f32, f32, f32, f32)> {
    let (x0, y0, x1, y1) = match &ann.kind {
        AnnotationKind::Rect { x1, y1, x2, y2 }
        | AnnotationKind::Ellipse { x1, y1, x2, y2 }
        | AnnotationKind::Arrow { x1, y1, x2, y2 }
        | AnnotationKind::Line { x1, y1, x2, y2 }
        | AnnotationKind::Blur { x1, y1, x2, y2, .. } => {
            (x1.min(*x2), y1.min(*y2), x1.max(*x2), y1.max(*y2))
        }
        AnnotationKind::Pen { points } | AnnotationKind::Highlighter { points } => {
            if points.is_empty() {
                return None;
            }
            let mut a = (f32::INFINITY, f32::INFINITY);
            let mut b = (f32::NEG_INFINITY, f32::NEG_INFINITY);
            for p in points {
                a.0 = a.0.min(p.0);
                a.1 = a.1.min(p.1);
                b.0 = b.0.max(p.0);
                b.1 = b.1.max(p.1);
            }
            (a.0, a.1, b.0, b.1)
        }
        AnnotationKind::Text { x, y, text } => {
            let fs = font_size(ann.size_level);
            let lines = text.split('\n').count().max(1) as f32;
            let max_chars = text
                .split('\n')
                .map(|l| l.chars().count())
                .max()
                .unwrap_or(0) as f32;
            (
                *x,
                *y,
                *x + (max_chars * fs * 0.55).max(fs),
                *y + lines * fs * 1.3,
            )
        }
        AnnotationKind::SpeechBubble {
            x,
            y,
            w,
            h,
            tail_x,
            tail_y,
            ..
        } => (
            (*x).min(*tail_x),
            (*y).min(*tail_y),
            (*x + *w).max(*tail_x),
            (*y + *h).max(*tail_y),
        ),
        AnnotationKind::StepNumber { cx, cy, tail, .. } => {
            let r = step_radius(ann.size_level);
            let (mut a, mut b) = ((*cx - r, *cy - r), (*cx + r, *cy + r));
            if let Some(t) = tail {
                a.0 = a.0.min(t.0);
                a.1 = a.1.min(t.1);
                b.0 = b.0.max(t.0);
                b.1 = b.1.max(t.1);
            }
            (a.0, a.1, b.0, b.1)
        }
    };
    Some((x0, y0, x1 - x0, y1 - y0))
}

fn dist_point_segment(px: f32, py: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let len2 = dx * dx + dy * dy;
    let t = if len2 <= f32::EPSILON {
        0.0
    } else {
        (((px - a.0) * dx + (py - a.1) * dy) / len2).clamp(0.0, 1.0)
    };
    let cx = a.0 + dx * t;
    let cy = a.1 + dy * t;
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

fn point_in_triangle(px: f32, py: f32, a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> bool {
    let sign = |p1: (f32, f32), p2: (f32, f32), p3: (f32, f32)| {
        (p1.0 - p3.0) * (p2.1 - p3.1) - (p2.0 - p3.0) * (p1.1 - p3.1)
    };
    let d1 = sign((px, py), a, b);
    let d2 = sign((px, py), b, c);
    let d3 = sign((px, py), c, a);
    let neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
    let pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
    !(neg && pos)
}

/// Trạng thái editor: vùng chọn, annotation, công cụ, lịch sử, kính lúp.
pub struct EditorState {
    pub img_w: f32,
    pub img_h: f32,
    pub selection: Option<CropRect>,
    /// Vùng chọn đang kéo dở (trước khi chốt bằng chuột lên).
    pub draft_selection: Option<CropRect>,
    pub annotations: Vec<Annotation>,
    /// Nét vẽ đang kéo dở, chốt vào `annotations` khi thả chuột.
    pub draft: Option<Annotation>,
    pub tool: DrawTool,
    pub current_color: u32,
    pub size_level: u8,
    pub blur_mode: BlurMode,
    pub blur_strength: u8,
    pub bubble_style: BubbleStyle,
    pub next_step: u32,
    pub next_id: u64,
    pub undo_stack: Vec<(Vec<Annotation>, u32)>,
    pub redo_stack: Vec<(Vec<Annotation>, u32)>,
    pub selected_ann_id: Option<u64>,
    pub editing_text_id: Option<u64>,
    pub loupe_zoom: u8,
    /// Toạ độ con trỏ trong không gian ảnh (để mũi tên dịch từng pixel khi
    /// chưa có vùng chọn, và kính lúp bám theo).
    pub cursor_img: (f32, f32),
    /// Hook OCR (Slice editor đặt trạng thái; engine nối sau).
    pub ocr_busy: bool,
}

impl EditorState {
    pub fn new(img_w: f32, img_h: f32) -> Self {
        Self {
            img_w: img_w.max(1.0),
            img_h: img_h.max(1.0),
            selection: None,
            draft_selection: None,
            annotations: Vec::new(),
            draft: None,
            tool: DrawTool::Select,
            current_color: PRESET_COLORS[0],
            size_level: 1,
            blur_mode: BlurMode::Mosaic,
            blur_strength: 1,
            bubble_style: BubbleStyle::Light,
            next_step: 1,
            next_id: 1,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            selected_ann_id: None,
            editing_text_id: None,
            loupe_zoom: 4,
            cursor_img: (0.0, 0.0),
            ocr_busy: false,
        }
    }

    pub fn image_rect(&self, vp_w: f32, vp_h: f32) -> (f32, f32, f32, f32) {
        image_viewport_rect(vp_w, vp_h, self.img_w, self.img_h)
    }

    pub fn log_to_img(&self, lx: f32, ly: f32, vp_w: f32, vp_h: f32) -> (f32, f32) {
        log_to_img(lx, ly, vp_w, vp_h, self.img_w, self.img_h)
    }

    pub fn img_to_log(&self, ix: f32, iy: f32, vp_w: f32, vp_h: f32) -> (f32, f32) {
        img_to_log(ix, iy, vp_w, vp_h, self.img_w, self.img_h)
    }

    /// Vùng chọn đã chốt ở toạ độ logical (để vẽ và neo toolbar).
    pub fn selection_log(&self, vp_w: f32, vp_h: f32) -> Option<CropRect> {
        self.selection.map(|s| {
            let (x, y) = self.img_to_log(s.x, s.y, vp_w, vp_h);
            let (x2, y2) = self.img_to_log(s.x + s.w, s.y + s.h, vp_w, vp_h);
            CropRect { x, y, w: x2 - x, h: y2 - y }
        })
    }

    /// Vùng chọn đang hiển thị (đã chốt hoặc đang kéo dở).
    pub fn visible_selection_log(&self, vp_w: f32, vp_h: f32) -> Option<CropRect> {
        if let Some(s) = self.selection_log(vp_w, vp_h) {
            return Some(s);
        }
        self.draft_selection.map(|s| {
            let (x, y) = self.img_to_log(s.x, s.y, vp_w, vp_h);
            let (x2, y2) = self.img_to_log(s.x + s.w, s.y + s.h, vp_w, vp_h);
            CropRect { x, y, w: x2 - x, h: y2 - y }
        })
    }

    /// Điểm neo cụm công cụ theo góc (logical), `None` khi chưa có vùng chọn.
    pub fn corner_anchor(
        &self,
        corner: Corner,
        vp_w: f32,
        vp_h: f32,
        bar_w: f32,
        bar_h: f32,
    ) -> Option<(f32, f32)> {
        let sel = self.selection_log(vp_w, vp_h)?;
        Some(compute_corner_anchor(sel, vp_w, vp_h, bar_w, bar_h, corner))
    }

    pub fn select_all(&mut self) {
        self.selection = Some(CropRect { x: 0.0, y: 0.0, w: self.img_w, h: self.img_h });
        self.draft_selection = None;
    }

    // -- Lịch sử ----------------------------------------------------------

    /// Lưu snapshot trước thay đổi (gọi một lần đầu mỗi cử chỉ kéo).
    pub fn snapshot(&mut self) {
        self.undo_stack.push((self.annotations.clone(), self.next_step));
        if self.undo_stack.len() > 60 {
            self.undo_stack.remove(0);
        }
        self.redo_stack.clear();
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    fn restore(&mut self, anns: Vec<Annotation>, next_step: u32) {
        self.annotations = anns;
        self.next_step = next_step.max(1);
        self.draft = None;
        if let Some(id) = self.selected_ann_id {
            if !self.annotations.iter().any(|a| a.id == id) {
                self.selected_ann_id = None;
            }
        }
        if let Some(id) = self.editing_text_id {
            if !self.annotations.iter().any(|a| a.id == id) {
                self.editing_text_id = None;
            }
        }
    }

    pub fn undo(&mut self) -> bool {
        let Some((anns, step)) = self.undo_stack.pop() else {
            return false;
        };
        let current = (self.annotations.clone(), self.next_step);
        self.redo_stack.push(current);
        self.restore(anns, step);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some((anns, step)) = self.redo_stack.pop() else {
            return false;
        };
        let current = (self.annotations.clone(), self.next_step);
        self.undo_stack.push(current);
        self.restore(anns, step);
        true
    }

    // -- Annotation -------------------------------------------------------

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    /// Tạo annotation với màu/cỡ hiện hành và chốt ngay (không snapshot;
    /// caller tự gọi [`Self::snapshot`] đầu cử chỉ nếu cần undo).
    pub fn commit_kind(&mut self, kind: AnnotationKind) -> u64 {
        let id = self.alloc_id();
        self.annotations.push(Annotation {
            id,
            color_rgb: self.current_color,
            size_level: self.size_level,
            kind,
        });
        self.selected_ann_id = Some(id);
        id
    }

    /// Thêm annotation kèm snapshot undo (thao tác tức thì một nhịp).
    pub fn add_kind(&mut self, kind: AnnotationKind) -> u64 {
        self.snapshot();
        self.commit_kind(kind)
    }

    /// Đặt tem đánh số bước tiếp theo (tự tăng) kèm snapshot undo.
    pub fn add_step_number(&mut self, cx: f32, cy: f32, tail: Option<(f32, f32)>) -> u64 {
        self.snapshot();
        let number = self.next_step;
        self.next_step = self.next_step.wrapping_add(1).max(1);
        let id = self.alloc_id();
        self.annotations.push(Annotation {
            id,
            color_rgb: self.current_color,
            size_level: self.size_level,
            kind: AnnotationKind::StepNumber { cx, cy, number, tail },
        });
        self.selected_ann_id = Some(id);
        id
    }

    /// Đặt lại bộ đếm bước về 1 (có snapshot undo).
    pub fn reset_step_counter(&mut self) {
        if self.next_step != 1 {
            self.snapshot();
            self.next_step = 1;
        }
    }

    pub fn clear_annotations(&mut self) {
        if self.annotations.is_empty() {
            return;
        }
        self.snapshot();
        self.annotations.clear();
        self.selected_ann_id = None;
        self.editing_text_id = None;
    }

    pub fn delete_selected(&mut self) -> bool {
        let Some(id) = self.selected_ann_id else {
            return false;
        };
        self.snapshot();
        self.annotations.retain(|a| a.id != id);
        self.selected_ann_id = None;
        if self.editing_text_id == Some(id) {
            self.editing_text_id = None;
        }
        true
    }

    pub fn remove_annotation(&mut self, id: u64) {
        self.annotations.retain(|a| a.id != id);
        if self.selected_ann_id == Some(id) {
            self.selected_ann_id = None;
        }
        if self.editing_text_id == Some(id) {
            self.editing_text_id = None;
        }
    }

    pub fn annotation(&self, id: u64) -> Option<&Annotation> {
        self.annotations.iter().find(|a| a.id == id)
    }

    pub fn annotation_mut(&mut self, id: u64) -> Option<&mut Annotation> {
        self.annotations.iter_mut().find(|a| a.id == id)
    }

    /// Chuyển annotation theo `(dx, dy)` đã kẹp để không rời khỏi ảnh.
    pub fn move_annotation_by(&mut self, id: u64, dx: f32, dy: f32) {
        let Some(bounds) = self.annotation(id).and_then(annotation_bounds) else {
            return;
        };
        let (x, y, w, h) = bounds;
        let cdx = if w >= self.img_w {
            -x
        } else {
            dx.clamp(-x, self.img_w - (x + w))
        };
        let cdy = if h >= self.img_h {
            -y
        } else {
            dy.clamp(-y, self.img_h - (y + h))
        };
        if let Some(ann) = self.annotation_mut(id) {
            translate_annotation(ann, cdx, cdy);
        }
    }

    /// Đặt lại đầu đuôi mũi nhọn của bong bóng/tem số (kéo độc lập).
    pub fn set_annotation_tail(&mut self, id: u64, tx: f32, ty: f32) {
        let (img_w, img_h) = (self.img_w, self.img_h);
        if let Some(ann) = self.annotation_mut(id) {
            match &mut ann.kind {
                AnnotationKind::SpeechBubble { tail_x, tail_y, .. } => {
                    *tail_x = tx.clamp(0.0, img_w);
                    *tail_y = ty.clamp(0.0, img_h);
                }
                AnnotationKind::StepNumber { tail, .. } => {
                    *tail = Some((tx.clamp(0.0, img_w), ty.clamp(0.0, img_h)));
                }
                _ => {}
            }
        }
    }

    // -- Hit testing ------------------------------------------------------

    /// Kiểm tra annotation có chứa điểm ảnh `(ix, iy)` không (sai số `tol` px ảnh).
    fn annotation_hit(ann: &Annotation, ix: f32, iy: f32, tol: f32) -> bool {
        match &ann.kind {
            AnnotationKind::Rect { x1, y1, x2, y2 } => {
                let (rx0, ry0) = (x1.min(*x2), y1.min(*y2));
                let (rx1, ry1) = (x1.max(*x2), y1.max(*y2));
                let inside = ix >= rx0 - tol && ix <= rx1 + tol && iy >= ry0 - tol && iy <= ry1 + tol;
                if inside {
                    return true;
                }
                let corners = [(rx0, ry0), (rx1, ry0), (rx1, ry1), (rx0, ry1)];
                (0..4).any(|i| {
                    dist_point_segment(ix, iy, corners[i], corners[(i + 1) % 4])
                        <= tol.max(stroke_width(ann.size_level) * 0.5)
                })
            }
            AnnotationKind::Ellipse { x1, y1, x2, y2 } => {
                let cx = (x1 + x2) * 0.5;
                let cy = (y1 + y2) * 0.5;
                let rx = ((x2 - x1) * 0.5).abs() + tol;
                let ry = ((y2 - y1) * 0.5).abs() + tol;
                if rx <= 0.0 || ry <= 0.0 {
                    return false;
                }
                ((ix - cx) / rx).powi(2) + ((iy - cy) / ry).powi(2) <= 1.0
            }
            AnnotationKind::Line { x1, y1, x2, y2 } | AnnotationKind::Arrow { x1, y1, x2, y2 } => {
                if dist_point_segment(ix, iy, (*x1, *y1), (*x2, *y2))
                    <= tol.max(stroke_width(ann.size_level) * 0.5)
                {
                    return true;
                }
                if matches!(ann.kind, AnnotationKind::Arrow { .. }) {
                    // Đầu mũi tên: tam giác quanh điểm cuối.
                    let (_, p1, p2) =
                        arrow_geometry((*x1, *y1), (*x2, *y2), stroke_width(ann.size_level));
                    return point_in_triangle(ix, iy, (*x2, *y2), p1, p2);
                }
                false
            }
            AnnotationKind::Pen { points } => points
                .windows(2)
                .any(|s| dist_point_segment(ix, iy, s[0], s[1]) <= tol.max(stroke_width(ann.size_level) * 0.5))
                || (points.len() == 1
                    && dist_point_segment(ix, iy, points[0], points[0]) <= tol),
            AnnotationKind::Highlighter { points } => {
                let t = tol.max(highlighter_width(ann.size_level) * 0.5);
                points.windows(2).any(|s| dist_point_segment(ix, iy, s[0], s[1]) <= t)
                    || (points.len() == 1 && dist_point_segment(ix, iy, points[0], points[0]) <= t)
            }
            AnnotationKind::Text { x, y, text } => {
                let fs = font_size(ann.size_level);
                let lines = text.split('\n').count().max(1) as f32;
                let max_chars = text.split('\n').map(|l| l.chars().count()).max().unwrap_or(0) as f32;
                let w = (max_chars * fs * 0.55).max(fs) + tol;
                let h = lines * fs * 1.3 + tol;
                ix >= x - tol && ix <= x + w && iy >= y - tol && iy <= y + h
            }
            AnnotationKind::SpeechBubble {
                x,
                y,
                w,
                h,
                tail_x,
                tail_y,
                ..
            } => {
                let in_body = ix >= x - tol
                    && ix <= x + w + tol
                    && iy >= y - tol
                    && iy <= y + h + tol;
                if in_body {
                    return true;
                }
                // Đuôi tam giác: kiểm tra trong tam giác hoặc gần đoạn đuôi.
                let near = (tail_x.clamp(*x, x + w), tail_y.clamp(*y, y + h));
                point_in_triangle(ix, iy, (*tail_x, *tail_y), near, (near.0, near.1))
                    || dist_point_segment(ix, iy, (*tail_x, *tail_y), near) <= tol + 2.0
                    || ((ix - tail_x).powi(2) + (iy - tail_y).powi(2)).sqrt() <= tol + 6.0
            }
            AnnotationKind::StepNumber { cx, cy, tail, .. } => {
                let r = step_radius(ann.size_level) + tol + 2.0;
                if ((ix - cx).powi(2) + (iy - cy).powi(2)).sqrt() <= r {
                    return true;
                }
                if let Some(t) = tail {
                    return dist_point_segment(ix, iy, (*cx, *cy), *t) <= tol + 2.0;
                }
                false
            }
            AnnotationKind::Blur { x1, y1, x2, y2, .. } => {
                let (rx0, ry0) = (x1.min(*x2), y1.min(*y2));
                let (rx1, ry1) = (x1.max(*x2), y1.max(*y2));
                ix >= rx0 - tol && ix <= rx1 + tol && iy >= ry0 - tol && iy <= ry1 + tol
            }
        }
    }

    /// Tìm annotation trên cùng (z-order ngược) chứa điểm ảnh.
    pub fn hit_test(&self, ix: f32, iy: f32, tol: f32) -> Option<u64> {
        self.annotations
            .iter()
            .rev()
            .find(|a| Self::annotation_hit(a, ix, iy, tol))
            .map(|a| a.id)
    }

    /// Đầu đuôi mũi nhọn độc lập của bong bóng/tem số tại điểm ảnh.
    pub fn hit_test_tail(&self, ix: f32, iy: f32, tol: f32) -> Option<u64> {
        let t = tol + 6.0;
        self.annotations
            .iter()
            .rev()
            .find(|a| match &a.kind {
                AnnotationKind::SpeechBubble { tail_x, tail_y, .. } => {
                    ((*tail_x - ix).powi(2) + (*tail_y - iy).powi(2)).sqrt() <= t
                }
                AnnotationKind::StepNumber { tail: Some(tail), .. } => {
                    ((tail.0 - ix).powi(2) + (tail.1 - iy).powi(2)).sqrt() <= t
                }
                _ => false,
            })
            .map(|a| a.id)
    }

    /// Tay cầm đổi cỡ góc dưới-phải `(x + w, y + h)` của bong bóng đang chọn:
    /// trúng khi điểm ảnh nằm trong biên `tol + 4.0` quanh góc đó.
    pub fn hit_test_bubble_resize(&self, ix: f32, iy: f32, tol: f32) -> Option<u64> {
        let id = self.selected_ann_id?;
        let ann = self.annotation(id)?;
        if let AnnotationKind::SpeechBubble { x, y, w, h, .. } = &ann.kind {
            let t = tol + 4.0;
            let (cx, cy) = (*x + *w, *y + *h);
            if (ix - cx).abs() <= t && (iy - cy).abs() <= t {
                return Some(id);
            }
        }
        None
    }

    /// Đổi kích thước bong bóng theo góc dưới-phải `(ix, iy)`, kẹp tối thiểu
    /// `(min_w, min_h)` và không vượt biên phải/dưới của ảnh.
    pub fn resize_bubble(&mut self, id: u64, ix: f32, iy: f32, min_w: f32, min_h: f32) {
        let (img_w, img_h) = (self.img_w, self.img_h);
        if let Some(ann) = self.annotation_mut(id) {
            if let AnnotationKind::SpeechBubble { x, y, w, h, .. } = &mut ann.kind {
                *w = (ix - *x).clamp(min_w, (img_w - *x).max(min_w));
                *h = (iy - *y).clamp(min_h, (img_h - *y).max(min_h));
            }
        }
    }

    /// Toạ độ 8 tay cầm resize trong không gian ảnh.
    pub fn handle_points(&self) -> Option<Vec<(Handle, f32, f32)>> {
        let s = self.selection?;
        let (x, y, x2, y2) = (s.x, s.y, s.x + s.w, s.y + s.h);
        let (mx, my) = ((x + x2) * 0.5, (y + y2) * 0.5);
        Some(vec![
            (Handle::NW, x, y),
            (Handle::N, mx, y),
            (Handle::NE, x2, y),
            (Handle::E, x2, my),
            (Handle::SE, x2, y2),
            (Handle::S, mx, y2),
            (Handle::SW, x, y2),
            (Handle::W, x, my),
        ])
    }

    /// Tay cầm tại điểm ảnh, vùng bắt `tol` px ảnh quanh mép/góc.
    pub fn hit_handle(&self, ix: f32, iy: f32, tol: f32) -> Option<Handle> {
        let pts = self.handle_points()?;
        // Ưu tiên góc trước cạnh giữa khi vùng chồng lấp.
        let order = [Handle::NW, Handle::NE, Handle::SE, Handle::SW, Handle::N, Handle::E, Handle::S, Handle::W];
        for want in order {
            if let Some(&(_, hx, hy)) = pts.iter().find(|(h, _, _)| *h == want) {
                if (ix - hx).abs() <= tol && (iy - hy).abs() <= tol {
                    return Some(want);
                }
            }
        }
        None
    }

    /// Kéo tay cầm: giữ cạnh đối diện, kích thước tối thiểu 8×8.
    pub fn resize_selection(&mut self, handle: Handle, ix: f32, iy: f32) {
        let Some(s) = self.selection else { return };
        let (mut x, mut y, mut x2, mut y2) = (s.x, s.y, s.x + s.w, s.y + s.h);
        match handle {
            Handle::NW => {
                x = ix.min(x2 - 8.0);
                y = iy.min(y2 - 8.0);
            }
            Handle::N => {
                y = iy.min(y2 - 8.0);
            }
            Handle::NE => {
                x2 = ix.max(x + 8.0);
                y = iy.min(y2 - 8.0);
            }
            Handle::E => {
                x2 = ix.max(x + 8.0);
            }
            Handle::SE => {
                x2 = ix.max(x + 8.0);
                y2 = iy.max(y + 8.0);
            }
            Handle::S => {
                y2 = iy.max(y + 8.0);
            }
            Handle::SW => {
                x = ix.min(x2 - 8.0);
                y2 = iy.max(y + 8.0);
            }
            Handle::W => {
                x = ix.min(x2 - 8.0);
            }
        }
        self.selection = Some(
            CropRect { x, y, w: x2 - x, h: y2 - y }
                .normalized()
                .clamped(self.img_w, self.img_h),
        );
    }

    /// Dịch vùng chọn, kẹp trong ảnh.
    pub fn move_selection_by(&mut self, dx: f32, dy: f32) {
        if let Some(s) = self.selection {
            let nx = (s.x + dx).clamp(0.0, (self.img_w - s.w).max(0.0));
            let ny = (s.y + dy).clamp(0.0, (self.img_h - s.h).max(0.0));
            self.selection = Some(CropRect { x: nx, y: ny, w: s.w, h: s.h });
        }
    }

    // -- Phím mũi tên / kính lúp -------------------------------------------

    /// Dịch bằng phím mũi tên: ưu tiên annotation đang chọn; không thì vùng
    /// chọn (`resize = true` khi giữ `Ctrl/Cmd`); cuối cùng là con trỏ kính lúp.
    pub fn nudge(&mut self, dx: f32, dy: f32, resize: bool) {
        if let Some(id) = self.selected_ann_id {
            if self.annotation(id).is_some() {
                self.move_annotation_by(id, dx, dy);
                return;
            }
            self.selected_ann_id = None;
        }
        if let Some(s) = self.selection {
            if resize {
                let w = (s.w + dx).clamp(8.0, (self.img_w - s.x).max(8.0));
                let h = (s.h + dy).clamp(8.0, (self.img_h - s.y).max(8.0));
                self.selection = Some(CropRect { x: s.x, y: s.y, w, h });
            } else {
                self.move_selection_by(dx, dy);
            }
            return;
        }
        self.cursor_img = (
            (self.cursor_img.0 + dx).clamp(0.0, (self.img_w - 1.0).max(0.0)),
            (self.cursor_img.1 + dy).clamp(0.0, (self.img_h - 1.0).max(0.0)),
        );
    }

    /// Tăng một mức zoom kính lúp (cuộn lên), kẹp tối đa 16×.
    pub fn loupe_zoom_in(&mut self) {
        let idx = LOUPE_ZOOM_LEVELS.iter().position(|&z| z >= self.loupe_zoom).unwrap_or(2);
        let next = (idx + 1).min(LOUPE_ZOOM_LEVELS.len() - 1);
        self.loupe_zoom = LOUPE_ZOOM_LEVELS[next];
    }

    /// Giảm một mức zoom kính lúp (cuộn xuống), kẹp tối thiểu 2×.
    pub fn loupe_zoom_out(&mut self) {
        let idx = LOUPE_ZOOM_LEVELS.iter().position(|&z| z >= self.loupe_zoom).unwrap_or(2);
        let cur = LOUPE_ZOOM_LEVELS[idx.min(LOUPE_ZOOM_LEVELS.len() - 1)];
        if self.loupe_zoom != cur {
            self.loupe_zoom = cur;
            return;
        }
        if idx > 0 {
            self.loupe_zoom = LOUPE_ZOOM_LEVELS[idx - 1];
        }
    }

    /// Cuộn chuột đổi zoom kính lúp (`up = true` khi cuộn lên).
    pub fn on_loupe_scroll(&mut self, up: bool) {
        if up {
            self.loupe_zoom_in();
        } else {
            self.loupe_zoom_out();
        }
    }

    pub fn set_tool(&mut self, tool: DrawTool) {
        self.tool = tool;
    }

    pub fn set_color(&mut self, rgb: u32) {
        self.current_color = rgb & 0x00ff_ffff;
        let color = self.current_color;
        if let Some(id) = self.selected_ann_id {
            if let Some(ann) = self.annotation_mut(id) {
                ann.color_rgb = color;
            }
        }
    }

    pub fn set_size_level(&mut self, level: u8) {
        self.size_level = level.min(3);
        let size = self.size_level;
        if let Some(id) = self.selected_ann_id {
            if let Some(ann) = self.annotation_mut(id) {
                ann.size_level = size;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_with_selection() -> EditorState {
        let mut st = EditorState::new(800.0, 600.0);
        st.selection = Some(CropRect { x: 100.0, y: 80.0, w: 200.0, h: 120.0 });
        st
    }

    #[test]
    fn editor_undo_redo_and_step_counter_stay_consistent() {
        let mut st = EditorState::new(800.0, 600.0);
        let id1 = st.add_step_number(100.0, 100.0, None);
        let id2 = st.add_step_number(200.0, 100.0, Some((180.0, 140.0)));
        assert_ne!(id1, id2);
        assert_eq!(st.annotations.len(), 2);
        assert_eq!(st.next_step, 3);
        match &st.annotations[1].kind {
            AnnotationKind::StepNumber { number, .. } => assert_eq!(*number, 2),
            other => panic!("unexpected kind {other:?}"),
        }
        assert!(st.undo());
        assert_eq!(st.annotations.len(), 1);
        assert_eq!(st.next_step, 2, "undo phải đồng bộ bộ đếm bước");
        assert!(st.redo());
        assert_eq!(st.annotations.len(), 2);
        assert_eq!(st.next_step, 3);
        assert!(st.undo());
        assert!(st.undo());
        assert_eq!(st.annotations.len(), 0);
        assert_eq!(st.next_step, 1);
        assert!(!st.undo());
        // Xoá hết nét vẽ cũng undo được.
        assert!(st.redo());
        st.snapshot();
        st.clear_annotations();
        assert!(st.annotations.is_empty());
        assert!(st.undo());
        assert_eq!(st.annotations.len(), 1);
    }

    #[test]
    fn editor_arrow_nudges_selection_and_annotation_by_1px_and_10px() {
        let mut st = state_with_selection();
        // Dịch vùng chọn 1px rồi 10px (Shift do caller nhân bước).
        st.nudge(1.0, 0.0, false);
        assert_eq!(st.selection.unwrap().x, 101.0);
        st.nudge(10.0, 0.0, false);
        assert_eq!(st.selection.unwrap().x, 111.0);
        st.nudge(0.0, -10.0, false);
        assert_eq!(st.selection.unwrap().y, 70.0);
        // Ctrl/Cmd + mũi tên: đổi kích thước 1px.
        st.nudge(1.0, 1.0, true);
        assert_eq!(st.selection.unwrap().w, 201.0);
        assert_eq!(st.selection.unwrap().h, 121.0);
        // Đang chọn annotation: dịch annotation, vùng chọn đứng yên.
        let id = st.add_kind(AnnotationKind::Rect { x1: 150.0, y1: 120.0, x2: 190.0, y2: 160.0 });
        st.selected_ann_id = Some(id);
        let sel_before = st.selection.unwrap();
        st.nudge(1.0, 0.0, false);
        st.nudge(10.0, 0.0, false);
        match &st.annotation(id).unwrap().kind {
            AnnotationKind::Rect { x1, .. } => assert_eq!(*x1, 161.0),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(st.selection.unwrap(), sel_before);
        // Kẹp biên: annotation không rời khỏi ảnh.
        st.nudge(-1000.0, 0.0, false);
        match &st.annotation(id).unwrap().kind {
            AnnotationKind::Rect { x1, .. } => assert_eq!(*x1, 0.0),
            other => panic!("unexpected {other:?}"),
        }
        // Chưa có vùng chọn: dịch con trỏ kính lúp từng pixel.
        let mut st2 = EditorState::new(100.0, 80.0);
        st2.nudge(1.0, 0.0, false);
        assert_eq!(st2.cursor_img, (1.0, 0.0));
        st2.nudge(10.0, 10.0, false);
        assert_eq!(st2.cursor_img, (11.0, 10.0));
        st2.nudge(-99.0, 0.0, false);
        assert_eq!(st2.cursor_img.0, 0.0);
    }

    #[test]
    fn editor_loupe_zoom_scroll_clamps_between_2x_and_16x() {
        let mut st = EditorState::new(800.0, 600.0);
        assert_eq!(st.loupe_zoom, 4);
        st.on_loupe_scroll(true);
        assert_eq!(st.loupe_zoom, 6);
        st.on_loupe_scroll(false);
        assert_eq!(st.loupe_zoom, 4);
        st.on_loupe_scroll(false);
        assert_eq!(st.loupe_zoom, 3);
        st.on_loupe_scroll(false);
        assert_eq!(st.loupe_zoom, 2);
        st.on_loupe_scroll(false);
        assert_eq!(st.loupe_zoom, 2, "kẹp tối thiểu 2x");
        for _ in 0..10 {
            st.on_loupe_scroll(true);
        }
        assert_eq!(st.loupe_zoom, 16, "kẹp tối đa 16x");
        st.on_loupe_scroll(false);
        assert_eq!(st.loupe_zoom, 12);
    }

    #[test]
    fn editor_corner_toolbar_clamps_and_flips_inside_viewport() {
        // Bottom-right thường: ngay dưới mép dưới, căn phải cạnh phải.
        let sel = CropRect { x: 100.0, y: 100.0, w: 400.0, h: 300.0 };
        let (x, y) = compute_corner_anchor(sel, 800.0, 600.0, 300.0, 80.0, Corner::BottomRight);
        assert_eq!(x, 200.0);
        assert_eq!(y, 408.0);
        // Sát đáy: lật lên trong vùng chọn.
        let sel = CropRect { x: 100.0, y: 500.0, w: 400.0, h: 90.0 };
        let (x, y) = compute_corner_anchor(sel, 800.0, 600.0, 300.0, 80.0, Corner::BottomRight);
        assert_eq!(x, 200.0);
        assert_eq!(y, 502.0);
        // Top-right thường: ngay trên mép trên.
        let sel = CropRect { x: 100.0, y: 100.0, w: 400.0, h: 300.0 };
        let (x, y) = compute_corner_anchor(sel, 800.0, 600.0, 120.0, 36.0, Corner::TopRight);
        assert_eq!(x, 380.0);
        assert_eq!(y, 56.0);
        // Sát đỉnh: lật vào trong.
        let sel = CropRect { x: 100.0, y: 10.0, w: 400.0, h: 300.0 };
        let (_, y) = compute_corner_anchor(sel, 800.0, 600.0, 120.0, 36.0, Corner::TopRight);
        assert_eq!(y, 18.0);
        // Vùng chọn hẹp sát trái: cụm tràn trái vẫn kẹp trong viewport.
        let sel = CropRect { x: 0.0, y: 100.0, w: 50.0, h: 100.0 };
        let (x, _) = compute_corner_anchor(sel, 800.0, 600.0, 300.0, 80.0, Corner::BottomRight);
        assert_eq!(x, 4.0);
        // Cụm rộng hơn cả viewport: vẫn kẹp về mép an toàn.
        let (x, y) = compute_corner_anchor(sel, 200.0, 150.0, 300.0, 80.0, Corner::BottomRight);
        assert!(x >= 4.0 && y >= 4.0);
    }

    #[test]
    fn editor_hit_test_selects_speech_bubble_tail_independently() {
        let mut st = state_with_selection();
        let bubble = st.add_kind(AnnotationKind::SpeechBubble {
            x: 150.0,
            y: 120.0,
            w: 120.0,
            h: 60.0,
            tail_x: 200.0,
            tail_y: 230.0,
            text: "Chú thích".to_string(),
            style: BubbleStyle::Light,
        });
        let step = st.add_step_number(320.0, 120.0, Some((350.0, 170.0)));
        // Thân bong bóng chọn được.
        assert_eq!(st.hit_test(160.0, 130.0, 6.0), Some(bubble));
        // Đầu đuôi độc lập nhận diện riêng.
        assert_eq!(st.hit_test_tail(200.0, 230.0, 8.0), Some(bubble));
        assert_eq!(st.hit_test_tail(350.0, 170.0, 8.0), Some(step));
        assert_eq!(st.hit_test_tail(160.0, 130.0, 2.0), None);
        // Điểm trên đoạn đuôi vẫn chọn annotation đúng (bong bóng).
        assert_eq!(st.hit_test(200.0, 205.0, 4.0), Some(bubble));
        // Điểm trống không chọn gì.
        assert_eq!(st.hit_test(600.0, 420.0, 6.0), None);
        // Tay cầm vùng chọn: bắt đúng góc SE trong dung sai 10px ảnh.
        assert_eq!(st.hit_handle(305.0, 205.0, 10.0), Some(Handle::SE));
        assert_eq!(st.hit_handle(400.0, 300.0, 10.0), None);
    }

    #[test]
    fn editor_bubble_resize_handle_and_minimum_size_clamp() {
        let mut st = EditorState::new(800.0, 600.0);
        let bubble = st.add_kind(AnnotationKind::SpeechBubble {
            x: 150.0,
            y: 120.0,
            w: 120.0,
            h: 60.0,
            tail_x: 200.0,
            tail_y: 230.0,
            text: "Chú thích".to_string(),
            style: BubbleStyle::Light,
        });
        // Góc dưới-phải (270, 180): trúng trong biên tol + 4, điểm xa thì không.
        assert_eq!(st.hit_test_bubble_resize(270.0, 180.0, 6.0), Some(bubble));
        assert_eq!(st.hit_test_bubble_resize(276.0, 184.0, 6.0), Some(bubble));
        assert_eq!(st.hit_test_bubble_resize(290.0, 180.0, 6.0), None);
        assert_eq!(st.hit_test_bubble_resize(160.0, 130.0, 6.0), None);
        // Không có bong bóng đang chọn: không bao giờ trúng tay cầm đổi cỡ.
        st.selected_ann_id = None;
        assert_eq!(st.hit_test_bubble_resize(270.0, 180.0, 6.0), None);
        st.selected_ann_id = Some(bubble);
        // Kéo nhỏ hơn tối thiểu: kẹp đúng min_w/min_h.
        st.resize_bubble(bubble, 160.0, 130.0, 84.0, 40.0);
        match &st.annotation(bubble).unwrap().kind {
            AnnotationKind::SpeechBubble { w, h, .. } => {
                assert_eq!(*w, 84.0, "kẹp kích thước tối thiểu");
                assert_eq!(*h, 40.0, "kẹp kích thước tối thiểu");
            }
            other => panic!("unexpected {other:?}"),
        }
        // Kéo vượt biên ảnh: kẹp sát mép phải/dưới, không tràn khỏi ảnh.
        st.resize_bubble(bubble, 10_000.0, 10_000.0, 84.0, 40.0);
        match &st.annotation(bubble).unwrap().kind {
            AnnotationKind::SpeechBubble { x, y, w, h, .. } => {
                assert_eq!(*x + *w, 800.0, "kẹp biên phải của ảnh");
                assert_eq!(*y + *h, 600.0, "kẹp biên dưới của ảnh");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn editor_bottom_dock_488_bar_never_overflows_small_viewport() {
        use crate::ui::screenshot_editor::toolbar::{BAR_W, bottom_bar_height};
        assert_eq!(BAR_W, 488.0);
        assert_eq!(bottom_bar_height(true), 128.0);
        assert_eq!(bottom_bar_height(false), 88.0);
        // Màn nhỏ 1024×768, vùng chọn sát góc dưới-phải: dock lật vào trong
        // và luôn nằm trọn trong viewport.
        for sel in [
            CropRect { x: 900.0, y: 700.0, w: 120.0, h: 60.0 },
            CropRect { x: 0.0, y: 0.0, w: 1024.0, h: 768.0 },
            CropRect { x: 500.0, y: 640.0, w: 524.0, h: 128.0 },
        ] {
            let (x, y) = compute_corner_anchor(
                sel,
                1024.0,
                768.0,
                BAR_W,
                bottom_bar_height(true),
                Corner::BottomRight,
            );
            assert!(x >= 4.0 && y >= 4.0, "dock không tràn mép trái/trên: ({x}, {y})");
            assert!(
                x + BAR_W <= 1024.0 - 4.0,
                "dock không tràn mép phải: x={x} + {BAR_W}"
            );
            assert!(
                y + bottom_bar_height(true) <= 768.0 - 4.0,
                "dock không tràn mép dưới: y={y}"
            );
        }
    }

    #[test]
    fn image_viewport_rect_contain_and_roundtrip() {
        // Single screen same aspect.
        assert_eq!(image_viewport_rect(1920.0, 1080.0, 1920.0, 1080.0), (0.0, 0.0, 1920.0, 1080.0));
        // HiDPI same aspect.
        assert_eq!(image_viewport_rect(1920.0, 1080.0, 3840.0, 2160.0), (0.0, 0.0, 1920.0, 1080.0));
        // Multi-monitor wide image into single-screen viewport: letterbox.
        let (ox, oy, rw, rh) = image_viewport_rect(1920.0, 1080.0, 3840.0, 1080.0);
        assert_eq!(rw, 1920.0);
        assert_eq!(rh, 540.0);
        assert_eq!(ox, 0.0);
        assert_eq!(oy, 270.0);
        // Roundtrip log<->img within 1e-3.
        let st = EditorState::new(3840.0, 1080.0);
        for (x, y) in [(0.0f32, 0.0f32), (123.4, 567.8), (3840.0, 1080.0), (1920.0, 540.0)] {
            let (lx, ly) = st.img_to_log(x, y, 1920.0, 1080.0);
            let (bx, by) = st.log_to_img(lx, ly, 1920.0, 1080.0);
            assert!((bx - x).abs() < 1e-3, "roundtrip x {x} -> {bx}");
            assert!((by - y).abs() < 1e-3, "roundtrip y {y} -> {by}");
        }
        // Free functions agree with method.
        assert_eq!(st.image_rect(1920.0, 1080.0), (0.0, 270.0, 1920.0, 540.0));
        let (lx, ly) = img_to_log(3840.0, 1080.0, 1920.0, 1080.0, 3840.0, 1080.0);
        let (ix, iy) = log_to_img(lx, ly, 1920.0, 1080.0, 3840.0, 1080.0);
        assert!((ix - 3840.0).abs() < 1e-3);
        assert!((iy - 1080.0).abs() < 1e-3);
        // Degenerate image size fills viewport.
        assert_eq!(image_viewport_rect(800.0, 600.0, 0.0, 0.0), (0.0, 0.0, 800.0, 600.0));
    }
}
