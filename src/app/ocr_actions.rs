//! Điều phối OCR cục bộ (Slice S8): cache LRU kết quả theo
//! `(image_key, rot)` + tải/xoá mô hình trên nền (`spawn_bg` → `AppStore`).

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use gpui::{App, AsyncApp, Entity};

use crate::app::{spawn_bg, AppStore};
use crate::i18n::t;
use crate::system::ocr::{self, OcrDownloadProgress, OcrResult};

/// Giới hạn cache LRU kết quả OCR (đọc lại tức thì 0 ms).
pub const OCR_CACHE_CAP: usize = 48;

fn result_cache() -> &'static Mutex<VecDeque<(String, OcrResult)>> {
    static CACHE: OnceLock<Mutex<VecDeque<(String, OcrResult)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn lock_cache() -> std::sync::MutexGuard<'static, VecDeque<(String, OcrResult)>> {
    result_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Khoá cache theo ảnh gốc và góc xoay hiện tại (tương thích cũ = Auto).
pub fn cache_key(image_key: &str, rot: u32) -> String {
    cache_key_for_lang(image_key, rot, ocr::OcrLangChoice::Auto)
}

/// Khoá cache theo ảnh, góc xoay và lựa chọn ngôn ngữ. `Auto` giữ nguyên
/// định dạng cũ `{image_key}@{rot}`; gói cụ thể thêm hậu tố `#{code}`.
pub fn cache_key_for_lang(image_key: &str, rot: u32, choice: ocr::OcrLangChoice) -> String {
    match choice {
        ocr::OcrLangChoice::Auto => format!("{image_key}@{rot}"),
        ocr::OcrLangChoice::Pack(p) => format!("{image_key}@{rot}#{}", p.code()),
    }
}

/// Đọc kết quả đã cache; mục vừa đọc được đẩy lên đầu LRU (giữ sống lâu nhất).
pub fn cached_result(key: &str) -> Option<OcrResult> {
    let mut cache = lock_cache();
    let pos = cache.iter().position(|(k, _)| k == key)?;
    let (k, v) = cache.remove(pos)?;
    let result = v.clone();
    cache.push_front((k, v));
    Some(result)
}

/// Chèn/cập nhật kết quả, giữ tối đa [`OCR_CACHE_CAP`] mục (đuổi mục cũ nhất).
pub fn put_cached_result(key: String, result: OcrResult) {
    let mut cache = lock_cache();
    if let Some(pos) = cache.iter().position(|(k, _)| k == &key) {
        cache.remove(pos);
    }
    cache.push_front((key, result));
    while cache.len() > OCR_CACHE_CAP {
        cache.pop_back();
    }
}

/// Xoá toàn bộ cache kết quả OCR (khi xoá mô hình / đổi engine).
pub fn clear_cache() {
    lock_cache().clear();
}

fn initial_progress_for(pack: ocr::OcrLangPack) -> OcrDownloadProgress {
    OcrDownloadProgress {
        file_index: 1,
        file_total: 3,
        file_name: ocr::DET_FILE.to_string(),
        downloaded_bytes: 0,
        total_bytes: pack.download_total_bytes(),
        failed: None,
        pack: Some(pack),
    }
}

/// Tải mô hình OCR qua HTTPS + SHA-256 trên nền, đẩy tiến độ live về
/// `AppStore` (throttle ở tầng tải ~64KB + throttle nhẹ phía tiêu thụ).
/// API cũ: tải gói Tiếng Việt (ViLatin).
pub fn download_ocr_models_now(store: Entity<AppStore>, cx: &mut App) {
    download_ocr_pack_now(store, ocr::OcrLangPack::ViLatin, cx);
}

/// Tải một gói ngôn ngữ OCR cụ thể qua HTTPS + SHA-256 trên nền, đẩy tiến
/// độ live (kèm `pack`) về `AppStore`.
pub fn download_ocr_pack_now(store: Entity<AppStore>, pack: ocr::OcrLangPack, cx: &mut App) {
    if store
        .read(cx)
        .ocr_download
        .as_ref()
        .is_some_and(|p| p.failed.is_none())
    {
        return;
    }
    store.update(cx, |s, cx| {
        s.ocr_download = Some(initial_progress_for(pack));
        cx.notify();
    });

    let (prog_tx, mut prog_rx) = tokio::sync::mpsc::unbounded_channel::<OcrDownloadProgress>();
    let dl_handle = spawn_bg(async move {
        ocr::download_pack(pack, move |p| {
            let _ = prog_tx.send(p);
        })
        .await
    });

    // Một task duy nhất tiêu thụ toàn bộ tiến độ trước rồi mới chốt trạng thái
    // sau khi `prog_tx` đóng (tác vụ tải kết thúc) -> loại bỏ 100% race condition
    // ghi đè tiến độ trễ lên trạng thái đã hoàn tất/lỗi.
    cx.spawn(async move |cx: &mut AsyncApp| {
        let mut last_applied = Instant::now() - Duration::from_secs(1);
        while let Some(progress) = prog_rx.recv().await {
            if last_applied.elapsed() < Duration::from_millis(66) && progress.failed.is_none() {
                continue;
            }
            last_applied = Instant::now();
            cx.update(|cx| {
                store.update(cx, |s, cx| {
                    s.ocr_download = Some(progress);
                    cx.notify();
                });
            });
        }
        let result = match dl_handle.await {
            Ok(r) => r,
            Err(e) => Err(format!("Tác vụ tải mô hình OCR bị gián đoạn: {e}")),
        };
        cx.update(|cx| {
            store.update(cx, |s, cx| {
                let lang = s.lang();
                match result {
                    Ok(()) => {
                        s.ocr_download = None;
                        s.ocr_model_rev = s.ocr_model_rev.wrapping_add(1);
                        s.show_toast(
                            format!(
                                "{} {} — {}",
                                t(lang, "Đã tải xong gói OCR", "OCR pack downloaded"),
                                pack.full_label(lang.is_en()),
                                t(
                                    lang,
                                    "sẵn sàng nhận diện cục bộ",
                                    "ready for on-device recognition",
                                ),
                            ),
                            false,
                            cx,
                        );
                    }
                    Err(err) => {
                        let mut progress = s
                            .ocr_download
                            .clone()
                            .unwrap_or_else(|| initial_progress_for(pack));
                        progress.failed = Some(err);
                        s.ocr_download = Some(progress);
                        s.show_toast(
                            t(
                                lang,
                                "Không tải được mô hình OCR",
                                "Failed to download the OCR model",
                            ),
                            true,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        });
    })
    .detach();
}

/// Xoá một gói ngôn ngữ OCR trên nền: xoá cache LRU (`clear_cache()`),
/// tăng `ocr_model_rev` và hiện toast rõ tên gói.
pub fn delete_ocr_pack_now(store: Entity<AppStore>, pack: ocr::OcrLangPack, cx: &mut App) {
    if store
        .read(cx)
        .ocr_download
        .as_ref()
        .is_some_and(|p| p.failed.is_none())
    {
        return;
    }
    let handle = spawn_bg(async move {
        tokio::task::spawn_blocking(move || ocr::delete_pack(pack))
            .await
            .map_err(|e| format!("Tác vụ xoá gói OCR bị gián đoạn: {e}"))?
    });

    cx.spawn(async move |cx: &mut AsyncApp| {
        let result = match handle.await {
            Ok(r) => r,
            Err(e) => Err(format!("Tác vụ xoá gói OCR bị gián đoạn: {e}")),
        };
        cx.update(|cx| {
            store.update(cx, |s, cx| {
                let lang = s.lang();
                match result {
                    Ok(()) => {
                        clear_cache();
                        s.ocr_download = None;
                        s.ocr_model_rev = s.ocr_model_rev.wrapping_add(1);
                        s.show_toast(
                            format!(
                                "{} {}",
                                t(lang, "Đã xoá gói OCR", "OCR pack removed"),
                                pack.full_label(lang.is_en()),
                            ),
                            false,
                            cx,
                        );
                    }
                    Err(err) => {
                        s.show_toast(
                            format!(
                                "{}: {err}",
                                t(
                                    lang,
                                    "Không xoá được gói OCR",
                                    "Failed to remove the OCR pack"
                                )
                            ),
                            true,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        });
    })
    .detach();
}

/// Xoá mô hình OCR trên nền: giải phóng đĩa + session ONNX trong RAM,
/// xoá cache LRU và tăng `ocr_model_rev` để UI tự refresh.
pub fn delete_ocr_models_now(store: Entity<AppStore>, cx: &mut App) {
    if store
        .read(cx)
        .ocr_download
        .as_ref()
        .is_some_and(|p| p.failed.is_none())
    {
        return;
    }
    let handle = spawn_bg(async {
        tokio::task::spawn_blocking(ocr::delete_models)
            .await
            .map_err(|e| format!("Tác vụ xoá mô hình OCR bị gián đoạn: {e}"))?
    });

    cx.spawn(async move |cx: &mut AsyncApp| {
        let result = match handle.await {
            Ok(r) => r,
            Err(e) => Err(format!("Tác vụ xoá mô hình OCR bị gián đoạn: {e}")),
        };
        cx.update(|cx| {
            store.update(cx, |s, cx| {
                let lang = s.lang();
                match result {
                    Ok(()) => {
                        clear_cache();
                        s.ocr_download = None;
                        s.ocr_model_rev = s.ocr_model_rev.wrapping_add(1);
                        s.show_toast(
                            t(
                                lang,
                                "Đã xoá mô hình OCR",
                                "OCR model removed",
                            ),
                            false,
                            cx,
                        );
                    }
                    Err(err) => {
                        s.show_toast(
                            format!(
                                "{}: {err}",
                                t(
                                    lang,
                                    "Không xoá được mô hình OCR",
                                    "Failed to remove the OCR model"
                                )
                            ),
                            true,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        });
    })
    .detach();
}

/// Chuyển khung BGRA8 (`gpui::RenderImage`, premultiplied/straight) sang
/// `image::RgbaImage` (RGBA8) cho engine OCR: đảo kênh B↔R, giữ alpha gốc
/// (hoặc 255 khi alpha gốc bằng 0 để tránh pixel trong suốt bị coi là đen).
/// Trả `None` khi bộ đệm ngắn hơn `width * height * 4` hoặc kích thước bằng 0.
pub fn bgra_frame_to_rgba(raw: &[u8], width: u32, height: u32) -> Option<image::RgbaImage> {
    if width == 0 || height == 0 {
        return None;
    }
    let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    if raw.len() < expected {
        return None;
    }
    let mut out = image::RgbaImage::new(width, height);
    for (dst, src) in out.pixels_mut().zip(raw.as_chunks::<4>().0.iter()) {
        let alpha = if src[3] == 0 { 255 } else { src[3] };
        *dst = image::Rgba([src[2], src[1], src[0], alpha]);
    }
    Some(out)
}

/// Chuyển khung hình đầu tiên của `gpui::RenderImage` đã giải mã sẵn (tự khớp
/// góc xoay `rot` vì cache/media đã xoay pixel) sang `RgbaImage` cho OCR.
/// Gọi trên `spawn_blocking` với `Arc<RenderImage>` để luồng UI 0 copy/block.
pub fn render_image_to_rgba(img: &gpui::RenderImage) -> Option<image::RgbaImage> {
    let sz = img.size(0);
    let width = sz.width.0.max(0) as u32;
    let height = sz.height.0.max(0) as u32;
    let raw = img.as_bytes(0)?;
    bgra_frame_to_rgba(raw, width, height)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_result(text: &str) -> OcrResult {
        OcrResult {
            lines: vec![ocr::OcrLine {
                text: text.to_string(),
                bbox_norm: (0.0, 0.0, 0.5, 0.1),
                confidence: 0.9,
            }],
            full_text: text.to_string(),
            engine_name: "test",
            elapsed_ms: 1,
            low_confidence_hint: false,
        }
    }

    #[test]
    fn ocr_lru_cache_bounds_at_48_and_promotes_hits() {
        clear_cache();
        assert_eq!(cache_key("img1", 90), "img1@90");
        // Auto giữ nguyên định dạng cũ; gói cụ thể thêm hậu tố #{code}.
        assert_eq!(
            cache_key_for_lang("img1", 90, ocr::OcrLangChoice::Auto),
            cache_key("img1", 90)
        );
        assert_eq!(
            cache_key_for_lang("img1", 90, ocr::OcrLangChoice::Pack(ocr::OcrLangPack::Korean)),
            "img1@90#ko"
        );
        for i in 0..60 {
            put_cached_result(cache_key(&format!("img{i}"), 0), dummy_result(&format!("t{i}")));
        }
        assert_eq!(lock_cache().len(), OCR_CACHE_CAP);
        // 12 mục cũ nhất (k0..k11) bị đuổi; k59 còn.
        assert!(cached_result(&cache_key("img0", 0)).is_none());
        let hit = cached_result(&cache_key("img59", 0)).expect("k59 còn trong cache");
        assert_eq!(hit.full_text, "t59");
        // Hit đẩy k59 lên đầu LRU -> chèn thêm không đuổi k59.
        put_cached_result(cache_key("img60", 0), dummy_result("t60"));
        assert_eq!(lock_cache().len(), OCR_CACHE_CAP);
        assert!(cached_result(&cache_key("img59", 0)).is_some());
        // Xoá trùng khoá không phình cache.
        put_cached_result(cache_key("img59", 0), dummy_result("t59b"));
        assert_eq!(lock_cache().len(), OCR_CACHE_CAP);
        assert_eq!(
            cached_result(&cache_key("img59", 0)).map(|r| r.full_text),
            Some("t59b".to_string())
        );
        // Khác góc xoay = khác khoá.
        assert!(cached_result(&cache_key("img59", 90)).is_none());
        clear_cache();
        assert!(lock_cache().is_empty());
    }

    #[test]
    fn bgra_frame_to_rgba_swaps_red_and_blue_and_rejects_short_buffer() {
        // BGRA: pixel 1 = (B=10,G=20,R=30,A=40), pixel 2 = (B=200,G=100,R=50,A=0).
        let raw: &[u8] = &[10, 20, 30, 40, 200, 100, 50, 0];
        let img = bgra_frame_to_rgba(raw, 2, 1).expect("buffer đủ 2 pixel");
        assert_eq!(img.dimensions(), (2, 1));
        assert_eq!(img.get_pixel(0, 0).0, [30, 20, 10, 40]);
        // Alpha gốc 0 -> ép 255 để engine OCR không coi pixel là trống/đen.
        assert_eq!(img.get_pixel(1, 0).0, [50, 100, 200, 255]);
        // Buffer ngắn / kích thước 0 đều bị từ chối sạch.
        assert!(bgra_frame_to_rgba(&raw[..4], 2, 1).is_none());
        assert!(bgra_frame_to_rgba(&[], 0, 1).is_none());
        assert!(bgra_frame_to_rgba(raw, 2, 0).is_none());
    }
}
