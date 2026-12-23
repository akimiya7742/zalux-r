//! Điều phối đa hồ sơ phía desktop shell (CLI `--profile`, mở tiến trình độc lập,
//! chuyển cửa sổ qua IPC và tổng hợp danh sách tài khoản cho Tray / Menu Avatar).

use std::process::{Command, Stdio};

use tracing::warn;
pub use zalo_app::profile::{
    DEFAULT_PROFILE_ID, MAX_PROFILES, ProfileEntry, RuntimeStatus, active_profile_id,
    is_default_profile, validate_profile_id,
};

use super::single_instance::{self, ProfileIpcCmd};

/// Bản ghi gọn cho UI (System Tray submenu & Avatar popover).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileMenuItem {
    pub id: String,
    pub name: String,
    pub uid: String,
    pub is_default: bool,
    pub is_current: bool,
    pub is_running: bool,
    pub unread: i64,
}

/// Phân tích tham số `--profile <id>` hoặc `--profile=<id>` từ danh sách đối số CLI.
pub fn parse_profile_arg_from<I, S>(args: I) -> Result<Option<String>, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut it = args.into_iter().skip(1);
    let mut found: Option<String> = None;
    while let Some(arg) = it.next() {
        let a = arg.as_ref();
        if a == "--profile" {
            let val = it
                .next()
                .ok_or_else(|| "Thiếu mã hồ sơ sau tham số --profile.".to_string())?;
            found = Some(validate_profile_id(val.as_ref())?);
        } else if let Some(val) = a.strip_prefix("--profile=") {
            found = Some(validate_profile_id(val)?);
        }
    }
    Ok(found)
}

/// Khởi tạo hồ sơ hiện hành từ đối số dòng lệnh (`--profile <id>`), đồng thời thực thi
/// giới hạn cứng `MAX_PROFILES = 3` ngay trước khi mở log, single-instance hay SQLCipher DB.
pub fn init_from_cli_args() -> Result<String, String> {
    let parsed = parse_profile_arg_from(std::env::args())?;
    let id = parsed.unwrap_or_else(|| DEFAULT_PROFILE_ID.to_string());
    if let Ok(root) = zalo_app::root_data_dir() {
        zalo_app::profile::ensure_profile_registered(&root, &id)?;
    }
    let active = zalo_app::profile::init_active_profile(&id)?;
    Ok(active.to_string())
}

/// Gắn hook chuyển giao thiết bị camera giữa các cửa sổ Zalux qua kênh IPC per-profile.
pub fn install_media_handoff_hook() {
    zalo_app::media_lock::set_handoff_hook(|kind, holder_profile_id| {
        if kind == zalo_app::media_lock::MediaDeviceKind::Camera {
            single_instance::send_command_to_profile(
                holder_profile_id,
                ProfileIpcCmd::ReleaseCamera,
            )
        } else {
            false
        }
    });
}

/// Khởi chạy một tiến trình Zalux độc lập cho `profile_id` (`zalux-r --profile <id>`).
pub fn spawn_profile_process(profile_id: &str) -> Result<(), String> {
    let clean = validate_profile_id(profile_id)?;
    let exe = std::env::current_exe().map_err(|e| format!("không xác định binary zalux-r: {e}"))?;
    let mut cmd = Command::new(exe);
    if clean != DEFAULT_PROFILE_ID {
        cmd.arg("--profile").arg(&clean);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }

    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("không thể mở cửa sổ cho hồ sơ '{clean}': {e}"))
}

/// Chuyển/hiện cửa sổ của `profile_id` nếu đang mở, hoặc khởi chạy tiến trình độc lập nếu đang đóng.
/// Trả `Ok(true)` nếu đã kích hoạt cửa sổ có sẵn, `Ok(false)` nếu vừa mở tiến trình mới.
pub fn activate_or_launch_profile(profile_id: &str) -> Result<bool, String> {
    let clean = validate_profile_id(profile_id)?;
    if clean == active_profile_id() {
        super::tray::request_show_main();
        return Ok(true);
    }
    if single_instance::send_command_to_profile(&clean, ProfileIpcCmd::Show) {
        return Ok(true);
    }
    spawn_profile_process(&clean)?;
    Ok(false)
}

/// Tạo một hồ sơ phụ mới (tối đa `MAX_PROFILES = 3`) và mở ngay cửa sổ độc lập để đăng nhập QR.
pub fn create_and_launch_new_profile() -> Result<ProfileEntry, String> {
    let root = zalo_app::root_data_dir()?;
    let entry = zalo_app::profile::allocate_new_profile(&root)?;
    if let Err(err) = spawn_profile_process(&entry.id) {
        // Không giữ lại hồ sơ rỗng nếu spawn tiến trình thất bại ngay lúc đầu.
        let _ = zalo_app::profile::remove_profile(&root, &entry.id);
        return Err(err);
    }
    super::tray::notify_shared_state_changed();
    Ok(entry)
}

/// Xoá một hồ sơ phụ đã đóng (giải phóng 1 slot trong giới hạn 3 hồ sơ + dọn dữ liệu & Keyring).
pub fn remove_secondary_profile(profile_id: &str) -> Result<(), String> {
    let root = zalo_app::root_data_dir()?;
    zalo_app::profile::remove_profile(&root, profile_id)?;
    super::tray::notify_shared_state_changed();
    Ok(())
}

/// Dựng danh sách hồ sơ mới nhất kèm trạng thái đang mở & số tin chưa đọc (đọc từ đĩa — nên chạy ở nền hoặc trên luồng tray).
pub fn snapshot_profiles(is_en: bool) -> Vec<ProfileMenuItem> {
    let Ok(root) = zalo_app::root_data_dir() else {
        return vec![ProfileMenuItem {
            id: active_profile_id().to_string(),
            name: if is_en {
                "Main account".to_string()
            } else {
                "Tài khoản chính".to_string()
            },
            uid: String::new(),
            is_default: is_default_profile(),
            is_current: true,
            is_running: true,
            unread: super::tray::unread_total(),
        }];
    };
    let reg = zalo_app::profile::load_registry(&root);
    let live = zalo_app::profile::list_live_statuses(&root);
    let current_id = active_profile_id();
    let local_unread = super::tray::unread_total();

    reg.profiles
        .iter()
        .enumerate()
        .map(|(idx, entry)| {
            let live_st = live.iter().find(|s| s.profile_id == entry.id);
            let is_current = entry.id == current_id;
            let is_running = is_current || live_st.is_some();
            let unread = if is_current {
                local_unread
            } else {
                live_st.map(|s| s.unread.max(0)).unwrap_or(0)
            };
            let name = live_st
                .map(|s| s.display_name.trim())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| entry.best_name(idx + 1, is_en));
            let uid = live_st
                .map(|s| s.uid.trim())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| entry.uid.clone());
            ProfileMenuItem {
                id: entry.id.clone(),
                name,
                uid,
                is_default: entry.id == DEFAULT_PROFILE_ID,
                is_current,
                is_running,
                unread,
            }
        })
        .collect()
}

/// Số tiến trình hồ sơ Zalux đang chạy song song (ít nhất 1 = tiến trình hiện tại).
pub fn running_profile_count() -> usize {
    let Ok(root) = zalo_app::root_data_dir() else {
        return 1;
    };
    let live = zalo_app::profile::list_live_statuses(&root);
    let has_self = live.iter().any(|s| s.profile_id == active_profile_id());
    live.len() + usize::from(!has_self)
}

/// Tổng số tin chưa đọc gộp từ mọi hồ sơ đang chạy cho icon System Tray duy nhất.
pub fn total_unread_across_profiles(local_unread: i64) -> i64 {
    let local = local_unread.max(0);
    let Ok(root) = zalo_app::root_data_dir() else {
        return local;
    };
    let current_id = active_profile_id();
    let peer_unread: i64 = zalo_app::profile::list_live_statuses(&root)
        .into_iter()
        .filter(|s| s.profile_id != current_id)
        .map(|s| s.unread.max(0))
        .sum();
    local.saturating_add(peer_unread)
}

/// Cập nhật siêu dữ liệu hiển thị (`uid`, `display_name`) và trạng thái runtime (`unread`, `in_call`)
/// cho hồ sơ hiện tại, rồi báo Tray Host làm mới badge/menu.
pub fn sync_local_identity_and_status(
    uid: &str,
    display_name: &str,
    unread: i64,
    in_call: bool,
) {
    let Ok(root) = zalo_app::root_data_dir() else {
        return;
    };
    let id = active_profile_id();
    if let Err(err) = zalo_app::profile::update_profile_identity(&root, id, uid, display_name) {
        warn!("[profile] không thể cập nhật profiles.json: {err}");
    }
    let st = RuntimeStatus {
        profile_id: id.to_string(),
        pid: std::process::id(),
        display_name: display_name.trim().to_string(),
        uid: uid.trim().to_string(),
        unread: unread.max(0),
        in_call,
        updated_ms: 0,
    };
    if let Err(err) = zalo_app::profile::write_runtime_status(&root, &st) {
        warn!("[profile] không thể cập nhật runtime status: {err}");
    }
    super::tray::notify_shared_state_changed();
}

/// Cập nhật nhanh riêng số tin chưa đọc vào trạng thái runtime và thông báo Tray Host.
pub fn sync_local_unread_status(unread: i64) {
    let Ok(root) = zalo_app::root_data_dir() else {
        return;
    };
    let id = active_profile_id();
    let existing = zalo_app::profile::list_live_statuses(&root)
        .into_iter()
        .find(|s| s.profile_id == id);
    let (display_name, uid, in_call) = match existing {
        Some(prev) => (prev.display_name, prev.uid, prev.in_call),
        None => {
            let reg = zalo_app::profile::load_registry(&root);
            let entry = reg.profiles.into_iter().find(|p| p.id == id);
            (
                entry.as_ref().map(|e| e.display_name.clone()).unwrap_or_default(),
                entry.map(|e| e.uid).unwrap_or_default(),
                false,
            )
        }
    };
    let st = RuntimeStatus {
        profile_id: id.to_string(),
        pid: std::process::id(),
        display_name,
        uid,
        unread: unread.max(0),
        in_call,
        updated_ms: 0,
    };
    let _ = zalo_app::profile::write_runtime_status(&root, &st);
    super::tray::notify_shared_state_changed();
}

/// Gửi lệnh `QUIT` để tắt sạch tiến trình của một tài khoản khác đang chạy,
/// chờ ngắn để khoá sống được giải phóng rồi báo Tray Host cập nhật lại badge/menu.
pub fn stop_running_profile(profile_id: &str) -> Result<(), String> {
    let clean = validate_profile_id(profile_id)?;
    if clean == active_profile_id() {
        return Err("Không thể tắt tài khoản hiện tại bằng nút này.".to_string());
    }
    if !single_instance::send_command_to_profile(&clean, ProfileIpcCmd::Quit) {
        return Err("Tài khoản này không còn đang chạy.".to_string());
    }
    if let Ok(root) = zalo_app::root_data_dir() {
        for _ in 0..15 {
            if !zalo_app::profile::is_profile_live(&root, &clean) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    super::tray::notify_shared_state_changed();
    Ok(())
}

/// Gửi lệnh `QUIT` tới toàn bộ các tiến trình hồ sơ Zalux khác đang chạy.
pub fn quit_all_other_profiles() {
    let Ok(root) = zalo_app::root_data_dir() else {
        return;
    };
    let current_id = active_profile_id();
    for st in zalo_app::profile::list_live_statuses(&root) {
        if st.profile_id != current_id {
            let _ = single_instance::send_command_to_profile(&st.profile_id, ProfileIpcCmd::Quit);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_profile_arg_supports_space_and_equals_forms() {
        assert_eq!(parse_profile_arg_from(["zalux-r"]).unwrap(), None);
        assert_eq!(
            parse_profile_arg_from(["zalux-r", "--profile", "work"]).unwrap(),
            Some("work".to_string())
        );
        assert_eq!(
            parse_profile_arg_from(["zalux-r", "--profile=Profile-2"]).unwrap(),
            Some("profile-2".to_string())
        );
        assert!(parse_profile_arg_from(["zalux-r", "--profile"]).is_err());
        assert!(parse_profile_arg_from(["zalux-r", "--profile", "../bad"]).is_err());
    }
}
