//! Tích hợp desktop shell (Linux / đa nền tảng): tray (pure DBus SNI),
//! notification (DBus), dock badge (Unity LauncherEntry), âm thanh, và
//! lưu trữ hình học cửa sổ cho giao diện GPUI thuần Rust.

pub mod appicon;
pub mod auth;
pub mod dock_badge;
pub mod hotkey_probe;
pub mod notification;
pub mod ocr;
pub mod profiles;
pub mod screenshot;
pub mod single_instance;
pub mod sound;
pub mod voice;
pub mod tray;
pub mod webcam_bg;
#[cfg(target_os = "linux")]
pub mod wayland_activation;
pub mod updater;
#[cfg(target_os = "windows")]
pub(crate) mod window_caption;
pub mod window_state;
pub mod zalo_emoji_font;

/// Kênh sự kiện dùng chung của UI (`api::take_events`).
/// Hệ thống gửi `("system-event", payload)` vào kênh này.
pub type EventTx = zalo_app::EventTx;

/// Cờ "đang thoát thật" — phân biệt đóng cửa sổ sang tray vs thoát hẳn app.
static QUITTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn mark_quitting() {
    QUITTING.store(true, std::sync::atomic::Ordering::SeqCst);
    tray::wake_for_quit();
}

pub fn is_quitting() -> bool {
    QUITTING.load(std::sync::atomic::Ordering::SeqCst)
}

pub const QUIT_CONFIRM_WINDOW: std::time::Duration = std::time::Duration::from_secs(2);

static LAST_QUIT_PRESS: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

pub fn quit_press_confirmed(now: std::time::Instant, last_press: &mut Option<std::time::Instant>) -> bool {
    let confirmed = last_press.is_some_and(|prev| now.duration_since(prev) <= QUIT_CONFIRM_WINDOW);
    *last_press = if confirmed { None } else { Some(now) };
    confirmed
}

pub fn register_quit_press() -> bool {
    let mut last_press = LAST_QUIT_PRESS.lock().unwrap_or_else(|e| e.into_inner());
    quit_press_confirmed(std::time::Instant::now(), &mut last_press)
}

// ---------------------------------------------------------------------------
// Gate "mở modal" lúc khởi động
// ---------------------------------------------------------------------------

pub const STARTUP_GRACE_MS: i64 = 1_500;

static BOOT_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

pub(crate) fn unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn note_boot() {
    BOOT_MS.store(unix_ms(), std::sync::atomic::Ordering::SeqCst);
}

pub fn in_startup_grace(boot_ms: i64, now_ms: i64) -> bool {
    if boot_ms <= 0 || now_ms < boot_ms {
        return false;
    }
    now_ms - boot_ms < STARTUP_GRACE_MS
}

pub fn startup_grace_active() -> bool {
    in_startup_grace(BOOT_MS.load(std::sync::atomic::Ordering::SeqCst), unix_ms())
}

const BUNDLED_EMOJI_MAP: &[u8] = include_bytes!("../../ui/assets/emoji-map.json");
const BUNDLED_EMOJI_SPRITE: &[u8] = include_bytes!("../../ui/assets/emoji-sprite.png");
const BUNDLED_EMOJI_EXTRA_MAP: &[u8] = include_bytes!("../../ui/assets/emoji-noto-extra.json");
const BUNDLED_EMOJI_EXTRA_SPRITE: &[u8] = include_bytes!("../../ui/assets/emoji-noto-extra.webp");

/// Tự động giải nén bộ tài nguyên emoji Zalo (`emoji-map.json` + `emoji-sprite.png`) cùng bộ
/// bổ sung Google Noto Color Emoji Unicode 9.0–15.1 (`emoji-noto-extra.json` + `.webp`) vào
/// thư mục dữ liệu ứng dụng (`<data_dir>`) nếu chưa tồn tại.
/// Bảo đảm 100% các bản cài đặt sạch trên Windows (Installer / Portable `.exe`), macOS `.app`
/// và Linux (`.AppImage` / `.deb` / `.rpm`) luôn có đầy đủ Emoji Picker và font màu `sbix`
/// mà không phụ thuộc đường dẫn `CARGO_MANIFEST_DIR` hay thư mục repo gốc.
pub fn ensure_bundled_emoji_assets_in(dir: &std::path::Path) {
    let files: [(&str, &[u8]); 4] = [
        ("emoji-map.json", BUNDLED_EMOJI_MAP),
        ("emoji-sprite.png", BUNDLED_EMOJI_SPRITE),
        ("emoji-noto-extra.json", BUNDLED_EMOJI_EXTRA_MAP),
        ("emoji-noto-extra.webp", BUNDLED_EMOJI_EXTRA_SPRITE),
    ];
    let is_up_to_date = |name: &str, bytes: &[u8]| -> bool {
        dir.join(name)
            .metadata()
            .map(|m| m.is_file() && m.len() == bytes.len() as u64)
            .unwrap_or(false)
    };
    if files.iter().all(|(name, bytes)| is_up_to_date(name, bytes)) {
        return;
    }
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    for (name, bytes) in files {
        if is_up_to_date(name, bytes) {
            continue;
        }
        let target = dir.join(name);
        let tmp = dir.join(format!("{name}.tmp"));
        if std::fs::write(&tmp, bytes).is_ok() && std::fs::rename(&tmp, &target).is_err() {
            // Trên Windows `rename` thất bại nếu tệp đích đã tồn tại (file rỗng/cũ).
            let _ = std::fs::remove_file(&target);
            let _ = std::fs::rename(&tmp, &target);
        }
    }
}

/// Bộ quản lý tích hợp desktop shell thuần Rust.
pub struct SystemManager;

impl SystemManager {
    /// Khởi tạo notification, sounds, emoji assets, desktop entry (appicon) và system tray.
    pub fn install(event_tx: EventTx) {
        notification::ensure_windows_aumid_registered();
        notification::set_event_tx(event_tx.clone());
        sound::prepare(&sound::sounds_dir());
        ensure_bundled_emoji_assets_in(&window_state::shell_data_dir());
        appicon::ensure_installed();
        tray::install(event_tx);
    }

    /// Tổng unread: cập nhật tray icon badge + trạng thái runtime dùng chung + DBus Unity LauncherEntry dock badge.
    pub fn set_unread(total: i64) {
        tray::set_unread(total);
        let clamped = total.max(0);
        crate::app::spawn_bg(async move {
            let _ = tokio::task::spawn_blocking(move || {
                profiles::sync_local_unread_status(clamped);
            })
            .await;
        });
        dock_badge::ensure_publisher();
    }

    pub fn tray_available() -> bool {
        tray::tray_available()
    }

    pub fn update_shell_settings(patch: serde_json::Value) -> window_state::ShellSettings {
        window_state::update_settings(&patch)
    }

    pub fn set_window_focused(focused: bool) {
        tray::set_window_focused(focused);
    }

    /// Lưu hình học cửa sổ GPUI (logical size, vị trí & maximized state) — tự bỏ qua nếu là cửa sổ login.
    pub fn save_window_geometry((width, height, maximized, origin): WindowGeom) {
        if width < 500.0 || height < 560.0 {
            return;
        }
        let state = window_state::WindowState {
            width: width.round().max(500.0) as u32,
            height: height.round().max(560.0) as u32,
            x: origin.0.round() as i32,
            y: origin.1.round() as i32,
            has_position: true,
            scale: 1.0,
            maximized,
        };
        window_state::save_window_state(&window_state::shell_data_dir(), &state);
    }
}

/// Kế hoạch hình học & nền cửa sổ lúc khởi động (đọc < 1ms trước khi mở cửa sổ GPUI).
#[derive(Clone, Debug)]
pub struct StartupWindowPlan {
    pub has_saved_session: bool,
    pub inner_w: f64,
    pub inner_h: f64,
    pub min_w: f64,
    pub min_h: f64,
    pub maximized: bool,
    pub bg_rgba: (u8, u8, u8, u8),
}

pub fn should_start_hidden(start_minimized: bool, has_session: bool, tray_available: bool) -> bool {
    start_minimized && has_session && tray_available
}

pub fn startup_window_plan() -> StartupWindowPlan {
    let dir = window_state::shell_data_dir();
    let has_saved_session = std::fs::read_to_string(dir.join("session.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .map(|v| {
            let uid = v.get("uid").and_then(|x| x.as_str()).unwrap_or("").trim();
            let cookies = v
                .get("cookies")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim();
            let enc = v
                .get("encrypted_secrets")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim();
            !uid.is_empty() && (!cookies.is_empty() || !enc.is_empty())
        })
        .unwrap_or(false);

    let settings = window_state::load_shell_settings(&dir);
    let bg_rgba = if settings.theme == "light" {
        (245, 246, 248, 255)
    } else {
        (7, 10, 16, 255)
    };

    if !has_saved_session {
        return StartupWindowPlan {
            has_saved_session: false,
            inner_w: 400.0,
            inner_h: 640.0,
            min_w: 340.0,
            min_h: 500.0,
            maximized: false,
            bg_rgba,
        };
    }

    let saved = window_state::load_window_state(&dir);
    let (inner_w, inner_h) = if saved.is_chat_layout() {
        let (w, h) = saved.logical_size();
        (w.clamp(500.0, 2560.0), h.clamp(560.0, 1600.0))
    } else {
        (1180.0, 780.0)
    };
    StartupWindowPlan {
        has_saved_session: true,
        inner_w,
        inner_h,
        min_w: 500.0,
        min_h: 560.0,
        maximized: saved.is_chat_layout() && saved.maximized,
        bg_rgba,
    }
}

/// Kích thước cửa sổ chat mong muốn sau khi đăng nhập (từ trạng thái đã lưu hoặc mặc định 1180×780).
pub fn saved_chat_window_size() -> (f64, f64, bool) {
    let dir = window_state::shell_data_dir();
    let saved = window_state::load_window_state(&dir);
    if saved.is_chat_layout() {
        let (w, h) = saved.logical_size();
        (w.clamp(500.0, 2560.0), h.clamp(560.0, 1600.0), saved.maximized)
    } else {
        (1180.0, 780.0, false)
    }
}

/// Hình học cửa sổ: (rộng, cao, đang phóng to, (x, y)), toàn bộ logical.
pub type WindowGeom = (f64, f64, bool, (f64, f64));

/// Hình học cửa sổ lúc chưa phóng to: `window_bounds()` trả về kích thước/vị trí windowed ngay cả khi
/// đang phóng to (khác `viewport_size()` là cả màn hình), nên không ghi đè kích thước windowed.
pub fn window_geometry(window: &gpui::Window) -> WindowGeom {
    let b = window.window_bounds().get_bounds();
    (
        f32::from(b.size.width) as f64,
        f32::from(b.size.height) as f64,
        window.is_maximized(),
        (f32::from(b.origin.x) as f64, f32::from(b.origin.y) as f64),
    )
}

/// Vị trí cửa sổ chat đã lưu lần đóng trước. `None` nếu chưa lưu (state cũ không có vị trí).
pub fn saved_chat_window_origin() -> Option<(f64, f64)> {
    let saved = window_state::load_window_state(&window_state::shell_data_dir());
    (saved.is_chat_layout() && saved.has_position).then(|| saved.logical_position())
}

#[derive(Clone, Debug, Default)]
pub struct IncomingMessage {
    pub thread_id: String,
    pub thread_name: String,
    pub sender: String,
    pub text: String,
    pub is_group: bool,
    pub mine: bool,
    pub muted: bool,
    /// Hội thoại này đang mở trên cửa sổ chính: âm báo bị chặn (trừ khi bật
    /// `notify_when_focused`) để không kêu ngay trong lúc đang trò chuyện (#123).
    pub active_thread: bool,
}

pub fn notify_incoming(msg: IncomingMessage) {
    notification::notify_incoming(msg);
}

#[allow(dead_code)]
pub fn window_focused() -> bool {
    tray::window_focused()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_quit_press_within_window_confirms() {
        let start = std::time::Instant::now();
        let mut last_press = None;
        assert!(!quit_press_confirmed(start, &mut last_press));
        assert!(quit_press_confirmed(start + std::time::Duration::from_secs(1), &mut last_press));
        assert!(last_press.is_none());
    }

    #[test]
    fn quit_press_after_window_does_not_confirm() {
        let start = std::time::Instant::now();
        let mut last_press = None;
        assert!(!quit_press_confirmed(start, &mut last_press));
        let late = start + QUIT_CONFIRM_WINDOW + std::time::Duration::from_millis(1);
        assert!(!quit_press_confirmed(late, &mut last_press));
        assert!(quit_press_confirmed(late + std::time::Duration::from_millis(500), &mut last_press));
    }

    #[test]
    fn hidden_start_requires_opt_in_session_and_tray() {
        for flags in 0..8 {
            assert_eq!(
                should_start_hidden(flags & 1 != 0, flags & 2 != 0, flags & 4 != 0),
                flags == 7
            );
        }
    }

    #[test]
    fn startup_grace_only_when_boot_noted() {
        assert!(!in_startup_grace(0, 100));
        assert!(!in_startup_grace(0, i64::MAX / 2));
        assert!(in_startup_grace(1_000, 1_000 + STARTUP_GRACE_MS - 1));
        assert!(!in_startup_grace(1_000, 1_000 + STARTUP_GRACE_MS));
    }

    #[test]
    fn startup_grace_survives_clock_noise() {
        assert!(!in_startup_grace(2_000, 1_000));
    }

    #[test]
    fn bundled_emoji_assets_extract_cleanly_to_fresh_dir() {
        let dir = std::env::temp_dir().join(format!(
            "zalux-emoji-extract-test-{}-{}",
            std::process::id(),
            unix_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        ensure_bundled_emoji_assets_in(&dir);
        let map = std::fs::read(dir.join("emoji-map.json")).expect("emoji-map.json");
        let sprite = std::fs::read(dir.join("emoji-sprite.png")).expect("emoji-sprite.png");
        let extra_map =
            std::fs::read(dir.join("emoji-noto-extra.json")).expect("emoji-noto-extra.json");
        let extra_sprite =
            std::fs::read(dir.join("emoji-noto-extra.webp")).expect("emoji-noto-extra.webp");
        assert!(map.len() > 10_000);
        assert!(sprite.starts_with(&[0x89, b'P', b'N', b'G']));
        assert!(extra_map.len() > 5_000);
        assert!(extra_sprite.starts_with(b"RIFF"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
