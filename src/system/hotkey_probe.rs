//! Thăm dò khả dụng phím tắt kiểu ShareX (0 daemon nền, 0 crate mới):
//! - Windows: `RegisterHotKey` + `UnregisterHotKey` (giải phóng ngay sau khi thử).
//! - Linux X11: `x11rb` `GrabKey` + `UnGrabKey` kiểm tra `BadAccess` rồi nhả ngay.
//! - Linux Wayland / macOS: đối chiếu danh sách phím tắt hệ điều hành hay chiếm.
//!
//! Mọi lệnh gọi OS đều đồng bộ — chỉ được chạy từ `tokio::task::spawn_blocking`
//! ngoài luồng UI. Hàm thuần `parse_win32_hotkey` / `is_known_os_reserved_combo`
//! không bị `cfg` để unit test chạy trực tiếp trên Linux CI.

use std::collections::HashMap;

use crate::system::window_state::HotkeyPrefs;

/// Trạng thái khả dụng của một tổ hợp phím tắt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyProbeStatus {
    /// Không phát hiện xung đột (khả dụng).
    Available,
    /// Bị ứng dụng khác hoặc hệ điều hành chiếm giữ toàn cục (Windows RegisterHotKey / X11 GrabKey).
    TakenBySystem,
    /// Có thể trùng phím tắt mặc định hệ điều hành (macOS / Wayland — OS không cho thăm dò app khác).
    LikelyReservedByOs,
    /// Trùng với một phím tắt khác ngay trong Zalux.
    ConflictInternal,
}

// Hằng số Win32 thuần `u32` để parser thuần biên dịch & test được trên mọi OS.
const WIN32_MOD_ALT: u32 = 0x0001;
const WIN32_MOD_CONTROL: u32 = 0x0002;
const WIN32_MOD_SHIFT: u32 = 0x0004;
const WIN32_MOD_NOREPEAT: u32 = 0x4000;

/// Chuyển combo chuẩn hoá (`"mod+alt+s"`, `"mod+,"`, `"alt+f4"`…) sang
/// `(fsModifiers, virtual_key)` của Win32 `RegisterHotKey`.
#[cfg_attr(
    not(any(target_os = "windows", test)),
    allow(dead_code)
)]
pub(crate) fn parse_win32_hotkey(combo: &str) -> Option<(u32, u32)> {
    let normalized = HotkeyPrefs::normalize_combo(combo)?;
    let mut mods = WIN32_MOD_NOREPEAT;
    let mut key_token: Option<&str> = None;
    for token in normalized.split('+') {
        match token {
            "mod" | "ctrl" => mods |= WIN32_MOD_CONTROL,
            "alt" => mods |= WIN32_MOD_ALT,
            "shift" => mods |= WIN32_MOD_SHIFT,
            other => key_token = Some(other),
        }
    }
    let vk = win32_vk(key_token?)?;
    Some((mods, vk))
}

fn win32_vk(key: &str) -> Option<u32> {
    match key {
        "," => Some(0xBC),
        "." => Some(0xBE),
        "/" => Some(0xBF),
        ";" => Some(0xBA),
        "-" => Some(0xBD),
        "=" => Some(0xBB),
        "space" => Some(0x20),
        "tab" => Some(0x09),
        "enter" | "return" => Some(0x0D),
        "backspace" => Some(0x08),
        "delete" => Some(0x2E),
        "escape" | "esc" => Some(0x1B),
        single if single.len() == 1 => {
            let b = single.as_bytes()[0];
            if b.is_ascii_lowercase() {
                Some((b - b'a') as u32 + 0x41)
            } else if b.is_ascii_digit() {
                Some((b - b'0') as u32 + 0x30)
            } else {
                None
            }
        }
        fkey if fkey.starts_with('f') => {
            let n: u32 = fkey[1..].parse().ok()?;
            if (1..=12).contains(&n) {
                Some(0x70 + (n - 1))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Các tổ hợp phím mặc định của hệ điều hành / desktop dễ chiếm phím tắt
/// (dùng cho macOS và Linux Wayland — nơi không thăm dò được app khác).
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", test)),
    allow(dead_code)
)]
pub fn is_known_os_reserved_combo(combo: &str, is_macos: bool) -> bool {
    let Some(normalized) = HotkeyPrefs::normalize_combo(combo) else {
        return false;
    };
    if is_macos {
        matches!(
            normalized.as_str(),
            "mod+shift+3"
                | "mod+shift+4"
                | "mod+shift+5"
                | "mod+space"
                | "mod+tab"
                | "mod+h"
                | "mod+m"
                | "mod+q"
                | "mod+w"
                | "mod+alt+escape"
        )
    } else {
        // Trên Linux/Windows `mod` = Ctrl (không phải Super/Win): tránh gắn nhầm
        // `mod+l` (`Ctrl+L`, phím khoá app mặc định của Zalux) hay `Cmd+Shift+3/4/5` của macOS.
        matches!(
            normalized.as_str(),
            "mod+space" | "mod+tab" | "alt+tab" | "alt+f2"
        )
    }
}

/// Mô tả thân thiện cho tooltip chấm trạng thái (Vi + En).
pub fn probe_tooltip(status: HotkeyProbeStatus, lang: crate::i18n::Lang) -> &'static str {
    use crate::i18n::t;
    match status {
        HotkeyProbeStatus::Available => t(lang, "Phím tắt khả dụng", "Shortcut is available"),
        HotkeyProbeStatus::TakenBySystem => t(
            lang,
            "Đang bị ứng dụng khác (vd Zalo PC) chiếm trên hệ thống — bấm để đổi phím khác",
            "Already claimed by another app on the system — click to rebind",
        ),
        HotkeyProbeStatus::LikelyReservedByOs => t(
            lang,
            "Có thể trùng phím tắt mặc định của hệ điều hành",
            "May conflict with a system shortcut",
        ),
        HotkeyProbeStatus::ConflictInternal => t(
            lang,
            "Trùng với một phím tắt khác trong Zalux",
            "Conflicts with another Zalux shortcut",
        ),
    }
}

/// Thăm dò toàn bộ 9 phím tắt trong `HotkeyPrefs` (chạy đồng bộ trong `spawn_blocking`).
pub fn probe_all_hotkeys(prefs: &HotkeyPrefs) -> HashMap<&'static str, HotkeyProbeStatus> {
    let mut out: HashMap<&'static str, HotkeyProbeStatus> = HashMap::with_capacity(9);
    for (field, combo) in prefs.fields() {
        let status = if prefs.find_conflict(field, combo).is_some() {
            HotkeyProbeStatus::ConflictInternal
        } else {
            probe_combo_os(combo)
        };
        out.insert(field, status);
    }
    out
}

#[cfg(target_os = "linux")]
fn linux_env_present(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.is_empty())
}

#[cfg(target_os = "windows")]
fn probe_combo_os(combo: &str) -> HotkeyProbeStatus {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_HOTKEY_ALREADY_REGISTERED};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};

    const PROBE_HOTKEY_ID: i32 = 0x5A4C;
    let Some((mods, vk)) = parse_win32_hotkey(combo) else {
        return HotkeyProbeStatus::Available;
    };
    unsafe {
        if RegisterHotKey(std::ptr::null_mut(), PROBE_HOTKEY_ID, mods, vk) != 0 {
            // Luôn nhả ngay, không giữ đăng ký sau khi hàm trả về.
            UnregisterHotKey(std::ptr::null_mut(), PROBE_HOTKEY_ID);
            HotkeyProbeStatus::Available
        } else if GetLastError() == ERROR_HOTKEY_ALREADY_REGISTERED {
            HotkeyProbeStatus::TakenBySystem
        } else {
            HotkeyProbeStatus::Available
        }
    }
}

#[cfg(target_os = "linux")]
fn probe_combo_os(combo: &str) -> HotkeyProbeStatus {
    let wayland = linux_env_present("WAYLAND_DISPLAY");
    if wayland || !linux_env_present("DISPLAY") {
        return if is_known_os_reserved_combo(combo, false) {
            HotkeyProbeStatus::LikelyReservedByOs
        } else {
            HotkeyProbeStatus::Available
        };
    }
    match probe_x11_combo(combo) {
        Some(true) => HotkeyProbeStatus::TakenBySystem,
        _ => HotkeyProbeStatus::Available,
    }
}

#[cfg(target_os = "linux")]
fn x11_keysym_for_key(key: &str) -> Option<u32> {
    match key {
        "," => Some(0x2c),
        "." => Some(0x2e),
        "/" => Some(0x2f),
        ";" => Some(0x3b),
        "-" => Some(0x2d),
        "=" => Some(0x3d),
        "space" => Some(0x20),
        "tab" => Some(0xff09),
        "enter" | "return" => Some(0xff0d),
        "backspace" => Some(0xff08),
        "delete" => Some(0xffff),
        "escape" | "esc" => Some(0xff1b),
        single if single.len() == 1 => {
            let b = single.as_bytes()[0];
            if b.is_ascii_lowercase() || b.is_ascii_digit() {
                Some(b as u32)
            } else {
                None
            }
        }
        fkey if fkey.starts_with('f') => {
            let n: u32 = fkey[1..].parse().ok()?;
            if (1..=12).contains(&n) {
                Some(0xffbe + (n - 1))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Thử `GrabKey` trên X11: `Some(true)` nếu `BadAccess` (đã bị client khác chiếm),
/// `Some(false)` nếu grab thành công (và đã `UnGrabKey` ngay), `None` nếu không
/// map được keysym/không kết nối được.
#[cfg(target_os = "linux")]
fn probe_x11_combo(combo: &str) -> Option<bool> {
    use x11rb::connection::Connection as _;
    use x11rb::errors::ReplyError;
    use x11rb::protocol::xproto::{ConnectionExt as _, GrabMode, ModMask};
    use x11rb::protocol::ErrorKind;

    let normalized = HotkeyPrefs::normalize_combo(combo)?;
    let mut mods_bits: u16 = 0;
    let mut key_token: Option<&str> = None;
    for token in normalized.split('+') {
        match token {
            "mod" | "ctrl" => mods_bits |= u16::from(ModMask::CONTROL),
            "alt" => mods_bits |= u16::from(ModMask::M1),
            "shift" => mods_bits |= u16::from(ModMask::SHIFT),
            other => key_token = Some(other),
        }
    }
    let keysym = x11_keysym_for_key(key_token?)?;
    let mods = ModMask::from(mods_bits);

    let (conn, screen_num) = x11rb::connect(None).ok()?;
    let setup = conn.setup();
    let root = setup.roots.get(screen_num)?.root;
    let min_keycode = setup.min_keycode;
    let max_keycode = setup.max_keycode;
    if max_keycode < min_keycode {
        return None;
    }
    let count = max_keycode
        .saturating_sub(min_keycode)
        .saturating_add(1);
    if count == 0 {
        return None;
    }
    let mapping = conn
        .get_keyboard_mapping(min_keycode, count)
        .ok()?
        .reply()
        .ok()?;
    let per_keycode = mapping.keysyms_per_keycode as usize;
    if per_keycode == 0 {
        return None;
    }
    let mut keycode: Option<u8> = None;
    for (idx, &ks) in mapping.keysyms.iter().enumerate() {
        if ks == keysym {
            let kc = min_keycode.saturating_add((idx / per_keycode) as u8);
            if kc <= max_keycode {
                keycode = Some(kc);
                break;
            }
        }
    }
    let keycode = keycode?;

    let cookie = conn
        .grab_key(false, root, mods, keycode, GrabMode::ASYNC, GrabMode::ASYNC)
        .ok()?;
    match cookie.check() {
        Ok(()) => {
            // Nhả grab ngay lập tức và đồng bộ để không bao giờ giữ phím sau khi trả về.
            if let Ok(ungrab) = conn.ungrab_key(keycode, root, mods) {
                let _ = ungrab.check();
            }
            let _ = conn.flush();
            Some(false)
        }
        Err(ReplyError::X11Error(err)) if err.error_kind == ErrorKind::Access => Some(true),
        Err(_) => None,
    }
}

#[cfg(target_os = "macos")]
fn probe_combo_os(combo: &str) -> HotkeyProbeStatus {
    if is_known_os_reserved_combo(combo, true) {
        HotkeyProbeStatus::LikelyReservedByOs
    } else {
        HotkeyProbeStatus::Available
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn probe_combo_os(_combo: &str) -> HotkeyProbeStatus {
    HotkeyProbeStatus::Available
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_win32_hotkey_parses_standard_and_punctuation_combos() {
        assert_eq!(
            parse_win32_hotkey("mod+alt+s"),
            Some((WIN32_MOD_CONTROL | WIN32_MOD_ALT | WIN32_MOD_NOREPEAT, 0x53))
        );
        assert_eq!(
            parse_win32_hotkey("mod+shift+f"),
            Some((WIN32_MOD_CONTROL | WIN32_MOD_SHIFT | WIN32_MOD_NOREPEAT, 0x46))
        );
        assert_eq!(
            parse_win32_hotkey("mod+,"),
            Some((WIN32_MOD_CONTROL | WIN32_MOD_NOREPEAT, 0xBC))
        );
        assert_eq!(
            parse_win32_hotkey("alt+f4"),
            Some((WIN32_MOD_ALT | WIN32_MOD_NOREPEAT, 0x73))
        );
        assert_eq!(
            parse_win32_hotkey("mod+9"),
            Some((WIN32_MOD_CONTROL | WIN32_MOD_NOREPEAT, 0x39))
        );
        assert_eq!(parse_win32_hotkey(""), None);
        assert_eq!(parse_win32_hotkey("not-a-combo"), None);
        assert_eq!(parse_win32_hotkey("mod+unknown_key_xyz"), None);
    }

    #[test]
    fn known_os_reserved_combos_detects_macos_screenshot_shortcuts() {
        assert!(is_known_os_reserved_combo("mod+shift+4", true));
        assert!(is_known_os_reserved_combo("mod+shift+3", true));
        assert!(is_known_os_reserved_combo("mod+shift+5", true));
        assert!(!is_known_os_reserved_combo("mod+alt+s", true));
        assert!(!is_known_os_reserved_combo("mod+l", false));
        assert!(!is_known_os_reserved_combo("mod+alt+s", false));
    }

    #[test]
    fn probe_all_hotkeys_flags_internal_conflict() {
        let mut prefs = HotkeyPrefs::default();
        prefs.find_global = prefs.find_in_chat.clone();
        let results = probe_all_hotkeys(&prefs);
        assert_eq!(
            results.get("find_in_chat").copied(),
            Some(HotkeyProbeStatus::ConflictInternal)
        );
        assert_eq!(
            results.get("find_global").copied(),
            Some(HotkeyProbeStatus::ConflictInternal)
        );
        assert_eq!(results.len(), 9);
    }
}
