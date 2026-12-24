//! Media helper thuần (pure, test được): xác định loại tin theo kind + đuôi
//! URL, chọn URL preview/đầy đủ cho bubble + lightbox, tỉ lệ khung xoay được,
//! zoom/pan clamp và bản đồ góc xoay cho từng ảnh.
//!
//!
//! Tách riêng khỏi component để mọi nhánh quyết định đều chạy được trong
//! `cargo test` độc lập với tầng giao diện.

use serde_json::Value;

// ---------------------------------------------------------------------------
// Loại media
// ---------------------------------------------------------------------------

/// Phân loại hiển thị của một attachment/URL — tổng hợp kind từ parser và
/// đuôi URL (kind đuôi tin cậy hơn khi hint rỗng/không khớp).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MediaKind {
    Image,
    Gif,
    Video,
}

const VIDEO_EXTS: &[&str] = &["mp4", "webm", "mov", "m4v", "ogv", "ogg"];
const GIF_EXTS: &[&str] = &["gif"];

/// Đuôi file của URL (bỏ query/fragment), lowercase.
pub fn ext_of(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let name = path.rsplit('/').next().unwrap_or(path);
    match name.rsplit_once('.') {
        Some((base, e)) if !base.is_empty() && e.len() <= 8 => e.to_ascii_lowercase(),
        _ => String::new(),
    }
}

pub fn is_video_url(url: &str) -> bool {
    let e = ext_of(url);
    VIDEO_EXTS.iter().any(|x| *x == e)
}

pub fn is_gif_url(url: &str) -> bool {
    let e = ext_of(url);
    GIF_EXTS.iter().any(|x| *x == e)
}

impl MediaKind {
    pub fn from(kind_hint: &str, url: &str) -> Self {
        match kind_hint {
            "video" => return Self::Video,
            "gif" => return Self::Gif,
            "image" | "photo" => return Self::Image,
            _ => {}
        }
        // Hint thiếu → đoán từ URL (grid ảnh/video của info panel chỉ có type).
        if is_video_url(url) {
            return Self::Video;
        }
        if is_gif_url(url) {
            return Self::Gif;
        }
        Self::Image
    }

    /// Nhãn tiếng Việt cho badge/fallback.
    pub fn label(self) -> &'static str {
        match self {
            MediaKind::Image => "Ảnh",
            MediaKind::Gif => "GIF",
            MediaKind::Video => "Video",
        }
    }
}

/// GIF Zalo gửi kèm video: `chat.gif` có href mp4/webm (GIF chuyển dạng
/// video) — hiển thị `<video autoplay loop muted>` như `Image.svelte`.
pub fn gif_as_video(kind_hint: &str, href: &str) -> bool {
    kind_hint == "gif" && is_video_url(href)
}

// ---------------------------------------------------------------------------
// Kích thước + tỉ lệ khung
// ---------------------------------------------------------------------------

/// Đọc (w, h) khai báo trong content JSON gốc: `params.thumb_width|thumb_height`
/// rồi `params.width|height`, chấp nhận `params` là object hoặc chuỗi JSON —
/// như `parseParams` của `Image.svelte`/`Video.svelte`.
pub fn media_dims(raw: &str) -> Option<(u32, u32)> {
    let v: Value = serde_json::from_str(raw.trim()).ok()?;
    let params = match v.get("params") {
        Some(Value::String(s)) => serde_json::from_str::<Value>(s).ok()?,
        Some(p @ Value::Object(_)) => p.clone(),
        _ => v.clone(),
    };
    let num = |key: &str| -> Option<f64> {
        params.get(key).and_then(|x| match x {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().parse::<f64>().ok(),
            _ => None,
        })
    };
    let (w, h) = match (
        num("thumb_width").or(num("width")),
        num("thumb_height").or(num("height")),
    ) {
        (Some(w), Some(h)) => (w, h),
        _ => return None,
    };
    if w > 0.0 && h > 0.0 && w.is_finite() && h.is_finite() {
        Some((w as u32, h as u32))
    } else {
        None
    }
}

/// Giá trị `aspect-ratio` CSS cho khung ảnh: dims khai báo, xoay 90/270 thì
/// lật (hoán đổi w/h) — như `boxRatio` của `Image.svelte`. Không có dims →
/// `"4 / 3"` (mặc định Zalo khi thiếu metadata).
#[cfg_attr(not(test), allow(dead_code))]
pub fn ratio_css(dims: Option<(u32, u32)>, rot: u32) -> String {
    match dims {
        Some((w, h)) if w > 0 && h > 0 => {
            if rot_flipped(rot) {
                format!("{h} / {w}")
            } else {
                format!("{w} / {h}")
            }
        }
        _ => "4 / 3".to_string(),
    }
}

// ---------------------------------------------------------------------------
// Xoay (media-rot.ts): góc chuẩn hoá 0..359, +90 mỗi lần, nhớ theo URL
// ---------------------------------------------------------------------------

pub const ROT_STEP: u32 = 90;

/// Chuẩn hoá về 0..359 (số âm + vượt vòng).
pub fn norm_deg(deg: i64) -> u32 {
    (((deg % 360) + 360) % 360) as u32
}

/// Xoay thêm `step` lần (dương = theo chiều kim, như nút ⟳ của lightbox).
pub fn add_deg(cur: u32, steps: i64) -> u32 {
    norm_deg(cur as i64 + steps * ROT_STEP as i64)
}

/// Đã xoay 90/270 → khung lật ngang-dọc.
pub fn rot_flipped(deg: u32) -> bool {
    norm_deg(deg as i64) % 180 != 0
}

/// Góc đã lưu cho URL (0 = chưa xoay). Pure: nhận map, dễ test.
pub fn rot_get(map: &std::collections::HashMap<String, u32>, key: &str) -> u32 {
    if key.is_empty() {
        return 0;
    }
    map.get(key).copied().unwrap_or(0)
}

/// Lưu góc cho URL; về 0 xoá key (giữ map gọn như `setMediaRot`).
pub fn rot_set(map: &mut std::collections::HashMap<String, u32>, key: &str, deg: u32) {
    if key.is_empty() {
        return;
    }
    let n = norm_deg(deg as i64);
    if n == 0 {
        map.remove(key);
    } else {
        map.insert(key.to_string(), n);
    }
}

// ---------------------------------------------------------------------------
// Zoom / pan clamp (Lightbox.svelte zoomBy + onPanMove)
// ---------------------------------------------------------------------------

pub const ZOOM_MIN: f64 = 0.5;
pub const ZOOM_MAX: f64 = 6.0;
/// Biên dịch chuyển tối đa khi kéo pan (±800px).
pub const PAN_LIMIT: f64 = 800.0;

/// Nhân zoom một bước rồi kẹp [0.5..6], làm tròn 2 số thập phân để chữ số
/// không trôi (`+(zoom * f).toFixed(2)`).
#[cfg_attr(not(test), allow(dead_code))]
pub fn zoom_step(cur: f64, factor: f64) -> f64 {
    let next = (cur * factor * 100.0).round() / 100.0;
    next.clamp(ZOOM_MIN, ZOOM_MAX)
}

/// Kẹp một trục pan vào ±[`PAN_LIMIT`].
pub fn clamp_pan(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    v.clamp(-PAN_LIMIT, PAN_LIMIT)
}

/// Nhả pan khi zoom về đúng 1 (`if zoom === 1 { tx = 0; ty = 0 }`).
pub fn pan_reset_at_neutral(zoom: f64) -> bool {
    zoom <= 1.0 + f64::EPSILON
}

// ---------------------------------------------------------------------------
// Chọn URL preview / đầy đủ cho bubble + lightbox
// ---------------------------------------------------------------------------

/// Quyết định src hiển thị cho attachment — bảng quyết định một chỗ thay vì
/// rải if ở từng component:
/// - **video**: preview = poster (thumb), đầy đủ = href (file mp4 thật).
/// - **gif dạng video** (href mp4/webm): cả hai là href — chỉ `<video>` giữ
///   được animation, không re-decode khung đầu như thumbnail server.
/// - **gif .gif**: ưu tiên chính file gif (thumbnail `.p` trên CDN không phải
///   giải mã được); đầy đủ = href nếu href cũng là gif.
/// - **ảnh**: preview = thumb (else url); đầy đủ = href → url → thumb.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct MediaSrc {
    /// Src hiển thị trong bubble: ảnh thumb / video poster / gif animated.
    pub preview: String,
    /// Src mở trong lightbox hoặc `<video src>`: bản gốc chất lượng cao.
    pub full: String,
    /// True → cả preview lẫn lightbox render bằng `<video>`.
    pub video: bool,
    /// Poster cho `<video>` (rỗng = không đặt, để video tự hiện khung đầu).
    pub poster: String,
}

fn first_non_empty(items: &[&str]) -> String {
    items
        .iter()
        .find(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

pub fn media_src(kind_hint: &str, thumb: &str, url: &str, href: &str) -> MediaSrc {
    let kind = MediaKind::from(kind_hint, if url.is_empty() { href } else { url });

    if kind == MediaKind::Video || gif_as_video(kind_hint, href) {
        // File video thật: href (Zalo đặt href|hdUrl|rawUrl). Không có file
        // video nào phát được (WebM cũ, đuôi lạ) → chỉ còn poster tĩnh; caller
        // dựng thẻ fallback "Xem ngoài" thay vì khung đen chết.
        let full = first_non_empty(&[href, url]);
        let playable = !full.is_empty() && is_video_url(&full);
        return MediaSrc {
            preview: if playable {
                full.clone()
            } else {
                first_non_empty(&[thumb, url])
            },
            full,
            video: playable,
            poster: first_non_empty(&[thumb, url]),
        };
    }

    if kind == MediaKind::Gif {
        // .gif → hiển thị thẳng file gốc để giữ trọn chuyển động;
        // .p thumb chỉ dùng khi không còn gì khác.
        let animated = first_non_empty(&[
            if is_gif_url(url) { url } else { "" },
            if is_gif_url(href) { href } else { "" },
        ]);
        let preview = if animated.is_empty() {
            first_non_empty(&[url, thumb, href])
        } else {
            animated.clone()
        };
        let full = if is_gif_url(href) {
            href.to_string()
        } else {
            preview.clone()
        };
        return MediaSrc {
            preview,
            full,
            video: false,
            poster: String::new(),
        };
    }

    // Ảnh thường: preview thumb để nhẹ, lightbox mở bản gốc.
    let preview = first_non_empty(&[thumb, url, href]);
    let full = first_non_empty(&[href, url, thumb]);
    MediaSrc {
        preview,
        full,
        video: false,
        poster: String::new(),
    }
}

// ---------------------------------------------------------------------------
// Tên file khi lưu / "Xem ngoài"
// ---------------------------------------------------------------------------

pub fn split_file_name(name: &str) -> (&str, &str) {
    match name.char_indices().rev().nth(19) {
        Some((i, _)) if i > 0 => name.split_at(i),
        _ => (name, ""),
    }
}

/// Gợi ý tên file cho `save_media` (backend vẫn sanitize lại): ưu tiên title
/// có đuôi, rồi tên trong URL, rồi `media.<ext>` theo loại.
pub fn file_name_hint(kind_hint: &str, title: &str, url: &str) -> String {
    let t = title.trim();
    if let Some(ext) = zalo_app::media::data_image_ext(url) {
        if !t.is_empty() && !ext_of(t).is_empty() {
            return t.to_string();
        }
        return format!("anh.{ext}");
    }
    if kind_hint.contains("file") && !crate::api::is_file_placeholder(t) {
        let url_ext = ext_of(url);
        return if url_ext.is_empty() || std::path::Path::new(t).extension().is_some() {
            t.to_string()
        } else {
            format!("{t}.{url_ext}")
        };
    }
    let title_ext = ext_of(t);
    let url_ext = ext_of(url);
    // Title nhìn như tên file (có đuôi) và đuôi khớp đuôi URL (hoặc URL không
    // khai đuôi) → dùng nguyên title; "Báo cáo v2.0" không bị coi là đuôi ".0".
    if !t.is_empty() && !title_ext.is_empty() && (url_ext.is_empty() || title_ext == url_ext) {
        return t.to_string();
    }
    let path = url.split(['?', '#']).next().unwrap_or(url);
    if let Some(name) = path.rsplit('/').next() {
        if !name.is_empty() && !ext_of(name).is_empty() {
            return name.to_string();
        }
    }
    match MediaKind::from(kind_hint, url) {
        MediaKind::Video => "video.mp4".into(),
        MediaKind::Gif => "anh-dong.gif".into(),
        // kind_hint "file"/"share.file" không map vào MediaKind (chỉ có
        // image/gif/video) — file đính kèm không đoán được đuôi.
        _ if kind_hint.contains("file") => "te-p-dinh-kem".into(),
        _ => "anh.png".into(),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn kind_mapping_theo_hint_va_ext() {
        assert_eq!(MediaKind::from("video", ""), MediaKind::Video);
        assert_eq!(MediaKind::from("gif", ""), MediaKind::Gif);
        assert_eq!(MediaKind::from("image", "x.mp4"), MediaKind::Image);
        // Hint thiếu → đoán theo đuôi (grid info panel chỉ có type).
        assert_eq!(MediaKind::from("", "a/b.MP4?dl=1"), MediaKind::Video);
        assert_eq!(MediaKind::from("", "a/b.webm#t=3"), MediaKind::Video);
        assert_eq!(MediaKind::from("", "a/b.gif"), MediaKind::Gif);
        assert_eq!(MediaKind::from("", "a/b.png"), MediaKind::Image);
        assert_eq!(MediaKind::from("chat.photo", "x"), MediaKind::Image);
    }

    #[test]
    fn ext_of_bo_query_va_fragment() {
        assert_eq!(ext_of("https://z/ab.jxl?v=1"), "jxl");
        assert_eq!(ext_of("https://z/ab.MP4#t=2"), "mp4");
        assert_eq!(ext_of("https://z/khong-duoi"), "");
        assert_eq!(ext_of("https://z/thumb.p?v=1"), "p");
    }

    #[test]
    fn gif_as_video_chi_khi_href_la_mp4_webm() {
        assert!(gif_as_video("gif", "https://x/g.mp4"));
        assert!(gif_as_video("gif", "https://x/g.webm"));
        assert!(!gif_as_video("gif", "https://x/g.gif"));
        assert!(!gif_as_video("photo", "https://x/g.mp4"));
    }

    #[test]
    fn media_dims_doc_params_string_va_object() {
        let raw = r#"{"thumb":"https://t","params":"{\"thumb_width\":1280,\"thumb_height\":720}"}"#;
        assert_eq!(media_dims(raw), Some((1280, 720)));

        let raw = r#"{"width":800,"height":600}"#;
        assert_eq!(media_dims(raw), Some((800, 600)));

        // Ưu tiên thumb_width trước width (đúng Image.svelte).
        let raw = r#"{"params":{"thumb_width":320,"thumb_height":240,"width":1920,"height":1080}}"#;
        assert_eq!(media_dims(raw), Some((320, 240)));

        assert_eq!(media_dims("{}"), None);
        assert_eq!(media_dims(r#"{"params":"not json"}"#), None);
        assert_eq!(media_dims(r#"{"width":0,"height":100}"#), None);
        assert_eq!(media_dims("không phải json"), None);
    }

    #[test]
    fn ratio_css_lat_khi_xoay_90_270() {
        let dims = Some((1280, 720));
        assert_eq!(ratio_css(dims, 0), "1280 / 720");
        assert_eq!(ratio_css(dims, 90), "720 / 1280");
        assert_eq!(ratio_css(dims, 180), "1280 / 720");
        assert_eq!(ratio_css(dims, 270), "720 / 1280");
        assert_eq!(ratio_css(None, 0), "4 / 3");
        assert_eq!(ratio_css(None, 90), "4 / 3");
    }

    #[test]
    fn norm_deg_va_add_deg_boc_vong() {
        assert_eq!(norm_deg(-90), 270);
        assert_eq!(norm_deg(450), 90);
        assert_eq!(add_deg(270, 1), 0);
        assert_eq!(add_deg(350, 2), 170);
        assert_eq!(add_deg(90, -1), 0);
        assert!(rot_flipped(90));
        assert!(rot_flipped(270));
        assert!(!rot_flipped(0));
        assert!(!rot_flipped(180));
    }

    #[test]
    fn rot_map_set_get_va_xoa_ve_0() {
        let mut m: HashMap<String, u32> = HashMap::new();
        rot_set(&mut m, "https://x/a.png", 90);
        assert_eq!(rot_get(&m, "https://x/a.png"), 90);
        rot_set(&mut m, "https://x/a.png", 450); // → 90, không chồng số liệu
        assert_eq!(rot_get(&m, "https://x/a.png"), 90);
        rot_set(&mut m, "https://x/a.png", 0); // về 0 → xoá key
        assert!(m.is_empty());
        rot_set(&mut m, "", 90); // key rỗng bỏ qua
        assert!(m.is_empty());
        assert_eq!(rot_get(&m, ""), 0);
    }

    #[test]
    fn zoom_step_kep_va_lam_tron() {
        assert_eq!(zoom_step(1.0, 1.25), 1.25);
        assert_eq!(zoom_step(5.5, 1.25), 6.0); // trần 6
        assert_eq!(zoom_step(0.55, 0.8), ZOOM_MIN); // sàn 0.5
        assert_eq!(zoom_step(1.0, 0.8), 0.8);
        assert_eq!(zoom_step(1.1111, 1.0), 1.11);
    }

    #[test]
    fn pan_clamp_va_neutral() {
        assert_eq!(clamp_pan(1_234.0), PAN_LIMIT);
        assert_eq!(clamp_pan(-1_234.0), -PAN_LIMIT);
        assert_eq!(clamp_pan(f64::INFINITY), 0.0);
        assert!(pan_reset_at_neutral(1.0));
        assert!(pan_reset_at_neutral(0.5));
        assert!(!pan_reset_at_neutral(1.25));
    }

    #[test]
    fn media_src_anh_thumb_va_href_day_du() {
        let s = media_src(
            "image",
            "https://z/thumb.jxl",
            "https://z/thumb.jxl",
            "https://z/full.jxl",
        );
        assert_eq!(s.preview, "https://z/thumb.jxl");
        assert_eq!(s.full, "https://z/full.jxl");
        assert!(!s.video);
        assert!(s.poster.is_empty());

        // Không href → full rơi về url/thumb, không rỗng.
        let s = media_src("image", "https://z/thumb.jxl", "https://z/thumb.jxl", "");
        assert_eq!(s.full, "https://z/thumb.jxl");

        // Không thumb → preview dùng url rồi href.
        let s = media_src("image", "", "https://z/a.png", "");
        assert_eq!(s.preview, "https://z/a.png");
    }

    #[test]
    fn media_src_gif_uu_tien_file_gif_hon_thumb_p() {
        // Thumbnail `.p` không chứa ảnh động GIF chuẩn → lấy chính tệp `.gif`.
        let s = media_src("gif", "https://z/t.p", "https://z/a.gif", "https://z/a.gif");
        assert_eq!(s.preview, "https://z/a.gif");
        assert_eq!(s.full, "https://z/a.gif");
        assert!(!s.video);

        // Không có .gif nào → rơi về thumb thường.
        let s = media_src("gif", "https://z/t.p", "https://z/t.p", "");
        assert_eq!(s.preview, "https://z/t.p");
    }

    #[test]
    fn media_src_gif_dang_video_va_video_that() {
        // GIF dạng mp4: cả preview lẫn full là file video (animation giữ được).
        let s = media_src("gif", "https://z/poster.jxl", "https://z/poster.jxl", "https://z/g.mp4");
        assert!(s.video);
        assert_eq!(s.preview, "https://z/g.mp4");
        assert_eq!(s.full, "https://z/g.mp4");
        assert_eq!(s.poster, "https://z/poster.jxl");

        // Video thật: preview = poster, full = href.
        let s = media_src("video", "https://z/poster.jxl", "https://z/poster.jxl", "https://z/v.mp4");
        assert!(s.video);
        assert_eq!(s.full, "https://z/v.mp4");
        assert_eq!(s.poster, "https://z/poster.jxl");

        // Video không có href → không playable: giữ poster làm link mở ngoài,
        // caller dựng thẻ fallback thay vì video đen.
        let s = media_src("video", "https://z/poster.jxl", "https://z/poster.jxl", "");
        assert!(!s.video);
        assert_eq!(s.full, "https://z/poster.jxl");
    }

    #[test]
    fn split_file_name_keeps_20_chars_of_tail() {
        assert_eq!(split_file_name("a.pdf"), ("a.pdf", ""));
        let (head, tail) = split_file_name("Báo cáo tài chính quý 4 năm 2026.pdf");
        assert_eq!(tail.chars().count(), 20);
        assert_eq!(format!("{head}{tail}"), "Báo cáo tài chính quý 4 năm 2026.pdf");
    }

    #[test]
    fn file_name_hint_uu_tien_title_co_duoi_va_ten_url() {
        assert_eq!(
            file_name_hint("file", "bao cao.pdf", "https://sf/bao%20cao.pdf"),
            "bao cao.pdf"
        );
        assert_eq!(file_name_hint("image", "ẢNH KHÔNG ĐUÔI", "https://z/xyz.png?v=1"), "xyz.png");
        assert_eq!(file_name_hint("video", "", ""), "video.mp4");
        assert_eq!(file_name_hint("gif", "", ""), "anh-dong.gif");
        assert_eq!(file_name_hint("", "", ""), "anh.png");
        assert_eq!(file_name_hint("file", "khong duoi", ""), "khong duoi");
        let cdn = "https://file-stal-21.dlfl.vn/gr/abc/def";
        for name in ["[IAPUCH] a.v1.pdf", "File_Tai_lieu.vn.ct.vn.1.pdf", "Bai #1.pdf"] {
            assert_eq!(file_name_hint("file", name, cdn), name);
        }
        assert_eq!(file_name_hint("file", "[Tệp]", cdn), "te-p-dinh-kem");
        assert_eq!(
            file_name_hint("image", "", "data:image/png;base64,iVBORw0KGgoAAA/b/c.d=="),
            "anh.png"
        );
    }
}
