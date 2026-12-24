//! Xử lý tách nền webcam (làm mờ hậu cảnh & thay phông nền ảo) 100% Pure Rust cục bộ:
//! - Chuẩn kiến trúc mở qua trait [`PortraitSegmenter`]:
//!   + Mặc định tích hợp [`TractSelfieSegmenter`] dùng `tract-onnx` (thuần Rust, không kéo C++/OpenCV)
//!     chạy mô hình MediaPipe Selfie Segmentation Landscape (`256×144`, ~451 KB, Apache-2.0) tải theo yêu cầu.
//!   + Sẵn sàng cắm thêm gói HD mở rộng bên ngoài (vd ONNX Runtime dynamic + MODNet/RMBG) về sau
//!     mà không phải thay đổi cấu trúc [`BackgroundProcessor`], `video.rs` hay giao diện.
//! - Mọi khung hình xử lý tại chỗ trên RAM (không gửi ra ngoài), hỗ trợ cả xem trước Cài đặt
//!   và cuộc gọi video 1-1 / nhóm thời gian thực.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use image::GenericImageView;
use tract_onnx::prelude::*;

/// Chiều rộng chuẩn của mô hình MediaPipe Selfie Segmentation Landscape.
pub const SELFIE_MODEL_W: usize = 256;
/// Chiều cao chuẩn của mô hình MediaPipe Selfie Segmentation Landscape.
pub const SELFIE_MODEL_H: usize = 144;

const OFFICE_BACKDROP_WEBP: &[u8] = include_bytes!("../assets/backdrops/office.webp");
const STUDIO_BACKDROP_WEBP: &[u8] = include_bytes!("../assets/backdrops/studio.webp");
const CAFE_BACKDROP_WEBP: &[u8] = include_bytes!("../assets/backdrops/cafe.webp");
const GRADIENT_BACKDROP_WEBP: &[u8] = include_bytes!("../assets/backdrops/gradient.webp");

/// Chế độ phông nền webcam whitelist cứng.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WebcamBackground {
    #[default]
    None,
    BlurSoft,
    BlurStrong,
    Office,
    Studio,
    Cafe,
    Gradient,
    Custom,
}

impl WebcamBackground {
    pub const ALL: &'static [Self] = &[
        Self::None,
        Self::BlurSoft,
        Self::BlurStrong,
        Self::Office,
        Self::Studio,
        Self::Cafe,
        Self::Gradient,
        Self::Custom,
    ];

    pub fn as_key(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::BlurSoft => "blur_soft",
            Self::BlurStrong => "blur_strong",
            Self::Office => "office",
            Self::Studio => "studio",
            Self::Cafe => "cafe",
            Self::Gradient => "gradient",
            Self::Custom => "custom",
        }
    }

    /// Parse từ khoá đã lưu (case-insensitive, trim); mọi chuỗi lạ đều fallback `None`.
    pub fn from_key(key: &str) -> Self {
        match key.trim().to_ascii_lowercase().as_str() {
            "blur_soft" | "blur" | "soft_blur" => Self::BlurSoft,
            "blur_strong" | "strong_blur" => Self::BlurStrong,
            "office" => Self::Office,
            "studio" => Self::Studio,
            "cafe" | "coffee" => Self::Cafe,
            "gradient" | "abstract" => Self::Gradient,
            "custom" => Self::Custom,
            _ => Self::None,
        }
    }

    pub fn needs_segmentation(self) -> bool {
        !matches!(self, Self::None)
    }

    /// Dữ liệu ảnh WebP 640×480 nhúng sẵn cho các phông nền chủ đề thật
    /// (dùng chung cho cả bộ ghép video lẫn ảnh thu nhỏ xem trước trong Cài đặt).
    pub fn preset_webp_bytes(self) -> Option<&'static [u8]> {
        match self {
            Self::Office => Some(OFFICE_BACKDROP_WEBP),
            Self::Studio => Some(STUDIO_BACKDROP_WEBP),
            Self::Cafe => Some(CAFE_BACKDROP_WEBP),
            Self::Gradient => Some(GRADIENT_BACKDROP_WEBP),
            Self::None | Self::BlurSoft | Self::BlurStrong | Self::Custom => None,
        }
    }
}

/// Cấu hình tách nền truyền từ tầng ứng dụng xuống `video.rs`.
#[derive(Clone, Debug)]
pub struct WebcamBackgroundConfig {
    pub mode: WebcamBackground,
    pub model_path: PathBuf,
    pub custom_image_path: Option<PathBuf>,
}

/// Ranh giới trừu tượng cho bộ tách chủ thể người (Portrait Segmentation).
/// Nhờ trait này, gói tách nền HD ngoài (ONNX Runtime / MODNet tải bổ sung) có thể cắm vào
/// song song mà không phải sửa pipeline video hay UI.
pub trait PortraitSegmenter: Send {
    fn name(&self) -> &'static str;

    /// Đầu vào: ảnh RGB24 (`w * h * 3` byte).
    /// Đầu ra: ghi mặt nạ độ mờ chủ thể (`0 = nền`, `255 = người`) vào `out_mask`,
    /// trả về kích thước `(mask_w, mask_h)` của mặt nạ.
    fn segment_rgb24(
        &mut self,
        rgb: &[u8],
        w: u32,
        h: u32,
        out_mask: &mut Vec<u8>,
    ) -> Option<(u32, u32)>;
}

/// Bộ tách nền thuần Rust dùng `tract-onnx` chạy MediaPipe Selfie Segmentation Landscape (`256×144`).
pub struct TractSelfieSegmenter {
    model: Arc<TypedRunnableModel>,
    input_nchw: Vec<f32>,
}

impl TractSelfieSegmenter {
    pub fn load(model_path: &Path) -> Result<Self, String> {
        if !model_path.is_file() {
            return Err(format!(
                "chưa có tệp mô hình tách nền tại {}",
                model_path.display()
            ));
        }
        let onnx = tract_onnx::onnx();
        let mut proto = onnx
            .proto_model_for_path(model_path)
            .map_err(|e| format!("đọc ONNX tách nền {}: {e}", model_path.display()))?;
        if let Some(g) = proto.graph.as_mut() {
            g.value_info.clear();
        }
        let model = onnx
            .with_ignore_output_shapes(true)
            .model_for_proto_model(&proto)
            .map_err(|e| format!("parse ONNX tách nền: {e}"))?
            .with_input_fact(0, f32::fact([1, 3, SELFIE_MODEL_H, SELFIE_MODEL_W]).into())
            .map_err(|e| format!("input fact tách nền: {e}"))?
            .into_optimized()
            .map_err(|e| format!("tối ưu ONNX tách nền: {e}"))?
            .into_runnable()
            .map_err(|e| format!("biên dịch ONNX tách nền: {e}"))?;
        Ok(Self {
            model,
            input_nchw: vec![0.0f32; 3 * SELFIE_MODEL_H * SELFIE_MODEL_W],
        })
    }
}

impl PortraitSegmenter for TractSelfieSegmenter {
    fn name(&self) -> &'static str {
        "tract-selfie-landscape-256x144"
    }

    fn segment_rgb24(
        &mut self,
        rgb: &[u8],
        w: u32,
        h: u32,
        out_mask: &mut Vec<u8>,
    ) -> Option<(u32, u32)> {
        let src_w = w as usize;
        let src_h = h as usize;
        if src_w == 0 || src_h == 0 || rgb.len() < src_w.checked_mul(src_h)?.checked_mul(3)? {
            return None;
        }
        let plane = SELFIE_MODEL_W * SELFIE_MODEL_H;
        // Scale bilinear nhanh sang NCHW f32 [0.0..=1.0] đúng `preprocessor_config.json`.
        let scale_x = (src_w as f32) / (SELFIE_MODEL_W as f32);
        let scale_y = (src_h as f32) / (SELFIE_MODEL_H as f32);
        let inv255 = 1.0f32 / 255.0;
        let (r_plane, gb_planes) = self.input_nchw.split_at_mut(plane);
        let (g_plane, b_plane) = gb_planes.split_at_mut(plane);

        for dy in 0..SELFIE_MODEL_H {
            let fy = ((dy as f32 + 0.5) * scale_y - 0.5).clamp(0.0, (src_h - 1) as f32);
            let y0 = fy.floor() as usize;
            let y1 = (y0 + 1).min(src_h - 1);
            let wy = fy - y0 as f32;
            let wy0 = 1.0 - wy;
            let row0 = y0 * src_w;
            let row1 = y1 * src_w;
            let dst_row = dy * SELFIE_MODEL_W;
            for dx in 0..SELFIE_MODEL_W {
                let fx = ((dx as f32 + 0.5) * scale_x - 0.5).clamp(0.0, (src_w - 1) as f32);
                let x0 = fx.floor() as usize;
                let x1 = (x0 + 1).min(src_w - 1);
                let wx = fx - x0 as f32;
                let wx0 = 1.0 - wx;
                let w00 = wx0 * wy0;
                let w10 = wx * wy0;
                let w01 = wx0 * wy;
                let w11 = wx * wy;
                let i00 = (row0 + x0) * 3;
                let i10 = (row0 + x1) * 3;
                let i01 = (row1 + x0) * 3;
                let i11 = (row1 + x1) * 3;
                let r = rgb[i00] as f32 * w00
                    + rgb[i10] as f32 * w10
                    + rgb[i01] as f32 * w01
                    + rgb[i11] as f32 * w11;
                let g = rgb[i00 + 1] as f32 * w00
                    + rgb[i10 + 1] as f32 * w10
                    + rgb[i01 + 1] as f32 * w01
                    + rgb[i11 + 1] as f32 * w11;
                let b = rgb[i00 + 2] as f32 * w00
                    + rgb[i10 + 2] as f32 * w10
                    + rgb[i01 + 2] as f32 * w01
                    + rgb[i11 + 2] as f32 * w11;
                let dst = dst_row + dx;
                r_plane[dst] = r * inv255;
                g_plane[dst] = g * inv255;
                b_plane[dst] = b * inv255;
            }
        }

        let input = Tensor::from_shape(&[1, 3, SELFIE_MODEL_H, SELFIE_MODEL_W], &self.input_nchw)
            .ok()?;
        let outputs = self.model.run(tvec!(input.into())).ok()?;
        let first = outputs.first()?;
        let view = first.to_plain_array_view::<f32>().ok()?;
        let slice = view.as_slice()?;
        out_mask.clear();
        out_mask.reserve(plane);

        if slice.len() == plane {
            for &p in slice {
                out_mask.push((p.clamp(0.0, 1.0) * 255.0).round() as u8);
            }
        } else if slice.len() == plane * 2 {
            // Một số bản chuyển đổi xuất 2 kênh [bg, fg] theo NCHW hoặc NHWC.
            let shape = view.shape();
            let is_nhwc = shape.last().copied() == Some(2);
            if is_nhwc {
                for pair in slice.chunks_exact(2) {
                    out_mask.push((pair[1].clamp(0.0, 1.0) * 255.0).round() as u8);
                }
            } else {
                for &p in &slice[plane..] {
                    out_mask.push((p.clamp(0.0, 1.0) * 255.0).round() as u8);
                }
            }
        } else {
            return None;
        }
        Some((SELFIE_MODEL_W as u32, SELFIE_MODEL_H as u32))
    }
}

/// Bộ xử lý hậu cảnh thời gian thực (tách nền + chống nháy viền + làm mờ / thay nền ảo).
pub struct BackgroundProcessor {
    segmenter: Box<dyn PortraitSegmenter>,
    mode: WebcamBackground,
    frame_w: u32,
    frame_h: u32,
    static_bg_rgb: Option<Vec<u8>>,
    raw_mask: Vec<u8>,
    ema_mask: Vec<f32>,
    smooth_mask: Vec<u8>,
    blur_small: Vec<u8>,
    blur_tmp: Vec<u8>,
}

impl BackgroundProcessor {
    pub fn from_config(
        cfg: &WebcamBackgroundConfig,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        let segmenter = TractSelfieSegmenter::load(&cfg.model_path)?;
        Ok(Self::with_segmenter(
            Box::new(segmenter),
            cfg.mode,
            cfg.custom_image_path.as_deref(),
            width,
            height,
        ))
    }

    pub fn with_segmenter(
        segmenter: Box<dyn PortraitSegmenter>,
        mode: WebcamBackground,
        custom_image_path: Option<&Path>,
        width: u32,
        height: u32,
    ) -> Self {
        let mut effective_mode = mode;
        let static_bg_rgb = match mode {
            WebcamBackground::Office
            | WebcamBackground::Studio
            | WebcamBackground::Cafe
            | WebcamBackground::Gradient => Some(load_preset_backdrop_rgb24(mode, width, height)),
            WebcamBackground::Custom => match custom_image_path
                .and_then(|p| load_cover_rgb24(p, width, height).ok())
            {
                Some(rgb) => Some(rgb),
                None => {
                    effective_mode = WebcamBackground::BlurSoft;
                    None
                }
            },
            WebcamBackground::None | WebcamBackground::BlurSoft | WebcamBackground::BlurStrong => {
                None
            }
        };
        Self {
            segmenter,
            mode: effective_mode,
            frame_w: width,
            frame_h: height,
            static_bg_rgb,
            raw_mask: Vec::with_capacity(SELFIE_MODEL_W * SELFIE_MODEL_H),
            ema_mask: Vec::new(),
            smooth_mask: Vec::new(),
            blur_small: Vec::new(),
            blur_tmp: Vec::new(),
        }
    }

    pub fn segmenter_name(&self) -> &'static str {
        self.segmenter.name()
    }

    pub fn effective_mode(&self) -> WebcamBackground {
        self.mode
    }

    /// Xử lý tách nền & ghép hậu cảnh trực tiếp lên buffer RGB24 (`w * h * 3` byte).
    pub fn process_rgb24_in_place(&mut self, rgb: &mut [u8], w: u32, h: u32) {
        if !self.mode.needs_segmentation() || w == 0 || h == 0 {
            return;
        }
        let expected = (w as usize).saturating_mul(h as usize).saturating_mul(3);
        if rgb.len() < expected {
            return;
        }
        if w != self.frame_w || h != self.frame_h {
            self.frame_w = w;
            self.frame_h = h;
            self.static_bg_rgb = match self.mode {
                WebcamBackground::Office
                | WebcamBackground::Studio
                | WebcamBackground::Cafe
                | WebcamBackground::Gradient => Some(load_preset_backdrop_rgb24(self.mode, w, h)),
                _ => self.static_bg_rgb.take(),
            };
        }
        let Some((mw, mh)) = self
            .segmenter
            .segment_rgb24(&rgb[..expected], w, h, &mut self.raw_mask)
        else {
            return;
        };
        let mw_u = mw as usize;
        let mh_u = mh as usize;
        let mlen = mw_u * mh_u;
        if mlen == 0 || self.raw_mask.len() < mlen {
            return;
        }

        // 1) Làm mượt theo thời gian (EMA) chống nháy viền tóc/vai.
        if self.ema_mask.len() != mlen {
            self.ema_mask.resize(mlen, 0.0);
            for i in 0..mlen {
                self.ema_mask[i] = self.raw_mask[i] as f32 / 255.0;
            }
        } else {
            for i in 0..mlen {
                let curr = self.raw_mask[i] as f32 / 255.0;
                // Phản hồi nhanh khi di chuyển mạnh, lọc nhiễu khi đứng yên.
                let diff = (curr - self.ema_mask[i]).abs();
                let weight = if diff > 0.35 { 0.86 } else { 0.68 };
                self.ema_mask[i] = weight * curr + (1.0 - weight) * self.ema_mask[i];
            }
        }

        // 2) Khử răng cưa 3×3 + nén biên nhẹ (smoothstep 0.16..0.82) cho chủ thể chắc nét.
        self.smooth_mask.resize(mlen, 0);
        feather_and_tighten_mask(&self.ema_mask, mw_u, mh_u, &mut self.smooth_mask);

        // 3) Ghép hậu cảnh.
        match self.mode {
            WebcamBackground::BlurSoft => {
                let (bw, bh) = build_blurred_small_rgb(
                    &rgb[..expected],
                    w as usize,
                    h as usize,
                    4,
                    3,
                    &mut self.blur_small,
                    &mut self.blur_tmp,
                );
                composite_with_scaled_bg(
                    &mut rgb[..expected],
                    w as usize,
                    h as usize,
                    &self.blur_small,
                    bw,
                    bh,
                    &self.smooth_mask,
                    mw_u,
                    mh_u,
                );
            }
            WebcamBackground::BlurStrong => {
                let (bw, bh) = build_blurred_small_rgb(
                    &rgb[..expected],
                    w as usize,
                    h as usize,
                    8,
                    3,
                    &mut self.blur_small,
                    &mut self.blur_tmp,
                );
                composite_with_scaled_bg(
                    &mut rgb[..expected],
                    w as usize,
                    h as usize,
                    &self.blur_small,
                    bw,
                    bh,
                    &self.smooth_mask,
                    mw_u,
                    mh_u,
                );
            }
            WebcamBackground::Office
            | WebcamBackground::Studio
            | WebcamBackground::Cafe
            | WebcamBackground::Gradient
            | WebcamBackground::Custom => {
                if let Some(bg) = self.static_bg_rgb.as_deref() {
                    if bg.len() >= expected {
                        composite_with_same_size_bg(
                            &mut rgb[..expected],
                            w as usize,
                            h as usize,
                            &bg[..expected],
                            &self.smooth_mask,
                            mw_u,
                            mh_u,
                        );
                    }
                }
            }
            WebcamBackground::None => {}
        }
    }
}

/// Làm mềm biên 3×3 kết hợp smoothstep [0.16..0.82] giúp viền tóc tự nhiên mà không bị mờ đục nền.
fn feather_and_tighten_mask(src: &[f32], w: usize, h: usize, out: &mut [u8]) {
    for y in 0..h {
        let ym = y.saturating_sub(1);
        let yp = (y + 1).min(h - 1);
        for x in 0..w {
            let xm = x.saturating_sub(1);
            let xp = (x + 1).min(w - 1);
            let avg = (src[ym * w + xm]
                + src[ym * w + x] * 2.0
                + src[ym * w + xp]
                + src[y * w + xm] * 2.0
                + src[y * w + x] * 4.0
                + src[y * w + xp] * 2.0
                + src[yp * w + xm]
                + src[yp * w + x] * 2.0
                + src[yp * w + xp])
                * (1.0 / 16.0);
            let t = ((avg - 0.16) / (0.82 - 0.16)).clamp(0.0, 1.0);
            let s = t * t * (3.0 - 2.0 * t);
            out[y * w + x] = (s * 255.0).round() as u8;
        }
    }
}

/// Thu nhỏ khung hình theo tỉ lệ `div` rồi làm mờ hộp 2 lượt (separable box blur) cực nhanh.
fn build_blurred_small_rgb(
    src: &[u8],
    w: usize,
    h: usize,
    div: usize,
    radius: usize,
    small: &mut Vec<u8>,
    tmp: &mut Vec<u8>,
) -> (usize, usize) {
    let bw = (w / div).max(16);
    let bh = (h / div).max(12);
    small.resize(bw * bh * 3, 0);
    tmp.resize(bw * bh * 3, 0);

    // Trung bình khối (box downsample) chống aliasing.
    for by in 0..bh {
        let sy0 = (by * h) / bh;
        let sy1 = (((by + 1) * h) / bh).max(sy0 + 1).min(h);
        for bx in 0..bw {
            let sx0 = (bx * w) / bw;
            let sx1 = (((bx + 1) * w) / bw).max(sx0 + 1).min(w);
            let mut sr = 0u32;
            let mut sg = 0u32;
            let mut sb = 0u32;
            let mut cnt = 0u32;
            for sy in sy0..sy1 {
                let row = sy * w;
                for sx in sx0..sx1 {
                    let i = (row + sx) * 3;
                    sr += src[i] as u32;
                    sg += src[i + 1] as u32;
                    sb += src[i + 2] as u32;
                    cnt += 1;
                }
            }
            let o = (by * bw + bx) * 3;
            small[o] = (sr / cnt) as u8;
            small[o + 1] = (sg / cnt) as u8;
            small[o + 2] = (sb / cnt) as u8;
        }
    }

    // 2 lượt separable box blur -> xấp xỉ mượt Gaussian bokeh.
    for _ in 0..2 {
        box_blur_h(small, tmp, bw, bh, radius);
        box_blur_v(tmp, small, bw, bh, radius);
    }
    (bw, bh)
}

fn box_blur_h(src: &[u8], dst: &mut [u8], w: usize, h: usize, radius: usize) {
    let win = (radius * 2 + 1) as u32;
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let mut sr = 0u32;
            let mut sg = 0u32;
            let mut sb = 0u32;
            for k in 0..=(radius * 2) {
                let sx = (x + k).saturating_sub(radius).min(w - 1);
                let i = (row + sx) * 3;
                sr += src[i] as u32;
                sg += src[i + 1] as u32;
                sb += src[i + 2] as u32;
            }
            let o = (row + x) * 3;
            dst[o] = (sr / win) as u8;
            dst[o + 1] = (sg / win) as u8;
            dst[o + 2] = (sb / win) as u8;
        }
    }
}

fn box_blur_v(src: &[u8], dst: &mut [u8], w: usize, h: usize, radius: usize) {
    let win = (radius * 2 + 1) as u32;
    for y in 0..h {
        for x in 0..w {
            let mut sr = 0u32;
            let mut sg = 0u32;
            let mut sb = 0u32;
            for k in 0..=(radius * 2) {
                let sy = (y + k).saturating_sub(radius).min(h - 1);
                let i = (sy * w + x) * 3;
                sr += src[i] as u32;
                sg += src[i + 1] as u32;
                sb += src[i + 2] as u32;
            }
            let o = (y * w + x) * 3;
            dst[o] = (sr / win) as u8;
            dst[o + 1] = (sg / win) as u8;
            dst[o + 2] = (sb / win) as u8;
        }
    }
}

#[inline]
fn sample_mask_bilinear(mask: &[u8], mw: usize, mh: usize, fx: f32, fy: f32) -> u32 {
    let x0 = (fx.floor() as usize).min(mw - 1);
    let y0 = (fy.floor() as usize).min(mh - 1);
    let x1 = (x0 + 1).min(mw - 1);
    let y1 = (y0 + 1).min(mh - 1);
    let wx = fx - x0 as f32;
    let wy = fy - y0 as f32;
    let m00 = mask[y0 * mw + x0] as f32;
    let m10 = mask[y0 * mw + x1] as f32;
    let m01 = mask[y1 * mw + x0] as f32;
    let m11 = mask[y1 * mw + x1] as f32;
    let top = m00 + (m10 - m00) * wx;
    let bot = m01 + (m11 - m01) * wx;
    (top + (bot - top) * wy).round().clamp(0.0, 255.0) as u32
}

#[allow(clippy::too_many_arguments)]
fn composite_with_scaled_bg(
    rgb: &mut [u8],
    w: usize,
    h: usize,
    bg_small: &[u8],
    bw: usize,
    bh: usize,
    mask: &[u8],
    mw: usize,
    mh: usize,
) {
    let mx_scale = (mw as f32) / (w as f32);
    let my_scale = (mh as f32) / (h as f32);
    let bx_scale = (bw as f32) / (w as f32);
    let by_scale = (bh as f32) / (h as f32);
    let max_mx = (mw - 1) as f32;
    let max_my = (mh - 1) as f32;
    let max_bx = (bw - 1) as f32;
    let max_by = (bh - 1) as f32;

    for y in 0..h {
        let my = ((y as f32 + 0.5) * my_scale - 0.5).clamp(0.0, max_my);
        let byf = ((y as f32 + 0.5) * by_scale - 0.5).clamp(0.0, max_by);
        let by0 = byf.floor() as usize;
        let by1 = (by0 + 1).min(bh - 1);
        let bwy = byf - by0 as f32;
        let bwy0 = 1.0 - bwy;
        let row = y * w;
        for x in 0..w {
            let mx = ((x as f32 + 0.5) * mx_scale - 0.5).clamp(0.0, max_mx);
            let a = sample_mask_bilinear(mask, mw, mh, mx, my);
            if a >= 254 {
                continue;
            }
            let bxf = ((x as f32 + 0.5) * bx_scale - 0.5).clamp(0.0, max_bx);
            let bx0 = bxf.floor() as usize;
            let bx1 = (bx0 + 1).min(bw - 1);
            let bwx = bxf - bx0 as f32;
            let bwx0 = 1.0 - bwx;
            let w00 = bwx0 * bwy0;
            let w10 = bwx * bwy0;
            let w01 = bwx0 * bwy;
            let w11 = bwx * bwy;
            let i00 = (by0 * bw + bx0) * 3;
            let i10 = (by0 * bw + bx1) * 3;
            let i01 = (by1 * bw + bx0) * 3;
            let i11 = (by1 * bw + bx1) * 3;
            let br = (bg_small[i00] as f32 * w00
                + bg_small[i10] as f32 * w10
                + bg_small[i01] as f32 * w01
                + bg_small[i11] as f32 * w11) as u32;
            let bg = (bg_small[i00 + 1] as f32 * w00
                + bg_small[i10 + 1] as f32 * w10
                + bg_small[i01 + 1] as f32 * w01
                + bg_small[i11 + 1] as f32 * w11) as u32;
            let bb = (bg_small[i00 + 2] as f32 * w00
                + bg_small[i10 + 2] as f32 * w10
                + bg_small[i01 + 2] as f32 * w01
                + bg_small[i11 + 2] as f32 * w11) as u32;
            let p = (row + x) * 3;
            let inv = 255 - a;
            rgb[p] = ((rgb[p] as u32 * a + br * inv + 127) / 255) as u8;
            rgb[p + 1] = ((rgb[p + 1] as u32 * a + bg * inv + 127) / 255) as u8;
            rgb[p + 2] = ((rgb[p + 2] as u32 * a + bb * inv + 127) / 255) as u8;
        }
    }
}

fn composite_with_same_size_bg(
    rgb: &mut [u8],
    w: usize,
    h: usize,
    bg: &[u8],
    mask: &[u8],
    mw: usize,
    mh: usize,
) {
    let mx_scale = (mw as f32) / (w as f32);
    let my_scale = (mh as f32) / (h as f32);
    let max_mx = (mw - 1) as f32;
    let max_my = (mh - 1) as f32;

    for y in 0..h {
        let my = ((y as f32 + 0.5) * my_scale - 0.5).clamp(0.0, max_my);
        let row = y * w;
        for x in 0..w {
            let mx = ((x as f32 + 0.5) * mx_scale - 0.5).clamp(0.0, max_mx);
            let a = sample_mask_bilinear(mask, mw, mh, mx, my);
            if a >= 254 {
                continue;
            }
            let p = (row + x) * 3;
            if a == 0 {
                rgb[p] = bg[p];
                rgb[p + 1] = bg[p + 1];
                rgb[p + 2] = bg[p + 2];
            } else {
                let inv = 255 - a;
                rgb[p] = ((rgb[p] as u32 * a + bg[p] as u32 * inv + 127) / 255) as u8;
                rgb[p + 1] = ((rgb[p + 1] as u32 * a + bg[p + 1] as u32 * inv + 127) / 255) as u8;
                rgb[p + 2] = ((rgb[p + 2] as u32 * a + bg[p + 2] as u32 * inv + 127) / 255) as u8;
            }
        }
    }
}

/// Giới hạn tối đa dung lượng tệp ảnh nền tuỳ chọn (16 MiB) chống OOM khi người dùng chọn tệp quá lớn.
pub const MAX_CUSTOM_BG_BYTES: u64 = 16 * 1024 * 1024;
/// Giới hạn chiều rộng/cao tối đa khi giải mã ảnh nền tuỳ chọn (chống decompression bomb).
pub const MAX_CUSTOM_BG_DIM: u32 = 8192;
/// Giới hạn RAM giải mã tối đa cho ảnh nền tuỳ chọn (128 MiB).
pub const MAX_CUSTOM_BG_DECODE_ALLOC: u64 = 128 * 1024 * 1024;

/// Giải mã ảnh nhúng hoặc ảnh nền tuỳ chọn (WebP/PNG/JPG) có giới hạn kích thước/RAM an toàn,
/// cắt giữa (`cover`) khớp chính xác `(target_w, target_h)` RGB24 (không kéo méo).
pub fn decode_cover_rgb24_bytes(
    bytes: &[u8],
    target_w: u32,
    target_h: u32,
) -> Result<Vec<u8>, String> {
    if target_w == 0 || target_h == 0 {
        return Err("kích thước ảnh nền không hợp lệ".into());
    }
    if bytes.len() as u64 > MAX_CUSTOM_BG_BYTES {
        return Err("tệp ảnh nền vượt quá giới hạn 16 MB".into());
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("không nhận diện được định dạng ảnh nền: {e}"))?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_CUSTOM_BG_DIM);
    limits.max_image_height = Some(MAX_CUSTOM_BG_DIM);
    limits.max_alloc = Some(MAX_CUSTOM_BG_DECODE_ALLOC);
    reader.limits(limits);
    let img = reader
        .decode()
        .map_err(|e| format!("không giải mã được ảnh nền: {e}"))?;
    let (sw, sh) = img.dimensions();
    if sw == 0 || sh == 0 {
        return Err("ảnh nền rỗng".into());
    }
    if sw == target_w && sh == target_h {
        return Ok(img.to_rgb8().into_raw());
    }
    let target_ratio = target_w as f64 / target_h as f64;
    let src_ratio = sw as f64 / sh as f64;
    let (crop_x, crop_y, crop_w, crop_h) = if src_ratio > target_ratio {
        let cw = ((sh as f64) * target_ratio).round().max(1.0).min(sw as f64) as u32;
        ((sw - cw) / 2, 0, cw, sh)
    } else {
        let ch = ((sw as f64) / target_ratio).round().max(1.0).min(sh as f64) as u32;
        (0, (sh - ch) / 2, sw, ch)
    };
    let cropped = img.crop_imm(crop_x, crop_y, crop_w, crop_h);
    let resized = cropped.resize_exact(
        target_w,
        target_h,
        image::imageops::FilterType::Lanczos3,
    );
    Ok(resized.to_rgb8().into_raw())
}

/// Nạp ảnh nền chủ đề thật nhúng sẵn (WebP 640×480); fallback phông màu mượt nếu giải mã lỗi.
fn load_preset_backdrop_rgb24(mode: WebcamBackground, w: u32, h: u32) -> Vec<u8> {
    if let Some(bytes) = mode.preset_webp_bytes() {
        if let Ok(rgb) = decode_cover_rgb24_bytes(bytes, w, h) {
            return rgb;
        }
    }
    match mode {
        WebcamBackground::Office | WebcamBackground::Cafe => generate_office_backdrop(w, h),
        WebcamBackground::Studio => generate_studio_backdrop(w, h),
        _ => generate_gradient_backdrop(w, h),
    }
}

/// Nạp ảnh nền người dùng chọn (PNG/JPG/WebP), kiểm tra giới hạn 16 MiB trước khi đọc
/// và cắt giữa (`cover`) khớp đúng `(w, h)` RGB24.
pub fn load_cover_rgb24(path: &Path, target_w: u32, target_h: u32) -> Result<Vec<u8>, String> {
    let meta = std::fs::metadata(path)
        .map_err(|e| format!("không truy cập được ảnh nền {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err("đường dẫn ảnh nền không phải tệp hợp lệ".into());
    }
    if meta.len() > MAX_CUSTOM_BG_BYTES {
        return Err("tệp ảnh nền vượt quá giới hạn 16 MB".into());
    }
    let bytes = std::fs::read(path)
        .map_err(|e| format!("không đọc được ảnh nền {}: {e}", path.display()))?;
    decode_cover_rgb24_bytes(&bytes, target_w, target_h)
}

/// Phông nền Studio tối sang trọng (ánh sáng tán xạ tập trung phía sau chủ thể).
pub fn generate_studio_backdrop(w: u32, h: u32) -> Vec<u8> {
    let mut out = vec![0u8; (w as usize) * (h as usize) * 3];
    let wf = w.max(1) as f32;
    let hf = h.max(1) as f32;
    for y in 0..h as usize {
        let ny = y as f32 / hf;
        for x in 0..w as usize {
            let nx = x as f32 / wf;
            let dx = (nx - 0.5) * 1.25;
            let dy = (ny - 0.42) * 1.1;
            let dist = (dx * dx + dy * dy).sqrt();
            let glow = (1.0 - dist * 1.05).clamp(0.0, 1.0);
            let glow2 = glow * glow;
            let r = (18.0 + glow2 * 44.0 + (1.0 - ny) * 8.0).clamp(0.0, 255.0) as u8;
            let g = (23.0 + glow2 * 56.0 + (1.0 - ny) * 10.0).clamp(0.0, 255.0) as u8;
            let b = (34.0 + glow2 * 78.0 + (1.0 - ny) * 14.0).clamp(0.0, 255.0) as u8;
            let i = (y * w as usize + x) * 3;
            out[i] = r;
            out[i + 1] = g;
            out[i + 2] = b;
        }
    }
    out
}

/// Phông nền Văn phòng sáng tối giản (tường kem ấm + dải ánh sáng cửa sổ bokeh dịu).
pub fn generate_office_backdrop(w: u32, h: u32) -> Vec<u8> {
    let mut out = vec![0u8; (w as usize) * (h as usize) * 3];
    let wf = w.max(1) as f32;
    let hf = h.max(1) as f32;
    for y in 0..h as usize {
        let ny = y as f32 / hf;
        for x in 0..w as usize {
            let nx = x as f32 / wf;
            // Tông tường kem-xám dịu + vệt nắng nghiêng mềm từ cửa sổ bên trái.
            let sun_band = (1.0 - ((nx * 0.85 + ny * 0.35) - 0.32).abs() * 2.6).clamp(0.0, 1.0);
            let sun = sun_band * sun_band;
            // Bàn/tủ gỗ mờ ấm phía dưới (ny > 0.72) tạo chiều sâu văn phòng.
            let desk = ((ny - 0.72) / 0.28).clamp(0.0, 1.0);
            let depth_shade = (1.0 - ((nx - 0.5).abs() * 0.45)).clamp(0.75, 1.0);
            let base_r = (212.0 - ny * 18.0 + sun * 34.0 - desk * 38.0) * depth_shade;
            let base_g = (206.0 - ny * 20.0 + sun * 30.0 - desk * 44.0) * depth_shade;
            let base_b = (196.0 - ny * 24.0 + sun * 22.0 - desk * 52.0) * depth_shade;
            let i = (y * w as usize + x) * 3;
            out[i] = base_r.clamp(0.0, 255.0) as u8;
            out[i + 1] = base_g.clamp(0.0, 255.0) as u8;
            out[i + 2] = base_b.clamp(0.0, 255.0) as u8;
        }
    }
    out
}

/// Phông nền Gradient dịu (xanh lam sâu sang xanh ngọc & tím nhẹ).
pub fn generate_gradient_backdrop(w: u32, h: u32) -> Vec<u8> {
    let mut out = vec![0u8; (w as usize) * (h as usize) * 3];
    let wf = w.max(1) as f32;
    let hf = h.max(1) as f32;
    for y in 0..h as usize {
        let ny = y as f32 / hf;
        for x in 0..w as usize {
            let nx = x as f32 / wf;
            let diag = (nx * 0.65 + ny * 0.35).clamp(0.0, 1.0);
            let orb = {
                let dx = nx - 0.78;
                let dy = ny - 0.24;
                (1.0 - (dx * dx + dy * dy).sqrt() * 1.45).clamp(0.0, 1.0)
            };
            let orb2 = orb * orb;
            let r = (24.0 + diag * 42.0 + orb2 * 52.0).clamp(0.0, 255.0) as u8;
            let g = (52.0 + (1.0 - diag) * 58.0 + orb2 * 44.0).clamp(0.0, 255.0) as u8;
            let b = (98.0 + diag * 68.0 + orb2 * 56.0).clamp(0.0, 255.0) as u8;
            let i = (y * w as usize + x) * 3;
            out[i] = r;
            out[i + 1] = g;
            out[i + 2] = b;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockCenterSegmenter;
    impl PortraitSegmenter for MockCenterSegmenter {
        fn name(&self) -> &'static str {
            "mock-center"
        }

        fn segment_rgb24(
            &mut self,
            _rgb: &[u8],
            _w: u32,
            _h: u32,
            out_mask: &mut Vec<u8>,
        ) -> Option<(u32, u32)> {
            let mw = 32usize;
            let mh = 24usize;
            out_mask.resize(mw * mh, 0);
            for y in 0..mh {
                for x in 0..mw {
                    let inside = (10..22).contains(&x) && (6..18).contains(&y);
                    out_mask[y * mw + x] = if inside { 255 } else { 0 };
                }
            }
            Some((mw as u32, mh as u32))
        }
    }

    #[test]
    fn webcam_background_keys_roundtrip_and_reject_unknown() {
        assert_eq!(WebcamBackground::ALL.len(), 8);
        for bg in WebcamBackground::ALL {
            assert_eq!(WebcamBackground::from_key(bg.as_key()), *bg);
        }
        assert_eq!(WebcamBackground::from_key(" BLUR_STRONG "), WebcamBackground::BlurStrong);
        assert_eq!(WebcamBackground::from_key("blur"), WebcamBackground::BlurSoft);
        assert_eq!(WebcamBackground::from_key("coffee"), WebcamBackground::Cafe);
        assert_eq!(WebcamBackground::from_key("abstract"), WebcamBackground::Gradient);
        assert_eq!(WebcamBackground::from_key("evil;rm -rf"), WebcamBackground::None);
        assert!(!WebcamBackground::None.needs_segmentation());
        assert!(WebcamBackground::BlurSoft.needs_segmentation());
        assert!(WebcamBackground::Studio.needs_segmentation());
        // Mọi chủ đề nhúng phải giải mã WebP thành công sang đúng kích thước 640×480 RGB24.
        for preset in [
            WebcamBackground::Office,
            WebcamBackground::Studio,
            WebcamBackground::Cafe,
            WebcamBackground::Gradient,
        ] {
            let bytes = preset.preset_webp_bytes().expect("preset webp bytes");
            let rgb = decode_cover_rgb24_bytes(bytes, 640, 480).expect("decode preset webp");
            assert_eq!(rgb.len(), 640 * 480 * 3);
        }
    }

    #[test]
    fn processor_replaces_outer_background_and_preserves_center_foreground() {
        let w = 64u32;
        let h = 48u32;
        let mut frame = vec![0u8; (w * h * 3) as usize];
        // Toàn khung màu đỏ rực (240, 20, 20).
        for px in frame.chunks_exact_mut(3) {
            px[0] = 240;
            px[1] = 20;
            px[2] = 20;
        }
        let mut proc = BackgroundProcessor::with_segmenter(
            Box::new(MockCenterSegmenter),
            WebcamBackground::Studio,
            None,
            w,
            h,
        );
        proc.process_rgb24_in_place(&mut frame, w, h);

        // Góc trên trái (nền) phải đổi sang màu Studio tối (không còn đỏ 240).
        assert!(frame[0] < 80, "góc nền phải thay sang Studio, got R={}", frame[0]);
        // Tâm khung (chủ thể) phải giữ nguyên màu đỏ rực.
        let center = ((h / 2) * w + (w / 2)) as usize * 3;
        assert!(
            frame[center] >= 220 && frame[center + 1] <= 35,
            "tâm chủ thể phải giữ nguyên, got RGB=({},{},{})",
            frame[center],
            frame[center + 1],
            frame[center + 2]
        );
    }

    #[test]
    fn blur_soft_and_blur_strong_smooth_high_frequency_background() {
        let w = 64u32;
        let h = 48u32;
        let mut frame = vec![0u8; (w * h * 3) as usize];
        // Bàn cờ đen/trắng gắt.
        for y in 0..h as usize {
            for x in 0..w as usize {
                let v = if (x + y) % 2 == 0 { 255 } else { 0 };
                let i = (y * w as usize + x) * 3;
                frame[i] = v;
                frame[i + 1] = v;
                frame[i + 2] = v;
            }
        }
        let mut proc = BackgroundProcessor::with_segmenter(
            Box::new(MockCenterSegmenter),
            WebcamBackground::BlurStrong,
            None,
            w,
            h,
        );
        proc.process_rgb24_in_place(&mut frame, w, h);
        // Góc trên trái sau khi mờ mạnh phải hội tụ về trung bình xám (~127), không còn 0 hoặc 255.
        assert!(
            (85..=170).contains(&frame[0]),
            "vùng bàn cờ bị mờ phải hội tụ về trung bình, got {}",
            frame[0]
        );
    }

    #[test]
    fn missing_custom_image_falls_back_gracefully_to_blur_soft() {
        let proc = BackgroundProcessor::with_segmenter(
            Box::new(MockCenterSegmenter),
            WebcamBackground::Custom,
            Some(Path::new("/nonexistent/zalux-missing-bg.png")),
            64,
            48,
        );
        assert_eq!(proc.effective_mode(), WebcamBackground::BlurSoft);
    }

    #[test]
    fn decode_cover_rgb24_rejects_oversized_payload() {
        let huge = vec![0u8; (MAX_CUSTOM_BG_BYTES as usize) + 1];
        assert!(decode_cover_rgb24_bytes(&huge, 640, 480).is_err());
    }

    #[test]
    fn real_tract_selfie_model_smoke_if_available() {
        let Ok(path) = std::env::var("ZALUX_TEST_SELFIE_ONNX") else {
            return;
        };
        let mut seg = TractSelfieSegmenter::load(Path::new(&path)).expect("load selfie onnx");
        let rgb = generate_studio_backdrop(640, 480);
        let mut mask = Vec::new();
        let t0 = std::time::Instant::now();
        let dims = seg.segment_rgb24(&rgb, 640, 480, &mut mask);
        let dt = t0.elapsed();
        assert_eq!(dims, Some((SELFIE_MODEL_W as u32, SELFIE_MODEL_H as u32)));
        assert_eq!(mask.len(), SELFIE_MODEL_W * SELFIE_MODEL_H);
        eprintln!("[smoke] TractSelfieSegmenter 640x480 -> 256x144 took {:?}", dt);
    }
}
