//! Bộ rasterize ảnh chụp màn hình 100% Pure Rust đa nền tảng (Slice S7).
//!
//! Toàn bộ data model annotation nằm ở đây (không phụ thuộc GPUI) để UI editor
//! (`src/ui/screenshot_editor/`) và bộ rasterize dùng chung. Chữ tiếng Việt,
//! bong bóng chú thích và tem đánh số được vẽ bằng `ab_glyph` trên đúng byte
//! font Be Vietnam Pro đã nhúng trong `crate::ui::theme`, nên sắc nét giống
//! hệt trên Linux · Windows · macOS và không phụ thuộc font hệ điều hành.
//!
//! Mọi hàm công khai đều thuần tính toán trên `image::RgbaImage`; caller phải
//! chạy trên nền (`tokio::task::spawn_blocking`) để không chặn luồng UI GPUI.

use std::sync::OnceLock;

use ab_glyph::{Font, FontRef, Glyph, PxScale, ScaleFont};

/// Hình chữ nhật chọn vùng theo pixel ảnh gốc (`f32` để kéo thả mượt).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CropRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl CropRect {
    /// Đảo lại cực khi `w < 0` hoặc `h < 0` (kéo ngược từ phải/trái, dưới/lên).
    pub fn normalized(self) -> Self {
        let (x, w) = if self.w < 0.0 {
            (self.x + self.w, -self.w)
        } else {
            (self.x, self.w)
        };
        let (y, h) = if self.h < 0.0 {
            (self.y + self.h, -self.h)
        } else {
            (self.y, self.h)
        };
        Self { x, y, w, h }
    }

    /// Chuẩn hoá rồi kẹp toàn bộ vào biên ảnh `[0, img_w] × [0, img_h]`.
    pub fn clamped(self, img_w: f32, img_h: f32) -> Self {
        let r = self.normalized();
        let img_w = img_w.max(0.0);
        let img_h = img_h.max(0.0);
        let x1 = r.x.clamp(0.0, img_w);
        let y1 = r.y.clamp(0.0, img_h);
        let x2 = (r.x + r.w).clamp(0.0, img_w);
        let y2 = (r.y + r.h).clamp(0.0, img_h);
        Self {
            x: x1,
            y: y1,
            w: (x2 - x1).max(0.0),
            h: (y2 - y1).max(0.0),
        }
    }

    /// Biên nguyên đã kẹp: `(x, y, w, h)` pixel.
    pub fn to_u32_bounds(self, img_w: u32, img_h: u32) -> (u32, u32, u32, u32) {
        let r = self.clamped(img_w as f32, img_h as f32);
        (
            r.x.round().max(0.0) as u32,
            r.y.round().max(0.0) as u32,
            r.w.round().max(0.0) as u32,
            r.h.round().max(0.0) as u32,
        )
    }
}

/// Công cụ vẽ trong editor overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrawTool {
    Select,
    Rect,
    Ellipse,
    Arrow,
    Line,
    Pen,
    Highlighter,
    Text,
    SpeechBubble,
    StepNumber,
    Blur,
}

impl DrawTool {
    /// Phím tắt đơn ký tự của từng công cụ (chữ thường, không `Ctrl/Cmd`).
    pub fn shortcut(self) -> char {
        match self {
            DrawTool::Select => 'v',
            DrawTool::Rect => 'r',
            DrawTool::Ellipse => 'o',
            DrawTool::Arrow => 'a',
            DrawTool::Line => 'l',
            DrawTool::Pen => 'p',
            DrawTool::Highlighter => 'h',
            DrawTool::Text => 't',
            DrawTool::SpeechBubble => 's',
            DrawTool::StepNumber => 'n',
            DrawTool::Blur => 'b',
        }
    }

    /// Nhận diện từ phím đơn ký tự (`None` nếu không khớp công cụ nào).
    pub fn from_shortcut(key: char) -> Option<Self> {
        Some(match key.to_ascii_lowercase() {
            'v' => DrawTool::Select,
            'r' => DrawTool::Rect,
            'o' => DrawTool::Ellipse,
            'a' => DrawTool::Arrow,
            'l' => DrawTool::Line,
            'p' => DrawTool::Pen,
            'h' => DrawTool::Highlighter,
            't' => DrawTool::Text,
            's' => DrawTool::SpeechBubble,
            'n' => DrawTool::StepNumber,
            'b' => DrawTool::Blur,
            _ => return None,
        })
    }
}

/// Chế độ che nhạy cảm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlurMode {
    /// Ô vuông pixelate lấy trung bình màu trong mỗi block.
    Mosaic,
    /// Làm mờ hộp (2 lượt separable).
    BoxBlur,
}

/// Kiểu nền của bong bóng chú thích thoại.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BubbleStyle {
    /// Nền trắng, viền màu chọn, chữ đậm.
    Light,
    /// Nền màu chọn, chữ trắng/đen tự tương phản.
    Accent,
    /// Nền tối `#18181b`, viền màu chọn, chữ trắng.
    Dark,
}

impl BubbleStyle {
    /// Bộ ba `(nền, viền, chữ)` RGB 24-bit theo kiểu và màu chọn.
    pub fn palette(self, color_rgb: u32) -> (u32, u32, u32) {
        match self {
            BubbleStyle::Light => (0xffffff, color_rgb, 0x111827),
            BubbleStyle::Accent => (color_rgb, color_rgb, contrast_ink_rgb(color_rgb)),
            BubbleStyle::Dark => (0x18181b, color_rgb, 0xffffff),
        }
    }
}

/// Một nét vẽ chú thích hoàn chỉnh trên ảnh chụp (toạ độ pixel ảnh gốc).
#[derive(Clone, Debug, PartialEq)]
pub struct Annotation {
    pub id: u64,
    /// Màu nét vẽ `0xRRGGBB`.
    pub color_rgb: u32,
    /// Cỡ nét/chữ/tem: `0 = S`, `1 = M`, `2 = L`, `3 = XL`.
    pub size_level: u8,
    pub kind: AnnotationKind,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AnnotationKind {
    Rect { x1: f32, y1: f32, x2: f32, y2: f32 },
    Ellipse { x1: f32, y1: f32, x2: f32, y2: f32 },
    Arrow { x1: f32, y1: f32, x2: f32, y2: f32 },
    Line { x1: f32, y1: f32, x2: f32, y2: f32 },
    Pen { points: Vec<(f32, f32)> },
    Highlighter { points: Vec<(f32, f32)> },
    Text { x: f32, y: f32, text: String },
    SpeechBubble {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        tail_x: f32,
        tail_y: f32,
        text: String,
        style: BubbleStyle,
    },
    StepNumber {
        cx: f32,
        cy: f32,
        number: u32,
        tail: Option<(f32, f32)>,
    },
    Blur {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        mode: BlurMode,
        /// `0 = Nhẹ`, `1 = Vừa`, `2 = Mạnh`.
        strength: u8,
    },
}

/// Độ dày nét vẽ cơ bản theo cỡ (chưa nhân `scale_factor`).
pub fn stroke_width(size_level: u8) -> f32 {
    [2.5, 4.0, 7.0, 11.0][(size_level.min(3)) as usize]
}

/// Độ dày nét dạ quang theo cỡ (chưa nhân `scale_factor`).
pub fn highlighter_width(size_level: u8) -> f32 {
    [14.0, 22.0, 32.0, 44.0][(size_level.min(3)) as usize]
}

/// Cỡ chữ theo cỡ (chưa nhân `scale_factor`).
pub fn font_size(size_level: u8) -> f32 {
    [16.0, 21.0, 28.0, 36.0][(size_level.min(3)) as usize]
}

/// Bán kính tem đánh số theo cỡ (chưa nhân `scale_factor`).
pub fn step_radius(size_level: u8) -> f32 {
    [13.0, 16.0, 21.0, 26.0][(size_level.min(3)) as usize]
}

/// Màu chữ tương phản trên nền `bg_rgb` (sáng -> mực tối, đậm -> trắng).
#[inline]
pub fn contrast_ink_rgb(bg_rgb: u32) -> u32 {
    let r = ((bg_rgb >> 16) & 0xff) as f32;
    let g = ((bg_rgb >> 8) & 0xff) as f32;
    let b = (bg_rgb & 0xff) as f32;
    let lum = (0.2126 * r + 0.7152 * g + 0.0722 * b) / 255.0;
    if lum > 0.55 { 0x111827 } else { 0xffffff }
}

fn rgb_parts(rgb: u32) -> (u8, u8, u8) {
    (
        ((rgb >> 16) & 0xff) as u8,
        ((rgb >> 8) & 0xff) as u8,
        (rgb & 0xff) as u8,
    )
}

/// Hoà trộn alpha một pixel (kẹp biên an toàn, no-op ngoài ảnh).
#[inline]
fn blend_pixel(img: &mut image::RgbaImage, x: i32, y: i32, rgb: u32, alpha: f32) {
    if x < 0 || y < 0 || x >= img.width() as i32 || y >= img.height() as i32 {
        return;
    }
    let a = alpha.clamp(0.0, 1.0);
    if a <= 0.0 {
        return;
    }
    let (r, g, b) = rgb_parts(rgb);
    let px = img.get_pixel_mut(x as u32, y as u32);
    let inv = 1.0 - a;
    px[0] = (px[0] as f32 * inv + r as f32 * a).round().clamp(0.0, 255.0) as u8;
    px[1] = (px[1] as f32 * inv + g as f32 * a).round().clamp(0.0, 255.0) as u8;
    px[2] = (px[2] as f32 * inv + b as f32 * a).round().clamp(0.0, 255.0) as u8;
    px[3] = (px[3] as f32 * inv + 255.0 * a).round().clamp(0.0, 255.0) as u8;
}

fn dist_to_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let dx = bx - ax;
    let dy = by - ay;
    let len2 = dx * dx + dy * dy;
    let t = if len2 <= f32::EPSILON {
        0.0
    } else {
        (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0)
    };
    let cx = ax + dx * t;
    let cy = ay + dy * t;
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

/// Vẽ một đoạn thẳng capsule anti-aliased (mép mềm 1px).
fn draw_segment(
    img: &mut image::RgbaImage,
    a: (f32, f32),
    b: (f32, f32),
    width: f32,
    rgb: u32,
    alpha: f32,
) {
    let half = (width * 0.5).max(0.5);
    let pad = half + 1.0;
    let x0 = (a.0.min(b.0) - pad).floor() as i32;
    let x1 = (a.0.max(b.0) + pad).ceil() as i32;
    let y0 = (a.1.min(b.1) - pad).floor() as i32;
    let y1 = (a.1.max(b.1) + pad).ceil() as i32;
    for y in y0..=y1 {
        for x in x0..=x1 {
            let d = dist_to_segment(x as f32 + 0.5, y as f32 + 0.5, a.0, a.1, b.0, b.1);
            let cov = (half + 0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(img, x, y, rgb, alpha * cov);
            }
        }
    }
}

/// Vẽ polyline vào mặt nạ cục bộ rồi hoà trộn một lần — nét dạ quang giao nhau
/// không bị đậm gấp đôi tại cùng một stroke.
#[allow(clippy::too_many_arguments)]
fn draw_polyline_masked(
    img: &mut image::RgbaImage,
    points: &[(f32, f32)],
    width: f32,
    rgb: u32,
    alpha: f32,
) {
    if points.is_empty() {
        return;
    }
    let half = (width * 0.5).max(0.5);
    let pad = half + 2.0;
    let min_x = points.iter().map(|p| p.0).fold(f32::INFINITY, f32::min);
    let max_x = points.iter().map(|p| p.0).fold(f32::NEG_INFINITY, f32::max);
    let min_y = points.iter().map(|p| p.1).fold(f32::INFINITY, f32::min);
    let max_y = points.iter().map(|p| p.1).fold(f32::NEG_INFINITY, f32::max);
    let x0 = ((min_x - pad).floor() as i32).max(0);
    let y0 = ((min_y - pad).floor() as i32).max(0);
    let x1 = ((max_x + pad).ceil() as i32).min(img.width() as i32 - 1);
    let y1 = ((max_y + pad).ceil() as i32).min(img.height() as i32 - 1);
    if x1 < x0 || y1 < y0 {
        return;
    }
    let w = (x1 - x0 + 1) as usize;
    let h = (y1 - y0 + 1) as usize;
    let mut mask = vec![0.0f32; w * h];
    let segments: Vec<((f32, f32), (f32, f32))> = if points.len() == 1 {
        vec![(points[0], points[0])]
    } else {
        points.windows(2).map(|pair| (pair[0], pair[1])).collect()
    };
    for y in y0..=y1 {
        for x in x0..=x1 {
            let mut best = f32::INFINITY;
            for &(a, b) in &segments {
                let d = dist_to_segment(x as f32 + 0.5, y as f32 + 0.5, a.0, a.1, b.0, b.1);
                if d < best {
                    best = d;
                }
            }
            let cov = (half + 0.5 - best).clamp(0.0, 1.0);
            if cov > 0.0 {
                mask[(y - y0) as usize * w + (x - x0) as usize] = cov;
            }
        }
    }
    for y in y0..=y1 {
        for x in x0..=x1 {
            let cov = mask[(y - y0) as usize * w + (x - x0) as usize];
            if cov > 0.0 {
                blend_pixel(img, x, y, rgb, alpha * cov);
            }
        }
    }
}

/// Khoảng cách dấu tới mỗi cạnh tam giác (dương khi nằm trong).
fn tri_edge_dist(px: f32, py: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let ex = b.0 - a.0;
    let ey = b.1 - a.1;
    let len = (ex * ex + ey * ey).sqrt().max(1e-4);
    // Cross(deg) có dấu theo chiều tam giác đã cho; caller đảo dấu theo hướng.
    (ex * (py - a.1) - ey * (px - a.0)) / len
}

/// Tô tam giác với mép mềm ~1px.
fn fill_triangle(img: &mut image::RgbaImage, a: (f32, f32), b: (f32, f32), c: (f32, f32), rgb: u32, alpha: f32) {
    let min_x = (a.0.min(b.0).min(c.0) - 1.5).floor() as i32;
    let max_x = (a.0.max(b.0).max(c.0) + 1.5).ceil() as i32;
    let min_y = (a.1.min(b.1).min(c.1) - 1.5).floor() as i32;
    let max_y = (a.1.max(b.1).max(c.1) + 1.5).ceil() as i32;
    // Hướng dấu trong: mẫu tại trọng tâm.
    let (gx, gy) = ((a.0 + b.0 + c.0) / 3.0, (a.1 + b.1 + c.1) / 3.0);
    let s1 = tri_edge_dist(gx, gy, a, b).signum();
    let s2 = tri_edge_dist(gx, gy, b, c).signum();
    let s3 = tri_edge_dist(gx, gy, c, a).signum();
    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let d = (s1 * tri_edge_dist(px, py, a, b))
                .min(s2 * tri_edge_dist(px, py, b, c))
                .min(s3 * tri_edge_dist(px, py, c, a));
            let cov = (d + 0.5).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(img, x, y, rgb, alpha * cov);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Font nhúng (OnceLock) + vẽ chữ bằng ab_glyph
// ---------------------------------------------------------------------------

fn bold_font() -> Option<&'static FontRef<'static>> {
    static FONT: OnceLock<Option<FontRef<'static>>> = OnceLock::new();
    FONT.get_or_init(|| FontRef::try_from_slice(crate::ui::theme::BE_VIETNAM_PRO_BOLD).ok())
        .as_ref()
}

fn regular_font() -> Option<&'static FontRef<'static>> {
    static FONT: OnceLock<Option<FontRef<'static>>> = OnceLock::new();
    FONT.get_or_init(|| FontRef::try_from_slice(crate::ui::theme::BE_VIETNAM_PRO_REGULAR).ok())
        .as_ref()
}

/// Đo bề ngang một dòng chữ tại cỡ `px_size` (pixel đã nhân scale).
fn measure_line_width(font: &FontRef<'_>, text: &str, px_size: f32) -> f32 {
    if text.is_empty() {
        return 0.0;
    }
    let scale = PxScale::from(px_size);
    let scaled = font.as_scaled(scale);
    let mut width = 0.0f32;
    let mut prev: Option<ab_glyph::GlyphId> = None;
    for ch in text.chars() {
        let id = scaled.glyph_id(ch);
        if let Some(p) = prev {
            width += scaled.kern(p, id);
        }
        width += scaled.h_advance(id);
        prev = Some(id);
    }
    width
}

/// Bọc chữ theo bề ngang tối đa (`None` = không bọc), giữ nguyên xuống dòng `\n`.
fn wrap_text(font: &FontRef<'_>, text: &str, px_size: f32, max_width: Option<f32>) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for paragraph in text.split('\n') {
        if max_width.is_none() {
            lines.push(paragraph.to_string());
            continue;
        }
        let max_w = max_width.unwrap_or(f32::INFINITY);
        let mut current = String::new();
        for word in paragraph.split_whitespace() {
            let candidate = if current.is_empty() {
                word.to_string()
            } else {
                format!("{current} {word}")
            };
            if current.is_empty() || measure_line_width(font, &candidate, px_size) <= max_w {
                current = candidate;
            } else {
                lines.push(std::mem::take(&mut current));
                current = word.to_string();
            }
        }
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// Vẽ một dòng chữ đã biết bề ngang, căn theo `align_left` (top-left đích).
/// Trả về chiều cao đã dùng (để xếp dòng tiếp theo / tự mở rộng bong bóng).
#[allow(clippy::too_many_arguments)]
fn draw_text_line(
    img: &mut image::RgbaImage,
    font: &FontRef<'_>,
    text: &str,
    x: f32,
    y_top: f32,
    px_size: f32,
    rgb: u32,
    shadow: bool,
) -> f32 {
    let scale = PxScale::from(px_size);
    let scaled = font.as_scaled(scale);
    let line_height = scaled.height().max(px_size * 0.5);
    if text.trim().is_empty() {
        return line_height;
    }
    // Bố cục thủ công theo ab_glyph: glyph đặt tại baseline (`y_top + ascent`),
    // tiến bút theo `h_advance` + kerning cặp ký tự.
    let baseline_y = y_top + scaled.ascent();
    let mut glyphs: Vec<Glyph> = Vec::with_capacity(text.chars().count());
    let mut pen_x = x;
    let mut prev_id: Option<ab_glyph::GlyphId> = None;
    for ch in text.chars() {
        let id = scaled.glyph_id(ch);
        if let Some(prev) = prev_id {
            pen_x += scaled.kern(prev, id);
        }
        glyphs.push(Glyph {
            id,
            scale,
            position: ab_glyph::point(pen_x, baseline_y),
        });
        pen_x += scaled.h_advance(id);
        prev_id = Some(id);
    }
    let passes: [(f32, f32, u32, f32); 2] = if shadow {
        [(1.5, 1.5, 0x000000, 0.55), (0.0, 0.0, rgb, 1.0)]
    } else {
        [(0.0, 0.0, rgb, 1.0), (0.0, 0.0, rgb, 0.0)]
    };
    for &(ox, oy, col, base_alpha) in &passes {
        if base_alpha <= 0.0 {
            continue;
        }
        for g in &glyphs {
            let shifted = Glyph {
                id: g.id,
                scale: g.scale,
                position: ab_glyph::point(g.position.x + ox, g.position.y + oy),
            };
            if let Some(outlined) = font.outline_glyph(shifted) {
                // Callback của ab_glyph cho toạ độ cục bộ trong `px_bounds`
                // (0..w, 0..h) — phải cộng góc trái-trên tuyệt đối của glyph.
                let b = outlined.px_bounds();
                let (ox0, oy0) = (b.min.x.round() as i32, b.min.y.round() as i32);
                outlined.draw(|gx: u32, gy: u32, v: f32| {
                    blend_pixel(
                        img,
                        gx as i32 + ox0,
                        gy as i32 + oy0,
                        col,
                        base_alpha * v.clamp(0.0, 1.0),
                    );
                });
            }
        }
    }
    line_height
}

/// Vẽ chữ đa dòng từ góc trái-trên `(x, y)`; tự bọc nếu có `max_width`.
/// Trả về tổng chiều cao đã vẽ.
#[allow(clippy::too_many_arguments)]
fn draw_text_block(
    img: &mut image::RgbaImage,
    font: &FontRef<'_>,
    text: &str,
    x: f32,
    y: f32,
    px_size: f32,
    rgb: u32,
    max_width: Option<f32>,
    shadow: bool,
) -> f32 {
    let scaled = font.as_scaled(PxScale::from(px_size));
    let line_height = scaled.height().max(px_size * 0.5);
    let lines = wrap_text(font, text, px_size, max_width);
    let mut cy = y;
    for line in &lines {
        draw_text_line(img, font, line, x, cy, px_size, rgb, shadow);
        cy += line_height;
    }
    cy - y
}

// ---------------------------------------------------------------------------
// Blur / Mosaic
// ---------------------------------------------------------------------------

fn mosaic_block_px(strength: u8, scale: f32) -> i32 {
    let base = [8.0f32, 14.0, 22.0][(strength.min(2)) as usize];
    ((base * scale).round() as i32).max(1)
}

fn box_blur_radius_px(strength: u8, scale: f32) -> i32 {
    let base = [5.0f32, 10.0, 18.0][(strength.min(2)) as usize];
    ((base * scale).round() as i32).max(1)
}

/// Áp Mosaic lên hình chữ nhật `(x0, y0, x1, y1)` đã kẹp trong ảnh.
fn apply_mosaic(img: &mut image::RgbaImage, x0: i32, y0: i32, x1: i32, y1: i32, block: i32) {
    let block = block.max(1);
    let mut by = y0;
    while by < y1 {
        let ey = (by + block).min(y1);
        let mut bx = x0;
        while bx < x1 {
            let ex = (bx + block).min(x1);
            let (mut sr, mut sg, mut sb, mut sa, mut n) = (0u64, 0u64, 0u64, 0u64, 0u64);
            for y in by..ey {
                for x in bx..ex {
                    let p = img.get_pixel(x as u32, y as u32);
                    sr += p[0] as u64;
                    sg += p[1] as u64;
                    sb += p[2] as u64;
                    sa += p[3] as u64;
                    n += 1;
                }
            }
            // Block luôn ≥1×1 pixel theo vòng lặp ngoài nên `n ≥ 1`.
            debug_assert!(n >= 1);
            let avg = image::Rgba([
                (sr / n) as u8,
                (sg / n) as u8,
                (sb / n) as u8,
                (sa / n) as u8,
            ]);
            for y in by..ey {
                for x in bx..ex {
                    img.put_pixel(x as u32, y as u32, avg);
                }
            }
            bx = ex;
        }
        by = ey;
    }
}

/// Box blur separable (ngang rồi dọc) chỉ trong hình chữ nhật đã kẹp.
fn apply_box_blur(img: &mut image::RgbaImage, x0: i32, y0: i32, x1: i32, y1: i32, radius: i32) {
    let w = (x1 - x0).max(0) as usize;
    let h = (y1 - y0).max(0) as usize;
    if w == 0 || h == 0 || radius <= 0 {
        return;
    }
    let mut src: Vec<[f32; 4]> = Vec::with_capacity(w * h);
    for y in y0..y1 {
        for x in x0..x1 {
            let p = img.get_pixel(x as u32, y as u32);
            src.push([p[0] as f32, p[1] as f32, p[2] as f32, p[3] as f32]);
        }
    }
    let idx = |x: usize, y: usize| y * w + x;
    let mut tmp = vec![[0.0f32; 4]; w * h];
    let win = (2 * radius + 1) as f32;
    // Lượt ngang.
    for y in 0..h {
        for ch in 0..4 {
            let mut acc = 0.0f32;
            for k in -radius..=radius {
                let sx = k.clamp(0, w as i32 - 1) as usize;
                acc += src[idx(sx, y)][ch];
            }
            tmp[idx(0, y)][ch] = acc / win;
            for x in 1..w {
                let xa = (x as i32 - radius - 1).clamp(0, w as i32 - 1) as usize;
                let xb = (x as i32 + radius).clamp(0, w as i32 - 1) as usize;
                acc += src[idx(xb, y)][ch] - src[idx(xa, y)][ch];
                tmp[idx(x, y)][ch] = acc / win;
            }
        }
    }
    // Lượt dọc, ghi thẳng về ảnh.
    let mut out = vec![[0.0f32; 4]; w * h];
    for x in 0..w {
        for ch in 0..4 {
            let mut acc = 0.0f32;
            for k in -radius..=radius {
                let sy = k.clamp(0, h as i32 - 1) as usize;
                acc += tmp[idx(x, sy)][ch];
            }
            out[idx(x, 0)][ch] = acc / win;
            for y in 1..h {
                let ya = (y as i32 - radius - 1).clamp(0, h as i32 - 1) as usize;
                let yb = (y as i32 + radius).clamp(0, h as i32 - 1) as usize;
                acc += tmp[idx(x, yb)][ch] - tmp[idx(x, ya)][ch];
                out[idx(x, y)][ch] = acc / win;
            }
        }
    }
    for y in 0..h {
        for x in 0..w {
            let v = out[idx(x, y)];
            img.put_pixel(
                (x0 as usize + x) as u32,
                (y0 as usize + y) as u32,
                image::Rgba([
                    v[0].round().clamp(0.0, 255.0) as u8,
                    v[1].round().clamp(0.0, 255.0) as u8,
                    v[2].round().clamp(0.0, 255.0) as u8,
                    v[3].round().clamp(0.0, 255.0) as u8,
                ]),
            );
        }
    }
}

/// Áp một pass blur lên vùng đã cho trên ảnh đích (toạ độ ảnh đích).
fn apply_blur_pass(
    img: &mut image::RgbaImage,
    rect_out: (i32, i32, i32, i32),
    mode: BlurMode,
    strength: u8,
    scale: f32,
) {
    let (x0, y0, x1, y1) = (
        rect_out.0.max(0),
        rect_out.1.max(0),
        rect_out.2.min(img.width() as i32),
        rect_out.3.min(img.height() as i32),
    );
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    match mode {
        BlurMode::Mosaic => apply_mosaic(img, x0, y0, x1, y1, mosaic_block_px(strength, scale)),
        BlurMode::BoxBlur => {
            let r = box_blur_radius_px(strength, scale);
            // 2 lượt box blur xấp xỉ mượt Gaussian, bảo đảm che kín nội dung nhạy cảm.
            apply_box_blur(img, x0, y0, x1, y1, r);
            apply_box_blur(img, x0, y0, x1, y1, r);
        }
    }
}

/// Ảnh xem trước nhanh cho canvas: cắt vùng `rect` (pixel ảnh gốc) rồi áp
/// Mosaic/BoxBlur theo `mode`/`strength`. `None` khi vùng rỗng.
pub fn compute_blur_preview_rgba(
    screen: &image::RgbaImage,
    rect: CropRect,
    mode: BlurMode,
    strength: u8,
    scale_factor: f32,
) -> Option<image::RgbaImage> {
    let (cx, cy, cw, ch) = rect.to_u32_bounds(screen.width(), screen.height());
    if cw == 0 || ch == 0 {
        return None;
    }
    let mut sub = image::imageops::crop_imm(screen, cx, cy, cw, ch).to_image();
    let sf = scale_factor.max(1.0);
    apply_blur_pass(&mut sub, (0, 0, cw as i32, ch as i32), mode, strength, sf);
    Some(sub)
}

// ---------------------------------------------------------------------------
// Vẽ từng loại annotation (toạ độ đã trừ gốc cắt, đơn vị pixel ảnh đích)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn draw_rect_outline(
    img: &mut image::RgbaImage,
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
    width: f32,
    rgb: u32,
) {
    let (rx0, ry0) = (x1.min(x2), y1.min(y2));
    let (rx1, ry1) = (x1.max(x2), y1.max(y2));
    let half = (width * 0.5).max(0.5);
    let pad = half + 1.5;
    let ix0 = (rx0 - pad).floor() as i32;
    let ix1 = (rx1 + pad).ceil() as i32;
    let iy0 = (ry0 - pad).floor() as i32;
    let iy1 = (ry1 + pad).ceil() as i32;
    let corners = [(rx0, ry0), (rx1, ry0), (rx1, ry1), (rx0, ry1)];
    for y in iy0..=iy1 {
        for x in ix0..=ix1 {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let mut best = f32::INFINITY;
            for i in 0..4 {
                let a = corners[i];
                let b = corners[(i + 1) % 4];
                best = best.min(dist_to_segment(px, py, a.0, a.1, b.0, b.1));
            }
            let cov = (half + 0.5 - best).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(img, x, y, rgb, cov);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_ellipse_outline(
    img: &mut image::RgbaImage,
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
    width: f32,
    rgb: u32,
) {
    let cx = (x1 + x2) * 0.5;
    let cy = (y1 + y2) * 0.5;
    let rx = ((x2 - x1) * 0.5).abs().max(0.5);
    let ry = ((y2 - y1) * 0.5).abs().max(0.5);
    let half = (width * 0.5).max(0.5);
    let pad = half + 2.0;
    let ix0 = (cx - rx - pad).floor() as i32;
    let ix1 = (cx + rx + pad).ceil() as i32;
    let iy0 = (cy - ry - pad).floor() as i32;
    let iy1 = (cy + ry + pad).ceil() as i32;
    let min_r = rx.min(ry);
    for y in iy0..=iy1 {
        for x in ix0..=ix1 {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let q = (((px - cx) / rx).powi(2) + ((py - cy) / ry).powi(2)).sqrt();
            let approx_dist = (q - 1.0).abs() * min_r;
            let cov = (half + 0.6 - approx_dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(img, x, y, rgb, cov);
            }
        }
    }
}

/// Returns `(shaft_end, wing1, wing2)` for an arrow from `a` to tip `b`.
pub fn arrow_geometry(
    a: (f32, f32),
    b: (f32, f32),
    width: f32,
) -> ((f32, f32), (f32, f32), (f32, f32)) {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = dx.hypot(dy).max(0.5);
    let (ux, uy) = (dx / len, dy / len);
    let head = (width * 4.0).clamp(14.0, 46.0).min(len.max(6.0));
    let half = head * 0.42;
    let base = (b.0 - ux * head, b.1 - uy * head);
    // End the shaft inside the head, where the head is wider than the shaft, so no nub or cap shows at the tip.
    let shaft_len = (len - head * 0.8).max(0.0);
    (
        (a.0 + ux * shaft_len, a.1 + uy * shaft_len),
        (base.0 - uy * half, base.1 + ux * half),
        (base.0 + uy * half, base.1 - ux * half),
    )
}

fn draw_arrow(
    img: &mut image::RgbaImage,
    a: (f32, f32),
    b: (f32, f32),
    width: f32,
    rgb: u32,
) {
    if (b.0 - a.0).hypot(b.1 - a.1) < 1.0 {
        draw_segment(img, a, b, width, rgb, 1.0);
        return;
    }
    let (shaft_end, p1, p2) = arrow_geometry(a, b, width);
    draw_segment(img, a, shaft_end, width, rgb, 1.0);
    fill_triangle(img, b, p1, p2, rgb, 1.0);
}

#[inline]
fn push_contour_point(pts: &mut Vec<(f32, f32)>, p: (f32, f32)) {
    if pts
        .last()
        .is_some_and(|q| (q.0 - p.0).abs() < 1e-4 && (q.1 - p.1).abs() < 1e-4)
    {
        return;
    }
    pts.push(p);
}

/// Cung góc bo theo chiều kim đồng hồ trên hệ toạ độ ảnh (trục Y hướng
/// xuống): điểm đầu đã có trong `pts`, chỉ thêm các điểm mẫu phía sau.
fn push_corner_arc(
    pts: &mut Vec<(f32, f32)>,
    cx: f32,
    cy: f32,
    r: f32,
    start_deg: f32,
    end_deg: f32,
) {
    for i in 1..=10u16 {
        let a = (start_deg + (end_deg - start_deg) * f32::from(i) / 10.0).to_radians();
        push_contour_point(pts, (cx + a.cos() * r, cy + a.sin() * r));
    }
}

fn push_quad_bezier(
    pts: &mut Vec<(f32, f32)>,
    p0: (f32, f32),
    ctrl: (f32, f32),
    p1: (f32, f32),
) {
    for i in 1..=6u16 {
        let t = f32::from(i) / 6.0;
        let mt = 1.0 - t;
        push_contour_point(
            pts,
            (
                mt * mt * p0.0 + 2.0 * mt * t * ctrl.0 + t * t * p1.0,
                mt * mt * p0.1 + 2.0 * mt * t * ctrl.1 + t * t * p1.1,
            ),
        );
    }
}

/// Chèn đoạn đuôi liền mạch vào đường bao tại một cạnh: fillet quadratic
/// Bezier ở hai chân đuôi (kẹp không lấn vào góc bo), hai cạnh đuôi và
/// đầu đuôi bo tròn nhẹ. `dir` là hướng đi dọc cạnh theo chiều kim đồng hồ.
#[allow(clippy::too_many_arguments)]
fn push_tail_detour(
    pts: &mut Vec<(f32, f32)>,
    seg_start: (f32, f32),
    seg_end: (f32, f32),
    p_enter: (f32, f32),
    p_exit: (f32, f32),
    dir: (f32, f32),
    tail: (f32, f32),
    base_half: f32,
) {
    let leg_in = (tail.0 - p_enter.0, tail.1 - p_enter.1);
    let leg_out = (p_exit.0 - tail.0, p_exit.1 - tail.1);
    let len_in = leg_in.0.hypot(leg_in.1);
    let len_out = leg_out.0.hypot(leg_out.1);
    if len_in < 0.5 || len_out < 0.5 {
        push_contour_point(pts, p_enter);
        push_contour_point(pts, tail);
        push_contour_point(pts, p_exit);
        return;
    }
    let dist_start_enter =
        (p_enter.0 - seg_start.0) * dir.0 + (p_enter.1 - seg_start.1) * dir.1;
    let dist_exit_end = (seg_end.0 - p_exit.0) * dir.0 + (seg_end.1 - p_exit.1) * dir.1;
    let f_raw = base_half * 0.42;
    let f_enter = f_raw.min(dist_start_enter.max(0.0));
    let f_exit = f_raw.min(dist_exit_end.max(0.0));
    let enter_dir = (leg_in.0 / len_in, leg_in.1 / len_in);
    let exit_dir = (leg_out.0 / len_out, leg_out.1 / len_out);

    let fillet_start = (p_enter.0 - dir.0 * f_enter, p_enter.1 - dir.1 * f_enter);
    push_contour_point(pts, fillet_start);
    let leg_fillet_in = (base_half * 0.55).min(len_in * 0.28);
    let q1 = (
        p_enter.0 + enter_dir.0 * leg_fillet_in,
        p_enter.1 + enter_dir.1 * leg_fillet_in,
    );
    push_quad_bezier(pts, fillet_start, p_enter, q1);

    let tip_len = 2.0f32.min(len_in * 0.20).min(len_out * 0.20);
    let tip_in = (tail.0 - enter_dir.0 * tip_len, tail.1 - enter_dir.1 * tip_len);
    let tip_out = (tail.0 + exit_dir.0 * tip_len, tail.1 + exit_dir.1 * tip_len);
    push_contour_point(pts, tip_in);
    push_quad_bezier(pts, tip_in, tail, tip_out);

    let leg_fillet_out = (base_half * 0.55).min(len_out * 0.28);
    let q2 = (
        p_exit.0 - exit_dir.0 * leg_fillet_out,
        p_exit.1 - exit_dir.1 * leg_fillet_out,
    );
    push_contour_point(pts, q2);
    let fillet_end = (p_exit.0 + dir.0 * f_exit, p_exit.1 + dir.1 * f_exit);
    push_quad_bezier(pts, q2, p_exit, fillet_end);
    // Phải đi tiếp hết đoạn thẳng tới điểm đầu cung góc kế tiếp để không
    // bị cắt xéo góc bo khi `fillet_end` còn cách góc một đoạn.
    push_contour_point(pts, seg_end);
}

fn rounded_rect_contour(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Vec<(f32, f32)> {
    let r = radius.min(w * 0.5).min(h * 0.5).max(0.0);
    let mut pts: Vec<(f32, f32)> = Vec::with_capacity(48);
    push_contour_point(&mut pts, (x + r, y));
    push_contour_point(&mut pts, (x + w - r, y));
    push_corner_arc(&mut pts, x + w - r, y + r, r, -90.0, 0.0);
    push_contour_point(&mut pts, (x + w, y + h - r));
    push_corner_arc(&mut pts, x + w - r, y + h - r, r, 0.0, 90.0);
    push_contour_point(&mut pts, (x + r, y + h));
    push_corner_arc(&mut pts, x + r, y + h - r, r, 90.0, 180.0);
    push_contour_point(&mut pts, (x, y + r));
    push_corner_arc(&mut pts, x + r, y + r, r, 180.0, 270.0);
    pts
}

/// Kế hoạch gắn đuôi trên cạnh đã chọn của thân bong bóng.
struct TailPlan {
    p_enter: (f32, f32),
    p_exit: (f32, f32),
    dir: (f32, f32),
    seg_start: (f32, f32),
    seg_end: (f32, f32),
    base_half: f32,
}

/// Đường bao khép kín duy nhất (đi theo chiều kim đồng hồ, không tự cắt)
/// của bong bóng chú thích: thân chữ nhật bo góc + đuôi gắn liền mạch
/// trên cạnh gần đầu đuôi nhất. Dùng chung cho rasterizer (SDF từng
/// pixel) và canvas preview của editor để hai đường vẽ khớp tuyệt đối.
pub fn speech_bubble_contour(
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    tail: (f32, f32),
    radius: f32,
) -> Vec<(f32, f32)> {
    if w <= 0.0 || h <= 0.0 {
        return Vec::new();
    }
    let r_spec = radius.min(w * 0.45).min(h * 0.45).max(2.0);
    let r = r_spec.min(w * 0.5).min(h * 0.5);
    // Đuôi chỉ tồn tại khi đầu đuôi nằm ngoài hộp với lề tối thiểu 3px.
    let tail_outside =
        tail.0 < x - 3.0 || tail.0 > x + w + 3.0 || tail.1 < y - 3.0 || tail.1 > y + h + 3.0;
    if !tail_outside {
        return rounded_rect_contour(x, y, w, h, r);
    }
    let cx = x + w * 0.5;
    let cy = y + h * 0.5;
    let dx = tail.0 - cx;
    let dy = tail.1 - cy;
    let nx = dx.abs() / (w * 0.5).max(1.0);
    let ny = dy.abs() / (h * 0.5).max(1.0);

    // Kế hoạch gắn đuôi theo hướng đi kim đồng hồ trên cạnh đã chọn.
    let plan: Option<TailPlan> =
        if ny >= nx {
            let min_u = x + r + 2.0;
            let max_u = x + w - r - 2.0;
            let span = max_u - min_u;
            if span < 8.0 {
                None
            } else {
                let base_half = (w * 0.13).clamp(8.0, 16.0).min(span * 0.38);
                let anchor =
                    (tail.0 * 0.72 + cx * 0.28).clamp(min_u + base_half, max_u - base_half);
                let u_lo = anchor - base_half;
                let u_hi = anchor + base_half;
                if dy >= 0.0 {
                    // Dưới: đi từ phải sang trái (u_hi → đuôi → u_lo).
                    Some(TailPlan {
                        p_enter: (u_hi, y + h),
                        p_exit: (u_lo, y + h),
                        dir: (-1.0, 0.0),
                        seg_start: (x + w - r, y + h),
                        seg_end: (x + r, y + h),
                        base_half,
                    })
                } else {
                    // Trên: đi từ trái sang phải (u_lo → đuôi → u_hi).
                    Some(TailPlan {
                        p_enter: (u_lo, y),
                        p_exit: (u_hi, y),
                        dir: (1.0, 0.0),
                        seg_start: (x + r, y),
                        seg_end: (x + w - r, y),
                        base_half,
                    })
                }
            }
        } else {
            let min_v = y + r + 2.0;
            let max_v = y + h - r - 2.0;
            let span = max_v - min_v;
            if span < 8.0 {
                None
            } else {
                let base_half = (h * 0.20).clamp(7.0, 14.0).min(span * 0.38);
                let anchor =
                    (tail.1 * 0.72 + cy * 0.28).clamp(min_v + base_half, max_v - base_half);
                let v_lo = anchor - base_half;
                let v_hi = anchor + base_half;
                if dx >= 0.0 {
                    // Phải: đi từ trên xuống dưới (v_lo → đuôi → v_hi).
                    Some(TailPlan {
                        p_enter: (x + w, v_lo),
                        p_exit: (x + w, v_hi),
                        dir: (0.0, 1.0),
                        seg_start: (x + w, y + r),
                        seg_end: (x + w, y + h - r),
                        base_half,
                    })
                } else {
                    // Trái: đi từ dưới lên trên (v_hi → đuôi → v_lo).
                    Some(TailPlan {
                        p_enter: (x, v_hi),
                        p_exit: (x, v_lo),
                        dir: (0.0, -1.0),
                        seg_start: (x, y + h - r),
                        seg_end: (x, y + r),
                        base_half,
                    })
                }
            }
        };
    let Some(TailPlan {
        p_enter,
        p_exit,
        dir,
        seg_start,
        seg_end,
        base_half,
    }) = plan
    else {
        return rounded_rect_contour(x, y, w, h, r);
    };
    let on_top = dir.1 == 0.0 && dir.0 > 0.0;
    let on_right = dir.0 == 0.0 && dir.1 > 0.0;
    let on_bottom = dir.1 == 0.0 && dir.0 < 0.0;

    let mut pts: Vec<(f32, f32)> = Vec::with_capacity(64);
    push_contour_point(&mut pts, (x + r, y));
    if on_top {
        push_tail_detour(
            &mut pts, seg_start, seg_end, p_enter, p_exit, dir, tail, base_half,
        );
    } else {
        push_contour_point(&mut pts, (x + w - r, y));
    }
    push_corner_arc(&mut pts, x + w - r, y + r, r, -90.0, 0.0);
    if on_right {
        push_tail_detour(
            &mut pts, seg_start, seg_end, p_enter, p_exit, dir, tail, base_half,
        );
    } else {
        push_contour_point(&mut pts, (x + w, y + h - r));
    }
    push_corner_arc(&mut pts, x + w - r, y + h - r, r, 0.0, 90.0);
    if on_bottom {
        push_tail_detour(
            &mut pts, seg_start, seg_end, p_enter, p_exit, dir, tail, base_half,
        );
    } else {
        push_contour_point(&mut pts, (x + r, y + h));
    }
    push_corner_arc(&mut pts, x + r, y + h - r, r, 90.0, 180.0);
    if !on_top && !on_right && !on_bottom {
        push_tail_detour(
            &mut pts, seg_start, seg_end, p_enter, p_exit, dir, tail, base_half,
        );
    } else {
        push_contour_point(&mut pts, (x, y + r));
    }
    push_corner_arc(&mut pts, x + r, y + r, r, 180.0, 270.0);
    pts
}

/// Ray-casting even-odd: điểm có nằm trong đa giác khép kín hay không.
fn point_in_polygon(px: f32, py: f32, polygon: &[(f32, f32)]) -> bool {
    if polygon.len() < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = polygon.len() - 1;
    for i in 0..polygon.len() {
        let (xi, yi) = polygon[i];
        let (xj, yj) = polygon[j];
        if (yi > py) != (yj > py)
            && px < (xj - xi) * (py - yi) / (yj - yi) + xi
        {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// Khoảng cách từ điểm tới các cạnh đa giác (loại đoạn bằng AABB reject
/// theo khoảng cách tốt nhất hiện tại để raster SDF nhanh).
fn dist_to_polygon_edges(px: f32, py: f32, polygon: &[(f32, f32)]) -> f32 {
    if polygon.len() < 2 {
        return f32::INFINITY;
    }
    let mut best = f32::INFINITY;
    for i in 0..polygon.len() {
        let a = polygon[i];
        let b = polygon[(i + 1) % polygon.len()];
        let dx = if px < a.0.min(b.0) {
            a.0.min(b.0) - px
        } else if px > a.0.max(b.0) {
            px - a.0.max(b.0)
        } else {
            0.0
        };
        let dy = if py < a.1.min(b.1) {
            a.1.min(b.1) - py
        } else if py > a.1.max(b.1) {
            py - a.1.max(b.1)
        } else {
            0.0
        };
        if dx * dx + dy * dy >= best * best {
            continue;
        }
        best = best.min(dist_to_segment(px, py, a.0, a.1, b.0, b.1));
    }
    best
}

/// Vẽ thân bong bóng bo góc + viền + đuôi liền mạch theo contour dùng chung.
#[allow(clippy::too_many_arguments)]
fn draw_speech_bubble(
    img: &mut image::RgbaImage,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    tail: (f32, f32),
    text: &str,
    style: BubbleStyle,
    color_rgb: u32,
    size_level: u8,
    sf: f32,
) {
    let Some(font) = bold_font() else { return };
    let px_size = font_size(size_level) * sf;
    let pad = 10.0 * sf;
    let inner_w = (w - pad * 2.0).max(24.0 * sf);
    let lines = wrap_text(font, text, px_size, Some(inner_w));
    let scaled = font.as_scaled(PxScale::from(px_size));
    let line_height = scaled.height().max(px_size * 0.5);
    let need_h = lines.len() as f32 * line_height + pad * 2.0;
    let h_eff = h.max(need_h);
    let (bg, border, ink) = style.palette(color_rgb);
    let border_w = (2.0 * sf).max(1.0);
    let radius = (10.0 * sf).min(w * 0.5).min(h_eff * 0.5);

    // Thân + đuôi là MỘT đường bao khép kín duy nhất: SDF từng pixel theo
    // chính contour dùng chung với canvas, nên không còn đường nối/viền
    // cắt ngang chân đuôi như cách vẽ tam giác rời trước đây.
    let contour = speech_bubble_contour(x, y, w, h_eff, tail, radius);
    if contour.len() >= 3 {
        let pad_px = border_w + 2.0;
        let min_x = contour.iter().map(|p| p.0).fold(f32::INFINITY, f32::min);
        let max_x = contour.iter().map(|p| p.0).fold(f32::NEG_INFINITY, f32::max);
        let min_y = contour.iter().map(|p| p.1).fold(f32::INFINITY, f32::min);
        let max_y = contour.iter().map(|p| p.1).fold(f32::NEG_INFINITY, f32::max);
        let ix0 = (min_x - pad_px).floor().max(0.0) as i32;
        let ix1 = (max_x + pad_px)
            .ceil()
            .min(img.width().saturating_sub(1) as f32) as i32;
        let iy0 = (min_y - pad_px).floor().max(0.0) as i32;
        let iy1 = (max_y + pad_px)
            .ceil()
            .min(img.height().saturating_sub(1) as f32) as i32;
        let (br, bgc, bb) = rgb_parts(bg);
        let (er, eg, eb) = rgb_parts(border);
        for yy in iy0..=iy1 {
            for xx in ix0..=ix1 {
                let (px, py) = (xx as f32 + 0.5, yy as f32 + 0.5);
                let dist = dist_to_polygon_edges(px, py, &contour);
                let sdf = if point_in_polygon(px, py, &contour) {
                    -dist
                } else {
                    dist
                };
                if sdf <= 0.5 {
                    let outer_cov = (0.5 - sdf).clamp(0.0, 1.0);
                    let border_t = (sdf + border_w + 0.5).clamp(0.0, 1.0);
                    // Nội suy RGB (nền → viền) rồi blend đúng một lần để
                    // mép viền sắc nét, không mờ đúp alpha.
                    let mr = (f32::from(br) + (f32::from(er) - f32::from(br)) * border_t)
                        .round()
                        .clamp(0.0, 255.0) as u32;
                    let mg = (f32::from(bgc) + (f32::from(eg) - f32::from(bgc)) * border_t)
                        .round()
                        .clamp(0.0, 255.0) as u32;
                    let mb = (f32::from(bb) + (f32::from(eb) - f32::from(bb)) * border_t)
                        .round()
                        .clamp(0.0, 255.0) as u32;
                    blend_pixel(img, xx, yy, (mr << 16) | (mg << 8) | mb, outer_cov);
                }
            }
        }
    }

    // Chữ căn gọn trong thân.
    let _ = draw_text_block(
        img,
        font,
        text,
        x + pad,
        y + pad,
        px_size,
        ink,
        Some(inner_w),
        false,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_step_number(
    img: &mut image::RgbaImage,
    cx: f32,
    cy: f32,
    number: u32,
    tail: Option<(f32, f32)>,
    color_rgb: u32,
    size_level: u8,
    sf: f32,
) {
    let r = step_radius(size_level) * sf;
    let w = stroke_width(size_level) * sf;
    if let Some(t) = tail {
        draw_segment(img, (cx, cy), t, (w * 0.7).max(2.0 * sf), color_rgb, 1.0);
    }
    let ring = 2.5 * sf;
    let ext = r + ring + 1.5;
    let ix0 = (cx - ext).floor() as i32;
    let ix1 = (cx + ext).ceil() as i32;
    let iy0 = (cy - ext).floor() as i32;
    let iy1 = (cy + ext).ceil() as i32;
    for y in iy0..=iy1 {
        for x in ix0..=ix1 {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            let d = (dx * dx + dy * dy).sqrt();
            if d <= r + ring + 0.5 {
                let cov = (r + ring + 0.5 - d).clamp(0.0, 1.0);
                blend_pixel(img, x, y, 0xffffff, cov);
            }
            if d <= r + 0.5 {
                let cov = (r + 0.5 - d).clamp(0.0, 1.0);
                blend_pixel(img, x, y, color_rgb, cov);
            }
        }
    }
    // Chữ số căn giữa tuyệt đối, co cỡ nếu số 2 chữ số tràn tem.
    let Some(font) = bold_font() else { return };
    let label = number.to_string();
    let mut px_size = (r * 1.05).max(8.0 * sf);
    let max_w = r * 1.45;
    let w_text = measure_line_width(font, &label, px_size);
    if w_text > max_w && w_text > 0.0 {
        px_size *= max_w / w_text;
    }
    let w_text = measure_line_width(font, &label, px_size);
    let scaled = font.as_scaled(PxScale::from(px_size));
    let text_h = scaled.height().max(px_size * 0.5);
    let ix = cx - w_text * 0.5;
    let iy = cy - text_h * 0.5;
    let ink = contrast_ink_rgb(color_rgb);
    let _ = draw_text_line(img, font, &label, ix, iy, px_size, ink, false);
}

/// Rasterize vùng chọn + toàn bộ annotation thành ảnh đích.
///
/// `crop` và mọi annotation dùng pixel ảnh gốc; `scale_factor` nhân thêm
/// độ dày nét/cỡ chữ trên màn hình HiDPI để khớp 1:1 với overlay.
pub fn rasterize_selection(
    screen: &image::RgbaImage,
    crop: CropRect,
    annotations: &[Annotation],
    scale_factor: f32,
) -> image::RgbaImage {
    if screen.width() == 0 || screen.height() == 0 {
        return image::RgbaImage::new(1, 1);
    }
    let sf = scale_factor.max(1.0);
    let (cx, cy, cw, ch) = if crop.w <= 0.0 || crop.h <= 0.0 {
        (0, 0, screen.width(), screen.height())
    } else {
        let b = crop.to_u32_bounds(screen.width(), screen.height());
        if b.2 == 0 || b.3 == 0 {
            (
                b.0.min(screen.width().saturating_sub(1)),
                b.1.min(screen.height().saturating_sub(1)),
                1,
                1,
            )
        } else {
            b
        }
    };
    let mut out = image::imageops::crop_imm(screen, cx, cy, cw, ch).to_image();
    let (ox, oy) = (cx as f32, cy as f32);
    let w = cw as i32;
    let h = ch as i32;

    // Bước 2: pass Blur trước — chỉ ảnh hưởng nền gốc.
    for ann in annotations {
        if let AnnotationKind::Blur {
            x1,
            y1,
            x2,
            y2,
            mode,
            strength,
        } = &ann.kind
        {
            let rx0 = (*x1 - ox).min(*x2 - ox);
            let ry0 = (*y1 - oy).min(*y2 - oy);
            let rx1 = (*x1 - ox).max(*x2 - ox);
            let ry1 = (*y1 - oy).max(*y2 - oy);
            apply_blur_pass(
                &mut out,
                (
                    rx0.floor() as i32,
                    ry0.floor() as i32,
                    rx1.ceil() as i32,
                    ry1.ceil() as i32,
                ),
                *mode,
                *strength,
                sf,
            );
            let _ = (w, h);
        }
    }

    // Bước 3: vector còn lại theo thứ tự z-order.
    for ann in annotations {
        let rgb = ann.color_rgb;
        let sw = stroke_width(ann.size_level) * sf;
        match &ann.kind {
            AnnotationKind::Blur { .. } => {}
            AnnotationKind::Rect { x1, y1, x2, y2 } => {
                draw_rect_outline(&mut out, x1 - ox, y1 - oy, x2 - ox, y2 - oy, sw, rgb);
            }
            AnnotationKind::Ellipse { x1, y1, x2, y2 } => {
                draw_ellipse_outline(&mut out, x1 - ox, y1 - oy, x2 - ox, y2 - oy, sw, rgb);
            }
            AnnotationKind::Line { x1, y1, x2, y2 } => {
                draw_segment(&mut out, (x1 - ox, y1 - oy), (x2 - ox, y2 - oy), sw, rgb, 1.0);
            }
            AnnotationKind::Arrow { x1, y1, x2, y2 } => {
                draw_arrow(&mut out, (x1 - ox, y1 - oy), (x2 - ox, y2 - oy), sw, rgb);
            }
            AnnotationKind::Pen { points } => {
                let pts: Vec<(f32, f32)> =
                    points.iter().map(|p| (p.0 - ox, p.1 - oy)).collect();
                if pts.len() == 1 {
                    draw_segment(&mut out, pts[0], pts[0], sw, rgb, 1.0);
                } else {
                    for seg in pts.windows(2) {
                        draw_segment(&mut out, seg[0], seg[1], sw, rgb, 1.0);
                    }
                }
            }
            AnnotationKind::Highlighter { points } => {
                let pts: Vec<(f32, f32)> =
                    points.iter().map(|p| (p.0 - ox, p.1 - oy)).collect();
                draw_polyline_masked(
                    &mut out,
                    &pts,
                    highlighter_width(ann.size_level) * sf,
                    rgb,
                    0.36,
                );
            }
            AnnotationKind::Text { x, y, text } => {
                if text.trim().is_empty() {
                    continue;
                }
                if let Some(font) = bold_font() {
                    let _ = draw_text_block(
                        &mut out,
                        font,
                        text,
                        x - ox,
                        y - oy,
                        font_size(ann.size_level) * sf,
                        rgb,
                        None,
                        true,
                    );
                }
            }
            AnnotationKind::SpeechBubble {
                x,
                y,
                w: bw,
                h: bh,
                tail_x,
                tail_y,
                text,
                style,
            } => {
                draw_speech_bubble(
                    &mut out,
                    x - ox,
                    y - oy,
                    (*bw).max(1.0),
                    (*bh).max(1.0),
                    (tail_x - ox, tail_y - oy),
                    text,
                    *style,
                    rgb,
                    ann.size_level,
                    sf,
                );
            }
            AnnotationKind::StepNumber {
                cx: scx,
                cy: scy,
                number,
                tail,
            } => {
                draw_step_number(
                    &mut out,
                    scx - ox,
                    scy - oy,
                    *number,
                    tail.map(|t| (t.0 - ox, t.1 - oy)),
                    rgb,
                    ann.size_level,
                    sf,
                );
            }
        }
    }
    out
}

/// Lượt font dự phòng tham chiếu để linker giữ nhánh Regular (Text mảnh tương lai).
#[allow(dead_code)]
fn _regular_font_ref() -> Option<&'static FontRef<'static>> {
    regular_font()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gradient_image(w: u32, h: u32) -> image::RgbaImage {
        let mut img = image::RgbaImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                img.put_pixel(
                    x,
                    y,
                    image::Rgba([
                        ((x * 255 / w.max(1)) as u8),
                        ((y * 255 / h.max(1)) as u8),
                        (((x + y) * 255 / (w + h).max(1)) as u8),
                        255,
                    ]),
                );
            }
        }
        img
    }

    fn white_image(w: u32, h: u32) -> image::RgbaImage {
        image::RgbaImage::from_pixel(w, h, image::Rgba([255, 255, 255, 255]))
    }

    fn count_not_white(img: &image::RgbaImage, x0: u32, y0: u32, x1: u32, y1: u32) -> u32 {
        let mut n = 0u32;
        for y in y0..y1.min(img.height()) {
            for x in x0..x1.min(img.width()) {
                let p = img.get_pixel(x, y);
                if p[0] != 255 || p[1] != 255 || p[2] != 255 {
                    n += 1;
                }
            }
        }
        n
    }

    #[test]
    fn crop_rect_normalizes_and_clamps_to_image_bounds() {
        let r = CropRect { x: 50.0, y: 40.0, w: -30.0, h: -15.0 }.normalized();
        assert_eq!(r, CropRect { x: 20.0, y: 25.0, w: 30.0, h: 15.0 });
        let c = CropRect { x: -10.0, y: 90.0, w: 500.0, h: 500.0 }.clamped(100.0, 120.0);
        assert_eq!(c.x, 0.0);
        assert_eq!(c.y, 90.0);
        assert_eq!(c.w, 100.0);
        assert_eq!(c.h, 30.0);
        assert_eq!(
            CropRect { x: 10.4, y: 5.6, w: 20.2, h: 9.8 }.to_u32_bounds(100, 100),
            (10, 6, 20, 10)
        );
        // Vùng nằm ngoài ảnh hoàn toàn -> bề ngang 0 sau kẹp.
        let outside = CropRect { x: 500.0, y: 0.0, w: 40.0, h: 10.0 }.clamped(100.0, 100.0);
        assert_eq!(outside.w, 0.0);
    }

    #[test]
    fn rasterize_mosaic_and_box_blur_modify_region_without_out_of_bounds() {
        let screen = gradient_image(64, 64);
        let mosaic = vec![Annotation {
            id: 1,
            color_rgb: 0xef4444,
            size_level: 1,
            kind: AnnotationKind::Blur {
                x1: 8.0,
                y1: 8.0,
                x2: 40.0,
                y2: 40.0,
                mode: BlurMode::Mosaic,
                strength: 2,
            },
        }];
        let out = rasterize_selection(&screen, CropRect { x: 0.0, y: 0.0, w: 64.0, h: 64.0 }, &mosaic, 1.0);
        assert_eq!(out.dimensions(), (64, 64));
        // Trong vùng: block đầu tiên đồng nhất hoàn toàn (pixel kề bằng nhau).
        assert_eq!(out.get_pixel(10, 10), out.get_pixel(11, 11));
        // Ngoài vùng: giữ nguyên pixel gốc.
        assert_eq!(out.get_pixel(50, 50), screen.get_pixel(50, 50));
        assert_eq!(out.get_pixel(2, 2), screen.get_pixel(2, 2));

        let blur = vec![Annotation {
            id: 2,
            color_rgb: 0xef4444,
            size_level: 1,
            kind: AnnotationKind::Blur {
                x1: 8.0,
                y1: 8.0,
                x2: 40.0,
                y2: 40.0,
                mode: BlurMode::BoxBlur,
                strength: 2,
            },
        }];
        let out2 = rasterize_selection(&screen, CropRect { x: 0.0, y: 0.0, w: 64.0, h: 64.0 }, &blur, 1.0);
        assert_ne!(out2.get_pixel(25, 25), screen.get_pixel(25, 25));
        assert_eq!(out2.get_pixel(60, 4), screen.get_pixel(60, 4));

        // Xem trước cho canvas: cùng vùng, không tràn biên khi vùng sát mép.
        let preview = compute_blur_preview_rgba(
            &screen,
            CropRect { x: 55.0, y: 55.0, w: 40.0, h: 40.0 },
            BlurMode::Mosaic,
            1,
            1.0,
        )
        .expect("preview không được None");
        assert_eq!(preview.dimensions(), (9, 9));
    }

    #[test]
    fn rasterize_shapes_rect_ellipse_arrow_line_pen_highlighter() {
        let screen = white_image(160, 140);
        let crop = CropRect { x: 0.0, y: 0.0, w: 160.0, h: 140.0 };
        let red = 0xef4444u32;
        let anns = vec![
            Annotation { id: 1, color_rgb: red, size_level: 1, kind: AnnotationKind::Rect { x1: 10.0, y1: 10.0, x2: 50.0, y2: 40.0 } },
            Annotation { id: 2, color_rgb: 0x0ea5e9, size_level: 1, kind: AnnotationKind::Ellipse { x1: 70.0, y1: 10.0, x2: 110.0, y2: 40.0 } },
            Annotation { id: 3, color_rgb: 0xaf4444, size_level: 1, kind: AnnotationKind::Line { x1: 10.0, y1: 70.0, x2: 50.0, y2: 70.0 } },
            Annotation { id: 4, color_rgb: 0x22c55e, size_level: 1, kind: AnnotationKind::Arrow { x1: 70.0, y1: 70.0, x2: 110.0, y2: 70.0 } },
            Annotation { id: 5, color_rgb: 0x111827, size_level: 1, kind: AnnotationKind::Pen { points: vec![(10.0, 100.0), (30.0, 115.0), (50.0, 100.0)] } },
            Annotation { id: 6, color_rgb: 0xeab308, size_level: 1, kind: AnnotationKind::Highlighter { points: vec![(70.0, 105.0), (110.0, 105.0)] } },
        ];
        let out = rasterize_selection(&screen, crop, &anns, 1.0);
        let is_color = |p: &image::Rgba<u8>, rgb: u32| -> bool {
            p[0] == ((rgb >> 16) & 0xff) as u8
                && p[1] == ((rgb >> 8) & 0xff) as u8
                && p[2] == (rgb & 0xff) as u8
        };
        // Viền Rect trên (y=10) và Ellipse đỉnh (90, 10).
        assert!(is_color(out.get_pixel(30, 10), red), "rect border");
        assert!(is_color(out.get_pixel(90, 10), 0x0ea5e9), "ellipse border");
        // Thân Line và thân Arrow.
        assert!(is_color(out.get_pixel(30, 70), 0xaf4444), "line body");
        assert!(is_color(out.get_pixel(90, 70), 0x22c55e), "arrow body");
        // Điểm đỉnh Pen.
        assert!(is_color(out.get_pixel(30, 115), 0x111827), "pen point");
        // Dạ quang: hoà trộn bán trong suốt — khác trắng và khác màu đặc.
        let hl = out.get_pixel(90, 105);
        assert!(hl[0] != 255 || hl[1] != 255, "highlighter phải khác nền");
        assert!(!is_color(hl, 0xeab308), "highlighter không được đậm đặc");
        // Cắt vùng con: toạ độ annotation dịch theo gốc cắt.
        let sub = rasterize_selection(
            &screen,
            CropRect { x: 60.0, y: 60.0, w: 60.0, h: 60.0 },
            &anns,
            1.0,
        );
        assert_eq!(sub.dimensions(), (60, 60));
        assert!(is_color(sub.get_pixel(30, 10), 0x22c55e), "arrow dịch gốc cắt");
    }

    #[test]
    fn arrow_tip_has_no_shaft_overshoot() {
        let screen = white_image(80, 60);
        let crop = CropRect { x: 0.0, y: 0.0, w: 80.0, h: 60.0 };
        let anns = vec![Annotation {
            id: 1,
            color_rgb: 0x22c55e,
            size_level: 2,
            kind: AnnotationKind::Arrow { x1: 10.0, y1: 30.0, x2: 60.0, y2: 30.0 },
        }];
        let out = rasterize_selection(&screen, crop, &anns, 1.0);
        let green = image::Rgba([0x22, 0xc5, 0x5e, out.get_pixel(30, 30)[3]]);
        assert_eq!(out.get_pixel(30, 30), &green, "shaft");
        assert_eq!(out.get_pixel(55, 30), &green, "head body");
        let past = out.get_pixel(63, 30);
        assert_eq!(&past.0[..3], &[255, 255, 255], "no overshoot past apex");
    }

    #[test]
    fn rasterize_vietnamese_text_speech_bubble_and_step_number_render_glyphs() {
        let screen = white_image(280, 200);
        let crop = CropRect { x: 0.0, y: 0.0, w: 280.0, h: 200.0 };
        let anns = vec![
            Annotation {
                id: 1,
                color_rgb: 0x111827,
                size_level: 2,
                kind: AnnotationKind::Text {
                    x: 12.0,
                    y: 12.0,
                    text: "Tiếng Việt có dấu 123".to_string(),
                },
            },
            Annotation {
                id: 2,
                color_rgb: 0xef4444,
                size_level: 1,
                kind: AnnotationKind::SpeechBubble {
                    x: 12.0,
                    y: 70.0,
                    w: 150.0,
                    h: 60.0,
                    tail_x: 60.0,
                    tail_y: 160.0,
                    text: "Chú thích 12".to_string(),
                    style: BubbleStyle::Accent,
                },
            },
            Annotation {
                id: 3,
                color_rgb: 0x0ea5e9,
                size_level: 1,
                kind: AnnotationKind::StepNumber { cx: 220.0, cy: 40.0, number: 1, tail: None },
            },
            Annotation {
                id: 4,
                color_rgb: 0x0ea5e9,
                size_level: 1,
                kind: AnnotationKind::StepNumber { cx: 220.0, cy: 100.0, number: 12, tail: Some((200.0, 140.0)) },
            },
        ];
        let out = rasterize_selection(&screen, crop, &anns, 1.0);
        // Chữ tiếng Việt có dấu vẽ ra lượng lớn pixel mực.
        let text_px = count_not_white(&out, 8, 8, 270, 55);
        assert!(text_px > 80, "text glyph pixels = {text_px}");
        // Đuôi bong bóng: điểm gần đầu đuôi đã tô nền Accent (đỏ).
        let tail_px = out.get_pixel(60, 150);
        assert!(
            tail_px[0] > 180 && tail_px[1] < 120,
            "bubble tail pixel = {tail_px:?}"
        );
        // Thân bong bóng nền đỏ, chữ bên trong có pixel trắng khác nền.
        let body_px = out.get_pixel(20, 78);
        assert!(body_px[0] > 180, "bubble body = {body_px:?}");
        // Tem số 1: tâm tem màu chọn, vành trắng quanh tem.
        let c1 = out.get_pixel(228, 40);
        assert!(c1[2] > 180, "step1 fill = {c1:?}");
        // Tem số 12: trong hình tròn có pixel mực chữ (trắng trên nền xanh đậm).
        let mut ink = 0u32;
        for y in 88..112 {
            for x in 208..232 {
                let p = out.get_pixel(x, y);
                if p[0] > 200 && p[1] > 200 && p[2] > 200 {
                    ink += 1;
                }
            }
        }
        assert!(ink > 4, "step12 digit pixels = {ink}");
        // Đuôi tem 12 nối ra ngoài: pixel tại trung điểm đoạn đuôi có màu tem.
        let mid = out.get_pixel(210, 120);
        assert!(mid[2] > 120 && mid[0] < 150, "step tail = {mid:?}");
    }

    #[test]
    fn speech_bubble_contour_is_unified_closed_and_clamps_tail_base_for_all_four_edges() {
        let (x, y, w, h, radius) = (20.0f32, 20.0f32, 160.0f32, 90.0f32, 10.0f32);
        // (đầu đuôi, hai chân đuôi kỳ vọng, hướng vào trong thân)
        let cases: [((f32, f32), (f32, f32), (f32, f32), (f32, f32)); 4] = [
            ((100.0, -10.0), (84.0, 20.0), (116.0, 20.0), (0.0, 3.0)),
            ((210.0, 65.0), (180.0, 51.0), (180.0, 79.0), (-3.0, 0.0)),
            ((100.0, 140.0), (84.0, 110.0), (116.0, 110.0), (0.0, -3.0)),
            ((10.0, 65.0), (20.0, 51.0), (20.0, 79.0), (3.0, 0.0)),
        ];
        for (tail, base_a, base_b, inward) in cases {
            let contour = speech_bubble_contour(x, y, w, h, tail, radius);
            assert!(contour.len() >= 40, "contour quá ít điểm: {}", contour.len());
            // Đầu đuôi bo tròn nhẹ: điểm mẫu gần đầu đuôi nhất cách ≤ ~tip radius.
            let nearest_tail = contour
                .iter()
                .map(|p| (p.0 - tail.0).hypot(p.1 - tail.1))
                .fold(f32::INFINITY, f32::min);
            assert!(
                nearest_tail < 3.5,
                "tail {tail:?} không nằm trên contour (gần nhất {nearest_tail})"
            );
            // Tâm tam giác tạo bởi hai chân đuôi + đầu đuôi phải nằm TRONG
            // đa giác: đuôi nối liền một khối, không có cạnh cắt ngang.
            let centroid = (
                (base_a.0 + base_b.0 + tail.0) / 3.0,
                (base_a.1 + base_b.1 + tail.1) / 3.0,
            );
            assert!(
                point_in_polygon(centroid.0, centroid.1, &contour),
                "tâm đuôi {centroid:?} phải nằm trong contour cho tail {tail:?}"
            );
            // Điểm ngay phía trong đoạn nối hai chân đuôi cũng trong thân.
            let seam_in = (
                (base_a.0 + base_b.0) * 0.5 + inward.0,
                (base_a.1 + base_b.1) * 0.5 + inward.1,
            );
            assert!(
                point_in_polygon(seam_in.0, seam_in.1, &contour),
                "điểm nối chân đuôi {seam_in:?} phải nằm trong contour"
            );
            assert!(point_in_polygon(x + w * 0.5, y + h * 0.5, &contour));
            // Cả 4 điểm tiếp tuyến vào góc bo phải còn nguyên vẹn (không cắt xéo góc).
            for corner_anchor in [
                (x + w - radius, y),
                (x + w, y + h - radius),
                (x + radius, y + h),
                (x, y + radius),
            ] {
                assert!(
                    contour.iter().any(|p| (p.0 - corner_anchor.0).abs() < 1e-2
                        && (p.1 - corner_anchor.1).abs() < 1e-2),
                    "thiếu điểm tiếp tuyến góc bo {corner_anchor:?} cho tail {tail:?}"
                );
            }
            // Mọi điểm contour nằm trên chính cạnh gắn đuôi phải thuộc đoạn
            // thẳng an toàn giữa hai góc bo (chân đuôi đã kẹp chặt).
            for p in &contour {
                if (p.1 - y).abs() < 1e-3 && tail.1 < y {
                    assert!(
                        p.0 >= x + radius - 1e-3 && p.0 <= x + w - radius + 1e-3,
                        "điểm cạnh Trên {p:?} vượt đoạn thẳng an toàn"
                    );
                }
                if (p.1 - (y + h)).abs() < 1e-3 && tail.1 > y + h {
                    assert!(
                        p.0 >= x + radius - 1e-3 && p.0 <= x + w - radius + 1e-3,
                        "điểm cạnh Dưới {p:?} vượt đoạn thẳng an toàn"
                    );
                }
                if (p.0 - (x + w)).abs() < 1e-3 && tail.0 > x + w {
                    assert!(
                        p.1 >= y + radius - 1e-3 && p.1 <= y + h - radius + 1e-3,
                        "điểm cạnh Phải {p:?} vượt đoạn thẳng an toàn"
                    );
                }
                if (p.0 - x).abs() < 1e-3 && tail.0 < x {
                    assert!(
                        p.1 >= y + radius - 1e-3 && p.1 <= y + h - radius + 1e-3,
                        "điểm cạnh Trái {p:?} vượt đoạn thẳng an toàn"
                    );
                }
            }
        }
        // Đuôi gần góc: anchor bị kẹp về phía trong, chân đuôi không lấn góc bo.
        let tail = (28.0f32, -8.0f32);
        let contour = speech_bubble_contour(x, y, w, h, tail, radius);
        let anchor = (tail.0 * 0.72 + 100.0 * 0.28).clamp(32.0 + 16.0, 168.0 - 16.0);
        let centroid = ((anchor - 16.0 + anchor + 16.0 + tail.0) / 3.0, (y + y + tail.1) / 3.0);
        assert!(
            point_in_polygon(centroid.0, centroid.1, &contour),
            "đuôi gần góc phải nối liền thân"
        );
        for p in &contour {
            if (p.1 - y).abs() < 1e-3 {
                assert!(
                    p.0 >= x + radius - 1e-3 && p.0 <= x + w - radius + 1e-3,
                    "điểm cạnh Trên của đuôi gần góc {p:?} vượt đoạn thẳng"
                );
            }
        }
    }

    #[test]
    fn rasterize_speech_bubble_has_no_seam_across_tail_base() {
        let screen =
            image::RgbaImage::from_pixel(260, 200, image::Rgba([40, 60, 80, 255]));
        let anns = vec![Annotation {
            id: 1,
            color_rgb: 0xef4444,
            size_level: 1,
            kind: AnnotationKind::SpeechBubble {
                x: 40.0,
                y: 40.0,
                w: 160.0,
                h: 80.0,
                tail_x: 120.0,
                tail_y: 165.0,
                text: String::new(),
                style: BubbleStyle::Light,
            },
        }];
        let out = rasterize_selection(
            &screen,
            CropRect { x: 0.0, y: 0.0, w: 260.0, h: 200.0 },
            &anns,
            1.0,
        );
        // Ngay chính giữa đường nối hai chân đuôi (cạnh dưới y=120): phải là
        // nền trắng của thân chứ KHÔNG có nét viền đỏ cắt ngang.
        for py in [114u32, 119, 120] {
            let seam = out.get_pixel(120, py);
            assert_eq!(
                [seam[0], seam[1], seam[2]],
                [255, 255, 255],
                "pixel (120,{py}) giữa chân đuôi phải là nền trắng, got {seam:?}"
            );
        }
        // Giữa đuôi cũng là nền trắng liền khối với thân.
        let tail_mid = out.get_pixel(120, 140);
        assert_eq!(
            [tail_mid[0], tail_mid[1], tail_mid[2]],
            [255, 255, 255],
            "pixel giữa đuôi phải là nền trắng, got {tail_mid:?}"
        );
    }
}
