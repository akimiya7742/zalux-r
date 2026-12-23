//! Quản lý kho sticker, tìm kiếm biểu cảm, GIF và bảng ánh xạ sprite emoji.
//!
//! Định dạng dữ liệu trả về:
//! - `search_stickers(keyword)` → `{stickers:[{id,catId,type}]}`
//! - `list_sticker_packs()` → `{packs:[{catId,stickers:[i64]}]}`
//! - `get_pack_stickers(cate_id)` → `{stickers:[{id,catId,type,frames,duration,url,sprite}]}`
//! - `sticker_store()` → `{ts,packs:[{id,name,icon,cover,price,total,version}]}`
//! - `my_sticker_packs()` → `{catIds:[i64]}`
//! - `send_sticker()` → inner response của `/api/message/sticker` (hoặc `/api/group/sticker`)
//! - `emoji_pack()` → `{sprite,map}` (`map` là chuỗi JSON ánh xạ toạ độ; `sprite` là đường dẫn tệp)
//!
//! Nguồn dữ liệu sprite emoji: ưu tiên bộ đệm trong `<data_dir>/emoji-sprite.png` + `emoji-map.json`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use zalo_core::context::{Context, PC_API_TYPE, PC_API_VERSION};

use crate::core::AppCore;

const STICKER_HOST: &str = "https://tt-sticker-wpa.chat.zalo.me";
const STORE_CACHE_FILE: &str = "sticker-store.json";
const STORE_TTL_SECS: i64 = 86_400;
const MAX_PACK_STICKERS: usize = 60;

impl AppCore {
    /// Tìm sticker theo từ khoá (API trả cate_id/sticker_id/type).
    pub async fn search_stickers(&self, keyword: &str) -> Result<Value, String> {
        let (ctx, secret, cookies, imei) = self.sticker_session()?;
        let v = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &secret,
            STICKER_HOST,
            "/api/message/sticker/search",
            &json!({"keyword": keyword, "imei": imei}),
            Some(&cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(json!({ "stickers": map_search_stickers(&v) }))
    }

    /// Liệt kê các bộ sticker đã có sẵn trong thư mục bộ nhớ đệm cục bộ
    /// (`~/.config/ZaloData/media/<uid>/sticker/<catId>/<stickerId>/`).
    pub async fn list_sticker_packs(&self) -> Result<Value, String> {
        let base = std::env::var("HOME")
            .map(|h| PathBuf::from(h).join(".config/ZaloData/media"))
            .map_err(|_| "không có HOME".to_string())?;
        Ok(json!({ "packs": scan_local_packs(&base) }))
    }

    /// Lấy toàn bộ danh sách sticker của một bộ (`11284 GET category/sticker_detail`, `cid` dạng chuỗi).
    pub async fn get_pack_stickers(&self, cate_id: i64) -> Result<Value, String> {
        let (ctx, secret, cookies, _imei) = self.sticker_session()?;
        let v = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &secret,
            STICKER_HOST,
            "/api/message/sticker/category/sticker_detail",
            &json!({"cid": cate_id.to_string()}),
            Some(&cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(json!({ "stickers": map_pack_stickers(&v) }))
    }

    /// Gợi ý sticker chào mừng (`11751 GET /api/message/sticker/suggestion`, fallback tìm `"xin chào"`).
    /// Hoạt động trực tiếp qua CDN Zalo dù người dùng chưa tải bộ nào từ Store.
    pub async fn get_sticker_hello(&self) -> Result<Value, String> {
        let (ctx, secret, cookies, imei) = self.sticker_session()?;
        let mut out: Vec<Value> = Vec::new();
        if let Ok(v) = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &secret,
            STICKER_HOST,
            "/api/message/sticker/suggestion",
            &json!({"imei": imei}),
            Some(&cookies),
        )
        .await
        {
            out = map_pack_stickers(&v);
            if out.is_empty() {
                if let Some(arr) = v
                    .pointer("/data/stickers")
                    .or_else(|| v.pointer("/data/sugg_sticker"))
                    .or_else(|| v.get("data"))
                    .and_then(Value::as_array)
                {
                    out = map_pack_stickers(&json!({ "data": arr }));
                }
            }
        }
        if out.len() < 6 {
            for kw in ["xin chào", "hello"] {
                if let Ok(sr) = self.search_stickers(kw).await {
                    if let Some(arr) = sr.get("stickers").and_then(Value::as_array) {
                        for s in arr {
                            let sid = s.get("id").and_then(Value::as_i64).unwrap_or(0);
                            if sid > 0 && !out.iter().any(|x| x.get("id").and_then(Value::as_i64) == Some(sid)) {
                                out.push(s.clone());
                            }
                        }
                    }
                }
                if out.len() >= 12 {
                    break;
                }
            }
        }
        Ok(json!({ "stickers": out }))
    }

    /// Kho sticker đầy đủ: `category/list/v2` → `dataUrl` (getAllCate, gzip) → ~397 bộ.
    /// Cache 1 ngày tại `<data_dir>/sticker-store.json`.
    pub async fn sticker_store(&self) -> Result<Value, String> {
        let cache = self.data_dir.join(STORE_CACHE_FILE);
        if let Ok(txt) = std::fs::read_to_string(&cache) {
            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                if store_cache_fresh(&v) {
                    return Ok(v);
                }
            }
        }

        let (ctx, secret, cookies, _imei) = self.sticker_session()?;
        let catalog = zalo_core::api::fetch_sticker_catalog(&ctx, &secret, &cookies)
            .await
            .map_err(|e| e.to_string())?;
        let out = json!({
            "ts": now_secs(),
            "packs": map_store_packs(&catalog),
        });
        let _ = std::fs::create_dir_all(&self.data_dir);
        let _ = std::fs::write(&cache, serde_json::to_string(&out).unwrap_or_default());
        Ok(out)
    }

    /// Migrate 1 lần: đọc `zalo_my_packs` + `zalo_stickers` (recent) từ localstorage
    /// từ thư mục dữ liệu phiên bản cũ sang tiến trình hiện tại.
    /// Thực hiện an toàn một lần nếu phát hiện tệp `.localstorage` cũ.
    pub async fn import_local_packs(&self) -> Result<Value, String> {
        let dir = self.data_dir.join("localstorage");
        let mut packs = serde_json::Map::new();
        let mut recent: Vec<Value> = Vec::new();
        let entries = std::fs::read_dir(&dir).map_err(|e| e.to_string())?;
        let mut files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "localstorage"))
            .collect();
        files.sort();
        for f in files {
            let (p, r) = read_legacy_storage(&f);
            for (k, v) in p {
                packs.entry(k).or_insert(v);
            }
            for item in r {
                if recent.len() >= 24 { break; }
                if !recent.contains(&item) {
                    recent.push(item);
                }
            }
        }
        Ok(json!({ "packs": Value::Object(packs), "recent": recent }))
    }

    /// Các bộ sticker tài khoản đã tải (`personalized/list`).
    pub async fn my_sticker_packs(&self) -> Result<Value, String> {
        let (ctx, secret, cookies, _imei) = self.sticker_session()?;
        let v = zalo_core::api::pc_get_raw(
            &ctx,
            &secret,
            STICKER_HOST,
            "/api/message/sticker/personalized/list",
            "",
            Some(&cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        let mut ids: Vec<i64> = Vec::new();
        if let Some(d) = v.get("data").and_then(|x| x.as_str()) {
            if let Ok(pt) = zalo_core::crypto::decrypt_resp(&secret, d) {
                ids = extract_cat_ids(&pt);
            }
        }
        Ok(json!({ "catIds": ids }))
    }

    /// Sprite + map emoji Zalo. Không nhúng asset; cache trong data dir khi tìm thấy.
    pub async fn emoji_pack(&self) -> Result<Value, String> {
        let _ = std::fs::create_dir_all(&self.data_dir);
        if let Some(v) = read_emoji_pack(&self.data_dir) {
            return Ok(v);
        }

        // Fallback: thư mục tài nguyên của repo (`assets` hoặc `ui/assets`) — dev/self-build.
        if let Some(src) = find_repo_ui_assets() {
            // Copy vào data dir để lần sau không phụ thuộc vị trí repo.
            let dir = copy_emoji_assets(&src, &self.data_dir).unwrap_or(src);
            if let Some(v) = read_emoji_pack(&dir) {
                return Ok(v);
            }
        }

        Err(
            "không tìm thấy emoji: cần emoji-sprite.png + emoji-map.json trong data dir \
             hoặc thư mục assets của ứng dụng"
                .into(),
        )
    }

    /// Gửi sticker: 1-1 `POST /api/message/sticker` (cmd 11154), nhóm `POST /api/group/sticker` (cmd 11165).
    /// Tham số HTTP API yêu cầu trường `cateId` (không phải `catId`) và `zsource: -1`.
    pub async fn send_sticker(
        &self,
        thread_id: &str,
        sticker_id: i64,
        cat_id: i64,
        sticker_type: Option<i64>,
    ) -> Result<Value, String> {
        let (ctx, secret, cookies, imei) = self.sticker_session()?;
        let client_id = now_millis();
        let is_group = self.is_group(thread_id);
        let sticker_type = sticker_type.unwrap_or(7);
        let payload = send_sticker_payload(
            is_group,
            thread_id,
            sticker_id,
            cat_id,
            sticker_type,
            client_id,
            &imei,
        );
        let smap = self.service_map_value();
        let (host, path) = if is_group {
            let h = zalo_core::api::resolve_host(&smap, &["group"])
                .unwrap_or_else(|| "https://tt-group-wpa.chat.zalo.me".to_string());
            (h, "/api/group/sticker")
        } else {
            let h = zalo_core::api::resolve_host(&smap, &["chat", "chat3", "chat4"])
                .unwrap_or_else(|| "https://tt-chat3-wpa.chat.zalo.me".to_string());
            (h, "/api/message/sticker")
        };

        let resp = zalo_core::api::pc_post(&ctx, &secret, &host, path, &payload, Some(&cookies))
            .await
            .map_err(|e| e.to_string())?;
        let code = resp
            .get("error_code")
            .and_then(|v| v.as_i64())
            .unwrap_or(-1);
        if code != 0 {
            let emsg = resp
                .get("error_message")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if emsg.is_empty() {
                return Err(format!("gửi sticker lỗi {code}"));
            }
            return Err(format!("gửi sticker lỗi {code}: {emsg}"));
        }

        let msg_id = resp
            .pointer("/data/msgId")
            .or_else(|| resp.get("msgId"))
            .map(|v| match v {
                Value::String(s) => s.trim().to_string(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            })
            .filter(|s| !s.is_empty() && s != "0");
        let cli_id = client_id.to_string();
        let content = json!({"id": sticker_id, "catId": cat_id, "type": sticker_type});
        self.db.cache_message(
            thread_id,
            "me",
            "",
            "[Sticker]",
            client_id,
            msg_id.as_deref(),
            Some(cli_id.as_str()),
            "chat.sticker",
            &content.to_string(),
        );
        self.db.update_conversation_last(
            thread_id,
            if is_group { "group" } else { "" },
            "[Sticker]",
            "chat.sticker",
            client_id,
            msg_id.as_deref().unwrap_or(""),
            &cli_id,
        );
        Ok(resp)
    }

    /// Chi tiết 1 bộ sticker (`sticker/category/detail`) để lấy tên/cover thật
    /// cho các bộ server-owned không nằm trong danh sách 399 bộ phổ biến.
    pub async fn sticker_pack_detail(&self, cat_id: i64) -> Result<Value, String> {
        let (ctx, secret, cookies, _imei) = self.sticker_session()?;
        let resp = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &secret,
            STICKER_HOST,
            "/api/message/sticker/category/detail",
            &json!({ "cid": cat_id }),
            Some(&cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(resp.get("data").cloned().unwrap_or(resp))
    }

    /// Đồng bộ thêm/gỡ bộ sticker vào danh sách cá nhân trên server
    /// (`GET /api/message/sticker/personalized/update` với `version`, `sticker_cates`, `imei`).
    pub async fn update_personalized_stickers(&self, cat_id: i64, add: bool) -> Result<Value, String> {
        let (ctx, secret, cookies, imei) = self.sticker_session()?;
        let (version, mut cates) = self
            .fetch_personalized_state(&ctx, &secret, &cookies, &imei)
            .await;
        if add {
            if !cates.contains(&cat_id) {
                cates.push(cat_id);
            }
        } else {
            cates.retain(|&x| x != cat_id);
        }
        self.push_personalized_cates(&ctx, &secret, &cookies, &imei, version, &cates)
            .await
    }

    /// Cập nhật toàn bộ danh sách & thứ tự bộ sticker cá nhân lên server
    /// (`GET /api/message/sticker/personalized/update`, cmd 11746) — dùng cho kéo-thả sắp xếp & xoá bộ.
    pub async fn set_personalized_stickers_order(
        &self,
        ordered_cates: &[i64],
    ) -> Result<Value, String> {
        let (ctx, secret, cookies, imei) = self.sticker_session()?;
        let (version, _cur) = self
            .fetch_personalized_state(&ctx, &secret, &cookies, &imei)
            .await;
        let mut clean: Vec<i64> = Vec::with_capacity(ordered_cates.len());
        for &id in ordered_cates {
            if id > 0 && !clean.contains(&id) {
                clean.push(id);
            }
        }
        self.push_personalized_cates(&ctx, &secret, &cookies, &imei, version, &clean)
            .await
    }

    async fn fetch_personalized_state(
        &self,
        ctx: &Context,
        secret: &str,
        cookies: &str,
        imei: &str,
    ) -> (i64, Vec<i64>) {
        let cur = zalo_core::api::pc_get_with_cookies(
            ctx,
            secret,
            STICKER_HOST,
            "/api/message/sticker/personalized/list",
            &json!({ "imei": imei }),
            Some(cookies),
        )
        .await
        .ok();
        let data = cur.as_ref().and_then(|v| v.get("data"));
        let version = data
            .and_then(|d| d.get("version"))
            .and_then(|v| v.as_i64())
            .unwrap_or_else(now_secs);
        let cates = data
            .and_then(|d| d.get("sticker_cates").or_else(|| d.get("cates")))
            .and_then(|x| x.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|c| {
                        c.as_i64()
                            .or_else(|| c.get("cate_id").and_then(|x| x.as_i64()))
                            .or_else(|| c.get("cateId").and_then(|x| x.as_i64()))
                            .or_else(|| c.get("id").and_then(|x| x.as_i64()))
                    })
                    .filter(|&id| id > 0)
                    .collect()
            })
            .unwrap_or_else(|| {
                cur.as_ref()
                    .map(extract_cat_ids)
                    .unwrap_or_default()
            });
        (version, cates)
    }

    async fn push_personalized_cates(
        &self,
        ctx: &Context,
        secret: &str,
        cookies: &str,
        imei: &str,
        version: i64,
        cates: &[i64],
    ) -> Result<Value, String> {
        let payload = json!({
            "version": version,
            "sticker_cates": cates,
            "imei": imei,
        });
        let resp = zalo_core::api::pc_get_with_cookies(
            ctx,
            secret,
            STICKER_HOST,
            "/api/message/sticker/personalized/update",
            &payload,
            Some(cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        let code = resp
            .get("error_code")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        if code != 0 {
            let msg = resp
                .get("error_message")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            return Err(if msg.is_empty() {
                format!("cập nhật bộ sticker lỗi {code}")
            } else {
                format!("cập nhật bộ sticker lỗi {code}: {msg}")
            });
        }
        Ok(resp)
    }

    /// Kho GIF thịnh hành từ Zalo (`GET /api/message/giphy/trending`).
    pub async fn gif_trending(&self, offset: i64, limit: i64) -> Result<Value, String> {
        let (ctx, secret, cookies, imei) = self.sticker_session()?;
        let resp = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &secret,
            STICKER_HOST,
            "/api/message/giphy/trending",
            &json!({ "offset": offset.max(0), "limit": limit.clamp(1, 50), "imei": imei }),
            Some(&cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(resp.get("data").cloned().unwrap_or(resp))
    }

    /// Tìm kiếm GIF theo từ khoá từ Zalo (`GET /api/message/giphy/search`).
    pub async fn gif_search(&self, query: &str, offset: i64, limit: i64) -> Result<Value, String> {
        let (ctx, secret, cookies, _imei) = self.sticker_session()?;
        let resp = zalo_core::api::pc_get_with_cookies(
            &ctx,
            &secret,
            STICKER_HOST,
            "/api/message/giphy/search",
            &json!({
                "keyword": query.trim(),
                "offset": offset.max(0),
                "limit": limit.clamp(1, 50),
            }),
            Some(&cookies),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(resp.get("data").cloned().unwrap_or(resp))
    }

    /// Gửi ảnh động GIF lên hội thoại:
    /// host `file` (`tt-files-wpa.chat.zalo.me`), `POST /api/message/gif` (11292) hoặc
    /// `POST /api/group/gif` (11194), `params` trên query string, `clientId` chuỗi, `type: 0`.
    pub async fn send_gif(
        &self,
        thread_id: &str,
        gif_url: &str,
        thumb_url: &str,
        width: i64,
        height: i64,
    ) -> Result<Value, String> {
        let (ctx, secret, cookies, imei) = self.sticker_session()?;
        let client_id = now_millis();
        let is_group = self.is_group(thread_id);
        let w = if width > 0 { width } else { 240 };
        let h = if height > 0 { height } else { 180 };
        let thumb = if thumb_url.is_empty() { gif_url } else { thumb_url };
        let mut payload = json!({
            "thumb": thumb,
            "width": w,
            "height": h,
            "msg": "",
            "type": 0,
            "href": gif_url,
            "src": 0,
            "clientId": client_id.to_string(),
            "imei": imei,
        });
        let smap = self.service_map_value();
        let host = zalo_core::api::resolve_host(&smap, &["file"])
            .unwrap_or_else(|| "https://tt-files-wpa.chat.zalo.me".to_string());
        let path = if is_group {
            payload["grid"] = json!(thread_id);
            payload["visibility"] = json!(0);
            "/api/group/gif"
        } else {
            payload["toid"] = json!(thread_id);
            "/api/message/gif"
        };
        let resp = zalo_core::api::pc_post_query(&ctx, &secret, &host, path, &payload, Some(&cookies))
            .await
            .map_err(|e| e.to_string())?;
        let code = resp.get("error_code").and_then(|v| v.as_i64()).unwrap_or(-1);
        if code != 0 {
            return Err(format!("gửi GIF lỗi {code}"));
        }
        let content = json!({
            "href": gif_url,
            "thumb": thumb,
            "params": json!({"width": w, "height": h}).to_string(),
        });
        self.db.cache_message(
            thread_id,
            "me",
            "",
            "[GIF]",
            client_id,
            None,
            None,
            "chat.gif",
            &content.to_string(),
        );
        Ok(resp)
    }

    /// Sao chụp thông tin phiên hiện tại với cấu hình phiên bản API desktop.
    fn sticker_session(&self) -> Result<(Context, String, String, String), String> {
        let parts = self.session_parts()?;
        let mut ctx = parts.ctx;
        ctx.api_type = PC_API_TYPE;
        ctx.api_version = PC_API_VERSION;
        Ok((ctx, parts.secret, parts.cookies, parts.imei))
    }
}

// ---------------------------------------------------------------------------
// Mapping thuần (test được không cần mạng/DB)
// ---------------------------------------------------------------------------

fn map_search_stickers(v: &Value) -> Vec<Value> {
    v.get("data")
        .and_then(|d| d.as_array())
        .map(|arr| {
            let mut out: Vec<Value> = Vec::new();
            for m in arr {
                let Some(id) = m.get("sticker_id") else { continue };
                let Some(cat) = m.get("cate_id") else { continue };
                // API đôi khi trả trùng (id, cate_id) — giữ 1 lần, đúng thứ tự.
                if out
                    .iter()
                    .any(|x| x["id"] == *id && x["catId"] == *cat)
                {
                    continue;
                }
                out.push(json!({
                    "id": id,
                    "catId": cat,
                    "type": m.get("type").cloned().unwrap_or(json!(7)),
                }));
            }
            out
        })
        .unwrap_or_default()
}

fn sticker_num(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn map_pack_stickers(v: &Value) -> Vec<Value> {
    let arr = v
        .get("data")
        .and_then(|d| {
            d.as_array()
                .or_else(|| d.get("stickers").and_then(Value::as_array))
                .or_else(|| d.get("list").and_then(Value::as_array))
        })
        .or_else(|| v.as_array());
    arr.map(|arr| {
        arr.iter()
            .filter_map(|m| {
                let id = sticker_num(m.get("id").or_else(|| m.get("stickerId")))?;
                if id <= 0 {
                    return None;
                }
                let cat = sticker_num(
                    m.get("cateId")
                        .or_else(|| m.get("catId"))
                        .or_else(|| m.get("cate_id")),
                )
                .unwrap_or(0);
                // Ưu tiên `stickerWebpUrl` (nhẹ, sắc nét) trước khi fallback sang `stickerUrl`.
                let url = m
                    .get("stickerWebpUrl")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        m.get("stickerUrl")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                    })
                    .or_else(|| {
                        m.get("url")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                    })
                    .map(|s| Value::String(s.to_string()))
                    .unwrap_or(Value::Null);
                Some(json!({
                    "id": id,
                    "catId": cat,
                    "type": sticker_num(m.get("type")).unwrap_or(7),
                    "frames": sticker_num(m.get("totalFrames")).unwrap_or(0),
                    "duration": sticker_num(m.get("duration")).unwrap_or(0),
                    "url": url,
                    "sprite": m.get("stickerSpriteUrl").cloned().unwrap_or(Value::Null),
                }))
            })
            .collect()
    })
    .unwrap_or_default()
}

fn map_store_packs(catalog: &Value) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let Some(arr) = catalog.as_array() else {
        return out;
    };
    for x in arr {
        // Bộ thiếu id hoặc id <= 0 không render được — bỏ sớm; trùng id giữ 1.
        let id = x
            .get("id")
            .and_then(|v| v.as_i64())
            .or_else(|| {
                x.get("id")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<i64>().ok())
            })
            .unwrap_or(0);
        if id <= 0 || out.iter().any(|p| p["id"] == json!(id)) {
            continue;
        }
        out.push(json!({
            "id": id,
            "name": x.get("name"),
            "icon": x.get("iconUrl"),
            "cover": x.get("thumbImg"),
            "price": x.get("price"),
            "total": x.get("totalImage"),
            "version": x.get("version"),
        }));
    }
    out
}

fn extract_cat_ids(pt: &Value) -> Vec<i64> {
    let mut ids: Vec<i64> = Vec::new();
    if let Some(arr) = pt.pointer("/data/sticker_cates").and_then(|x| x.as_array()) {
        for c in arr {
            if let Some(id) = c
                .as_i64()
                .or_else(|| c.get("cate_id").and_then(|x| x.as_i64()))
                .or_else(|| c.get("cateId").and_then(|x| x.as_i64()))
            {
                if id > 0 && !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
    }
    ids
}

/// Đọc tệp cơ sở dữ liệu `.localstorage` cũ (định dạng SQLite, cột TEXT có thể mã hoá UTF-16).
/// Trả về (packs: map id→meta, recent: mảng StickerRef).
fn read_legacy_storage(path: &Path) -> (Vec<(String, Value)>, Vec<Value>) {
    let mut packs = Vec::new();
    let mut recent = Vec::new();
    // WAL mode: copy ra tmp để đọc không khoá DB đang mở.
    let tmp = std::env::temp_dir().join(format!(
        "zalo-import-{}.sqlite",
        path.file_stem().and_then(|s| s.to_str()).unwrap_or("x")
    ));
    if std::fs::copy(path, &tmp).is_ok() {
        if let Some(txt) = read_item_text(&tmp, "zalo_my_packs") {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&txt) {
                for (k, v) in map {
                    if k.parse::<i64>().is_ok_and(|id| id > 0) {
                        packs.push((k, v));
                    }
                }
            }
        }
        if let Some(txt) = read_item_text(&tmp, "zalo_stickers") {
            if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&txt) {
                recent.extend(arr);
            }
        }
        let _ = std::fs::remove_file(&tmp);
    }
    (packs, recent)
}

/// Đọc giá trị TEXT từ bảng `ItemTable` (hỗ trợ giải mã cả chuỗi UTF-16LE).
fn read_item_text(db_path: &Path, key: &str) -> Option<String> {
    let bytes = std::fs::read(db_path).ok()?;
    let key_b = key.as_bytes();
    let pos = bytes.windows(key_b.len()).position(|w| w == key_b)?;
    // value nằm sau key trong cùng record; thử vài vị trí '{'/'[' gần nhất.
    let hay = &bytes[pos + key_b.len()..];
    let mut starts = Vec::new();
    for (i, &b) in hay.iter().enumerate() {
        if b == b'{' || b == b'[' {
            starts.push(i);
            if starts.len() >= 4 {
                break;
            }
        }
    }
    for start in starts {
        if let Some(s) = decode_at(&hay[start..]) {
            return Some(s);
        }
    }
    None
}

/// Decode 1 lát cắt: thử UTF-16LE rồi UTF-8, lấy tiền tố JSON dài nhất.
fn decode_at(slice: &[u8]) -> Option<String> {
    // Thử UTF-16LE (byte NUL xen kẽ) rồi UTF-8.
    if slice.len() > 4 && slice[1] == 0 && slice[3] == 0 {
        let u16s: Vec<u16> = slice
            .as_chunks::<2>().0.iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&c| c != 0)
            .collect();
        let s = String::from_utf16_lossy(&u16s);
        // Cắt ở dấu đóng tương ứng: lấy đến hết JSON bằng cách thử parse tiền tố.
        if let Some(out) = longest_json_prefix(&s) {
            return Some(out);
        }
    }
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    longest_json_prefix(std::str::from_utf8(&slice[..end]).ok()?)
}

/// Lấy tiền tố dài nhất parse được thành JSON (vì không biết độ dài value).
fn longest_json_prefix(s: &str) -> Option<String> {
    let mut best: Option<String> = None;
    // JSON object/array: đóng ngoặc ở các vị trí '}' / ']' — thử từ dài đến ngắn
    // nhưng giới hạn: chỉ thử các vị trí đóng ngoặc (hiếm khi quá vài trăm).
    let closers: Vec<usize> = s
        .char_indices()
        .filter(|(_, c)| *c == '}' || *c == ']')
        .map(|(i, c)| i + c.len_utf8())
        .collect();
    for end in closers.iter().rev().take(400) {
        let cand = &s[..*end];
        if serde_json::from_str::<Value>(cand).is_ok() {
            best = Some(cand.to_string());
            break;
        }
    }
    best
}

fn store_cache_fresh(v: &Value) -> bool {
    let ts = v.get("ts").and_then(|x| x.as_i64()).unwrap_or(0);
    now_secs() - ts < STORE_TTL_SECS
}

fn scan_local_packs(base: &Path) -> Vec<Value> {
    let mut packs: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    let Ok(accounts) = std::fs::read_dir(base) else {
        return Vec::new();
    };
    for acc in accounts.flatten() {
        let stickers = acc.path().join("sticker");
        let Ok(cats) = std::fs::read_dir(&stickers) else {
            continue;
        };
        for cat in cats.flatten() {
            let Ok(cat_id) = cat.file_name().to_string_lossy().parse::<i64>() else {
                continue;
            };
            if cat_id <= 0 {
                continue;
            }
            let Ok(ids) = std::fs::read_dir(cat.path()) else {
                continue;
            };
            let entry = packs.entry(cat_id).or_default();
            for id in ids.flatten() {
                if let Ok(sid) = id.file_name().to_string_lossy().parse::<i64>() {
                    if sid > 0 && entry.len() < MAX_PACK_STICKERS && !entry.contains(&sid) {
                        entry.push(sid);
                    }
                }
            }
        }
    }
    packs
        .into_iter()
        .filter(|(_, ids)| !ids.is_empty())
        .map(|(cat, mut ids)| {
            ids.sort_unstable();
            json!({ "catId": cat, "stickers": ids })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Emoji asset
// ---------------------------------------------------------------------------

/// Đọc cặp sprite+map trong `dir`; trả `{sprite, map}` với `map` là chuỗi JSON.
fn read_emoji_pack(dir: &Path) -> Option<Value> {
    let sprite = dir.join("emoji-sprite.png");
    if !sprite.is_file() {
        return None;
    }
    let map = std::fs::read_to_string(dir.join("emoji-map.json")).ok()?;
    if map.trim().is_empty() {
        return None;
    }
    Some(json!({
        "sprite": sprite.to_string_lossy(),
        "map": map,
    }))
}

fn copy_emoji_assets(src: &Path, data_dir: &Path) -> Option<PathBuf> {
    std::fs::create_dir_all(data_dir).ok()?;
    let sprite = src.join("emoji-sprite.png");
    let map = src.join("emoji-map.json");
    if !sprite.is_file() || !map.is_file() {
        return None;
    }
    std::fs::copy(&sprite, data_dir.join("emoji-sprite.png")).ok()?;
    std::fs::copy(&map, data_dir.join("emoji-map.json")).ok()?;
    Some(data_dir.to_path_buf())
}

/// Tìm thư mục tài nguyên (`assets` hoặc `ui/assets`): cwd → cạnh binary (và các parent) → compile-time.
fn find_repo_ui_assets() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("assets"));
        candidates.push(cwd.join("ui/assets"));
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent();
        let mut depth = 0;
        while let Some(d) = dir {
            candidates.push(d.join("assets"));
            candidates.push(d.join("ui/assets"));
            dir = d.parent();
            depth += 1;
            if depth >= 8 {
                break;
            }
        }
    }
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets"));
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../ui/assets"));

    candidates
        .into_iter()
        .find(|dir| dir.join("emoji-sprite.png").is_file() && dir.join("emoji-map.json").is_file())
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Dựng payload gửi sticker cho `/api/group/sticker` và `/api/message/sticker`.
fn send_sticker_payload(
    is_group: bool,
    thread_id: &str,
    sticker_id: i64,
    cat_id: i64,
    sticker_type: i64,
    client_id: i64,
    imei: &str,
) -> Value {
    let mut payload = json!({
        "stickerId": sticker_id,
        "cateId": cat_id,
        "type": sticker_type,
        "clientId": client_id,
        "imei": imei,
        // Mọi payload gửi tin khác đều truyền `ttl: 0` (server áp mốc tự xoá theo cấu
        // hình hội thoại); thiếu trường này khiến server từ chối sticker trong hội
        // thoại tin nhắn tự huỷ trong khi text vẫn gửi được (#129).
        "ttl": 0,
        "zsource": -1,
    });
    if is_group {
        let grid = thread_id.trim().trim_start_matches('g');
        payload["grid"] = json!(grid);
    } else {
        payload["toid"] = json!(thread_id.trim());
    }
    payload
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let seq = SEQ.fetch_add(1, Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!(
            "zalo-app-stickers-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn search_mapping_shape_and_filter() {
        let v = json!({"data": [
            {"sticker_id": 1, "cate_id": 10, "type": 7},
            {"sticker_id": 2, "cate_id": 10},
            {"cate_id": 10}, // thiếu sticker_id → bỏ
            {"sticker_id": 3}, // thiếu cate_id → bỏ
        ]});
        let out = map_search_stickers(&v);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], json!({"id": 1, "catId": 10, "type": 7}));
        assert_eq!(out[1], json!({"id": 2, "catId": 10, "type": 7}));
    }

    #[test]
    fn pack_mapping_shape_and_defaults() {
        let v = json!({"data": [{
            "id": 5,
            "cateId": 10,
            "totalFrames": 12,
            "duration": 900,
            "stickerUrl": "https://a.zdn.vn/s.png",
            "stickerSpriteUrl": "https://a.zdn.vn/sp.png"
        }, {
            "id": 6,
            "cateId": 10
        }, {
            "cateId": 10
        }]});
        let out = map_pack_stickers(&v);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["id"], 5);
        assert_eq!(out[0]["frames"], 12);
        assert_eq!(out[0]["url"], "https://a.zdn.vn/s.png");
        assert_eq!(out[1]["type"], 7);
        assert_eq!(out[1]["frames"], 0);
        assert!(out[1]["url"].is_null());
    }

    #[test]
    fn store_mapping_shape() {
        let v = json!([{
            "id": 1, "name": "Mèo", "iconUrl": "https://a.zdn.vn/i.png",
            "thumbImg": "https://a.zdn.vn/c.png", "price": 0, "totalImage": 24,
            "version": 3
        }]);
        let out = map_store_packs(&v);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["id"], 1);
        assert_eq!(out[0]["name"], "Mèo");
        assert_eq!(out[0]["icon"], "https://a.zdn.vn/i.png");
        assert_eq!(out[0]["cover"], "https://a.zdn.vn/c.png");
        assert_eq!(out[0]["total"], 24);
        assert_eq!(out[0]["version"], 3);
    }

    #[test]
    fn store_mapping_dedupes_and_skips_invalid_ids() {
        let v = json!([
            {"id": 7, "name": "A"},
            {"id": 7, "name": "A-trùng"},
            {"id": 0, "name": "id 0"},
            {"id": -3, "name": "âm"},
            {"name": "thiếu id"},
            {"id": "9", "name": "id chuỗi"},
        ]);
        let out = map_store_packs(&v);
        let ids: Vec<i64> = out.iter().map(|p| p["id"].as_i64().unwrap()).collect();
        assert_eq!(ids, vec![7, 9]);
        assert_eq!(out[0]["name"], "A", "trùng id giữ bản đầu");
    }

    #[test]
    fn search_mapping_dedupes_same_id_and_cat() {
        let v = json!({"data": [
            {"sticker_id": 1, "cate_id": 10, "type": 7},
            {"sticker_id": 1, "cate_id": 10}, // trùng (id, cate) → bỏ
            {"sticker_id": 1, "cate_id": 11}, // khác bộ → giữ
            {"sticker_id": 2, "cate_id": 10},
        ]});
        let out = map_search_stickers(&v);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0]["catId"], 10);
        assert_eq!(out[1]["catId"], 11);
        assert_eq!(out[2]["id"], 2);
    }

    #[test]
    fn cat_ids_dedup_and_positive() {
        let pt = json!({"data": {"sticker_cates": [
            10, {"cate_id": 11}, {"cateId": 11}, 0, -2, {"cate_id": 12}
        ]}});
        assert_eq!(extract_cat_ids(&pt), vec![10, 11, 12]);
        assert!(extract_cat_ids(&json!({})).is_empty());
    }

    #[test]
    fn read_emoji_pack_prefers_data_dir_pair() {
        let dir = temp_dir("emoji");
        assert!(read_emoji_pack(&dir).is_none());
        std::fs::write(dir.join("emoji-sprite.png"), b"png").unwrap();
        assert!(read_emoji_pack(&dir).is_none(), "thiếu map phải trả None");
        std::fs::write(dir.join("emoji-map.json"), r#"{"a":1}"#).unwrap();
        let v = read_emoji_pack(&dir).expect("pack");
        assert_eq!(v["map"], r#"{"a":1}"#);
        assert!(v["sprite"].as_str().unwrap().ends_with("emoji-sprite.png"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_emoji_assets_into_data_dir() {
        let src = temp_dir("emoji-src");
        let data = temp_dir("emoji-data");
        std::fs::write(src.join("emoji-sprite.png"), b"png").unwrap();
        std::fs::write(src.join("emoji-map.json"), r#"{"b":2}"#).unwrap();
        let dir = copy_emoji_assets(&src, &data).expect("copy");
        assert_eq!(dir, data);
        let v = read_emoji_pack(&data).expect("pack");
        assert_eq!(v["map"], r#"{"b":2}"#);
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn scan_local_packs_groups_by_category() {
        let base = temp_dir("local-packs");
        let cat = base.join("acc1/sticker/42");
        std::fs::create_dir_all(cat.join("7")).unwrap();
        std::fs::create_dir_all(cat.join("8")).unwrap();
        std::fs::create_dir_all(base.join("acc1/sticker/9")).unwrap();
        std::fs::create_dir_all(base.join("acc1/sticker/not-a-cat")).unwrap();
        let packs = scan_local_packs(&base);
        assert_eq!(packs.len(), 1);
        assert_eq!(packs[0]["catId"], 42);
        let ids = packs[0]["stickers"].as_array().unwrap();
        assert_eq!(ids, &vec![json!(7), json!(8)]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn send_sticker_payload_uses_cate_id_for_group_and_dm() {
        let grp = send_sticker_payload(true, "g559422071561687871", 46984, 12003, 3, 1700000000000, "imei-1");
        assert_eq!(grp["cateId"], 12003);
        assert!(grp.get("catId").is_none());
        assert_eq!(grp["grid"], "559422071561687871");
        assert!(grp.get("toid").is_none());
        assert!(grp.get("visibility").is_none());
        assert_eq!(grp["zsource"], -1);
        assert_eq!(grp["ttl"], 0);

        let dm = send_sticker_payload(false, "1199030532497728607", 46984, 12003, 7, 1700000000000, "imei-1");
        assert_eq!(dm["cateId"], 12003);
        assert_eq!(dm["ttl"], 0);
        assert_eq!(dm["toid"], "1199030532497728607");
        assert!(dm.get("grid").is_none());
    }
}
