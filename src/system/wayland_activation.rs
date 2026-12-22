//! Linux/Wayland: nâng cửa sổ chính lên trước bằng activation token (`xdg_activation_v1`).
//!
//! Wayland không cho app tự giành focus: compositor chỉ nâng cửa sổ khi nhận một token
//! hợp lệ. Bấm vào notification là thao tác của người dùng nên notification server
//! (spec 1.2, capability `activation-token`) phát signal `ActivationToken` kèm token
//! trước `ActionInvoked`. GPUI 0.3.16 chỉ dùng `XDG_ACTIVATION_TOKEN` lúc khởi động và
//! `Window::activate_window()` tự xin token không kèm serial nhấn chuột (compositor từ
//! chối focus), nên module này gửi `xdg_activation_v1.activate(token, wl_surface)` trực
//! tiếp trên chính kết nối `wl_display` của GPUI (qua `raw-window-handle`).
//!
//! Token sống ngắn: lưu tạm tối đa [`TOKEN_TTL`] rồi bỏ để không dùng nhầm về sau.

use std::cell::RefCell;
use std::mem::ManuallyDrop;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_surface::WlSurface};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;

/// Thời gian giữ token chờ cửa sổ dùng (token của compositor thường hết hạn sau vài giây).
pub const TOKEN_TTL: Duration = Duration::from_secs(15);

static PENDING: Mutex<Option<(String, Instant)>> = Mutex::new(None);

/// Ghi nhận token vừa nhận từ notification server (thay token cũ nếu có).
pub fn set_pending_token(token: String) {
    if token.trim().is_empty() {
        return;
    }
    if let Ok(mut g) = PENDING.lock() {
        *g = Some((token, Instant::now()));
    }
}

/// Lấy (và xoá) token đang chờ nếu chưa quá [`TOKEN_TTL`].
pub fn take_pending_token() -> Option<String> {
    let (token, at) = PENDING.lock().ok()?.take()?;
    (at.elapsed() <= TOKEN_TTL).then_some(token)
}

struct Activator {
    conn: Connection,
    queue: EventQueue<ActivationState>,
    activation: XdgActivationV1,
}

thread_local! {
    /// Khởi tạo một lần trên main thread (nơi GPUI sở hữu `wl_display`), dùng lại
    /// cho mọi lần kích hoạt — tránh rò proxy `wl_registry` mỗi lần bấm notification.
    /// `ManuallyDrop`: không hủy event queue lúc thoát, khi GPUI có thể đã đóng `wl_display`.
    static ACTIVATOR: RefCell<Option<ManuallyDrop<Activator>>> = const { RefCell::new(None) };
}

/// Nâng `window` bằng `token`. `false` khi không phải Wayland hoặc compositor không có
/// `xdg_activation_v1` — caller tự rơi về đường mở lại cửa sổ.
pub fn activate(window: &gpui::Window, token: &str) -> bool {
    match activate_inner(window, token) {
        Ok(()) => true,
        Err(e) => {
            tracing::debug!("[shell] xdg-activation không khả dụng: {e}");
            false
        }
    }
}

fn activate_inner(window: &gpui::Window, token: &str) -> Result<(), String> {
    use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};

    let display = match HasDisplayHandle::display_handle(window).map_err(|e| e.to_string())?.as_raw() {
        RawDisplayHandle::Wayland(h) => h.display,
        _ => return Err("không phải phiên Wayland".into()),
    };
    let surface = match HasWindowHandle::window_handle(window).map_err(|e| e.to_string())?.as_raw() {
        RawWindowHandle::Wayland(h) => h.surface,
        _ => return Err("cửa sổ không có wl_surface".into()),
    };

    ACTIVATOR.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            // SAFETY: `display` là `wl_display*` GPUI đang dùng, sống suốt vòng đời app;
            // backend "foreign" không đóng kết nối khi drop.
            let backend = unsafe {
                wayland_backend::client::Backend::from_foreign_display(display.as_ptr().cast())
            };
            let conn = Connection::from_backend(backend);
            let (globals, queue) =
                registry_queue_init::<ActivationState>(&conn).map_err(|e| e.to_string())?;
            let activation: XdgActivationV1 = globals
                .bind(&queue.handle(), 1..=1, ())
                .map_err(|e| e.to_string())?;
            *slot = Some(ManuallyDrop::new(Activator { conn, queue, activation }));
        }
        let act = slot.as_mut().ok_or("activator chưa sẵn sàng")?;

        // SAFETY: `surface` là `wl_surface*` của cửa sổ đang được mượn (`&Window`), còn sống
        // tới hết hàm; `from_ptr` kiểm tra đúng interface trước khi bọc.
        let surface_id = unsafe {
            wayland_backend::client::ObjectId::from_ptr(WlSurface::interface(), surface.as_ptr().cast())
        }
        .map_err(|e| e.to_string())?;
        let surface = WlSurface::from_id(&act.conn, surface_id).map_err(|e| e.to_string())?;
        act.activation.activate(token.to_string(), &surface);
        act.conn.flush().map_err(|e| e.to_string())?;
        // Xả event còn tồn trên hàng đợi riêng (không chặn: chỉ dispatch cái đã có).
        let _ = act.queue.dispatch_pending(&mut ActivationState);
        Ok(())
    })
}

struct ActivationState;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for ActivationState {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<XdgActivationV1, ()> for ActivationState {
    fn event(
        _: &mut Self,
        _: &XdgActivationV1,
        _: <XdgActivationV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Một test duy nhất: PENDING là static dùng chung, tách test sẽ chạy song song và đè nhau.
    #[test]
    fn pending_token_is_taken_once_and_ignores_blank() {
        set_pending_token("   ".into());
        assert_eq!(take_pending_token(), None);

        set_pending_token("tok-1".into());
        set_pending_token("tok-2".into());
        assert_eq!(take_pending_token().as_deref(), Some("tok-2"));
        assert_eq!(take_pending_token(), None);
    }
}
