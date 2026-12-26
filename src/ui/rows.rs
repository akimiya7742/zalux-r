//! Gom nhóm tin nhắn thành hàng hiển thị: chia ngày, mốc giờ 30 phút,
//! cụm sticker (< 60s), avatar/nhãn người gửi chỉ ở hàng đầu nhóm (< 5 phút).
//!
//! Gom cụm tin nhắn liên tiếp cùng người gửi, album ảnh/sticker và chèn mốc thời gian.
//! (`buildMessageRows`) + mạch divider trong `MessageList.svelte`
//! (`listData`). Pure Rust, không chạm DOM → unit test được.

use crate::api::Message;
use crate::ui::common::day_of;

/// Khoảng cách tối đa giữa 2 tin cùng người gửi để gộp một nhóm (5 phút).
pub const GROUP_GAP_MS: i64 = 5 * 60 * 1000;
/// Khoảng cách tối đa giữa 2 sticker liên tiếp trong cụm (60 giây).
pub const STICKER_GAP_MS: i64 = 60 * 1000;
/// Khoảng cách tối đa giữa 2 ảnh gửi liên tiếp không có `group_layout_id` để gom cụm (12 giây).
pub const PHOTO_GAP_MS: i64 = 12 * 1000;
/// Ngưỡng chèn mốc giờ giữa 2 hàng cùng ngày (30 phút).
pub const TIME_GAP_MS: i64 = 30 * 60 * 1000;

#[derive(Clone, Debug, PartialEq)]
pub enum Row {
    /// Ngăn cách ngày ("Hôm nay" / "Hôm qua" / dd/mm).
    Day { ts: i64 },
    /// Mốc giờ giữa 2 hàng cùng ngày, cách nhau >= 30 phút.
    Time { ts: i64 },
    /// Một bong bóng tin. `idx` là index tin cuối của hàng trong `messages`
    /// (cụm sticker dùng idx sticker cuối, key giữ theo sticker đầu bên UI).
    Msg {
        idx: usize,
        /// Danh sách index toàn bộ sticker trong cụm (độ dài 1 nếu không phải
        /// cụm; index đầu là tin đầu cụm).
        run: Vec<usize>,
        mine: bool,
        system: bool,
        /// Hiện avatar (tin đến, lần đầu trong nhóm / cụm sticker).
        show_avatar: bool,
        /// Hiện tên người gửi (nhóm chat, tin đến, đầu nhóm).
        show_sender: bool,
        /// Tin đầu của nhóm cùng người gửi (< 5 phút).
        first_of_group: bool,
        /// Tin cuối của nhóm cùng người gửi (< 5 phút) — bo góc bất đối xứng tinh tế.
        last_of_group: bool,
    },
}

/// Phân loại chi tiết các thông báo/thẻ hệ thống trong hội thoại nhóm (kể cả tin ZInstant
/// `chat.webcontent(.v2)` có `m.rich` từ lịch sử/đồng bộ Zalo) để luôn căn giữa chiều ngang hội thoại.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupSystemKind {
    /// Thẻ "Bạn vừa tạo nhóm / Đặt tên nhóm / Vẫy tay chào / Xem mã QR tham gia nhóm".
    GroupCreated,
    /// Thẻ "Bạn đã đổi ảnh đại diện nhóm" (căn giữa kèm avatar tròn của nhóm).
    AvatarChanged { avatar_url: String, label: String },
    /// Thông báo hệ thống dạng pill căn giữa (thêm/xóa thành viên, rời nhóm, đổi tên/mô tả nhóm…).
    Notice(String),
}

fn collect_rich_plain_lines(r: &zalo_app::rich::RichMessage) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut push_unique = |raw: &str| {
        for part in raw.lines() {
            let t = part.trim();
            if t.is_empty() || t == "Thẻ Zalo" || t == "[Tin nhắn]" {
                continue;
            }
            if !lines.iter().any(|x| x == t) {
                lines.push(t.to_string());
            }
        }
    };
    push_unique(&r.title);
    push_unique(&r.subtitle);
    for blk in &r.blocks {
        match blk {
            zalo_app::rich::RichBlock::Heading(i)
            | zalo_app::rich::RichBlock::Paragraph(i) => push_unique(&i.plain()),
            zalo_app::rich::RichBlock::List(items) => {
                for it in items {
                    push_unique(&it.plain());
                }
            }
            zalo_app::rich::RichBlock::Table(rows) => {
                for (k, v) in rows {
                    push_unique(k);
                    push_unique(v);
                }
            }
            zalo_app::rich::RichBlock::Button { label, .. } => push_unique(label),
            zalo_app::rich::RichBlock::Image { .. } => {}
        }
    }
    lines
}

fn has_vi_diacritics(s: &str) -> bool {
    s.chars().any(|c| !c.is_ascii() && c.is_alphabetic())
}

fn pick_single_lang_notice(lines: &[String], lang: crate::i18n::Lang) -> String {
    if lines.is_empty() {
        return String::new();
    }
    if lines.len() == 1 {
        return lines[0].clone();
    }
    match lang {
        crate::i18n::Lang::Vi => {
            if let Some(vi) = lines.iter().find(|l| has_vi_diacritics(l)) {
                return vi.clone();
            }
        }
        crate::i18n::Lang::En => {
            if let Some(en) = lines.iter().find(|l| !has_vi_diacritics(l)) {
                return en.clone();
            }
        }
    }
    lines[0].clone()
}

/// Nhận diện mọi tin thông báo/thẻ hệ thống nhóm (thêm/xóa thành viên, đổi tên, đổi ảnh đại diện,
/// thẻ tạo nhóm mới) kể cả khi Zalo trả dưới dạng `chat.webcontent` / `chat.webcontent.v2` ZInstant.
pub fn detect_group_system_kind(
    m: &Message,
    is_group: bool,
    lang: crate::i18n::Lang,
) -> Option<GroupSystemKind> {
    detect_group_system_kind_with_rich(m, m.rich.as_ref(), is_group, lang)
}

/// Bản mở rộng nhận `RichMessage` đã hydrate từ cache ZInstant (`resolve_rich_for_msg`),
/// giúp căn giữa chuẩn mọi thông báo nhóm mà dữ liệu thật chỉ nằm sau khi tải `data_url`.
pub fn detect_group_system_kind_with_rich(
    m: &Message,
    rich_override: Option<&zalo_app::rich::RichMessage>,
    is_group: bool,
    lang: crate::i18n::Lang,
) -> Option<GroupSystemKind> {
    if m.attachment.is_some()
        || m.sticker.is_some()
        || m.kind == "recall"
        || m.kind == "chat.undo"
    {
        return None;
    }

    let rich = rich_override.or(m.rich.as_ref());
    let mut lines: Vec<String> = Vec::new();
    let txt_trim = m.text.trim();
    if !txt_trim.is_empty() && txt_trim != "Thẻ Zalo" && txt_trim != "[Tin nhắn]" {
        for part in txt_trim.lines() {
            let t = part.trim();
            if !t.is_empty() && !lines.iter().any(|x| x == t) {
                lines.push(t.to_string());
            }
        }
    }
    if let Some(r) = rich {
        for l in collect_rich_plain_lines(r) {
            if !lines.iter().any(|x| x == &l) {
                lines.push(l);
            }
        }
    }

    let combined = lines.join(" | ");
    let low = combined.to_lowercase();
    let raw_low = m.raw.to_lowercase();
    let is_web_or_sys_kind = rich.is_some()
        || matches!(
            m.kind.as_str(),
            "system"
                | "group.event"
                | "chat.webcontent"
                | "chat.webcontent.v2"
                | "chat.list.action"
                | "chat.list"
                | "msginfo.actionlist"
                | "chat.ecard"
                | "chat.recommended"
                | "chat.info"
                | "group.info"
                | "webchat"
                | "12"
                | "14"
                | "15"
                | "16"
                | "17"
                | "24"
                | "28"
                | "38"
                | "51"
                | "52"
                | "53"
                | "61"
        )
        || m.kind.starts_with("action.")
        || m.kind.starts_with("group.")
        || m.kind.starts_with("chat.list.");

    if !is_web_or_sys_kind {
        return None;
    }

    // Xác định nguồn gốc hệ thống chặt chẽ: KHÔNG coi `m.raw` bắt đầu bằng `{` (quote/RTF/mention
    // của tin `webchat` người dùng bình thường) là tin hệ thống.
    let is_user_quote_or_rtf = m.kind == "webchat"
        && rich.is_none()
        && (raw_low.contains("\"quote\"")
            || raw_low.contains("\"action\":\"rtf\"")
            || raw_low.contains("\"styles\""));
    let is_explicit_sys_marker = raw_low.contains("msginfo.actionlist")
        || raw_low.contains("zinstantdata")
        || raw_low.contains("forceshowmsginfo")
        || raw_low.contains("\"act_type\"")
        || raw_low.contains("\"act\":\"update_avatar\"")
        || raw_low.contains("\"act\":\"update_group\"")
        || raw_low.contains("\"act\":\"update\"")
        || raw_low.contains("\"act\":\"add_member\"")
        || raw_low.contains("\"act\":\"remove_member\"")
        || raw_low.contains("\"act\":\"leave\"")
        || raw_low.contains("\"act\":\"join\"")
        || raw_low.contains("\"act\":\"group_event\"")
        || raw_low.contains("action.group.")
        || raw_low.contains("action.msg.");
    let is_system_origin = !is_user_quote_or_rtf
        && (rich.is_some() || m.kind != "webchat" || is_explicit_sys_marker);

    // 1. Thẻ chào tạo nhóm mới (chỉ trong hội thoại nhóm + nguồn hệ thống/ZInstant)
    let is_created_card = is_group
        && is_system_origin
        && (low.contains("bạn vừa tạo nhóm")
            || low.contains("you just created group")
            || low.contains("you created the group")
            || low.contains("xem mã qr tham gia nhóm")
            || low.contains("view group invite qr code")
            || ((low.contains("đặt tên nhóm") || low.contains("set group name"))
                && (low.contains("vẫy tay chào") || low.contains("wave to hello"))));
    if is_created_card {
        return Some(GroupSystemKind::GroupCreated);
    }

    // 2. Thẻ đổi ảnh đại diện nhóm (chỉ trong hội thoại nhóm + nguồn hệ thống/ZInstant)
    let is_avatar_changed = is_group
        && is_system_origin
        && (low.contains("đổi ảnh đại diện nhóm")
            || low.contains("changed the group avatar")
            || low.contains("updated the group avatar")
            || low.contains("changed group avatar")
            || raw_low.contains("\"act\":\"update_avatar\""));
    if is_avatar_changed {
        let mut avatar_url = rich
            .map(|r| {
                let b = r.banner.trim();
                if !b.is_empty() {
                    b.to_string()
                } else {
                    r.blocks
                        .iter()
                        .find_map(|blk| match blk {
                            zalo_app::rich::RichBlock::Image { url, .. } if !url.trim().is_empty() => {
                                Some(url.trim().to_string())
                            }
                            _ => None,
                        })
                        .unwrap_or_default()
                }
            })
            .unwrap_or_default();
        if avatar_url.is_empty() {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&m.raw) {
                if let Some(u) = v
                    .get("avatar")
                    .or_else(|| v.get("avt"))
                    .and_then(|x| x.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    avatar_url = u.to_string();
                }
            }
        }
        let matching_lines: Vec<String> = lines
            .iter()
            .filter(|l| {
                let ll = l.to_lowercase();
                ll.contains("ảnh đại diện") || ll.contains("avatar")
            })
            .cloned()
            .collect();
        let mut label = if !matching_lines.is_empty() {
            pick_single_lang_notice(&matching_lines, lang)
        } else {
            crate::i18n::t(
                lang,
                "Bạn đã đổi ảnh đại diện nhóm",
                "You changed the group avatar",
            )
            .to_string()
        };
        let lbl_low = label.trim().to_lowercase();
        if lbl_low.starts_with("đã đổi ảnh đại diện nhóm") {
            if m.mine {
                label = format!("Bạn {}", label.trim());
            } else if !m.sender.trim().is_empty() {
                label = format!("{} {}", m.sender.trim(), label.trim());
            }
        }
        return Some(GroupSystemKind::AvatarChanged { avatar_url, label });
    }

    // 3. Các thông báo sự kiện nhóm & đổi hình nền
    let is_wallpaper_exact = matches!(
        low.trim(),
        "hình nền đã được thay đổi"
            | "hình nền đã được thay đổi."
            | "wallpaper has been changed"
    );
    let is_group_desc_exact = is_group
        && matches!(
            low.trim(),
            "mô tả nhóm được cập nhật"
                | "mô tả nhóm được cập nhật."
                | "mô tả nhóm đã được cập nhật"
                | "mô tả nhóm đã được cập nhật."
                | "group description updated"
        );
    let is_exact_sys_sentence = !is_user_quote_or_rtf && (is_wallpaper_exact || is_group_desc_exact);
    let is_group_event_text = is_exact_sys_sentence
        || (is_group
            && (m.kind == "group.event"
                || m.kind.starts_with("action.group.")
                || raw_low.contains("msginfo.actionlist")
                || low.contains("thêm vào nhóm")
                || low.contains("added to the group")
                || (low.contains("added ") && low.contains("to the group"))
                || low.contains("xóa khỏi nhóm")
                || low.contains("xoá khỏi nhóm")
                || low.contains("removed from the group")
                || (low.contains("removed ") && low.contains("from the group"))
                || low.contains("rời khỏi nhóm")
                || low.contains("left the group")
                || low.contains("đã tham gia nhóm")
                || low.contains("joined the group")
                || low.contains("đổi tên nhóm")
                || low.contains("changed the group name")
                || low.contains("renamed the group")
                || low.contains("cập nhật mô tả nhóm")
                || low.contains("mô tả nhóm được cập nhật")
                || low.contains("mô tả nhóm đã được cập nhật")
                || low.contains("updated the group description")
                || low.contains("hình nền đã được thay đổi")
                || low.contains("đã đổi hình nền")
                || low.contains("làm phó nhóm")
                || low.contains("gỡ quyền phó nhóm")
                || low.contains("trưởng nhóm mới")
                || low.contains("bị chặn khỏi nhóm")
                || low.contains("cài đặt nhóm")
                || low.contains("link tham gia nhóm")
                || low.contains("nhóm đã bị giải tán")));

    if is_group_event_text {
        if m.kind == "group.poll"
            || low.contains("bình chọn:")
            || m.raw.contains("pollDetail")
            || m.raw.contains("action.open.reminder")
        {
            return None;
        }
        if is_system_origin || is_exact_sys_sentence {
            let filtered: Vec<String> = lines
                .into_iter()
                .filter(|l| {
                    let ll = l.trim().to_lowercase();
                    !matches!(ll.as_str(), "thu hồi" | "recall" | "xem" | "view")
                })
                .collect();
            let clean = pick_single_lang_notice(&filtered, lang);
            if !clean.is_empty() {
                return Some(GroupSystemKind::Notice(clean));
            }
        }
    }

    None
}

/// Tin hệ thống: ghim/bỏ ghim/nhắc hẹn/nhắc việc/kết bạn mới/sự kiện nhóm… căn giữa, không bong bóng, không avatar.
/// Lưu ý: `chat.list.action` của OA (Báo Mới, Zalo OA, VinaPhone… với
/// `attType: "l.a.header.only"`) có `m.rich` renderable và KHÔNG phải tin hệ
/// thống — phải đi qua `RichCard` để hiển thị banner + tiêu đề + nút mở.
pub fn is_system(m: &Message) -> bool {
    is_system_in(m, true)
}

/// Biến thể có biết ngữ cảnh `is_group` và đọc thêm cache ZInstant đã hydrate (`peek_hydrated_rich_for_msg`),
/// giúp `build_rows` tách cụm avatar/tên người gửi chính xác ngay sau khi thông báo ZInstant nạp xong.
pub fn is_system_in(m: &Message, is_group: bool) -> bool {
    if m.kind == "recall" || m.kind == "chat.undo" {
        return false;
    }
    if m.kind == "system" || m.kind == "group.event" || m.kind.starts_with("action.") {
        return true;
    }
    let hydrated = m
        .rich
        .as_ref()
        .and_then(|r| crate::ui::rich::peek_hydrated_rich_for_msg(m, r));
    if detect_group_system_kind_with_rich(m, hydrated.as_ref(), is_group, crate::i18n::Lang::Vi)
        .is_some()
    {
        return true;
    }
    if m.kind == "chat.list.action" {
        let is_oa_card = m.rich.as_ref().is_some_and(|r| {
            r.renderable() && r.source != zalo_app::rich::RichSource::ActionText
        });
        return !is_oa_card;
    }
    if m.kind == "chat.webcontent"
        && (m.raw.contains("templateId=11397")
            || m.raw.contains("action.group.create.reminder")
            || m.raw.contains("action.group.edit.reminder")
            || m.raw.contains("action.group.delete.reminder")
            || m.raw.contains("action.task."))
    {
        return true;
    }
    // Thông báo ghim / bỏ ghim / nhắc hẹn / nhắc việc / kết bạn mới trên Zalo:
    // một số bản tin `webchat` / `chat.webcontent` không đính `msginfo.actionlist` mà chỉ có
    // payload `{"title": "... đã ghim tin nhắn ...", ...}` (khiến `m.rich` khác `None` nhưng không có ảnh/link).
    if m.attachment.is_none() && m.sticker.is_none() {
        let is_media_rich_card = m.rich.as_ref().is_some_and(|r| {
            r.renderable()
                && r.source != zalo_app::rich::RichSource::ActionText
                && (!r.banner.trim().is_empty() || !r.blocks.is_empty())
        });
        if !is_media_rich_card {
            let txt = m.text.trim();
            let low = txt.to_lowercase();
            let is_pin_notice = low.contains("đã ghim tin nhắn")
                || low.contains("đã bỏ ghim tin nhắn")
                || low.contains("pinned a message")
                || low.contains("unpinned a message");
            let is_rem_or_task_notice = (m.kind == "chat.webcontent" || m.raw.contains("forceShowMsgInfo"))
                && (low.contains("nhắc hẹn")
                    || low.contains("nhắc việc")
                    || low.contains("giao việc")
                    || low.contains("công việc")
                    || low.contains("reminder"));
            if m.raw.contains("msginfo.actionlist")
                || m.raw.contains("action.friend.")
                || m.raw.contains("action.msg.pin")
                || m.raw.contains("action.msg.unpin")
                || is_pin_notice
                || is_rem_or_task_notice
                || txt.contains("đã trở thành bạn bè")
                || txt.contains("are now friends")
            {
                return true;
            }
        }
    }
    false
}

/// Khoá gom nhóm: cùng chiều gửi + ưu tiên khớp `sender_uid`, fallback `sender`.
/// Không bao giờ gom 2 tin đến cùng có `sender` & `sender_uid` rỗng thành 1 người gửi!
pub fn same_sender(a: &Message, b: &Message) -> bool {
    if a.mine != b.mine {
        return false;
    }
    if a.mine {
        return true;
    }
    let ua = a.sender_uid.trim();
    let ub = b.sender_uid.trim();
    let ua = if ua == "0" { "" } else { ua };
    let ub = if ub == "0" { "" } else { ub };
    if !ua.is_empty() || !ub.is_empty() {
        return !ua.is_empty() && ua == ub;
    }
    let sa = a.sender.trim();
    let sb = b.sender.trim();
    if sa.is_empty() || sb.is_empty() {
        return false;
    }
    sa == sb
}

/// Cùng người gửi và cách nhau dưới 5 phút, cùng ngày.
pub fn same_group(a: &Message, b: &Message) -> bool {
    if !same_sender(a, b) {
        return false;
    }
    if a.ts <= 0 || b.ts <= 0 {
        return true;
    }
    if day_of(a.ts) != day_of(b.ts) {
        return false;
    }
    (b.ts - a.ts).abs() < GROUP_GAP_MS
}

/// Dựng danh sách hàng từ danh sách tin đã sort theo ts tăng dần.
pub fn build_rows(messages: &[Message], is_group: bool) -> Vec<Row> {
    let mut out: Vec<Row> = Vec::with_capacity(messages.len() + 4);
    if messages.is_empty() {
        return out;
    }

    // Bình chọn: create + mỗi lượt vote đều là 1 tin riêng. Gom lại, chỉ giữ
    // tin MỚI NHẤT của mỗi pollId để chỉ có 1 card giữa dòng chat.
    let mut latest_poll: std::collections::HashMap<i64, (i64, usize)> =
        std::collections::HashMap::new();
    for (idx, m) in messages.iter().enumerate() {
        if let Some(id) = crate::ui::bubbles::poll_of(m).map(|p| p.poll_id).filter(|id| *id > 0) {
            let e = latest_poll.entry(id).or_insert((m.ts, idx));
            if m.ts > e.0 {
                *e = (m.ts, idx);
            }
        }
    }
    let poll_keep: std::collections::HashSet<usize> =
        latest_poll.values().map(|(_, i)| *i).collect();

    // Key ngày cố định theo tin đầu (như reference `day:${threadId}`): nhãn
    // có thể đổi khi nạp tin cũ nhưng hàng divider không bị remount.
    out.push(Row::Day { ts: messages[0].ts });

    let mut prev_end_ts = messages[0].ts;
    let mut i = 0usize;
    while i < messages.len() {
        let m = &messages[i];
        // Poll cũ (đã có tin mới hơn cùng pollId) → bỏ, chỉ giữ 1 card.
        if let Some(id) = crate::ui::bubbles::poll_of(m).map(|p| p.poll_id).filter(|id| *id > 0) {
            if !poll_keep.contains(&i) {
                let _ = id;
                i += 1;
                continue;
            }
        }
        let mine = m.mine;

        if is_system_in(m, is_group) {
            push_dividers(&mut out, messages, i, i, prev_end_ts);
            out.push(Row::Msg {
                idx: i,
                run: vec![i],
                mine: false,
                system: true,
                show_avatar: false,
                show_sender: false,
                first_of_group: true,
                last_of_group: true,
            });
            prev_end_ts = m.ts;
            i += 1;
            continue;
        }

        // Gom chuỗi tin E2EE liên tiếp cùng ngày thành MỘT hàng pill (#105):
        // hội thoại đồng bộ từ điện thoại có thể chứa hàng chục placeholder khoá,
        // không kéo dài bong bóng trùng lặp cho từng tin.
        if !m.hidden
            && !matches!(m.kind.as_str(), "recall" | "chat.undo")
            && crate::api::is_e2ee_message(m)
        {
            let mut run = vec![i];
            let mut j = i;
            while j + 1 < messages.len() {
                let n = &messages[j + 1];
                if n.hidden
                    || matches!(n.kind.as_str(), "recall" | "chat.undo")
                    || day_of(n.ts) != day_of(m.ts)
                    || !crate::api::is_e2ee_message(n)
                {
                    break;
                }
                run.push(j + 1);
                j += 1;
            }
            push_dividers(&mut out, messages, i, j, prev_end_ts);
            out.push(Row::Msg {
                idx: j,
                run,
                mine,
                system: false,
                show_avatar: false,
                show_sender: false,
                first_of_group: true,
                last_of_group: true,
            });
            prev_end_ts = messages[j].ts;
            i = j + 1;
            continue;
        }

        if m.sticker.is_some() {
            // Gom cụm sticker: cùng người gửi, cùng ngày, cách nhau < 60s.
            let mut run = vec![i];
            let mut j = i;
            while j + 1 < messages.len() {
                let n = &messages[j + 1];
                if n.sticker.is_none() || !same_sender(m, n) {
                    break;
                }
                if day_of(n.ts) != day_of(m.ts) {
                    break;
                }
                if n.ts - messages[j].ts > STICKER_GAP_MS {
                    break;
                }
                run.push(j + 1);
                j += 1;
            }
            let last = *run.last().unwrap();
            push_dividers(&mut out, messages, i, last, prev_end_ts);
            out.push(Row::Msg {
                idx: last,
                run,
                mine,
                system: false,
                // Legacy Zalo: cụm sticker luôn có avatar đầu cụm, không nhãn tên.
                show_avatar: !mine,
                show_sender: false,
                first_of_group: true,
                last_of_group: true,
            });
            prev_end_ts = messages[last].ts;
            i = j + 1;
            continue;
        }

        if crate::api::is_groupable_photo(m) {
            // Gom cụm ảnh (album): ưu tiên cùng `group_layout_id` từ dữ liệu tin nhắn;
            // nếu ảnh cũ/mobile không gửi kèm `group_layout_id`, tự gom các ảnh liên tiếp
            // cùng người gửi cách nhau <= 12s (chốt cụm tại ảnh có caption để giữ text kèm cụm).
            let gid = crate::api::photo_group_meta(&m.raw).map(|(g, _)| g);
            let mut run = vec![i];
            let mut j = i;
            if let Some(ref g0) = gid {
                while j + 1 < messages.len() {
                    let n = &messages[j + 1];
                    if !crate::api::is_groupable_photo(n) || !same_sender(m, n) {
                        break;
                    }
                    let ngid = crate::api::photo_group_meta(&n.raw).map(|(g, _)| g);
                    if ngid.as_deref() != Some(g0.as_str()) {
                        break;
                    }
                    run.push(j + 1);
                    j += 1;
                }
                if run.len() > 1 {
                    run.sort_by_key(|&k| {
                        (
                            crate::api::photo_group_meta(&messages[k].raw)
                                .map(|(_, pos)| pos)
                                .unwrap_or(k),
                            k,
                        )
                    });
                }
            } else if crate::api::photo_caption_of(m).is_empty() {
                while j + 1 < messages.len() && run.len() < 12 {
                    let n = &messages[j + 1];
                    if !crate::api::is_groupable_photo(n) || !same_sender(m, n) {
                        break;
                    }
                    if crate::api::photo_group_meta(&n.raw).is_some() {
                        break;
                    }
                    if day_of(n.ts) != day_of(m.ts) {
                        break;
                    }
                    if (n.ts - messages[j].ts).abs() > PHOTO_GAP_MS {
                        break;
                    }
                    run.push(j + 1);
                    j += 1;
                    // Trong lô ảnh Zalo (vd. 3 ảnh + caption ở ảnh cuối), chốt cụm ngay sau ảnh mang caption.
                    if !crate::api::photo_caption_of(n).is_empty() {
                        break;
                    }
                }
            }
            if run.len() > 1 {
                let end_idx = j;
                let first = i == 0
                    || is_system_in(&messages[i - 1], is_group)
                    || messages[i - 1].sticker.is_some()
                    || !same_group(&messages[i - 1], m);
                let last = end_idx + 1 >= messages.len()
                    || is_system_in(&messages[end_idx + 1], is_group)
                    || messages[end_idx + 1].sticker.is_some()
                    || !same_group(&messages[end_idx], &messages[end_idx + 1]);
                push_dividers(&mut out, messages, i, end_idx, prev_end_ts);
                out.push(Row::Msg {
                    idx: end_idx,
                    run,
                    mine,
                    system: false,
                    show_avatar: !mine && first,
                    show_sender: !mine && is_group && first,
                    first_of_group: first,
                    last_of_group: last,
                });
                prev_end_ts = messages[end_idx].ts;
                i = end_idx + 1;
                continue;
            }
        }

        let first = i == 0
            || is_system_in(&messages[i - 1], is_group)
            || messages[i - 1].sticker.is_some()
            || !same_group(&messages[i - 1], m);
        let last = i + 1 >= messages.len()
            || is_system_in(&messages[i + 1], is_group)
            || messages[i + 1].sticker.is_some()
            || !same_group(m, &messages[i + 1]);
        push_dividers(&mut out, messages, i, i, prev_end_ts);
        out.push(Row::Msg {
            idx: i,
            run: vec![i],
            mine,
            system: false,
            show_avatar: !mine && first,
            show_sender: !mine && is_group && first,
            first_of_group: first,
            last_of_group: last,
        });
        prev_end_ts = m.ts;
        i += 1;
    }

    out
}

/// Trả về toàn bộ danh sách chỉ số tin thuộc cùng một cụm album ảnh/video chứa `idx`
/// (theo đúng luật gom cụm của [`build_rows`]). Nếu `idx` là tin đơn lẻ hoặc sticker → trả `[idx]`.
pub fn media_run_for_idx(messages: &[Message], is_group: bool, idx: usize) -> Vec<usize> {
    if idx >= messages.len() {
        return Vec::new();
    }
    if !crate::api::is_groupable_photo(&messages[idx]) {
        return vec![idx];
    }
    for row in build_rows(messages, is_group) {
        if let Row::Msg { run, .. } = row {
            if run.len() > 1 && run.contains(&idx) {
                return run;
            }
        }
    }
    vec![idx]
}

/// Chèn Day/Time divider trước hàng `[start..=end]` dựa tin đầu hàng và hàng
/// trước đó: khác ngày → Day; cùng ngày và gap >= 30 phút → Time.
fn push_dividers(out: &mut Vec<Row>, messages: &[Message], start: usize, end: usize, prev_end_ts: i64) {
    let Some(head) = messages.get(start) else {
        return;
    };
    if out.len() <= 1 || prev_end_ts <= 0 || head.ts <= 0 {
        return;
    }
    if day_of(head.ts) != day_of(prev_end_ts) {
        out.push(Row::Day { ts: head.ts });
    } else if head.ts - prev_end_ts >= TIME_GAP_MS {
        out.push(Row::Time { ts: head.ts });
    }
    let _ = end;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Message;

    fn msg(ts: i64, mine: bool, sender: &str, text: &str) -> Message {
        Message {
            ts,
            mine,
            sender: sender.into(),
            text: text.into(),
            kind: "webchat".into(),
            ..Default::default()
        }
    }

    fn sticker(ts: i64, mine: bool, sender: &str) -> Message {
        Message {
            ts,
            mine,
            sender: sender.into(),
            kind: "chat.sticker".into(),
            sticker: Some((ts, 1)),
            ..Default::default()
        }
    }

    fn rows_msg_indices(rows: &[Row]) -> Vec<usize> {
        rows.iter()
            .filter_map(|r| match r {
                Row::Msg { idx, .. } => Some(*idx),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn gan_ngay_dau_hang_luon_co_day_divider() {
        let list = vec![msg(1_700_000_000_000, false, "A", "hi")];
        let rows = build_rows(&list, false);
        assert_eq!(rows[0], Row::Day { ts: 1_700_000_000_000 });
        assert_eq!(rows_msg_indices(&rows), vec![0]);
    }

    #[test]
    fn e2ee_lien_tiep_gom_thanh_mot_hang_pill() {
        let t0 = 1_700_000_100_000;
        let mut e2ee = |ts: i64, mine: bool| {
            let mut m = msg(ts, mine, "A", "");
            m.raw = r#"{"e2eeStatus":1}"#.into();
            m
        };
        let list = vec![
            msg(t0, false, "A", "trước"),
            e2ee(t0 + 1_000, false),
            e2ee(t0 + 2_000, false),
            e2ee(t0 + 3_000, true),
            msg(t0 + 4_000, false, "A", "sau"),
        ];
        let rows = build_rows(&list, false);
        // Ba tin E2EE liên tiếp (kể cả khác người gửi) -> đúng một hàng pill.
        assert_eq!(rows_msg_indices(&rows), vec![0, 3, 4]);
        let pill = rows
            .iter()
            .find(|r| matches!(r, Row::Msg { idx: 3, .. }))
            .unwrap();
        assert!(matches!(
            pill,
            Row::Msg {
                run,
                show_avatar: false,
                show_sender: false,
                ..
            } if run.as_slice() == [1, 2, 3]
        ));
    }

    #[test]
    fn gong_cung_nguoi_gui_trong_5_phut() {
        let t0 = 1_700_000_100_000;
        let list = vec![
            msg(t0, false, "A", "1"),
            msg(t0 + 10_000, false, "A", "2"),
            msg(t0 + 6 * 60_000, false, "A", "3"),
        ];
        let rows = build_rows(&list, true);
        // dòng 0: đầu nhóm → avatar + nhãn; dòng 1: cùng nhóm → ẩn;
        // dòng 2: gap > 5 phút → mở nhóm mới.
        let first = rows.iter().find(|r| matches!(r, Row::Msg{idx:0,..})).unwrap();
        let second = rows.iter().find(|r| matches!(r, Row::Msg{idx:1,..})).unwrap();
        let third = rows.iter().find(|r| matches!(r, Row::Msg{idx:2,..})).unwrap();
        assert!(matches!(
            first,
            Row::Msg {
                show_avatar: true,
                show_sender: true,
                ..
            }
        ));
        assert!(matches!(
            second,
            Row::Msg {
                show_avatar: false,
                show_sender: false,
                ..
            }
        ));
        assert!(matches!(
            third,
            Row::Msg {
                show_avatar: true,
                show_sender: true,
                ..
            }
        ));
    }

    #[test]
    fn khac_nguoi_gui_khong_gom() {
        let t0 = 1_700_000_100_000;
        let list = vec![
            msg(t0, false, "A", "1"),
            msg(t0 + 1_000, false, "B", "2"),
        ];
        let rows = build_rows(&list, true);
        assert!(rows.iter().all(|r| matches!(
            r,
            Row::Msg {
                show_avatar: true,
                show_sender: true,
                ..
            } | Row::Day { .. }
        )));
    }

    #[test]
    fn moc_gio_30_phut_cung_ngay() {
        // ts cách nhau 31 phút, khác người gửi để không gộp nhóm.
        let t0 = 1_730_000_400_000; // một mốc cố định
        let list = vec![msg(t0, false, "A", "1"), msg(t0 + 31 * 60_000, true, "", "2")];
        let rows = build_rows(&list, false);
        assert!(rows.iter().any(|r| matches!(r, Row::Time { .. })));
    }

    #[test]
    fn gom_sticker_duoi_60_giay() {
        let t0 = 1_700_000_100_000;
        let list = vec![
            sticker(t0, false, "A"),
            sticker(t0 + 30_000, false, "A"),
            sticker(t0 + 45_000, false, "A"),
            sticker(t0 + 200_000, false, "A"),
        ];
        let rows = build_rows(&list, true);
        let clusters: Vec<&Vec<usize>> = rows
            .iter()
            .filter_map(|r| match r {
                Row::Msg { run, .. } if run.len() > 1 => Some(run),
                _ => None,
            })
            .collect();
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0], &vec![0, 1, 2]);
        assert_eq!(rows_msg_indices(&rows), vec![2, 3]);
    }

    #[test]
    fn tin_system_khong_avatar() {
        let t0 = 1_700_000_100_000;
        let mut sys = msg(t0 + 5_000, false, "", "đã ghim tin nhắn");
        sys.kind = "chat.list.action".into();
        let list = vec![msg(t0, false, "A", "hi"), sys];
        let rows = build_rows(&list, true);
        let sys_row = rows.iter().find(|r| matches!(r, Row::Msg{idx:1,..})).unwrap();
        assert!(matches!(
            sys_row,
            Row::Msg {
                system: true,
                show_avatar: false,
                show_sender: false,
                ..
            }
        ));
    }

    #[test]
    fn cum_tin_chi_hang_dau_co_avatar_va_ten() {
        let t0 = 1_700_000_100_000;
        let list = vec![
            msg(t0, false, "A", "1"),
            msg(t0 + 10_000, false, "A", "2"),
            msg(t0 + 20_000, false, "A", "3"),
        ];
        let rows = build_rows(&list, true);
        let flags: Vec<(bool, bool, bool)> = rows
            .iter()
            .filter_map(|r| match r {
                Row::Msg {
                    mine,
                    show_avatar,
                    show_sender,
                    ..
                } => Some((*mine, *show_avatar, *show_sender)),
                _ => None,
            })
            .collect();
        // Chỉ tin đầu cụm hiện avatar + tên; hai tin sau rỗng cả hai.
        assert_eq!(
            flags,
            vec![(false, true, true), (false, false, false), (false, false, false)]
        );
    }

    #[test]
    fn tin_minh_khong_hien_ten_va_avatar() {
        let t0 = 1_700_000_100_000;
        let list = vec![
            msg(t0, true, "", "1"),
            msg(t0 + 1_000, true, "", "2"),
        ];
        let rows = build_rows(&list, true);
        for row in rows.iter().filter(|r| matches!(r, Row::Msg { .. })) {
            if let Row::Msg {
                mine,
                show_avatar,
                show_sender,
                ..
            } = row
            {
                assert!(mine);
                assert!(!show_avatar, "tin của mình không có avatar người gửi");
                assert!(!show_sender, "tin của mình không có nhãn tên (bug cũ)");
            }
        }
    }

    #[test]
    fn ten_nguoi_gui_chi_hien_trong_nhom() {
        let t0 = 1_700_000_100_000;
        // 1-1: vẫn có avatar đầu nhóm nhưng không nhãn tên.
        let rows = build_rows(&[msg(t0, false, "An", "hi")], false);
        assert!(matches!(
            rows.iter().find(|r| matches!(r, Row::Msg { .. })).unwrap(),
            Row::Msg {
                show_avatar: true,
                show_sender: false,
                ..
            }
        ));
        // Nhóm: đủ cả hai.
        let rows = build_rows(&[msg(t0, false, "An", "hi")], true);
        assert!(matches!(
            rows.iter().find(|r| matches!(r, Row::Msg { .. })).unwrap(),
            Row::Msg {
                show_avatar: true,
                show_sender: true,
                ..
            }
        ));
    }

    fn photo(ts: i64, mine: bool, sender: &str, caption: &str, raw: &str) -> Message {
        Message {
            ts,
            mine,
            sender: sender.into(),
            text: "[Ảnh]".into(),
            kind: "chat.photo".into(),
            raw: raw.into(),
            attachment: Some(crate::api::Attachment {
                kind: "image".into(),
                url: "https://example.com/a.jpg".into(),
                thumb: "https://example.com/t.jpg".into(),
                href: "https://example.com/a.jpg".into(),
                title: caption.into(),
                size: 0,
                detail: caption.into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn photo_album_groups_by_group_layout_id_and_sorts_by_id_in_group() {
        let t0 = 1_700_000_100_000;
        let p2 = photo(
            t0 + 100,
            true,
            "",
            "Chú thích",
            r#"{"params":"{\"group_layout_id\":\"999\",\"id_in_group\":1,\"total_item_in_group\":2}"}"#,
        );
        let p1 = photo(
            t0 + 200,
            true,
            "",
            "",
            r#"{"params":"{\"group_layout_id\":\"999\",\"id_in_group\":0,\"total_item_in_group\":2}"}"#,
        );
        let rows = build_rows(&[p2, p1], false);
        let msg_rows: Vec<_> = rows.iter().filter(|r| matches!(r, Row::Msg { .. })).collect();
        assert_eq!(msg_rows.len(), 1, "2 ảnh cùng group_layout_id phải gom làm 1 hàng");
        match msg_rows[0] {
            Row::Msg { run, .. } => assert_eq!(run, &vec![1, 0], "phải sắp xếp theo id_in_group"),
            _ => unreachable!(),
        }
    }

    #[test]
    fn consecutive_photos_with_trailing_caption_group_into_one_cluster() {
        let t0 = 1_700_000_100_000;
        let msgs = vec![
            photo(t0, true, "", "", "{}"),
            photo(t0 + 300, true, "", "", "{}"),
            photo(t0 + 500, true, "", "ê", "{}"),
            photo(t0 + 900, true, "", "", "{}"),
        ];
        let rows = build_rows(&msgs, false);
        let msg_rows: Vec<_> = rows.iter().filter(|r| matches!(r, Row::Msg { .. })).collect();
        assert_eq!(msg_rows.len(), 2, "ảnh có caption phải chốt cụm 3 ảnh đầu, ảnh thứ 4 tách cụm mới");
        match msg_rows[0] {
            Row::Msg { run, .. } => assert_eq!(run, &vec![0, 1, 2]),
            _ => unreachable!(),
        }
    }

    #[test]
    fn distinct_sender_uids_with_identical_display_name_do_not_group() {
        let t0 = 1_700_000_100_000;
        let mut m1 = msg(t0, false, "Minh", "Xin chào");
        m1.sender_uid = "100001".into();
        let mut m2 = msg(t0 + 4_000, false, "Minh", "Mình cũng tên Minh");
        m2.sender_uid = "100002".into();

        assert!(!same_sender(&m1, &m2));
        assert!(!same_group(&m1, &m2));

        let rows = build_rows(&[m1, m2], true);
        let flags: Vec<(bool, bool, bool, bool)> = rows
            .iter()
            .filter_map(|r| match r {
                Row::Msg {
                    show_avatar,
                    show_sender,
                    first_of_group,
                    last_of_group,
                    ..
                } => Some((*show_avatar, *show_sender, *first_of_group, *last_of_group)),
                _ => None,
            })
            .collect();
        assert_eq!(
            flags,
            vec![(true, true, true, true), (true, true, true, true)],
            "2 thành viên khác sender_uid nhưng trùng tên 'Minh' tuyệt đối không được gom chung cụm"
        );
    }

    #[test]
    fn same_sender_uid_groups_even_when_display_name_changes() {
        let t0 = 1_700_000_100_000;
        let mut m1 = msg(t0, false, "Minh", "Tin 1");
        m1.sender_uid = "100001".into();
        let mut m2 = msg(t0 + 4_000, false, "Minh Nguyễn", "Tin 2");
        m2.sender_uid = "100001".into();

        assert!(same_sender(&m1, &m2));
        assert!(same_group(&m1, &m2));
    }

    #[test]
    fn multi_video_and_photo_album_resolves_full_media_run() {
        let t0 = 1_700_000_200_000;
        let mk_media = |ts: i64, kind: &str, att_kind: &str, url: &str| Message {
            ts,
            mine: true,
            kind: kind.into(),
            attachment: Some(crate::api::Attachment {
                kind: att_kind.into(),
                url: url.into(),
                href: url.into(),
                thumb: url.into(),
                title: String::new(),
                size: 0,
                detail: String::new(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let msgs = vec![
            msg(t0 - 10_000, true, "", "Mở đầu"),
            mk_media(t0, "chat.video.msg", "video", "https://cdn.zadn.vn/v1.mp4"),
            mk_media(t0 + 1_000, "chat.video.msg", "video", "https://cdn.zadn.vn/v2.mp4"),
            mk_media(t0 + 2_000, "chat.photo", "image", "https://cdn.zadn.vn/p3.jpg"),
        ];
        assert_eq!(media_run_for_idx(&msgs, false, 0), vec![0]);
        assert_eq!(media_run_for_idx(&msgs, false, 1), vec![1, 2, 3]);
        assert_eq!(media_run_for_idx(&msgs, false, 2), vec![1, 2, 3]);
        assert_eq!(media_run_for_idx(&msgs, false, 3), vec![1, 2, 3]);
    }

    #[test]
    fn group_webcontent_notices_and_greeting_cards_classify_as_centered_system() {
        let mut add_msg = msg(1_700_000_000_000, true, "", "Thẻ Zalo");
        add_msg.kind = "chat.webcontent.v2".into();
        add_msg.rich = Some(zalo_app::rich::RichMessage {
            title: "Anh Tú Atus, Đô La được bạn thêm vào nhóm.".into(),
            source: zalo_app::rich::RichSource::ZinstantLocal,
            ..Default::default()
        });
        assert!(is_system(&add_msg));
        assert_eq!(
            detect_group_system_kind(&add_msg, true, crate::i18n::Lang::Vi),
            Some(GroupSystemKind::Notice(
                "Anh Tú Atus, Đô La được bạn thêm vào nhóm.".into()
            ))
        );

        let mut created_msg = msg(1_700_000_001_000, true, "", "Thẻ Zalo");
        created_msg.kind = "chat.webcontent.v2".into();
        created_msg.rich = Some(zalo_app::rich::RichMessage {
            title: "Đặt tên nhóm".into(),
            subtitle: "Bạn vừa tạo nhóm\nYou just created group\nVẫy tay chào\nXem mã QR tham gia nhóm".into(),
            banner: "https://example.test/cam.png".into(),
            source: zalo_app::rich::RichSource::ZinstantLocal,
            ..Default::default()
        });
        assert!(is_system(&created_msg));
        assert_eq!(
            detect_group_system_kind(&created_msg, true, crate::i18n::Lang::Vi),
            Some(GroupSystemKind::GroupCreated)
        );

        let mut avt_msg = msg(1_700_000_002_000, true, "", "Thẻ Zalo");
        avt_msg.kind = "chat.webcontent.v2".into();
        avt_msg.rich = Some(zalo_app::rich::RichMessage {
            title: "Bạn đã đổi ảnh đại diện nhóm".into(),
            banner: "https://example.test/group-avt.jpg".into(),
            source: zalo_app::rich::RichSource::ZinstantLocal,
            ..Default::default()
        });
        assert!(is_system(&avt_msg));
        assert_eq!(
            detect_group_system_kind(&avt_msg, true, crate::i18n::Lang::Vi),
            Some(GroupSystemKind::AvatarChanged {
                avatar_url: "https://example.test/group-avt.jpg".into(),
                label: "Bạn đã đổi ảnh đại diện nhóm".into(),
            })
        );

        // Tin đổi tên nhóm dạng `chat.recommended` / mô tả / hình nền phải căn giữa chuẩn system pill
        let mut rename_msg = msg(1_700_000_002_500, true, "", "Bạn đổi tên nhóm từ Test 2 thành Gớm");
        rename_msg.kind = "chat.recommended".into();
        rename_msg.rich = Some(zalo_app::rich::RichMessage {
            title: "Bạn đổi tên nhóm từ Test 2 thành Gớm".into(),
            source: zalo_app::rich::RichSource::ZinstantLocal,
            ..Default::default()
        });
        assert!(is_system(&rename_msg));
        let mut desc_msg = msg(1_700_000_002_600, true, "", "Mô tả nhóm được cập nhật");
        desc_msg.kind = "chat.recommended".into();
        desc_msg.rich = Some(zalo_app::rich::RichMessage {
            title: "Mô tả nhóm được cập nhật".into(),
            source: zalo_app::rich::RichSource::ZinstantLocal,
            ..Default::default()
        });
        assert!(is_system(&desc_msg));
        let wall_msg = msg(1_700_000_002_700, true, "", "Hình nền đã được thay đổi");
        assert!(is_system(&wall_msg));

        // Tin nhắn thường của người dùng gõ chữ "đổi tên nhóm" KHÔNG được biến thành system pill!
        let normal_user_msg = msg(1_700_000_003_000, true, "", "Anh đổi tên nhóm giúp em nhé");
        assert!(!is_system(&normal_user_msg));

        // Tin webchat có reply/quote (`{"quote":...}`) hoặc RTF (`{"action":"rtf",...}`) chứa từ khoá nhóm
        // tuyệt đối KHÔNG bị chiếm quyền thành system pill hoặc thẻ nhóm.
        let mut quote_msg = msg(1_700_000_003_100, false, "Lan", "Anh đổi tên nhóm giúp em nhé");
        quote_msg.raw = r#"{"quote":{"msg":"ok","cliMsgId":"1"}}"#.into();
        assert!(!is_system_in(&quote_msg, true));
        assert_eq!(
            detect_group_system_kind(&quote_msg, true, crate::i18n::Lang::Vi),
            None
        );

        let mut rtf_msg = msg(1_700_000_003_200, false, "Lan", "Bạn vừa tạo nhóm à?");
        rtf_msg.raw = r#"{"action":"rtf","styles":[{"start":0,"len":3,"st":"b"}]}"#.into();
        assert!(!is_system_in(&rtf_msg, true));
        assert_eq!(
            detect_group_system_kind(&rtf_msg, true, crate::i18n::Lang::Vi),
            None
        );

        // Hội thoại 1:1 không được nhận diện nhầm tin người dùng là thẻ tạo nhóm / đổi ảnh nhóm.
        let dm_msg = msg(1_700_000_003_300, false, "Minh", "Đổi ảnh đại diện nhóm đi");
        assert!(!is_system_in(&dm_msg, false));
        assert_eq!(
            detect_group_system_kind(&dm_msg, false, crate::i18n::Lang::Vi),
            None
        );

        // Tin đã thu hồi không bao giờ bị phân loại thành thông báo hệ thống nhóm.
        let mut recalled = msg(1_700_000_003_400, true, "", "Bạn vừa tạo nhóm");
        recalled.kind = "recall".into();
        assert!(!is_system_in(&recalled, true));
        assert_eq!(
            detect_group_system_kind(&recalled, true, crate::i18n::Lang::Vi),
            None
        );
    }
}
