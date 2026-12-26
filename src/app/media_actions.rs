//! Hành động Picker: Sticker, Emoji, GIF & Kho sticker (GPUI).
//!
//! Toàn bộ request `api::*` chạy trên Tokio pool qua `crate::app::spawn_bg(...)`,
//! khoá chống trùng theo từng gói sticker qua `tokio::sync::Mutex`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use gpui::{App, AsyncApp, Entity};

use crate::api;
use crate::app::{spawn_bg, AppEvent, AppStore};
use crate::i18n::t;

/// Số section bộ tối đa hiển thị ở view chính (Zalo: 12).
pub const MAIN_PACK_LIMIT: usize = 12;

fn pack_inflight(cat: i64) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<i64, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().expect("pack inflight map");
    guard
        .entry(cat)
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

pub fn open_picker(store: Entity<AppStore>, tab: usize, cx: &mut App) {
    let (closed, kw) = store.update(cx, |s, cx| {
        if s.sticker_open && s.pick_tab == tab {
            s.sticker_open = false;
            cx.notify();
            return (true, String::new());
        }
        s.sticker_open = true;
        s.pick_tab = tab;
        cx.notify();
        (false, s.sticker_kw.clone())
    });
    if closed {
        return;
    }
    if tab == 0 {
        open_stickers(store, cx);
    } else if tab == 1 {
        load_emoji(store, cx);
    } else if tab == 2 {
        load_gifs(store, kw, cx);
    }
}

pub fn load_emoji(store: Entity<AppStore>, cx: &mut App) {
    if !store.read(cx).emoji_entries.is_empty() {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        if let Ok(pack) = spawn_bg(async move { api::emoji_pack().await }).await {
            crate::ui::reaction::prime_reaction_positions(&pack.entries);
            store.update(cx, |s, cx| {
                s.emoji_entries = pack.entries;
                cx.notify();
            });
        }
    })
    .detach();
}

pub fn load_gifs(store: Entity<AppStore>, query: String, cx: &mut App) {
    let gen = store.update(cx, |s, cx| {
        s.gif_search_gen = s.gif_search_gen.wrapping_add(1);
        s.gif_loading = true;
        s.gif_err.clear();
        cx.notify();
        s.gif_search_gen
    });
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move {
            if query.trim().is_empty() {
                api::gif_trending().await
            } else {
                api::gif_search(&query).await
            }
        })
        .await;
        store.update(cx, |s, cx| {
            if s.gif_search_gen != gen {
                return;
            }
            match res {
                Ok(Ok(items)) => s.gif_items = items,
                Ok(Err(e)) => {
                    s.gif_err = e;
                    s.gif_items.clear();
                }
                Err(e) => {
                    s.gif_err = e.to_string();
                    s.gif_items.clear();
                }
            }
            s.gif_loading = false;
            cx.notify();
        });
    })
    .detach();
}

pub fn send_gif_now(store: Entity<AppStore>, gif: api::GifItem, cx: &mut App) {
    let tid = store.update(cx, |s, cx| {
        if s.is_active_group_send_locked() {
            if !s.sticker_keep_open {
                s.sticker_open = false;
            }
            cx.notify();
            return None;
        }
        let Some(tid) = s.active.clone() else {
            let lang = s.lang();
            s.show_toast(
                t(
                    lang,
                    "Hãy chọn một hội thoại trước",
                    "Please select a conversation first",
                ),
                true,
                cx,
            );
            return None;
        };
        if !s.sticker_keep_open {
            s.sticker_open = false;
        }
        cx.emit(AppEvent::FocusComposer);
        cx.notify();
        Some(tid)
    });
    let Some(tid) = tid else {
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let res = spawn_bg(async move { api::send_gif(&tid_bg, &gif).await }).await;
        match res {
            Ok(Ok(())) => {
                let st = store.clone();
                cx.update(|cx| crate::app::chat_actions::load_chat_now(st, tid, cx));
            }
            Ok(Err(e)) => {
                store.update(cx, |s, cx| s.show_toast(e, true, cx));
            }
            Err(e) => {
                store.update(cx, |s, cx| s.show_toast(e.to_string(), true, cx));
            }
        }
    })
    .detach();
}

pub fn open_stickers(store: Entity<AppStore>, cx: &mut App) {
    let saved = api::saved_packs();
    let recent = api::recent_stickers();
    let should_fetch = store.update(cx, |s, cx| {
        s.saved_packs = saved;
        s.sticker_recent = recent;
        let skip =
            s.sticker_loading || (!s.sticker_packs.is_empty() && !s.sticker_store_packs.is_empty());
        if !skip {
            s.sticker_loading = true;
        }
        cx.notify();
        !skip
    });
    if !should_fetch {
        return;
    }

    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move {
            let (owned, mut store_packs) =
                tokio::join!(api::my_sticker_packs(), api::sticker_store());
            for &cid in &owned {
                if cid > 0 && !store_packs.iter().any(|p| p.id == cid) {
                    if let Some(detail) = api::sticker_pack_detail(cid).await {
                        store_packs.push(detail);
                    }
                }
            }
            (owned, store_packs)
        })
        .await;

        let Ok((owned, store_packs)) = res else {
            store.update(cx, |s, cx| {
                s.sticker_loading = false;
                cx.notify();
            });
            return;
        };

        let (packs, cat) = store.update(cx, |s, cx| {
            s.owned_packs = owned.clone();
            s.sticker_store_packs = store_packs.clone();
            let packs = api::merge_packs(&s.saved_packs, &owned, &store_packs);
            s.sticker_packs = packs.clone();
            s.sticker_loading = false;
            cx.notify();
            (packs, s.sticker_cat)
        });

        for p in packs.iter().take(MAIN_PACK_LIMIT) {
            let pid = p.id;
            let st = store.clone();
            cx.spawn(async move |cx: &mut AsyncApp| {
                let _ = load_pack_stickers_async(st, pid, cx).await;
            })
            .detach();
        }
        if cat > 0 {
            let _ = load_pack_stickers_async(store, cat, cx).await;
        }
    })
    .detach();
}

/// Tải danh sách sticker của 1 bộ vào cache dùng chung; gộp các caller song song cho cùng `cat`.
pub async fn load_pack_stickers_async(
    store: Entity<AppStore>,
    cat: i64,
    cx: &mut AsyncApp,
) -> Vec<api::StickerHit> {
    if let Some(hits) = store.read_with(cx, |s, _| s.sticker_pack_hits.get(&cat).cloned()) {
        return hits;
    }
    let lock = pack_inflight(cat);
    let _guard = lock.lock().await;
    // Caller đi sau: leader đã fetch xong trong lúc chờ → nhận ngay kết quả cache.
    if let Some(hits) = store.read_with(cx, |s, _| s.sticker_pack_hits.get(&cat).cloned()) {
        return hits;
    }
    let already_loading = store.read_with(cx, |s, _| s.sticker_pack_loading.contains(&cat));
    if already_loading {
        return Vec::new();
    }
    store.update(cx, |s, cx| {
        s.sticker_pack_loading.push(cat);
        cx.notify();
    });

    let fetched = spawn_bg(async move { api::pack_stickers(cat).await }).await;
    let hits = match fetched {
        Ok(Ok(list)) if !list.is_empty() => list,
        _ => Vec::new(),
    };

    store.update(cx, |s, cx| {
        if !hits.is_empty() {
            s.sticker_pack_hits.insert(cat, hits.clone());
        }
        s.sticker_pack_loading.retain(|c| *c != cat);
        cx.notify();
    });
    hits
}

pub fn load_pack(store: Entity<AppStore>, cat: i64, cx: &mut App) {
    store.update(cx, |s, cx| {
        s.sticker_cat = cat;
        cx.notify();
    });
    cx.spawn(async move |cx: &mut AsyncApp| {
        let _ = load_pack_stickers_async(store, cat, cx).await;
    })
    .detach();
}

pub fn toggle_saved_pack(store: Entity<AppStore>, cat: i64, cx: &mut App) {
    if cat <= 0 {
        store.update(cx, |s, cx| {
            let lang = s.lang();
            s.show_toast(
                t(
                    lang,
                    "Chọn một bộ sticker trước",
                    "Please choose a sticker pack first",
                ),
                true,
                cx,
            );
        });
        return;
    }

    let (pack, already_have) = {
        let s = store.read(cx);
        let store_packs = &s.sticker_store_packs;
        let pack = s
            .downloaded_packs()
            .into_iter()
            .find(|p| p.id == cat)
            .or_else(|| store_packs.iter().find(|p| p.id == cat).cloned())
            .unwrap_or(api::StickerPack {
                id: cat,
                name: api::pack_display_name(cat, &[], store_packs),
                ..Default::default()
            });
        let was_saved = s.saved_packs.iter().any(|p| p.id == cat);
        let was_owned = s.owned_packs.contains(&cat);
        (pack, was_saved || was_owned)
    };

    if already_have {
        remove_sticker_pack(store, cat, cx);
        return;
    }

    match api::save_pack(&pack) {
        Ok(()) => {
            let saved = api::saved_packs();
            store.update(cx, |s, cx| {
                let lang = s.lang();
                s.saved_packs = saved.clone();
                if !s.owned_packs.contains(&cat) {
                    s.owned_packs.push(cat);
                }
                s.sticker_packs =
                    api::merge_packs(&saved, &s.owned_packs, &s.sticker_store_packs);
                s.show_toast(
                    format!("{} {}", t(lang, "Đã lưu", "Saved"), pack.name),
                    false,
                    cx,
                );
            });
            cx.spawn(async move |cx: &mut AsyncApp| {
                spawn_bg(async move {
                    let _ = api::sync_personalized_pack(cat, true).await;
                });
                let hits = load_pack_stickers_async(store, cat, cx).await;
                spawn_bg(async move {
                    for h in hits {
                        let url = h.thumb_src(130);
                        let _ = api::photo_thumb_bytes(&url, 130).await;
                    }
                });
            })
            .detach();
        }
        Err(e) => {
            store.update(cx, |s, cx| s.show_toast(e, true, cx));
        }
    }
}

/// Xoá một bộ sticker (kể cả bộ đồng bộ từ server Zalo) và gọi API `personalized/update`.
pub fn remove_sticker_pack(store: Entity<AppStore>, cat: i64, cx: &mut App) {
    if cat <= 0 {
        return;
    }
    let _ = api::unsave_pack(cat);
    let saved = api::saved_packs();
    let ordered_ids = store.update(cx, |s, cx| {
        let lang = s.lang();
        let pack_name = s
            .sticker_packs
            .iter()
            .find(|p| p.id == cat)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| format!("Bộ {cat}"));
        s.saved_packs = saved;
        s.owned_packs.retain(|&id| id != cat);
        s.sticker_packs.retain(|p| p.id != cat);
        let ordered_ids: Vec<i64> = s.sticker_packs.iter().map(|p| p.id).collect();
        s.show_toast(
            format!("{} {}", t(lang, "Đã xoá bộ", "Removed pack"), pack_name),
            false,
            cx,
        );
        ordered_ids
    });

    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move {
            if let Err(e) = api::sync_personalized_order(ordered_ids).await {
                if let Err(e2) = api::sync_personalized_pack(cat, false).await {
                    return Err(format!("{e} ({e2})"));
                }
            }
            Ok::<(), String>(())
        })
        .await;
        if let Ok(Err(err)) = res {
            store.update(cx, |s, cx| s.show_toast(err, true, cx));
        }
    })
    .detach();
}

/// Kéo-thả đổi vị trí bộ sticker `from_id` sang vị trí của `to_id`, lưu cục bộ & đồng bộ server Zalo.
pub fn reorder_sticker_packs(store: Entity<AppStore>, from_id: i64, to_id: i64, cx: &mut App) {
    if from_id <= 0 || to_id <= 0 || from_id == to_id {
        return;
    }
    let ordered_ids = store.update(cx, |s, cx| {
        let Some(src_idx) = s.sticker_packs.iter().position(|p| p.id == from_id) else {
            return None;
        };
        let Some(dst_idx) = s.sticker_packs.iter().position(|p| p.id == to_id) else {
            return None;
        };
        let item = s.sticker_packs.remove(src_idx);
        s.sticker_packs.insert(dst_idx, item);
        let ordered_ids: Vec<i64> = s.sticker_packs.iter().map(|p| p.id).collect();
        s.owned_packs = ordered_ids.clone();
        let _ = api::reorder_saved_packs(&s.sticker_packs);
        s.saved_packs = s.sticker_packs.clone();
        cx.notify();
        Some(ordered_ids)
    });

    let Some(ordered_ids) = ordered_ids else {
        return;
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move { api::sync_personalized_order(ordered_ids).await }).await;
        if let Ok(Err(e)) = res {
            store.update(cx, |s, cx| s.show_toast(e, true, cx));
        }
    })
    .detach();
}

pub fn note_sticker_recent(store: Entity<AppStore>, id: i64, cat: i64, kind: i64, cx: &mut App) {
    if id <= 0 {
        return;
    }
    let recent = api::note_recent(id, cat, kind);
    store.update(cx, |s, cx| {
        s.sticker_recent = recent;
        cx.notify();
    });
}

// --- Điều hướng view của picker (Zalo PickPanel) ---

pub fn picker_open_pack(store: Entity<AppStore>, id: i64, from_store: bool, cx: &mut App) {
    store.update(cx, |s, cx| {
        if !from_store {
            s.pick_store_view = false;
        }
        s.pick_pack_from_store = from_store;
        s.pick_pack_view = Some(id);
        cx.notify();
    });
    load_pack(store, id, cx);
}

pub fn picker_back_from_pack(store: Entity<AppStore>, cx: &mut App) {
    store.update(cx, |s, cx| {
        let from_store = s.pick_pack_from_store;
        s.pick_pack_view = None;
        if !from_store {
            s.sticker_kw.clear();
            s.sticker_hits.clear();
            s.sticker_searching = false;
            s.sticker_search_err.clear();
        }
        cx.notify();
    });
}

pub fn picker_back_to_main(store: Entity<AppStore>, cx: &mut App) {
    store.update(cx, |s, cx| {
        s.pick_pack_view = None;
        s.pick_store_view = false;
        s.sticker_kw.clear();
        s.sticker_hits.clear();
        s.sticker_searching = false;
        s.sticker_search_err.clear();
        cx.notify();
    });
}

pub fn picker_open_store(store: Entity<AppStore>, cx: &mut App) {
    store.update(cx, |s, cx| {
        s.pick_store_view = true;
        s.pick_store_tab = 0;
        s.pick_pack_view = None;
        s.sticker_kw.clear();
        s.sticker_hits.clear();
        s.sticker_searching = false;
        s.sticker_search_err.clear();
        cx.notify();
    });
    open_stickers(store, cx);
}

pub fn run_sticker_search(store: Entity<AppStore>, gen: u64, cx: &mut App) {
    let kw = store.update(cx, |s, cx| {
        let kw = s.sticker_kw.trim().to_string();
        s.sticker_search_err.clear();
        if kw.is_empty() {
            s.sticker_hits.clear();
            s.sticker_searching = false;
        } else {
            s.sticker_searching = true;
        }
        cx.notify();
        kw
    });
    if kw.is_empty() {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = spawn_bg(async move { api::search_stickers(&kw).await }).await;
        store.update(cx, |s, cx| {
            if gen != 0 && s.sticker_search_gen != gen {
                return;
            }
            match res {
                Ok(Ok(hits)) => {
                    s.sticker_hits = hits;
                }
                Ok(Err(e)) => {
                    s.sticker_hits.clear();
                    s.sticker_search_err = e;
                }
                Err(e) => {
                    s.sticker_hits.clear();
                    s.sticker_search_err = e.to_string();
                }
            }
            s.sticker_searching = false;
            cx.notify();
        });
    })
    .detach();
}

pub fn open_sticker_pack_preview(store: Entity<AppStore>, cat: i64, cx: &mut App) {
    if cat <= 0 {
        return;
    }
    let (known, need_open_stickers) = store.update(cx, |s, cx| {
        s.sticker_preview_pack = Some(cat);
        let known = s
            .downloaded_packs()
            .into_iter()
            .find(|p| p.id == cat)
            .or_else(|| s.sticker_store_packs.iter().find(|p| p.id == cat).cloned());
        s.sticker_preview_detail = known.clone();
        let need_open = s.sticker_packs.is_empty() && s.sticker_store_packs.is_empty();
        cx.notify();
        (known, need_open)
    });
    if need_open_stickers {
        open_stickers(store.clone(), cx);
    }
    load_pack(store.clone(), cat, cx);
    if known.is_none() {
        cx.spawn(async move |cx: &mut AsyncApp| {
            if let Ok(Some(detail)) =
                spawn_bg(async move { api::sticker_pack_detail(cat).await }).await
            {
                store.update(cx, |s, cx| {
                    if s.sticker_preview_pack == Some(cat) {
                        s.sticker_preview_detail = Some(detail);
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }
}

pub fn send_sticker_now(store: Entity<AppStore>, sid: i64, cat: i64, kind: i64, cx: &mut App) {
    let tid = {
        let s = store.read(cx);
        if s.is_active_group_send_locked() {
            return;
        }
        let Some(tid) = s.active.clone() else {
            return;
        };
        tid
    };
    note_sticker_recent(store.clone(), sid, cat, kind, cx);
    store.update(cx, |s, cx| {
        if !s.sticker_keep_open {
            s.sticker_open = false;
        }
        cx.emit(AppEvent::FocusComposer);
        cx.notify();
    });
    cx.spawn(async move |cx: &mut AsyncApp| {
        let tid_bg = tid.clone();
        let res = spawn_bg(async move { api::send_sticker(&tid_bg, sid, cat, kind).await }).await;
        match res {
            Ok(Ok(())) => {
                let st = store.clone();
                cx.update(|cx| crate::app::chat_actions::load_chat_now(st, tid, cx));
            }
            Ok(Err(e)) => {
                store.update(cx, |s, cx| s.show_toast(e, true, cx));
            }
            Err(e) => {
                store.update(cx, |s, cx| s.show_toast(e.to_string(), true, cx));
            }
        }
    })
    .detach();
}
