//! System tray: StatusNotifierItem (pure DBus qua `ksni`, không GTK/AppIndicator)
//! + context menu + pixel-baked unread badge.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

const TRAY_TITLE: &str = "Zalux";
const ORDERING: Ordering = Ordering::SeqCst;

static BADGE_TOTAL: AtomicI64 = AtomicI64::new(0);
static BADGE_DIRTY: AtomicBool = AtomicBool::new(true);
/// Cờ báo cần dựng lại menu khay hệ thống (khi đổi ngôn ngữ `vi`/`en`).
pub(crate) static MENU_DIRTY: AtomicBool = AtomicBool::new(false);
static TRAY_NOTIFY: std::sync::OnceLock<tokio::sync::Notify> = std::sync::OnceLock::new();

fn tray_notify() -> &'static tokio::sync::Notify {
    TRAY_NOTIFY.get_or_init(tokio::sync::Notify::new)
}

pub fn request_rebuild_menu() {
    MENU_DIRTY.store(true, ORDERING);
    tray_notify().notify_one();
}

static FOCUSED: AtomicBool = AtomicBool::new(true);
static TRAY_ALIVE: AtomicBool = AtomicBool::new(false);
/// `true` khi một tiến trình Zalux khác đang giữ biểu tượng System Tray dùng chung
/// (giữ đúng 1 icon Tray gọn gàng cho mọi cửa sổ hồ sơ, đồng thời vẫn cho phép thu gọn xuống tray).
static SHARED_TRAY_ALIVE: AtomicBool = AtomicBool::new(false);
static INSTALLED_MS: AtomicI64 = AtomicI64::new(0);
static EVENT_TX: std::sync::OnceLock<crate::system::EventTx> = std::sync::OnceLock::new();

pub const MENU_ECHO_GRACE_MS: i64 = 800;

pub(crate) fn note_installed() {
    INSTALLED_MS.store(super::unix_ms(), ORDERING);
}

pub fn menu_event_is_echo(now_ms: i64) -> bool {
    let t0 = INSTALLED_MS.load(ORDERING);
    if t0 <= 0 {
        return false;
    }
    now_ms.saturating_sub(t0) < MENU_ECHO_GRACE_MS
}

pub fn set_window_focused(focused: bool) {
    FOCUSED.store(focused, ORDERING);
}

pub fn request_show_main() {
    if let Some(tx) = EVENT_TX.get() {
        let _ = tx.send((
            "system-event".to_string(),
            serde_json::json!({ "action": "show-main" }),
        ));
    }
}

pub fn request_quit() {
    super::mark_quitting();
    if let Some(tx) = EVENT_TX.get() {
        let _ = tx.send((
            "system-event".to_string(),
            serde_json::json!({ "action": "quit" }),
        ));
    }
}

pub fn request_release_camera() {
    if let Some(tx) = EVENT_TX.get() {
        let _ = tx.send((
            "system-event".to_string(),
            serde_json::json!({ "action": "release-camera" }),
        ));
    }
}

/// Thông báo cho Tray Host (tại chỗ hoặc ở tiến trình hồ sơ đang giữ icon Tray duy nhất)
/// làm mới badge chưa đọc và danh sách Tài khoản.
pub fn notify_shared_state_changed() {
    if TRAY_ALIVE.load(ORDERING) {
        BADGE_DIRTY.store(true, ORDERING);
        MENU_DIRTY.store(true, ORDERING);
        tray_notify().notify_one();
    } else {
        platform::ping_tray_host();
    }
}

/// Đánh thức vòng lặp tray khi tiến trình bắt đầu thoát để nhả khoá Tray Host ngay lập tức.
pub fn wake_for_quit() {
    tray_notify().notify_one();
}

pub fn request_open_thread(thread_id: String) {
    if let Some(tx) = EVENT_TX.get() {
        let _ = tx.send((
            "system-event".to_string(),
            serde_json::json!({ "action": "open-thread", "thread_id": thread_id }),
        ));
        return;
    }
    super::notification::fallback_open_thread(&thread_id);
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum ShellAction {
    Open,
    Toggle,
    OpenThread(String),
    OpenMessages,
    OpenSync,
    OpenSettings,
    Quit,
}

pub fn set_unread(total: i64) {
    let clamped = total.max(0);
    if BADGE_TOTAL.swap(clamped, Ordering::SeqCst) != clamped {
        BADGE_DIRTY.store(true, Ordering::SeqCst);
        tray_notify().notify_one();
    }
}

pub fn unread_total() -> i64 {
    BADGE_TOTAL.load(Ordering::SeqCst)
}

pub fn window_focused() -> bool {
    FOCUSED.load(Ordering::SeqCst)
}

pub fn tray_available() -> bool {
    TRAY_ALIVE.load(Ordering::SeqCst) || SHARED_TRAY_ALIVE.load(Ordering::SeqCst)
}

fn note_tray_unavailable() {
    if TRAY_ALIVE.swap(false, ORDERING) && !super::is_quitting() {
        if let Some(tx) = EVENT_TX.get() {
            let _ = tx.send((
                "system-event".to_string(),
                serde_json::json!({ "action": "tray-unavailable" }),
            ));
        }
    }
}

pub fn badge_label(count: i64) -> String {
    if count <= 0 {
        String::new()
    } else if count > 99 {
        "99+".to_string()
    } else {
        count.to_string()
    }
}

pub fn window_title(count: i64) -> String {
    if count <= 0 {
        TRAY_TITLE.to_string()
    } else {
        format!("({count}) {TRAY_TITLE}")
    }
}

// ---------------------------------------------------------------------------
// Pixel bake (pure — không phụ thuộc toolkit, unit test chạy mọi nền tảng)
// ---------------------------------------------------------------------------

fn glyph(ch: char) -> Option<[u8; 5]> {
    #[rustfmt::skip]
    const TABLE: [(char, [u8; 5]); 11] = [
        ('0', [0b111, 0b101, 0b101, 0b101, 0b111]),
        ('1', [0b010, 0b110, 0b010, 0b010, 0b111]),
        ('2', [0b111, 0b001, 0b111, 0b100, 0b111]),
        ('3', [0b111, 0b001, 0b111, 0b001, 0b111]),
        ('4', [0b101, 0b101, 0b111, 0b001, 0b001]),
        ('5', [0b111, 0b100, 0b111, 0b001, 0b111]),
        ('6', [0b111, 0b100, 0b111, 0b101, 0b111]),
        ('7', [0b111, 0b001, 0b010, 0b010, 0b010]),
        ('8', [0b111, 0b101, 0b111, 0b101, 0b111]),
        ('9', [0b111, 0b101, 0b111, 0b001, 0b111]),
        ('+', [0b000, 0b010, 0b111, 0b010, 0b000]),
    ];
    TABLE.iter().find(|(c, _)| *c == ch).map(|(_, g)| *g)
}

#[inline]
fn blend_pixel(buf: &mut [u8], size: usize, x: usize, y: usize, rgba: [u8; 4]) {
    if x >= size || y >= size {
        return;
    }
    let i = (y * size + x) * 4;
    if i + 3 >= buf.len() {
        return;
    }
    let sa = rgba[3] as u32;
    if sa == 0 {
        return;
    }
    let (sr, sg, sb) = (rgba[0] as u32, rgba[1] as u32, rgba[2] as u32);
    let (dr, dg, db, da) = (
        buf[i] as u32,
        buf[i + 1] as u32,
        buf[i + 2] as u32,
        buf[i + 3] as u32,
    );
    let out_a = sa + da * (255 - sa) / 255;
    if out_a == 0 {
        return;
    }
    let mix = |c: u32, d: u32| -> u8 {
        ((c * sa * 255 + d * da * (255 - sa)) / (255 * out_a)).clamp(0, 255) as u8
    };
    buf[i] = mix(sr, dr);
    buf[i + 1] = mix(sg, dg);
    buf[i + 2] = mix(sb, db);
    buf[i + 3] = out_a.clamp(0, 255) as u8;
}

pub fn bake_badge(rgba: &mut [u8], size: usize, label: &str) {
    if label.is_empty() || rgba.len() < size * size * 4 || size == 0 {
        return;
    }
    let chars: Vec<char> = label.chars().collect();
    let scale = if size >= 64 { 2.0 } else { 1.0 };
    let half_span = match chars.len() {
        1 => 0.0,
        2 => 2.0 * scale,
        _ => 4.0 * scale,
    };
    let border_width = 1.2 * scale;
    let zalo_radius = 6.5 * scale;
    let fit_radius = ((size as f64 - 2.0 - 2.0 * half_span - border_width.ceil() - 1.0) / 2.0)
        .max(2.0);
    let badge_radius = zalo_radius.min(fit_radius);
    let cx = size as f64 - badge_radius - half_span - border_width.ceil();
    let cy = badge_radius + border_width.floor();

    let min_y = (cy - badge_radius - border_width - 1.0).max(0.0) as usize;
    let max_y = (cy + badge_radius + border_width + 2.0).min(size as f64) as usize;
    let min_x = (cx - half_span - badge_radius - border_width - 1.0).max(0.0) as usize;
    let max_x = (cx + half_span + badge_radius + border_width + 2.0).min(size as f64) as usize;

    for y in min_y..max_y {
        for x in min_x..max_x {
            let clamped_x = (cx - half_span).max((x as f64).min(cx + half_span));
            let dist = ((x as f64 - clamped_x).powi(2) + (y as f64 - cy).powi(2)).sqrt();
            if dist > badge_radius + border_width + 0.6 {
                continue;
            }
            if dist <= badge_radius - 0.5 {
                blend_pixel(rgba, size, x, y, [239, 56, 56, 255]);
            } else if dist <= badge_radius + 0.5 {
                let t = (dist - (badge_radius - 0.5)) / 1.0;
                let mixv = |a: f64, b: f64| (a * (1.0 - t) + b * t).round() as u8;
                blend_pixel(
                    rgba,
                    size,
                    x,
                    y,
                    [
                        mixv(239.0, 255.0),
                        mixv(56.0, 255.0),
                        mixv(56.0, 255.0),
                        255,
                    ],
                );
            } else {
                let edge_a =
                    ((badge_radius + border_width + 0.6 - dist) * 220.0).clamp(0.0, 255.0) as u8;
                blend_pixel(rgba, size, x, y, [255, 255, 255, edge_a]);
            }
        }
    }

    let glyph_w = (3.0 * scale) as usize;
    let glyph_h = (5.0 * scale) as usize;
    let gap = scale as usize;
    let total_w = chars.len() * glyph_w + (chars.len() - 1) * gap;
    let mut start_x = (cx - total_w as f64 / 2.0).round() as i64;
    let start_y = (cy - glyph_h as f64 / 2.0).round() as i64;
    let glyph_lo = 1i64;
    let glyph_hi = size as i64 - total_w as i64 - 1;
    if glyph_hi >= glyph_lo {
        start_x = start_x.clamp(glyph_lo, glyph_hi);
    }

    for ch in &chars {
        if let Some(rows) = glyph(*ch) {
            for ry in 0..5usize {
                for rx in 0..3usize {
                    if (rows[ry] >> (2 - rx)) & 1 == 0 {
                        continue;
                    }
                    let sx = scale as usize;
                    for py in 0..sx {
                        for px in 0..sx {
                            let x = start_x + (rx * sx + px) as i64;
                            let y = start_y + (ry * sx + py) as i64;
                            if x < 0 || y < 0 {
                                continue;
                            }
                            blend_pixel(rgba, size, x as usize, y as usize, [255, 255, 255, 255]);
                        }
                    }
                }
            }
        }
        start_x += (glyph_w + gap) as i64;
    }
}

/// Vẽ icon badge overlay cho taskbar Windows (`ITaskbarList3::SetOverlayIcon`, #138):
/// đĩa trắng viền ngoài + đĩa đỏ (#EF3838 như badge tray) + số trắng giữa khung 32×32.
/// Trả buffer RGBA rỗng khi nhãn rỗng (không có badge).
pub fn bake_overlay_badge(label: &str) -> Vec<u8> {
    const S: usize = 32;
    let mut rgba = vec![0u8; S * S * 4];
    if label.is_empty() {
        return rgba;
    }
    let c = (S as f64 - 1.0) / 2.0;
    for y in 0..S {
        for x in 0..S {
            let dx = x as f64 - c;
            let dy = y as f64 - c;
            let dist = (dx * dx + dy * dy).sqrt();
            let i = (y * S + x) * 4;
            if dist <= 15.9 {
                rgba[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
            if dist <= 14.2 {
                rgba[i..i + 4].copy_from_slice(&[239, 56, 56, 255]);
            }
        }
    }
    // Số trắng giữa đĩa: chọn scale theo số ký tự để vừa khung (glyph 3×5).
    let chars: Vec<char> = label.chars().collect();
    let scale: usize = match chars.len() {
        0 => 0,
        1 => 5,
        2 => 4,
        _ => 2,
    };
    if scale > 0 {
        let glyph_w = 3 * scale;
        let glyph_h = 5 * scale;
        let total_w = chars.len() * glyph_w + (chars.len() - 1) * scale;
        let mut start_x = ((S as i64 - total_w as i64) / 2).max(0);
        let start_y = ((S as i64 - glyph_h as i64) / 2).max(0);
        for ch in &chars {
            if let Some(rows) = glyph(*ch) {
                for (ry, row_bits) in rows.iter().enumerate() {
                    for rx in 0..3usize {
                        if (row_bits >> (2 - rx)) & 1 == 0 {
                            continue;
                        }
                        for py in 0..scale {
                            for px in 0..scale {
                                let x = start_x + (rx * scale + px) as i64;
                                let y = start_y + (ry * scale + py) as i64;
                                if x >= 0 && y >= 0 && (x as usize) < S && (y as usize) < S {
                                    blend_pixel(&mut rgba, S, x as usize, y as usize, [255, 255, 255, 255]);
                                }
                            }
                        }
                    }
                }
            }
            start_x += (glyph_w + scale) as i64;
        }
    }
    rgba
}

/// Cỡ nguồn icon tray cho Linux SNI (chuẩn ô tray nhỏ của panel ~22-24px).
/// Windows query `SM_CXSMICON` theo DPI nên không dùng hằng này.
pub const TRAY_ICON_SIZE: usize = 24;
pub const WINDOW_ICON_SIZE: usize = 64;
/// Tỉ lệ artwork chiếm trong ô tray — inset nhẹ để icon "thở", đồng bộ chuẩn
/// inset với Dock macOS (#88: artwork 412/512 ≈ 80% canvas; tray ô nhỏ nên
/// inset nhẹ hơn). Lượng trống này làm tray không nhìn "to/khít" quá.
pub const TRAY_ARTWORK_RATIO: f32 = 0.92;

pub fn base_icon_rgba(size: usize) -> Option<(Vec<u8>, usize)> {
    let img = image::load_from_memory(include_bytes!("../../assets/zalux.png"))
        .ok()?
        .to_rgba8();
    let resized = image::imageops::resize(
        &img,
        size as u32,
        size as u32,
        image::imageops::FilterType::Triangle,
    );
    Some((resized.into_raw(), size))
}

/// Icon tray: artwork chiếm `TRAY_ARTWORK_RATIO` của ô, căn giữa trên canvas
/// trong suốt (inset đều 4 cạnh). Dùng chung cho Windows tray + Linux SNI để
/// chuẩn hình thể nhất quán với Dock macOS (#88).
pub fn tray_icon_rgba(size: usize) -> Option<(Vec<u8>, usize)> {
    let art = ((size as f32 * TRAY_ARTWORK_RATIO).round() as usize).clamp(8, size);
    let img = image::load_from_memory(include_bytes!("../../assets/zalux.png"))
        .ok()?
        .to_rgba8();
    let resized = image::imageops::resize(
        &img,
        art as u32,
        art as u32,
        image::imageops::FilterType::Triangle,
    );
    let mut canvas = vec![0u8; size.saturating_mul(size).saturating_mul(4)];
    let off = (size - art) / 2;
    let stride = size * 4;
    let raw = resized.into_raw();
    for y in 0..art {
        let dst = (y + off) * stride + off * 4;
        let src = y * art * 4;
        canvas[dst..dst + art * 4].copy_from_slice(&raw[src..src + art * 4]);
    }
    Some((canvas, size))
}

/// Chuyển RGBA sang BGRA premultiplied alpha cho `CreateDIBSection` 32bpp trên Win32.
#[allow(dead_code)]
pub fn rgba_to_premultiplied_bgra(rgba: &[u8]) -> Vec<u8> {
    let mut bgra = Vec::with_capacity(rgba.len());
    for px in rgba.as_chunks::<4>().0 {
        let a = px[3] as u32;
        let pm = |c: u8| ((c as u32 * a + 127) / 255) as u8;
        bgra.push(pm(px[2]));
        bgra.push(pm(px[1]));
        bgra.push(pm(px[0]));
        bgra.push(px[3]);
    }
    bgra
}

#[cfg(target_os = "linux")]
mod platform {
    use ksni::TrayMethods;
    use serde_json::json;
    use tracing::warn;

    use super::{
        BADGE_DIRTY, EVENT_TX, MENU_DIRTY, ORDERING, SHARED_TRAY_ALIVE, TRAY_ALIVE, TRAY_ICON_SIZE,
        badge_label, bake_badge, menu_event_is_echo, note_installed, tray_icon_rgba, tray_notify,
        unread_total, window_title,
    };
    use crate::i18n::{Lang, t};
    use crate::system::{EventTx, profiles, single_instance, window_state};

    fn tray_host_socket_path() -> std::path::PathBuf {
        single_instance::ipc_base_dir().join("zalux-r-tray-host.sock")
    }

    fn tray_host_lock_path() -> std::path::PathBuf {
        single_instance::ipc_base_dir().join("zalux-r-tray-host.lock")
    }

    pub fn ping_tray_host() {
        let _ = try_ping_tray_host();
    }

    fn try_ping_tray_host() -> bool {
        use std::io::Write as _;
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let sock = tray_host_socket_path();
        let Ok(mut stream) = UnixStream::connect(&sock) else {
            return false;
        };
        let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
        if stream.write_all(b"REFRESH\n").is_err() {
            return false;
        }
        let _ = stream.flush();
        true
    }

    /// Chiếm khoá tệp kernel `tray-host.lock` (non-blocking) để chỉ duy nhất 1 tiến trình
    /// được phép bind `zalux-r-tray-host.sock` và đăng ký DBus SNI tray — triệt tiêu hoàn toàn
    /// race condition sinh 2 icon tray khi 2 hồ sơ khởi động cùng lúc.
    pub(super) fn try_acquire_tray_host_lock_at(path: &std::path::Path) -> Option<std::fs::File> {
        use std::os::unix::fs::OpenOptionsExt as _;

        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .ok()?;
        match file.try_lock() {
            Ok(()) => Some(file),
            Err(_) => None,
        }
    }

    /// Chờ kernel đánh thức ngay khi tiến trình Tray Host hiện tại nhả `tray-host.lock` (0% CPU/disk polling).
    fn wait_for_tray_host_lock_at(path: std::path::PathBuf) -> Option<std::fs::File> {
        use std::os::unix::fs::OpenOptionsExt as _;

        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .ok()?;
        file.lock().ok()?;
        Some(file)
    }

    /// Giữ đồng thời khoá kernel `tray-host.lock` và đường dẫn socket IPC của Tray Host.
    /// `Drop::drop` xoá socket trước khi `_lock_file` được drop để tiến trình kế tiếp tiếp quản sạch.
    struct TrayHostGuard {
        _lock_file: std::fs::File,
        socket_path: Option<std::path::PathBuf>,
    }

    impl Drop for TrayHostGuard {
        fn drop(&mut self) {
            if let Some(p) = self.socket_path.take() {
                let _ = std::fs::remove_file(p);
            }
        }
    }

    fn bind_tray_host_socket(lock_file: std::fs::File) -> TrayHostGuard {
        use std::io::Read as _;
        use std::os::unix::fs::PermissionsExt as _;
        use std::os::unix::net::UnixListener;
        use std::time::Duration;

        let sock = tray_host_socket_path();
        if sock.exists() {
            let _ = std::fs::remove_file(&sock);
        }
        let Ok(listener) = UnixListener::bind(&sock) else {
            return TrayHostGuard {
                _lock_file: lock_file,
                socket_path: None,
            };
        };
        let _ = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600));
        std::thread::Builder::new()
            .name("zalux-tray-host-ipc".into())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if crate::system::is_quitting() {
                        break;
                    }
                    let Ok(mut stream) = incoming else {
                        continue;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
                    let mut buf = [0u8; 32];
                    let _ = stream.read(&mut buf);
                    BADGE_DIRTY.store(true, ORDERING);
                    MENU_DIRTY.store(true, ORDERING);
                    tray_notify().notify_one();
                }
            })
            .ok();
        TrayHostGuard {
            _lock_file: lock_file,
            socket_path: Some(sock),
        }
    }

    fn rgba_to_argb32(rgba: &[u8]) -> Vec<u8> {
        let mut argb = Vec::with_capacity(rgba.len());
        for px in rgba.as_chunks::<4>().0 {
            argb.push(px[3]);
            argb.push(px[0]);
            argb.push(px[1]);
            argb.push(px[2]);
        }
        argb
    }

    struct ZaluxTray {
        base_rgba: Vec<u8>,
        size: usize,
        unread: i64,
        event_tx: EventTx,
    }

    impl ZaluxTray {
        fn emit(&self, payload: serde_json::Value) {
            if menu_event_is_echo(crate::system::unix_ms()) {
                return;
            }
            if self.event_tx.send(("system-event".to_string(), payload)).is_err() {
                warn!("[shell] event pump đã đóng — bỏ qua system-event");
            }
        }
    }

    impl ksni::Tray for ZaluxTray {
        fn id(&self) -> String {
            "zalux-r".to_string()
        }

        fn title(&self) -> String {
            window_title(self.unread)
        }

        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            let mut rgba = self.base_rgba.clone();
            let lbl = badge_label(self.unread);
            if !lbl.is_empty() {
                bake_badge(&mut rgba, self.size, &lbl);
            }
            vec![ksni::Icon {
                width: self.size as i32,
                height: self.size as i32,
                data: rgba_to_argb32(&rgba),
            }]
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            self.emit(json!({ "action": "show-main" }));
        }

        fn secondary_activate(&mut self, _x: i32, _y: i32) {
            self.emit(json!({ "action": "show-main" }));
        }

        fn watcher_offline(&self, _reason: ksni::OfflineReason) -> bool {
            super::note_tray_unavailable();
            true
        }

        fn watcher_online(&self) {
            TRAY_ALIVE.store(true, ORDERING);
        }

        fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
            use ksni::menu::*;
            let settings = window_state::settings();
            let lang = Lang::from_code(&settings.lang);
            let is_en = lang.is_en();
            let items = profiles::snapshot_profiles(is_en);
            let running_count = items.iter().filter(|p| p.is_running).count().max(1);
            let can_add = items.len() < profiles::MAX_PROFILES;

            let mut account_sub: Vec<ksni::MenuItem<Self>> = Vec::with_capacity(items.len() + 2);
            for item in &items {
                let mut label = if item.is_current {
                    format!("● {}", item.name)
                } else {
                    item.name.clone()
                };
                if item.unread > 0 {
                    label.push_str(&format!(" ({})", badge_label(item.unread)));
                }
                let target_id = item.id.clone();
                account_sub.push(
                    StandardItem {
                        label,
                        activate: Box::new(move |_this: &mut Self| {
                            let id = target_id.clone();
                            std::thread::spawn(move || {
                                if let Err(err) = profiles::activate_or_launch_profile(&id) {
                                    warn!("[tray] mở hồ sơ '{id}' thất bại: {err}");
                                }
                            });
                        }),
                        ..Default::default()
                    }
                    .into(),
                );
            }
            account_sub.push(MenuItem::Separator);
            let add_label = if can_add {
                t(lang, "Thêm tài khoản mới", "Add new account").to_string()
            } else {
                t(
                    lang,
                    "Thêm tài khoản mới (Tối đa 3)",
                    "Add new account (Max 3)",
                )
                .to_string()
            };
            account_sub.push(
                StandardItem {
                    label: add_label,
                    enabled: can_add,
                    activate: Box::new(|_this: &mut Self| {
                        std::thread::spawn(|| {
                            if let Err(err) = profiles::create_and_launch_new_profile() {
                                warn!("[tray] tạo tài khoản mới thất bại: {err}");
                            }
                        });
                    }),
                    ..Default::default()
                }
                .into(),
            );

            let mut menu_items: Vec<ksni::MenuItem<Self>> = vec![
                StandardItem {
                    label: t(lang, "Mở Zalux", "Open Zalux").to_string(),
                    activate: Box::new(|this: &mut Self| {
                        this.emit(json!({ "action": "show-main" }));
                    }),
                    ..Default::default()
                }
                .into(),
                SubMenu {
                    label: t(lang, "Tài khoản", "Accounts").to_string(),
                    submenu: account_sub,
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: t(lang, "Cài đặt", "Settings").to_string(),
                    activate: Box::new(|this: &mut Self| {
                        this.emit(json!({ "action": "open-settings" }));
                    }),
                    ..Default::default()
                }
                .into(),
                MenuItem::Separator,
            ];

            if running_count > 1 {
                menu_items.push(
                    StandardItem {
                        label: t(lang, "Thoát cửa sổ này", "Quit this window").to_string(),
                        activate: Box::new(|this: &mut Self| {
                            crate::system::mark_quitting();
                            this.emit(json!({ "action": "quit" }));
                            std::thread::spawn(|| {
                                std::thread::sleep(std::time::Duration::from_millis(350));
                                std::process::exit(0);
                            });
                        }),
                        ..Default::default()
                    }
                    .into(),
                );
                menu_items.push(
                    StandardItem {
                        label: t(lang, "Thoát tất cả", "Quit all").to_string(),
                        activate: Box::new(|this: &mut Self| {
                            profiles::quit_all_other_profiles();
                            crate::system::mark_quitting();
                            this.emit(json!({ "action": "quit" }));
                            std::thread::spawn(|| {
                                std::thread::sleep(std::time::Duration::from_millis(350));
                                std::process::exit(0);
                            });
                        }),
                        ..Default::default()
                    }
                    .into(),
                );
            } else {
                menu_items.push(
                    StandardItem {
                        label: t(lang, "Thoát", "Quit").to_string(),
                        activate: Box::new(|this: &mut Self| {
                            crate::system::mark_quitting();
                            this.emit(json!({ "action": "quit" }));
                            // Lưới an toàn: trên Wayland khi 0 cửa sổ đang mở, calloop có thể không
                            // thoát ngay sau `cx.quit()`. Chờ ngắn cho App lưu hình học rồi thoát hẳn.
                            std::thread::spawn(|| {
                                std::thread::sleep(std::time::Duration::from_millis(350));
                                std::process::exit(0);
                            });
                        }),
                        ..Default::default()
                    }
                    .into(),
                );
            }
            menu_items
        }
    }

    pub fn install(event_tx: EventTx) {
        let _ = EVENT_TX.set(event_tx.clone());
        let Some((base_rgba, size)) = tray_icon_rgba(TRAY_ICON_SIZE) else {
            return;
        };
        crate::app::tokio_rt().spawn(async move {
            let notify = tray_notify();
            let lock_path = tray_host_lock_path();
            // Bầu chọn 1 Tray Host duy nhất bằng khoá tệp kernel (`tray-host.lock`):
            // - Tiến trình chiếm được `try_lock()` mới được bind `zalux-r-tray-host.sock` và đăng ký SNI tray.
            // - Các tiến trình hồ sơ khác lập tức chuyển sang follower (0 icon trùng) và chờ kernel đánh thức
            //   qua `lock()` khi host thoát — không polling đĩa định kỳ khi nhàn rỗi.
            let mut host_lock = try_acquire_tray_host_lock_at(&lock_path);
            loop {
                if crate::system::is_quitting() {
                    return;
                }
                let Some(lock_file) = host_lock.take() else {
                    SHARED_TRAY_ALIVE.store(true, ORDERING);
                    // Báo cho Tray Host làm mới menu Tài khoản ngay khi hồ sơ phụ vừa mở
                    // (thử lại ngắn vài nhịp nếu host vừa chiếm lock và đang bind socket).
                    for _ in 0..5 {
                        if try_ping_tray_host() {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                    }

                    let lp = lock_path.clone();
                    let mut take_over =
                        tokio::task::spawn_blocking(move || wait_for_tray_host_lock_at(lp));
                    let inherited = loop {
                        tokio::select! {
                            _ = notify.notified() => {
                                if crate::system::is_quitting() {
                                    return;
                                }
                                let _ = BADGE_DIRTY.swap(false, ORDERING);
                                let _ = MENU_DIRTY.swap(false, ORDERING);
                                ping_tray_host();
                            }
                            res = &mut take_over => {
                                break res.ok().flatten();
                            }
                        }
                    };
                    if crate::system::is_quitting() {
                        return;
                    }
                    if inherited.is_some() {
                        host_lock = inherited;
                        continue;
                    }
                    // Fallback hiếm gặp nếu không mở được tệp khoá trên hệ thống đọc-chỉ.
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    host_lock = try_acquire_tray_host_lock_at(&lock_path);
                    continue;
                };

                let _host_guard = bind_tray_host_socket(lock_file);
                SHARED_TRAY_ALIVE.store(false, ORDERING);
                let tray = ZaluxTray {
                    base_rgba: base_rgba.clone(),
                    size,
                    unread: profiles::total_unread_across_profiles(unread_total()),
                    event_tx: event_tx.clone(),
                };
                match tray.spawn().await {
                    Ok(handle) => {
                        TRAY_ALIVE.store(true, ORDERING);
                        note_installed();
                        // Hoàn toàn event-driven: chỉ đọc trạng thái hồ sơ trên đĩa khi có tín hiệu
                        // `BADGE_DIRTY`, `MENU_DIRTY` hoặc IPC `REFRESH` từ hồ sơ khác.
                        loop {
                            notify.notified().await;
                            if crate::system::is_quitting() {
                                break;
                            }
                            let badge_dirty = BADGE_DIRTY.swap(false, ORDERING);
                            let menu_dirty = MENU_DIRTY.swap(false, ORDERING);
                            if badge_dirty || menu_dirty {
                                let u = profiles::total_unread_across_profiles(unread_total());
                                if handle
                                    .update(move |t| {
                                        t.unread = u;
                                    })
                                    .await
                                    .is_none()
                                {
                                    super::note_tray_unavailable();
                                    break;
                                }
                            }
                        }
                        return;
                    }
                    Err(e) => {
                        warn!("[shell] không thể đăng ký DBus SNI tray: {e}");
                        return;
                    }
                }
            }
        });
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use std::ptr;

    use serde_json::json;
    use tracing::warn;
    use windows_sys::Win32::Foundation::{
        CloseHandle, HWND, LPARAM, LRESULT, POINT, WAIT_ABANDONED, WAIT_OBJECT_0, WPARAM,
    };
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
        DeleteObject,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, OpenEventW, ReleaseMutex, SetEvent,
        WaitForSingleObject,
    };
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
        Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DestroyIcon, DestroyMenu, DispatchMessageW, GetCursorPos, GetMessageW, HICON,
        HWND_MESSAGE, ICONINFO, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, MSG, PostMessageW,
        PostQuitMessage, RegisterClassW, SetForegroundWindow, SetTimer, TPM_BOTTOMALIGN,
        TPM_LEFTALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage,
        WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP, WM_TIMER, WM_USER, WNDCLASSW,
    };

    use super::{
        BADGE_DIRTY, EVENT_TX, MENU_DIRTY, ORDERING, SHARED_TRAY_ALIVE, TRAY_ALIVE, badge_label,
        bake_badge, base_icon_rgba, menu_event_is_echo, note_installed,
        rgba_to_premultiplied_bgra, tray_icon_rgba, unread_total, window_title,
    };
    use crate::i18n::{Lang, t};
    use crate::system::{EventTx, profiles, window_state};

    const WM_TRAYICON: u32 = WM_USER + 1;
    const TRAY_UID: u32 = 1;
    const TIMER_SYNC_ID: usize = 1;
    const CMD_SHOW_MAIN: usize = 1001;
    const CMD_SETTINGS: usize = 1002;
    const CMD_QUIT: usize = 1003;
    const CMD_QUIT_ALL: usize = 1004;
    const CMD_PROFILE_BASE: usize = 2000;
    const CMD_ADD_ACCOUNT: usize = 2010;
    const TRAY_HOST_MUTEX: &str = "Local\\ZaluxTrayHostMutex_v1";
    const TRAY_REFRESH_EVENT: &str = "Local\\ZaluxTrayRefreshEvent_v1";

    pub fn ping_tray_host() {
        let name = wide_nul(TRAY_REFRESH_EVENT);
        let ev = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
        if !ev.is_null() {
            unsafe {
                let _ = SetEvent(ev);
                let _ = CloseHandle(ev);
            }
        }
    }

    /// Cỡ icon tray chuẩn của hệ thống theo DPI hiện hành (`SM_CXSMICON` — 16px
    /// logical nhân DPI scale). Cấp đúng cỡ này cho `Shell_NotifyIconW` thay vì
    /// DIB 32px cứng để icon tray không nhìn "to" so với các app khác (#79 follow-up).
    unsafe fn tray_icon_px() -> usize {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSMICON};
        GetSystemMetrics(SM_CXSMICON).max(16) as usize
    }

    fn wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn write_tip(dst: &mut [u16; 128], text: &str) {
        dst.fill(0);
        for (i, u) in text.encode_utf16().take(127).enumerate() {
            dst[i] = u;
        }
    }

    fn emit_action(payload: serde_json::Value) {
        if menu_event_is_echo(crate::system::unix_ms()) {
            return;
        }
        if let Some(tx) = EVENT_TX.get() {
            let _ = tx.send(("system-event".to_string(), payload));
        }
    }

    unsafe fn create_hicon_32(base_rgba: &[u8], unread: i64, size: usize) -> HICON {
        let mut rgba = base_rgba.to_vec();
        let lbl = badge_label(unread);
        if !lbl.is_empty() {
            bake_badge(&mut rgba, size, &lbl);
        }
        hicon_from_rgba(&rgba, size)
    }

    unsafe fn hicon_from_rgba(rgba: &[u8], size: usize) -> HICON {
        let bgra = rgba_to_premultiplied_bgra(rgba);

        let mut bmi: BITMAPINFO = core::mem::zeroed();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: core::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size as i32,
            biHeight: -(size as i32), // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: bgra.len() as u32,
            ..Default::default()
        };

        let mut bits: *mut core::ffi::c_void = ptr::null_mut();
        let hbm_color = CreateDIBSection(
            ptr::null_mut(),
            &bmi,
            DIB_RGB_COLORS,
            &mut bits,
            ptr::null_mut(),
            0,
        );
        if hbm_color.is_null() || bits.is_null() {
            if !hbm_color.is_null() {
                DeleteObject(hbm_color);
            }
            return ptr::null_mut();
        }
        ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, bgra.len());

        let mask_bytes = vec![0u8; (size * size) / 8];
        let hbm_mask = CreateBitmap(
            size as i32,
            size as i32,
            1,
            1,
            mask_bytes.as_ptr() as *const core::ffi::c_void,
        );
        if hbm_mask.is_null() {
            DeleteObject(hbm_color);
            return ptr::null_mut();
        }

        let info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let hicon = CreateIconIndirect(&info);
        DeleteObject(hbm_mask);
        DeleteObject(hbm_color);
        hicon
    }

    // --- Badge số chưa đọc trên taskbar (ITaskbarList3::SetOverlayIcon, #138) ---

    struct MainWindowSearch {
        pid: u32,
        best: HWND,
        best_area: i64,
    }

    unsafe extern "system" fn enum_main_window(hwnd: HWND, lparam: LPARAM) -> i32 {
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetClassNameW, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible,
        };
        let ctx = &mut *(lparam as *mut MainWindowSearch);
        if IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 || pid != ctx.pid {
            return 1;
        }
        let mut buf = [0u16; 32];
        let len = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if len <= 0 {
            return 1;
        }
        let class: Vec<u16> = buf[..len as usize].to_vec();
        let want: Vec<u16> = "Zed::Window".encode_utf16().collect();
        if class != want {
            return 1;
        }
        let mut rect: RECT = core::mem::zeroed();
        if GetWindowRect(hwnd, &mut rect) == 0 {
            return 1;
        }
        let area = (rect.right - rect.left).max(0) as i64 * (rect.bottom - rect.top).max(0) as i64;
        if area > ctx.best_area {
            ctx.best_area = area;
            ctx.best = hwnd;
        }
        1
    }

    /// Cửa sổ GPUI chính của tiến trình này: GPUI không lộ HWND qua API công khai
    /// nên tìm bằng EnumWindows (class `Zed::Window`, visible, diện tích lớn nhất).
    unsafe fn find_main_window_hwnd() -> HWND {
        use windows_sys::Win32::System::Threading::GetCurrentProcessId;
        use windows_sys::Win32::UI::WindowsAndMessaging::EnumWindows;
        let mut ctx = MainWindowSearch {
            pid: GetCurrentProcessId(),
            best: ptr::null_mut(),
            best_area: -1,
        };
        EnumWindows(Some(enum_main_window), &mut ctx as *mut _ as LPARAM);
        ctx.best
    }

    fn init_taskbar_list() -> Option<windows::Win32::UI::Shell::ITaskbarList3> {
        use windows::Win32::System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        };
        use windows::Win32::UI::Shell::ITaskbarList3;
        use windows::core::GUID;
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        const CLSID_TASKBARLIST: GUID = GUID::from_u128(0x56fdf344_fd6d_11d0_958a_006097c9a090);
        let tb: ITaskbarList3 = unsafe {
            CoCreateInstance(&CLSID_TASKBARLIST, None, CLSCTX_INPROC_SERVER).ok()?
        };
        unsafe { tb.HrInit() }.ok()?;
        Some(tb)
    }

    unsafe fn sync_taskbar_overlay(
        taskbar: &Option<windows::Win32::UI::Shell::ITaskbarList3>,
        applied_hwnd: &mut usize,
        applied_label: &mut String,
        cached_icon: &mut HICON,
        total: i64,
    ) {
        let Some(tb) = taskbar else {
            return;
        };
        let hwnd = find_main_window_hwnd();
        if hwnd.is_null() {
            return;
        }
        let lbl = badge_label(total);
        let hwnd_raw = hwnd as usize;
        if *applied_hwnd == hwnd_raw && *applied_label == lbl {
            return;
        }
        if lbl != *applied_label {
            if !cached_icon.is_null() {
                DestroyIcon(*cached_icon);
                *cached_icon = ptr::null_mut();
            }
            if !lbl.is_empty() {
                let rgba = super::bake_overlay_badge(&lbl);
                *cached_icon = hicon_from_rgba(&rgba, 32);
            }
            *applied_label = lbl.clone();
        }
        let hwnd_w = windows::Win32::Foundation::HWND(hwnd);
        if lbl.is_empty() {
            let _ = tb.SetOverlayIcon(
                hwnd_w,
                windows::Win32::UI::WindowsAndMessaging::HICON(ptr::null_mut()),
                windows::core::PCWSTR::null(),
            );
        } else {
            let tip = wide_nul(&lbl);
            let _ = tb.SetOverlayIcon(
                hwnd_w,
                windows::Win32::UI::WindowsAndMessaging::HICON(*cached_icon),
                windows::core::PCWSTR(tip.as_ptr()),
            );
        }
        *applied_hwnd = hwnd_raw;
    }

    unsafe fn show_context_menu(hwnd: HWND) {
        let settings = window_state::settings();
        let lang = Lang::from_code(&settings.lang);
        let is_en = lang.is_en();
        let items = profiles::snapshot_profiles(is_en);
        let running_count = items.iter().filter(|p| p.is_running).count().max(1);
        let can_add = items.len() < profiles::MAX_PROFILES;

        let hmenu = CreatePopupMenu();
        if hmenu.is_null() {
            return;
        }
        let lbl_open = wide_nul(t(lang, "Mở Zalux", "Open Zalux"));
        let lbl_accounts = wide_nul(t(lang, "Tài khoản", "Accounts"));
        let lbl_settings = wide_nul(t(lang, "Cài đặt", "Settings"));

        AppendMenuW(hmenu, MF_STRING, CMD_SHOW_MAIN, lbl_open.as_ptr());

        let hsub = CreatePopupMenu();
        if !hsub.is_null() {
            for (idx, item) in items.iter().enumerate() {
                let mut label = if item.is_current {
                    format!("● {}", item.name)
                } else {
                    item.name.clone()
                };
                if item.unread > 0 {
                    label.push_str(&format!(" ({})", badge_label(item.unread)));
                }
                let w = wide_nul(&label);
                AppendMenuW(hsub, MF_STRING, CMD_PROFILE_BASE + idx, w.as_ptr());
            }
            AppendMenuW(hsub, MF_SEPARATOR, 0, ptr::null());
            let add_lbl = wide_nul(if can_add {
                t(lang, "Thêm tài khoản mới", "Add new account")
            } else {
                t(
                    lang,
                    "Thêm tài khoản mới (Tối đa 3)",
                    "Add new account (Max 3)",
                )
            });
            let flags = if can_add {
                MF_STRING
            } else {
                MF_STRING | MF_GRAYED
            };
            AppendMenuW(hsub, flags, CMD_ADD_ACCOUNT, add_lbl.as_ptr());
            AppendMenuW(hmenu, MF_POPUP, hsub as usize, lbl_accounts.as_ptr());
        }

        AppendMenuW(hmenu, MF_STRING, CMD_SETTINGS, lbl_settings.as_ptr());
        AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());
        if running_count > 1 {
            let lbl_quit_one = wide_nul(t(lang, "Thoát cửa sổ này", "Quit this window"));
            let lbl_quit_all = wide_nul(t(lang, "Thoát tất cả", "Quit all"));
            AppendMenuW(hmenu, MF_STRING, CMD_QUIT, lbl_quit_one.as_ptr());
            AppendMenuW(hmenu, MF_STRING, CMD_QUIT_ALL, lbl_quit_all.as_ptr());
        } else {
            let lbl_quit = wide_nul(t(lang, "Thoát", "Quit"));
            AppendMenuW(hmenu, MF_STRING, CMD_QUIT, lbl_quit.as_ptr());
        }

        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            hmenu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_LEFTALIGN,
            pt.x,
            pt.y,
            0,
            hwnd,
            ptr::null(),
        ) as usize;
        DestroyMenu(hmenu);
        PostMessageW(hwnd, 0, 0, 0);

        match cmd {
            CMD_SHOW_MAIN => emit_action(json!({ "action": "show-main" })),
            CMD_SETTINGS => emit_action(json!({ "action": "open-settings" })),
            CMD_ADD_ACCOUNT => {
                std::thread::spawn(|| {
                    if let Err(err) = profiles::create_and_launch_new_profile() {
                        warn!("[tray] tạo tài khoản mới thất bại: {err}");
                    }
                });
            }
            CMD_QUIT => {
                crate::system::mark_quitting();
                emit_action(json!({ "action": "quit" }));
                std::thread::spawn(|| {
                    std::thread::sleep(std::time::Duration::from_millis(350));
                    std::process::exit(0);
                });
            }
            CMD_QUIT_ALL => {
                profiles::quit_all_other_profiles();
                crate::system::mark_quitting();
                emit_action(json!({ "action": "quit" }));
                std::thread::spawn(|| {
                    std::thread::sleep(std::time::Duration::from_millis(350));
                    std::process::exit(0);
                });
            }
            c if c >= CMD_PROFILE_BASE && c < CMD_PROFILE_BASE + items.len() => {
                let id = items[c - CMD_PROFILE_BASE].id.clone();
                std::thread::spawn(move || {
                    if let Err(err) = profiles::activate_or_launch_profile(&id) {
                        warn!("[tray] mở hồ sơ '{id}' thất bại: {err}");
                    }
                });
            }
            _ => {}
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_TRAYICON => {
                let ev = (lparam as u32) & 0xffff;
                if ev == WM_LBUTTONUP || ev == WM_LBUTTONDBLCLK {
                    emit_action(json!({ "action": "show-main" }));
                } else if ev == WM_RBUTTONUP {
                    show_context_menu(hwnd);
                }
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    pub fn install(event_tx: EventTx) {
        let _ = EVENT_TX.set(event_tx);
        let size = unsafe { tray_icon_px() };
        let Some(base_rgba) = tray_icon_rgba(size).map(|(rgba, _)| rgba) else {
            return;
        };
        let _ = std::thread::Builder::new()
            .name("zalux-win32-tray".into())
            .spawn(move || unsafe {
                // Badge số chưa đọc trên nút taskbar của chính cửa sổ này (#138).
                let taskbar = init_taskbar_list();
                let mut overlay_icon: HICON = ptr::null_mut();
                let mut overlay_hwnd_applied: usize = 0;
                let mut overlay_label_applied = String::new();
                sync_taskbar_overlay(
                    &taskbar,
                    &mut overlay_hwnd_applied,
                    &mut overlay_label_applied,
                    &mut overlay_icon,
                    unread_total(),
                );

                // Bầu chọn 1 Tray Host duy nhất trên Windows: tiến trình chiếm được
                // `Local\ZaluxTrayHostMutex_v1` mới đăng ký `Shell_NotifyIconW`.
                // Các cửa sổ hồ sơ phụ chờ mutex và tự tiếp quản nếu host thoát.
                let host_mutex_name = wide_nul(TRAY_HOST_MUTEX);
                let host_mutex = CreateMutexW(ptr::null(), 0, host_mutex_name.as_ptr());
                let refresh_name = wide_nul(TRAY_REFRESH_EVENT);
                let refresh_ev = CreateEventW(ptr::null(), 0, 0, refresh_name.as_ptr());
                let mut owns_mutex = false;
                if !host_mutex.is_null() {
                    loop {
                        if crate::system::is_quitting() {
                            CloseHandle(host_mutex);
                            if !refresh_ev.is_null() {
                                CloseHandle(refresh_ev);
                            }
                            if !overlay_icon.is_null() {
                                DestroyIcon(overlay_icon);
                            }
                            return;
                        }
                        let r = WaitForSingleObject(host_mutex, 400);
                        if r == WAIT_OBJECT_0 || r == WAIT_ABANDONED {
                            owns_mutex = true;
                            SHARED_TRAY_ALIVE.store(false, ORDERING);
                            break;
                        }
                        SHARED_TRAY_ALIVE.store(true, ORDERING);
                        let local_u = unread_total();
                        sync_taskbar_overlay(
                            &taskbar,
                            &mut overlay_hwnd_applied,
                            &mut overlay_label_applied,
                            &mut overlay_icon,
                            local_u,
                        );
                        if BADGE_DIRTY.swap(false, ORDERING) || MENU_DIRTY.swap(false, ORDERING) {
                            ping_tray_host();
                        }
                    }
                }

                let hinst = GetModuleHandleW(ptr::null());
                let class_name = wide_nul("ZaluxTrayMessageWindow");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(wnd_proc),
                    hInstance: hinst,
                    lpszClassName: class_name.as_ptr(),
                    ..Default::default()
                };
                RegisterClassW(&wc);

                let hwnd = CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    class_name.as_ptr(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    ptr::null_mut(),
                    hinst,
                    ptr::null(),
                );
                if hwnd.is_null() {
                    warn!("[shell] không tạo được cửa sổ ẩn Win32 tray");
                    if owns_mutex {
                        ReleaseMutex(host_mutex);
                    }
                    if !host_mutex.is_null() {
                        CloseHandle(host_mutex);
                    }
                    if !refresh_ev.is_null() {
                        CloseHandle(refresh_ev);
                    }
                    if !overlay_icon.is_null() {
                        DestroyIcon(overlay_icon);
                    }
                    return;
                }

                let mut current_unread = profiles::total_unread_across_profiles(unread_total());
                let mut current_icon = create_hicon_32(&base_rgba, current_unread, size);
                let mut nid: NOTIFYICONDATAW = core::mem::zeroed();
                nid.cbSize = core::mem::size_of::<NOTIFYICONDATAW>() as u32;
                nid.hWnd = hwnd;
                nid.uID = TRAY_UID;
                nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
                nid.uCallbackMessage = WM_TRAYICON;
                nid.hIcon = current_icon;
                write_tip(&mut nid.szTip, &window_title(current_unread));

                if Shell_NotifyIconW(NIM_ADD, &nid) == 0 {
                    if !current_icon.is_null() {
                        DestroyIcon(current_icon);
                    }
                    if owns_mutex {
                        ReleaseMutex(host_mutex);
                    }
                    if !host_mutex.is_null() {
                        CloseHandle(host_mutex);
                    }
                    if !refresh_ev.is_null() {
                        CloseHandle(refresh_ev);
                    }
                    if !overlay_icon.is_null() {
                        DestroyIcon(overlay_icon);
                    }
                    warn!("[shell] không thể đăng ký Win32 Shell_NotifyIconW");
                    return;
                }

                BADGE_DIRTY.store(false, ORDERING);
                TRAY_ALIVE.store(true, ORDERING);
                note_installed();
                SetTimer(hwnd, TIMER_SYNC_ID, 350, None);

                let mut msg: MSG = core::mem::zeroed();
                while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                    if msg.message == WM_TIMER && msg.wParam == TIMER_SYNC_ID {
                        if crate::system::is_quitting() {
                            break;
                        }
                        let badge_dirty = BADGE_DIRTY.swap(false, ORDERING);
                        let _ = MENU_DIRTY.swap(false, ORDERING);
                        let peer_ping = !refresh_ev.is_null()
                            && WaitForSingleObject(refresh_ev, 0) == WAIT_OBJECT_0;
                        if badge_dirty || peer_ping {
                            let local_u = unread_total();
                            sync_taskbar_overlay(
                                &taskbar,
                                &mut overlay_hwnd_applied,
                                &mut overlay_label_applied,
                                &mut overlay_icon,
                                local_u,
                            );
                            let next_unread = profiles::total_unread_across_profiles(local_u);
                            if next_unread != current_unread {
                                current_unread = next_unread;
                                let next_icon = create_hicon_32(&base_rgba, current_unread, size);
                                if !next_icon.is_null() {
                                    let prev_icon = current_icon;
                                    current_icon = next_icon;
                                    nid.hIcon = current_icon;
                                    write_tip(&mut nid.szTip, &window_title(current_unread));
                                    Shell_NotifyIconW(NIM_MODIFY, &nid);
                                    if !prev_icon.is_null() {
                                        DestroyIcon(prev_icon);
                                    }
                                }
                            }
                        }
                    }
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                super::note_tray_unavailable();
                Shell_NotifyIconW(NIM_DELETE, &nid);
                if !current_icon.is_null() {
                    DestroyIcon(current_icon);
                }
                if !overlay_icon.is_null() {
                    DestroyIcon(overlay_icon);
                }
                if owns_mutex {
                    ReleaseMutex(host_mutex);
                }
                if !host_mutex.is_null() {
                    CloseHandle(host_mutex);
                }
                if !refresh_ev.is_null() {
                    CloseHandle(refresh_ev);
                }
            });
    }
}

#[cfg(all(not(target_os = "linux"), not(target_os = "windows")))]
mod platform {
    use super::EVENT_TX;
    use crate::system::EventTx;

    pub fn ping_tray_host() {}

    pub fn install(event_tx: EventTx) {
        let _ = EVENT_TX.set(event_tx);
    }
}

pub use platform::install;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badge_label_format() {
        assert_eq!(badge_label(0), "");
        assert_eq!(badge_label(-5), "");
        assert_eq!(badge_label(1), "1");
        assert_eq!(badge_label(99), "99");
        assert_eq!(badge_label(100), "99+");
        assert_eq!(badge_label(i64::MAX), "99+");
    }

    #[test]
    fn window_title_with_badge() {
        assert_eq!(window_title(0), "Zalux");
        assert_eq!(window_title(3), "(3) Zalux");
    }

    fn blank(size: usize) -> Vec<u8> {
        vec![0u8; size * size * 4]
    }

    #[test]
    fn bake_empty_label_is_noop() {
        let mut a = blank(32);
        let b = a.clone();
        bake_badge(&mut a, 32, "");
        assert_eq!(a, b);
    }

    #[test]
    fn bake_draws_pill_and_glyphs() {
        for (size, label) in [(32usize, "5"), (32, "12"), (32, "99+"), (64, "7")] {
            let mut px = blank(size);
            bake_badge(&mut px, size, label);
            let red = px
                .chunks_exact(4)
                .filter(|p| p[3] > 200 && p[0] > 150 && p[1] < 120 && p[2] < 120)
                .count();
            assert!(red > 30, "size={size} label={label}: red={red}");
            let white = px
                .chunks_exact(4)
                .filter(|p| p[0] > 250 && p[1] > 250 && p[2] > 250 && p[3] == 255)
                .count();
            assert!(white > 5, "size={size} label={label}: white={white}");
            let corner = ((size - 2) * size + 2) * 4;
            assert_eq!(&px[corner..corner + 4], &[0, 0, 0, 0]);
            assert_eq!(px.len(), size * size * 4);
        }
    }

    #[test]
    fn bake_rejects_undersized_buffer() {
        let mut tiny = vec![0u8; 16];
        bake_badge(&mut tiny, 32, "9");
        assert!(tiny.iter().all(|&b| b == 0));
    }

    #[test]
    fn bake_layout_all_sizes_not_clipped() {
        fn is_red(p: &[u8]) -> bool {
            p[3] > 200 && p[0] > 180 && p[1] < 120 && p[2] < 120
        }
        for size in [16usize, 32, 48, 64, 128] {
            let scale_px = if size >= 64 { 2 } else { 1 };
            for label in ["1", "12", "99+"] {
                let mut px = blank(size);
                bake_badge(&mut px, size, label);
                assert_eq!(px.len(), size * size * 4);

                let at = |x: usize, y: usize| &px[(y * size + x) * 4..(y * size + x) * 4 + 4];
                for k in 0..size {
                    assert!(!is_red(at(k, 0)), "size={size} label={label}: pill cắt mép trên");
                    assert!(!is_red(at(k, size - 1)), "size={size} label={label}: pill cắt mép dưới");
                    assert!(!is_red(at(0, k)), "size={size} label={label}: pill cắt mép trái");
                    assert!(!is_red(at(size - 1, k)), "size={size} label={label}: pill cắt mép phải");
                }

                let red = px.chunks_exact(4).filter(|p| is_red(p)).count();
                assert!(red * 64 > size * size, "size={size} label={label}: red={red} quá ít");

                let bits: usize = label
                    .chars()
                    .map(|c| {
                        glyph(c)
                            .unwrap()
                            .iter()
                            .map(|r| r.count_ones() as usize)
                            .sum::<usize>()
                    })
                    .sum();
                let white = px
                    .chunks_exact(4)
                    .filter(|p| p[0] > 250 && p[1] > 250 && p[2] > 250 && p[3] == 255)
                    .count();
                let expect = bits * scale_px * scale_px;
                assert!(white >= expect, "size={size} label={label}: white={white} < {expect}");
            }
        }
    }

    #[test]
    fn bake_pill_position_upper_right() {
        for size in [32usize, 64, 128] {
            for label in ["5", "12"] {
                let mut px = blank(size);
                bake_badge(&mut px, size, label);
                let mut sx = 0f64;
                let mut sy = 0f64;
                let mut n = 0f64;
                for (i, p) in px.chunks_exact(4).enumerate() {
                    if p[3] > 200 && p[0] > 180 && p[1] < 120 && p[2] < 120 {
                        sx += (i % size) as f64;
                        sy += (i / size) as f64;
                        n += 1.0;
                    }
                }
                assert!(n > 0.0, "size={size} label={label}: không có pixel đỏ");
                let (mx, my) = (sx / n, sy / n);
                assert!(
                    mx > size as f64 * 0.55 && my < size as f64 * 0.42,
                    "size={size} label={label}: tâm badge ({mx},{my}) lệch khỏi phải-trên"
                );
            }
        }
    }

    #[test]
    fn bake_keeps_base_pixels_outside_badge() {
        for size in [16usize, 32, 48, 64, 128] {
            for label in ["1", "12", "99+"] {
                let mut px = vec![10u8, 20, 30, 255]
                    .into_iter()
                    .cycle()
                    .take(size * size * 4)
                    .collect::<Vec<u8>>();
                bake_badge(&mut px, size, label);
                let corner = ((size - 2) * size + 2) * 4;
                assert_eq!(&px[corner..corner + 4], &[10, 20, 30, 255]);
                assert_eq!(px.len(), size * size * 4);
            }
        }
    }

    #[test]
    fn base_icon_sizes_and_badge_bake() {
        for size in [TRAY_ICON_SIZE, WINDOW_ICON_SIZE, 128] {
            let (rgba, s) = base_icon_rgba(size).expect("decode zalux.png");
            assert_eq!(s, size);
            assert_eq!(rgba.len(), size * size * 4);
            assert!(rgba.chunks_exact(4).any(|p| p[3] > 0));
            let mut baked = rgba;
            bake_badge(&mut baked, size, "5");
            let red = baked
                .chunks_exact(4)
                .filter(|p| p[3] == 255 && p[0] > 180 && p[1] < 120 && p[2] < 120)
                .count();
            assert!(red > 0);
            let bgra = rgba_to_premultiplied_bgra(&baked);
            assert_eq!(bgra.len(), size * size * 4);
        }
    }

    /// Icon tray phải có inset nhẹ (`TRAY_ARTWORK_RATIO`) — góc canvas trong suốt,
    /// vùng artwork canh giữa, đồng bộ chuẩn inset với Dock macOS (#88).
    #[test]
    fn tray_icon_has_centered_inset_artwork() {
        for size in [TRAY_ICON_SIZE, 32, 48] {
            let (rgba, s) = tray_icon_rgba(size).expect("tray icon");
            assert_eq!(s, size);
            assert_eq!(rgba.len(), size * size * 4);
            // Góc canvas trong suốt (inset)
            let corner = 0;
            assert_eq!(rgba[corner..corner + 4], [0, 0, 0, 0]);
            // Trung tâm canvas có artwork
            let center = ((size / 2) * size + size / 2) * 4;
            assert!(rgba[center + 3] > 0);
            // Gần mép đúng vị trí inset không phải artwork (off - 1 px)
            let art = ((size as f32 * super::TRAY_ARTWORK_RATIO).round() as usize).clamp(8, size);
            let off = (size - art) / 2;
            if off > 0 {
                let edge = (off * size + off) * 4; // pixel đầu tiên của vùng artwork
                assert!(rgba[edge + 3] > 0 || rgba[edge..edge + 4] == [0, 0, 0, 0]);
                let before = ((off - 1) * size + off) * 4; // ngay trên artwork
                assert_eq!(rgba[before..before + 4], [0, 0, 0, 0]);
            }
        }
    }

    #[test]
    fn overlay_badge_bakes_disc_and_digits() {
        // Nhãn rỗng -> trong suốt toàn bộ (không badge).
        let empty = bake_overlay_badge("");
        assert_eq!(empty.len(), 32 * 32 * 4);
        assert!(empty.iter().all(|&b| b == 0));
        // Nhãn số: đĩa đỏ lớn, vành trắng mỏng quanh, góc khung trong suốt.
        let buf = bake_overlay_badge("7");
        let reds = buf
            .chunks_exact(4)
            .filter(|p| p[0] == 239 && p[1] == 56 && p[2] == 56)
            .count();
        assert!(reds > 300, "đĩa đỏ phải chiếm phần lớn khung, đếm được {reds}");
        assert_eq!(&buf[0..4], &[0, 0, 0, 0]);
        let ring = (16 * 32 + 0) * 4;
        assert_eq!(
            &buf[ring..ring + 4],
            &[255, 255, 255, 255],
            "vành trắng quanh đĩa đỏ phải hiện"
        );
        let whites = buf
            .chunks_exact(4)
            .filter(|p| p[0] > 200 && p[1] > 200 && p[2] > 200)
            .count();
        assert!(whites > 50, "phải có nét số trắng, đếm được {whites}");
        // "99+" vẫn vừa khung và có nét trắng.
        let buf99 = bake_overlay_badge("99+");
        assert_eq!(buf99.len(), 32 * 32 * 4);
        let whites99 = buf99
            .chunks_exact(4)
            .filter(|p| p[0] > 200 && p[1] > 200 && p[2] > 200)
            .count();
        assert!(whites99 > 20, "nhãn 99+ phải vẽ được nét trắng: {whites99}");
    }

    #[test]
    fn glyphs_cover_all_label_chars() {
        for ch in "0123456789+".chars() {
            assert!(glyph(ch).is_some(), "thiếu glyph {ch}");
        }
        assert!(glyph('x').is_none());
    }

    #[test]
    fn unread_roundtrip_clamps_negative() {
        set_unread(4);
        assert_eq!(unread_total(), 4);
        set_unread(-1);
        assert_eq!(unread_total(), 0);
        set_unread(0);
    }

    #[test]
    fn tray_unavailable_before_install() {
        assert!(!tray_available());
    }

    #[test]
    fn menu_echo_gate_not_armed_before_install() {
        assert!(!menu_event_is_echo(0));
        assert!(!menu_event_is_echo(i64::MAX / 2));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_tray_host_lock_is_exclusive_and_allows_takeover_on_drop() {
        let dir = std::env::temp_dir().join(format!(
            "zalux-tray-lock-test-{}-{}",
            std::process::id(),
            crate::system::unix_ms()
        ));
        let lock_path = dir.join("zalux-r-tray-host.lock");
        let first = platform::try_acquire_tray_host_lock_at(&lock_path)
            .expect("first caller acquires tray-host.lock");
        assert!(
            platform::try_acquire_tray_host_lock_at(&lock_path).is_none(),
            "concurrent second caller must fall back to follower"
        );
        drop(first);
        let second = platform::try_acquire_tray_host_lock_at(&lock_path)
            .expect("second caller can take over immediately after first drops");
        drop(second);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
