//! Bounded image memory. GPUI keeps every `img(path)` decode and its atlas
//! sprite for the life of the app; these caches cap both. Least recently drawn
//! images are evicted past a byte budget, giving their GPU sprites back too.
use gpui::{
    App, AppContext, Context, Entity, EntityId, ImageAssetLoader, ImageCache, ImageCacheError,
    ImageSource, Img, RenderImage, Resource, Task, WeakEntity, Window, img,
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    future::Future,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

/// Images drawn this recently stay, even past the budget: a cached view may
/// still be painting them without asking the cache again.
const KEEP_RECENT: Duration = Duration::from_secs(2);
/// Images left undrawn this long are evicted even while under budget.
const IDLE_EXPIRE: Duration = Duration::from_secs(60);
/// Failed entries expire quickly so broken or missing files never leak entries.
const ERROR_TTL: Duration = Duration::from_secs(30);
/// Maximum failed entries kept per cache at once.
const MAX_FAILED_ENTRIES: usize = 64;
/// Maximum decoded pixel bytes kept for a single animated image.
const MAX_ANIMATED_BYTES: usize = 16 * 1024 * 1024;
/// Maximum frames kept for a single animated image.
const MAX_ANIMATED_FRAMES: usize = 60;

struct Caches {
    thumbnails: Entity<BoundedImages>,
    previews: Entity<BoundedImages>,
    images: Entity<BoundedImages>,
}
thread_local! { static CACHES: RefCell<Option<Caches>> = const { RefCell::new(None) }; }

pub(crate) fn init(cx: &mut App) {
    let caches = Caches {
        // Project logos and other icon-sized artwork, drawn at 24pt or less.
        thumbnails: BoundedImages::new(128, 8 << 20, cx),
        // Settings previews a few hundred points across.
        previews: BoundedImages::new(1024, 24 << 20, cx),
        // Note and inbox images. Wider than any pane, so layouts keep their size.
        images: BoundedImages::new(2560, 96 << 20, cx),
    };
    CACHES.with(|slot| *slot.borrow_mut() = Some(caches));
}

fn with_cache(source: impl Into<ImageSource>, pick: fn(&Caches) -> &Entity<BoundedImages>) -> Img {
    let image = img(source);
    // Tests that never call `init` draw through GPUI's own cache.
    CACHES.with(|slot| match slot.borrow().as_ref() {
        Some(caches) => image.image_cache(pick(caches)),
        None => image,
    })
}
/// `img` for icon-sized artwork; the decode is shrunk to 128px.
pub(crate) fn thumbnail(source: impl Into<ImageSource>) -> Img {
    with_cache(source, |c| &c.thumbnails)
}
/// `img` for previews a few hundred points across; the decode is shrunk to 1024px.
pub(crate) fn preview(source: impl Into<ImageSource>) -> Img {
    with_cache(source, |c| &c.previews)
}
/// `img` for content images, kept within the shared budget.
pub(crate) fn image(source: impl Into<ImageSource>) -> Img {
    with_cache(source, |c| &c.images)
}
/// The content cache, for images whose bytes come from somewhere GPUI cannot load.
pub(crate) fn images(cx: &mut App) -> Entity<BoundedImages> {
    if let Some(images) = CACHES.with(|slot| slot.borrow().as_ref().map(|c| c.images.clone())) {
        return images;
    }
    init(cx);
    images(cx)
}

/// Proactively evict expired or over-budget entries across all image caches.
pub(crate) fn trim_idle(cx: &mut App) {
    let caches = CACHES.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|c| [c.thumbnails.clone(), c.previews.clone(), c.images.clone()])
    });
    if let Some(caches) = caches {
        for cache in caches {
            cache.update(cx, |this, cx| this.trim(cx));
        }
    }
}

type Loaded = Result<Arc<RenderImage>, ImageCacheError>;

enum Entry {
    Loading {
        views: HashSet<EntityId>,
        _task: Task<()>,
    },
    Ready {
        result: Loaded,
        bytes: usize,
        used: Instant,
        views: HashSet<EntityId>,
    },
}

pub(crate) struct BoundedImages {
    max_side: u32,
    budget: usize,
    bytes: usize,
    entries: HashMap<u64, Entry>,
    trim_deferred: bool,
    recheck_task: Option<Task<()>>,
    this: WeakEntity<Self>,
}

impl BoundedImages {
    fn new(max_side: u32, budget: usize, cx: &mut App) -> Entity<Self> {
        cx.new(|cx| Self {
            max_side,
            budget,
            bytes: 0,
            entries: HashMap::new(),
            trim_deferred: false,
            recheck_task: None,
            this: cx.weak_entity(),
        })
    }

    /// The image for `key` if it is ready; otherwise starts `load` once and
    /// notifies `view` when it finishes.
    pub(crate) fn request<F>(
        &mut self,
        key: u64,
        view: EntityId,
        load: impl FnOnce(&mut App) -> F,
        cx: &mut App,
    ) -> Option<Loaded>
    where
        F: Future<Output = Loaded> + Send + 'static,
    {
        self.request_inner(key, view, true, load, cx)
    }

    fn request_inner<F>(
        &mut self,
        key: u64,
        view: EntityId,
        acquire_permit: bool,
        load: impl FnOnce(&mut App) -> F,
        cx: &mut App,
    ) -> Option<Loaded>
    where
        F: Future<Output = Loaded> + Send + 'static,
    {
        let now = Instant::now();
        match self.entries.get_mut(&key) {
            Some(Entry::Ready {
                result,
                used,
                views,
                ..
            }) => {
                if result.is_err() {
                    if now.saturating_duration_since(*used) >= ERROR_TTL {
                        // Retry deadline passed: drop stale failure and reload now.
                        self.entries.remove(&key);
                    } else {
                        // Never extend a failure's retry deadline on repeated hits.
                        return Some(result.clone());
                    }
                } else {
                    *used = now;
                    views.insert(view);
                    return Some(result.clone());
                }
            }
            Some(Entry::Loading { views, .. }) => {
                views.insert(view);
                return None;
            }
            None => {}
        }
        let max_side = self.max_side;
        let load = load(cx);
        let work = cx.background_executor().spawn(async move {
            let _permit = if acquire_permit {
                Some(monocode_core::composer::acquire_decode_permit().await)
            } else {
                None
            };
            load.await.map(|image| fit(image, max_side))
        });
        let this = self.this.clone();
        let task = cx.spawn(async move |cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| this.finish(key, result, cx));
        });
        self.entries.insert(
            key,
            Entry::Loading {
                views: HashSet::from([view]),
                _task: task,
            },
        );
        None
    }

    fn finish(&mut self, key: u64, result: Loaded, cx: &mut Context<Self>) {
        let Some(Entry::Loading { views, .. }) = self.entries.remove(&key) else {
            return;
        };
        let bytes = result.as_deref().map_or(0, decoded_bytes);
        let is_err = result.is_err();
        self.bytes += bytes;
        let notify_views = views.clone();
        self.entries.insert(
            key,
            Entry::Ready {
                result,
                bytes,
                used: Instant::now(),
                views,
            },
        );
        let app: &mut App = cx;
        for view in notify_views {
            app.notify(view);
        }
        if self.bytes > self.budget || is_err {
            self.defer_trim(cx);
        } else if self.recheck_task.is_none() {
            self.schedule_recheck(IDLE_EXPIRE, cx);
        }
    }

    fn defer_trim(&mut self, cx: &mut Context<Self>) {
        if self.trim_deferred {
            return;
        }
        self.trim_deferred = true;
        // Evict after this frame, never while a window is mid-draw.
        let this = self.this.clone();
        cx.defer(move |cx| {
            let _ = this.update(cx, |this, cx| this.trim(cx));
        });
    }

    fn schedule_recheck(&mut self, delay: Duration, cx: &mut Context<Self>) {
        let delay = delay.max(Duration::from_millis(10));
        self.recheck_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |this, cx| {
                this.recheck_task = None;
                this.trim(cx);
            });
        }));
    }

    fn trim(&mut self, cx: &mut Context<Self>) {
        self.trim_deferred = false;
        let now = Instant::now();
        if let Some(delay) = self.trim_at(now, cx) {
            self.schedule_recheck(delay, cx);
        } else {
            self.recheck_task = None;
        }
    }

    fn trim_at(&mut self, now: Instant, cx: &mut Context<Self>) -> Option<Duration> {
        let visible = cx.painted_image_ids();
        let mut affected_views = HashSet::new();

        // Keep timestamps fresh for images that are still painted on screen so
        // static views retain their lease without triggering periodic evictions.
        for entry in self.entries.values_mut() {
            if let Entry::Ready {
                result: Ok(image),
                used,
                ..
            } = entry
                && visible.contains(&image.id)
            {
                *used = now;
            }
        }

        // 1. Expire old failed entries and cap total failed entries without
        // forcing window repaints.
        let mut failed: Vec<(Instant, u64)> = self
            .entries
            .iter()
            .filter_map(|(&key, entry)| match entry {
                Entry::Ready {
                    result: Err(_),
                    used,
                    ..
                } => Some((*used, key)),
                _ => None,
            })
            .collect();
        failed.sort_unstable();
        let mut remaining_failed = failed.len();
        for (used, key) in failed {
            if now.saturating_duration_since(used) >= ERROR_TTL
                || remaining_failed > MAX_FAILED_ENTRIES
            {
                self.entries.remove(&key);
                remaining_failed -= 1;
            }
        }

        // 2. Expire off-screen images left undrawn past IDLE_EXPIRE even while under budget.
        let expired: Vec<u64> = self
            .entries
            .iter()
            .filter_map(|(&key, entry)| match entry {
                Entry::Ready {
                    result: Ok(image),
                    used,
                    ..
                } if !visible.contains(&image.id)
                    && now.saturating_duration_since(*used) >= IDLE_EXPIRE =>
                {
                    Some(key)
                }
                _ => None,
            })
            .collect();
        for key in expired {
            if let Some(Entry::Ready {
                result: Ok(image),
                bytes,
                views,
                ..
            }) = self.entries.remove(&key)
            {
                self.bytes = self.bytes.saturating_sub(bytes);
                cx.drop_image(image, None);
                affected_views.extend(views);
            }
        }

        // 3. While over budget, evict least recently drawn off-screen entries outside KEEP_RECENT.
        if self.bytes > self.budget {
            let mut idle: Vec<(Instant, u64)> = self
                .entries
                .iter()
                .filter_map(|(&key, entry)| match entry {
                    Entry::Ready {
                        result: Ok(image),
                        used,
                        ..
                    } if !visible.contains(&image.id)
                        && now.saturating_duration_since(*used) >= KEEP_RECENT =>
                    {
                        Some((*used, key))
                    }
                    _ => None,
                })
                .collect();
            idle.sort_unstable();
            for (_, key) in idle {
                if self.bytes <= self.budget {
                    break;
                }
                if let Some(Entry::Ready {
                    result: Ok(image),
                    bytes,
                    views,
                    ..
                }) = self.entries.remove(&key)
                {
                    self.bytes = self.bytes.saturating_sub(bytes);
                    cx.drop_image(image, None);
                    affected_views.extend(views);
                }
            }
        }

        // Notify only views that referenced an evicted off-screen image, never
        // forcing unrelated or static visible windows to redraw.
        let app: &mut App = cx;
        for view in affected_views {
            app.notify(view);
        }

        // 4. Schedule the earliest next recheck: over-budget off-screen entries
        // waiting out KEEP_RECENT, failed entries waiting out ERROR_TTL, or
        // entries waiting out IDLE_EXPIRE.
        let mut next: Option<Duration> = None;
        let mut consider = |wait: Duration| {
            next = Some(match next {
                Some(current) => current.min(wait),
                None => wait,
            });
        };
        let over_budget = self.bytes > self.budget;
        for entry in self.entries.values() {
            if let Entry::Ready { result, used, .. } = entry {
                let age = now.saturating_duration_since(*used);
                match result {
                    Ok(image) => {
                        if visible.contains(&image.id) {
                            consider(IDLE_EXPIRE);
                        } else if over_budget {
                            consider(KEEP_RECENT.saturating_sub(age));
                        } else {
                            consider(IDLE_EXPIRE.saturating_sub(age));
                        }
                    }
                    Err(_) => consider(ERROR_TTL.saturating_sub(age)),
                }
            }
        }
        next
    }
}

impl ImageCache for BoundedImages {
    fn load(&mut self, resource: &Resource, window: &mut Window, cx: &mut App) -> Option<Loaded> {
        let source = resource.clone();
        let max_side = self.max_side;
        self.request_inner(
            gpui::hash(resource),
            window.current_view(),
            false,
            // Boxed: the loader's future borrows `cx` in its type, though not in fact.
            move |cx| -> Pin<Box<dyn Future<Output = Loaded> + Send>> {
                let renderer = cx.svg_renderer();
                let bytes = ImageAssetLoader::load_bytes(
                    source,
                    cx,
                    monocode_core::composer::MAX_IMAGE_FILE_BYTES,
                );
                Box::pin(async move {
                    let permit = monocode_core::composer::acquire_decode_permit().await;
                    let bytes = bytes.await?;
                    if image::guess_format(&bytes).is_err()
                        && let Ok(svg) = renderer.parse_svg(&bytes)
                    {
                        return renderer.render_parsed(&svg, 1.0).map_err(Into::into);
                    }
                    decode_raster(&bytes, max_side, &permit)
                })
            },
            cx,
        )
    }
}

/// Decode the same bounded way in the media editor, lightbox and asset cache.
/// Never collect all full-size animation frames just to shrink them afterwards.
pub(crate) fn decode_raster(
    bytes: &[u8],
    max_side: u32,
    permit: &monocode_core::composer::DecodePermit,
) -> Loaded {
    use image::{AnimationDecoder as _, ImageDecoder as _};
    use monocode_core::composer;
    use std::io::Cursor;

    let asset_error = |error: String| ImageCacheError::Asset(error.into());
    let (w, h) = composer::probe_image_dimensions(bytes).map_err(asset_error)?;
    let canvas_fits =
        |w: u32, h: u32| u64::from(w) * u64::from(h) <= (MAX_ANIMATED_BYTES / 4) as u64;
    // Animation decoders composite a full canvas even for a tiny subframe.
    // Above that working-set cap, ask ImageIO for a single thumbnail instead.
    if canvas_fits(w, h) && composer::is_animated_image(bytes) {
        match image::guess_format(bytes)? {
            image::ImageFormat::Gif => {
                let decoder = image::codecs::gif::GifDecoder::new(Cursor::new(bytes))?;
                let (w, h) = decoder.dimensions();
                if canvas_fits(w, h) {
                    return decode_animation(decoder.into_frames(), max_side);
                }
            }
            image::ImageFormat::WebP => {
                let mut decoder = image::codecs::webp::WebPDecoder::new(Cursor::new(bytes))?;
                let (w, h) = decoder.dimensions();
                if canvas_fits(w, h) {
                    let _ = decoder.set_background_color(image::Rgba([0; 4]));
                    return decode_animation(decoder.into_frames(), max_side);
                }
            }
            _ => {}
        }
    }
    let pixels = composer::fit_bgra_permitted(bytes, max_side, permit).map_err(asset_error)?;
    Ok(Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])))
}

fn decode_animation(frames: image::Frames<'_>, max_side: u32) -> Loaded {
    let mut kept = Vec::new();
    let mut remaining = MAX_ANIMATED_BYTES;
    for frame in frames.take(MAX_ANIMATED_FRAMES + 1) {
        let frame = frame?;
        let (w, h) = frame.buffer().dimensions();
        let (tw, th) = scaled_dims(w, h, max_side);
        let bytes = tw as usize * th as usize * 4;
        if bytes > remaining || kept.len() == MAX_ANIMATED_FRAMES {
            // A truncated animation would loop an arbitrary prefix forever.
            kept.truncate(1);
            break;
        }
        remaining -= bytes;
        let delay = frame.delay();
        let mut pixels = if (tw, th) == (w, h) {
            frame.into_buffer()
        } else {
            image::imageops::thumbnail(frame.buffer(), tw, th)
        };
        for pixel in pixels.pixels_mut() {
            pixel.0.swap(0, 2);
        }
        kept.push(image::Frame::from_parts(pixels, 0, 0, delay));
    }
    if kept.is_empty() {
        return Err(ImageCacheError::Asset("No decodable image frames".into()));
    }
    Ok(Arc::new(RenderImage::new(kept)))
}

fn decoded_bytes(image: &RenderImage) -> usize {
    (0..image.frame_count())
        .map(|frame| {
            let size = image.size(frame);
            size.width.0.max(0) as usize * size.height.0.max(0) as usize * 4
        })
        .sum()
}

/// Shrink any image whose longer side exceeds `max_side`, and cap animated
/// images' frame count and total decoded bytes so GIF/WebP animations cannot
/// bypass memory budgets.
pub(crate) fn fit(image: Arc<RenderImage>, max_side: u32) -> Arc<RenderImage> {
    let count = image.frame_count();
    if count == 0 {
        return image;
    }
    let needs_resize = (0..count).any(|frame| {
        let size = image.size(frame);
        (size.width.0.max(0) as u32).max(size.height.0.max(0) as u32) > max_side
    });
    if count == 1 {
        if !needs_resize {
            return image;
        }
        let Some(frame) = resize_frame(&image, 0, max_side) else {
            return image;
        };
        return Arc::new(RenderImage::new(vec![frame]));
    }

    if !needs_resize && count <= MAX_ANIMATED_FRAMES && decoded_bytes(&image) <= MAX_ANIMATED_BYTES
    {
        return image;
    }

    let first = image.size(0);
    let (fw, fh) = scaled_dims(
        first.width.0.max(0) as u32,
        first.height.0.max(0) as u32,
        max_side,
    );
    let frame_bytes = (fw as usize)
        .saturating_mul(fh as usize)
        .saturating_mul(4)
        .max(1);
    let max_frames = (MAX_ANIMATED_BYTES / frame_bytes).clamp(1, MAX_ANIMATED_FRAMES);
    let keep = count.min(max_frames);
    let mut frames = Vec::with_capacity(keep);
    for slot in 0..keep {
        let src_index = if keep == 1 { 0 } else { slot * count / keep };
        if let Some(frame) = resize_frame(&image, src_index, max_side) {
            frames.push(frame);
        }
    }
    if frames.is_empty() {
        return image;
    }
    Arc::new(RenderImage::new(frames))
}

fn scaled_dims(width: u32, height: u32, max_side: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest <= max_side || longest == 0 {
        return (width.max(1), height.max(1));
    }
    let scale = max_side as f64 / longest as f64;
    (
        ((width as f64 * scale).round() as u32).max(1),
        ((height as f64 * scale).round() as u32).max(1),
    )
}

fn resize_frame(image: &RenderImage, frame_index: usize, max_side: u32) -> Option<image::Frame> {
    let size = image.size(frame_index);
    let (width, height) = (size.width.0.max(0) as u32, size.height.0.max(0) as u32);
    let bytes = image.as_bytes(frame_index)?;
    let (target_w, target_h) = scaled_dims(width, height, max_side);
    let buffer = if (target_w, target_h) == (width, height) {
        image::RgbaImage::from_raw(width, height, bytes.to_vec())?
    } else {
        let pixels = image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(width, height, bytes)?;
        // BGRA is resampled channel by channel, so the order is kept.
        image::imageops::resize(
            &pixels,
            target_w,
            target_h,
            image::imageops::FilterType::Triangle,
        )
    };
    Some(image::Frame::from_parts(
        buffer,
        0,
        0,
        image.delay(frame_index),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(width: u32, height: u32) -> Arc<RenderImage> {
        Arc::new(RenderImage::new(vec![image::Frame::new(
            image::RgbaImage::from_pixel(width, height, image::Rgba([1, 2, 3, 255])),
        )]))
    }

    #[test]
    fn fit_shrinks_only_oversized_stills_and_keeps_the_aspect_ratio() {
        let small = solid(100, 50);
        assert!(Arc::ptr_eq(&fit(small.clone(), 128), &small));
        let large = fit(solid(1254, 627), 128);
        let size = large.size(0);
        assert_eq!((size.width.0, size.height.0), (128, 64));
        assert_eq!(&large.as_bytes(0).unwrap()[..4], &[1, 2, 3, 255]);
        assert_eq!(decoded_bytes(&large), 128 * 64 * 4);
    }

    #[gpui::test]
    fn eviction_past_the_budget_frees_the_least_recently_drawn(cx: &mut gpui::TestAppContext) {
        let image = 64 * 64 * 4;
        let cache = cx.update(|cx| BoundedImages::new(4096, 2 * image, cx));
        let view = cx.update(|cx| cx.new(|_| ()).entity_id());
        let request = |key: u64, cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                cache.update(cx, |cache, cx| {
                    cache.request(key, view, |_| async { Ok(solid(64, 64)) }, cx)
                })
            })
        };
        for key in 0..2 {
            assert!(request(key, cx).is_none());
            cx.run_until_parked();
            assert!(request(key, cx).is_some_and(|r| r.is_ok()));
        }
        // Age both past the redraw guard; key 0 was drawn longest ago.
        cache.update(cx, |cache, _| {
            for (key, entry) in &mut cache.entries {
                if let Entry::Ready { used, .. } = entry {
                    *used -= KEEP_RECENT * (5 - *key as u32);
                }
            }
        });
        assert!(request(2, cx).is_none());
        cx.run_until_parked();
        cache.update(cx, |cache, _| {
            assert_eq!(cache.bytes, 2 * image);
            assert!(!cache.entries.contains_key(&0));
            assert!(cache.entries.contains_key(&1) && cache.entries.contains_key(&2));
        });
    }

    #[gpui::test]
    fn over_budget_entries_inside_keep_recent_schedule_recheck_and_evict(
        cx: &mut gpui::TestAppContext,
    ) {
        let image = 64 * 64 * 4;
        let cache = cx.update(|cx| BoundedImages::new(4096, 2 * image, cx));
        let view = cx.update(|cx| cx.new(|_| ()).entity_id());
        // Load 3 images within the 2s redraw-guard window (150% of budget).
        for key in 0..3 {
            let _ = cx.update(|cx| {
                cache.update(cx, |cache, cx| {
                    cache.request(key, view, |_| async { Ok(solid(64, 64)) }, cx)
                })
            });
        }
        cx.run_until_parked();
        cache.update(cx, |cache, _| {
            assert_eq!(
                cache.bytes,
                3 * image,
                "recent images stay during KEEP_RECENT"
            );
            assert!(
                cache.recheck_task.is_some(),
                "over-budget cache must schedule a delayed recheck"
            );
            // Age entries past KEEP_RECENT so the scheduled timer evicts them.
            for (key, entry) in &mut cache.entries {
                if let Entry::Ready { used, .. } = entry {
                    *used -= KEEP_RECENT + Duration::from_secs(5 - *key);
                }
            }
        });
        cx.executor()
            .advance_clock(KEEP_RECENT + Duration::from_millis(100));
        cx.run_until_parked();
        cache.update(cx, |cache, _| {
            assert_eq!(cache.bytes, 2 * image);
            assert!(!cache.entries.contains_key(&0));
        });
    }

    #[gpui::test]
    fn idle_entries_expire_after_sixty_seconds_and_errors_are_bounded(
        cx: &mut gpui::TestAppContext,
    ) {
        let image = 64 * 64 * 4;
        let cache = cx.update(|cx| BoundedImages::new(4096, 10 * image, cx));
        let view = cx.update(|cx| cx.new(|_| ()).entity_id());
        let _ = cx.update(|cx| {
            cache.update(cx, |cache, cx| {
                cache.request(1, view, |_| async { Ok(solid(64, 64)) }, cx)
            })
        });
        cx.run_until_parked();
        cache.update(cx, |cache, _| {
            assert_eq!(cache.bytes, image);
            assert!(cache.recheck_task.is_some());
            if let Some(Entry::Ready { used, .. }) = cache.entries.get_mut(&1) {
                *used -= IDLE_EXPIRE + Duration::from_secs(1);
            }
        });
        cx.executor()
            .advance_clock(IDLE_EXPIRE + Duration::from_millis(100));
        cx.run_until_parked();
        cache.update(cx, |cache, _| {
            assert_eq!(cache.bytes, 0);
            assert!(cache.entries.is_empty());
        });

        // Failed entries are capped immediately and expire after ERROR_TTL.
        for key in 0..(MAX_FAILED_ENTRIES as u64 + 36) {
            let _ = cx.update(|cx| {
                cache.update(cx, |cache, cx| {
                    cache.request(
                        key,
                        view,
                        |_| async { Err(ImageCacheError::Asset("broken".into())) },
                        cx,
                    )
                })
            });
        }
        cx.run_until_parked();
        cache.update(cx, |cache, _| {
            assert!(cache.entries.len() <= MAX_FAILED_ENTRIES);
            for entry in cache.entries.values_mut() {
                if let Entry::Ready { used, .. } = entry {
                    *used -= ERROR_TTL + Duration::from_secs(1);
                }
            }
        });
        cx.executor()
            .advance_clock(ERROR_TTL + Duration::from_millis(100));
        cx.run_until_parked();
        cache.update(cx, |cache, _| {
            assert!(cache.entries.is_empty());
        });
    }

    #[gpui::test]
    fn encoded_resources_reject_the_first_byte_over_budget(cx: &mut gpui::TestAppContext) {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/image_memory.rs");
        let len = std::fs::metadata(&path).unwrap().len();
        cx.update(|cx| {
            let source = Resource::Path(path.into());
            let exact = gpui::block_on(ImageAssetLoader::load_bytes(source.clone(), cx, len));
            assert_eq!(exact.unwrap().len() as u64, len);
            let over = gpui::block_on(ImageAssetLoader::load_bytes(source, cx, len - 1));
            assert!(matches!(over, Err(ImageCacheError::Asset(_))));
        });
    }

    #[test]
    fn animated_decode_stops_reading_and_falls_back_to_the_first_frame() {
        let mut calls = 0;
        let frames = image::Frames::new(Box::new(std::iter::from_fn(|| {
            calls += 1;
            assert!(calls <= MAX_ANIMATED_FRAMES + 1);
            Some(Ok(image::Frame::new(image::RgbaImage::from_pixel(
                16,
                8,
                image::Rgba([1, 2, 3, 255]),
            ))))
        })));
        let image = decode_animation(frames, 8).unwrap();
        assert_eq!(calls, MAX_ANIMATED_FRAMES + 1);
        assert_eq!(image.frame_count(), 1);
        assert_eq!(decoded_bytes(&image), 8 * 4 * 4);
        assert_eq!(&image.as_bytes(0).unwrap()[..4], &[3, 2, 1, 255]);
    }

    #[test]
    fn gif_preview_keeps_small_animations_and_their_delays() {
        let mut bytes = Vec::new();
        let delay = image::Delay::from_numer_denom_ms(100, 1);
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut bytes);
            for color in [[255, 0, 0, 255], [0, 0, 255, 255]] {
                let pixels = image::RgbaImage::from_pixel(16, 8, image::Rgba(color));
                encoder
                    .encode_frame(image::Frame::from_parts(pixels, 0, 0, delay))
                    .unwrap();
            }
        }
        let permit = monocode_core::composer::acquire_decode_permit_blocking();
        let image = decode_raster(&bytes, 8, &permit).unwrap();
        assert_eq!(image.frame_count(), 2);
        assert_eq!(image.delay(1), delay);
        assert_eq!(decoded_bytes(&image), 2 * 8 * 4 * 4);
        assert_eq!(&image.as_bytes(0).unwrap()[..4], &[0, 0, 255, 255]);
    }

    #[test]
    fn fit_shrinks_and_caps_animated_images() {
        let frames: Vec<_> = (0..10)
            .map(|_| {
                image::Frame::new(image::RgbaImage::from_pixel(
                    512,
                    512,
                    image::Rgba([4, 5, 6, 255]),
                ))
            })
            .collect();
        let animated = Arc::new(RenderImage::new(frames));
        let shrunk = fit(animated, 128);
        assert_eq!(shrunk.frame_count(), 10);
        assert_eq!(shrunk.size(0).width.0, 128);
        assert!(decoded_bytes(&shrunk) <= MAX_ANIMATED_BYTES);

        // High-res animations that still exceed MAX_ANIMATED_BYTES cap frame count.
        let huge_frames: Vec<_> = (0..12)
            .map(|_| {
                image::Frame::new(image::RgbaImage::from_pixel(
                    1024,
                    1024,
                    image::Rgba([7, 8, 9, 255]),
                ))
            })
            .collect();
        let huge = Arc::new(RenderImage::new(huge_frames));
        let capped = fit(huge, 1024);
        assert!(capped.frame_count() <= 4);
        assert!(decoded_bytes(&capped) <= MAX_ANIMATED_BYTES);
    }

    #[gpui::test]
    fn visible_static_image_keeps_its_lease_while_offscreen_image_evicts(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{
            Bounds, IntoElement, Render, WindowBounds, WindowOptions, div, point, prelude::*, px,
            size,
        };

        struct StaticImageView {
            cache: Entity<BoundedImages>,
            visible_key: u64,
            show: bool,
            renders: usize,
        }
        impl Render for StaticImageView {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                self.renders += 1;
                let view = window.current_view();
                let image = self.show.then(|| {
                    self.cache
                        .update(cx, |cache, cx| {
                            cache.request(
                                self.visible_key,
                                view,
                                |_| async { Ok(solid(64, 64)) },
                                cx,
                            )
                        })
                        .and_then(Result::ok)
                });
                div().size(px(120.)).when_some(image.flatten(), |d, image| {
                    d.child(img(image).size(px(64.)))
                })
            }
        }

        let image_bytes = 64 * 64 * 4;
        // Budget smaller than a single image to verify visible entries do not
        // spin or evict even when over budget.
        let cache = cx.update(|cx| BoundedImages::new(4096, image_bytes / 2, cx));
        let offscreen_view = cx.update(|cx| cx.new(|_| ()).entity_id());
        let window = cx.update(|cx| {
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(0.), px(0.)),
                        size(px(200.), px(200.)),
                    ))),
                    ..Default::default()
                },
                |_, cx| {
                    cx.new(|_| StaticImageView {
                        cache: cache.clone(),
                        visible_key: 1,
                        show: true,
                        renders: 0,
                    })
                },
            )
            .unwrap()
        });
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.refresh().unwrap();
        visual.run_until_parked();
        visual.refresh().unwrap();
        visual.run_until_parked();

        // Load an off-screen image into the same cache.
        let _ = cx.update(|cx| {
            cache.update(cx, |cache, cx| {
                cache.request(2, offscreen_view, |_| async { Ok(solid(64, 64)) }, cx)
            })
        });
        cx.run_until_parked();

        // Trimming renews the lease for the currently painted frame.
        let last_painted = Instant::now() + IDLE_EXPIRE + Duration::from_secs(5);
        let renders_before = window.update(cx, |view, _, _| view.renders).unwrap();
        let next = cx.update(|cx| {
            cache.update(cx, |cache, cx| {
                cache.trim_at(last_painted, cx)
            })
        });
        cx.run_until_parked();

        // Visible image stayed cached without triggering a window redraw,
        // off-screen image was evicted, and recheck does not spin at KEEP_RECENT.
        cx.update(|cx| {
            let cache = cache.read(cx);
            assert!(cache.entries.contains_key(&1));
            assert!(!cache.entries.contains_key(&2));
        });
        assert_eq!(next, Some(IDLE_EXPIRE));
        assert_eq!(
            window.update(cx, |view, _, _| view.renders).unwrap(),
            renders_before
        );

        // Once the view stops showing the image, trimming evicts it cleanly.
        window
            .update(cx, |view, _, cx| {
                view.show = false;
                cx.notify();
            })
            .unwrap();
        visual.refresh().unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            cache.update(cx, |cache, cx| {
                // Start the full idle interval at the last lease renewal.
                let _ = cache.trim_at(last_painted, cx);
                assert!(cache.entries.contains_key(&1));
                let _ = cache.trim_at(last_painted + IDLE_EXPIRE, cx);
                assert!(!cache.entries.contains_key(&1));
                assert_eq!(cache.bytes, 0);
            });
        });
    }

    #[gpui::test]
    fn repeated_hits_do_not_extend_failed_image_retry_deadline(cx: &mut gpui::TestAppContext) {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let cache = cx.update(|cx| BoundedImages::new(4096, 1024 * 1024, cx));
        let view = cx.update(|cx| cx.new(|_| ()).entity_id());
        let online = Arc::new(AtomicBool::new(false));
        let attempts = Arc::new(AtomicUsize::new(0));
        let load = |cx: &mut gpui::TestAppContext| {
            let online = online.clone();
            let attempts = attempts.clone();
            cx.update(|cx| {
                cache.update(cx, |cache, cx| {
                    cache.request(
                        7,
                        view,
                        move |_| async move {
                            attempts.fetch_add(1, Ordering::SeqCst);
                            if online.load(Ordering::SeqCst) {
                                Ok(solid(32, 32))
                            } else {
                                Err(ImageCacheError::Asset("offline".into()))
                            }
                        },
                        cx,
                    )
                })
            })
        };

        assert!(load(cx).is_none());
        cx.run_until_parked();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        let failed_at = cache.read_with(cx, |cache, _| match cache.entries.get(&7) {
            Some(Entry::Ready {
                result: Err(_),
                used,
                ..
            }) => *used,
            _ => panic!("expected cached failure"),
        });

        // Repeated views before ERROR_TTL must keep returning the cached error
        // without pushing `used` forward.
        std::thread::sleep(Duration::from_millis(5));
        assert!(load(cx).is_some_and(|r| r.is_err()));
        assert!(load(cx).is_some_and(|r| r.is_err()));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        cache.read_with(cx, |cache, _| match cache.entries.get(&7) {
            Some(Entry::Ready {
                result: Err(_),
                used,
                ..
            }) => assert_eq!(*used, failed_at),
            _ => panic!("expected cached failure"),
        });

        // Once the resource recovers and ERROR_TTL elapses, the next request
        // retries immediately even before the background trim timer runs.
        online.store(true, Ordering::SeqCst);
        cache.update(cx, |cache, _| {
            if let Some(Entry::Ready { used, .. }) = cache.entries.get_mut(&7) {
                *used -= ERROR_TTL + Duration::from_secs(1);
            }
        });
        assert!(load(cx).is_none());
        cx.run_until_parked();
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert!(load(cx).is_some_and(|r| r.is_ok()));
    }
}
