//! Zalux Rush — Native 120Hz GPU-accelerated Zalo desktop client (GPUI + zalo-core/zalo-app).
#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[allow(dead_code)]
mod api;
#[allow(dead_code)]
mod app;
mod emoji_shortcode;
mod i18n;
mod message_code;
mod reaction;
mod selftest;
#[allow(dead_code)]
mod system;
#[allow(dead_code)]
mod ui;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    App, AppContext, AsyncApp, Bounds, Entity, QuitMode, TitlebarOptions, WindowBounds,
    WindowDecorations, WindowHandle, WindowOptions,
};
use gpui_component::Root;

gpui::actions!(
    zalux,
    [
        AppQuit,
        QuitNow,
        OpenSettings,
        CloseActiveWindow,
        MinimizeActiveWindow,
        ZoomActiveWindow,
        ToggleActiveWindowFullScreen
    ]
);

fn detect_display_hz(cx: &App) -> u32 {
    cx.primary_display()
        .and_then(|d| d.refresh_interval())
        .and_then(|dur| {
            let secs = dur.as_secs_f64();
            if secs > 0.0 {
                Some((1.0 / secs).round().clamp(30.0, 500.0) as u32)
            } else {
                None
            }
        })
        .unwrap_or(120)
}

fn open_main_window(
    store: Entity<app::AppStore>,
    boot_win: &system::StartupWindowPlan,
    icon: Option<Arc<image::RgbaImage>>,
    main_win: Rc<RefCell<Option<WindowHandle<Root>>>>,
    reopening_main: Rc<RefCell<bool>>,
    cx: &mut App,
) {
    *reopening_main.borrow_mut() = true;
    let (logged_in, me_name) = {
        let s = store.read(cx);
        let name = if s.app_lock.locked() { "" } else { s.me.name.trim() };
        (s.logged_in, name.to_string())
    };
    let (w, h, maximized) = if logged_in {
        let (sw, sh, smax) = system::saved_chat_window_size();
        (sw, sh, smax)
    } else {
        (boot_win.inner_w, boot_win.inner_h, boot_win.maximized)
    };
    let win_size = if logged_in || boot_win.has_saved_session {
        ui::zoom::unscaled_window_size(w, h)
    } else {
        ui::zoom::window_size(w, h, cx.primary_display().as_deref())
    };
    let mut bounds = Bounds::centered(None, win_size, cx);
    if logged_in || boot_win.has_saved_session {
        if let Some((x, y)) = system::saved_chat_window_origin() {
            let monitors: Vec<system::window_state::Rect> = cx
                .displays()
                .iter()
                .map(|d| {
                    let b = d.bounds();
                    (
                        f32::from(b.origin.x) as i32,
                        f32::from(b.origin.y) as i32,
                        f32::from(b.size.width) as u32,
                        f32::from(b.size.height) as u32,
                    )
                })
                .collect();
            if system::window_state::position_is_sane(x as i32, y as i32, &monitors) {
                bounds.origin = ui::zoom::unscaled_window_origin(x, y);
            }
        }
    }
    let window_bounds = if maximized && !selftest::is_headless_self_test() {
        WindowBounds::Maximized(bounds)
    } else {
        WindowBounds::Windowed(bounds)
    };
    let initial_title = if logged_in && !me_name.is_empty() {
        format!("Zalux - {me_name}")
    } else {
        "Zalux".to_string()
    };

    let opts = WindowOptions {
        window_bounds: Some(window_bounds),
        titlebar: Some(TitlebarOptions {
            title: Some(initial_title.into()),
            ..Default::default()
        }),
        focus: !selftest::is_headless_self_test(),
        show: !selftest::is_headless_self_test(),
        is_resizable: true,
        is_minimizable: true,
        app_id: Some("zalux-r".to_string()),
        window_min_size: Some(ui::zoom::unscaled_window_size(boot_win.min_w, boot_win.min_h)),
        window_decorations: Some(WindowDecorations::Server),
        icon,
        ..Default::default()
    };

    let store_win = store.clone();
    let open_task = cx.open_window(opts, move |window, cx| {
        let scale = window.scale_factor().round().max(1.0) as i32;
        app::set_display_info(app::DisplayInfo {
            hz: detect_display_hz(cx),
            model: String::new(),
            scale,
            full_hz_unlocked: true,
        });
        system::SystemManager::set_window_focused(window.is_window_active());
        // Lưu lại kích thước & trạng thái phóng to mỗi khi bấm nút X (trước khi thu xuống khay hệ thống)
        // để khi mở lại từ biểu tượng tray luôn khôi phục đúng hình học cửa sổ.
        let store_close = store_win.clone();
        window.on_window_should_close(cx, move |window, cx| {
            if store_close.read(cx).logged_in {
                system::SystemManager::save_window_geometry(system::window_geometry(window));
            }
            true
        });
        let shell = cx.new(|cx| ui::RootShell::new(store_win, window, cx));
        cx.new(|cx| Root::new(shell, window, cx))
    });

    cx.spawn(async move |cx: &mut AsyncApp| match open_task.await {
        Ok(handle) => {
            *main_win.borrow_mut() = Some(handle);
            *reopening_main.borrow_mut() = false;
            cx.update(|cx| {
                cx.activate(true);
                // Mở lại từ notification trên Wayland: dùng activation token của
                // notification server để compositor cho cửa sổ mới nhận focus.
                #[cfg(target_os = "linux")]
                if let Some(token) = system::wayland_activation::take_pending_token() {
                    let _ = handle.update(cx, |_, window, _| {
                        system::wayland_activation::activate(window, &token)
                    });
                }
            });
        }
        Err(err) => {
            *reopening_main.borrow_mut() = false;
            tracing::error!("Không thể mở cửa sổ chính GPUI: {err:?}");
        }
    })
    .detach();
}

#[derive(Default)]
struct LightboxWinSlot {
    handle: Option<WindowHandle<Root>>,
    opening: bool,
}

#[derive(Default)]
struct ScreenshotWinSlot {
    handle: Option<WindowHandle<Root>>,
    opening: bool,
    session_id: u64,
}

/// Mở cửa sổ lightbox riêng (ảnh/video toàn cảnh như Zalo Web) và đồng bộ vòng đời
/// theo `store.lightbox`: mở khi có lightbox, đóng + lưu hình học khi đóng.
fn sync_lightbox_window(
    store: &Entity<app::AppStore>,
    slot: &Rc<RefCell<LightboxWinSlot>>,
    cx: &mut App,
) {
    let open = store.read(cx).lightbox.is_some();
    let (has, opening) = {
        let s = slot.borrow();
        (s.handle.is_some(), s.opening)
    };
    if open {
        if has || opening {
            return;
        }
        // Đánh dấu đang mở trước khi chạm vào store: notify bên dưới có thể gọi lại
        // đồng bộ hàm này, khi đó cổng `opening` ở trên đã chặn mở trùng.
        slot.borrow_mut().opening = true;
        // Cửa sổ chính không được vẽ overlay lightbox dù chỉ 1 khung: bật cờ ngay lập tức.
        if !store.read(cx).lightbox_in_window {
            store.update(cx, |s, cx| {
                s.lightbox_in_window = true;
                cx.notify();
            });
        }
        let saved = api::lightbox_window_bounds()
            .filter(|&(_, _, w, h, _)| w >= 960.0 && h >= 640.0);
        let (mut bounds, maximized) = match saved {
            Some((x, y, w, h, max)) => (
                Bounds::new(
                    ui::zoom::unscaled_window_origin(x as f64, y as f64),
                    ui::zoom::unscaled_window_size(w as f64, h as f64),
                ),
                max,
            ),
            None => (
                Bounds::centered(
                    None,
                    ui::zoom::window_size(1600.0, 980.0, cx.primary_display().as_deref()),
                    cx,
                ),
                false,
            ),
        };
        // Điểm neo ngoài mọi màn hình (đổi máy/màn hình) -> căn giữa lại thay vì mở lạc.
        let on_any_display = cx.displays().iter().any(|d| {
            let b = d.bounds();
            let ox = f32::from(bounds.origin.x);
            let oy = f32::from(bounds.origin.y);
            ox >= f32::from(b.origin.x)
                && ox < f32::from(b.origin.x + b.size.width)
                && oy >= f32::from(b.origin.y)
                && oy < f32::from(b.origin.y + b.size.height)
        });
        if !on_any_display {
            bounds = Bounds::centered(
                None,
                ui::zoom::window_size(1600.0, 980.0, cx.primary_display().as_deref()),
                cx,
            );
        }
        let window_bounds = if maximized {
            WindowBounds::Maximized(bounds)
        } else {
            WindowBounds::Windowed(bounds)
        };
        let opts = WindowOptions {
            window_bounds: Some(window_bounds),
            titlebar: Some(TitlebarOptions {
                title: Some("Zalux".into()),
                ..Default::default()
            }),
            focus: true,
            show: true,
            is_resizable: true,
            is_minimizable: true,
            app_id: Some("zalux-r-lightbox".to_string()),
            window_min_size: Some(ui::zoom::unscaled_window_size(960.0, 640.0)),
            ..Default::default()
        };
        let store_entity = store.clone();
        let slot_open = slot.clone();
        let open_task = cx.open_window(opts, move |window, cx| {
            let store_close = store_entity.clone();
            let slot_close = slot_open.clone();
            window.on_window_should_close(cx, move |window, cx| {
                save_lightbox_bounds(window);
                {
                    let mut s = slot_close.borrow_mut();
                    s.handle = None;
                    s.opening = false;
                }
                // Việc xoá reply/nháp khi đóng do LightboxView tự xử lý qua observer
                // `lightbox -> None` (chỉ khi khung trả lời đang mở trong lightbox);
                // không xoá ở đây để tránh đụng nháp của khung chat chính.
                store_close.update(cx, |s, cx| {
                    s.lightbox = None;
                    s.lightbox_in_window = false;
                    cx.notify();
                });
                true
            });
            let view =
                cx.new(|cx| ui::lightbox::LightboxView::new(store_entity.clone(), window, cx, true));
            cx.new(|cx| Root::new(view, window, cx))
        });
        let slot_spawn = slot.clone();
        let store_flag = store.clone();
        cx.spawn(async move |cx: &mut AsyncApp| match open_task.await {
            Ok(handle) => {
                let still_open = store_flag.update(cx, |s, cx| {
                    if s.lightbox.is_some() {
                        s.lightbox_in_window = true;
                        cx.notify();
                        true
                    } else {
                        s.lightbox_in_window = false;
                        cx.notify();
                        false
                    }
                });
                let mut sl = slot_spawn.borrow_mut();
                sl.opening = false;
                if still_open {
                    sl.handle = Some(handle);
                } else {
                    drop(sl);
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                }
            }
            Err(err) => {
                tracing::error!("Không thể mở cửa sổ lightbox: {err:?}");
                slot_spawn.borrow_mut().opening = false;
                // Đóng luôn state lightbox để observer không tự thử mở lại vô hạn;
                // người dùng bấm lại ảnh sẽ mở lại từ đầu.
                store_flag.update(cx, |s, cx| {
                    s.lightbox = None;
                    s.lightbox_in_window = false;
                    cx.notify();
                });
            }
        })
        .detach();
    } else {
        let handle = {
            let mut s = slot.borrow_mut();
            if !s.opening {
                s.handle.take()
            } else {
                None
            }
        };
        if let Some(h) = handle {
            let _ = h.update(cx, |_, window, _| {
                save_lightbox_bounds(window);
                window.remove_window();
            });
        }
        if store.read(cx).lightbox_in_window {
            store.update(cx, |s, cx| {
                s.lightbox_in_window = false;
                cx.notify();
            });
        }
    }
}

/// Đồng bộ cửa sổ editor chụp màn hình toàn màn hình theo `store.screenshot_session`:
/// mở cửa sổ `zalux-r-screenshot` chứa `ScreenshotEditorView` khi có phiên,
/// đóng cửa sổ khi phiên kết thúc. Đóng cửa sổ (nút X/hệ thống) luôn gọi
/// `close_screenshot_session` để khôi phục cửa sổ chính nếu chụp ẩn Zalux.
fn sync_screenshot_window(
    store: &Entity<app::AppStore>,
    slot: &Rc<RefCell<ScreenshotWinSlot>>,
    cx: &mut App,
) {
    match store.read(cx).screenshot_session.clone() {
        Some(session) => {
            {
                let s = slot.borrow();
                if s.session_id == session.session_id && (s.handle.is_some() || s.opening) {
                    return;
                }
            }
            slot.borrow_mut().opening = true;
            slot.borrow_mut().session_id = session.session_id;
            let display_bounds = session
                .target_display_bounds
                .or_else(|| cx.primary_display().map(|d| d.bounds()))
                .unwrap_or_else(|| {
                    Bounds::centered(None, ui::zoom::unscaled_window_size(1280.0, 720.0), cx)
                });
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Fullscreen(display_bounds)),
                titlebar: None,
                window_decorations: Some(WindowDecorations::Client),
                focus: true,
                show: true,
                is_resizable: false,
                is_minimizable: false,
                display_id: session.target_display_id,
                app_id: Some("zalux-r-screenshot".to_string()),
                ..Default::default()
            };
            let store_entity = store.clone();
            let slot_open = slot.clone();
            let session_open = session.clone();
            let open_task = cx.open_window(opts, move |window, cx| {
                let store_close = store_entity.clone();
                let slot_close = slot_open.clone();
                window.on_window_should_close(cx, move |_window, cx| {
                    {
                        let mut s = slot_close.borrow_mut();
                        s.handle = None;
                        s.opening = false;
                    }
                    app::screenshot_actions::close_screenshot_session(store_close.clone(), cx);
                    true
                });
                let view = cx.new(|cx| {
                    ui::screenshot_editor::ScreenshotEditorView::new(
                        store_entity.clone(),
                        session_open.clone(),
                        window,
                        cx,
                    )
                });
                cx.new(|cx| Root::new(view, window, cx))
            });
            let slot_spawn = slot.clone();
            let store_flag = store.clone();
            let sid = session.session_id;
            cx.spawn(async move |cx: &mut AsyncApp| match open_task.await {
                Ok(handle) => {
                    let still_open =
                        store_flag.update(cx, |s, _cx| {
                            s.screenshot_session
                                .as_ref()
                                .is_some_and(|sess| sess.session_id == sid)
                        });
                    let mut sl = slot_spawn.borrow_mut();
                    sl.opening = false;
                    if still_open {
                        sl.handle = Some(handle);
                        drop(sl);
                        // Hide mode minimized the main window, so Windows' foreground lock would leave this window behind other apps.
                        #[cfg(not(target_os = "linux"))]
                        if handle.update(cx, |_, window, _| window.activate_window()).is_ok() {
                            cx.update(|cx| cx.activate(true));
                        }
                    } else {
                        drop(sl);
                        let _ = handle.update(cx, |_, window, _| window.remove_window());
                    }
                }
                Err(err) => {
                    tracing::error!("Không thể mở cửa sổ editor chụp màn hình: {err:?}");
                    slot_spawn.borrow_mut().opening = false;
                    let store_err = store_flag.clone();
                    cx.update(|cx| {
                        let lang = store_err.read(cx).lang();
                        let msg = if lang.is_en() {
                            "Could not open the screenshot editor."
                        } else {
                            "Không mở được trình chỉnh sửa ảnh chụp."
                        };
                        store_err.update(cx, |s, cx| {
                            s.show_toast(msg.to_string(), true, cx);
                        });
                        app::screenshot_actions::close_screenshot_session(
                            store_err.clone(),
                            cx,
                        );
                    });
                }
            })
            .detach();
        }
        None => {
            let handle = {
                let mut s = slot.borrow_mut();
                if !s.opening {
                    s.handle.take()
                } else {
                    None
                }
            };
            if let Some(h) = handle {
                let _ = h.update(cx, |_, window, _| window.remove_window());
            }
        }
    }
}

fn save_lightbox_bounds(window: &mut gpui::Window) {
    let maximized = window.is_maximized();
    let (x, y, w, h) = match window.window_bounds() {
        WindowBounds::Windowed(b) | WindowBounds::Maximized(b) | WindowBounds::Fullscreen(b) => (
            f32::from(b.origin.x),
            f32::from(b.origin.y),
            f32::from(b.size.width),
            f32::from(b.size.height),
        ),
    };
    // Bỏ qua khung bất thường (cửa sổ chưa configure xong lúc đóng nhanh) để không
    // ghi đè kích thước tốt bằng khung tí hon; lần lưu liên tục khi resize đã lo phần chính.
    if w < 640.0 || h < 420.0 {
        return;
    }
    api::save_lightbox_window_bounds(x, y, w, h, maximized);
}

#[cfg(target_os = "linux")]
const VULKAN_ICD_DIRS: [&str; 2] = ["/etc/vulkan/icd.d", "/usr/share/vulkan/icd.d"];

#[cfg(target_os = "linux")]
fn lavapipe_icd(dirs: &[&str]) -> Option<std::path::PathBuf> {
    let native = format!("lvp_icd.{}.json", std::env::consts::ARCH);
    for dir in dirs {
        for name in [native.as_str(), "lvp_icd.json"] {
            let path = std::path::Path::new(dir).join(name);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    None
}

/// Trên Linux, nếu máy có GPU phần cứng (`/dev/dri/renderD128`) và có sẵn Vulkan ICD tương ứng,
/// chỉ định `VK_DRIVER_FILES` bỏ qua `lvp_icd` (driver CPU `llvmpipe`) để tránh `wgpu` nạp thừa
/// `libLLVM.so` + `libgallium` (~35 MB RAM chết). Nếu không tìm thấy ICD phần cứng phù hợp sẽ giữ nguyên mặc định.
#[cfg(target_os = "linux")]
fn configure_vulkan_icd() {
    if std::env::var_os("VK_DRIVER_FILES").is_some()
        || std::env::var_os("VK_ICD_FILENAMES").is_some()
        || selftest::is_headless_self_test()
    {
        return;
    }
    // Chọn Lavapipe trước khi dò GPU để dùng được cả khi không có render node.
    if std::env::args_os().any(|arg| arg == "--lavapipe") {
        let Some(path) = lavapipe_icd(&VULKAN_ICD_DIRS) else {
            eprintln!(
                "Zalux: không tìm thấy Mesa Lavapipe (lvp_icd*.json). \
                 Hãy cài driver Vulkan của Mesa hoặc chạy lại không kèm --lavapipe."
            );
            std::process::exit(1);
        };
        // Chạy đơn luồng trước khi khởi tạo Tokio/GPUI/Vulkan.
        unsafe { std::env::set_var("VK_DRIVER_FILES", path) };
        return;
    }
    if !std::path::Path::new("/dev/dri/renderD128").exists() {
        return;
    }
    let vendor = std::fs::read_to_string("/sys/class/drm/renderD128/device/vendor")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let preferred_prefixes: &[&str] = match vendor.as_str() {
        "0x8086" => &["intel_icd", "intel_hasvk_icd"],
        "0x1002" => &["radeon_icd", "amd_icd"],
        "0x10de" => &["nvidia_icd", "nouveau_icd"],
        _ => &[],
    };
    let mut matched = Vec::new();
    let mut non_lvp = Vec::new();
    for dir in VULKAN_ICD_DIRS {
        let Ok(rd) = std::fs::read_dir(dir) else {
            continue;
        };
        for ent in rd.flatten() {
            let p = ent.path();
            if p.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(fname) = p.file_name().and_then(|f| f.to_str()) else {
                continue;
            };
            let low = fname.to_ascii_lowercase();
            if low.starts_with("lvp_icd") {
                continue;
            }
            let s = p.to_string_lossy().to_string();
            if preferred_prefixes.iter().any(|pref| low.starts_with(pref)) {
                matched.push(s.clone());
            }
            non_lvp.push(s);
        }
    }
    let chosen = if !matched.is_empty() { matched } else { non_lvp };
    if !chosen.is_empty() {
        let joined = chosen.join(":");
        // Chạy đơn luồng ngay đầu `main()` trước khi khởi tạo Tokio/GPUI/Vulkan.
        unsafe {
            std::env::set_var("VK_DRIVER_FILES", joined);
        }
    }
}

fn rotate_log_if_oversized(log_path: &std::path::Path, max_bytes: u64) {
    if let Ok(meta) = std::fs::metadata(log_path) {
        if meta.len() >= max_bytes {
            let old_path = log_path.with_extension("log.old");
            let _ = std::fs::rename(log_path, old_path);
        }
    }
}

/// Bỏ qua `SIGPIPE` và chuyển hướng `stdout`/`stderr` sang tệp log quay vòng an toàn
/// (`~/.local/share/me.zalo.lite.unofficial/app.log`, xoay khi >= 2 MB, fallback `/dev/null`).
/// Tránh tuyệt đối lỗi `EIO` / `EPIPE` làm `eprintln!` panic chết task WS/sync khi
/// terminal hoặc PTY mẹ bị đóng. Đặt `ZALUX_STDERR=1` để giữ nguyên đầu ra terminal.
#[cfg(unix)]
fn configure_safe_stdio_log() {
    use std::io::Write as _;
    use std::os::unix::io::AsRawFd as _;

    extern "C" {
        fn dup2(oldfd: std::ffi::c_int, newfd: std::ffi::c_int) -> std::ffi::c_int;
        fn signal(sig: std::ffi::c_int, handler: usize) -> usize;
    }

    const SIGPIPE: std::ffi::c_int = 13;
    const SIG_IGN: usize = 1;
    unsafe {
        let _ = signal(SIGPIPE, SIG_IGN);
    }

    if std::env::var("ZALUX_STDERR").ok().as_deref() == Some("1")
        || selftest::is_headless_self_test()
    {
        return;
    }

    let target_file = zalo_app::default_data_dir()
        .ok()
        .and_then(|dir| {
            let _ = std::fs::create_dir_all(&dir);
            zalo_app::vault::set_dir_mode_0700(&dir);
            let log_path = dir.join("app.log");
            rotate_log_if_oversized(&log_path, 2 * 1024 * 1024);
            let opened = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
                .ok();
            if opened.is_some() {
                zalo_app::vault::set_file_mode_0600(&log_path);
            }
            opened
        })
        .or_else(|| {
            std::fs::OpenOptions::new()
                .write(true)
                .open("/dev/null")
                .ok()
        });

    if let Some(mut file) = target_file {
        let _ = writeln!(file, "\n--- zalux-r start pid={} ---", std::process::id());
        let fd = file.as_raw_fd();
        unsafe {
            let _ = dup2(fd, 1);
            let _ = dup2(fd, 2);
        }
    }
}

/// Parity Windows với `configure_safe_stdio_log` (#79): với `windows_subsystem = "windows"`
/// stderr/stdout không gắn đâu cả, mọi `eprintln!` chẩn đoán (luồng QR, sync, call) đều
/// mất trắng. Chuyển hướng cả hai handle sang `<data_dir>/app.log` (quay vòng 2 MB),
/// giúp chẩn đoán sự cố mà người dùng không cần mở console. `ZALUX_STDERR=1` để giữ terminal.
#[cfg(target_os = "windows")]
fn configure_safe_stdio_log_windows() {
    use std::os::windows::io::AsRawHandle;

    if std::env::var("ZALUX_STDERR").ok().as_deref() == Some("1")
        || selftest::is_headless_self_test()
    {
        return;
    }

    let Some(dir) = zalo_app::default_data_dir().ok() else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    zalo_app::vault::set_dir_mode_0700(&dir);
    let log_path = dir.join("app.log");
    rotate_log_if_oversized(&log_path, 2 * 1024 * 1024);
    let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    else {
        return;
    };
    let handle = file.as_raw_handle();
    // Giữ handle sống suốt tiến trình (không đóng khi `file` bị drop).
    std::mem::forget(file);
    unsafe {
        use windows_sys::Win32::System::Console::{SetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE};
        let _ = SetStdHandle(STD_OUTPUT_HANDLE, handle);
        let _ = SetStdHandle(STD_ERROR_HANDLE, handle);
    }
}

fn main() {
    // Khởi tạo hồ sơ cô lập (`--profile <id>`, tối đa 3 hồ sơ) NGAY TỪ ĐẦU trước khi mở log,
    // single-instance, OS Keyring hay SQLCipher DB để đảm bảo cô lập tuyệt đối 100%.
    if let Err(err) = system::profiles::init_from_cli_args() {
        eprintln!("Zalux: {err}");
        std::process::exit(1);
    }
    system::profiles::install_media_handoff_hook();

    // Chế độ kiểm tra API liên tục không cần mở GUI (`--api-check` / `--api-watch [giây]`
    // hoặc `ZALUX_API_CHECK=1` / `ZALUX_API_WATCH=60`).
    if let Some(watch_secs) = selftest::cli_api_check_mode() {
        let code = selftest::run_headless_api_check(watch_secs);
        std::process::exit(code);
    }

    #[cfg(target_os = "linux")]
    configure_vulkan_icd();

    #[cfg(unix)]
    configure_safe_stdio_log();

    #[cfg(target_os = "windows")]
    configure_safe_stdio_log_windows();

    // Khống chế glibc C arenas cho các thư viện C (`libsqlite3`, `Mesa`, `Vulkan`)
    // vốn không đi qua `#[global_allocator]` của Rust. Phải gọi sớm trước khi spawn thread.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        extern "C" {
            fn mallopt(param: std::ffi::c_int, value: std::ffi::c_int) -> std::ffi::c_int;
        }
        let _ = mallopt(-8, 2); // M_ARENA_MAX = 2
        let _ = mallopt(-3, 131_072); // M_MMAP_THRESHOLD = 128 KiB
    }

    // Khởi tạo hệ thống ghi log (`tracing-subscriber`).
    // Trên Windows GUI (`windows_subsystem = "windows"`), ghi trực tiếp vào `<data_dir>/app.log`
    // quay vòng 2 MB (trừ khi đặt `ZALUX_STDERR=1`) để dễ chẩn đoán sự cố mà không cần cửa sổ console.
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,zbus=warn,ksni=warn"));
    #[cfg(target_os = "windows")]
    {
        let use_file = std::env::var("ZALUX_STDERR").ok().as_deref() != Some("1")
            && !selftest::is_headless_self_test();
        let file_writer = if use_file {
            zalo_app::default_data_dir().ok().and_then(|dir| {
                let _ = std::fs::create_dir_all(&dir);
                let log_path = dir.join("app.log");
                rotate_log_if_oversized(&log_path, 2 * 1024 * 1024);
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&log_path)
                    .ok()
            })
        } else {
            None
        };
        if let Some(file) = file_writer {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_target(false)
                .with_ansi(false)
                .with_writer(std::sync::Mutex::new(file))
                .try_init();
        } else {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_target(false)
                .try_init();
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(false)
            .try_init();
    }

    // Đánh dấu mốc boot cho startup grace gate của tray/SNI menu echo.
    system::note_boot();

    // Chống mở trùng nhiều instance (Linux / Windows / macOS):
    // nếu đã có Zalux đang chạy, kích hoạt cửa sổ cũ nổi lên rồi thoát gọn tiến trình mới.
    let Some(_instance_guard) = system::single_instance::acquire_or_activate() else {
        return;
    };

    // Khởi tạo Tokio runtime nền & giữ EnterGuard sống xuyên suốt event loop GPUI
    // để bất kỳ mã async/Tokio nào chạm luồng chính cũng không bao giờ panic.
    let _tokio_guard = app::tokio_rt().enter();
    // Tránh thư viện notification hỏi macOS tìm ứng dụng không tồn tại "use_default".
    #[cfg(target_os = "macos")]
    let _ = notify_rust::set_application("io.zalux.ZaluxR");
    system::notification::install_delegate();
    system::SystemManager::install(api::events_tx());

    let boot_win = system::startup_window_plan();
    let custom_font = ui::theme::custom_font::startup_font();
    let app_icon = image::load_from_memory(include_bytes!("../assets/zalux.png"))
        .ok()
        .map(|im| Arc::new(im.to_rgba8()));

    // `QuitMode::Explicit`: bắt buộc trên Linux để GPUI KHÔNG tự gọi `cx.quit()` khi bấm X đóng
    // cửa sổ cuối cùng — Zalux mặc định thu gọn xuống khay hệ thống và chỉ thoát hẳn từ menu tray.
    #[cfg(target_os = "macos")]
    let reopen_store: Rc<RefCell<Option<Entity<app::AppStore>>>> = Rc::new(RefCell::new(None));
    let application = gpui_platform::application()
        .with_quit_mode(QuitMode::Explicit)
        .with_assets(ui::icons::ZaluxAssets);
    #[cfg(target_os = "macos")]
    {
        let reopen_store = reopen_store.clone();
        application.on_reopen(move |cx| {
            if let Some(store) = reopen_store.borrow().clone() {
                store.update(cx, |_, cx| cx.emit(app::AppEvent::FocusMainWindow));
            }
        });
    }
    application.run(move |cx: &mut App| {
        gpui_component::init(cx);
        app::install_native_clipboard_bridge(cx);

        // Nạp sẵn bộ font OFL (Inter + Be Vietnam Pro) cho tuỳ chọn đổi font tức thì trong Cài đặt.
        if let Err(err) = cx.text_system().add_fonts(ui::theme::bundled_ui_fonts()) {
            tracing::warn!("[ui-font] không thể nạp font bổ sung: {err:?}");
        } else {
            tracing::info!("[ui-font] đã nạp bộ font OFL (Inter + Be Vietnam Pro, 8 faces)");
        }

        // Nạp bộ font màu `sbix` "Zalo Emoji" tổng hợp trực tiếp từ sprite Zalo để mọi ô nhập
        // (`composer` gõ `:D`, `:)`, `:))`…) và text thuần hiển thị 100% đúng bộ emoji Zalo.
        if let Some(font_bytes) = system::zalo_emoji_font::ensure_zalo_emoji_font_bytes() {
            if let Err(err) = cx
                .text_system()
                .add_fonts(vec![std::borrow::Cow::Owned(font_bytes)])
            {
                tracing::warn!("[emoji-font] không thể nạp font Zalo Emoji (sbix): {err:?}");
            } else {
                #[cfg(target_os = "macos")]
                {
                    let _ = system::zalo_emoji_font::register_macos_process_font();
                }
                tracing::info!("[emoji-font] đã nạp bộ font Zalo Emoji (sbix) thành công");
            }
        }

        // Khởi tạo thông số màn hình ban đầu từ màn hình chính (sẽ cập nhật scale thực khi mở window).
        app::set_display_info(app::DisplayInfo {
            hz: detect_display_hz(cx),
            model: String::new(),
            scale: 1,
            full_hz_unlocked: true,
        });

        let store = cx.new(|_| app::AppStore::new());
        #[cfg(target_os = "macos")]
        {
            *reopen_store.borrow_mut() = Some(store.clone());
        }
        ui::zoom::init(store.clone(), cx);
        let (initial_theme, initial_font, initial_primary) = {
            let s = store.read(cx);
            (
                s.shell_settings.theme.clone(),
                s.shell_settings.font_family.clone(),
                s.shell_settings.primary_color.clone(),
            )
        };
        if ui::theme::custom_font::is_custom(&initial_font) {
            if let Some(font) = custom_font.and_then(|f| f.register(cx.text_system()).ok()) {
                font.activate();
            } else {
                tracing::warn!("[ui-font] Không thể nạp phông tuỳ chỉnh, dùng phông hệ thống");
            }
        }
        ui::theme::set_oled_dark(store.read(cx).shell_settings.oled_dark);
        ui::theme::set_ui_font_pref(&initial_font);
        ui::theme::set_primary_color(&initial_primary);
        ui::theme::sync_gpui_component_theme(&initial_theme, None, cx);

        // Thanh menu bản địa & phím tắt tiêu chuẩn trên macOS (`Cmd+Q`, `Cmd+,`, `Cmd+W`).
        #[cfg(target_os = "macos")]
        {
            use gpui::{KeyBinding, Menu, MenuItem, OsAction};
            cx.bind_keys([
                KeyBinding::new("cmd-q", AppQuit, None),
                KeyBinding::new("cmd-,", OpenSettings, None),
                KeyBinding::new("cmd-w", CloseActiveWindow, None),
                KeyBinding::new("cmd-m", MinimizeActiveWindow, None),
                KeyBinding::new("ctrl-cmd-f", ToggleActiveWindowFullScreen, None),
            ]);
            cx.set_menus(vec![
                Menu::new("Zalux").items([
                    MenuItem::action("Settings…", OpenSettings),
                    MenuItem::separator(),
                    MenuItem::action("Quit Zalux", QuitNow),
                ]),
                Menu::new("Edit").items([
                    MenuItem::os_action("Undo", gpui_component::input::Undo, OsAction::Undo),
                    MenuItem::os_action("Redo", gpui_component::input::Redo, OsAction::Redo),
                    MenuItem::separator(),
                    MenuItem::os_action("Cut", gpui_component::input::Cut, OsAction::Cut),
                    MenuItem::os_action("Copy", gpui_component::input::Copy, OsAction::Copy),
                    MenuItem::os_action("Paste", gpui_component::input::Paste, OsAction::Paste),
                    MenuItem::os_action(
                        "Select All",
                        gpui_component::input::SelectAll,
                        OsAction::SelectAll,
                    ),
                ]),
                Menu::new("Window").items([
                    MenuItem::action("Minimize", MinimizeActiveWindow),
                    MenuItem::action("Zoom", ZoomActiveWindow),
                    MenuItem::action("Enter Full Screen", ToggleActiveWindowFullScreen),
                    MenuItem::separator(),
                    MenuItem::action("Close Window", CloseActiveWindow),
                ]),
            ]);
            let store_quit = store.clone();
            cx.on_action(move |_: &AppQuit, cx| {
                let no_visible_window = cx.windows().is_empty();
                store_quit.update(cx, |s, cx| {
                    if no_visible_window || system::register_quit_press() {
                        cx.emit(app::AppEvent::QuitApp);
                    } else {
                        let lang = s.lang();
                        s.show_toast(
                            i18n::t(lang, "Nhấn Cmd+Q lần nữa để thoát", "Press Cmd+Q again to quit"),
                            false,
                            cx,
                        );
                    }
                });
            });
            let store_quit_now = store.clone();
            cx.on_action(move |_: &QuitNow, cx| {
                store_quit_now.update(cx, |_, cx| {
                    cx.emit(app::AppEvent::QuitApp);
                });
            });
            let store_settings = store.clone();
            cx.on_action(move |_: &OpenSettings, cx| {
                store_settings.update(cx, |s, cx| {
                    if s.logged_in {
                        s.settings_open = true;
                        s.sticker_open = false;
                        cx.notify();
                    }
                });
            });
            cx.on_action(move |_: &MinimizeActiveWindow, cx| {
                if let Some(win) = cx.active_window() {
                    let _ = win.update(cx, |_, window, _| window.minimize_window());
                }
            });
            cx.on_action(move |_: &ZoomActiveWindow, cx| {
                if let Some(win) = cx.active_window() {
                    let _ = win.update(cx, |_, window, _| window.zoom_window());
                }
            });
            cx.on_action(move |_: &ToggleActiveWindowFullScreen, cx| {
                if let Some(win) = cx.active_window() {
                    let _ = win.update(cx, |_, window, _| window.toggle_fullscreen());
                }
            });
            cx.on_action(move |_: &CloseActiveWindow, cx| {
                if let Some(win) = cx.active_window() {
                    let _ = win.update(cx, |_, window, _| window.remove_window());
                }
            });
        }

        // Windows/Linux: tương đương phím tắt cửa sổ của macOS. Thu nhỏ/Phóng to/Đóng
        // vẫn qua các nút trên titlebar tự vẽ (CSD); chỉ bổ sung phím không có sẵn trên OS.
        #[cfg(not(target_os = "macos"))]
        {
            use gpui::KeyBinding;
            cx.bind_keys([
                KeyBinding::new("ctrl-q", AppQuit, None),
                KeyBinding::new("ctrl-,", OpenSettings, None),
                KeyBinding::new("f11", ToggleActiveWindowFullScreen, None),
            ]);
            let store_quit = store.clone();
            cx.on_action(move |_: &AppQuit, cx| {
                let no_visible_window = cx.windows().is_empty();
                store_quit.update(cx, |s, cx| {
                    if no_visible_window || system::register_quit_press() {
                        cx.emit(app::AppEvent::QuitApp);
                    } else {
                        let lang = s.lang();
                        s.show_toast(
                            i18n::t(lang, "Nhấn Ctrl+Q lần nữa để thoát", "Press Ctrl+Q again to quit"),
                            false,
                            cx,
                        );
                    }
                });
            });
            let store_settings = store.clone();
            cx.on_action(move |_: &OpenSettings, cx| {
                store_settings.update(cx, |s, cx| {
                    if s.logged_in {
                        s.settings_open = true;
                        s.sticker_open = false;
                        cx.notify();
                    }
                });
            });
            cx.on_action(move |_: &ToggleActiveWindowFullScreen, cx| {
                if let Some(win) = cx.active_window() {
                    let _ = win.update(cx, |_, window, _| window.toggle_fullscreen());
                }
            });
        }

        let main_win: Rc<RefCell<Option<WindowHandle<Root>>>> = Rc::new(RefCell::new(None));
        let reopening_main: Rc<RefCell<bool>> = Rc::new(RefCell::new(false));
        let hidden_by_tray = Rc::new(Cell::new(false));
        let incoming_win: Rc<RefCell<Option<WindowHandle<ui::call_window::IncomingCallWindowView>>>> =
            Rc::new(RefCell::new(None));
        let active_win: Rc<RefCell<Option<WindowHandle<Root>>>> = Rc::new(RefCell::new(None));
        let lightbox_win: Rc<RefCell<LightboxWinSlot>> = Rc::new(RefCell::new(LightboxWinSlot::default()));
        let screenshot_win: Rc<RefCell<ScreenshotWinSlot>> =
            Rc::new(RefCell::new(ScreenshotWinSlot::default()));
        // Đồng bộ cửa sổ lightbox riêng theo vòng đời `store.lightbox` (#105 mở rộng):
        // mở khi có lightbox, đóng (và lưu hình học) khi đóng.
        {
            let lb_slot = lightbox_win.clone();
            let lb_store = store.clone();
            cx.observe(&store, move |_, cx| {
                sync_lightbox_window(&lb_store, &lb_slot, cx);
            })
            .detach();
        }
        // Đồng bộ cửa sổ editor chụp màn hình theo `store.screenshot_session`.
        {
            let ss_store = store.clone();
            let ss_slot = screenshot_win.clone();
            cx.observe(&store, move |_, cx| {
                sync_screenshot_window(&ss_store, &ss_slot, cx);
            })
            .detach();
        }

        // Đăng ký bộ lắng nghe mức ứng dụng (sống ngay cả khi cửa sổ chính đang thu gọn xuống khay hệ thống).
        {
            let main_win_sub = main_win.clone();
            let reopening_sub = reopening_main.clone();
            let hidden_sub = hidden_by_tray.clone();
            let incoming_win_sub = incoming_win.clone();
            let active_win_sub = active_win.clone();
            let boot_win_sub = boot_win.clone();
            let icon_sub = app_icon.clone();
            cx.subscribe(&store, move |store, ev: &app::AppEvent, cx| match ev {
                app::AppEvent::FocusMainWindow
                | app::AppEvent::TrayUnavailable
                | app::AppEvent::LoggedInChanged(false) => {
                    let existing = *main_win_sub.borrow();
                    if system::is_quitting() || *reopening_sub.borrow() {
                        return;
                    }
                    if existing.is_some()
                        && matches!(ev, app::AppEvent::TrayUnavailable | app::AppEvent::LoggedInChanged(false))
                    {
                        return;
                    }
                    hidden_sub.set(false);
                    if let Some(h) = existing {
                        let is_active = h
                            .update(cx, |_, window, _| window.is_window_active())
                            .unwrap_or(false);
                        if is_active {
                            // Đã ở trước: bỏ token notification (nếu có) để không dùng nhầm về sau.
                            #[cfg(target_os = "linux")]
                            let _ = system::wayland_activation::take_pending_token();
                            return;
                        }
                        // Trên Linux/Wayland, GPUI chưa hỗ trợ `window.activate_window()` nên cửa sổ
                        // bị thu nhỏ hoặc nằm sau cửa sổ khác sẽ không nổi lên. Lưu hình học rồi
                        // tạo lại surface sạch (giữ nguyên toàn bộ `AppStore`) để Wayland map & focus.
                        #[cfg(target_os = "linux")]
                        {
                            // Bấm notification: server cấp activation token (xdg-activation) →
                            // compositor cho phép nâng thẳng cửa sổ hiện có, không cần tạo lại.
                            if let Some(token) = system::wayland_activation::take_pending_token() {
                                let raised = h
                                    .update(cx, |_, window, _| {
                                        system::wayland_activation::activate(window, &token)
                                    })
                                    .unwrap_or(false);
                                if raised {
                                    return;
                                }
                                // Không nâng được (X11 / thiếu protocol): giữ token cho cửa sổ mới.
                                system::wayland_activation::set_pending_token(token);
                            }
                            *reopening_sub.borrow_mut() = true;
                            let logged_in = store.read(cx).logged_in;
                            let _ = h.update(cx, |_, window, _| {
                                if logged_in {
                                    system::SystemManager::save_window_geometry(system::window_geometry(window));
                                }
                                window.remove_window();
                            });
                            *main_win_sub.borrow_mut() = None;
                            open_main_window(
                                store.clone(),
                                &boot_win_sub,
                                icon_sub.clone(),
                                main_win_sub.clone(),
                                reopening_sub.clone(),
                                cx,
                            );
                        }
                        #[cfg(not(target_os = "linux"))]
                        {
                            if h.update(cx, |_, window, _| window.activate_window()).is_ok() {
                                cx.activate(true);
                            } else {
                                *main_win_sub.borrow_mut() = None;
                                open_main_window(
                                    store.clone(),
                                    &boot_win_sub,
                                    icon_sub.clone(),
                                    main_win_sub.clone(),
                                    reopening_sub.clone(),
                                    cx,
                                );
                            }
                        }
                    } else {
                        open_main_window(
                            store.clone(),
                            &boot_win_sub,
                            icon_sub.clone(),
                            main_win_sub.clone(),
                            reopening_sub.clone(),
                            cx,
                        );
                    }
                }
                app::AppEvent::QuitApp => {
                    if let Some(h) = *main_win_sub.borrow() {
                        let logged_in = store.read(cx).logged_in;
                        let _ = h.update(cx, |_, window, _| {
                            if logged_in {
                                system::SystemManager::save_window_geometry(system::window_geometry(window));
                            }
                        });
                    }
                    let had_sync = api::force_stop_sync_now();
                    system::mark_quitting();
                    for win in cx.windows() {
                        let _ = win.update(cx, |_, window, _| window.remove_window());
                    }
                    if had_sync {
                        cx.spawn(async move |cx: &mut AsyncApp| {
                            cx.background_executor()
                                .timer(std::time::Duration::from_millis(60))
                                .await;
                            cx.update(|cx| cx.quit());
                        })
                        .detach();
                    } else {
                        cx.quit();
                    }
                    std::thread::spawn(|| {
                        std::thread::sleep(std::time::Duration::from_millis(180));
                        std::process::exit(0);
                    });
                }
                app::AppEvent::SyncIncomingCallWindow(popup) => {
                    ui::call_window::sync_incoming_window(
                        &mut incoming_win_sub.borrow_mut(),
                        store.clone(),
                        popup.clone(),
                        cx,
                    );
                }
                app::AppEvent::SyncActiveCallWindow(snap) => {
                    ui::active_call_window::sync_active_call_window(
                        &mut active_win_sub.borrow_mut(),
                        store.clone(),
                        snap.clone(),
                        cx,
                    );
                }
                app::AppEvent::StartScreenshotCapture { exclude_zalux } => {
                    let exclude_zalux = *exclude_zalux;
                    if store.read(cx).screenshot_capturing
                        || store.read(cx).screenshot_session.is_some()
                    {
                        return;
                    }
                    let scale_hint = match *main_win_sub.borrow() {
                        Some(h) => h
                            .update(cx, |_, window, _| window.scale_factor())
                            .ok()
                            .filter(|s| s.is_finite() && *s > 0.0)
                            .unwrap_or(1.0),
                        None => 1.0,
                    };
                    let target_thread_id = store.read(cx).active.clone();
                    let lang = store.read(cx).lang();
                    // Chụp đúng màn hình đang hoạt động: thu thập danh sách màn hình từ GPUI
                    // (logical bounds) + màn hình chứa cửa sổ chính làm fallback khi OS không đọc được con trỏ.
                    let all_displays = cx.displays();
                    let display_meta: Vec<(
                        gpui::DisplayId,
                        gpui::Bounds<gpui::Pixels>,
                    )> = all_displays
                        .iter()
                        .map(|d| (d.id(), d.bounds()))
                        .collect();
                    let display_rects: Vec<system::screenshot::DisplayRect> = display_meta
                        .iter()
                        .map(|(_, b)| system::screenshot::DisplayRect {
                            x: f32::from(b.origin.x),
                            y: f32::from(b.origin.y),
                            w: f32::from(b.size.width),
                            h: f32::from(b.size.height),
                        })
                        .collect();
                    let main_display_id = {
                        let main_display = (*main_win_sub.borrow())
                            .and_then(|h| h.update(cx, |_, w, cx| w.display(cx)).ok().flatten());
                        main_display.map(|d| d.id())
                    };
                    let preferred_display_id = main_display_id
                        .or_else(|| cx.primary_display().map(|d| d.id()));
                    let preferred_idx = preferred_display_id
                        .and_then(|id| all_displays.iter().position(|d| d.id() == id))
                        .or(if all_displays.is_empty() { None } else { Some(0) });
                    store.update(cx, |s, cx| {
                        s.screenshot_capturing = true;
                        cx.notify();
                    });
                    if exclude_zalux {
                        if let Some(h) = *main_win_sub.borrow() {
                            let _ = h.update(cx, |_, window, _| window.minimize_window());
                        }
                    }
                    let sess_gen = store.read(cx).session_gen;
                    let store_spawn = store.clone();
                    cx.spawn(async move |cx: &mut AsyncApp| {
                        if exclude_zalux {
                            cx.background_executor()
                                .timer(std::time::Duration::from_millis(240))
                                .await;
                        }
                        let cursor_idx = {
                            let cursor_displays = display_rects.clone();
                            let display_ids: Vec<u64> =
                                display_meta.iter().map(|(id, _)| u64::from(*id)).collect();
                            app::spawn_bg(async move {
                                tokio::task::spawn_blocking(move || {
                                    // Windows: khớp trực tiếp HMONITOR -> DisplayId để không lệch
                                    // toạ độ vật lý vs logical khi chạy scaling 125%/150%/mixed DPI.
                                    if let Some(raw_id) =
                                        system::screenshot::active_cursor_display_id()
                                    {
                                        if let Some(idx) =
                                            display_ids.iter().position(|id| *id == raw_id)
                                        {
                                            return Some(idx);
                                        }
                                    }
                                    system::screenshot::active_cursor_point().and_then(|(px, py)| {
                                        system::screenshot::select_display_for_point(
                                            &cursor_displays,
                                            px,
                                            py,
                                        )
                                    })
                                })
                                .await
                                .ok()
                                .flatten()
                            })
                            .await
                            .ok()
                            .flatten()
                        };
                        let chosen_idx = cursor_idx.or(preferred_idx);
                        let target_display_id = chosen_idx
                            .and_then(|i| display_meta.get(i))
                            .map(|(id, _)| *id);
                        let target_display_bounds = chosen_idx
                            .and_then(|i| display_meta.get(i))
                            .map(|(_, b)| *b);
                        let capture_target = system::screenshot::CaptureTarget {
                            displays: display_rects,
                            preferred_idx: chosen_idx,
                        };
                        let result = app::spawn_bg(system::screenshot::capture_screen(
                            scale_hint,
                            capture_target,
                        ))
                        .await;
                        match result {
                            Ok(Ok(captured)) => {
                                // Dựng preview GPU ở nền (spawn_blocking): ảnh
                                // lớn phải resize + chuyển BGRA ngoài luồng UI.
                                let (cap_w, cap_h) = (captured.width, captured.height);
                                let rgba_for_preview = captured.rgba.clone();
                                let bg_preview = app::spawn_bg(async move {
                                    tokio::task::spawn_blocking(move || {
                                        if cap_w.max(cap_h) > 4096 {
                                            let scale =
                                                4096.0 / cap_w.max(cap_h) as f32;
                                            let nw = ((cap_w as f32 * scale).round()
                                                as u32)
                                                .max(1);
                                            let nh = ((cap_h as f32 * scale).round()
                                                as u32)
                                                .max(1);
                                            let raw = image::imageops::resize(
                                                &rgba_for_preview,
                                                nw,
                                                nh,
                                                image::imageops::FilterType::Triangle,
                                            )
                                            .into_raw();
                                            app::media_cache::render_image_from_rgba(
                                                nw, nh, raw,
                                            )
                                        } else {
                                            app::media_cache::render_image_from_rgba(
                                                cap_w,
                                                cap_h,
                                                rgba_for_preview.into_raw(),
                                            )
                                        }
                                    })
                                    .await
                                })
                                .await
                                .ok()
                                .and_then(Result::ok)
                                .flatten();
                                let discarded = store_spawn.update(cx, |s, cx| {
                                    if !s.logged_in
                                        || s.app_lock.locked()
                                        || s.session_gen != sess_gen
                                    {
                                        s.screenshot_capturing = false;
                                        cx.notify();
                                        return true;
                                    }
                                    s.screenshot_seq = s.screenshot_seq.wrapping_add(1);
                                    let session_id = s.screenshot_seq;
                                    s.screenshot_session = Some(app::ScreenshotSession {
                                        session_id,
                                        session_gen: sess_gen,
                                        screen: std::sync::Arc::new(captured),
                                        bg_preview,
                                        exclude_zalux,
                                        target_thread_id,
                                        target_display_id,
                                        target_display_bounds,
                                    });
                                    s.screenshot_capturing = false;
                                    cx.notify();
                                    false
                                });
                                if discarded && exclude_zalux {
                                    store_spawn.update(cx, |_, cx| {
                                        cx.emit(app::AppEvent::FocusMainWindow);
                                    });
                                }
                            }
                            Ok(Err(system::screenshot::CaptureError::Cancelled)) => {
                                store_spawn.update(cx, |s, cx| {
                                    s.screenshot_capturing = false;
                                    cx.notify();
                                });
                                if exclude_zalux {
                                    store_spawn.update(cx, |_, cx| {
                                        cx.emit(app::AppEvent::FocusMainWindow);
                                    });
                                }
                            }
                            Ok(Err(err)) => {
                                let msg = err.user_message(lang);
                                store_spawn.update(cx, |s, cx| {
                                    s.screenshot_capturing = false;
                                    s.show_toast(msg, true, cx);
                                });
                                if exclude_zalux {
                                    store_spawn.update(cx, |_, cx| {
                                        cx.emit(app::AppEvent::FocusMainWindow);
                                    });
                                }
                            }
                            Err(join_err) => {
                                store_spawn.update(cx, |s, cx| {
                                    s.screenshot_capturing = false;
                                    let msg = if lang.is_en() {
                                        format!("Screenshot task failed: {join_err}")
                                    } else {
                                        format!("Tác vụ chụp màn hình lỗi: {join_err}")
                                    };
                                    s.show_toast(msg, true, cx);
                                });
                                if exclude_zalux {
                                    store_spawn.update(cx, |_, cx| {
                                        cx.emit(app::AppEvent::FocusMainWindow);
                                    });
                                }
                            }
                        }
                    })
                    .detach();
                }
                _ => {}
            })
            .detach();
        }

        // Khởi chạy event pump WS/Sync/Call/System + refresh định kỳ + kiểm tra cập nhật nền + khôi phục phiên.
        app::events::start_event_pump(store.clone(), cx);
        app::events::start_periodic_refresh(store.clone(), cx);
        app::updater_actions::start_background_update_check(store.clone(), cx);
        ui::app_lock::start(store.clone(), cx);

        // Mặc định đóng cửa sổ (nút X) thu gọn xuống khay hệ thống khi `minimize_to_tray` bật và
        // môi trường có tray; thoát hẳn khi người dùng tắt tuỳ chọn đó, bấm Ctrl+Q hoặc chọn "Thoát".
        {
            let main_win_closed = main_win.clone();
            let reopening_closed = reopening_main.clone();
            let hidden_closed = hidden_by_tray.clone();
            let store_closed = store.clone();
            cx.on_window_closed(move |cx, win_id| {
                let mut guard = main_win_closed.borrow_mut();
                if guard.map(|h| h.window_id() == win_id).unwrap_or(false) {
                    *guard = None;
                    system::SystemManager::set_window_focused(false);
                    if !*reopening_closed.borrow() {
                        ui::app_lock::lock(&store_closed, cx);
                    }
                }
                drop(guard);

                if *reopening_closed.borrow() {
                    return;
                }

                let keep_in_tray = cfg!(target_os = "macos")
                    || ((hidden_closed.get()
                        || store_closed.read(cx).shell_settings.minimize_to_tray)
                        && system::SystemManager::tray_available());
                if cx.windows().is_empty() && (system::is_quitting() || !keep_in_tray) {
                    let had_sync = api::force_stop_sync_now();
                    system::mark_quitting();
                    if had_sync {
                        cx.spawn(async move |cx: &mut AsyncApp| {
                            cx.background_executor()
                                .timer(std::time::Duration::from_millis(60))
                                .await;
                            cx.update(|cx| cx.quit());
                        })
                        .detach();
                    } else {
                        cx.quit();
                    }
                } else if cx.windows().is_empty() {
                    // Đang thu gọn xuống khay hệ thống: đợi 45s nếu người dùng chưa mở lại thì mới
                    // thu gọn RAM có chọn lọc (giữ avatar + emoji + ảnh màn hình gần nhất để mở lại 0ms).
                    cx.spawn(async move |cx: &mut AsyncApp| {
                        cx.background_executor()
                            .timer(std::time::Duration::from_secs(45))
                            .await;
                        let should_shrink = cx
                            .update(|cx| {
                                if cx.windows().is_empty() && !system::is_quitting() {
                                    app::media_cache::trim_for_tray();
                                    let dropped = app::media_cache::flush_dropped_images(cx);
                                    Some(dropped)
                                } else {
                                    None
                                }
                            });
                        if let Some(dropped) = should_shrink {
                            let _ = app::spawn_bg(async move {
                                let _ = tokio::task::spawn_blocking(|| {
                                    api::shrink_db_memory();
                                    app::media_cache::purge_allocator_memory();
                                })
                                .await;
                            })
                            .await;
                            tracing::info!(
                                "[ram] đã thu gọn RAM ở chế độ khay hệ thống (drop_image={dropped}, db_shrink=true)"
                            );
                        }
                    })
                    .detach();
                }
            })
            .detach();
        }

        let start_minimized = store.read(cx).shell_settings.start_minimized
            && !selftest::is_headless_self_test();
        if start_minimized && boot_win.has_saved_session {
            system::SystemManager::set_window_focused(false);
            hidden_by_tray.set(true);
            // DBus và Shell_NotifyIcon đăng ký bất đồng bộ. Không chặn luồng giao diện.
            cx.spawn(async move |cx: &mut AsyncApp| {
                for _ in 0..20 {
                    if system::SystemManager::tray_available() || !hidden_by_tray.get() {
                        break;
                    }
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(50))
                        .await;
                }
                let stay_hidden = system::should_start_hidden(
                    start_minimized,
                    boot_win.has_saved_session,
                    system::SystemManager::tray_available(),
                );
                if hidden_by_tray.get() && !stay_hidden {
                    store.update(cx, |_, cx| cx.emit(app::AppEvent::FocusMainWindow));
                }
            })
            .detach();
        } else {
            open_main_window(
                store.clone(),
                &boot_win,
                app_icon.clone(),
                main_win.clone(),
                reopening_main.clone(),
                cx,
            );
            cx.activate(true);
        }
    });

    drop(_tokio_guard);
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn lavapipe_selects_only_native_or_unqualified_manifest() {
    let dir = std::env::temp_dir().join(format!(
        "zalux-lvp-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let missing = dir.join("missing");
    let dirs = [missing.to_str().unwrap(), dir.to_str().unwrap()];
    let native = dir.join(format!("lvp_icd.{}.json", std::env::consts::ARCH));
    let generic = dir.join("lvp_icd.json");
    std::fs::write(dir.join("lvp_icd.other.json"), "{}").unwrap();
    std::fs::write(dir.join("intel_icd.json"), "{}").unwrap();
    assert_eq!(lavapipe_icd(&dirs), None);
    std::fs::write(&generic, "{}").unwrap();
    assert_eq!(lavapipe_icd(&dirs), Some(generic));
    std::fs::write(&native, "{}").unwrap();
    assert_eq!(lavapipe_icd(&dirs), Some(native));
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(all(test, unix))]
mod stdio_log_tests {
    use super::rotate_log_if_oversized;

    #[test]
    fn rotate_log_moves_oversized_file_to_old_and_keeps_small_file() {
        let dir = std::env::temp_dir().join(format!(
            "zalux-log-rot-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("app.log");
        let old_path = dir.join("app.log.old");

        std::fs::write(&log_path, b"small").unwrap();
        rotate_log_if_oversized(&log_path, 16);
        assert!(log_path.exists());
        assert!(!old_path.exists());

        std::fs::write(&log_path, vec![b'x'; 32]).unwrap();
        rotate_log_if_oversized(&log_path, 16);
        assert!(!log_path.exists());
        assert!(old_path.exists());
        assert_eq!(std::fs::metadata(&old_path).unwrap().len(), 32);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
