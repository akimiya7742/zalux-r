//! Cơ chế chống mở trùng ứng dụng theo từng hồ sơ (per-profile single-instance guard + IPC)
//! thuần Rust đa nền tảng:
//! - **Linux / macOS:** Unix domain socket cục bộ riêng theo từng hồ sơ:
//!   - `"default"`: `<runtime_or_root_dir>/zalux-r.sock` (tương thích ngược 100%)
//!   - `<id>`: `<runtime_or_root_dir>/zalux-r-<id>.sock`
//!   - Hỗ trợ lệnh `SHOW`, `QUIT` và `RELEASE_CAMERA` giữa các cửa sổ Zalux.
//! - **Windows:** Win32 Named Mutex + 3 Named Events (`SHOW`, `QUIT`, `RELEASE_CAMERA`)
//!   tách namespace theo từng hồ sơ.
//!
//! Có thể tắt khi test/debug nhiều bản song song bằng `ZALUX_ALLOW_MULTI_INSTANCE=1`.

use tracing::{debug, info};
use zalo_app::profile::{DEFAULT_PROFILE_ID, active_profile_id};

/// Lệnh điều khiển gửi tới một tiến trình hồ sơ Zalux đang chạy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileIpcCmd {
    Show,
    Quit,
    ReleaseCamera,
}

impl ProfileIpcCmd {
    #[cfg(unix)]
    fn wire_line(self) -> &'static [u8] {
        match self {
            Self::Show => b"SHOW\n",
            Self::Quit => b"QUIT\n",
            Self::ReleaseCamera => b"RELEASE_CAMERA\n",
        }
    }
}

/// Giữ tài nguyên khoá single-instance sống xuyên suốt vòng đời tiến trình hồ sơ.
pub struct InstanceGuard {
    #[cfg(unix)]
    socket_path: Option<std::path::PathBuf>,
    #[cfg(target_os = "windows")]
    _mutex_handle: usize,
    #[cfg(target_os = "windows")]
    _event_show: usize,
    #[cfg(target_os = "windows")]
    _event_quit: usize,
    #[cfg(target_os = "windows")]
    _event_release_cam: usize,
}

#[cfg(unix)]
impl Drop for InstanceGuard {
    fn drop(&mut self) {
        if let Some(p) = self.socket_path.take() {
            let _ = std::fs::remove_file(p);
        }
        zalo_app::profile::release_live_marker();
        super::tray::notify_shared_state_changed();
    }
}

#[cfg(target_os = "windows")]
impl Drop for InstanceGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        unsafe {
            for h in [
                self._event_release_cam,
                self._event_quit,
                self._event_show,
                self._mutex_handle,
            ] {
                if h != 0 {
                    let _ = CloseHandle(h as _);
                }
            }
        }
        zalo_app::profile::release_live_marker();
        super::tray::notify_shared_state_changed();
    }
}

/// Tên tệp socket Unix cho từng hồ sơ (`default` giữ nguyên `zalux-r.sock`).
pub fn unix_socket_filename(profile_id: &str) -> String {
    let clean = profile_id.trim();
    if clean.is_empty() || clean == DEFAULT_PROFILE_ID {
        "zalux-r.sock".to_string()
    } else {
        format!("zalux-r-{clean}.sock")
    }
}

/// Tên các đối tượng đồng bộ Win32 theo từng hồ sơ (`default` giữ nguyên tương thích ngược).
#[allow(dead_code)]
pub fn windows_sync_names(profile_id: &str) -> (String, String, String, String) {
    let clean = profile_id.trim();
    if clean.is_empty() || clean == DEFAULT_PROFILE_ID {
        (
            "Local\\ZaluxSingleInstanceMutex_v1".to_string(),
            "Local\\ZaluxShowMainEvent_v1".to_string(),
            "Local\\ZaluxQuitEvent_v1".to_string(),
            "Local\\ZaluxReleaseCamEvent_v1".to_string(),
        )
    } else {
        (
            format!("Local\\ZaluxSingleInstanceMutex_v1_{clean}"),
            format!("Local\\ZaluxShowMainEvent_v1_{clean}"),
            format!("Local\\ZaluxQuitEvent_v1_{clean}"),
            format!("Local\\ZaluxReleaseCamEvent_v1_{clean}"),
        )
    }
}

/// Thử chiếm quyền instance duy nhất cho hồ sơ hiện tại (`active_profile_id()`):
/// - `Some(guard)`: tiến trình này là instance duy nhất của hồ sơ — giữ `guard` sống đến khi thoát.
/// - `None`: hồ sơ này đã có cửa sổ đang chạy và vừa nhận lệnh `SHOW`; caller nên thoát gọn.
pub fn acquire_or_activate() -> Option<InstanceGuard> {
    let profile_id = active_profile_id();
    if std::env::var("ZALUX_ALLOW_MULTI_INSTANCE").ok().as_deref() == Some("1")
        || crate::selftest::is_headless_self_test()
    {
        return Some(InstanceGuard {
            #[cfg(unix)]
            socket_path: None,
            #[cfg(target_os = "windows")]
            _mutex_handle: 0,
            #[cfg(target_os = "windows")]
            _event_show: 0,
            #[cfg(target_os = "windows")]
            _event_quit: 0,
            #[cfg(target_os = "windows")]
            _event_release_cam: 0,
        });
    }

    let guard = {
        #[cfg(unix)]
        {
            acquire_unix(profile_id)
        }
        #[cfg(target_os = "windows")]
        {
            acquire_windows(profile_id)
        }
        #[cfg(not(any(unix, target_os = "windows")))]
        {
            Some(InstanceGuard {})
        }
    }?;

    if let Ok(root) = zalo_app::root_data_dir() {
        let _ = zalo_app::profile::acquire_live_marker(&root, profile_id);
        let reg = zalo_app::profile::load_registry(&root);
        let entry = reg.profiles.into_iter().find(|p| p.id == profile_id);
        let status = zalo_app::profile::RuntimeStatus {
            profile_id: profile_id.to_string(),
            pid: std::process::id(),
            display_name: entry
                .as_ref()
                .map(|e| e.display_name.clone())
                .unwrap_or_default(),
            uid: entry.map(|e| e.uid).unwrap_or_default(),
            unread: 0,
            in_call: false,
            updated_ms: 0,
        };
        let _ = zalo_app::profile::write_runtime_status(&root, &status);
    }

    Some(guard)
}

/// Gửi lệnh điều khiển (`Show` / `Quit` / `ReleaseCamera`) tới một hồ sơ đang chạy.
/// Trả `true` nếu kết nối và gửi tín hiệu thành công tới tiến trình đang sống.
pub fn send_command_to_profile(profile_id: &str, cmd: ProfileIpcCmd) -> bool {
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let sock_path = unix_socket_path_for(profile_id);
        let Ok(mut stream) = UnixStream::connect(&sock_path) else {
            return false;
        };
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        if stream.write_all(cmd.wire_line()).is_err() {
            return false;
        }
        let _ = stream.flush();
        true
    }
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{EVENT_MODIFY_STATE, OpenEventW, SetEvent};

        let (_, ev_show, ev_quit, ev_rel_cam) = windows_sync_names(profile_id);
        let target = match cmd {
            ProfileIpcCmd::Show => ev_show,
            ProfileIpcCmd::Quit => ev_quit,
            ProfileIpcCmd::ReleaseCamera => ev_rel_cam,
        };
        let wide: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();
        let ev = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, wide.as_ptr()) };
        if ev.is_null() {
            return false;
        }
        let ok = unsafe { SetEvent(ev) != 0 };
        unsafe {
            let _ = CloseHandle(ev);
        }
        ok
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        let _ = (profile_id, cmd);
        false
    }
}

#[cfg(unix)]
pub(crate) fn ipc_base_dir() -> std::path::PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let p = std::path::PathBuf::from(dir);
        if p.is_dir() {
            return p;
        }
    }
    let dir = zalo_app::root_data_dir()
        .unwrap_or_else(|_| std::env::temp_dir().join("zalux-r"));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[cfg(unix)]
fn unix_socket_path_for(profile_id: &str) -> std::path::PathBuf {
    ipc_base_dir().join(unix_socket_filename(profile_id))
}

#[cfg(unix)]
fn dispatch_ipc_command(raw: &str) {
    let cmd = raw.trim();
    if cmd.is_empty() || cmd.eq_ignore_ascii_case("SHOW") {
        super::tray::request_show_main();
    } else if cmd.eq_ignore_ascii_case("QUIT") {
        super::tray::request_quit();
    } else if cmd.eq_ignore_ascii_case("RELEASE_CAMERA") {
        super::tray::request_release_camera();
    }
}

#[cfg(unix)]
fn acquire_unix(profile_id: &str) -> Option<InstanceGuard> {
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::time::Duration;

    let sock_path = unix_socket_path_for(profile_id);

    // 1) Nếu đã có tiến trình của đúng hồ sơ này đang lắng nghe → gửi lệnh SHOW và thoát gọn.
    if let Ok(mut stream) = UnixStream::connect(&sock_path) {
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        let _ = stream.write_all(ProfileIpcCmd::Show.wire_line());
        let _ = stream.flush();
        info!(
            "[single-instance] Đã gửi tín hiệu kích hoạt tới hồ sơ '{profile_id}' đang chạy"
        );
        return None;
    }

    // 2) Không kết nối được (socket cũ mồ côi sau crash) → dọn và bind mới.
    if sock_path.exists() {
        let _ = std::fs::remove_file(&sock_path);
    }
    let listener = match UnixListener::bind(&sock_path) {
        Ok(l) => l,
        Err(e) => {
            debug!(
                "[single-instance] Không bind được socket {:?}: {e} — bỏ qua guard",
                sock_path
            );
            return Some(InstanceGuard { socket_path: None });
        }
    };
    let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));

    std::thread::Builder::new()
        .name(format!("zalux-ipc-{profile_id}"))
        .spawn(move || {
            for incoming in listener.incoming() {
                let Ok(mut stream) = incoming else {
                    continue;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
                let mut buf = [0u8; 64];
                let n = stream.read(&mut buf).unwrap_or(0);
                let cmd = std::str::from_utf8(&buf[..n]).unwrap_or("");
                dispatch_ipc_command(cmd);
            }
        })
        .ok();

    Some(InstanceGuard {
        socket_path: Some(sock_path),
    })
}

#[cfg(target_os = "windows")]
fn acquire_windows(profile_id: &str) -> Option<InstanceGuard> {
    use std::ptr;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, SetEvent,
        WaitForMultipleObjects,
    };

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    let (mutex_s, show_s, quit_s, rel_cam_s) = windows_sync_names(profile_id);
    let mutex_name = to_wide(&mutex_s);
    let show_name = to_wide(&show_s);
    let quit_name = to_wide(&quit_s);
    let rel_cam_name = to_wide(&rel_cam_s);

    let mutex = unsafe { CreateMutexW(ptr::null(), 1, mutex_name.as_ptr()) };
    if mutex.is_null() {
        debug!("[single-instance] CreateMutexW thất bại — bỏ qua guard");
        return Some(InstanceGuard {
            _mutex_handle: 0,
            _event_show: 0,
            _event_quit: 0,
            _event_release_cam: 0,
        });
    }

    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if already_exists {
        let ev = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, show_name.as_ptr()) };
        if !ev.is_null() {
            unsafe {
                let _ = SetEvent(ev);
                let _ = CloseHandle(ev);
            }
        }
        unsafe {
            let _ = CloseHandle(mutex);
        }
        info!("[single-instance] Đã kích hoạt cửa sổ hồ sơ '{profile_id}' đang chạy sẵn");
        return None;
    }

    let ev_show = unsafe { CreateEventW(ptr::null(), 0, 0, show_name.as_ptr()) };
    let ev_quit = unsafe { CreateEventW(ptr::null(), 0, 0, quit_name.as_ptr()) };
    let ev_rel_cam = unsafe { CreateEventW(ptr::null(), 0, 0, rel_cam_name.as_ptr()) };
    if !ev_show.is_null() && !ev_quit.is_null() && !ev_rel_cam.is_null() {
        let h_show = ev_show as usize;
        let h_quit = ev_quit as usize;
        let h_rel = ev_rel_cam as usize;
        let _ = std::thread::Builder::new()
            .name(format!("zalux-ipc-{profile_id}"))
            .spawn(move || loop {
                let handles: [HANDLE; 3] = [h_show as HANDLE, h_quit as HANDLE, h_rel as HANDLE];
                let r = unsafe { WaitForMultipleObjects(3, handles.as_ptr(), 0, INFINITE) };
                if r == WAIT_OBJECT_0 {
                    super::tray::request_show_main();
                } else if r == WAIT_OBJECT_0 + 1 {
                    super::tray::request_quit();
                    break;
                } else if r == WAIT_OBJECT_0 + 2 {
                    super::tray::request_release_camera();
                } else {
                    break;
                }
            });
    }

    Some(InstanceGuard {
        _mutex_handle: mutex as usize,
        _event_show: ev_show as usize,
        _event_quit: ev_quit as usize,
        _event_release_cam: ev_rel_cam as usize,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_and_mutex_names_isolate_profiles_and_preserve_default() {
        assert_eq!(unix_socket_filename("default"), "zalux-r.sock");
        assert_eq!(unix_socket_filename("profile-2"), "zalux-r-profile-2.sock");
        assert_eq!(unix_socket_filename("work"), "zalux-r-work.sock");

        let (m0, s0, q0, r0) = windows_sync_names("default");
        assert_eq!(m0, "Local\\ZaluxSingleInstanceMutex_v1");
        assert_eq!(s0, "Local\\ZaluxShowMainEvent_v1");
        assert_eq!(q0, "Local\\ZaluxQuitEvent_v1");
        assert_eq!(r0, "Local\\ZaluxReleaseCamEvent_v1");

        let (m2, s2, q2, r2) = windows_sync_names("profile-2");
        assert_ne!(m0, m2);
        assert_ne!(s0, s2);
        assert_ne!(q0, q2);
        assert_ne!(r0, r2);
        assert!(m2.ends_with("_profile-2"));
    }
}
