//! Desktop notification qua DBus (`org.freedesktop.Notifications`).
//!
//! notify-rust dùng zbus thuần Rust — **không cần libnotify/notify-send** lúc
//! chạy; desktop không có notification server thì `show()` trả Err và bị
//! tự bỏ qua an toàn khi môi trường thiếu notification daemon. Quy tắc hiển thị:
//!
//! - chỉ bắn cho **tin nhắn đến** (`type == message`, không phải tin mình
//!   gửi), khi **cửa sổ không focus**, honour setting `notifications`;
//! - title = sender → thread name → fallback, cắt 80 ký tự;
//!   body = preview có emoji unicode (Zalo `[...]` → 🙂), cắt 140;
//! - **click → `system-event {action:"open-thread", thread_id}`** vào event
//!   pump của App (tương đương `zalo:event:notification-click`);
//! - dedupe tin trùng (15 s), cooldown 3 s/thread, và **gộp burst ≥5 tin**
//!   thành notification tổng hợp "N tin nhắn mới" (tham chiếu không có lớp
//!   này — bổ sung theo yêu cầu chống spam).

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde_json::json;

use super::window_state::{self, ShellSettings};
use super::{EventTx, IncomingMessage};

#[cfg(target_os = "linux")]
mod fdo;

/// Cửa sổ dedupe: trùng (thread, sender, body) trong khoảng này → bỏ.
pub const DEDUPE_WINDOW_MS: i64 = 15_000;
/// Cooldown mỗi thread giữa 2 notification liên tiếp.
pub const THREAD_COOLDOWN_MS: i64 = 3_000;
/// Số tin tích trong cooldown để buộc phát notification tổng hợp.
pub const BURST_LIMIT: u32 = 5;
/// Khoảng tối thiểu giữa 2 notification tổng hợp của cùng thread.
pub const SUMMARY_MIN_INTERVAL_MS: i64 = 20_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotificationRequest {
    pub title: String,
    pub body: String,
    pub thread_id: String,
    /// ID DBus ổn định (FNV hash thread+body) — server thay notification
    /// cùng id thay vì xếp chồng.
    pub dbus_id: u32,
    /// true = notification tổng hợp "N tin nhắn mới".
    pub is_summary: bool,
}

// ---------------------------------------------------------------------------
// Pure filtering / dedupe — unit-test được, không cần DBus
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct FilterState {
    /// (thread, body-prefix) → last ts cho dedupe trùng lặp.
    seen: HashMap<(String, String), i64>,
    /// thread → (last fire ts, số tin tích từ lần fire gần nhất).
    thread_last_fire: HashMap<String, i64>,
    thread_pending: HashMap<String, u32>,
    /// ts gần nhất của notification **tổng hợp** theo thread.
    thread_summary_fire: HashMap<String, i64>,
}

impl FilterState {
    pub fn decide(
        &mut self,
        cfg: &ShellSettings,
        focused: bool,
        msg: &IncomingMessage,
        now_ms: i64,
    ) -> Option<NotificationRequest> {
        if !cfg.notifications || msg.mine || msg.muted || (focused && !cfg.notify_when_focused) {
            return None;
        }
        let body = notification_body(msg);
        if body.is_empty() && msg.thread_name.is_empty() && msg.sender.is_empty() {
            return None;
        }

        let key = (
            msg.thread_id.clone(),
            body.chars().take(80).collect::<String>(),
        );
        if let Some(&last) = self.seen.get(&key) {
            if now_ms - last < DEDUPE_WINDOW_MS {
                return None; // bản trùng (double push/retry) — bỏ
            }
        }
        self.seen.insert(key, now_ms);
        // Giới hạn bộ nhớ map: dọn mục quá cũ.
        if self.seen.len() > 512 {
            self.seen
                .retain(|_, ts| now_ms - *ts < DEDUPE_WINDOW_MS * 4);
        }

        let last_fire = self
            .thread_last_fire
            .get(&msg.thread_id)
            .copied()
            .unwrap_or(i64::MIN / 2);
        let pending = self
            .thread_pending
            .get(&msg.thread_id)
            .copied()
            .unwrap_or(0);
        let since = now_ms.saturating_sub(last_fire);

        let lang = crate::i18n::Lang::from_code(&cfg.lang);

        if since >= THREAD_COOLDOWN_MS {
            self.thread_last_fire.insert(msg.thread_id.clone(), now_ms);
            self.thread_pending.insert(msg.thread_id.clone(), 0);
            let title = notification_title_for(msg, lang);
            let shown_body = if cfg.notify_hide_preview {
                crate::i18n::t(lang, "Bạn có tin nhắn mới", "You have a new message").to_string()
            } else {
                body_or_fallback(&body, lang)
            };
            return Some(NotificationRequest {
                title,
                body: shown_body,
                thread_id: msg.thread_id.clone(),
                dbus_id: dbus_id(&msg.thread_id, &body),
                is_summary: false,
            });
        }

        // Trong cooldown: tích tin; đủ lớn và qua cooldown summary → phát gộp.
        let n = pending + 1;
        self.thread_pending.insert(msg.thread_id.clone(), n);
        let last_summary = self
            .thread_summary_fire
            .get(&msg.thread_id)
            .copied()
            .unwrap_or(i64::MIN / 2);
        if n >= BURST_LIMIT && now_ms - last_summary >= SUMMARY_MIN_INTERVAL_MS {
            self.thread_last_fire.insert(msg.thread_id.clone(), now_ms);
            self.thread_summary_fire
                .insert(msg.thread_id.clone(), now_ms);
            self.thread_pending.insert(msg.thread_id.clone(), 0);
            let title = notification_title_for(msg, lang);
            let summary_body = if lang.is_en() {
                format!("{n} new messages")
            } else {
                format!("{n} tin nhắn mới")
            };
            return Some(NotificationRequest {
                title,
                body: summary_body,
                thread_id: msg.thread_id.clone(),
                dbus_id: dbus_id(&msg.thread_id, "summary"),
                is_summary: true,
            });
        }
        None
    }
}

fn body_or_fallback(body: &str, lang: crate::i18n::Lang) -> String {
    if body.trim().is_empty() {
        crate::i18n::t(lang, "(tin nhắn mới)", "(new message)").to_string()
    } else {
        body.to_string()
    }
}

fn is_raw_sender_id(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return true;
    }
    (t.len() == 32 && t.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()))
        || (t.len() >= 8 && t.bytes().all(|b| b.is_ascii_digit()))
}

fn notification_title_for(msg: &IncomingMessage, lang: crate::i18n::Lang) -> String {
    let tname = msg.thread_name.trim();
    let sender = msg.sender.trim();
    let src: String = if msg.is_group {
        // Nhóm: tiêu đề LUÔN mang tiền tố [Nhóm]/[Group] + tên nhóm,
        // KHÔNG BAO GIỜ fallback sang tên cá nhân người gửi như chat 1-1.
        if !tname.is_empty() {
            format!("[{}] {}", crate::i18n::t(lang, "Nhóm", "Group"), tname)
        } else {
            crate::i18n::t(lang, "Tin nhắn nhóm mới", "New group message").to_string()
        }
    } else if !sender.is_empty() && !is_raw_sender_id(sender) {
        sender.to_string()
    } else if !tname.is_empty() {
        tname.to_string()
    } else {
        crate::i18n::t(lang, "Tin nhắn mới", "New message").to_string()
    };
    src.chars().take(80).collect()
}

/// title = tên nhóm (nếu là nhóm) hoặc tên người gửi/hội thoại (1-1); cắt 80.
pub fn notification_title(msg: &IncomingMessage) -> String {
    notification_title_for(msg, crate::i18n::current())
}

/// body = preview đã map emoji (nhóm thêm tiền tố `"{Người gửi}: "`), cắt 140.
pub fn notification_body(msg: &IncomingMessage) -> String {
    let mapped = emoji_preview(&msg.text);
    let trimmed = mapped.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let full = if msg.is_group {
        let sender = msg.sender.trim();
        if !sender.is_empty() && !is_raw_sender_id(sender) {
            format!("{sender}: {trimmed}")
        } else {
            trimmed.to_string()
        }
    } else {
        trimmed.to_string()
    };
    let mut out: String = full.chars().take(140).collect();
    if full.chars().count() > 140 {
        out.push('…');
    }
    out
}

fn dbus_id(thread_id: &str, body: &str) -> u32 {
    fn fnv(s: &str) -> u32 {
        let mut h: u32 = 0x811C_9DC5;
        for b in s.as_bytes() {
            h ^= *b as u32;
            h = h.wrapping_mul(0x0100_0193);
        }
        h
    }
    let id = fnv(thread_id) ^ fnv(body).rotate_left(7);
    if id == 0 {
        1 // id 0 = "auto-assign" phía server, tránh
    } else {
        id
    }
}

/// Map mã smiley Zalo `[...]` sang emoji unicode cho preview notification.
/// Token `[...]` **lạ được giữ nguyên** (nhiều label media của
/// `api::preview_text` như "[Sticker]", "[Ảnh]" mang nghĩa, không phải
/// emoji). Bảng cố ý nhỏ, dẫn xuất từ bộ emoji chuẩn Unicode — không chứa
/// asset độc quyền Zalo.
pub fn emoji_preview(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        let (before, tail) = rest.split_at(open);
        out.push_str(before);
        let Some(close) = tail[1..].find(']') else {
            out.push_str(tail);
            return finish(out);
        };
        let code = &tail[1..close + 1];
        match lookup_emoji(code) {
            Some(emoji) => out.push_str(emoji),
            None => out.push_str(&tail[..close + 2]), // giữ nguyên "[code]"
        }
        rest = &tail[close + 2..];
    }
    out.push_str(rest);
    finish(out)
}

fn finish(s: String) -> String {
    // collapse khoảng trắng thừa do token bị gỡ
    let mut out = String::with_capacity(s.len());
    let mut last_space = false;
    for ch in s.chars() {
        let space = ch.is_whitespace();
        if space && last_space {
            continue;
        }
        last_space = space;
        if space {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn lookup_emoji(code: &str) -> Option<&'static str> {
    EMOJI_MAP.iter().find(|(c, _)| *c == code).map(|(_, e)| *e)
}

/// Bảng `[code]` Zalo → unicode emoji (tên code hay gặp trong chat text;
/// không map được thì token bị gỡ khỏi preview).
pub const EMOJI_MAP: &[(&str, &str)] = &[
    ("smiley", "🙂"),
    ("cheeky", "😳"),
    ("pioneer", "😆"),
    ("laugh", "😄"),
    ("wink", "😉"),
    ("love", "😍"),
    ("kiss", "😘"),
    ("careless", "😌"),
    ("heart", "❤️"),
    ("broken", "💔"),
    ("anger", "😠"),
    ("sad", "😢"),
    ("sweat", "😓"),
    ("cry", "😭"),
    ("shy", "☺️"),
    ("sleepy", "😪"),
    ("shame", "😊"),
    ("tell", "🤭"),
    ("face", "😌"),
    ("gripe", "😑"),
    ("kms", "😂"),
    ("lol", "🤣"),
    ("hi", "👋"),
    ("notme", "🙅"),
    ("ok", "👌"),
    ("no", "👎"),
    ("yes", "👍"),
    ("thumbup", "👍"),
    ("heart_eyes", "😍"),
    ("clap", "👏"),
    ("rose", "🌹"),
    ("fire", "🔥"),
    ("star", "⭐"),
    ("cake", "🎂"),
    ("coffee", "☕"),
    ("beer", "🍺"),
    ("sbs", "🤐"),
    ("groggy", "😵"),
    ("think", "🤔"),
    ("boom", "💥"),
    ("batteries", "🔋"),
    ("silicon", "😬"),
    ("hug", "🤗"),
    ("muscle", "💪"),
    ("pray", "🙏"),
];

// ---------------------------------------------------------------------------
// State + backend (DBus)
// ---------------------------------------------------------------------------

static STATE: OnceLock<Mutex<FilterState>> = OnceLock::new();
static SINK: OnceLock<Mutex<Option<EventTx>>> = OnceLock::new();
static LAST_SOUND_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
const SOUND_DEBOUNCE_MS: i64 = 1_500;

fn state() -> &'static Mutex<FilterState> {
    STATE.get_or_init(|| Mutex::new(FilterState::default()))
}

fn should_play_incoming_sound(
    cfg: &ShellSettings,
    focused: bool,
    msg: &IncomingMessage,
    now: i64,
) -> bool {
    if !cfg.sound || msg.mine || msg.muted {
        return false;
    }
    // Đang trò chuyện ngay trong hội thoại này khi cửa sổ đang focus thì không kêu
    // (trừ khi bật thông báo cả khi cửa sổ đang focus) — #123/#214.
    if focused && msg.active_thread && !cfg.notify_when_focused {
        return false;
    }
    let prev = LAST_SOUND_MS.load(std::sync::atomic::Ordering::Relaxed);
    if prev > 0 && now.saturating_sub(prev) < SOUND_DEBOUNCE_MS {
        return false;
    }
    LAST_SOUND_MS.store(now, std::sync::atomic::Ordering::Relaxed);
    true
}

pub(super) fn set_event_tx(tx: EventTx) {
    if let Ok(mut s) = SINK.get_or_init(|| Mutex::new(None)).lock() {
        *s = Some(tx);
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Điểm gọi từ App khi có `chat-event` type=message. Non-blocking: filter
/// chạy tại chỗ (mutex ngắn), DBus round-trip đẩy sang thread phụ để không
/// nghẽn event pump.
///
/// Âm báo tin nhắn đến: khi bật âm thanh và hội thoại không tắt thông báo, tin nhắn mới
/// phát tiếng (debounce 1.5s chống dội) — trừ tin thuộc đúng hội thoại đang mở trên cửa sổ
/// chính khi chưa bật `notify_when_focused` (#123). Popup desktop tuân thủ `notifications`
/// & `notify_when_focused` theo trạng thái focus cửa sổ như trước.
pub fn notify_incoming(msg: IncomingMessage) {
    let focused = super::tray::window_focused();
    let cfg = window_state::settings();
    let now = now_ms();
    if should_play_incoming_sound(&cfg, focused, &msg, now) {
        super::sound::play_notification_sound();
    }
    let req = {
        let Ok(mut st) = state().lock() else {
            return;
        };
        st.decide(&cfg, focused, &msg, now)
    };
    let Some(req) = req else { return };
    std::thread::spawn(move || show(&req));
}

/// Phát một notification hệ thống + nối callback click → `system-event`.
/// Linux dùng DBus (`zbus` thuần Rust); Windows/macOS dùng API native của `notify-rust`.
#[cfg(target_os = "linux")]
fn show(req: &NotificationRequest) {
    let open_lbl = crate::i18n::tr("Mở hội thoại", "Open chat");
    // Đăng ký cả "default" (click trực tiếp vào body notification) và "open-thread"
    // (nút hành động) để bấm bất kỳ đâu cũng mở hội thoại và nổi Zalux lên trước.
    let notice = fdo::Notice {
        replaces_id: req.dbus_id,
        summary: &req.title,
        body: &req.body,
        actions: &[("default", open_lbl), ("open-thread", open_lbl)],
        category: "im.received",
        critical: false,
        resident: false,
        timeout_ms: -1,
    };
    let _ = fdo::show(&notice, fdo::Target::Thread(req.thread_id.clone()));
}

/// AppUserModelID cố định của Zalux trên Windows (dùng chung cho HKCU registry,
/// shortcut Start Menu Inno Setup và Windows Toast notifications).
#[cfg(target_os = "windows")]
pub const WINDOWS_AUMID: &str = "me.zalux.desktop";

/// Đăng ký AppUserModelID trong HKCU (`Software\Classes\AppUserModelId\me.zalux.desktop`)
/// với `DisplayName = "Zalux"` + `IconUri` trỏ tới `zalux.png` và gọi
/// `SetCurrentProcessExplicitAppUserModelID`. Không cần quyền quản trị, hoạt động cho cả
/// bản cài đặt Setup lẫn bản Portable `.zip`.
#[cfg(target_os = "windows")]
pub fn ensure_windows_aumid_registered() {
    use std::ptr;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_SZ, RegCloseKey, RegCreateKeyExW, RegSetValueExW,
    };
    use windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    let data_dir = super::window_state::shell_data_dir();
    let _ = std::fs::create_dir_all(&data_dir);
    let icon_path = data_dir.join("zalux.png");
    if !icon_path.is_file() {
        let _ = std::fs::write(&icon_path, include_bytes!("../../assets/zalux.png"));
    }

    let subkey = to_wide(&format!(
        "Software\\Classes\\AppUserModelId\\{WINDOWS_AUMID}"
    ));
    let mut hkey: HKEY = ptr::null_mut();
    let rc = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            ptr::null(),
            0,
            KEY_WRITE,
            ptr::null(),
            &mut hkey,
            ptr::null_mut(),
        )
    };
    if rc == 0 && !hkey.is_null() {
        let set_sz = |name: &str, val: &str| {
            let wn = to_wide(name);
            let wv = to_wide(val);
            unsafe {
                let _ = RegSetValueExW(
                    hkey,
                    wn.as_ptr(),
                    0,
                    REG_SZ,
                    wv.as_ptr() as *const u8,
                    (wv.len() * std::mem::size_of::<u16>()) as u32,
                );
            }
        };
        set_sz("DisplayName", "Zalux");
        if let Some(icon_str) = icon_path.to_str() {
            set_sz("IconUri", icon_str);
        }
        unsafe {
            let _ = RegCloseKey(hkey);
        }
    }

    let aumid_w = to_wide(WINDOWS_AUMID);
    unsafe {
        let _ = SetCurrentProcessExplicitAppUserModelID(aumid_w.as_ptr());
    }
}

#[cfg(not(target_os = "windows"))]
pub fn ensure_windows_aumid_registered() {}

#[cfg(target_os = "windows")]
fn show(req: &NotificationRequest) {
    use notify_rust::{Notification, NotificationResponse};
    use tracing::debug;

    let mut n = Notification::new();
    n.app_id(WINDOWS_AUMID)
        .appname("Zalux")
        .summary(&req.title)
        .body(&req.body);

    let thread_id = req.thread_id.clone();
    match n.show() {
        Ok(handle) => {
            let _ = handle.wait_for_response(move |resp: &NotificationResponse| match resp {
                NotificationResponse::Default | NotificationResponse::Action(_) => {
                    super::tray::request_open_thread(thread_id.clone());
                }
                _ => {}
            });
        }
        Err(e) => debug!("[shell] Windows toast lỗi ({e:?}) — bỏ qua"),
    }
}

#[cfg(any(target_os = "macos", test))]
const NOTIFICATION_ID_PREFIX: &str = "zalux:";
#[cfg(any(target_os = "macos", test))]
const NOTIFICATION_ID_SEPARATOR: char = ':';

#[cfg(any(target_os = "macos", test))]
fn notification_identifier(thread_id: &str, dbus_id: u32) -> String {
    format!("{NOTIFICATION_ID_PREFIX}{thread_id}{NOTIFICATION_ID_SEPARATOR}{dbus_id}")
}

#[cfg(any(target_os = "macos", test))]
fn thread_id_from_identifier(identifier: &str) -> Option<&str> {
    let rest = identifier.strip_prefix(NOTIFICATION_ID_PREFIX)?;
    let (thread_id, _) = rest.rsplit_once(NOTIFICATION_ID_SEPARATOR)?;
    // Identifier cuộc gọi đến (`zalux:call:{call_id}`) không chứa thread_id:
    // bấm vào banner cuộc gọi không mở hội thoại nào.
    if thread_id.is_empty() || thread_id == "call" {
        return None;
    }
    Some(thread_id)
}

#[cfg(target_os = "macos")]
mod macos_delegate {
    use block2::DynBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
    use objc2::{define_class, msg_send, AnyThread};
    use objc2_foundation::NSBundle;
    use objc2_user_notifications::{
        UNNotification, UNNotificationPresentationOptions, UNNotificationResponse,
        UNUserNotificationCenter, UNUserNotificationCenterDelegate,
    };
    use std::sync::Once;

    use super::thread_id_from_identifier;

    const PRESENTATION_OPTIONS: UNNotificationPresentationOptions =
        UNNotificationPresentationOptions::Banner
            .union(UNNotificationPresentationOptions::List)
            .union(UNNotificationPresentationOptions::Sound);

    define_class!(
        #[unsafe(super = NSObject)]
        struct NotificationDelegate;

        unsafe impl NSObjectProtocol for NotificationDelegate {}

        unsafe impl UNUserNotificationCenterDelegate for NotificationDelegate {
            #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
            fn will_present(
                &self,
                _center: &UNUserNotificationCenter,
                _notification: &UNNotification,
                completion_handler: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
            ) {
                completion_handler.call((PRESENTATION_OPTIONS,));
            }

            #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
            fn did_receive(
                &self,
                _center: &UNUserNotificationCenter,
                response: &UNNotificationResponse,
                completion_handler: &DynBlock<dyn Fn()>,
            ) {
                let identifier = response.notification().request().identifier().to_string();
                if let Some(thread_id) = thread_id_from_identifier(&identifier) {
                    super::super::tray::request_open_thread(thread_id.to_string());
                }
                completion_handler.call(());
            }
        }
    );

    impl NotificationDelegate {
        fn new() -> Retained<Self> {
            unsafe { msg_send![Self::alloc(), init] }
        }
    }

    pub fn is_bundled() -> bool {
        NSBundle::mainBundle().bundleIdentifier().is_some()
    }

    pub fn install() {
        static INSTALL: Once = Once::new();
        if !is_bundled() {
            return;
        }
        INSTALL.call_once(|| {
            let delegate = NotificationDelegate::new();
            UNUserNotificationCenter::currentNotificationCenter()
                .setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            // Delegate được center giữ dạng weak reference nên phải cố ý giữ sống
            // vĩnh viễn (leak một đối tượng nhỏ) để callback còn hoạt động.
            std::mem::forget(delegate);
        });
    }
}

#[cfg(target_os = "macos")]
pub fn install_delegate() {
    macos_delegate::install();
}

#[cfg(not(target_os = "macos"))]
pub fn install_delegate() {}

#[cfg(target_os = "macos")]
fn show_macos_un(title: &str, body: &str, identifier: &str, with_sound: bool, immediate: bool) {
    if !macos_delegate::is_bundled() {
        show_legacy(title, body);
        return;
    }
    macos_delegate::install();
    use objc2::runtime::Bool;
    use objc2_foundation::{NSError, NSString};
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNMutableNotificationContent, UNNotificationRequest,
        UNNotificationSound, UNTimeIntervalNotificationTrigger, UNUserNotificationCenter,
    };
    use std::sync::OnceLock;
    use tracing::debug;

    static AUTH_REQUESTED: OnceLock<()> = OnceLock::new();
    let center = UNUserNotificationCenter::currentNotificationCenter();

    // Xin quyền thông báo đúng một lần ở lần bắn đầu tiên: hệ thống sẽ hiện hộp hỏi quyền
    // và Zalux xuất hiện trong Settings > Notifications như mọi app khác (#99). Trước đây
    // đường fallback dựa vào notify-rust không đăng ký với Notification Center nên không
    // có banner, không có quyền, không có lối tắt nào cho người dùng cấu hình.
    if AUTH_REQUESTED.get().is_none() {
        let _ = AUTH_REQUESTED.set(());
        let handler = block2::RcBlock::new(|granted: Bool, error: *mut NSError| {
            if granted.as_bool() {
                debug!("[shell] macOS notification authorization granted");
            } else if !error.is_null() {
                debug!("[shell] macOS notification authorization denied: {error:?}");
            }
        });
        center.requestAuthorizationWithOptions_completionHandler(
            UNAuthorizationOptions::Alert
                | UNAuthorizationOptions::Sound
                | UNAuthorizationOptions::Badge,
            &handler,
        );
    }

    let content = UNMutableNotificationContent::new();
    content.setTitle(&NSString::from_str(title));
    content.setBody(&NSString::from_str(body));
    if with_sound {
        content.setSound(Some(&UNNotificationSound::defaultSound()));
    }

    // Thông báo tin nhắn giữ độ trễ 1s như trước; cuộc gọi đến bắn tức thì (trigger None).
    let trigger = if immediate {
        None
    } else {
        Some(UNTimeIntervalNotificationTrigger::triggerWithTimeInterval_repeats(1.0, false))
    };
    let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
        &NSString::from_str(identifier),
        &content,
        trigger.as_deref().map(|v| &**v),
    );
    center.addNotificationRequest_withCompletionHandler(&request, None);
}

#[cfg(target_os = "macos")]
fn show(req: &NotificationRequest) {
    show_macos_un(
        &req.title,
        &req.body,
        &notification_identifier(&req.thread_id, req.dbus_id),
        true,
        false,
    );
}

#[cfg(target_os = "macos")]
static LAST_INCOMING_CALL_NOTIF_ID: Mutex<Option<String>> = Mutex::new(None);

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn show(req: &NotificationRequest) {
    show_legacy(&req.title, &req.body);
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn show_legacy(title: &str, body: &str) {
    let _ = notify_rust::Notification::new()
        .appname("Zalux")
        .summary(title)
        .body(body)
        .show();
}

/// Đưa `system-event open-thread` thẳng vào event pump (bỏ qua raise window)
/// — dùng khi tray poller không tồn tại.
pub(super) fn fallback_open_thread(thread_id: &str) {
    emit_system_event(json!({ "action": "open-thread", "thread_id": thread_id }));
}

fn emit_system_event(payload: serde_json::Value) {
    let Ok(guard) = SINK.get_or_init(|| Mutex::new(None)).lock() else {
        return;
    };
    if let Some(tx) = guard.as_ref() {
        let _ = tx.send(("system-event".to_string(), payload));
    }
}

/// ID cố định cho thông báo cuộc gọi đến (Urgency::Critical nổi trên mọi cửa sổ Wayland/X11).
const INCOMING_CALL_NOTIF_ID: u32 = 0x5A4C_CA11;

/// Id server thực cấp cho thông báo cuộc gọi đến gần nhất (Linux) để đóng đúng banner.
#[cfg(target_os = "linux")]
static LAST_LINUX_CALL_NOTIF_ID: Mutex<Option<u32>> = Mutex::new(None);

/// Hiện thông báo cuộc gọi đến mức `Critical` có nút **Nghe máy** / **Từ chối** trực tiếp
/// mà KHÔNG kéo cửa sổ chat chính lên trước.
pub fn notify_incoming_call(call_id: String, caller: String, video: bool, is_group: bool) {
    #[cfg(target_os = "linux")]
    {
        std::thread::spawn(move || {
            let lang = crate::i18n::current();
            let prefix = if is_group {
                if video {
                    crate::i18n::t(lang, "Cuộc gọi video nhóm đến", "Incoming group video call")
                } else {
                    crate::i18n::t(lang, "Cuộc gọi nhóm đến", "Incoming group call")
                }
            } else if video {
                crate::i18n::t(lang, "Cuộc gọi video đến", "Incoming video call")
            } else {
                crate::i18n::t(lang, "Cuộc gọi thoại đến", "Incoming voice call")
            };
            let title = format!("{prefix} · {caller}");
            let body = crate::i18n::t(
                lang,
                "Bấm Nghe máy hoặc Từ chối trực tiếp tại đây.",
                "Click Answer or Decline directly here.",
            );
            let accept_lbl = crate::i18n::t(lang, "Nghe máy", "Answer");
            let decline_lbl = crate::i18n::t(lang, "Từ chối", "Decline");
            let notice = fdo::Notice {
                replaces_id: INCOMING_CALL_NOTIF_ID,
                summary: &title,
                body,
                actions: &[("accept", accept_lbl), ("decline", decline_lbl)],
                category: "call.incoming",
                critical: true,
                resident: true,
                timeout_ms: 0,
            };
            let shown = fdo::show(&notice, fdo::Target::Call { call_id, is_group });
            if let (Some(id), Ok(mut g)) = (shown, LAST_LINUX_CALL_NOTIF_ID.lock()) {
                *g = Some(id);
            }
        });
    }
    #[cfg(target_os = "macos")]
    {
        // macOS: đi qua UNUserNotificationCenter như thông báo tin nhắn. Đường cũ dùng
        // notify-rust (legacy) bị usernoted từ chối và gây cảnh báo trộn modern/legacy
        // client, nên cuộc gọi đến cũng không hiện được (#99).
        let identifier = format!("zalux:call:{call_id}");
        if let Ok(mut g) = LAST_INCOMING_CALL_NOTIF_ID.lock() {
            *g = Some(identifier.clone());
        }
        std::thread::spawn(move || {
            let lang = crate::i18n::current();
            let prefix = if is_group {
                if video {
                    crate::i18n::t(lang, "Cuộc gọi video nhóm đến", "Incoming group video call")
                } else {
                    crate::i18n::t(lang, "Cuộc gọi nhóm đến", "Incoming group call")
                }
            } else if video {
                crate::i18n::t(lang, "Cuộc gọi video đến", "Incoming video call")
            } else {
                crate::i18n::t(lang, "Cuộc gọi thoại đến", "Incoming voice call")
            };
            let title = format!("{prefix} · {caller}");
            let body = crate::i18n::t(
                lang,
                "Mở cửa sổ cuộc gọi nổi để nghe máy hoặc từ chối.",
                "Open the floating call window to answer or decline.",
            );
            show_macos_un(&title, &body, &identifier, false, true);
        });
    }
    #[cfg(target_os = "windows")]
    {
        std::thread::spawn(move || {
            let lang = crate::i18n::current();
            let prefix = if is_group {
                if video {
                    crate::i18n::t(lang, "Cuộc gọi video nhóm đến", "Incoming group video call")
                } else {
                    crate::i18n::t(lang, "Cuộc gọi nhóm đến", "Incoming group call")
                }
            } else if video {
                crate::i18n::t(lang, "Cuộc gọi video đến", "Incoming video call")
            } else {
                crate::i18n::t(lang, "Cuộc gọi thoại đến", "Incoming voice call")
            };
            let title = format!("{prefix} · {caller}");
            let body = crate::i18n::t(
                lang,
                "Mở cửa sổ cuộc gọi nổi để nghe máy hoặc từ chối.",
                "Open the floating call window to answer or decline.",
            );
            let mut n = notify_rust::Notification::new();
            n.app_id(WINDOWS_AUMID);
            n.appname("Zalux").summary(&title).body(body);
            if let Ok(handle) = n.show() {
                let _ = handle.wait_for_response(|resp: &notify_rust::NotificationResponse| {
                    if matches!(
                        resp,
                        notify_rust::NotificationResponse::Default
                            | notify_rust::NotificationResponse::Action(_)
                    ) {
                        super::tray::request_show_main();
                    }
                });
            }
        });
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = call_id;
        std::thread::spawn(move || {
            let lang = crate::i18n::current();
            let prefix = if is_group {
                if video {
                    crate::i18n::t(lang, "Cuộc gọi video nhóm đến", "Incoming group video call")
                } else {
                    crate::i18n::t(lang, "Cuộc gọi nhóm đến", "Incoming group call")
                }
            } else if video {
                crate::i18n::t(lang, "Cuộc gọi video đến", "Incoming video call")
            } else {
                crate::i18n::t(lang, "Cuộc gọi thoại đến", "Incoming voice call")
            };
            let title = format!("{prefix} · {caller}");
            let body = crate::i18n::t(
                lang,
                "Mở cửa sổ cuộc gọi nổi để nghe máy hoặc từ chối.",
                "Open the floating call window to answer or decline.",
            );
            let _ = notify_rust::Notification::new()
                .appname("Zalux")
                .summary(&title)
                .body(body)
                .show();
        });
    }
}

/// Tự đóng thông báo cuộc gọi đến khi đã nghe máy, từ chối hoặc cuộc gọi kết thúc.
pub fn close_incoming_call_notification() {
    #[cfg(target_os = "linux")]
    {
        std::thread::spawn(|| {
            // Đóng đúng id server đã cấp (server có thể không giữ `replaces_id` mình đề nghị).
            let id = LAST_LINUX_CALL_NOTIF_ID
                .lock()
                .ok()
                .and_then(|mut g| g.take())
                .unwrap_or(INCOMING_CALL_NOTIF_ID);
            fdo::close(id);
        });
    }
    #[cfg(target_os = "macos")]
    {
        let id = LAST_INCOMING_CALL_NOTIF_ID
            .lock()
            .ok()
            .and_then(|mut g| g.take());
        if let Some(id) = id {
            std::thread::spawn(move || {
                use objc2_foundation::{NSArray, NSString};
                use objc2_user_notifications::UNUserNotificationCenter;
                let center = UNUserNotificationCenter::currentNotificationCenter();
                let id_ns = NSString::from_str(&id);
                let ids = NSArray::from_slice(&[&*id_ns]);
                center.removeDeliveredNotificationsWithIdentifiers(&ids);
                center.removePendingNotificationRequestsWithIdentifiers(&ids);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(thread: &str, sender: &str, text: &str) -> IncomingMessage {
        IncomingMessage {
            thread_id: thread.into(),
            thread_name: format!("Tên {thread}"),
            sender: sender.into(),
            text: text.into(),
            is_group: false,
            mine: false,
            muted: false,
            active_thread: false,
        }
    }

    #[test]
    fn group_notification_uses_group_name_as_title_and_prefixes_sender_in_body() {
        let mut st = FilterState::default();
        let gm = IncomingMessage {
            thread_id: "g1".into(),
            thread_name: "Nhóm Cư Dân Phú Đông".into(),
            sender: "Thái Trang".into(),
            text: "Chào mọi người".into(),
            is_group: true,
            mine: false,
            muted: false,
            active_thread: false,
        };
        let req = st
            .decide(&cfg(), false, &gm, 1_000_000)
            .expect("phải bắn notification nhóm");
        assert_eq!(req.title, "[Nhóm] Nhóm Cư Dân Phú Đông");
        assert_eq!(req.body, "Thái Trang: Chào mọi người");

        let mut en_cfg = cfg();
        en_cfg.lang = "en".into();
        let req_en = st
            .decide(&en_cfg, false, &gm, 1_000_000 + DEDUPE_WINDOW_MS + THREAD_COOLDOWN_MS)
            .expect("phải bắn notification nhóm (EN)");
        assert_eq!(req_en.title, "[Group] Nhóm Cư Dân Phú Đông");
        assert_eq!(req_en.body, "Thái Trang: Chào mọi người");
    }

    #[test]
    fn group_notification_without_thread_name_never_falls_back_to_sender() {
        let mut st = FilterState::default();
        let gm = IncomingMessage {
            thread_id: "g2".into(),
            thread_name: String::new(),
            sender: "Thái Trang".into(),
            text: "Alo cả nhà".into(),
            is_group: true,
            mine: false,
            muted: false,
            active_thread: false,
        };
        let req = st
            .decide(&cfg(), false, &gm, 2_000_000)
            .expect("phải bắn notification nhóm ngay cả khi chưa có tên nhóm");
        assert_eq!(req.title, "Tin nhắn nhóm mới");
        assert_ne!(req.title, "Thái Trang");
        assert_eq!(req.body, "Thái Trang: Alo cả nhà");

        let mut en_cfg = cfg();
        en_cfg.lang = "en".into();
        let req_en = st
            .decide(&en_cfg, false, &gm, 2_000_000 + DEDUPE_WINDOW_MS + THREAD_COOLDOWN_MS)
            .expect("phải bắn notification nhóm (EN)");
        assert_eq!(req_en.title, "New group message");
        assert_eq!(req_en.body, "Thái Trang: Alo cả nhà");
    }

    fn cfg() -> ShellSettings {
        ShellSettings::default()
    }

    #[test]
    fn skips_focused_own_muted_and_disabled() {
        let mut st = FilterState::default();
        let now = 1_000_000;
        // focused
        assert!(st
            .decide(&cfg(), true, &msg("a", "Bob", "hi"), now)
            .is_none());
        // mine
        let mut m = msg("a", "Bob", "hi");
        m.mine = true;
        assert!(st.decide(&cfg(), false, &m, now).is_none());
        // muted
        let mut m = msg("a", "Bob", "hi");
        m.muted = true;
        assert!(st.decide(&cfg(), false, &m, now).is_none());
        // notifications off
        let mut c = cfg();
        c.notifications = false;
        assert!(st.decide(&c, false, &msg("a", "Bob", "hi"), now).is_none());
    }

    #[test]
    fn emits_correct_title_and_body() {
        let mut st = FilterState::default();
        let m = msg("t1", "An", "Em ơi, đi ăn [smiley] không?");
        let r = st.decide(&cfg(), false, &m, 1000).unwrap();
        assert_eq!(r.title, "An");
        assert_eq!(r.body, "Em ơi, đi ăn 🙂 không?");
        assert_eq!(r.thread_id, "t1");
        assert!(!r.is_summary);
        // fallback title khi không sender → thread name
        let m2 = msg("t2", "", "abc");
        let r2 = st.decide(&cfg(), false, &m2, 1000).unwrap();
        assert_eq!(r2.title, "Tên t2");
        // body media preview
        let m3 = msg("t3", "B", "[Sticker]");
        let r3 = st.decide(&cfg(), false, &m3, 1000).unwrap();
        assert_eq!(r3.body, "[Sticker]");
    }

    #[test]
    fn truncates_like_reference() {
        let long_body: String = "a".repeat(200);
        let mut st = FilterState::default();
        let r = st
            .decide(&cfg(), false, &msg("t", &"n".repeat(100), &long_body), 0)
            .unwrap();
        assert_eq!(r.title.chars().count(), 80);
        // 140 ký tự + ký tự đàn (…)
        assert_eq!(r.body.chars().count(), 141);
        assert!(r.body.ends_with('…'));
    }

    #[test]
    fn dedupe_identical_within_window() {
        let mut st = FilterState::default();
        let m = msg("t", "A", "trùng nhau");
        assert!(st.decide(&cfg(), false, &m, 0).is_some());
        assert!(st.decide(&cfg(), false, &m, 1_000).is_none()); // dedupe
                                                                // quá cửa sổ dedupe + quá cooldown thread → được phát lại
        assert!(st
            .decide(&cfg(), false, &m, DEDUPE_WINDOW_MS + THREAD_COOLDOWN_MS)
            .is_some());
    }

    #[test]
    fn thread_cooldown_suppresses_fast_burst() {
        let mut st = FilterState::default();
        let r = st
            .decide(&cfg(), false, &msg("t", "A", "tin 1"), 0)
            .is_some();
        assert!(r);
        for i in 2..4u32 {
            let body = format!("tin {i}");
            assert!(
                st.decide(&cfg(), false, &msg("t", "A", &body), 1_000)
                    .is_none(),
                "tin {i} phải bị cooldown 3s chặn"
            );
        }
    }

    #[test]
    fn burst_collapses_into_summary() {
        let mut st = FilterState::default();
        // fire đầu tiên tại ts=0
        assert!(st.decide(&cfg(), false, &msg("t", "A", "m0"), 0).is_some());
        // 4 tin dồn trong cooldown (pending=4)
        for i in 1..BURST_LIMIT {
            let body = format!("m{i}");
            assert!(st
                .decide(&cfg(), false, &msg("t", "A", &body), 400 + 300 * i as i64)
                .is_none());
        }
        // tin thứ 5 (pending=5) → summary "5 tin nhắn mới"
        let r = st
            .decide(&cfg(), false, &msg("t", "A", "m5"), 1_700)
            .unwrap();
        assert!(r.is_summary);
        assert_eq!(r.body, "5 tin nhắn mới");
        // Flood tiếp diễn: pending tích lại tới 5 lần nữa nhưng SUMMARY gate
        // (>=20s) chặn summary thứ hai, cooldown (3s) chưa qua → im lặng.
        for i in 6..11u32 {
            let body = format!("m{i}");
            assert!(
                st.decide(&cfg(), false, &msg("t", "A", &body), 1_800 + 20 * i as i64)
                    .is_none(),
                "m{i} phải bị chặn (cooldown + interval summary)"
            );
        }
        // Hết cooldown, tin mới được phát lại bình thường (không summary).
        let r = st
            .decide(
                &cfg(),
                false,
                &msg("t", "A", "m12"),
                1_700 + THREAD_COOLDOWN_MS,
            )
            .expect("qua cooldown 3s phải phát thường");
        assert!(!r.is_summary);
    }

    #[test]
    fn distinct_threads_do_not_share_cooldown() {
        let mut st = FilterState::default();
        assert!(st.decide(&cfg(), false, &msg("a", "A", "x"), 0).is_some());
        assert!(st.decide(&cfg(), false, &msg("b", "B", "x"), 0).is_some());
    }

    #[test]
    fn emoji_preview_maps_known_keeps_unknown() {
        assert_eq!(emoji_preview("ok [smiley] [thumbup]"), "ok 🙂 👍");
        // token lạ (kể cả label media "[Sticker]") giữ nguyên
        assert_eq!(
            emoji_preview("hello [khongco]world"),
            "hello [khongco]world"
        );
        assert_eq!(emoji_preview("[Sticker]"), "[Sticker]");
        // ngoac mở không đóng → giữ nguyên
        assert_eq!(
            emoji_preview("[ tim kiem khong dong"),
            "[ tim kiem khong dong"
        );
        assert_eq!(emoji_preview("a[b]  b[c]"), "a[b] b[c]");
    }

    #[test]
    fn dbus_id_stable_and_nonzero() {
        let a = dbus_id("thread", "body");
        let b = dbus_id("thread", "body");
        let c = dbus_id("other", "body");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_ne!(dbus_id("", ""), 0);
    }

    #[test]
    fn empty_body_falls_back_to_placeholder() {
        let mut st = FilterState::default();
        let mut m = msg("t", "A", "   ");
        m.text = String::new();
        let r = st.decide(&cfg(), false, &m, 0).unwrap();
        assert_eq!(r.body, "(tin nhắn mới)");
    }

    #[test]
    fn respects_notify_when_focused_and_hide_preview() {
        let mut st = FilterState::default();
        let mut c = cfg();
        c.notify_when_focused = true;
        c.notify_hide_preview = true;
        let r = st
            .decide(&c, true, &msg("t", "Lan", "Mã OTP 123456"), 10_000)
            .expect("notify_when_focused=true phải cho phép bắn khi focus");
        assert_eq!(r.title, "Lan");
        assert_eq!(r.body, "Bạn có tin nhắn mới");
    }

    #[test]
    fn localizes_english_notifications() {
        let mut st = FilterState::default();
        let mut c = cfg();
        c.lang = "en".into();
        c.notify_hide_preview = true;
        let r = st.decide(&c, false, &msg("t", "Lan", "Secret"), 0).unwrap();
        assert_eq!(r.body, "You have a new message");

        c.notify_hide_preview = false;
        let mut empty = msg("t2", "Bob", "");
        empty.text.clear();
        let r2 = st.decide(&c, false, &empty, 0).unwrap();
        assert_eq!(r2.body, "(new message)");

        for i in 1..BURST_LIMIT {
            let body = format!("m{i}");
            assert!(st
                .decide(&c, false, &msg("t2", "Bob", &body), 200 * i as i64)
                .is_none());
        }
        let r3 = st
            .decide(&c, false, &msg("t2", "Bob", "m5"), 1_200)
            .unwrap();
        assert!(r3.is_summary);
        assert_eq!(r3.body, "5 new messages");
    }

    #[test]
    fn incoming_sound_gated_for_active_thread_with_debounce() {
        LAST_SOUND_MS.store(0, std::sync::atomic::Ordering::Relaxed);
        let mut c = cfg();
        c.sound = true;
        c.notify_when_focused = false;
        let m = msg("t1", "Lan", "hi");
        assert!(should_play_incoming_sound(&c, true, &m, 10_000));
        // Trong cửa sổ debounce 1.5s không phát chồng
        assert!(!should_play_incoming_sound(&c, true, &m, 10_800));
        // Sau 1.5s phát lại bình thường
        assert!(should_play_incoming_sound(&c, true, &m, 12_000));
        // Tin của mình hoặc hội thoại mute hoặc tắt sound -> im lặng
        let mut mine = m.clone();
        mine.mine = true;
        assert!(!should_play_incoming_sound(&c, true, &mine, 20_000));
        let mut muted = m.clone();
        muted.muted = true;
        assert!(!should_play_incoming_sound(&c, true, &muted, 20_000));
        c.sound = false;
        assert!(!should_play_incoming_sound(&c, true, &m, 20_000));
        c.sound = true;
        // #123/#214: đang mở đúng hội thoại nhận tin và cửa sổ đang focus -> không kêu
        // khi chưa bật notify_when_focused.
        let mut active_msg = m.clone();
        active_msg.active_thread = true;
        assert!(!should_play_incoming_sound(&c, true, &active_msg, 30_000));
        // Cửa sổ thu nhỏ / mất focus -> vẫn phát âm báo cho hội thoại đang mở.
        assert!(should_play_incoming_sound(&c, false, &active_msg, 32_000));
        // Bật notify_when_focused -> kêu cả khi đang focus hội thoại đang mở.
        c.notify_when_focused = true;
        assert!(should_play_incoming_sound(&c, true, &active_msg, 34_000));
    }
}

#[cfg(test)]
mod notification_identifier_tests {
    use super::{notification_identifier, thread_id_from_identifier};

    #[test]
    fn identifier_round_trips_the_thread_id() {
        let identifier = notification_identifier("g123", 42);
        assert_eq!(thread_id_from_identifier(&identifier), Some("g123"));
    }

    #[test]
    fn thread_id_may_contain_the_separator() {
        let identifier = notification_identifier("group:77", 9);
        assert_eq!(thread_id_from_identifier(&identifier), Some("group:77"));
    }

    #[test]
    fn foreign_or_malformed_identifiers_are_ignored() {
        assert_eq!(thread_id_from_identifier("other:123:4"), None);
        assert_eq!(thread_id_from_identifier("zalux:"), None);
        assert_eq!(thread_id_from_identifier("zalux::5"), None);
        // Identifier cuộc gọi đến không được hiểu thành thread_id "call".
        assert_eq!(thread_id_from_identifier("zalux:call:123"), None);
    }
}
