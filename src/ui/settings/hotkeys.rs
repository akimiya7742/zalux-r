//! Mục Phím tắt chuyên sâu (S5): danh mục 9 hành động, formatter theo OS,
//! parser tổ hợp phím từ keystroke và giao diện tab + Live Key Recorder.

use super::*;
use crate::system::hotkey_probe::{probe_tooltip, HotkeyProbeStatus};
use crate::system::window_state::HotkeyPrefs;
use std::collections::HashMap;

/// Nhóm hành động phím tắt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HotkeyGroup {
    Navigation,
    Screenshot,
    SystemSecurity,
}

impl HotkeyGroup {
    pub(super) fn label(self, lang: Lang) -> &'static str {
        match self {
            Self::Navigation => t(lang, "Điều hướng & Tìm kiếm", "Navigation & Search"),
            Self::Screenshot => t(lang, "Chụp màn hình", "Screenshot"),
            Self::SystemSecurity => t(lang, "Hệ thống & Bảo mật", "System & Security"),
        }
    }
}

/// 9 hành động tương ứng 9 trường của [`HotkeyPrefs`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum HotkeyAction {
    FindInChat,
    FindGlobal,
    QuickSwitch,
    ToggleSidebar,
    OpenSettings,
    LockApp,
    ScreenshotWithZalux,
    ScreenshotHideZalux,
    QuitApp,
}

impl HotkeyAction {
    pub(super) fn all() -> [Self; 9] {
        [
            Self::FindInChat,
            Self::FindGlobal,
            Self::QuickSwitch,
            Self::ToggleSidebar,
            Self::OpenSettings,
            Self::LockApp,
            Self::ScreenshotWithZalux,
            Self::ScreenshotHideZalux,
            Self::QuitApp,
        ]
    }

    pub(super) fn from_field(field: &str) -> Option<Self> {
        Self::all().into_iter().find(|a| a.field_key() == field)
    }

    pub(super) fn field_key(self) -> &'static str {
        match self {
            Self::FindInChat => "find_in_chat",
            Self::FindGlobal => "find_global",
            Self::QuickSwitch => "quick_switch",
            Self::ToggleSidebar => "toggle_sidebar",
            Self::OpenSettings => "open_settings",
            Self::LockApp => "lock_app",
            Self::ScreenshotWithZalux => "screenshot_with_zalux",
            Self::ScreenshotHideZalux => "screenshot_hide_zalux",
            Self::QuitApp => "quit_app",
        }
    }

    pub(super) fn group(self) -> HotkeyGroup {
        match self {
            Self::FindInChat
            | Self::FindGlobal
            | Self::QuickSwitch
            | Self::ToggleSidebar => HotkeyGroup::Navigation,
            Self::ScreenshotWithZalux | Self::ScreenshotHideZalux => HotkeyGroup::Screenshot,
            Self::OpenSettings | Self::LockApp | Self::QuitApp => HotkeyGroup::SystemSecurity,
        }
    }

    pub(super) fn label(self, lang: Lang) -> &'static str {
        match self {
            Self::FindInChat => t(lang, "Tìm trong hội thoại", "Find in conversation"),
            Self::FindGlobal => t(lang, "Tìm toàn cục", "Global search"),
            Self::QuickSwitch => t(lang, "Chuyển nhanh hội thoại", "Quick switch"),
            Self::ToggleSidebar => t(lang, "Thu gọn / mở danh sách chat", "Toggle chat list"),
            Self::OpenSettings => t(lang, "Mở Thiết lập", "Open Settings"),
            Self::LockApp => t(lang, "Khoá ứng dụng", "Lock app"),
            Self::ScreenshotWithZalux => {
                t(lang, "Chụp màn hình (kèm Zalux)", "Screenshot (with Zalux)")
            }
            Self::ScreenshotHideZalux => {
                t(lang, "Chụp màn hình (ẩn Zalux)", "Screenshot (hide Zalux)")
            }
            Self::QuitApp => t(lang, "Thoát ứng dụng", "Quit app"),
        }
    }

    pub(super) fn desc(self, lang: Lang) -> &'static str {
        match self {
            Self::FindInChat => t(
                lang,
                "Tìm từ khoá trong hội thoại đang mở",
                "Search keywords in the open conversation",
            ),
            Self::FindGlobal => t(
                lang,
                "Tìm tin nhắn và hội thoại trên toàn bộ tài khoản",
                "Search messages and chats across the whole account",
            ),
            Self::QuickSwitch => t(
                lang,
                "Mở tìm nhanh để nhảy tới hội thoại khác",
                "Open quick search to jump to another chat",
            ),
            Self::ToggleSidebar => t(
                lang,
                "Ẩn hoặc hiện lại cột danh sách hội thoại",
                "Hide or show the conversation list",
            ),
            Self::OpenSettings => t(
                lang,
                "Bật hoặc tắt hộp thoại Thiết lập Zalux",
                "Toggle the Zalux Settings dialog",
            ),
            Self::LockApp => t(
                lang,
                "Khoá ngay bằng mã PIN ứng dụng đã thiết lập",
                "Lock now with the configured app PIN",
            ),
            Self::ScreenshotWithZalux => t(
                lang,
                "Chọn vùng chụp và giữ cửa sổ Zalux trong ảnh",
                "Capture a region keeping the Zalux window",
            ),
            Self::ScreenshotHideZalux => t(
                lang,
                "Chọn vùng chụp và ẩn cửa sổ Zalux khỏi ảnh",
                "Capture a region hiding the Zalux window",
            ),
            Self::QuitApp => t(
                lang,
                "Thoát hẳn ứng dụng Zalux",
                "Quit Zalux completely",
            ),
        }
    }

    pub(super) fn default_combo(self) -> &'static str {
        HotkeyPrefs::default_for_field(self.field_key()).unwrap_or("")
    }

    pub(super) fn get(self, prefs: &HotkeyPrefs) -> &str {
        prefs.get_field(self.field_key()).unwrap_or("")
    }
}

/// Hiển thị combo đẹp theo OS: macOS dùng ký hiệu (`⌘ ⇧ F`), Linux/Windows dùng
/// chữ đầy đủ (`Ctrl + Shift + F`).
pub(super) fn format_combo_display(combo: &str, is_macos: bool) -> String {
    let normalized = HotkeyPrefs::normalize_combo(combo).unwrap_or_else(|| combo.trim().to_ascii_lowercase());
    let tokens: Vec<&str> = normalized.split('+').filter(|s| !s.is_empty()).collect();
    if tokens.is_empty() {
        return String::new();
    }
    let Some((key, mods)) = tokens.split_last() else {
        return String::new();
    };
    let mut out: Vec<String> = Vec::with_capacity(tokens.len());
    for m in mods.iter().copied() {
        out.push(
            match (m, is_macos) {
                ("mod", true) => "⌘".to_string(),
                ("mod", false) | ("ctrl", false) => "Ctrl".to_string(),
                ("ctrl", true) => "⌃".to_string(),
                ("alt", true) => "⌥".to_string(),
                ("alt", false) => "Alt".to_string(),
                ("shift", true) => "⇧".to_string(),
                ("shift", false) => "Shift".to_string(),
                (other, _) => other.to_string(),
            },
        );
    }
    out.push(match *key {
        "escape" => "Esc".to_string(),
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
        out.join(" ")
    } else {
        out.join(" + ")
    }
}

/// Dựng combo chuẩn hoá từ một keystroke đang ghi. Phím modifier đứng một mình
/// hoặc không có modifier nào → `None` (trừ `Escape` dùng để huỷ ghi, caller
/// kiểm tra trước khi gọi hàm này).
#[allow(clippy::too_many_arguments)]
pub(super) fn combo_from_keystroke(
    key: &str,
    ctrl: bool,
    platform: bool,
    alt: bool,
    shift: bool,
    is_macos: bool,
) -> Option<String> {
    let lowered = key.trim().to_ascii_lowercase();
    if lowered.is_empty()
        || matches!(
            lowered.as_str(),
            "control"
                | "ctrl"
                | "shift"
                | "alt"
                | "option"
                | "platform"
                | "super"
                | "meta"
                | "cmd"
                | "command"
                | "function"
                | "fn"
                | "escape"
                | "esc"
        )
    {
        return None;
    }
    let key_part = if lowered == " " {
        "space".to_string()
    } else if lowered == "esc" {
        "escape".to_string()
    } else {
        lowered
    };
    let (want_mod, want_ctrl) = if is_macos {
        (platform, ctrl)
    } else {
        // Linux/Windows: Ctrl là phím chính, chuẩn hoá thành `mod`.
        (ctrl, false)
    };
    if !want_mod && !want_ctrl && !alt && !shift {
        return None;
    }
    let mut parts: Vec<&str> = Vec::with_capacity(5);
    if want_mod {
        parts.push("mod");
    }
    if want_ctrl {
        parts.push("ctrl");
    }
    if alt {
        parts.push("alt");
    }
    if shift {
        parts.push("shift");
    }
    parts.push(key_part.as_str());
    HotkeyPrefs::normalize_combo(&parts.join("+"))
}

/// Chấm tròn 7×7px báo trạng thái khả dụng phím tắt kiểu ShareX kèm tooltip.
pub(super) fn hotkey_status_dot(
    id: impl Into<SharedString>,
    status: Option<HotkeyProbeStatus>,
    lang: Lang,
    pal: Palette,
) -> AnyElement {
    let tip = match status {
        Some(status) => probe_tooltip(status, lang),
        None => t(
            lang,
            "Đang kiểm tra khả dụng phím tắt…",
            "Checking shortcut availability…",
        ),
    };
    let color = match status {
        Some(HotkeyProbeStatus::Available) => pal.green,
        Some(HotkeyProbeStatus::TakenBySystem) => pal.danger,
        Some(HotkeyProbeStatus::LikelyReservedByOs | HotkeyProbeStatus::ConflictInternal) => {
            pal.amber
        }
        None => pal.border_strong,
    };
    div()
        .id(id.into())
        .size(px(7.0))
        .rounded_full()
        .flex_shrink_0()
        .bg(color)
        .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn group_card(
    title: &'static str,
    actions: &[HotkeyAction],
    probes: &HashMap<&'static str, HotkeyProbeStatus>,
    lang: Lang,
    cfg: &window_state::ShellSettings,
    pal: Palette,
    recording: Option<HotkeyAction>,
    store: &Entity<AppStore>,
    cx: &mut Context<SettingsModalView>,
) -> AnyElement {
    let mut card = div()
        .w_full()
        .rounded(px(12.0))
        .bg(pal.surface)
        .border_1()
        .border_color(pal.border)
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(
            div()
                .px(px(12.0))
                .py(px(8.0))
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.muted)
                .whitespace_nowrap()
                .truncate()
                .child(title),
        );
    for (idx, action) in actions.iter().enumerate() {
        let action = *action;
        let current = action.get(&cfg.hotkeys).to_string();
        let is_default = current == action.default_combo();
        let is_recording = recording == Some(action);
        let display = if is_recording {
            t(lang, "Nhấn tổ hợp phím…", "Press shortcut…").to_string()
        } else {
            format_combo_display(&current, cfg!(target_os = "macos"))
        };
        let store_reset = store.clone();
        let field = action.field_key();
        let def = action.default_combo();
        let pill_id = format!("set-hotkey-pill-{}", action.field_key());

        let mut pill = div()
            .id(SharedString::from(pill_id))
            .px(px(10.0))
            .py(px(5.0))
            .rounded(px(8.0))
            .bg(if is_recording {
                pal.accent_soft
            } else {
                pal.surface2
            })
            .border_1()
            .border_color(if is_recording {
                pal.accent
            } else {
                pal.border
            })
            .text_size(px(12.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(if is_recording {
                pal.accent_fg
            } else {
                pal.text
            })
            .whitespace_nowrap()
            .flex_shrink_0()
            .cursor_pointer()
            .hover(move |s| s.border_color(pal.accent))
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.start_hotkey_recording(action, window, cx);
            }))
            .child(display);
        if is_recording {
            pill = pill.child(
                div()
                    .ml(px(6.0))
                    .child(icon(IconKind::Keyboard, 12.0, pal.accent_fg)),
            );
        }
        let status_dot = hotkey_status_dot(
            SharedString::from(format!("set-hotkey-dot-{}", action.field_key())),
            probes.get(action.field_key()).copied(),
            lang,
            pal,
        );

        let mut row = div()
            .w_full()
            .px(px(12.0))
            .py(px(8.0))
            .when(idx > 0, |d| d.border_t_1().border_color(pal.line_soft))
            .flex()
            .items_center()
            .gap(px(10.0))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text)
                            .whitespace_nowrap()
                            .truncate()
                            .child(action.label(lang)),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(pal.muted)
                            .whitespace_normal()
                            .child(action.desc(lang)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .flex_shrink_0()
                    .child(status_dot)
                    .child(pill),
            );
        if !is_default {
            row = row.child(
                div()
                    .id(SharedString::from(format!(
                        "set-hotkey-reset-{}",
                        action.field_key()
                    )))
                    .size(px(26.0))
                    .rounded(px(8.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .tooltip(move |window, cx| {
                        Tooltip::new(create_tooltip_text(lang)).build(window, cx)
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        let mut inner = serde_json::Map::new();
                        inner.insert(
                            field.to_string(),
                            serde_json::Value::String(def.to_string()),
                        );
                        apply_shell_patch(
                            &store_reset,
                            serde_json::json!({ "hotkeys": inner }),
                            Some(window),
                            cx,
                        );
                        this.refresh_hotkey_probes(cx);
                    }))
                    .child(icon(IconKind::RotateCw, 12.5, pal.muted)),
            );
        }
        card = card.child(row);
    }
    card.into_any_element()
}

fn create_tooltip_text(lang: Lang) -> &'static str {
    t(lang, "Khôi phục phím tắt mặc định", "Restore default shortcut")
}

impl SettingsModalView {
    pub(super) fn start_hotkey_recording(
        &mut self,
        action: HotkeyAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.recording_hotkey == Some(action) {
            self.recording_hotkey = None;
        } else {
            self.recording_hotkey = Some(action);
        }
        self.hotkey_conflict = None;
        if self.recording_hotkey.is_some() {
            window.focus(&self.focus_handle, cx);
        }
        cx.notify();
    }

    pub(super) fn cancel_hotkey_recording(&mut self, cx: &mut Context<Self>) {
        self.recording_hotkey = None;
        self.hotkey_conflict = None;
        cx.notify();
    }

    /// Ghi đè phím trùng: hoán đổi combo của hai hành động để không còn trùng lặp.
    pub(super) fn confirm_hotkey_overwrite(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((action, combo, conflict_field)) = self.hotkey_conflict.take() else {
            return;
        };
        let old_target = self
            .store
            .read(cx)
            .shell_settings
            .hotkeys
            .get_field(action.field_key())
            .unwrap_or_default()
            .to_string();
        let mut inner = serde_json::Map::new();
        inner.insert(
            action.field_key().to_string(),
            serde_json::Value::String(combo),
        );
        if let Some(old) = HotkeyPrefs::normalize_combo(&old_target) {
            inner.insert(
                conflict_field.to_string(),
                serde_json::Value::String(old),
            );
        }
        self.recording_hotkey = None;
        apply_shell_patch(
            &self.store,
            serde_json::json!({ "hotkeys": inner }),
            Some(window),
            cx,
        );
        self.refresh_hotkey_probes(cx);
        cx.notify();
    }

    pub(super) fn is_recording_hotkey(&self) -> bool {
        self.recording_hotkey.is_some()
    }

    /// Xử lý keystroke trong lúc ghi phím tắt; `true` nếu đã tiêu thụ phím.
    pub(super) fn handle_recording_key_down(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(action) = self.recording_hotkey else {
            return false;
        };
        let key = event.keystroke.key.as_str();
        if key.eq_ignore_ascii_case("escape") {
            self.cancel_hotkey_recording(cx);
            return true;
        }
        let m = &event.keystroke.modifiers;
        let Some(combo) = combo_from_keystroke(
            key,
            m.control,
            m.platform,
            m.alt,
            m.shift,
            cfg!(target_os = "macos"),
        ) else {
            // Modifier đứng một mình / phím đơn: tiêu thụ để không kích hoạt shortcut nền.
            return true;
        };
        let prefs = self.store.read(cx).shell_settings.hotkeys.clone();
        if let Some(conflict_field) = prefs.find_conflict(action.field_key(), &combo) {
            self.hotkey_conflict = Some((action, combo, conflict_field));
            cx.notify();
            return true;
        }
        let mut inner = serde_json::Map::new();
        inner.insert(
            action.field_key().to_string(),
            serde_json::Value::String(combo),
        );
        self.recording_hotkey = None;
        self.hotkey_conflict = None;
        apply_shell_patch(
            &self.store,
            serde_json::json!({ "hotkeys": inner }),
            Some(window),
            cx,
        );
        self.refresh_hotkey_probes(cx);
        cx.notify();
        true
    }

    fn conflict_banner(&self, lang: Lang, pal: Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (action, combo, conflict_field) = self.hotkey_conflict.clone()?;
        let conflict_action = HotkeyAction::from_field(conflict_field)?;
        let text = if lang.is_en() {
            format!(
                "\"{}\" is already used by \"{}\". Overwrite it?",
                format_combo_display(&combo, cfg!(target_os = "macos")),
                conflict_action.label(lang)
            )
        } else {
            format!(
                "Tổ hợp \"{}\" đã được dùng cho \"{}\". Ghi đè?",
                format_combo_display(&combo, cfg!(target_os = "macos")),
                conflict_action.label(lang)
            )
        };
        let _ = action;
        Some(
            div()
                .w_full()
                .px(px(12.0))
                .py(px(10.0))
                .rounded(px(12.0))
                .bg(pal.accent_soft)
                .border_1()
                .border_color(pal.accent)
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .items_start()
                        .gap(px(8.0))
                        .child(icon(IconKind::Keyboard, 14.0, pal.accent_fg))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .text_size(px(12.0))
                                .text_color(pal.text)
                                .whitespace_normal()
                                .child(text),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .id("set-hotkey-conflict-overwrite")
                                .px(px(10.0))
                                .py(px(5.0))
                                .rounded(px(8.0))
                                .bg(pal.accent)
                                .text_color(pal.accent_ink)
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .cursor_pointer()
                                .hover(move |s| s.bg(pal.accent2))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.confirm_hotkey_overwrite(window, cx);
                                }))
                                .child(t(lang, "Ghi đè", "Overwrite")),
                        )
                        .child(
                            div()
                                .id("set-hotkey-conflict-cancel")
                                .px(px(10.0))
                                .py(px(5.0))
                                .rounded(px(8.0))
                                .bg(pal.surface)
                                .border_1()
                                .border_color(pal.border)
                                .text_color(pal.text2)
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .cursor_pointer()
                                .hover(move |s| s.bg(pal.surface3))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.cancel_hotkey_recording(cx);
                                }))
                                .child(t(lang, "Huỷ", "Cancel")),
                        ),
                )
                .into_any_element(),
        )
    }

    pub(super) fn render_hotkeys_tab(
        &self,
        lang: Lang,
        cfg: &window_state::ShellSettings,
        pal: Palette,
        is_wide: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let nav_actions: Vec<HotkeyAction> = HotkeyAction::all()
            .into_iter()
            .filter(|a| a.group() == HotkeyGroup::Navigation)
            .collect();
        let shot_actions: Vec<HotkeyAction> = HotkeyAction::all()
            .into_iter()
            .filter(|a| a.group() == HotkeyGroup::Screenshot)
            .collect();
        let sys_actions: Vec<HotkeyAction> = HotkeyAction::all()
            .into_iter()
            .filter(|a| a.group() == HotkeyGroup::SystemSecurity)
            .collect();

        let reset_all_store = self.store.clone();
        let header = div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .text_size(px(12.0))
                    .text_color(pal.muted)
                    .whitespace_normal()
                    .child(t(
                        lang,
                        "Bấm vào tổ hợp phím để ghi phím mới · Esc để huỷ",
                        "Click a shortcut to record a new one · Esc to cancel",
                    )),
            )
            .child(
                div()
                    .id("set-hotkey-reset-all")
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(8.0))
                    .bg(pal.surface2)
                    .border_1()
                    .border_color(pal.border)
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .flex_shrink_0()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(pal.text2)
                    .whitespace_nowrap()
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3).text_color(pal.text))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.recording_hotkey = None;
                        this.hotkey_conflict = None;
                        let value = serde_json::to_value(HotkeyPrefs::default())
                            .unwrap_or(serde_json::Value::Null);
                        apply_shell_patch(
                            &reset_all_store,
                            serde_json::json!({ "hotkeys": value }),
                            Some(window),
                            cx,
                        );
                        this.refresh_hotkey_probes(cx);
                    }))
                    .child(icon(IconKind::RotateCw, 12.5, pal.muted))
                    .child(t(lang, "Khôi phục mặc định", "Restore defaults")),
            );

        let conflict = self.conflict_banner(lang, pal, cx);
        let recording = self.recording_hotkey;

        let nav_card = group_card(
            HotkeyGroup::Navigation.label(lang),
            &nav_actions,
            &self.hotkey_probe_results,
            lang,
            cfg,
            pal,
            recording,
            &self.store,
            cx,
        );
        let shot_card = group_card(
            HotkeyGroup::Screenshot.label(lang),
            &shot_actions,
            &self.hotkey_probe_results,
            lang,
            cfg,
            pal,
            recording,
            &self.store,
            cx,
        );
        let sys_card = group_card(
            HotkeyGroup::SystemSecurity.label(lang),
            &sys_actions,
            &self.hotkey_probe_results,
            lang,
            cfg,
            pal,
            recording,
            &self.store,
            cx,
        );

        let mut outer = div().w_full().flex().flex_col().gap(px(10.0)).child(header);
        if is_wide {
            let mut right_col = div()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(sys_card);
            if let Some(banner) = conflict {
                right_col = right_col.child(banner);
            }
            outer = outer.child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(16.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .flex()
                            .flex_col()
                            .gap(px(10.0))
                            .child(nav_card)
                            .child(shot_card),
                    )
                    .child(right_col),
            );
        } else {
            outer = outer.child(nav_card).child(shot_card).child(sys_card);
            if let Some(banner) = conflict {
                outer = outer.child(banner);
            }
        }
        outer.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{combo_from_keystroke, format_combo_display};

    #[test]
    fn format_combo_display_is_os_specific() {
        assert_eq!(format_combo_display("mod+shift+f", true), "⌘ ⇧ F");
        assert_eq!(format_combo_display("mod+f", true), "⌘ F");
        assert_eq!(format_combo_display("ctrl+q", true), "⌃ Q");
        assert_eq!(
            format_combo_display("mod+shift+f", false),
            "Ctrl + Shift + F"
        );
        assert_eq!(format_combo_display("mod+,", false), "Ctrl + ,");
        assert_eq!(format_combo_display("mod+alt+s", false), "Ctrl + Alt + S");
    }

    #[test]
    fn combo_from_keystroke_builds_canonical_combo() {
        // Linux/Windows: Ctrl → `mod`.
        assert_eq!(
            combo_from_keystroke("f", true, false, false, false, false).as_deref(),
            Some("mod+f")
        );
        assert_eq!(
            combo_from_keystroke("F", true, false, false, true, false).as_deref(),
            Some("mod+shift+f")
        );
        // macOS: Cmd (`platform`) → `mod`, Ctrl thật giữ riêng.
        assert_eq!(
            combo_from_keystroke("f", false, true, false, false, true).as_deref(),
            Some("mod+f")
        );
        assert_eq!(
            combo_from_keystroke("q", true, false, false, false, true).as_deref(),
            Some("ctrl+q")
        );
        // Không modifier / modifier đứng một mình / Escape → None.
        assert_eq!(combo_from_keystroke("f", false, false, false, false, false), None);
        assert_eq!(combo_from_keystroke("control", true, false, false, false, false), None);
        assert_eq!(combo_from_keystroke("shift", false, false, false, true, false), None);
        assert_eq!(combo_from_keystroke("escape", false, false, false, false, false), None);
    }
}
