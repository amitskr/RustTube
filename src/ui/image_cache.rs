//! Thumbnail/avatar memory: a bounded image cache.
//!
//! gpui keeps every image it has ever decoded unless an image cache is given, so
//! browsing for a while grows memory without limit. This cache keeps recently
//! shown images and frees the rest whenever the user moves to another page. The
//! page being scrolled gets a larger budget, so scrolling back doesn't reload it.
use gpui_kit::*;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use futures::channel::oneshot;
use std::sync::{Arc, Mutex, OnceLock, mpsc};

/// Web images are decoded to at most this many pixels (854x480), keeping their
/// shape: cards get 1280x720 thumbnails but draw them about 350 px wide, so
/// decoding them whole took 3.7 MB each (and as much again on the GPU). Wide
/// channel banners still come out about 1570 px wide.
const MAX_PIXELS: u64 = 854 * 480;

type LoadResult = Result<Arc<RenderImage>, ImageCacheError>;

enum Own {
    Loading(HashSet<EntityId>),
    Done(LoadResult),
}

enum Slot {
    /// app assets (logo SVGs and such): gpui's own loader
    Gpui(ImageCacheItem),
    /// web images: fetched and downscaled here
    Web { state: Rc<RefCell<Own>>, _task: Task<()> },
}

impl Slot {
    fn get(&self) -> Option<LoadResult> {
        match self {
            Slot::Gpui(i) => i.get(),
            Slot::Web { state, .. } => match &*state.borrow() {
                Own::Done(r) => Some(r.clone()),
                Own::Loading(_) => None,
            },
        }
    }

    fn use_image(&self, window: &Window) -> Option<LoadResult> {
        match self {
            Slot::Gpui(i) => i.use_image(window),
            Slot::Web { state, .. } => match &mut *state.borrow_mut() {
                Own::Done(r) => Some(r.clone()),
                Own::Loading(views) => {
                    views.insert(window.current_view());
                    None
                }
            },
        }
    }

    fn new(resource: &Resource, cx: &mut App) -> Self {
        let url = match resource {
            Resource::Uri(u) if u.starts_with("http") => u.to_string(),
            _ => return Slot::Gpui(ImageCacheItem::new(resource, cx)),
        };
        let state = Rc::new(RefCell::new(Own::Loading(HashSet::default())));
        let weak = Rc::downgrade(&state);
        let cache_key = key(resource);
        let task = cx.spawn(async move |cx| {
            let result = fetch_in_background(url).await.map_err(|e| ImageCacheError::Other(Arc::new(e)));
            let Some(state) = weak.upgrade() else { return };
            let bytes = result.as_ref().map(size_of).unwrap_or(0);
            let prev = std::mem::replace(&mut *state.borrow_mut(), Own::Done(result));
            if let Own::Loading(views) = prev {
                cx.update(|cx| {
                    if let Some(images) = cx.try_global::<Images>().map(|i| i.0.clone()) {
                        images.update(cx, |cache, cx| {
                            if let Some(entry) = cache.items.get_mut(&cache_key) {
                                record_bytes(&mut entry.bytes, &mut cache.total, bytes);
                            }
                            cache.schedule_trim(cx);
                        });
                    }
                    for v in views {
                        cx.notify(v);
                    }
                });
            }
        });
        Slot::Web { state, _task: task }
    }
}

type ImageRequest = (String, oneshot::Sender<anyhow::Result<Arc<RenderImage>>>);

/// Keep blocking HTTP off GPUI's workers and bound concurrent downloads.
async fn fetch_in_background(url: String) -> anyhow::Result<Arc<RenderImage>> {
    static QUEUE: OnceLock<mpsc::Sender<ImageRequest>> = OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let (sender, receiver) = mpsc::channel::<ImageRequest>();
        let receiver = Arc::new(Mutex::new(receiver));
        for _ in 0..8 {
            let receiver = receiver.clone();
            std::thread::spawn(move || loop {
                let job = receiver.lock().unwrap().recv();
                let Ok((url, result)) = job else { break };
                if !result.is_canceled() {
                    let _ = result.send(fetch_decode(&url));
                }
            });
        }
        sender
    });
    let (send, receive) = oneshot::channel();
    queue.send((url, send)).map_err(|_| anyhow::anyhow!("image workers unavailable"))?;
    receive.await?
}

/// Downloads an image and decodes it (BGRA, like gpui), shrinking oversized ones.
fn fetch_decode(url: &str) -> anyhow::Result<Arc<RenderImage>> {
    let bytes = crate::api::http::get_bytes(url, &[])?;
    if let Some(frames) = animated(&bytes) {
        return Ok(Arc::new(RenderImage::new(frames)));
    }
    let img = image::load_from_memory(&bytes)?;
    let (w, h) = (img.width(), img.height());
    let mut rgba = if w as u64 * h as u64 > MAX_PIXELS {
        let k = (MAX_PIXELS as f64 / (w as f64 * h as f64)).sqrt() as f32;
        let (nw, nh) = (((w as f32 * k).round() as u32).max(1), ((h as f32 * k).round() as u32).max(1));
        image::imageops::resize(&img.into_rgba8(), nw, nh, image::imageops::FilterType::Triangle)
    } else {
        img.into_rgba8()
    };
    for px in rgba.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    Ok(Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(rgba)])))
}

/// Animated images are kept this small (they're drawn at most 240px wide), cut
/// off after this many frames, and shrunk further to fit a memory budget, so one
/// GIF can't take much memory.
const ANIM_MAX: u32 = 240;
const ANIM_FRAMES: usize = 150;
const ANIM_BUDGET: f32 = 6.0 * 1024.0 * 1024.0;

/// Every frame of an animated GIF or WebP (BGRA, scaled down), or None for a still image.
fn animated(bytes: &[u8]) -> Option<smallvec::SmallVec<[image::Frame; 1]>> {
    use image::AnimationDecoder;
    use std::io::Cursor;
    let frames: Vec<image::Frame> = match image::guess_format(bytes).ok()? {
        image::ImageFormat::Gif => image::codecs::gif::GifDecoder::new(Cursor::new(bytes)).ok()?.into_frames().take(ANIM_FRAMES).collect::<Result<_, _>>().ok()?,
        image::ImageFormat::WebP => {
            let d = image::codecs::webp::WebPDecoder::new(Cursor::new(bytes)).ok()?;
            if !d.has_animation() {
                return None;
            }
            d.into_frames().take(ANIM_FRAMES).collect::<Result<_, _>>().ok()?
        }
        _ => return None,
    };
    if frames.len() < 2 {
        return None;
    }
    // long animations keep every other frame, each shown twice as long
    let step = if frames.len() > 40 { 2 } else { 1 };
    let count = frames.len().div_ceil(step);
    let (fw, fh) = frames[0].buffer().dimensions();
    let fit = (ANIM_BUDGET / (count as f32 * 4.0 * fw.max(1) as f32 * fh.max(1) as f32)).sqrt();
    let k = (ANIM_MAX as f32 / fw.max(1) as f32).min(ANIM_MAX as f32 / fh.max(1) as f32).min(fit).min(1.0);
    Some(
        frames
            .into_iter()
            .step_by(step)
            .map(|f| {
                // a frame time of 0-10 ms means "default" in GIFs; browsers show those for 100 ms
                let (n, d) = f.delay().numer_denom_ms();
                let (n, d) = if d == 0 || n as f32 / (d as f32) <= 10.0 { (100, 1) } else { (n, d) };
                let delay = image::Delay::from_numer_denom_ms(n * step as u32, d);
                let buf = f.into_buffer();
                let (w, h) = buf.dimensions();
                let mut buf = if k < 1.0 {
                    image::imageops::resize(&buf, ((w as f32 * k) as u32).max(1), ((h as f32 * k) as u32).max(1), image::imageops::FilterType::Triangle)
                } else {
                    buf
                };
                for px in buf.chunks_exact_mut(4) {
                    px.swap(0, 2);
                }
                image::Frame::from_parts(buf, 0, 0, delay)
            })
            .collect(),
    )
}

/// After moving to another page, images of earlier pages above this are freed,
/// least recently shown first.
const BUDGET_BYTES: usize = 48 * 1024 * 1024;

/// What the cache may hold while one page is scrolled. A card's thumbnail takes
/// 1.6 MB, so this is about 120 of them: several screens, even on a large window
/// where one screen alone is over `BUDGET_BYTES`.
const PAGE_BUDGET_BYTES: usize = 192 * 1024 * 1024;

/// How long a redraw gets to mark what is on screen before a trim relies on it.
const REDRAW_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// How many times a scroll trim retries while the cache stays over budget (a
/// fast scroll can draw more than the budget between two trims).
const TRIM_ATTEMPTS: u32 = 5;

struct Entry {
    item: Slot,
    /// navigation generation in which it was last drawn
    used_gen: u64,
    /// render counter when it was last drawn (orders entries of the same generation)
    used_tick: u64,
    bytes: usize,
}

pub struct LruImageCache {
    items: HashMap<u64, Entry>,
    gen_: u64,
    tick: u64,
    /// sum of `bytes` over `items`
    total: usize,
    /// a trim of the current page is scheduled
    trim_pending: bool,
}

#[derive(Clone)]
pub struct Images(pub Entity<LruImageCache>);
impl Global for Images {}

pub fn init(cx: &mut App) -> Entity<LruImageCache> {
    let e = cx.new(|_| LruImageCache { items: HashMap::new(), gen_: 0, tick: 0, total: 0, trim_pending: false });
    cx.set_global(Images(e.clone()));
    // STREAMTUBE_IMAGE_STATS=<file>: write what the cache holds every few seconds (diagnostics)
    if let Some(path) = std::env::var_os("STREAMTUBE_IMAGE_STATS") {
        let e2 = e.clone();
        cx.spawn(async move |cx| loop {
            cx.background_executor().timer(std::time::Duration::from_secs(4)).await;
            let line = cx.update(|cx| {
                let c = e2.read(cx);
                let mut sizes: Vec<(usize, String)> = c
                    .items
                    .values()
                    .filter_map(|e| e.item.get().and_then(|r| r.ok()).map(|i| (size_of(&i), format!("{:?}", i.size(0)))))
                    .collect();
                sizes.sort_by(|a, b| b.0.cmp(&a.0));
                let total: usize = sizes.iter().map(|s| s.0).sum();
                format!("images={} decoded={}MB largest={:?}
", sizes.len(), total / 1048576, sizes.iter().take(5).map(|s| &s.1).collect::<Vec<_>>())
            });
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
                let _ = f.write_all(line.as_bytes());
            }
        })
        .detach();
    }
    e
}

fn key(r: &Resource) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    r.hash(&mut h);
    h.finish()
}

fn size_of(img: &Arc<RenderImage>) -> usize {
    let s = img.size(0);
    (s.width.0.max(0) as usize) * (s.height.0.max(0) as usize) * 4 * img.frame_count().max(1)
}

impl ImageCache for LruImageCache {
    fn peek(&self, resource: &Resource) -> Option<LoadResult> {
        self.items.get(&key(resource))?.item.get()
    }

    fn load(&mut self, resource: &Resource, window: &mut Window, cx: &mut App) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        self.tick += 1;
        let (g, t) = (self.gen_, self.tick);
        let e = self.items.entry(key(resource)).or_insert_with(|| Entry { item: Slot::new(resource, cx), used_gen: g, used_tick: t, bytes: 0 });
        e.used_gen = g;
        e.used_tick = t;
        let r = e.item.use_image(window);
        if e.bytes == 0 {
            if let Some(Ok(img)) = &r {
                record_bytes(&mut e.bytes, &mut self.total, size_of(img));
            }
        }
        self.schedule_trim(cx);
        r
    }
}

// Completion and drawing may both observe the same decoded image.
fn record_bytes(entry: &mut usize, total: &mut usize, bytes: usize) {
    if *entry == 0 {
        *entry = bytes;
        *total += bytes;
    }
}

impl LruImageCache {
    fn schedule_trim(&mut self, cx: &mut App) {
        // Scrolling a long page draws new images without navigating, so nothing
        // else would bring the cache back within budget.
        if self.total > PAGE_BUDGET_BYTES && !self.trim_pending {
            if let Some(images) = cx.try_global::<Images>().map(|i| i.0.clone()) {
                self.trim_pending = true;
                cx.spawn(async move |cx| {
                    cx.background_executor().timer(std::time::Duration::from_millis(500)).await;
                    for _ in 0..TRIM_ATTEMPTS {
                        // The page is a cached view: while only the mini player redraws,
                        // the page's images don't count as drawn although they are on
                        // screen. Redraw everything first, so what isn't drawn from here
                        // on really is off screen.
                        let before_redraw = cx.update(|cx| {
                            cx.refresh_windows();
                            images.read(cx).tick
                        });
                        cx.background_executor().timer(REDRAW_WAIT).await;
                        let over = cx.update(|cx| {
                            let (freed, over) = images.update(cx, |c, cx| {
                                let freed = c.trim_off_screen(before_redraw, cx);
                                (freed, c.total > PAGE_BUDGET_BYTES)
                            });
                            // a view that wasn't redrawn may still show a freed picture
                            if freed {
                                crate::ui::app::refresh_all_pages(cx);
                            }
                            over
                        });
                        if !over {
                            break;
                        }
                    }
                    cx.update(|cx| images.update(cx, |c, _| c.trim_pending = false));
                })
                .detach();
            }
        }
    }

    /// Frees images not drawn on the current page until the cache is within budget.
    fn trim(&mut self, cx: &mut App) -> bool {
        let keys = self.left_behind();
        self.free(keys, cx)
    }

    /// Frees images not drawn since `before_redraw` (the `tick` when a redraw of
    /// everything was asked for) until the cache is within the page's budget.
    fn trim_off_screen(&mut self, before_redraw: u64, cx: &mut App) -> bool {
        let keys = self.off_screen(before_redraw);
        self.free(keys, cx)
    }

    fn left_behind(&self) -> Vec<u64> {
        self.over_budget(BUDGET_BYTES, |e| e.used_gen < self.gen_)
    }

    fn off_screen(&self, before_redraw: u64) -> Vec<u64> {
        // nothing was drawn (a minimized window): no telling what is on screen
        if self.tick == before_redraw {
            return Vec::new();
        }
        // An image of this page without a size is still loading or failed: dropping
        // it frees nothing and would only make it load again.
        self.over_budget(PAGE_BUDGET_BYTES, |e| e.used_tick <= before_redraw && (e.bytes > 0 || e.used_gen < self.gen_))
    }

    /// The images to free among those `may_free` allows, least recently shown first,
    /// to bring the cache a quarter under `budget`. None while it is within budget.
    fn over_budget(&self, budget: usize, may_free: impl Fn(&Entry) -> bool) -> Vec<u64> {
        if self.total <= budget {
            return Vec::new();
        }
        let mut old: Vec<(u64, u64, u64)> = self.items.iter().filter(|(_, e)| may_free(e)).map(|(k, e)| (e.used_gen, e.used_tick, *k)).collect();
        old.sort_unstable();
        let mut left = self.total;
        let mut keys = Vec::new();
        for (_, _, k) in old {
            if left <= budget / 4 * 3 {
                break;
            }
            left = left.saturating_sub(self.items[&k].bytes);
            keys.push(k);
        }
        keys
    }

    fn free(&mut self, keys: Vec<u64>, cx: &mut App) -> bool {
        let mut freed = false;
        for k in keys {
            if let Some(e) = self.items.remove(&k) {
                self.total = self.total.saturating_sub(e.bytes);
                if let Some(Ok(img)) = e.item.get() {
                    cx.drop_image(img, None);
                }
                freed = true;
            }
        }
        freed
    }
}

/// True when the image at `url` is loaded, without loading it.
pub fn is_loaded(url: &str, cx: &App) -> bool {
    let Some(images) = cx.try_global::<Images>() else { return false };
    matches!(images.0.read(cx).peek(&Resource::Uri(url.to_string().into())), Some(Ok(_)))
}

/// Called when the user navigates: images drawn from now on belong to the new page.
/// A moment later (once the new page has drawn), images over budget are freed and
/// the pages kept for Back/Forward are told to redraw, so they reload what they need.
pub fn on_navigate(cx: &mut App) {
    let Some(images) = cx.try_global::<Images>().map(|i| i.0.clone()) else { return };
    images.update(cx, |c, _| c.gen_ += 1);
    // opening the video already shown keeps its page: redraw it, so its images
    // belong to the new generation instead of being freed while on screen
    cx.refresh_windows();
    cx.spawn(async move |cx| {
        cx.background_executor().timer(std::time::Duration::from_millis(1500)).await;
        let _ = cx.update(|cx| {
            let freed = images.update(cx, |c, cx| c.trim(cx));
            if freed {
                crate::ui::app::refresh_all_pages(cx);
            }
        });
    })
    .detach();
}

#[cfg(test)]
mod accounting_tests {
    use super::{record_bytes, BUDGET_BYTES};

    #[test]
    fn completed_image_counts_before_redraw_and_only_once() {
        let mut total = BUDGET_BYTES - 1;
        let mut entry = 0;
        record_bytes(&mut entry, &mut total, 4);
        assert_eq!(total, BUDGET_BYTES + 3);
        record_bytes(&mut entry, &mut total, 4);
        assert_eq!(total, BUDGET_BYTES + 3);
    }
}

#[cfg(test)]
mod trim_tests {
    use super::{Entry, LruImageCache, Own, Slot, BUDGET_BYTES, PAGE_BUDGET_BYTES};
    use gpui_kit::Task;
    use std::cell::RefCell;
    use std::collections::{HashMap, HashSet};
    use std::rc::Rc;

    /// a 16:9 thumbnail as decoded for a card
    const THUMB: usize = 854 * 480 * 4;

    fn cache() -> LruImageCache {
        LruImageCache { items: HashMap::new(), gen_: 1, tick: 0, total: 0, trim_pending: false }
    }

    /// Draws image `key`, adding it with `bytes` the first time.
    fn draw(c: &mut LruImageCache, key: u64, bytes: usize) {
        c.tick += 1;
        if !c.items.contains_key(&key) {
            let item = Slot::Web { state: Rc::new(RefCell::new(Own::Loading(HashSet::new()))), _task: Task::ready(()) };
            c.items.insert(key, Entry { item, used_gen: 0, used_tick: 0, bytes });
            c.total += bytes;
        }
        let e = c.items.get_mut(&key).unwrap();
        e.used_gen = c.gen_;
        e.used_tick = c.tick;
    }

    #[::core::prelude::v1::test]
    fn scrolling_several_screens_frees_nothing() {
        let mut c = cache();
        // four screens of 24 cards, far over what other pages may keep
        for key in 0..96 {
            draw(&mut c, key, THUMB);
        }
        assert!(c.total > BUDGET_BYTES);
        let before = c.tick;
        for key in 72..96 {
            draw(&mut c, key, THUMB);
        }
        assert!(c.off_screen(before).is_empty());
    }

    #[::core::prelude::v1::test]
    fn long_scroll_stays_bounded_and_frees_the_oldest_off_screen_images() {
        let mut c = cache();
        for key in 0..200 {
            draw(&mut c, key, THUMB);
        }
        let before = c.tick;
        for key in 180..200 {
            draw(&mut c, key, THUMB);
        }
        let mut freed = c.off_screen(before);
        freed.sort_unstable();
        // from the top of the page, in order: the screens just passed stay
        assert_eq!(freed, (0..freed.len() as u64).collect::<Vec<_>>());
        let left = c.total - freed.len() * THUMB;
        assert!(left <= PAGE_BUDGET_BYTES / 4 * 3);
        assert!(left + THUMB > PAGE_BUDGET_BYTES / 4 * 3);
    }

    #[::core::prelude::v1::test]
    fn images_on_screen_are_kept_even_over_budget() {
        let mut c = cache();
        for key in 0..200 {
            draw(&mut c, key, THUMB);
        }
        let before = c.tick;
        // no redraw yet: what is on screen isn't known
        assert!(c.off_screen(before).is_empty());
        for key in 0..200 {
            draw(&mut c, key, THUMB);
        }
        assert!(c.off_screen(before).is_empty());
    }

    #[::core::prelude::v1::test]
    fn unfinished_images_of_the_page_are_not_dropped() {
        let mut c = cache();
        draw(&mut c, 1000, 0);
        for key in 0..200 {
            draw(&mut c, key, THUMB);
        }
        let before = c.tick;
        draw(&mut c, 199, THUMB);
        let freed = c.off_screen(before);
        assert!(!freed.is_empty());
        assert!(!freed.contains(&1000));
    }

    #[::core::prelude::v1::test]
    fn navigating_returns_to_the_small_budget() {
        let mut c = cache();
        for key in 0..100 {
            draw(&mut c, key, THUMB);
        }
        c.gen_ += 1;
        draw(&mut c, 100, THUMB);
        let freed = c.left_behind();
        assert!(!freed.contains(&100));
        assert!(c.total - freed.len() * THUMB <= BUDGET_BYTES / 4 * 3);
    }
}
