//! Backend chụp màn hình đa nền tảng 100% Pure Rust / native OS (Slice S6).
//!
//! - Linux Wayland: XDG Desktop Portal `org.freedesktop.portal.Screenshot`
//!   qua `zbus`, fallback CLI native (`grim` / `spectacle` / `gnome-screenshot`)
//!   rồi X11 `x11rb` khi có `DISPLAY`.
//! - Linux X11: pure-Rust `x11rb` `GetImage` trên root window, fallback CLI.
//! - Windows: GDI `BitBlt` + `GetDIBits` qua `windows-sys`.
//! - macOS: `/usr/sbin/screencapture`.
//!
//! Mọi hàm công khai bất đồng bộ trong file này chỉ được gọi trên nền
//! (`crate::app::spawn_bg`), tuyệt đối không chặn luồng UI GPUI.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Ảnh màn hình đã chụp: RGBA thuần + kích thước vật lý + hệ số scale gợi ý.
#[derive(Clone, Debug)]
pub struct CapturedScreen {
    pub rgba: image::RgbaImage,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f32,
    pub origin_x: i32,
    pub origin_y: i32,
}

/// Hình chữ nhật một màn hình (toạ độ logical từ GPUI `cx.displays()`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DisplayRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// Thông tin màn hình gợi ý truyền từ UI xuống backend chụp nền.
#[derive(Clone, Debug, Default)]
pub struct CaptureTarget {
    /// Tất cả màn hình hiện có (cùng hệ toạ độ với `preferred`).
    pub displays: Vec<DisplayRect>,
    /// Chỉ số màn hình chứa cửa sổ Zalux (fallback khi OS không đọc được con trỏ toàn cục).
    pub preferred_idx: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureError {
    Cancelled,
    PermissionDenied(String),
    BackendUnavailable(String),
    Failed(String),
}

impl CaptureError {
    /// Thông điệp thân thiện theo ngôn ngữ UI, kèm hướng dẫn cấp quyền khi bị từ chối.
    pub fn user_message(&self, lang: crate::i18n::Lang) -> String {
        use crate::i18n::Lang;
        match self {
            CaptureError::Cancelled => match lang {
                Lang::Vi => "Đã huỷ chụp màn hình.".to_string(),
                Lang::En => "Screenshot cancelled.".to_string(),
            },
            CaptureError::PermissionDenied(detail) => {
                #[cfg(target_os = "macos")]
                let (guide_vi, guide_en) = (
                    "Hãy cấp quyền tại System Settings → Privacy & Security → Screen Recording cho Zalux, rồi thử lại.",
                    "Grant permission in System Settings → Privacy & Security → Screen Recording for Zalux, then try again.",
                );
                #[cfg(target_os = "linux")]
                let (guide_vi, guide_en) = (
                    "Hãy cấp quyền chụp màn hình cho Zalux trong cài đặt cổng chụp màn hình (desktop portal) của hệ điều hành, rồi thử lại.",
                    "Grant screenshot permission for Zalux in your OS desktop portal settings, then try again.",
                );
                #[cfg(not(any(target_os = "macos", target_os = "linux")))]
                let (guide_vi, guide_en) = (
                    "Hãy cấp quyền ghi hình màn hình cho Zalux trong cài đặt hệ điều hành, rồi thử lại.",
                    "Grant screen recording permission for Zalux in your OS settings, then try again.",
                );
                match lang {
                    Lang::Vi => {
                        if detail.trim().is_empty() {
                            format!("Không có quyền chụp màn hình. {guide_vi}")
                        } else {
                            format!("Không có quyền chụp màn hình ({detail}). {guide_vi}")
                        }
                    }
                    Lang::En => {
                        if detail.trim().is_empty() {
                            format!("Screenshot permission denied. {guide_en}")
                        } else {
                            format!("Screenshot permission denied ({detail}). {guide_en}")
                        }
                    }
                }
            }
            CaptureError::BackendUnavailable(detail) => match lang {
                Lang::Vi => {
                    if detail.trim().is_empty() {
                        "Hệ điều hành chưa cung cấp backend chụp màn hình khả dụng.".to_string()
                    } else {
                        format!("Backend chụp màn hình không khả dụng: {detail}")
                    }
                }
                Lang::En => {
                    if detail.trim().is_empty() {
                        "No usable screenshot backend is available on this system.".to_string()
                    } else {
                        format!("Screenshot backend unavailable: {detail}")
                    }
                }
            },
            CaptureError::Failed(detail) => match lang {
                Lang::Vi => {
                    if detail.trim().is_empty() {
                        "Chụp màn hình thất bại.".to_string()
                    } else {
                        format!("Chụp màn hình thất bại: {detail}")
                    }
                }
                Lang::En => {
                    if detail.trim().is_empty() {
                        "Screenshot failed.".to_string()
                    } else {
                        format!("Screenshot failed: {detail}")
                    }
                }
            },
        }
    }
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_temp_seq() -> u64 {
    TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
}

fn unique_temp_png(prefix: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "zalux-{prefix}-{}-{}.png",
        std::process::id(),
        next_temp_seq()
    ))
}

/// RAII guard tự xoá tệp tạm do chính Zalux tạo (CLI fallback / macOS).
struct TempPngGuard {
    path: PathBuf,
}

impl TempPngGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for TempPngGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn normalize_scale(scale_hint: f32) -> f32 {
    if scale_hint.is_finite() && scale_hint > 0.0 {
        scale_hint
    } else {
        1.0
    }
}

/// Tìm màn hình chứa điểm `(px, py)`; nếu nằm ngoài mọi màn hình (kể cả
/// sát mép ngoài) chọn màn hình có khoảng cách Euclid gần nhất tới hình chữ nhật.
pub fn select_display_for_point(displays: &[DisplayRect], px: f32, py: f32) -> Option<usize> {
    if displays.is_empty() {
        return None;
    }
    if let Some(idx) = displays.iter().position(|d| {
        d.w > 0.0 && d.h > 0.0 && px >= d.x && px < d.x + d.w && py >= d.y && py < d.y + d.h
    }) {
        return Some(idx);
    }
    let mut best: Option<(usize, f32)> = None;
    for (idx, d) in displays.iter().enumerate() {
        let dx = if px < d.x {
            d.x - px
        } else if px > d.x + d.w {
            px - (d.x + d.w)
        } else {
            0.0
        };
        let dy = if py < d.y {
            d.y - py
        } else if py > d.y + d.h {
            py - (d.y + d.h)
        } else {
            0.0
        };
        let dist2 = dx * dx + dy * dy;
        if best.is_none_or(|(_, b)| dist2 < b) {
            best = Some((idx, dist2));
        }
    }
    best.map(|(idx, _)| idx)
}

/// Cắt ảnh chụp gộp nhiều màn hình (panorama) về đúng màn hình `target_idx`.
/// Nếu ảnh thực chất chỉ là ảnh một màn hình (portal/compositor đã cắt sẵn) thì
/// giữ nguyên, tránh cắt nhầm.
pub fn crop_captured_to_display(
    img: image::RgbaImage,
    displays: &[DisplayRect],
    target_idx: usize,
) -> image::RgbaImage {
    if displays.len() <= 1 || target_idx >= displays.len() {
        return img;
    }
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for d in displays {
        min_x = min_x.min(d.x);
        min_y = min_y.min(d.y);
        max_x = max_x.max(d.x + d.w);
        max_y = max_y.max(d.y + d.h);
    }
    let union_w = max_x - min_x;
    let union_h = max_y - min_y;
    if !(union_w > 0.0 && union_h > 0.0) {
        return img;
    }
    let target = displays[target_idx];
    if !(target.w > 0.0 && target.h > 0.0) {
        return img;
    }
    let img_w = img.width() as f32;
    let img_h = img.height() as f32;
    if !(img_w > 0.0 && img_h > 0.0) {
        return img;
    }
    let ratio_err = |w: f32, h: f32, bw: f32, bh: f32| -> f32 {
        if !(w > 0.0 && h > 0.0 && bw > 0.0 && bh > 0.0) {
            return f32::INFINITY;
        }
        ((w / bw) / (h / bh) - 1.0).abs()
    };
    let err_union = ratio_err(img_w, img_h, union_w, union_h);
    let err_target = ratio_err(img_w, img_h, target.w, target.h);
    let looks_like_union = err_union <= 0.18;
    let clearly_multi_monitor = err_target > err_union + 0.05
        || (img_w >= target.w * 1.9 && img_h >= target.h * 1.9);
    if !(looks_like_union && clearly_multi_monitor) {
        return img;
    }

    let cx = ((target.x - min_x) / union_w * img_w)
        .round()
        .clamp(0.0, (img_w - 1.0).max(0.0)) as u32;
    let cy = ((target.y - min_y) / union_h * img_h)
        .round()
        .clamp(0.0, (img_h - 1.0).max(0.0)) as u32;
    let cw = (target.w / union_w * img_w)
        .round()
        .clamp(1.0, (img_w - cx as f32).max(1.0)) as u32;
    let ch = (target.h / union_h * img_h)
        .round()
        .clamp(1.0, (img_h - cy as f32).max(1.0)) as u32;
    image::imageops::crop_imm(&img, cx, cy, cw, ch).to_image()
}

fn captured_from_rgba(
    rgba: image::RgbaImage,
    scale_hint: f32,
    origin_x: i32,
    origin_y: i32,
) -> CapturedScreen {
    CapturedScreen {
        width: rgba.width(),
        height: rgba.height(),
        rgba,
        scale_factor: normalize_scale(scale_hint),
        origin_x,
        origin_y,
    }
}

fn decode_image_file(path: &Path, scale_hint: f32) -> Result<CapturedScreen, CaptureError> {
    let rgba = image::open(path)
        .map_err(|e| CaptureError::Failed(format!("không đọc được ảnh đã chụp: {e}")))?
        .to_rgba8();
    Ok(captured_from_rgba(rgba, scale_hint, 0, 0))
}

/// Đổi BGRA (Windows `GetDIBits`) sang RGBA, đặt alpha = 255.
/// Trả `None` khi kích thước rỗng hoặc độ dài dữ liệu không khớp `width*height*4`.
pub fn bgra_to_rgba(raw: &[u8], width: u32, height: u32) -> Option<image::RgbaImage> {
    if width == 0 || height == 0 {
        return None;
    }
    let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    if raw.len() < expected {
        return None;
    }
    let mut out = Vec::with_capacity(expected);
    for px in raw[..expected].as_chunks::<4>().0 {
        out.push(px[2]);
        out.push(px[1]);
        out.push(px[0]);
        out.push(255);
    }
    image::RgbaImage::from_raw(width, height, out)
}

/// Chuyển dữ liệu X11 ZPixmap (`GetImage`) sang RGBA.
/// Hỗ trợ depth 32 (4 byte/px: BGRA/BGRX khi LSBFirst, XRGB khi MSBFirst)
/// và depth 24 (3 byte/px: BGR khi LSBFirst, RGB khi MSBFirst), alpha = 255.
pub fn x11_zpixmap_to_rgba(
    raw: &[u8],
    width: u32,
    height: u32,
    depth: u8,
    msb_first: bool,
) -> Option<image::RgbaImage> {
    if width == 0 || height == 0 {
        return None;
    }
    let bpp = match depth {
        32 => 4usize,
        24 => 3usize,
        _ => return None,
    };
    let pixels = (width as usize).checked_mul(height as usize)?;
    let expected = pixels.checked_mul(bpp)?;
    if raw.len() < expected {
        return None;
    }
    let mut out = Vec::with_capacity(pixels.checked_mul(4)?);
    for px in raw[..expected].chunks_exact(bpp) {
        if msb_first {
            // MSBFirst: byte đầu là kênh có trọng số cao nhất (X/A), rồi R, G, B.
            if bpp == 4 {
                out.extend_from_slice(&[px[1], px[2], px[3], 255]);
            } else {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        } else {
            // LSBFirst: byte đầu là kênh trọng số thấp nhất: B, G, R (, X/A).
            out.extend_from_slice(&[px[2], px[1], px[0], 255]);
        }
    }
    image::RgbaImage::from_raw(width, height, out)
}

/// Giải mã `file://` URI (kể cả `file://localhost/...`) + percent-decoding UTF-8.
/// Trả `None` với scheme khác `file`, host lạ, hoặc UTF-8 không hợp lệ.
pub fn decode_file_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path_part: String = if let Some(p) = rest.strip_prefix("localhost/") {
        format!("/{p}")
    } else if rest.starts_with('/') {
        rest.to_string()
    } else {
        return None;
    };
    let bytes = path_part.as_bytes();
    let mut decoded: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            let v = u8::from_str_radix(hex, 16).ok()?;
            decoded.push(v);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    let text = String::from_utf8(decoded).ok()?;
    if text.is_empty() {
        return None;
    }
    Some(PathBuf::from(text))
}

/// Ghi RGBA xuống `<shell_data_dir>/cache/screenshots/zalux_shot_<ms>_<seq>.png`
/// với quyền `0600` trên Unix (ảnh màn hình có thể chứa nội dung nhạy cảm).
pub fn write_rgba_to_temp_png(rgba: &image::RgbaImage) -> Result<PathBuf, String> {
    let dir = crate::system::window_state::shell_data_dir()
        .join("cache")
        .join("screenshots");
    std::fs::create_dir_all(&dir).map_err(|e| format!("tạo thư mục ảnh chụp: {e}"))?;
    let ms = crate::system::unix_ms();
    let mut last_err = String::new();
    for _ in 0..16 {
        let seq = next_temp_seq();
        let path = dir.join(format!("zalux_shot_{ms}_{seq}.png"));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(mut file) => {
                rgba.write_to(&mut file, image::ImageFormat::Png)
                    .map_err(|e| format!("ghi PNG ảnh chụp: {e}"))?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = e.to_string();
                continue;
            }
            Err(e) => return Err(format!("mở tệp ảnh chụp: {e}")),
        }
    }
    Err(format!("tạo tệp ảnh chụp duy nhất: {last_err}"))
}

/// Mã hoá RGBA thành PNG trong RAM.
pub fn encode_rgba_png(rgba: &image::RgbaImage) -> Result<Vec<u8>, String> {
    let mut buf = std::io::Cursor::new(Vec::new());
    rgba.write_to(&mut buf, image::ImageFormat::Png)
        .map_err(|e| format!("mã hoá PNG ảnh chụp: {e}"))?;
    Ok(buf.into_inner())
}

/// Sao chép RGBA vào clipboard hệ thống qua đường dùng chung
/// (`wl-copy`/`xclip` trên Linux, `PERSISTENT_CB` ở nơi khác).
///
/// Tuyệt đối không tạo `arboard::Clipboard` cục bộ rồi drop ngay: trên
/// Linux (Wayland/X11) drop instance sẽ huỷ selection clipboard khiến
/// ảnh chụp tưởng đã chép lại không dán được sang ứng dụng khác.
pub fn copy_rgba_to_clipboard(rgba: &image::RgbaImage) -> Result<(), String> {
    let png = encode_rgba_png(rgba)?;
    if crate::app::copy_image_to_clipboard(
        &png,
        rgba.width() as usize,
        rgba.height() as usize,
        rgba.as_raw().to_vec(),
    ) {
        Ok(())
    } else {
        Err("không ghi được ảnh vào bộ nhớ tạm hệ thống".to_string())
    }
}

/// Định dạng gợi ý phím tắt cho popover composer:
/// `"mod+alt+s"` → `"Ctrl+Alt+S"` (Linux/Windows), `"⌘⌥S"` (macOS).
pub fn format_hotkey_hint(combo: &str, is_macos: bool) -> String {
    let normalized = combo.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return String::new();
    }
    let tokens: Vec<&str> = normalized.split('+').filter(|s| !s.is_empty()).collect();
    let Some((key, mods)) = tokens.split_last() else {
        return String::new();
    };
    let mut out: Vec<String> = Vec::with_capacity(tokens.len());
    for m in mods.iter().copied() {
        out.push(match (m, is_macos) {
            ("mod", true) | ("cmd", true) | ("command", true) | ("super", true)
            | ("platform", true) => "⌘".to_string(),
            ("mod", false) | ("cmd", false) | ("command", false) | ("super", false)
            | ("platform", false) | ("ctrl", false) | ("control", false) => "Ctrl".to_string(),
            ("ctrl", true) | ("control", true) => "⌃".to_string(),
            ("alt", true) | ("option", true) => "⌥".to_string(),
            ("alt", false) | ("option", false) => "Alt".to_string(),
            ("shift", true) => "⇧".to_string(),
            ("shift", false) => "Shift".to_string(),
            (other, _) => other.to_string(),
        });
    }
    out.push(match *key {
        "escape" | "esc" => "Esc".to_string(),
        "space" => "Space".to_string(),
        "enter" | "return" => "Enter".to_string(),
        "tab" => "Tab".to_string(),
        "backspace" => "Backspace".to_string(),
        "delete" => "Delete".to_string(),
        single if single.chars().count() == 1 => single.to_ascii_uppercase(),
        named => {
            let mut chars = named.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        }
    });
    if is_macos {
        out.join("")
    } else {
        out.join("+")
    }
}

/// Lấy `DisplayId` thô (`HMONITOR as u64`) của màn hình đang chứa con trỏ trên Windows
/// để khớp chính xác 1:1 với `gpui::DisplayId` bất kể tỷ lệ DPI (125%/150%/mixed DPI).
#[cfg(target_os = "windows")]
pub fn active_cursor_display_id() -> Option<u64> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONEAREST};
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;

    let mut pt = POINT { x: 0, y: 0 };
    unsafe {
        if GetCursorPos(&mut pt) == 0 {
            return None;
        }
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        if hmon.is_null() {
            None
        } else {
            Some(hmon as usize as u64)
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub fn active_cursor_display_id() -> Option<u64> {
    None
}

/// Lấy toạ độ con trỏ chuột toàn cục (logical, cùng hệ với `DisplayRect`) nếu
/// hệ điều hành cho phép. Linux Wayland trả `None` (dùng `preferred_idx` từ UI).
#[cfg(target_os = "windows")]
pub fn active_cursor_point() -> Option<(f32, f32)> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;

    let mut pt = POINT { x: 0, y: 0 };
    unsafe {
        if GetCursorPos(&mut pt) != 0 {
            Some((pt.x as f32, pt.y as f32))
        } else {
            None
        }
    }
}

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[cfg(target_os = "macos")]
#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventCreate(source: *const std::ffi::c_void) -> *mut std::ffi::c_void;
    fn CGEventGetLocation(event: *const std::ffi::c_void) -> CGPoint;
}

#[cfg(target_os = "macos")]
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *const std::ffi::c_void);
}

#[cfg(target_os = "macos")]
pub fn active_cursor_point() -> Option<(f32, f32)> {
    unsafe {
        let ev = CGEventCreate(std::ptr::null());
        if ev.is_null() {
            return None;
        }
        let pt = CGEventGetLocation(ev);
        CFRelease(ev);
        Some((pt.x as f32, pt.y as f32))
    }
}

#[cfg(target_os = "linux")]
pub fn active_cursor_point() -> Option<(f32, f32)> {
    if linux_env_present("WAYLAND_DISPLAY") || !linux_env_present("DISPLAY") {
        return None;
    }
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::ConnectionExt as _;

    let (conn, screen_num) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots.get(screen_num)?.root;
    let reply = conn.query_pointer(root).ok()?.reply().ok()?;
    Some((reply.root_x as f32, reply.root_y as f32))
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
pub fn active_cursor_point() -> Option<(f32, f32)> {
    None
}

/// Chụp màn hình đang hoạt động. Chỉ chạy trên nền (`spawn_bg`), không chặn UI.
pub async fn capture_screen(
    scale_hint: f32,
    target: CaptureTarget,
) -> Result<CapturedScreen, CaptureError> {
    #[cfg(target_os = "linux")]
    {
        return capture_linux(scale_hint, target).await;
    }
    #[cfg(target_os = "windows")]
    {
        return tokio::task::spawn_blocking(move || capture_windows_blocking(scale_hint, target))
            .await
            .map_err(|e| CaptureError::Failed(format!("luồng chụp Windows lỗi: {e}")))?;
    }
    #[cfg(target_os = "macos")]
    {
        return tokio::task::spawn_blocking(move || capture_macos_blocking(scale_hint, target))
            .await
            .map_err(|e| CaptureError::Failed(format!("luồng chụp macOS lỗi: {e}")))?;
    }
    #[allow(unreachable_code)]
    Err(CaptureError::BackendUnavailable(
        "nền tảng chưa có backend chụp màn hình".to_string(),
    ))
}

// ---------------------------------------------------------------------------
// Linux
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
fn linux_env_present(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.is_empty())
}

/// Thử lần lượt các lệnh CLI native ghi PNG ra tệp tạm duy nhất (RAII tự xoá).
/// Placeholder `{tmp}` trong args được thay bằng đường dẫn tệp tạm.
#[cfg(target_os = "linux")]
fn capture_via_cli_linux(
    commands: &[(&str, &[&str])],
    scale_hint: f32,
) -> Result<CapturedScreen, CaptureError> {
    let tmp = unique_temp_png("shot-cli");
    let guard = TempPngGuard::new(tmp.clone());
    let tmp_str = tmp.to_string_lossy().into_owned();
    let mut last_err = String::new();
    for &(prog, args) in commands {
        let _ = std::fs::remove_file(&tmp);
        let resolved: Vec<String> = args
            .iter()
            .map(|a| a.replace("{tmp}", &tmp_str))
            .collect();
        match std::process::Command::new(prog).args(&resolved).output() {
            Ok(out) => {
                let exists = std::fs::metadata(&tmp).is_ok_and(|m| m.is_file() && m.len() > 0);
                if out.status.success() && exists {
                    match decode_image_file(&tmp, scale_hint) {
                        Ok(captured) => return Ok(captured),
                        Err(e) => last_err = format!("{e:?}"),
                    }
                } else {
                    last_err = format!(
                        "{prog} thoát mã {:?}: {}",
                        out.status.code(),
                        String::from_utf8_lossy(&out.stderr).trim()
                    );
                }
            }
            Err(e) => last_err = format!("{prog}: {e}"),
        }
    }
    drop(guard);
    Err(CaptureError::BackendUnavailable(format!(
        "portal và CLI chụp màn hình đều thất bại ({last_err})"
    )))
}

/// Chụp qua X11 `x11rb` (chạy đồng bộ, gọi từ `spawn_blocking`).
/// Ưu tiên RandR monitor đang chứa con trỏ; fallback chụp cả root rồi cắt theo `target`.
#[cfg(target_os = "linux")]
fn capture_x11_blocking(
    scale_hint: f32,
    target: CaptureTarget,
) -> Result<CapturedScreen, CaptureError> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::randr;
    use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, ImageOrder};

    let (conn, screen_num) = x11rb::connect(None)
        .map_err(|e| CaptureError::BackendUnavailable(format!("kết nối X11: {e}")))?;
    let setup = conn.setup();
    let screen = setup
        .roots
        .get(screen_num)
        .ok_or_else(|| CaptureError::Failed("X11 không có root screen hợp lệ".to_string()))?;
    let root = screen.root;
    let w = screen.width_in_pixels;
    let h = screen.height_in_pixels;
    let msb_first = setup.image_byte_order == ImageOrder::MSB_FIRST;

    // RandR ≥ 1.5: chụp đúng màn hình vật lý đang chứa con trỏ.
    let cursor = conn
        .query_pointer(root)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| (reply.root_x as f32, reply.root_y as f32));
    if let Some((cursor_x, cursor_y)) = cursor {
        if let Ok(monitors_cookie) = randr::get_monitors(&conn, root, true) {
            if let Ok(monitors_reply) = monitors_cookie.reply() {
                let rects: Vec<DisplayRect> = monitors_reply
                    .monitors
                    .iter()
                    .map(|m| DisplayRect {
                        x: m.x as f32,
                        y: m.y as f32,
                        w: m.width as f32,
                        h: m.height as f32,
                    })
                    .collect();
                if let Some(idx) = select_display_for_point(&rects, cursor_x, cursor_y) {
                    if let Some(m) = monitors_reply.monitors.get(idx) {
                        if m.width > 0 && m.height > 0 {
                            if let Ok(image_cookie) = conn.get_image(
                                ImageFormat::Z_PIXMAP,
                                root,
                                m.x,
                                m.y,
                                m.width,
                                m.height,
                                u32::MAX,
                            ) {
                                if let Ok(image_reply) = image_cookie.reply() {
                                    if let Some(rgba) = x11_zpixmap_to_rgba(
                                        &image_reply.data,
                                        m.width as u32,
                                        m.height as u32,
                                        image_reply.depth,
                                        msb_first,
                                    ) {
                                        return Ok(captured_from_rgba(
                                            rgba,
                                            scale_hint,
                                            m.x as i32,
                                            m.y as i32,
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Fallback: chụp toàn bộ root rồi cắt theo màn hình mục tiêu (nếu ảnh gộp nhiều màn hình).
    if w == 0 || h == 0 {
        return Err(CaptureError::Failed(
            "X11 root screen có kích thước rỗng".to_string(),
        ));
    }
    let reply = conn
        .get_image(ImageFormat::Z_PIXMAP, root, 0, 0, w, h, u32::MAX)
        .map_err(|e| CaptureError::Failed(format!("X11 GetImage: {e}")))?
        .reply()
        .map_err(|e| CaptureError::Failed(format!("X11 GetImage reply: {e}")))?;
    let rgba = x11_zpixmap_to_rgba(&reply.data, w as u32, h as u32, reply.depth, msb_first)
        .ok_or_else(|| {
            CaptureError::Failed(format!(
                "dữ liệu X11 không hợp lệ (depth={} {}x{})",
                reply.depth, w, h
            ))
        })?;
    let captured = captured_from_rgba(rgba, scale_hint, 0, 0);
    Ok(apply_display_crop_linux(captured, &target))
}

/// Cắt ảnh đã chụp về màn hình `preferred_idx` (nếu nhiều màn hình) và cập nhật
/// kích thước + toạ độ gốc cho editor.
#[cfg(target_os = "linux")]
fn apply_display_crop_linux(mut captured: CapturedScreen, target: &CaptureTarget) -> CapturedScreen {
    if target.displays.len() <= 1 {
        return captured;
    }
    let idx = target.preferred_idx.unwrap_or(0);
    if idx >= target.displays.len() {
        return captured;
    }
    captured.rgba = crop_captured_to_display(captured.rgba, &target.displays, idx);
    captured.width = captured.rgba.width();
    captured.height = captured.rgba.height();
    captured.origin_x = target.displays[idx].x.round() as i32;
    captured.origin_y = target.displays[idx].y.round() as i32;
    captured
}

/// Chụp qua XDG Desktop Portal `org.freedesktop.portal.Screenshot` (zbus).
/// Đăng ký signal `Response` TRƯỚC khi gọi method; timeout 30s.
#[cfg(target_os = "linux")]
async fn capture_via_portal_linux(scale_hint: f32) -> Result<CapturedScreen, CaptureError> {
    use std::collections::HashMap;

    use futures_lite::StreamExt;
    use zbus::Variant as Value;
    use zbus::{Connection, ObjectPath, OwnedVariant as OwnedValue};

    let conn = Connection::session()
        .await
        .map_err(|e| CaptureError::BackendUnavailable(format!("kết nối D-Bus session: {e}")))?;
    let sender = conn
        .unique_name()
        .ok_or_else(|| CaptureError::BackendUnavailable("D-Bus chưa có unique_name".to_string()))?
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_");
    let token = format!("zalux_shot_{}_{}", std::process::id(), next_temp_seq());
    let req_path = format!("/org/freedesktop/portal/desktop/request/{sender}/{token}");
    let req_obj = ObjectPath::try_from(req_path.as_str())
        .map_err(|e| CaptureError::Failed(format!("portal request path: {e}")))?;
    let proxy = zbus::Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        req_obj,
        "org.freedesktop.portal.Request",
    )
    .await
    .map_err(|e| CaptureError::BackendUnavailable(format!("portal proxy: {e}")))?;
    let mut stream = proxy
        .receive_signal("Response")
        .await
        .map_err(|e| CaptureError::BackendUnavailable(format!("đăng ký signal Response: {e}")))?;

    let mut options: HashMap<&str, Value<'_>> = HashMap::new();
    options.insert("handle_token", Value::from(token.as_str()));
    options.insert("modal", Value::from(false));
    options.insert("interactive", Value::from(false));
    conn.call_method(
        Some("org.freedesktop.portal.Desktop"),
        "/org/freedesktop/portal/desktop",
        Some("org.freedesktop.portal.Screenshot"),
        "Screenshot",
        &("", options),
    )
    .await
    .map_err(|e| CaptureError::BackendUnavailable(format!("portal Screenshot: {e}")))?;

    let sig = match tokio::time::timeout(std::time::Duration::from_secs(30), stream.next()).await {
        Ok(Some(sig)) => sig,
        Ok(None) => {
            return Err(CaptureError::BackendUnavailable(
                "portal đóng kết nối".to_string(),
            ));
        }
        Err(_) => {
            let _ = proxy.call_method("Close", &()).await;
            return Err(CaptureError::BackendUnavailable(
                "hết thời gian chờ portal chụp màn hình".to_string(),
            ));
        }
    };
    let (code, results): (u32, HashMap<String, OwnedValue>) = sig
        .body()
        .deserialize()
        .map_err(|e| CaptureError::Failed(format!("giải mã Response portal: {e}")))?;
    match code {
        1 => Err(CaptureError::Cancelled),
        0 => {
            let uri = results
                .get("uri")
                .and_then(|v| <&str>::try_from(v).ok())
                .map(str::to_string)
                .ok_or_else(|| CaptureError::Failed("portal không trả uri ảnh".to_string()))?;
            let path = decode_file_uri(&uri)
                .ok_or_else(|| CaptureError::Failed(format!("uri portal không hợp lệ: {uri}")))?;
            // Lưu ý: không xoá tệp ảnh do portal tạo (thường nằm ngoài temp_dir —
            // ví dụ ~/Pictures/Screenshots — và có thể là ảnh người dùng muốn giữ).
            let decoded = tokio::task::spawn_blocking(move || {
                decode_image_file(&path, scale_hint)
            })
            .await
            .map_err(|e| CaptureError::Failed(format!("luồng đọc ảnh portal lỗi: {e}")))?;
            decoded
        }
        other => Err(CaptureError::BackendUnavailable(format!(
            "portal Screenshot từ chối (code={other})"
        ))),
    }
}

#[cfg(target_os = "linux")]
async fn capture_linux(
    scale_hint: f32,
    target: CaptureTarget,
) -> Result<CapturedScreen, CaptureError> {
    let is_wayland = linux_env_present("WAYLAND_DISPLAY");
    if is_wayland {
        match capture_via_portal_linux(scale_hint).await {
            Ok(captured) => return Ok(apply_display_crop_linux(captured, &target)),
            // Người dùng chủ động huỷ: không chạy fallback nào khác.
            Err(CaptureError::Cancelled) => return Err(CaptureError::Cancelled),
            Err(portal_err) => {
                let cli = tokio::task::spawn_blocking(move || {
                    capture_via_cli_linux(
                        &[
                            ("grim", &["{tmp}"]),
                            ("spectacle", &["-b", "-n", "-m", "-o", "{tmp}"]),
                            ("spectacle", &["-b", "-n", "-f", "-o", "{tmp}"]),
                            ("gnome-screenshot", &["-f", "{tmp}"]),
                        ],
                        scale_hint,
                    )
                })
                .await
                .map_err(|e| CaptureError::Failed(format!("luồng chụp CLI lỗi: {e}")))?;
                match cli {
                    Ok(captured) => return Ok(apply_display_crop_linux(captured, &target)),
                    Err(cli_err) => {
                        if linux_env_present("DISPLAY") {
                            let target_x11 = target.clone();
                            let x11 = tokio::task::spawn_blocking(move || {
                                capture_x11_blocking(scale_hint, target_x11)
                            })
                            .await
                            .map_err(|e| {
                                CaptureError::Failed(format!("luồng X11 lỗi: {e}"))
                            })?;
                            if let Ok(captured) = x11 {
                                return Ok(captured);
                            }
                        }
                        return Err(match portal_err {
                            CaptureError::BackendUnavailable(_) => cli_err,
                            other => other,
                        });
                    }
                }
            }
        }
    }

    // Nhánh X11 thuần (hoặc fallback khi Wayland nhưng không có DISPLAY).
    let target_x11 = target.clone();
    let x11_result = tokio::task::spawn_blocking(move || {
        capture_x11_blocking(scale_hint, target_x11)
    })
    .await
    .map_err(|e| CaptureError::Failed(format!("luồng X11 lỗi: {e}")))?;
    match x11_result {
        Ok(captured) => Ok(captured),
        Err(x11_err) => {
            let cli = tokio::task::spawn_blocking(move || {
                capture_via_cli_linux(
                    &[
                        ("spectacle", &["-b", "-n", "-m", "-o", "{tmp}"]),
                        ("spectacle", &["-b", "-n", "-f", "-o", "{tmp}"]),
                        ("gnome-screenshot", &["-f", "{tmp}"]),
                        ("import", &["-window", "root", "{tmp}"]),
                    ],
                    scale_hint,
                )
            })
            .await
            .map_err(|e| CaptureError::Failed(format!("luồng chụp CLI lỗi: {e}")))?;
            let captured = cli.map_err(|cli_err| match x11_err {
                CaptureError::BackendUnavailable(_) => cli_err,
                other => other,
            })?;
            Ok(apply_display_crop_linux(captured, &target))
        }
    }
}

// ---------------------------------------------------------------------------
// Windows (GDI)
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
fn capture_windows_blocking(
    scale_hint: f32,
    _target: CaptureTarget,
) -> Result<CapturedScreen, CaptureError> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    struct ScreenDc(HDC);
    impl Drop for ScreenDc {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    ReleaseDC(std::ptr::null_mut(), self.0);
                }
            }
        }
    }
    struct MemDc(HDC);
    impl Drop for MemDc {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    DeleteDC(self.0);
                }
            }
        }
    }
    struct Bitmap(HBITMAP);
    impl Drop for Bitmap {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    DeleteObject(self.0 as HGDIOBJ);
                }
            }
        }
    }

    unsafe {
        // Chụp đúng duy nhất màn hình đang chứa con trỏ chuột.
        let mut x = 0;
        let mut y = 0;
        let mut w = 0;
        let mut h = 0;
        let mut pt = POINT { x: 0, y: 0 };
        let mut got_monitor = false;
        if GetCursorPos(&mut pt) != 0 {
            let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
            if !hmon.is_null() {
                let mut info: MONITORINFO = std::mem::zeroed();
                info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
                if GetMonitorInfoW(hmon, &mut info) != 0 {
                    x = info.rcMonitor.left;
                    y = info.rcMonitor.top;
                    w = info.rcMonitor.right - info.rcMonitor.left;
                    h = info.rcMonitor.bottom - info.rcMonitor.top;
                    got_monitor = w > 0 && h > 0;
                }
            }
        }
        if !got_monitor {
            x = 0;
            y = 0;
            w = GetSystemMetrics(SM_CXSCREEN);
            h = GetSystemMetrics(SM_CYSCREEN);
        }
        if w <= 0 || h <= 0 {
            return Err(CaptureError::BackendUnavailable(
                "không đọc được kích thước màn hình ảo".to_string(),
            ));
        }

        let screen_dc = ScreenDc(GetDC(std::ptr::null_mut()));
        if screen_dc.0.is_null() {
            return Err(CaptureError::Failed("GetDC thất bại".to_string()));
        }
        let mem_dc = MemDc(CreateCompatibleDC(screen_dc.0));
        if mem_dc.0.is_null() {
            return Err(CaptureError::Failed("CreateCompatibleDC thất bại".to_string()));
        }
        let bitmap = Bitmap(CreateCompatibleBitmap(screen_dc.0, w, h));
        if bitmap.0.is_null() {
            return Err(CaptureError::Failed(
                "CreateCompatibleBitmap thất bại".to_string(),
            ));
        }
        struct SelectedObj {
            dc: HDC,
            old: HGDIOBJ,
        }
        impl Drop for SelectedObj {
            fn drop(&mut self) {
                if !self.dc.is_null() && !self.old.is_null() {
                    unsafe {
                        SelectObject(self.dc, self.old);
                    }
                }
            }
        }
        let old_obj = SelectObject(mem_dc.0, bitmap.0 as HGDIOBJ);
        if old_obj.is_null() {
            return Err(CaptureError::Failed("SelectObject thất bại".to_string()));
        }
        let _selected = SelectedObj {
            dc: mem_dc.0,
            old: old_obj,
        };
        if BitBlt(mem_dc.0, 0, 0, w, h, screen_dc.0, x, y, SRCCOPY | CAPTUREBLT) == 0 {
            return Err(CaptureError::Failed("BitBlt chụp màn hình thất bại".to_string()));
        }
        drop(_selected);

        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [RGBQUAD {
                rgbBlue: 0,
                rgbGreen: 0,
                rgbRed: 0,
                rgbReserved: 0,
            }],
        };
        let mut raw = vec![0u8; (w as usize) * (h as usize) * 4];
        let lines = GetDIBits(
            mem_dc.0,
            bitmap.0,
            0,
            h as u32,
            raw.as_mut_ptr() as *mut core::ffi::c_void,
            &mut bmi,
            DIB_RGB_COLORS,
        );
        if lines != h {
            return Err(CaptureError::Failed(format!(
                "GetDIBits trả {lines}/{h} dòng"
            )));
        }
        let rgba = bgra_to_rgba(&raw, w as u32, h as u32)
            .ok_or_else(|| CaptureError::Failed("dữ liệu GDI không hợp lệ".to_string()))?;
        Ok(captured_from_rgba(rgba, scale_hint, x, y))
    }
}

// ---------------------------------------------------------------------------
// macOS (screencapture)
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
fn capture_macos_blocking(scale_hint: f32, target: CaptureTarget) -> Result<CapturedScreen, CaptureError> {
    let tmp = unique_temp_png("shot-mac");
    let _guard = TempPngGuard::new(tmp.clone());
    let tmp_str = tmp.to_string_lossy().into_owned();
    let cursor_idx = active_cursor_point()
        .and_then(|(px, py)| select_display_for_point(&target.displays, px, py));
    let chosen_idx = cursor_idx.or(target.preferred_idx);
    let rect = chosen_idx
        .and_then(|idx| target.displays.get(idx))
        .copied()
        .filter(|d| d.w >= 1.0 && d.h >= 1.0);
    let mut cmd = std::process::Command::new("/usr/sbin/screencapture");
    cmd.stdin(std::process::Stdio::null());
    cmd.args(["-x", "-t", "png"]);
    if let Some(d) = rect {
        let spec = format!(
            "{},{},{},{}",
            d.x.round() as i32,
            d.y.round() as i32,
            d.w.round() as i32,
            d.h.round() as i32
        );
        cmd.arg("-R").arg(&spec);
    }
    cmd.arg(&tmp_str);
    let out = cmd
        .output()
        .map_err(|e| CaptureError::BackendUnavailable(format!("chạy screencapture: {e}")))?;
    let exists = std::fs::metadata(&tmp).is_ok_and(|m| m.is_file() && m.len() > 0);
    if !out.status.success() || !exists {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let low = stderr.to_ascii_lowercase();
        if low.contains("permission")
            || low.contains("denied")
            || low.contains("could not create image")
        {
            return Err(CaptureError::PermissionDenied(if stderr.is_empty() {
                "screencapture bị từ chối quyền ghi hình".to_string()
            } else {
                stderr
            }));
        }
        return Err(CaptureError::Failed(if stderr.is_empty() {
            format!("screencapture thoát mã {:?}", out.status.code())
        } else {
            stderr
        }));
    }
    decode_image_file(&tmp, scale_hint)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_to_rgba_converts_pixels_and_rejects_invalid_len() {
        // BGRA: B=10, G=20, R=30, A=99 -> RGBA (30,20,10,255)
        let img = bgra_to_rgba(&[10, 20, 30, 99, 40, 50, 60, 99], 2, 1).expect("valid BGRA");
        assert_eq!(img.get_pixel(0, 0).0, [30, 20, 10, 255]);
        assert_eq!(img.get_pixel(1, 0).0, [60, 50, 40, 255]);
        assert!(bgra_to_rgba(&[10, 20, 30], 1, 1).is_none());
        assert!(bgra_to_rgba(&[], 0, 0).is_none());
    }

    #[test]
    fn x11_zpixmap_to_rgba_handles_lsb_msb_and_24bpp() {
        // 32bpp LSBFirst BGRA/BGRX: [B,G,R,X]
        let img = x11_zpixmap_to_rgba(&[10, 20, 30, 99], 1, 1, 32, false).expect("32 LSB");
        assert_eq!(img.get_pixel(0, 0).0, [30, 20, 10, 255]);
        // 32bpp MSBFirst XRGB: [X,R,G,B]
        let img = x11_zpixmap_to_rgba(&[99, 30, 20, 10], 1, 1, 32, true).expect("32 MSB");
        assert_eq!(img.get_pixel(0, 0).0, [30, 20, 10, 255]);
        // 24bpp LSBFirst BGR
        let img = x11_zpixmap_to_rgba(&[10, 20, 30], 1, 1, 24, false).expect("24 LSB");
        assert_eq!(img.get_pixel(0, 0).0, [30, 20, 10, 255]);
        // 24bpp MSBFirst RGB
        let img = x11_zpixmap_to_rgba(&[30, 20, 10], 1, 1, 24, true).expect("24 MSB");
        assert_eq!(img.get_pixel(0, 0).0, [30, 20, 10, 255]);
        assert!(x11_zpixmap_to_rgba(&[10, 20], 1, 1, 32, false).is_none());
        assert!(x11_zpixmap_to_rgba(&[0u8; 4], 1, 1, 16, false).is_none());
    }

    #[test]
    fn decode_file_uri_handles_percent_encoding_utf8_and_rejects_non_file() {
        // Dấu cách mã hoá %20 + tiếng Việt UTF-8 percent-encoded ("ảnh đẹp").
        let p = decode_file_uri(
            "file:///tmp/%E1%BA%A3nh%20%C4%91%E1%BA%B9p.png",
        )
        .expect("file uri hợp lệ");
        assert_eq!(p, PathBuf::from("/tmp/ảnh đẹp.png"));
        let p = decode_file_uri("file://localhost/home/u/%C3%A0%20b.png").expect("localhost");
        assert_eq!(p, PathBuf::from("/home/u/à b.png"));
        assert!(decode_file_uri("https://example.com/a.png").is_none());
        assert!(decode_file_uri("file://evilhost/tmp/a.png").is_none());
        assert!(decode_file_uri("file:///tmp/%FF.png").is_none());
    }

    #[test]
    fn format_hotkey_hint_formats_macos_and_linux_windows() {
        assert_eq!(format_hotkey_hint("mod+alt+s", false), "Ctrl+Alt+S");
        assert_eq!(format_hotkey_hint("mod+alt+s", true), "⌘⌥S");
        assert_eq!(format_hotkey_hint("mod+shift+s", false), "Ctrl+Shift+S");
        assert_eq!(format_hotkey_hint("mod+shift+s", true), "⌘⇧S");
        assert_eq!(format_hotkey_hint("", false), "");
    }

    #[test]
    fn capture_error_user_message_covers_vi_and_en() {
        use crate::i18n::Lang;
        let cancelled_vi = CaptureError::Cancelled.user_message(Lang::Vi);
        let cancelled_en = CaptureError::Cancelled.user_message(Lang::En);
        assert!(!cancelled_vi.is_empty() && cancelled_vi != cancelled_en);

        let denied = CaptureError::PermissionDenied("denied-detail".to_string());
        let denied_vi = denied.user_message(Lang::Vi);
        let denied_en = denied.user_message(Lang::En);
        assert!(denied_vi.contains("denied-detail"));
        assert!(denied_en.contains("denied-detail"));
        #[cfg(target_os = "macos")]
        assert!(denied_vi.contains("Screen Recording"));
        #[cfg(target_os = "linux")]
        assert!(denied_vi.contains("portal"));
        #[cfg(target_os = "linux")]
        assert!(denied_en.contains("permission"));

        let unavail = CaptureError::BackendUnavailable("no-backend-xyz".to_string());
        assert!(unavail.user_message(Lang::Vi).contains("no-backend-xyz"));
        assert!(unavail.user_message(Lang::En).contains("no-backend-xyz"));

        let failed = CaptureError::Failed("boom-xyz".to_string());
        assert!(failed.user_message(Lang::Vi).contains("boom-xyz"));
        assert!(failed.user_message(Lang::En).contains("boom-xyz"));
    }

    #[test]
    fn select_display_for_point_picks_containing_or_nearest_monitor() {
        let primary = DisplayRect {
            x: 0.0,
            y: 0.0,
            w: 1920.0,
            h: 1080.0,
        };
        let left = DisplayRect {
            x: -1920.0,
            y: 0.0,
            w: 1920.0,
            h: 1080.0,
        };
        let horizontal = [primary, left];
        assert_eq!(select_display_for_point(&horizontal, 10.0, 10.0), Some(0));
        assert_eq!(select_display_for_point(&horizontal, -10.0, 500.0), Some(1));
        assert_eq!(
            select_display_for_point(&horizontal, -1919.0, 0.0),
            Some(1)
        );
        // Điểm sát mép ngoài -> màn gần nhất.
        assert_eq!(select_display_for_point(&horizontal, 1925.0, 300.0), Some(0));
        assert_eq!(
            select_display_for_point(&horizontal, -1930.0, 300.0),
            Some(1)
        );

        let top = DisplayRect {
            x: 0.0,
            y: 0.0,
            w: 1920.0,
            h: 1080.0,
        };
        let bottom = DisplayRect {
            x: 0.0,
            y: 1080.0,
            w: 1920.0,
            h: 1080.0,
        };
        let vertical = [top, bottom];
        assert_eq!(select_display_for_point(&vertical, 50.0, 500.0), Some(0));
        assert_eq!(select_display_for_point(&vertical, 50.0, 1090.0), Some(1));
        assert_eq!(select_display_for_point(&vertical, 50.0, 2200.0), Some(1));
        assert_eq!(select_display_for_point(&vertical, 50.0, -5.0), Some(0));
        assert_eq!(select_display_for_point(&[], 0.0, 0.0), None);
    }

    #[test]
    fn crop_captured_to_display_handles_horizontal_vertical_and_single_monitor() {
        let red = image::Rgba([255, 0, 0, 255]);
        let blue = image::Rgba([0, 0, 255, 255]);
        let green = image::Rgba([0, 255, 0, 255]);
        let yellow = image::Rgba([255, 255, 0, 255]);

        let horizontal_displays = [
            DisplayRect {
                x: 0.0,
                y: 0.0,
                w: 1920.0,
                h: 1080.0,
            },
            DisplayRect {
                x: 1920.0,
                y: 0.0,
                w: 1920.0,
                h: 1080.0,
            },
        ];
        let merged_h = image::RgbaImage::from_fn(3840, 1080, |x, _| {
            if x < 1920 {
                red
            } else {
                blue
            }
        });
        let left = crop_captured_to_display(merged_h.clone(), &horizontal_displays, 0);
        assert_eq!((left.width(), left.height()), (1920, 1080));
        assert_eq!(left.get_pixel(0, 0).0, red.0);
        assert_eq!(left.get_pixel(1919, 1079).0, red.0);
        let right = crop_captured_to_display(merged_h.clone(), &horizontal_displays, 1);
        assert_eq!((right.width(), right.height()), (1920, 1080));
        assert_eq!(right.get_pixel(0, 0).0, blue.0);
        assert_eq!(right.get_pixel(1919, 1079).0, blue.0);

        let vertical_displays = [
            DisplayRect {
                x: 0.0,
                y: 0.0,
                w: 1920.0,
                h: 1080.0,
            },
            DisplayRect {
                x: 0.0,
                y: 1080.0,
                w: 1920.0,
                h: 1080.0,
            },
        ];
        let merged_v = image::RgbaImage::from_fn(1920, 2160, |_, y| {
            if y < 1080 {
                green
            } else {
                yellow
            }
        });
        let top = crop_captured_to_display(merged_v.clone(), &vertical_displays, 0);
        assert_eq!((top.width(), top.height()), (1920, 1080));
        assert_eq!(top.get_pixel(10, 10).0, green.0);
        let bottom = crop_captured_to_display(merged_v, &vertical_displays, 1);
        assert_eq!((bottom.width(), bottom.height()), (1920, 1080));
        assert_eq!(bottom.get_pixel(10, 10).0, yellow.0);

        // Ảnh portal/compositor đã cắt sẵn đúng 1 màn hình -> không cắt nhầm.
        let single_img = image::RgbaImage::from_pixel(1920, 1080, red);
        let unchanged = crop_captured_to_display(single_img, &horizontal_displays, 0);
        assert_eq!((unchanged.width(), unchanged.height()), (1920, 1080));
        assert_eq!(unchanged.get_pixel(0, 0).0, red.0);

        // Cấu hình chỉ 1 màn hình -> giữ nguyên ảnh.
        let one_display = [DisplayRect {
            x: 0.0,
            y: 0.0,
            w: 1920.0,
            h: 1080.0,
        }];
        let untouched = crop_captured_to_display(merged_h, &one_display, 0);
        assert_eq!((untouched.width(), untouched.height()), (3840, 1080));

        // HiDPI 2x: ảnh gộp 7680x2160 -> màn trái 3840x2160.
        let merged_hidpi = image::RgbaImage::from_fn(7680, 2160, |x, _| {
            if x < 3840 {
                red
            } else {
                blue
            }
        });
        let left_hidpi = crop_captured_to_display(merged_hidpi, &horizontal_displays, 0);
        assert_eq!((left_hidpi.width(), left_hidpi.height()), (3840, 2160));
        assert_eq!(left_hidpi.get_pixel(3839, 2159).0, red.0);
    }
}
