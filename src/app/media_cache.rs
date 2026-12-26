//! Bộ nhớ đệm ảnh GPU bất đồng bộ (`Arc<gpui::RenderImage>`) thay thế hoàn toàn
//! cơ chế nạp ảnh tuần tự, cấp phát trực tiếp texture lên GPU cho GPUI.
//!
//! Thiết kế tách biệt 3 kho LRU độc lập để không bao giờ đuổi lẫn nhau:
//! - `AVATARS` (1024 mục): avatar hội thoại & thành viên
//! - `EMOJIS` (2400 mục): toàn bộ ô emoji Zalo + Google Noto bổ sung cắt từ sprite sheet
//! - `MEDIA` (512 mục): ảnh chat, thumbnail video, GIF, sticker tĩnh & động (multi-frame)
//!
//! Có khử trùng inflight (waiter fan-out) và backoff lỗi hợp lý, không chặn luồng UI GPUI.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use base64::Engine as _;
use gpui::RenderImage;
use image::{Delay, Frame, RgbaImage};
use smallvec::SmallVec;

use crate::api;

const MAX_AVATAR_ENTRIES: usize = 1024;
const MAX_AVATAR_BYTES: usize = 64 * 1024 * 1024; // 64 MB (~1024 avatar/thumb ≤160px nóng 0ms, tránh thrash/flicker khi mở nhiều nhóm lớn)
const MAX_MEDIA_ENTRIES: usize = 128;
const MAX_MEDIA_BYTES: usize = 48 * 1024 * 1024; // 48 MB (ảnh chat + lưới GIF thumb không tự đuổi)
const MAX_LIGHTBOX_ENTRIES: usize = 3;
const MAX_LIGHTBOX_BYTES: usize = 48 * 1024 * 1024; // 48 MB (đúng 3 ảnh: hiện tại ± 1)
const MAX_EMOJI_ENTRIES: usize = 2400;
const MAX_EMOJI_BYTES: usize = 24 * 1024 * 1024; // 24 MB (đủ trọn ~1.800 ô emoji Zalo + Noto 48px = ~16.5 MB, tránh LRU thrashing)
const MAX_CONCURRENT_EMOJI_DECODES: usize = 6;
const MAX_STICKER_ENTRIES: usize = 40;
const MAX_STICKER_BYTES: usize = 24 * 1024 * 1024; // 24 MB sticker động/tĩnh
const FAIL_BACKOFF_SECS: u64 = 10;

/// Dữ liệu khung hình giải mã sẵn cho sticker (tĩnh = 1 khung, động sprite/GIF = N khung)
/// để UI tự điều khiển phát mượt đúng 3 lượt khi rê chuột (không phụ thuộc vòng lặp vô hạn).
pub struct StickerFrames {
    pub frames: Vec<Arc<RenderImage>>,
    pub delay_ms: u32,
}

type ReadyCb = Box<dyn FnOnce(String) + Send + 'static>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pool {
    Avatar,
    Media,
    LightboxHd,
}

fn render_image_bytes(img: &RenderImage) -> usize {
    let mut total = 0usize;
    let mut i = 0usize;
    while let Some(b) = img.as_bytes(i) {
        total = total.saturating_add(b.len());
        i += 1;
    }
    total.max(4096)
}

fn sticker_frames_bytes(sf: &StickerFrames) -> usize {
    sf.frames.iter().map(|f| render_image_bytes(f)).sum::<usize>().max(4096)
}

struct LruPool {
    cap: usize,
    max_bytes: usize,
    cur_bytes: usize,
    entries: HashMap<String, (Arc<RenderImage>, usize, u64)>,
}

impl LruPool {
    fn new(cap: usize, max_bytes: usize) -> Self {
        Self {
            cap,
            max_bytes,
            cur_bytes: 0,
            entries: HashMap::new(),
        }
    }

    fn get(&mut self, key: &str, tick: u64) -> Option<Arc<RenderImage>> {
        if let Some((img, _, last)) = self.entries.get_mut(key) {
            *last = tick;
            return Some(img.clone());
        }
        None
    }

    fn insert(
        &mut self,
        key: String,
        img: Arc<RenderImage>,
        tick: u64,
        dropped: &mut Vec<Arc<RenderImage>>,
    ) {
        let bytes = render_image_bytes(&img);
        if let Some((old_img, old_b, _)) = self.entries.insert(key, (img, bytes, tick)) {
            self.cur_bytes = self.cur_bytes.saturating_sub(old_b);
            dropped.push(old_img);
        }
        self.cur_bytes = self.cur_bytes.saturating_add(bytes);
        self.evict_over_limit(self.cap, self.max_bytes, dropped);
    }

    fn evict_over_limit(
        &mut self,
        max_entries: usize,
        max_bytes: usize,
        dropped: &mut Vec<Arc<RenderImage>>,
    ) {
        if self.entries.len() <= max_entries && self.cur_bytes <= max_bytes {
            return;
        }
        let mut ages: Vec<(u64, String)> = self
            .entries
            .iter()
            .map(|(k, (_, _, t))| (*t, k.clone()))
            .collect();
        ages.sort_unstable_by_key(|(t, _)| *t);
        for (_, old_k) in ages {
            if (self.entries.len() <= max_entries && self.cur_bytes <= max_bytes)
                || self.entries.len() <= 1
            {
                break;
            }
            if let Some((old_img, old_b, _)) = self.entries.remove(&old_k) {
                self.cur_bytes = self.cur_bytes.saturating_sub(old_b);
                dropped.push(old_img);
            }
        }
    }

    fn clear(&mut self, dropped: &mut Vec<Arc<RenderImage>>) {
        for (_, (img, _, _)) in self.entries.drain() {
            dropped.push(img);
        }
        self.cur_bytes = 0;
    }
}

struct CacheInner {
    avatars: LruPool,
    media: LruPool,
    lightbox_hd: LruPool,
    emojis: LruPool,
    stickers: HashMap<String, (Arc<StickerFrames>, usize, u64)>,
    stickers_bytes: usize,
    /// Đúng 1 GIF động đang hover trong Picker (không bao giờ nạp 30 GIF động cùng lúc làm tràn Polychrome GPU atlas).
    hover_gif: Option<(String, Arc<StickerFrames>)>,
    inflight: HashMap<String, Vec<ReadyCb>>,
    failed: HashMap<String, (std::time::Instant, u8)>,
}

impl CacheInner {
    fn new() -> Self {
        Self {
            avatars: LruPool::new(MAX_AVATAR_ENTRIES, MAX_AVATAR_BYTES),
            media: LruPool::new(MAX_MEDIA_ENTRIES, MAX_MEDIA_BYTES),
            lightbox_hd: LruPool::new(MAX_LIGHTBOX_ENTRIES, MAX_LIGHTBOX_BYTES),
            emojis: LruPool::new(MAX_EMOJI_ENTRIES, MAX_EMOJI_BYTES),
            stickers: HashMap::new(),
            stickers_bytes: 0,
            hover_gif: None,
            inflight: HashMap::new(),
            failed: HashMap::new(),
        }
    }

    fn insert_sticker(
        &mut self,
        key: String,
        val: Arc<StickerFrames>,
        tick: u64,
        dropped: &mut Vec<Arc<RenderImage>>,
    ) {
        let bytes = sticker_frames_bytes(&val);
        if let Some((old_sf, old_b, _)) = self.stickers.insert(key, (val, bytes, tick)) {
            self.stickers_bytes = self.stickers_bytes.saturating_sub(old_b);
            dropped.extend(old_sf.frames.iter().cloned());
        }
        self.stickers_bytes = self.stickers_bytes.saturating_add(bytes);
        self.evict_stickers(MAX_STICKER_ENTRIES, MAX_STICKER_BYTES, dropped);
    }

    fn evict_stickers(
        &mut self,
        max_entries: usize,
        max_bytes: usize,
        dropped: &mut Vec<Arc<RenderImage>>,
    ) {
        if self.stickers.len() <= max_entries && self.stickers_bytes <= max_bytes {
            return;
        }
        let mut ages: Vec<(u64, String)> = self
            .stickers
            .iter()
            .map(|(k, (_, _, t))| (*t, k.clone()))
            .collect();
        ages.sort_unstable_by_key(|(t, _)| *t);
        for (_, old_k) in ages {
            if self.stickers.len() <= max_entries && self.stickers_bytes <= max_bytes {
                break;
            }
            if let Some((old_sf, old_b, _)) = self.stickers.remove(&old_k) {
                self.stickers_bytes = self.stickers_bytes.saturating_sub(old_b);
                dropped.extend(old_sf.frames.iter().cloned());
            }
        }
    }

    fn pool_mut(&mut self, pool: Pool) -> &mut LruPool {
        match pool {
            Pool::Avatar => &mut self.avatars,
            Pool::Media => &mut self.media,
            Pool::LightboxHd => &mut self.lightbox_hd,
        }
    }
}

static CACHE: OnceLock<Mutex<CacheInner>> = OnceLock::new();
static PENDING_DROPS: OnceLock<Mutex<Vec<Arc<RenderImage>>>> = OnceLock::new();
static LOGO_IMG: OnceLock<Option<Arc<RenderImage>>> = OnceLock::new();
static TICK: AtomicU64 = AtomicU64::new(1);
static LIGHTBOX_GEN: AtomicU64 = AtomicU64::new(1);
static DROPPED_BYTES_SINCE_PURGE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static BG_PURGE_INFLIGHT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Giới hạn tổng dung lượng BGRA cho 1 ảnh GIF động (tránh 1 GIF 36 frame phình 60–100 MB VRAM/RAM).
const MAX_ANIM_GIF_BYTES: usize = 16 * 1024 * 1024;

#[inline]
fn next_tick() -> u64 {
    TICK.fetch_add(1, Ordering::Relaxed)
}

fn cache() -> &'static Mutex<CacheInner> {
    CACHE.get_or_init(|| Mutex::new(CacheInner::new()))
}

fn enqueue_drops(imgs: Vec<Arc<RenderImage>>) {
    if imgs.is_empty() {
        return;
    }
    let q = PENDING_DROPS.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(mut g) = q.lock() {
        g.extend(imgs);
    }
}

/// Đưa một `RenderImage` ngoài cache (ví dụ khung hình video cũ) vào hàng đợi giải phóng GPU Texture Atlas.
pub fn queue_drop_image(img: Arc<RenderImage>) {
    let q = PENDING_DROPS.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(mut g) = q.lock() {
        g.push(img);
    }
}

#[cfg(test)]
pub(crate) fn pending_drop_count() -> usize {
    PENDING_DROPS
        .get()
        .and_then(|q| q.lock().ok().map(|g| g.len()))
        .unwrap_or(0)
}

fn flush_dropped_images_inner(window: Option<&mut gpui::Window>, cx: &mut gpui::App) -> usize {
    let Some(q) = PENDING_DROPS.get() else {
        return 0;
    };
    let batch: Vec<Arc<RenderImage>> = match q.lock() {
        Ok(mut g) if !g.is_empty() => std::mem::take(&mut *g),
        _ => return 0,
    };
    let n = batch.len();
    let mut dropped_bytes = 0usize;
    let mut win_opt = window;
    for img in batch {
        dropped_bytes = dropped_bytes.saturating_add(render_image_bytes(&img));
        if let Some(w) = win_opt.as_deref_mut() {
            cx.drop_image(img, Some(w));
        } else {
            cx.drop_image(img, None);
        }
    }
    let total_dropped = DROPPED_BYTES_SINCE_PURGE
        .fetch_add(dropped_bytes, Ordering::Relaxed)
        .saturating_add(dropped_bytes);
    if n >= 4 || total_dropped >= 32 * 1024 * 1024 {
        static LAST_PURGE: OnceLock<Mutex<std::time::Instant>> = OnceLock::new();
        let lp = LAST_PURGE.get_or_init(|| {
            Mutex::new(
                std::time::Instant::now()
                    .checked_sub(std::time::Duration::from_secs(30))
                    .unwrap_or_else(std::time::Instant::now),
            )
        });
        if let Ok(mut g) = lp.lock() {
            if g.elapsed().as_secs() >= 15 {
                *g = std::time::Instant::now();
                DROPPED_BYTES_SINCE_PURGE.store(0, Ordering::Relaxed);
                drop(g);
                // Thu gom nhanh heap của luồng UI (không force chặn khung hình 30/120Hz)
                // và đẩy việc trả trang RAM sâu (`mi_collect(true)` + `malloc_trim`) sang nền.
                collect_ui_thread_soft();
                schedule_background_purge();
            }
        }
    }
    n
}

/// Giải phóng toàn bộ GPU Texture Atlas (`cx.drop_image`) cho các ảnh/khung hình đã bị đuổi khỏi LRU,
/// thay frame video hoặc đóng Lightbox.
pub fn flush_dropped_images(cx: &mut gpui::App) -> usize {
    flush_dropped_images_inner(None, cx)
}

/// Biến thể gọi ngay trong `Render::render` để giải phóng tức thì trên cửa sổ đang vẽ.
pub fn flush_dropped_images_in_window(window: &mut gpui::Window, cx: &mut gpui::App) -> usize {
    flush_dropped_images_inner(Some(window), cx)
}

fn collect_ui_thread_soft() {
    unsafe {
        extern "C" {
            fn mi_collect(force: bool);
        }
        mi_collect(false);
    }
}

fn schedule_background_purge() {
    if BG_PURGE_INFLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    super::spawn_bg(async move {
        let _ = tokio::task::spawn_blocking(purge_allocator_memory).await;
        BG_PURGE_INFLIGHT.store(false, Ordering::Release);
    });
}

/// Yêu cầu bộ cấp phát `mimalloc` (Rust) & `glibc` (SQLite/Mesa) trả ngay các trang RAM rảnh về OS.
pub fn purge_allocator_memory() {
    unsafe {
        extern "C" {
            fn mi_collect(force: bool);
        }
        mi_collect(true);
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        let _ = malloc_trim(0);
    }
}

/// Xả ngay toàn bộ ảnh HD Lightbox khỏi RAM, vô hiệu hóa các tác vụ tải HD đang chạy nền
/// (`LIGHTBOX_GEN`) & xếp hàng giải phóng GPU Texture Atlas khi đóng Lightbox.
pub fn clear_lightbox_hd() {
    LIGHTBOX_GEN.fetch_add(1, Ordering::SeqCst);
    let mut dropped = Vec::new();
    if let Ok(mut g) = cache().lock() {
        g.lightbox_hd.clear(&mut dropped);
    }
    enqueue_drops(dropped);
}

/// Xả sạch ảnh HD Lightbox và hạ mềm phần cache media/filmstrip tích tụ sau khi đóng Lightbox:
/// - Vô hiệu hoá mọi tác vụ tải HD in-flight (`LIGHTBOX_GEN`) để không chèn ngược 12–48 MB sau khi đã đóng.
/// - Giữ lại ~24 MB ảnh chat nóng + ~28 MB avatar/thumb gần nhất để quay về cửa sổ chat 0ms không chớp.
pub fn release_after_lightbox() {
    LIGHTBOX_GEN.fetch_add(1, Ordering::SeqCst);
    let mut dropped = Vec::new();
    if let Ok(mut g) = cache().lock() {
        g.lightbox_hd.clear(&mut dropped);
        g.media.evict_over_limit(48, 24 * 1024 * 1024, &mut dropped);
        g.avatars.evict_over_limit(480, 28 * 1024 * 1024, &mut dropped);
    }
    enqueue_drops(dropped);
}

/// Thu gọn RAM có chọn lọc khi app ẩn xuống khay hệ thống lâu (> 45s):
/// - Xả sạch ảnh HD Lightbox, cắt gọn sticker xuống 6 MB và ảnh chat xuống 12 MB
/// - GIỮ NGUYÊN avatar (10 MB) + emoji + ~8–12 ảnh đang xem gần nhất để mở lại từ tray 0ms không chớp!
pub fn trim_for_tray() {
    LIGHTBOX_GEN.fetch_add(1, Ordering::SeqCst);
    let mut dropped = Vec::new();
    if let Ok(mut g) = cache().lock() {
        g.lightbox_hd.clear(&mut dropped);
        g.media.evict_over_limit(18, 12 * 1024 * 1024, &mut dropped);
        g.evict_stickers(12, 6 * 1024 * 1024, &mut dropped);
        g.avatars.evict_over_limit(180, 10 * 1024 * 1024, &mut dropped);
        g.emojis.evict_over_limit(320, 4 * 1024 * 1024, &mut dropped);
        if let Some((_, sf)) = g.hover_gif.take() {
            dropped.extend(sf.frames.iter().cloned());
        }
    }
    enqueue_drops(dropped);
}

pub fn clear_cache() {
    LIGHTBOX_GEN.fetch_add(1, Ordering::SeqCst);
    let mut dropped = Vec::new();
    if let Ok(mut g) = cache().lock() {
        g.avatars.clear(&mut dropped);
        g.media.clear(&mut dropped);
        g.lightbox_hd.clear(&mut dropped);
        for (_, (sf, _, _)) in g.stickers.drain() {
            dropped.extend(sf.frames.iter().cloned());
        }
        g.stickers_bytes = 0;
        if let Some((_, sf)) = g.hover_gif.take() {
            dropped.extend(sf.frames.iter().cloned());
        }
        // Giữ lại `g.emojis` vì bộ emoji Zalo dùng chung mọi tài khoản.
        g.inflight.clear();
        g.failed.clear();
    }
    enqueue_drops(dropped);
}

/// Chuyển RGBA8 thành BGRA8 (định dạng nội bộ của `gpui::RenderImage`).
#[inline]
pub fn rgba_to_bgra_in_place(buf: &mut [u8]) {
    for px in buf.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
}

/// Tạo `Arc<RenderImage>` từ buffer RGBA8 (tự đảo sang BGRA).
pub fn render_image_from_rgba(
    width: u32,
    height: u32,
    mut rgba: Vec<u8>,
) -> Option<Arc<RenderImage>> {
    if width == 0 || height == 0 || rgba.len() < (width as usize * height as usize * 4) {
        return None;
    }
    rgba_to_bgra_in_place(&mut rgba);
    let img = RgbaImage::from_raw(width, height, rgba)?;
    let mut frames = SmallVec::<[Frame; 1]>::new();
    frames.push(Frame::new(img));
    Some(Arc::new(RenderImage::new(frames)))
}

/// Tạo `Arc<RenderImage>` từ khung RGB24 (từ `LiveVideoDecoder` của cuộc gọi 1-1 / nhóm).
pub fn render_image_from_rgb24(width: u32, height: u32, rgb: &[u8]) -> Option<Arc<RenderImage>> {
    let pixels = width as usize * height as usize;
    if pixels == 0 || rgb.len() < pixels * 3 {
        return None;
    }
    let mut bgra = Vec::with_capacity(pixels * 4);
    for px in rgb[..pixels * 3].as_chunks::<3>().0 {
        bgra.push(px[2]);
        bgra.push(px[1]);
        bgra.push(px[0]);
        bgra.push(255);
    }
    let img = RgbaImage::from_raw(width, height, bgra)?;
    let mut frames = SmallVec::<[Frame; 1]>::new();
    frames.push(Frame::new(img));
    Some(Arc::new(RenderImage::new(frames)))
}

/// Ngưỡng an toàn kết cấu GPU (Vulkan maxImageDimension2D tối thiểu 4096) và trần tổng số pixel
/// (~12 triệu pixel ≈ tối đa 48 MB BGRA, giữ 100% nguyên nét cho ảnh chụp màn hình/tài liệu dài
/// và ảnh 2K/4K, chỉ scale nhẹ ảnh camera siêu nặng 16–48MP).
const MAX_ORIG_GPU_DIM: u32 = 4096;
const MAX_ORIG_PIXELS: u64 = 12_000_000;

/// Giải mã PNG/JPEG/WebP/GIF bytes thành `Arc<RenderImage>` (không downscale, giữ nguyên pixel).
pub fn decode_bytes_to_render_image(bytes: &[u8], rotate_deg: u32) -> Option<Arc<RenderImage>> {
    decode_bytes_to_render_image_sized(bytes, 0, rotate_deg)
}

/// Giải mã PNG/JPEG/WebP/GIF bytes thành `Arc<RenderImage>` trong 1 lượt duy nhất (single-pass):
/// - `target_w == 0` (Lightbox): giữ NGUYÊN 100% độ phân giải gốc (chỉ giới hạn `MAX_ORIG_GPU_DIM`
///   4096px để tránh lỗi upload texture GPU).
/// - `target_w > 0`: downscale ngay trong RAM khi ảnh gốc rộng hơn `target_w` (không bao giờ upscale),
///   dùng `Triangle` cho avatar/thumb nhỏ (`≤ 256px`, nhanh gấp ~8× Lanczos3) và `CatmullRom` cho
///   preview chat (`> 256px`, chữ sắc nét và nhanh gấp ~4× Lanczos3).
pub fn decode_bytes_to_render_image_sized(
    bytes: &[u8],
    target_w: u32,
    rotate_deg: u32,
) -> Option<Arc<RenderImage>> {
    decode_bytes_to_render_image_sized_inner(bytes, target_w, rotate_deg, false)
}

/// Giải mã ảnh đại diện thành hình vuông 1:1 (cắt giữa nếu ảnh gốc không vuông) trước khi thu nhỏ
/// về `target_w × target_w`. Trong GPUI, `overflow_hidden` chỉ cắt hình chữ nhật còn `ObjectFit::Cover`
/// căn góc trên-trái nên ảnh không vuông với `rounded_full()` sẽ bị mất bo góc dưới/phải và lệch khung.
pub fn decode_avatar_bytes_to_render_image_sized(
    bytes: &[u8],
    target_w: u32,
) -> Option<Arc<RenderImage>> {
    decode_bytes_to_render_image_sized_inner(bytes, target_w, 0, true)
}

fn center_crop_rgba_to_square(rgba: RgbaImage) -> RgbaImage {
    let (w, h) = rgba.dimensions();
    if w == h || w == 0 || h == 0 {
        return rgba;
    }
    let side = w.min(h);
    let x = (w - side) / 2;
    let y = (h - side) / 2;
    image::imageops::crop_imm(&rgba, x, y, side, side).to_image()
}

fn decode_bytes_to_render_image_sized_inner(
    bytes: &[u8],
    target_w: u32,
    rotate_deg: u32,
    square_crop: bool,
) -> Option<Arc<RenderImage>> {
    if rotate_deg % 360 == 0 && bytes.len() >= 6 && (&bytes[..6] == b"GIF89a" || &bytes[..6] == b"GIF87a") {
        use image::AnimationDecoder as _;
        if let Ok(dec) = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(bytes)) {
            let is_thumb = target_w > 0 && target_w <= 256;
            if is_thumb {
                // Ảnh thu nhỏ GIF trong lưới chọn (Picker): chỉ giải mã ĐÚNG 1 khung tĩnh (frame 0)
                // để tránh nạp ~480 texture cùng lúc làm tràn GPU Polychrome atlas gây giật toàn giao diện!
                // Animation động chỉ chạy riêng cho ĐÚNG 1 ô đang rê chuột qua `request_gif_hover_frames`.
                if let Some(first) = dec.into_frames().flatten().next() {
                    let mut rgba = first.into_buffer();
                    if square_crop {
                        rgba = center_crop_rgba_to_square(rgba);
                    }
                    if rgba.width() > target_w {
                        let nw = target_w;
                        let nh = ((rgba.height() as u64 * nw as u64) / (rgba.width().max(1) as u64))
                            .max(1) as u32;
                        rgba = image::imageops::resize(
                            &rgba,
                            nw,
                            nh,
                            image::imageops::FilterType::Triangle,
                        );
                    }
                    rgba_to_bgra_in_place(rgba.as_mut());
                    let mut frames = SmallVec::<[Frame; 1]>::new();
                    frames.push(Frame::new(rgba));
                    return Some(Arc::new(RenderImage::new(frames)));
                }
            } else {
                // Giới hạn cả cạnh tối đa lẫn tổng dung lượng toàn bộ khung GIF động (≤ 16 MB BGRA)
                // để 1 ảnh GIF 36 frame không bao giờ phình 50–100 MB VRAM/RAM hay đuổi sạch Pool::Media.
                let gif_max_dim = if target_w > 0 { target_w.min(480) } else { 540 };
                let raw_frames: Vec<Frame> = dec.into_frames().flatten().take(36).collect();
                let frame_count = raw_frames.len().max(1);
                let max_bytes_per_frame = (MAX_ANIM_GIF_BYTES / frame_count).max(64 * 1024);
                let max_pixels_per_frame = (max_bytes_per_frame / 4) as f64;
                let mut frames = SmallVec::<[Frame; 1]>::new();
                for f in raw_frames {
                    let delay = f.delay();
                    let mut rgba = f.into_buffer();
                    let (rw, rh) = (rgba.width().max(1), rgba.height().max(1));
                    let max_side = rw.max(rh);
                    let mut scale = if max_side > gif_max_dim {
                        gif_max_dim as f64 / max_side as f64
                    } else {
                        1.0
                    };
                    let pixels = (rw as f64) * (rh as f64);
                    if pixels * scale * scale > max_pixels_per_frame {
                        scale = scale.min((max_pixels_per_frame / pixels).sqrt());
                    }
                    if scale < 0.999 {
                        let nw = ((rw as f64) * scale).round().max(1.0) as u32;
                        let nh = ((rh as f64) * scale).round().max(1.0) as u32;
                        rgba = image::imageops::resize(
                            &rgba,
                            nw,
                            nh,
                            image::imageops::FilterType::Triangle,
                        );
                    }
                    rgba_to_bgra_in_place(rgba.as_mut());
                    frames.push(Frame::from_parts(rgba, 0, 0, delay));
                }
                if !frames.is_empty() {
                    return Some(Arc::new(RenderImage::new(frames)));
                }
            }
        }
    }
    let dyn_img = image::load_from_memory(bytes).ok()?;
    let dyn_img = match rotate_deg % 360 {
        90 => dyn_img.rotate90(),
        180 => dyn_img.rotate180(),
        270 => dyn_img.rotate270(),
        _ => dyn_img,
    };
    let dyn_img = if square_crop {
        let (iw, ih) = (dyn_img.width(), dyn_img.height());
        if iw != ih && iw > 0 && ih > 0 {
            let side = iw.min(ih);
            let x = (iw - side) / 2;
            let y = (ih - side) / 2;
            dyn_img.crop_imm(x, y, side, side)
        } else {
            dyn_img
        }
    } else {
        dyn_img
    };
    let (iw, ih) = (dyn_img.width(), dyn_img.height());
    let dyn_img = if target_w == 0 {
        let pixels = (iw as u64).saturating_mul(ih as u64);
        if pixels > MAX_ORIG_PIXELS || iw > MAX_ORIG_GPU_DIM || ih > MAX_ORIG_GPU_DIM {
            let scale_px = if pixels > MAX_ORIG_PIXELS {
                (MAX_ORIG_PIXELS as f64 / pixels as f64).sqrt()
            } else {
                1.0
            };
            let scale_dim = (MAX_ORIG_GPU_DIM as f64 / (iw.max(ih).max(1) as f64)).min(1.0);
            let scale = scale_px.min(scale_dim);
            let nw = ((iw as f64) * scale).round().max(1.0) as u32;
            let nh = ((ih as f64) * scale).round().max(1.0) as u32;
            dyn_img.resize(nw, nh, image::imageops::FilterType::CatmullRom)
        } else {
            dyn_img
        }
    } else {
        // Preview chat / thumbnail: giới hạn cả chiều ngang lẫn chiều cao (tránh ảnh chụp màn hình
        // siêu dài vd 800x12000 vượt giới hạn texture GPU 4096px hoặc chiếm 30+ MB RAM cho 1 preview).
        let max_h = (target_w.saturating_mul(3)).clamp(target_w, MAX_ORIG_GPU_DIM);
        if iw > target_w || ih > max_h {
            let filter = if target_w <= 256 {
                image::imageops::FilterType::Triangle
            } else {
                image::imageops::FilterType::CatmullRom
            };
            dyn_img.resize(target_w, max_h, filter)
        } else {
            dyn_img
        }
    };
    let rgba = dyn_img.to_rgba8();
    let (w, h) = rgba.dimensions();
    render_image_from_rgba(w, h, rgba.into_raw())
}

/// Viền đệm trong suốt (px) bọc quanh mỗi khung hình sticker để triệt tiêu lỗi tràn
/// texture atlas (bilinear bleed tạo vạch dọc/ngang 1px) trên shader `gpui-pre-wgpu`.
const STICKER_ATLAS_PAD: u32 = 2;

fn pad_bgra_transparent(src: &RgbaImage, pad: u32) -> RgbaImage {
    if pad == 0 {
        return src.clone();
    }
    let (w, h) = src.dimensions();
    let nw = w + pad * 2;
    let nh = h + pad * 2;
    let mut out = vec![0u8; (nw as usize) * (nh as usize) * 4];
    let src_raw = src.as_raw();
    let row_bytes = (w as usize) * 4;
    let dst_stride = (nw as usize) * 4;
    let x_off = (pad as usize) * 4;
    for y in 0..(h as usize) {
        let s0 = y * row_bytes;
        let d0 = (y + pad as usize) * dst_stride + x_off;
        out[d0..d0 + row_bytes].copy_from_slice(&src_raw[s0..s0 + row_bytes]);
    }
    RgbaImage::from_raw(nw, nh, out).unwrap_or_else(|| src.clone())
}

/// Cắt sprite sheet sticker ngang thành nhiều `Frame` để GPUI tự chạy animation.
pub fn decode_sprite_sticker(
    bytes: &[u8],
    total_frames: usize,
    duration_ms: u32,
) -> Option<Arc<RenderImage>> {
    if total_frames <= 1 {
        return decode_bytes_to_render_image(bytes, 0);
    }
    let dyn_img = image::load_from_memory(bytes).ok()?;
    let rgba = dyn_img.to_rgba8();
    let (full_w, full_h) = rgba.dimensions();
    let frame_w = full_w / (total_frames as u32).max(1);
    if frame_w == 0 || full_h == 0 {
        return decode_bytes_to_render_image(bytes, 0);
    }
    let per_frame_ms = (duration_ms / total_frames as u32).clamp(40, 250);
    let delay = Delay::from_numer_denom_ms(per_frame_ms, 1);
    let mut frames = SmallVec::<[Frame; 1]>::with_capacity(total_frames);
    for idx in 0..total_frames {
        let x0 = idx as u32 * frame_w;
        let sub = image::imageops::crop_imm(&rgba, x0, 0, frame_w, full_h).to_image();
        let mut raw = sub.into_raw();
        rgba_to_bgra_in_place(&mut raw);
        if let Some(bgra_img) = RgbaImage::from_raw(frame_w, full_h, raw) {
            let padded = pad_bgra_transparent(&bgra_img, STICKER_ATLAS_PAD);
            frames.push(Frame::from_parts(padded, 0, 0, delay));
        }
    }
    if frames.is_empty() {
        None
    } else {
        Some(Arc::new(RenderImage::new(frames)))
    }
}

/// Logo Zalux nhúng sẵn dạng `Arc<RenderImage>`.
pub fn zalux_logo() -> Option<Arc<RenderImage>> {
    LOGO_IMG
        .get_or_init(|| decode_bytes_to_render_image(include_bytes!("../../assets/zalux.png"), 0))
        .clone()
}

const MAX_FAILED_ENTRIES: usize = 512;

fn record_failed(failed: &mut HashMap<String, (std::time::Instant, u8)>, key: String) {
    if failed.len() >= MAX_FAILED_ENTRIES && !failed.contains_key(&key) {
        failed.retain(|_, (ts, _)| ts.elapsed().as_secs() < FAIL_BACKOFF_SECS);
        if failed.len() >= MAX_FAILED_ENTRIES {
            let mut entries: Vec<(String, std::time::Instant)> =
                failed.iter().map(|(k, (ts, _))| (k.clone(), *ts)).collect();
            entries.sort_by_key(|(_, ts)| *ts);
            let drop_n = entries.len() / 2;
            for (k, _) in entries.into_iter().take(drop_n) {
                failed.remove(&k);
            }
        }
    }
    let retries = failed.get(&key).map(|(_, n)| *n).unwrap_or(0);
    failed.insert(key, (std::time::Instant::now(), retries.saturating_add(1)));
}

fn pool_for(width: u32, square_crop: bool) -> Pool {
    if width == 0 {
        Pool::LightboxHd
    } else if square_crop || width <= 160 {
        Pool::Avatar
    } else {
        Pool::Media
    }
}

/// Tra nhanh ảnh đã có sẵn trong RAM cache theo key `(src, width, rotate_deg)`.
pub fn get_cached(src: &str, width: u32, rotate_deg: u32) -> Option<Arc<RenderImage>> {
    get_cached_inner(src, width, rotate_deg, false)
}

/// Tra nhanh ảnh đại diện (đã cắt vuông 1:1) trong RAM cache.
pub fn get_cached_avatar(src: &str, width: u32) -> Option<Arc<RenderImage>> {
    get_cached_inner(src, width, 0, true)
}

fn decode_base64_lenient(raw: &str) -> Option<Vec<u8>> {
    let trimmed = raw.trim();
    if let Ok(b) = base64::engine::general_purpose::STANDARD.decode(trimmed) {
        return Some(b);
    }
    let clean: String = trimmed.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(&clean)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(&clean))
        .ok()
}

fn get_cached_inner(
    src: &str,
    width: u32,
    rotate_deg: u32,
    square_crop: bool,
) -> Option<Arc<RenderImage>> {
    if src.is_empty() {
        return None;
    }
    let key = make_key(src, width, rotate_deg, square_crop);
    let pool = pool_for(width, square_crop);
    let t = next_tick();
    let mut in_backoff = false;
    if let Ok(mut g) = cache().lock() {
        if let Some(img) = g.pool_mut(pool).get(&key, t) {
            return Some(img);
        }
        if let Some((ts, _)) = g.failed.get(&key) {
            if ts.elapsed().as_secs() < FAIL_BACKOFF_SECS {
                in_backoff = true;
            }
        }
    }
    // Với `data:image/...` (như QR login) giải mã đồng bộ 1 lần rồi cache ngay;
    // nếu dữ liệu hỏng thì ghi negative-cache để không lặp lại decode trên UI mỗi frame.
    if let Some(rest) = src.strip_prefix("data:image/") {
        if in_backoff {
            return None;
        }
        if let Some((_, b64)) = rest.split_once(";base64,") {
            if let Some(bytes) = decode_base64_lenient(b64) {
                let decoded = if square_crop {
                    decode_avatar_bytes_to_render_image_sized(&bytes, width)
                } else {
                    decode_bytes_to_render_image(&bytes, rotate_deg)
                };
                if let Some(img) = decoded {
                    let mut dropped = Vec::new();
                    if let Ok(mut g) = cache().lock() {
                        g.failed.remove(&key);
                        g.pool_mut(pool).insert(key, img.clone(), t, &mut dropped);
                    }
                    enqueue_drops(dropped);
                    return Some(img);
                }
            }
        }
        if let Ok(mut g) = cache().lock() {
            record_failed(&mut g.failed, key);
        }
    }
    None
}

/// Kiểm tra nhanh xem khoá ảnh đang nằm trong khoảng thời gian backoff lỗi hay không
/// (tránh tạo `oneshot` + `cx.spawn` vô ích trên luồng UI khi URL vừa lỗi).
pub fn is_in_fail_backoff(src: &str, width: u32, rotate_deg: u32, square_crop: bool) -> bool {
    if src.is_empty() {
        return true;
    }
    let key = make_key(src, width, rotate_deg, square_crop);
    cache()
        .lock()
        .ok()
        .and_then(|g| g.failed.get(&key).map(|(ts, _)| ts.elapsed().as_secs() < FAIL_BACKOFF_SECS))
        .unwrap_or(false)
}

/// Kiểm tra nhanh xem khoá ô emoji đang nằm trong khoảng thời gian backoff lỗi hay không.
pub fn is_emoji_in_fail_backoff(pos: &str) -> bool {
    if pos.trim().is_empty() {
        return true;
    }
    let key = format!("emoji:{pos}");
    cache()
        .lock()
        .ok()
        .and_then(|g| g.failed.get(&key).map(|(ts, _)| ts.elapsed().as_secs() < FAIL_BACKOFF_SECS))
        .unwrap_or(false)
}

/// Đảm bảo ảnh được tải bất đồng bộ trên Tokio pool; trả `Some` nếu đã nằm trong RAM,
/// hoặc đăng ký `on_ready` (gọi khi xong; nếu key đang inflight vẫn không tải trùng).
pub fn request_image(
    src: String,
    width: u32,
    rotate_deg: u32,
    on_ready: impl FnOnce(String) + Send + 'static,
) -> Option<Arc<RenderImage>> {
    request_image_inner(src, width, rotate_deg, false, on_ready)
}

/// Đảm bảo ảnh đại diện được tải & cắt vuông 1:1 bất đồng bộ trên Tokio pool.
pub fn request_avatar_image(
    src: String,
    width: u32,
    on_ready: impl FnOnce(String) + Send + 'static,
) -> Option<Arc<RenderImage>> {
    request_image_inner(src, width, 0, true, on_ready)
}

fn request_image_inner(
    src: String,
    width: u32,
    rotate_deg: u32,
    square_crop: bool,
    on_ready: impl FnOnce(String) + Send + 'static,
) -> Option<Arc<RenderImage>> {
    if src.is_empty() {
        return None;
    }
    if let Some(hit) = get_cached_inner(&src, width, rotate_deg, square_crop) {
        return Some(hit);
    }
    let key = make_key(&src, width, rotate_deg, square_crop);
    let pool = pool_for(width, square_crop);
    let t = next_tick();
    {
        let mut g = cache().lock().ok()?;
        if let Some(hit) = g.pool_mut(pool).get(&key, t) {
            return Some(hit);
        }
        if let Some((ts, _)) = g.failed.get(&key) {
            if ts.elapsed().as_secs() < FAIL_BACKOFF_SECS {
                return None;
            }
        }
        if let Some(waiters) = g.inflight.get_mut(&key) {
            // Đang tải sẵn: chỉ giữ tối đa 2 waiter tránh tích tụ theo frame.
            if waiters.len() < 2 {
                waiters.push(Box::new(on_ready));
            }
            return None;
        }
        g.inflight.insert(key.clone(), vec![Box::new(on_ready)]);
    }

    let src_bg = src.clone();
    let key_bg = key.clone();
    let lb_gen = LIGHTBOX_GEN.load(Ordering::SeqCst);
    super::spawn_bg(async move {
        let bytes = fetch_raw_bytes(&src_bg, width).await;
        // Nếu Lightbox đã đóng trong lúc tải mạng: bỏ qua giải mã HD để không tốn CPU/RAM vô ích.
        if pool == Pool::LightboxHd && LIGHTBOX_GEN.load(Ordering::SeqCst) != lb_gen {
            if let Ok(mut g) = cache().lock() {
                let _ = g.inflight.remove(&key_bg);
            }
            return;
        }
        let decoded = match bytes {
            Some(b) => tokio::task::spawn_blocking(move || {
                decode_bytes_to_render_image_sized_inner(&b, width, rotate_deg, square_crop)
            })
            .await
            .ok()
            .flatten(),
            None => None,
        };
        let mut dropped = Vec::new();
        let waiters = if let Ok(mut g) = cache().lock() {
            let ws = g.inflight.remove(&key_bg).unwrap_or_default();
            if pool == Pool::LightboxHd && LIGHTBOX_GEN.load(Ordering::SeqCst) != lb_gen {
                // Lightbox đã đóng trong khi đang giải mã: thả ngay `decoded` thay vì chèn ngược 12–48 MB vào cache.
                Vec::new()
            } else if let Some(img) = decoded {
                g.failed.remove(&key_bg);
                g.pool_mut(pool)
                    .insert(key_bg.clone(), img, next_tick(), &mut dropped);
                ws
            } else {
                record_failed(&mut g.failed, key_bg.clone());
                // Không gọi waiter khi tải/giải mã thất bại — tránh bão `AppStore::notify()` mỗi 24ms.
                Vec::new()
            }
        } else {
            Vec::new()
        };
        enqueue_drops(dropped);
        for cb in waiters {
            cb(key_bg.clone());
        }
    });
    None
}

/// Tra nhanh ô emoji đã có trong RAM cache (không chạm đĩa / không giải mã trên luồng UI).
pub fn get_cached_emoji_cell(pos: &str) -> Option<Arc<RenderImage>> {
    if pos.trim().is_empty() {
        return None;
    }
    let key = format!("emoji:{pos}");
    let t = next_tick();
    cache().lock().ok()?.emojis.get(&key, t)
}

/// Yêu cầu giải mã ô emoji Zalo bất đồng bộ (không chặn luồng UI GPUI khi mở picker 1000+ emoji).
pub fn request_emoji_cell(
    pos: String,
    on_ready: impl FnOnce(String) + Send + 'static,
) -> Option<Arc<RenderImage>> {
    if pos.trim().is_empty() {
        return None;
    }
    if let Some(hit) = get_cached_emoji_cell(&pos) {
        return Some(hit);
    }
    let key = format!("emoji:{pos}");
    {
        let mut g = cache().lock().ok()?;
        if let Some(hit) = g.emojis.get(&key, next_tick()) {
            return Some(hit);
        }
        if let Some((ts, _)) = g.failed.get(&key) {
            if ts.elapsed().as_secs() < FAIL_BACKOFF_SECS {
                return None;
            }
        }
        if let Some(waiters) = g.inflight.get_mut(&key) {
            if waiters.len() < 2 {
                waiters.push(Box::new(on_ready));
            }
            return None;
        }
        g.inflight.insert(key.clone(), vec![Box::new(on_ready)]);
    }
    let key_bg = key.clone();
    super::spawn_bg(async move {
        static EMOJI_SEM: OnceLock<tokio::sync::Semaphore> = OnceLock::new();
        let sem = EMOJI_SEM.get_or_init(|| tokio::sync::Semaphore::new(MAX_CONCURRENT_EMOJI_DECODES));
        let _permit = sem.acquire().await.ok();
        let decoded = tokio::task::spawn_blocking(move || {
            let png = api::emoji_cell_png_for_pos(&pos)?;
            decode_bytes_to_render_image_sized(&png, 64, 0)
        })
        .await
        .ok()
        .flatten();
        drop(_permit);
        let mut dropped = Vec::new();
        let waiters = if let Ok(mut g) = cache().lock() {
            let ws = g.inflight.remove(&key_bg).unwrap_or_default();
            if let Some(img) = decoded {
                g.failed.remove(&key_bg);
                g.emojis
                    .insert(key_bg.clone(), img, next_tick(), &mut dropped);
                ws
            } else {
                record_failed(&mut g.failed, key_bg.clone());
                Vec::new()
            }
        } else {
            Vec::new()
        };
        enqueue_drops(dropped);
        for cb in waiters {
            cb(key_bg.clone());
        }
    });
    None
}

/// Giảm bão hoà màu (~86%) nhưng giữ nguyên 100% chi tiết, khối 3D, nét mắt/miệng và độ mượt
/// gốc của emoji Zalo cho nút thả cảm xúc nhanh:
/// - Giữ lại 14% sắc màu gốc để icon tự nhiên, không bị xám chết hay méo nét.
/// - Chế độ Tối: nâng nhẹ gamma (`0.84`) giúp các emoji tông đậm (tim đỏ, like xanh) vẫn rõ nét
///   trên nút tròn tối mà không làm mờ chi tiết mắt/miệng.
/// - Chế độ Sáng: giữ nguyên dải sáng gốc (`gamma = 1.0`), chỉ giảm bão hoà để phân biệt tức thì
///   với cảm xúc đã thả có màu rực rỡ.
pub(crate) fn desaturate_emoji_rgba_in_place(rgba: &mut [u8], is_dark: bool) {
    const KEEP_SAT: f32 = 0.14;
    for px in rgba.chunks_exact_mut(4) {
        let a = px[3];
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
            continue;
        }
        let r = px[0] as f32 / 255.0;
        let g = px[1] as f32 / 255.0;
        let b = px[2] as f32 / 255.0;
        let gray = 0.299 * r + 0.587 * g + 0.114 * b;
        let mut nr = gray + (r - gray) * KEEP_SAT;
        let mut ng = gray + (g - gray) * KEEP_SAT;
        let mut nb = gray + (b - gray) * KEEP_SAT;
        if is_dark {
            nr = nr.clamp(0.0, 1.0).powf(0.84);
            ng = ng.clamp(0.0, 1.0).powf(0.84);
            nb = nb.clamp(0.0, 1.0).powf(0.84);
        }
        px[0] = (nr.clamp(0.0, 1.0) * 255.0).round() as u8;
        px[1] = (ng.clamp(0.0, 1.0) * 255.0).round() as u8;
        px[2] = (nb.clamp(0.0, 1.0) * 255.0).round() as u8;
    }
}

fn decode_monochrome_emoji_png(png: &[u8], target_max: u32, is_dark: bool) -> Option<Arc<RenderImage>> {
    let img = image::load_from_memory(png).ok()?;
    let scaled = if target_max > 0 && (img.width() > target_max || img.height() > target_max) {
        img.resize(target_max, target_max, image::imageops::FilterType::Lanczos3)
    } else {
        img
    };
    let rgba = scaled.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut raw = rgba.into_raw();
    desaturate_emoji_rgba_in_place(&mut raw, is_dark);
    render_image_from_rgba(w, h, raw)
}

fn monochrome_emoji_key(pos: &str, is_dark: bool) -> String {
    format!("emoji-desat:{}:{pos}", if is_dark { "d" } else { "l" })
}

/// Tra nhanh bản đơn sắc (Tối/Sáng) của ô emoji đã có trong RAM cache.
pub fn get_cached_monochrome_emoji_cell(pos: &str, is_dark: bool) -> Option<Arc<RenderImage>> {
    if pos.trim().is_empty() {
        return None;
    }
    let key = monochrome_emoji_key(pos, is_dark);
    let t = next_tick();
    cache().lock().ok()?.emojis.get(&key, t)
}

/// Yêu cầu giải mã bản đơn sắc (trắng bạc trên nền tối / xám đá trên nền sáng) của ô emoji Zalo
/// bất đồng bộ để nút thả cảm xúc nhanh hiển thị đúng biểu tượng mặc định mà không gây nhầm đã thả.
pub fn request_monochrome_emoji_cell(
    pos: String,
    is_dark: bool,
    on_ready: impl FnOnce(String) + Send + 'static,
) -> Option<Arc<RenderImage>> {
    if pos.trim().is_empty() {
        return None;
    }
    if let Some(hit) = get_cached_monochrome_emoji_cell(&pos, is_dark) {
        return Some(hit);
    }
    let key = monochrome_emoji_key(&pos, is_dark);
    {
        let mut g = cache().lock().ok()?;
        if let Some(hit) = g.emojis.get(&key, next_tick()) {
            return Some(hit);
        }
        if let Some((ts, _)) = g.failed.get(&key) {
            if ts.elapsed().as_secs() < FAIL_BACKOFF_SECS {
                return None;
            }
        }
        if let Some(waiters) = g.inflight.get_mut(&key) {
            if waiters.len() < 2 {
                waiters.push(Box::new(on_ready));
            }
            return None;
        }
        g.inflight.insert(key.clone(), vec![Box::new(on_ready)]);
    }
    let key_bg = key.clone();
    super::spawn_bg(async move {
        static MONO_EMOJI_SEM: OnceLock<tokio::sync::Semaphore> = OnceLock::new();
        let sem = MONO_EMOJI_SEM.get_or_init(|| tokio::sync::Semaphore::new(MAX_CONCURRENT_EMOJI_DECODES));
        let _permit = sem.acquire().await.ok();
        let decoded = tokio::task::spawn_blocking(move || {
            let png = api::emoji_cell_png_for_pos(&pos)?;
            decode_monochrome_emoji_png(&png, 64, is_dark)
        })
        .await
        .ok()
        .flatten();
        drop(_permit);
        let mut dropped = Vec::new();
        let waiters = if let Ok(mut g) = cache().lock() {
            let ws = g.inflight.remove(&key_bg).unwrap_or_default();
            if let Some(img) = decoded {
                g.failed.remove(&key_bg);
                g.emojis
                    .insert(key_bg.clone(), img, next_tick(), &mut dropped);
                ws
            } else {
                record_failed(&mut g.failed, key_bg.clone());
                Vec::new()
            }
        } else {
            Vec::new()
        };
        enqueue_drops(dropped);
        for cb in waiters {
            cb(key_bg.clone());
        }
    });
    None
}

/// Lấy ảnh ô emoji Zalo theo chuỗi `pos` dạng CSS phần trăm (vd `"12.00% 45.00%"`),
/// dùng `api::emoji_cell_png_for_pos` theo đúng bảng lưới `EMOJI_SPRITE_META`.
pub fn emoji_cell_image(pos: &str) -> Option<Arc<RenderImage>> {
    if pos.trim().is_empty() {
        return None;
    }
    let key = format!("emoji:{pos}");
    let t = next_tick();
    if let Ok(mut g) = cache().lock() {
        if let Some(img) = g.emojis.get(&key, t) {
            return Some(img);
        }
    }
    let png = api::emoji_cell_png_for_pos(pos)?;
    let img = decode_bytes_to_render_image_sized(&png, 48, 0)?;
    let mut dropped = Vec::new();
    if let Ok(mut g) = cache().lock() {
        g.emojis.insert(key, img.clone(), t, &mut dropped);
    }
    enqueue_drops(dropped);
    Some(img)
}

/// Giải mã các khung hình riêng lẻ của ĐÚNG 1 GIF đang rê chuột (single-frame-at-a-time)
/// để phát mượt khi hover mà không bao giờ làm tràn GPUI Polychrome GPU texture atlas.
pub fn request_gif_hover_frames(
    src: String,
    target_w: u32,
    on_ready: impl FnOnce(String) + Send + 'static,
) -> Option<Arc<StickerFrames>> {
    if src.trim().is_empty() {
        return None;
    }
    let key = format!("gifhover:{target_w}:{src}");
    {
        let mut g = cache().lock().ok()?;
        if let Some((ref k, ref sf)) = g.hover_gif {
            if k == &key {
                return Some(sf.clone());
            }
        }
        if let Some((ts, _)) = g.failed.get(&key) {
            if ts.elapsed().as_secs() < FAIL_BACKOFF_SECS {
                return None;
            }
        }
        if let Some(waiters) = g.inflight.get_mut(&key) {
            if waiters.len() < 2 {
                waiters.push(Box::new(on_ready));
            }
            return None;
        }
        g.inflight.insert(key.clone(), vec![Box::new(on_ready)]);
    }
    let key_bg = key.clone();
    super::spawn_bg(async move {
        let bytes = fetch_raw_bytes(&src, target_w).await;
        let decoded = match bytes {
            Some(b) => tokio::task::spawn_blocking(move || {
                if b.len() < 6 || (&b[..6] != b"GIF89a" && &b[..6] != b"GIF87a") {
                    return None;
                }
                use image::AnimationDecoder as _;
                let dec = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(&b)).ok()?;
                let raw_frames: Vec<Frame> = dec.into_frames().flatten().take(36).collect();
                if raw_frames.len() <= 1 {
                    return None;
                }
                let step = if raw_frames.len() > 16 {
                    (raw_frames.len() / 16).max(2)
                } else {
                    1
                };
                let mut delay_ms = 80u32;
                let mut out_frames = Vec::with_capacity(16);
                for (idx, f) in raw_frames.into_iter().enumerate() {
                    if step > 1 && idx % step != 0 {
                        continue;
                    }
                    if out_frames.is_empty() {
                        let (num, den) = f.delay().numer_denom_ms();
                        let d = if den > 0 { num / den } else { num };
                        delay_ms = (d.max(40).saturating_mul(step as u32)).clamp(50, 220);
                    }
                    let mut rgba = f.into_buffer();
                    if target_w > 0 && rgba.width() > target_w {
                        let nw = target_w;
                        let nh = ((rgba.height() as u64 * nw as u64) / (rgba.width().max(1) as u64))
                            .max(1) as u32;
                        rgba = image::imageops::resize(
                            &rgba,
                            nw,
                            nh,
                            image::imageops::FilterType::Triangle,
                        );
                    }
                    rgba_to_bgra_in_place(rgba.as_mut());
                    let mut sv = SmallVec::<[Frame; 1]>::new();
                    sv.push(Frame::new(rgba));
                    out_frames.push(Arc::new(RenderImage::new(sv)));
                    if out_frames.len() >= 18 {
                        break;
                    }
                }
                if out_frames.len() > 1 {
                    Some(Arc::new(StickerFrames {
                        frames: out_frames,
                        delay_ms,
                    }))
                } else {
                    None
                }
            })
            .await
            .ok()
            .flatten(),
            None => None,
        };
        let mut dropped = Vec::new();
        let waiters = if let Ok(mut g) = cache().lock() {
            let ws = g.inflight.remove(&key_bg).unwrap_or_default();
            if let Some(sf) = decoded {
                g.failed.remove(&key_bg);
                if let Some((_, old_sf)) = g.hover_gif.replace((key_bg.clone(), sf)) {
                    dropped.extend(old_sf.frames.iter().cloned());
                }
            } else {
                g.failed.insert(key_bg.clone(), (std::time::Instant::now(), 1));
            }
            ws
        } else {
            Vec::new()
        };
        enqueue_drops(dropped);
        for cb in waiters {
            cb(key_bg.clone());
        }
    });
    None
}

/// Xoá GIF hover khỏi slot khi rời chuột hoặc đóng Picker để trả VRAM ngay.
pub fn clear_gif_hover_frames() {
    let mut dropped = Vec::new();
    if let Ok(mut g) = cache().lock() {
        if let Some((_, sf)) = g.hover_gif.take() {
            dropped.extend(sf.frames.iter().cloned());
        }
    }
    enqueue_drops(dropped);
}

/// Giải mã sprite sheet ngang hoặc ảnh GIF/WebP/PNG thành danh sách từng khung hình độc lập `StickerFrames`.
fn decode_sticker_frames_from_sprite(bytes: &[u8], total_frames: usize) -> Option<Arc<StickerFrames>> {
    let dyn_img = image::load_from_memory(bytes).ok()?;
    let rgba = dyn_img.to_rgba8();
    let (full_w, full_h) = rgba.dimensions();
    let count = total_frames.max(1);
    let frame_w = full_w / (count as u32).max(1);
    if frame_w == 0 || full_h == 0 {
        return None;
    }
    let mut frames = Vec::with_capacity(count);
    for idx in 0..count {
        let x0 = idx as u32 * frame_w;
        let sub = image::imageops::crop_imm(&rgba, x0, 0, frame_w, full_h).to_image();
        let mut raw = sub.into_raw();
        rgba_to_bgra_in_place(&mut raw);
        if let Some(bgra_img) = RgbaImage::from_raw(frame_w, full_h, raw) {
            let padded = pad_bgra_transparent(&bgra_img, STICKER_ATLAS_PAD);
            let mut sv = SmallVec::<[Frame; 1]>::new();
            sv.push(Frame::new(padded));
            frames.push(Arc::new(RenderImage::new(sv)));
        }
    }
    if frames.is_empty() {
        return None;
    }
    let delay_ms = (1000 / (count as u32).clamp(6, 15)).clamp(65, 120);
    Some(Arc::new(StickerFrames { frames, delay_ms }))
}

fn decode_sticker_frames_from_bytes(bytes: &[u8]) -> Option<Arc<StickerFrames>> {
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF89a" || &bytes[..6] == b"GIF87a") {
        use image::AnimationDecoder as _;
        if let Ok(dec) = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(bytes)) {
            let mut frames = Vec::new();
            let mut delay_ms = 85u32;
            for mut f in dec.into_frames().flatten().take(48) {
                let (num, den) = f.delay().numer_denom_ms();
                if num > 0 && den > 0 {
                    delay_ms = (num / den).clamp(45, 220);
                }
                let buf = f.buffer_mut();
                rgba_to_bgra_in_place(buf.as_mut());
                let padded = pad_bgra_transparent(buf, STICKER_ATLAS_PAD);
                let mut sv = SmallVec::<[Frame; 1]>::new();
                sv.push(Frame::new(padded));
                frames.push(Arc::new(RenderImage::new(sv)));
            }
            if !frames.is_empty() {
                return Some(Arc::new(StickerFrames { frames, delay_ms }));
            }
        }
    }
    let dyn_img = image::load_from_memory(bytes).ok()?;
    let rgba = dyn_img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut raw = rgba.into_raw();
    rgba_to_bgra_in_place(&mut raw);
    let bgra_img = RgbaImage::from_raw(w, h, raw)?;
    let padded = pad_bgra_transparent(&bgra_img, STICKER_ATLAS_PAD);
    let mut sv = SmallVec::<[Frame; 1]>::new();
    sv.push(Frame::new(padded));
    let single = Arc::new(RenderImage::new(sv));
    Some(Arc::new(StickerFrames {
        frames: vec![single],
        delay_ms: 90,
    }))
}

/// Tra nhanh bộ khung hình sticker đã có sẵn trong RAM.
pub fn get_cached_sticker_frames(sticker_id: i64, size: u32) -> Option<Arc<StickerFrames>> {
    if sticker_id <= 0 {
        return None;
    }
    let key = format!("sticker-frames:{sticker_id}:{size}");
    let t = next_tick();
    let mut g = cache().lock().ok()?;
    if let Some((sf, _, last)) = g.stickers.get_mut(&key) {
        *last = t;
        return Some(sf.clone());
    }
    None
}

/// Yêu cầu tải sticker dạng từng khung hình (`StickerFrames`) bất đồng bộ:
/// - Ưu tiên sprite sheet động trực tiếp (`api::sticker_sprite_raw_bytes`, không qua base64)
/// - Fallback sticker WebP/PNG/GIF cỡ chuẩn `130`
/// - Tự động thử lại tối đa 2 lần sau 2.2s nếu lỗi mạng thoáng qua (không bao giờ kẹt chờ hover!).
pub fn request_sticker_frames(
    sticker_id: i64,
    size: u32,
    on_ready: impl FnOnce(String) + Send + 'static,
) -> Option<Arc<StickerFrames>> {
    if sticker_id <= 0 {
        return None;
    }
    let key = format!("sticker-frames:{sticker_id}:{size}");
    let t = next_tick();
    {
        let mut g = cache().lock().ok()?;
        if let Some((hit, _, last)) = g.stickers.get_mut(&key) {
            *last = t;
            return Some(hit.clone());
        }
        if let Some((ts, retries)) = g.failed.get(&key) {
            let wait_secs = if *retries >= 2 { FAIL_BACKOFF_SECS } else { 2 };
            if ts.elapsed().as_secs() < wait_secs {
                return None;
            }
        }
        if let Some(waiters) = g.inflight.get_mut(&key) {
            if waiters.len() < 4 {
                waiters.push(Box::new(on_ready));
            }
            return None;
        }
        g.inflight.insert(key.clone(), vec![Box::new(on_ready)]);
    }
    let key_bg = key.clone();
    super::spawn_bg(async move {
        let mut decoded: Option<Arc<StickerFrames>> = None;
        if let Some((bytes, frames)) = api::sticker_sprite_raw_bytes(sticker_id).await {
            if frames > 1 {
                decoded = tokio::task::spawn_blocking(move || {
                    decode_sticker_frames_from_sprite(&bytes, frames as usize)
                })
                .await
                .ok()
                .flatten();
            }
        }
        if decoded.is_none() {
            let cdn_size = if matches!(size, 100 | 130 | 240) { size } else { 130 };
            let url = api::sticker_url(sticker_id, cdn_size);
            if let Some(bytes) = fetch_raw_bytes(&url, cdn_size).await {
                decoded = tokio::task::spawn_blocking(move || decode_sticker_frames_from_bytes(&bytes))
                    .await
                    .ok()
                    .flatten();
            }
        }
        let mut dropped = Vec::new();
        let (waiters, retry_needed) = if let Ok(mut g) = cache().lock() {
            let ws = g.inflight.remove(&key_bg).unwrap_or_default();
            if let Some(sf) = decoded {
                g.failed.remove(&key_bg);
                g.insert_sticker(key_bg.clone(), sf, next_tick(), &mut dropped);
                (ws, false)
            } else {
                let retries = g.failed.get(&key_bg).map(|(_, n)| *n).unwrap_or(0);
                let next_r = retries.saturating_add(1);
                g.failed
                    .insert(key_bg.clone(), (std::time::Instant::now(), next_r));
                (ws, next_r <= 2)
            }
        } else {
            (Vec::new(), false)
        };
        enqueue_drops(dropped);
        if retry_needed {
            // Đợi 2.2s rồi đánh thức UI tự retry tải lại sticker mà không cần người dùng rê chuột!
            tokio::time::sleep(std::time::Duration::from_millis(2200)).await;
        }
        for cb in waiters {
            cb(key_bg.clone());
        }
    });
    None
}

/// Yêu cầu tải sticker (tự nhận diện sticker động qua `api::sticker_sprite_meta`).
pub fn request_sticker(
    sticker_id: i64,
    size: u32,
    on_ready: impl FnOnce(String) + Send + 'static,
) -> Option<Arc<RenderImage>> {
    if sticker_id <= 0 {
        return None;
    }
    let key = format!("sticker:{sticker_id}:{size}");
    let t = next_tick();
    {
        let mut g = cache().lock().ok()?;
        if let Some(hit) = g.media.get(&key, t) {
            return Some(hit);
        }
        if let Some((ts, _)) = g.failed.get(&key) {
            if ts.elapsed().as_secs() < FAIL_BACKOFF_SECS {
                return None;
            }
        }
        if let Some(waiters) = g.inflight.get_mut(&key) {
            if waiters.len() < 2 {
                waiters.push(Box::new(on_ready));
            }
            return None;
        }
        g.inflight.insert(key.clone(), vec![Box::new(on_ready)]);
    }
    let key_bg = key.clone();
    super::spawn_bg(async move {
        let mut decoded: Option<Arc<RenderImage>> = None;
        if let Some(meta) = api::sticker_sprite_meta(sticker_id).await {
            if meta.frames > 1 && !meta.uri.is_empty() {
                if let Some(bytes) = fetch_raw_bytes(&meta.uri, 0).await {
                    let frames = meta.frames as usize;
                    let duration_ms = (meta.frames * 90).clamp(400, 2400);
                    decoded = tokio::task::spawn_blocking(move || {
                        decode_sprite_sticker(&bytes, frames, duration_ms)
                    })
                    .await
                    .ok()
                    .flatten();
                }
            }
        }
        if decoded.is_none() {
            // Luôn chuẩn hoá về size 130 (cỡ gốc CDN Zalo) để tránh HTTP 200 5-byte rỗng với sticker GIF (vd. eid=5).
            let cdn_size = if matches!(size, 100 | 130 | 240) { size } else { 130 };
            let url = api::sticker_url(sticker_id, cdn_size);
            if let Some(bytes) = fetch_raw_bytes(&url, cdn_size).await {
                decoded =
                    tokio::task::spawn_blocking(move || decode_bytes_to_render_image(&bytes, 0))
                        .await
                        .ok()
                        .flatten();
            }
        }
        let mut dropped = Vec::new();
        let waiters = if let Ok(mut g) = cache().lock() {
            let ws = g.inflight.remove(&key_bg).unwrap_or_default();
            if let Some(img) = decoded {
                g.failed.remove(&key_bg);
                g.media
                    .insert(key_bg.clone(), img, next_tick(), &mut dropped);
                ws
            } else {
                record_failed(&mut g.failed, key_bg.clone());
                Vec::new()
            }
        } else {
            Vec::new()
        };
        enqueue_drops(dropped);
        for cb in waiters {
            cb(key_bg.clone());
        }
    });
    None
}

async fn fetch_raw_bytes(src: &str, width: u32) -> Option<Vec<u8>> {
    if let Some(rest) = src.strip_prefix("data:image/") {
        if let Some((_, b64)) = rest.split_once(";base64,") {
            return decode_base64_lenient(b64);
        }
    }
    if src.starts_with("http://")
        || src.starts_with("https://")
        || src.starts_with("zasset://")
        || src.starts_with("/zasset/")
    {
        return api::photo_thumb_bytes(src, width).await;
    }
    let path = src.strip_prefix("file://").unwrap_or(src);
    tokio::fs::read(path).await.ok()
}

fn make_key(src: &str, width: u32, rotate_deg: u32, square_crop: bool) -> String {
    // Dùng `api::img_cache_key` để bỏ tham số chữ ký tạm (`?t=`, `?key=`, `?sig=`),
    // đồng thời tách rõ avatar 128px (`sq128:`) với avatar HD 256px (`sq256:`) và `#orig`.
    let norm = if src.starts_with("http://") || src.starts_with("https://") {
        api::img_cache_key(src, width)
    } else {
        let bucket = api::img_bucket(width);
        format!("{bucket}:{src}")
    };
    if square_crop {
        let sq_tier = if width <= 160 { 128 } else { 256 };
        format!("sq{sq_tier}:{}:{norm}", rotate_deg % 360)
    } else {
        format!("{}:{norm}", rotate_deg % 360)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_sized_caps_very_tall_screenshot_height() {
        // Ảnh dọc siêu dài (400x6000) khi preview ở width=960 phải bị giới hạn chiều cao ≤ 2880px
        // thay vì giữ nguyên 6000px vượt giới hạn GPU texture 4096px.
        let img = RgbaImage::from_pixel(400, 6000, image::Rgba([20, 40, 60, 255]));
        let mut png = Vec::new();
        {
            use image::ImageEncoder as _;
            let enc = image::codecs::png::PngEncoder::new_with_quality(
                &mut png,
                image::codecs::png::CompressionType::Fast,
                image::codecs::png::FilterType::NoFilter,
            );
            enc.write_image(&img, 400, 6000, image::ExtendedColorType::Rgba8)
                .unwrap();
        }
        let rendered = decode_bytes_to_render_image_sized(&png, 960, 0).expect("decode tall png");
        let sz = rendered.size(0);
        assert!(sz.width.0 as u32 <= 960);
        assert!(sz.height.0 as u32 <= 2880);
    }

    #[test]
    fn info_archive_thumb_width_160_routes_to_avatar_pool() {
        assert!(matches!(pool_for(160, false), Pool::Avatar));
        assert!(matches!(pool_for(0, false), Pool::LightboxHd));
        assert!(matches!(pool_for(480, false), Pool::Media));
    }

    #[test]
    fn release_after_lightbox_bumps_gen_and_caps_pools() {
        let gen_before = LIGHTBOX_GEN.load(Ordering::SeqCst);
        release_after_lightbox();
        let gen_after = LIGHTBOX_GEN.load(Ordering::SeqCst);
        assert!(gen_after > gen_before);
        let g = cache().lock().unwrap();
        assert_eq!(g.lightbox_hd.entries.len(), 0);
        assert!(g.media.cur_bytes <= 24 * 1024 * 1024 || g.media.entries.len() <= 1);
        assert!(g.avatars.cur_bytes <= 28 * 1024 * 1024 || g.avatars.entries.len() <= 1);
    }

    #[test]
    fn animated_gif_total_bytes_stays_within_budget() {
        let mut gif_bytes = Vec::new();
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut gif_bytes);
            for i in 0..24u8 {
                let rgba = RgbaImage::from_pixel(640, 640, image::Rgba([i.wrapping_mul(10), 80, 160, 255]));
                let frame = Frame::from_parts(rgba, 0, 0, Delay::from_numer_denom_ms(60, 1));
                enc.encode_frame(frame).unwrap();
            }
        }
        let rendered = decode_bytes_to_render_image_sized(&gif_bytes, 0, 0).expect("decode gif");
        let total = render_image_bytes(&rendered);
        assert!(
            total <= MAX_ANIM_GIF_BYTES + 2 * 1024 * 1024,
            "animated GIF bytes ({total}) exceeded budget ({MAX_ANIM_GIF_BYTES})"
        );
    }

    #[test]
    fn decode_avatar_center_crops_portrait_and_landscape_to_square() {
        use image::ImageEncoder as _;

        // Portrait 200x400: top 100px black, middle 200px red, bottom 100px blue.
        let mut portrait = RgbaImage::new(200, 400);
        for y in 0..400u32 {
            let px = if y < 100 {
                image::Rgba([0, 0, 0, 255])
            } else if y < 300 {
                image::Rgba([220, 40, 30, 255])
            } else {
                image::Rgba([20, 60, 220, 255])
            };
            for x in 0..200u32 {
                portrait.put_pixel(x, y, px);
            }
        }
        let mut png_p = Vec::new();
        image::codecs::png::PngEncoder::new_with_quality(
            &mut png_p,
            image::codecs::png::CompressionType::Fast,
            image::codecs::png::FilterType::NoFilter,
        )
        .write_image(&portrait, 200, 400, image::ExtendedColorType::Rgba8)
        .unwrap();

        let av_p = decode_avatar_bytes_to_render_image_sized(&png_p, 128).expect("decode portrait avatar");
        let sz_p = av_p.size(0);
        assert_eq!(sz_p.width.0 as u32, 128);
        assert_eq!(sz_p.height.0 as u32, 128);
        // Center pixel in BGRA must be the middle red band (R=220 -> byte[2], B=30 -> byte[0]).
        let bytes = av_p.as_bytes(0).expect("bgra bytes");
        let center_off = ((64 * 128) + 64) * 4;
        assert!(bytes[center_off + 2] > 180, "expected red channel from center crop");
        assert!(bytes[center_off] < 80, "expected low blue channel from center crop");

        // Landscape 400x200 must also become 128x128 square.
        let landscape = RgbaImage::from_pixel(400, 200, image::Rgba([40, 180, 90, 255]));
        let mut png_l = Vec::new();
        image::codecs::png::PngEncoder::new_with_quality(
            &mut png_l,
            image::codecs::png::CompressionType::Fast,
            image::codecs::png::FilterType::NoFilter,
        )
        .write_image(&landscape, 400, 200, image::ExtendedColorType::Rgba8)
        .unwrap();

        let av_l = decode_avatar_bytes_to_render_image_sized(&png_l, 128).expect("decode landscape avatar");
        let sz_l = av_l.size(0);
        assert_eq!(sz_l.width.0 as u32, 128);
        assert_eq!(sz_l.height.0 as u32, 128);
    }

    #[test]
    fn avatar_256_routes_to_avatar_pool_and_distinct_key_from_128() {
        assert_eq!(pool_for(128, true), Pool::Avatar);
        assert_eq!(pool_for(256, true), Pool::Avatar);
        assert_eq!(pool_for(256, false), Pool::Media);
        assert_eq!(pool_for(0, false), Pool::LightboxHd);

        let url = "https://s240-ava-talk.zadn.vn/a/b/c.jpg?t=123";
        let k128 = make_key(url, 128, 0, true);
        let k256 = make_key(url, 256, 0, true);
        assert_ne!(k128, k256);
    }

    #[test]
    fn desaturated_emoji_preserves_original_details_and_reduces_chroma() {
        // 4 pixel: trong suốt, mắt nâu đậm, tim đỏ, mặt cười vàng.
        let sample = vec![
            255, 0, 0, 0,
            60, 30, 15, 255,
            232, 42, 56, 255,
            255, 215, 65, 255,
        ];

        let mut dark = sample.clone();
        desaturate_emoji_rgba_in_place(&mut dark, true);
        assert_eq!(&dark[0..4], &[0, 0, 0, 0], "pixel trong suốt giữ nguyên");
        // Giảm bão hoà mạnh: chênh lệch kênh R-B của mặt vàng từ 190 xuống <= 35.
        let face_chroma = dark[12].abs_diff(dark[14]);
        assert!(face_chroma <= 35, "bão hoà mặt vàng phải giảm mạnh, got {face_chroma}");
        // Giữ trọn tương phản tự nhiên: mắt tối < tim đỏ < mặt vàng.
        assert!(dark[4] < dark[8] && dark[8] < dark[12]);
        assert!(dark[12].saturating_sub(dark[4]) >= 140, "giữ rõ chi tiết mắt/mặt");

        let mut light = sample;
        desaturate_emoji_rgba_in_place(&mut light, false);
        assert_eq!(&light[0..4], &[0, 0, 0, 0]);
        assert!(light[4] < light[8] && light[8] < light[12]);
        // Chế độ tối nâng nhẹ gamma cho tim đỏ so với chế độ sáng.
        assert!(dark[8] > light[8]);
    }
}
