//! Giao thức báo hiệu HTTP cho cuộc gọi thoại và video.
//! Endpoints: `/api/voicecall/*` trên host `zpw_service_map_v3.voice_call`.

use serde_json::{json, Value};

use crate::api;
use crate::context::Context;
use crate::error::{Result, ZaloApiError};

pub const OP_REQUEST_CALL: i32 = 401;
pub const OP_REQUEST: i32 = 416;
pub const OP_RING_RING: i32 = 407;
pub const OP_ANSWER_ACK: i32 = 408;
pub const OP_ANSWER: i32 = 402;
pub const OP_CANCEL: i32 = 405;
pub const OP_LOG_END_CALL: i32 = 406;
pub const OP_END_CALL: i32 = 409;
pub const OP_HOLD_REQ: i32 = 411;
pub const OP_HOLD_RESP: i32 = 412;
pub const OP_UNHOLD_REQ: i32 = 413;
pub const OP_UNHOLD_RESP: i32 = 414;

// --- Group call (VOICE_CALL domain, cùng host voicecall) ---
// Các mã lệnh tín hiệu cuộc gọi nhóm trên miền `voicecall`
// (12433/12434/12097/12438/12446 đã verify err=0 trên cuộc nhóm video đi).
pub const OP_GROUP_REQUESTCALL: i32 = 12433;
pub const OP_GROUP_REQUEST: i32 = 12434;
pub const OP_GROUP_ADDUSER: i32 = 12435;
pub const OP_GROUP_ANSWER: i32 = 12436;
pub const OP_GROUP_CANCEL: i32 = 12437;
pub const OP_GROUP_ENDCALL: i32 = 12438;
pub const OP_GROUP_RINGRING: i32 = 12439;
pub const OP_GROUP_STATE: i32 = 12445;
pub const OP_GROUP_FINISH: i32 = 12446;
pub const OP_GROUP_NOTIFY: i32 = 12447;
pub const OP_GROUP_PING: i32 = 12097;
pub const OP_GROUP_BROADCAST: i32 = 12098;
pub const OP_GROUP_JOIN: i32 = 12043;
pub const OP_GROUP_SHARESCREEN: i32 = 12044;
pub const OP_CONF: i32 = 12006;
pub const OP_REQUEST_AUDIO2VIDEO: i32 = 12056;
pub const OP_REQUEST_SHARESCREEN: i32 = 12064;

pub fn opcode_path(op: i32) -> Option<&'static str> {
    Some(match op {
        OP_REQUEST_CALL => "/api/voicecall/requestcall",
        OP_REQUEST => "/api/voicecall/request",
        OP_RING_RING => "/api/voicecall/ringring",
        OP_ANSWER_ACK => "/api/voicecall/answerack",
        OP_ANSWER => "/api/voicecall/answer",
        OP_CANCEL => "/api/voicecall/cancel",
        OP_LOG_END_CALL => "/api/voicecall/logendcall",
        OP_END_CALL => "/api/voicecall/endcall",
        OP_HOLD_REQ => "/api/voicecall/holdreq",
        OP_HOLD_RESP => "/api/voicecall/holdresp",
        OP_UNHOLD_REQ => "/api/voicecall/unholdreq",
        OP_UNHOLD_RESP => "/api/voicecall/unholdresp",
        OP_GROUP_REQUESTCALL => "/api/voicecall/group/requestcall",
        OP_GROUP_REQUEST => "/api/voicecall/group/request",
        OP_GROUP_ADDUSER => "/api/voicecall/group/adduser",
        OP_GROUP_ANSWER => "/api/voicecall/group/answer",
        OP_GROUP_CANCEL => "/api/voicecall/group/cancel",
        OP_GROUP_ENDCALL => "/api/voicecall/group/endcall",
        OP_GROUP_RINGRING => "/api/voicecall/group/ringring",
        OP_GROUP_STATE => "/api/voicecall/group/state",
        OP_GROUP_FINISH => "/api/voicecall/group/finish",
        OP_GROUP_NOTIFY => "/api/voicecall/group/notify",
        OP_GROUP_PING => "/api/voicecall/group/ping",
        OP_GROUP_BROADCAST => "/api/voicecall/group/broadcast",
        OP_GROUP_JOIN => "/api/voicecall/group/join",
        OP_GROUP_SHARESCREEN => "/api/voicecall/group/sharescreen",
        OP_CONF => "/api/voicecall/conf",
        OP_REQUEST_AUDIO2VIDEO => "/api/voicecall/requestaudio2video",
        OP_REQUEST_SHARESCREEN => "/api/voicecall/requestsharescreen",
        _ => return None,
    })
}

pub struct Signalling {
    pub host: String,
}

impl Signalling {
    pub fn new(service_map: &Value) -> Result<Self> {
        let host = api::resolve_host(service_map, &["voice_call"])
            .ok_or_else(|| ZaloApiError::Message("thiếu voice_call trong service map".into()))?;
        Ok(Self { host })
    }

    async fn get(
        &self,
        ctx: &Context,
        secret: &str,
        cookies: &str,
        path: &str,
        payload: &Value,
    ) -> Result<Value> {
        api::pc_get_with_cookies(ctx, secret, &self.host, path, payload, Some(cookies)).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn request_call(
        &self,
        ctx: &Context,
        secret: &str,
        cookies: &str,
        callee_id: &str,
        call_id: u64,
        codec: &str,
        type_request: i32,
    ) -> Result<Value> {
        // Cấu trúc payload `requestcall` chuẩn trên đường truyền:
        // `requestcall` KHÔNG có `srtpKey` — chỉ {calleeId,callId,codec,typeRequest,imei}.
        let payload = request_call_payload(callee_id, call_id, codec, type_request, imei(ctx));
        self.get(ctx, secret, cookies, "/api/voicecall/requestcall", &payload).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn send_request(
        &self,
        ctx: &Context,
        secret: &str,
        cookies: &str,
        callee_id: &str,
        call_id: u64,
        rtp: &str,
        rtcp: &str,
        codec: &str,
        session: &str,
        extend_data: Option<&str>,
    ) -> Result<Value> {
        let payload = send_request_payload(
            callee_id, call_id, rtp, rtcp, codec, session, extend_data, imei(ctx),
        );
        self.get(ctx, secret, cookies, "/api/voicecall/request", &payload).await
    }

    pub async fn ring_ring(
        &self,
        ctx: &Context,
        secret: &str,
        cookies: &str,
        caller_id: &str,
        call_id: u64,
    ) -> Result<Value> {
        let payload = ring_ring_payload(caller_id, call_id, imei(ctx));
        self.get(ctx, secret, cookies, "/api/voicecall/ringring", &payload).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn answer(
        &self,
        ctx: &Context,
        secret: &str,
        cookies: &str,
        caller_id: &str,
        _peer_short: u32,
        call_id: u64,
        status: i32,
        codec: &str,
        rtp: &str,
        rtcp: &str,
        session_id: &str,
        extend_data: Option<&str>,
    ) -> Result<Value> {
        let payload = answer_payload(
            caller_id, _peer_short, call_id, status, codec, rtp, rtcp, session_id, extend_data,
        );
        self.get(ctx, secret, cookies, "/api/voicecall/answer", &payload).await
    }

    pub async fn answer_ack(
        &self,
        ctx: &Context,
        secret: &str,
        cookies: &str,
        callee_id: &str,
        call_id: u64,
    ) -> Result<Value> {
        let payload = json!({
            "calleeId": callee_id,
            "callId": call_id,
            "status": 0,
            "imei": imei(ctx),
        });
        self.get(ctx, secret, cookies, "/api/voicecall/answerack", &payload).await
    }

    pub async fn cancel(
        &self,
        ctx: &Context,
        secret: &str,
        cookies: &str,
        caller_id: &str,
        call_id: u64,
        call_type: i32,
    ) -> Result<Value> {
        let payload = json!({
            "callerId": caller_id,
            "callId": call_id,
            "callType": call_type,
            "status": 0,
            "imei": imei(ctx),
        });
        self.get(ctx, secret, cookies, "/api/voicecall/cancel", &payload).await
    }

    pub async fn end_call(
        &self,
        ctx: &Context,
        secret: &str,
        cookies: &str,
        uid_to: &str,
        call_id: u64,
    ) -> Result<Value> {
        let payload = json!({
            "uidTo": uid_to,
            "callId": call_id,
            "status": 3,
            "imei": imei(ctx),
        });
        self.get(ctx, secret, cookies, "/api/voicecall/endcall", &payload).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn log_end_call(
        &self,
        ctx: &Context,
        secret: &str,
        cookies: &str,
        call_id: u64,
        partner_id: &str,
        status: i32,
        logdata: &str,
        duration: i64,
        role: i32,
    ) -> Result<Value> {
        // Báo kết thúc cuộc gọi với `status: 50`, `role` dạng bool kèm `duration` (giây);
        // server dựng bubble `chat.recommended` có "X phút Y giây" từ các field này.
        let payload = json!({
            "call_id": call_id,
            "partner_id": partner_id,
            "status": status,
            "logdata": logdata,
            "duration": duration,
            "role": role != 0,
            "imei": imei(ctx),
        });
        self.get(ctx, secret, cookies, "/api/voicecall/logendcall", &payload).await
    }

    pub async fn hold(
        &self,
        ctx: &Context,
        secret: &str,
        cookies: &str,
        op: i32,
        to_id: &str,
    ) -> Result<Value> {
        let path = opcode_path(op)
            .ok_or_else(|| ZaloApiError::Message(format!("opcode hold không hợp lệ: {op}")))?;
        let payload = json!({ "toId": to_id });
        self.get(ctx, secret, cookies, path, &payload).await
    }

    /// Gọi nhóm đi: `12433 requestcall`.
    /// `group_id` là ID hội thoại 18 số dạng chuỗi, `partners` là uid dài.
    /// `type_request`: 1 thoại, 3 video. Đã verify live err=0.
    #[allow(clippy::too_many_arguments)]
    pub async fn group_requestcall(
        &self,
        ctx: &Context,
        secret: &str,
        cookies: &str,
        group_id: &str,
        call_id: u64,
        type_request: i32,
        partners: &[String],
    ) -> Result<Value> {
        let payload = group_requestcall_payload(group_id, call_id, type_request, partners);
        self.get(ctx, secret, cookies, "/api/voicecall/group/requestcall", &payload)
            .await
    }

    /// `12434 group/request` — mời từng thành viên.
    /// `call_type`: 1 video, 0 thoại (khác typeRequest). `data` là JSON string
    /// codec/extendData/rtp,rtcp + data lồng noiseId dài (xem group-call-re §9).
    pub async fn group_request(
        &self,
        ctx: &Context,
        secret: &str,
        cookies: &str,
        payload: &Value,
    ) -> Result<Value> {
        self.get(ctx, secret, cookies, "/api/voicecall/group/request", payload).await
    }

    /// `12097 group/ping` + `12098 broadcast` — giữ nhịp phòng mỗi `interval` (9000ms).
    #[allow(clippy::too_many_arguments)]
    pub async fn group_ping(
        &self,
        ctx: &Context,
        secret: &str,
        cookies: &str,
        call_id: u64,
        host_call: &str,
        user_id: &str,
        call_state: u64,
        audio_state: u64,
        video_state: u64,
        broadcast: bool,
    ) -> Result<Value> {
        let payload = group_ping_payload(
            call_id, host_call, user_id, call_state, audio_state, video_state,
        );
        let path = if broadcast {
            "/api/voicecall/group/broadcast"
        } else {
            "/api/voicecall/group/ping"
        };
        self.get(ctx, secret, cookies, path, &payload).await
    }

    /// `12438 endcall` + `12446 finish` — rời/kết thúc phòng nhóm.
    pub async fn group_endcall(
        &self,
        ctx: &Context,
        secret: &str,
        cookies: &str,
        payload: &Value,
    ) -> Result<Value> {
        self.get(ctx, secret, cookies, "/api/voicecall/group/endcall", payload).await
    }

    pub async fn group_finish(
        &self,
        ctx: &Context,
        secret: &str,
        cookies: &str,
        payload: &Value,
    ) -> Result<Value> {
        self.get(ctx, secret, cookies, "/api/voicecall/group/finish", payload).await
    }
}

fn imei(ctx: &Context) -> String {
    ctx.imei.clone().unwrap_or_default()
}

pub fn request_call_payload(
    callee_id: &str,
    call_id: u64,
    codec: &str,
    type_request: i32,
    imei: String,
) -> Value {
    // Cấu trúc payload yêu cầu gọi: `{calleeId, callId, codec, typeRequest, imei}`.
    json!({
        "calleeId": callee_id,
        "callId": call_id,
        "codec": codec,
        "type": type_request,
        "typeRequest": type_request,
        "imei": imei,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn send_request_payload(
    callee_id: &str,
    call_id: u64,
    rtp: &str,
    rtcp: &str,
    codec: &str,
    session: &str,
    extend_data: Option<&str>,
    imei: String,
) -> Value {
    // Cấu trúc payload khởi tạo phiên (`11301`): `{calleeId, rtcpAddress, rtpAddress, codec, session, callId, imei}`
    // + optional {extendData,subCommand:3}. Không có `srtpKey` top-level.
    let mut v = json!({
        "calleeId": callee_id,
        "rtcpAddress": rtcp,
        "rtpAddress": rtp,
        "codec": codec,
        "session": session,
        "callId": call_id,
        "imei": imei,
    });
    if let Some(ext) = extend_data {
        v["extendData"] = Value::String(ext.to_string());
        v["subCommand"] = json!(3);
    }
    v
}

pub fn ring_ring_payload(caller_id: &str, call_id: u64, imei: String) -> Value {
    json!({ "callerId": caller_id, "callId": call_id, "status": 0, "imei": imei })
}

/// Payload `12433 group/requestcall` (ZaloCall `requestCallGroup`).
pub fn group_requestcall_payload(
    group_id: &str,
    call_id: u64,
    type_request: i32,
    partners: &[String],
) -> Value {
    json!({
        "groupId": group_id,
        "callId": call_id,
        "typeRequest": type_request,
        "data": "",
        "partners": partners,
    })
}

/// Payload `12097 group/ping` / `12098 broadcast`.
/// Server nhận key chữ thường `callstate/audiostate/videostate`.
pub fn group_ping_payload(
    call_id: u64,
    host_call: &str,
    user_id: &str,
    call_state: u64,
    audio_state: u64,
    video_state: u64,
) -> Value {
    json!({
        "callId": call_id,
        "hostCall": host_call,
        "userId": user_id,
        "callstate": call_state,
        "audiostate": audio_state,
        "videostate": video_state,
        "params": "",
    })
}

/// Payload `12446 group/finish` — log kết thúc của mình.
/// `status` 50 có thời lượng, 103 không; `joinTime` = timeJoinCall của mình.
pub fn group_finish_payload(
    call_id: u64,
    call_type: u64,
    host_call: &str,
    partners: &[String],
    status: u64,
    duration: u64,
    join_time: u64,
) -> Value {
    json!({
        "callId": call_id,
        "callType": call_type,
        "data": json!({"Codec": "opus/16000/1", "Group": 1, "NewZRTC": 1, "SrtpMode": 1, "sysInfo": "zcall-engine"}).to_string(),
        "duration": duration,
        "hostCall": host_call,
        "partners": partners,
        "status": status,
        "joinTime": join_time,
    })
}

/// Body của `/api/voicecall/answer`.
///
/// Tập trường đầy đủ cho phản hồi `act=answer`:
/// `rtpSerIp`, `rtpIP`, `sessId`, `protocol`,
/// `platform`, `reveiverId` (đúng chính tả của Zalo), `minBitratePC`,
/// `maxBitratePC`, `id`, `status`, `codec`, `extendData`. Thiếu `sessId` thì
/// server không gắn khoá media cho chân bên nhận → relay không chuyển gói về.
#[allow(clippy::too_many_arguments)]
pub fn answer_payload(
    caller_id: &str,
    _peer_short: u32,
    call_id: u64,
    status: i32,
    codec: &str,
    rtp: &str,
    rtcp: &str,
    session_id: &str,
    extend_data: Option<&str>,
) -> Value {
    // Bộ trường cơ bản gồm:
    //   {callerId, callId, status, codec, rtcpAddress, rtpAddress, session_id}
    //   + extendData + subCommand:3
    // Nhưng đường HTTP `zpw_type=23` yêu cầu đầy đủ bộ field đã kiểm chứng 2 chiều
    // đầy đủ các trường đồng bộ khoá phiên hai chiều: `sessId`, `session`, `session_id`,
    // `rtpSerIp`, `rtpIP`, `protocol: 3`, `platform: 1`, `reveiverId`, `receiverId`,
    // `minBitratePC`, `maxBitratePC` để server gắn khoá media cho cả hai chân.
    let mut v = json!({
        "callerId": caller_id,
        "callId": call_id,
        "id": call_id,
        "status": status,
        "codec": codec,
        "rtcpAddress": rtcp,
        "rtpAddress": rtp,
        "rtpSerIp": rtp,
        "rtpIP": rtp,
        "protocol": 3,
        "platform": 1,
        "sessId": session_id,
        "session": session_id,
        "session_id": session_id,
        "reveiverId": _peer_short,
        "receiverId": _peer_short,
        "minBitratePC": 150,
        "maxBitratePC": 800,
    });
    if let Some(ext) = extend_data {
        v["extendData"] = Value::String(ext.to_string());
        v["subCommand"] = json!(3);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opcode_map() {
        assert_eq!(opcode_path(401), Some("/api/voicecall/requestcall"));
        assert_eq!(opcode_path(402), Some("/api/voicecall/answer"));
        assert_eq!(opcode_path(409), Some("/api/voicecall/endcall"));
        assert_eq!(opcode_path(12433), Some("/api/voicecall/group/requestcall"));
        assert_eq!(opcode_path(12434), Some("/api/voicecall/group/request"));
        assert_eq!(opcode_path(12438), Some("/api/voicecall/group/endcall"));
        assert_eq!(opcode_path(12446), Some("/api/voicecall/group/finish"));
        assert_eq!(opcode_path(12097), Some("/api/voicecall/group/ping"));
        assert_eq!(opcode_path(12098), Some("/api/voicecall/group/broadcast"));
        assert_eq!(opcode_path(12043), Some("/api/voicecall/group/join"));
        assert_eq!(opcode_path(12044), Some("/api/voicecall/group/sharescreen"));
        assert_eq!(opcode_path(9999), None);
    }

    #[test]
    fn request_call_shape() {
        let v = request_call_payload("123", 456, "[]", 3, "imei1".into());
        assert_eq!(v["calleeId"], "123");
        assert_eq!(v["callId"], 456);
        assert_eq!(v["typeRequest"], 3);
        assert!(v.get("srtpKey").is_none());
        assert_eq!(v["imei"], "imei1");
    }

    #[test]
    fn send_request_extends() {
        let v = send_request_payload(
            "123", 456, "1.2.3.4:4200", "1.2.3.4:4200", "[]", "sess", Some("{\"a\":1}"),
            "imei1".into(),
        );
        assert_eq!(v["session"], "sess");
        assert_eq!(v["extendData"], "{\"a\":1}");
        assert!(v.get("srtpKey").is_none());
        assert_eq!(v["subCommand"], 3);
    }

    #[test]
    fn answer_shape() {
        let v = answer_payload("123", 466795960, 456, 0, "[]", "rtp", "rtcp", "sess", None);
        assert_eq!(v["callerId"], "123");
        assert_eq!(v["callId"], 456);
        assert_eq!(v["status"], 0);
        assert_eq!(v["rtpAddress"], "rtp");
        assert_eq!(v["rtcpAddress"], "rtcp");
        assert_eq!(v["rtpSerIp"], "rtp");
        assert_eq!(v["sessId"], "sess");
        assert_eq!(v["session"], "sess");
        assert_eq!(v["session_id"], "sess");
        assert_eq!(v["reveiverId"], 466795960u32);
        assert_eq!(v["protocol"], 3);
        assert!(v.get("extendData").is_none());
    }

    #[test]
    fn service_map_host() {
        let sm = json!({"voice_call": ["https://voicecall-wpa.chat.zalo.me/"]});
        let s = Signalling::new(&sm).unwrap();
        assert_eq!(s.host, "https://voicecall-wpa.chat.zalo.me");
    }
}
