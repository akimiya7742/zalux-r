//! Linux: gửi notification qua `org.freedesktop.Notifications` và nhận click trên **một**
//! kết nối DBus dùng chung với **một** `MessageStream` sống suốt process.
//!
//! Vì sao không dùng `notify_rust::NotificationHandle::wait_for_action`:
//! - vòng lặp của nó tạo `MessageStream` mới ở mỗi lần lặp, nên signal đến dồn dập bị
//!   rơi giữa hai lần đăng ký. Server hỗ trợ `activation-token` (spec 1.2: noctalia,
//!   KDE, GNOME…) phát `ActivationToken` rồi `ActionInvoked` liền nhau khi bấm →
//!   `ActionInvoked` bị mất, bấm notification không mở được app;
//! - nó bỏ qua `ActivationToken`, thứ Wayland cần để cho phép nâng cửa sổ lên trước;
//! - mỗi notification giữ một thread + một kết nối DBus chặn tới khi đóng.
//!
//! Ở đây stream được đăng ký match rule **trước** `Notify` đầu tiên và không bao giờ tạo
//! lại; `Notify` đi qua cùng kết nối nên cả server gửi signal unicast về đúng sender
//! (như noctalia) cũng tới được.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use futures_lite::stream::StreamExt;
use tracing::debug;
use zbus::Variant;

const BUS: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const IFACE: &str = "org.freedesktop.Notifications";

/// Giới hạn số notification theo dõi (server không phát `NotificationClosed` cho tin
/// lưu lịch sử vẫn không làm phình bộ nhớ).
const MAX_TRACKED: usize = 256;

/// Đích của một notification khi người dùng bấm.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Target {
    Thread(String),
    Call { call_id: String, is_group: bool },
}

/// Hành động cần làm sau khi người dùng bấm một notification đang theo dõi.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Invoked {
    pub target: Target,
    pub action: String,
    pub activation_token: Option<String>,
}

/// Bảng id DBus → đích + activation token (thuần, unit-test được).
#[derive(Default)]
pub(super) struct Registry {
    entries: HashMap<u32, (Target, Option<String>)>,
    order: VecDeque<u32>,
}

impl Registry {
    pub fn track(&mut self, id: u32, target: Target) {
        if id == 0 {
            return;
        }
        if self.entries.insert(id, (target, None)).is_some() {
            self.order.retain(|x| *x != id);
        }
        self.order.push_back(id);
        while self.order.len() > MAX_TRACKED {
            if let Some(old) = self.order.pop_front() {
                self.entries.remove(&old);
            }
        }
    }

    pub fn on_activation_token(&mut self, id: u32, token: String) {
        if let Some((_, slot)) = self.entries.get_mut(&id) {
            *slot = Some(token);
        }
    }

    /// Một lần bấm tiêu thụ notification: trả đích kèm token rồi bỏ theo dõi.
    /// Action không hợp lệ với `Target` (vd bấm nhầm thân banner cuộc gọi) bị bỏ qua
    /// và KHÔNG xoá entry để các nút Nghe máy / Từ chối vẫn dùng được.
    pub fn on_action(&mut self, id: u32, action: &str) -> Option<Invoked> {
        let (target, _) = self.entries.get(&id)?;
        let valid = match target {
            Target::Thread(_) => matches!(action, "default" | "open-thread"),
            Target::Call { .. } => matches!(action, "accept" | "decline"),
        };
        if !valid {
            return None;
        }
        let (target, activation_token) = self.entries.remove(&id)?;
        self.order.retain(|x| *x != id);
        Some(Invoked {
            target,
            action: action.to_string(),
            activation_token,
        })
    }

    pub fn on_closed(&mut self, id: u32) {
        if self.entries.remove(&id).is_some() {
            self.order.retain(|x| *x != id);
        }
    }
}

fn registry() -> &'static Mutex<Registry> {
    static REG: OnceLock<Mutex<Registry>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(Registry::default()))
}

/// Kết nối session bus dùng chung; lần đầu gọi sẽ đăng ký stream signal và dựng thread nghe.
/// Khi stream đóng (mất bus / daemon restart) slot được dọn về `None` để lần sau tự nối lại.
fn connection() -> Option<zbus::Connection> {
    static CONN: Mutex<Option<zbus::Connection>> = Mutex::new(None);
    let mut guard = CONN.lock().ok()?;
    if let Some(conn) = guard.as_ref() {
        return Some(conn.clone());
    }
    let conn = zbus::block_on(zbus::Connection::session())
        .map_err(|e| debug!("[shell] không mở được session DBus: {e}"))
        .ok()?;
    let stream = zbus::block_on(async {
        let rule = zbus::match_rule::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface(IFACE)
            .path(PATH)
            .build()?;
        zbus::MessageStream::for_match_rule(rule, &conn, None).await
    })
    .map_err(|e| debug!("[shell] không đăng ký được signal notification: {e}"))
    .ok()?;
    std::thread::Builder::new()
        .name("zalux-notify-dbus".into())
        .spawn(move || {
            zbus::block_on(listen(stream));
            if let Ok(mut slot) = CONN.lock() {
                *slot = None;
            }
        })
        .map_err(|e| debug!("[shell] không tạo được thread nghe notification: {e}"))
        .ok()?;
    *guard = Some(conn.clone());
    Some(conn)
}

async fn listen(mut stream: zbus::MessageStream) {
    while let Some(msg) = stream.next().await {
        let Ok(msg) = msg else { continue };
        let header = msg.header();
        let Some(member) = header.member() else { continue };
        let body = msg.body();
        match member.as_str() {
            "ActivationToken" => {
                if let Ok((id, token)) = body.deserialize::<(u32, String)>() {
                    if let Ok(mut reg) = registry().lock() {
                        reg.on_activation_token(id, token);
                    }
                }
            }
            "ActionInvoked" => {
                let Ok((id, action)) = body.deserialize::<(u32, String)>() else {
                    continue;
                };
                let invoked = registry().lock().ok().and_then(|mut r| r.on_action(id, &action));
                if let Some(invoked) = invoked {
                    dispatch(invoked);
                }
            }
            "NotificationClosed" => {
                if let Ok((id, _reason)) = body.deserialize::<(u32, u32)>() {
                    if let Ok(mut reg) = registry().lock() {
                        reg.on_closed(id);
                    }
                }
            }
            _ => {}
        }
    }
    debug!("[shell] stream signal notification đã đóng");
}

fn dispatch(invoked: Invoked) {
    match invoked.target {
        Target::Thread(thread_id) => {
            if !matches!(invoked.action.as_str(), "default" | "open-thread") {
                return;
            }
            if let Some(token) = invoked.activation_token {
                crate::system::wayland_activation::set_pending_token(token);
            }
            // Qua event pump: FocusMainWindow (nâng cửa sổ bằng token) rồi mở hội thoại.
            crate::system::tray::request_open_thread(thread_id);
        }
        Target::Call { call_id, is_group } => {
            let action = match (invoked.action.as_str(), is_group) {
                ("accept", false) => "call-accept",
                ("accept", true) => "group-call-accept",
                ("decline", false) => "call-decline",
                ("decline", true) => "group-call-decline",
                _ => return,
            };
            super::emit_system_event(serde_json::json!({ "action": action, "call_id": call_id }));
        }
    }
}

/// Nội dung một notification gửi qua `Notify`.
pub(super) struct Notice<'a> {
    pub replaces_id: u32,
    pub summary: &'a str,
    pub body: &'a str,
    /// Cặp (key, nhãn). Key `default` = bấm vào thân notification.
    pub actions: &'a [(&'a str, &'a str)],
    pub category: &'a str,
    pub critical: bool,
    pub resident: bool,
    /// `-1` = mặc định của server, `0` = không tự ẩn.
    pub timeout_ms: i32,
}

/// Gửi notification (chặn ngắn — gọi từ thread phụ) và theo dõi click về `target`.
/// Trả id server cấp, `None` khi không có notification server.
pub(super) fn show(notice: &Notice<'_>, target: Target) -> Option<u32> {
    let conn = connection()?;
    let actions: Vec<&str> = notice.actions.iter().flat_map(|(k, l)| [*k, *l]).collect();
    let mut hints: HashMap<&str, Variant<'_>> = HashMap::new();
    hints.insert("category", Variant::from(notice.category));
    hints.insert("desktop-entry", Variant::from("zalux-r"));
    if notice.critical {
        hints.insert("urgency", Variant::U8(2));
    }
    if notice.resident {
        hints.insert("resident", Variant::Bool(true));
    }
    let reply = zbus::block_on(conn.call_method(
        Some(BUS),
        PATH,
        Some(IFACE),
        "Notify",
        &(
            "Zalux",
            notice.replaces_id,
            "",
            notice.summary,
            notice.body,
            actions,
            hints,
            notice.timeout_ms,
        ),
    ))
    .map_err(|e| debug!("[shell] notification DBus lỗi ({e}) — bỏ qua"))
    .ok()?;
    let id: u32 = reply.body().deserialize().ok()?;
    if let Ok(mut reg) = registry().lock() {
        reg.track(id, target);
    }
    Some(id)
}

/// Đóng notification theo id server đã cấp.
pub(super) fn close(id: u32) {
    let Some(conn) = connection() else { return };
    if let Ok(mut reg) = registry().lock() {
        reg.on_closed(id);
    }
    let _ = zbus::block_on(conn.call_method(Some(BUS), PATH, Some(IFACE), "CloseNotification", &(id,)));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread(id: &str) -> Target {
        Target::Thread(id.to_string())
    }

    #[test]
    fn token_then_action_yields_target_with_token_once() {
        let mut reg = Registry::default();
        reg.track(7, thread("t1"));
        reg.on_activation_token(7, "tok".into());
        let got = reg.on_action(7, "default").expect("tracked");
        assert_eq!(got.target, thread("t1"));
        assert_eq!(got.action, "default");
        assert_eq!(got.activation_token.as_deref(), Some("tok"));
        assert_eq!(reg.on_action(7, "default"), None, "một lần bấm chỉ xử lý một lần");
    }

    #[test]
    fn foreign_ids_and_closed_notifications_are_ignored() {
        let mut reg = Registry::default();
        reg.on_activation_token(1, "x".into());
        assert_eq!(reg.on_action(1, "default"), None);
        reg.track(2, thread("t2"));
        reg.on_closed(2);
        assert_eq!(reg.on_action(2, "default"), None);
        reg.track(0, thread("zero"));
        assert_eq!(reg.on_action(0, "default"), None);
    }

    #[test]
    fn replacing_an_id_updates_target_and_clears_stale_token() {
        let mut reg = Registry::default();
        reg.track(5, thread("old"));
        reg.on_activation_token(5, "stale".into());
        reg.track(5, thread("new"));
        let got = reg.on_action(5, "open-thread").expect("tracked");
        assert_eq!(got.target, thread("new"));
        assert_eq!(got.activation_token, None);
    }

    #[test]
    fn call_unknown_action_keeps_entry_for_accept_or_decline() {
        let mut reg = Registry::default();
        let target = Target::Call {
            call_id: "c1".into(),
            is_group: false,
        };
        reg.track(9, target.clone());
        assert_eq!(reg.on_action(9, "default"), None);
        let got = reg.on_action(9, "accept").expect("entry còn nguyên cho nút Nghe máy");
        assert_eq!(
            got,
            Invoked {
                target,
                action: "accept".into(),
                activation_token: None,
            }
        );
    }

    #[test]
    fn tracking_is_bounded() {
        let mut reg = Registry::default();
        for id in 1..=(MAX_TRACKED as u32 + 10) {
            reg.track(id, thread("t"));
        }
        assert_eq!(reg.entries.len(), MAX_TRACKED);
        assert_eq!(reg.on_action(1, "default"), None, "id cũ nhất bị loại");
        assert!(reg.on_action(MAX_TRACKED as u32 + 10, "default").is_some());
    }
}
