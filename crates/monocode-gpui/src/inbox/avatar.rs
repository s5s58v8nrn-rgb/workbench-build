use super::*;
use gpui::{
    AnyElement, EntityId, Global, Image, ImageFormat, RenderImage, Task, WeakEntity, Window, div,
    img, prelude::*, px,
};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    sync::Arc,
};

const AVATAR_MAX_SIDE: u32 = 64;
const AVATAR_BUDGET_BYTES: usize = 4 << 20;
const KEEP_RECENT: Duration = Duration::from_secs(2);
const IDLE_EXPIRE: Duration = Duration::from_secs(60);
const ERROR_TTL: Duration = Duration::from_secs(30);
const MAX_FAILED_ENTRIES: usize = 64;

enum Entry {
    Loading {
        views: HashSet<EntityId>,
        _task: Task<()>,
    },
    Ready {
        result: Option<Arc<RenderImage>>,
        bytes: usize,
        used: Instant,
        views: HashSet<EntityId>,
    },
}

struct AvatarCache {
    budget: usize,
    bytes: usize,
    entries: HashMap<u64, Entry>,
    trim_deferred: bool,
    recheck_task: Option<Task<()>>,
    this: WeakEntity<Self>,
}

struct SharedAvatars(Entity<AvatarCache>);
impl Global for SharedAvatars {}

fn decoded_bytes(image: &RenderImage) -> usize {
    (0..image.frame_count())
        .map(|frame| {
            let size = image.size(frame);
            size.width.0.max(0) as usize * size.height.0.max(0) as usize * 4
        })
        .sum()
}

impl AvatarCache {
    fn new(budget: usize, cx: &mut App) -> Entity<Self> {
        cx.new(|cx| Self {
            budget,
            bytes: 0,
            entries: HashMap::new(),
            trim_deferred: false,
            recheck_task: None,
            this: cx.weak_entity(),
        })
    }

    fn shared(cx: &mut App) -> Entity<Self> {
        if let Some(shared) = cx.try_global::<SharedAvatars>() {
            return shared.0.clone();
        }
        let cache = Self::new(AVATAR_BUDGET_BYTES, cx);
        cx.set_global(SharedAvatars(cache.clone()));
        cache
    }

    fn request<F>(
        &mut self,
        key: u64,
        view: EntityId,
        load: impl FnOnce(&mut App) -> F,
        cx: &mut App,
    ) -> Option<Arc<RenderImage>>
    where
        F: Future<Output = Option<Arc<RenderImage>>> + Send + 'static,
    {
        let now = Instant::now();
        match self.entries.get_mut(&key) {
            Some(Entry::Ready {
                result,
                used,
                views,
                ..
            }) => {
                if result.is_none() {
                    if now.saturating_duration_since(*used) >= ERROR_TTL {
                        // Retry deadline passed: drop stale failure and reload now.
                        self.entries.remove(&key);
                    } else {
                        // Never extend a failure's retry deadline on repeated hits.
                        return None;
                    }
                } else {
                    *used = now;
                    views.insert(view);
                    return result.clone();
                }
            }
            Some(Entry::Loading { views, .. }) => {
                views.insert(view);
                return None;
            }
            None => {}
        }
        let load = load(cx);
        let work = cx.background_executor().spawn(async move {
            let _permit = monocode_core::composer::acquire_decode_permit().await;
            load.await
                .map(|image| crate::image_memory::fit(image, AVATAR_MAX_SIDE))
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

    fn finish(&mut self, key: u64, result: Option<Arc<RenderImage>>, cx: &mut Context<Self>) {
        let Some(Entry::Loading { views, .. }) = self.entries.remove(&key) else {
            return;
        };
        let bytes = result.as_deref().map_or(0, decoded_bytes);
        let is_err = result.is_none();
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

        for entry in self.entries.values_mut() {
            if let Entry::Ready {
                result: Some(image),
                used,
                ..
            } = entry
                && visible.contains(&image.id)
            {
                *used = now;
            }
        }

        let mut failed: Vec<(Instant, u64)> = self
            .entries
            .iter()
            .filter_map(|(&key, entry)| match entry {
                Entry::Ready {
                    result: None, used, ..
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

        let expired: Vec<u64> = self
            .entries
            .iter()
            .filter_map(|(&key, entry)| match entry {
                Entry::Ready {
                    result: Some(image),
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
                result: Some(image),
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

        if self.bytes > self.budget {
            let mut idle: Vec<(Instant, u64)> = self
                .entries
                .iter()
                .filter_map(|(&key, entry)| match entry {
                    Entry::Ready {
                        result: Some(image),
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
                    result: Some(image),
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

        let app: &mut App = cx;
        for view in affected_views {
            app.notify(view);
        }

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
                    Some(image) => {
                        if visible.contains(&image.id) {
                            consider(IDLE_EXPIRE);
                        } else if over_budget {
                            consider(KEEP_RECENT.saturating_sub(age));
                        } else {
                            consider(IDLE_EXPIRE.saturating_sub(age));
                        }
                    }
                    None => consider(ERROR_TTL.saturating_sub(age)),
                }
            }
        }
        next
    }
}

fn cached_avatar(url: &str, window: &mut Window, cx: &mut App) -> Option<Arc<RenderImage>> {
    let url = url.to_owned();
    let view = window.current_view();
    let key = gpui::hash(&("inbox-avatar", &url));
    AvatarCache::shared(cx).update(cx, |cache, cx| {
        cache.request(
            key,
            view,
            move |cx| {
                let renderer = cx.svg_renderer();
                async move {
                    let bytes = model::avatar_png(&url).ok()?;
                    Image::from_bytes(ImageFormat::Png, bytes)
                        .to_image_data(renderer)
                        .ok()
                }
            },
            cx,
        )
    })
}

pub(crate) fn image(
    provider: &str,
    name: &str,
    url: &str,
    side: f32,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let url = if url.trim().is_empty() && provider == "github" && !name.trim().is_empty() {
        format!("https://github.com/{}.png?size=64", name.trim())
    } else {
        url.trim().to_string()
    };
    let image = (!url.is_empty())
        .then(|| cached_avatar(&url, window, cx))
        .flatten();
    let initial = name
        .trim()
        .chars()
        .next()
        .unwrap_or('?')
        .to_uppercase()
        .to_string();
    if let Some(image) = image {
        img(image)
            .size(px(side))
            .rounded_full()
            .object_fit(gpui::ObjectFit::Cover)
            .into_any_element()
    } else {
        div()
            .size(px(side))
            .rounded_full()
            .bg(content(0.12))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px((side * 0.45).max(9.)))
            .text_color(content(0.55))
            .child(initial)
            .into_any_element()
    }
}

pub(super) fn person(
    provider: &str,
    name: &str,
    url: &str,
    side: f32,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let avatar = image(provider, name, url, side, window, cx);
    div()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(6.))
        .child(avatar)
        .child(div().min_w_0().truncate().child(name.to_string()))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(width: u32, height: u32) -> Arc<RenderImage> {
        Arc::new(RenderImage::new(vec![image::Frame::new(
            image::RgbaImage::from_pixel(width, height, image::Rgba([1, 2, 3, 255])),
        )]))
    }

    #[gpui::test]
    fn avatar_cache_shrinks_to_64px_and_enforces_4_mib_budget_across_300_urls(
        cx: &mut gpui::TestAppContext,
    ) {
        let cache = cx.update(|cx| AvatarCache::new(AVATAR_BUDGET_BYTES, cx));
        let view = cx.update(|cx| cx.new(|_| ()).entity_id());

        // Load 300 distinct 128x128 avatars. Shrinking to 64x64 makes each 16 KiB
        // (300 * 16 KiB = 4.8 MiB > 4 MiB budget).
        for i in 0..300u64 {
            let url = format!("https://example.invalid/avatar/{i}.png");
            let key = gpui::hash(&("inbox-avatar", &url));
            let _ = cx.update(|cx| {
                cache.update(cx, |cache, cx| {
                    cache.request(key, view, |_| async { Some(solid(128, 128)) }, cx)
                })
            });
        }
        cx.run_until_parked();

        // Every decoded avatar must be shrunk to at most 64x64, then advancing
        // past KEEP_RECENT trims total resident bytes to <= 4 MiB.
        cache.update(cx, |cache, cx| {
            for entry in cache.entries.values() {
                if let Entry::Ready {
                    result: Some(image),
                    ..
                } = entry
                {
                    let size = image.size(0);
                    assert!(size.width.0 <= AVATAR_MAX_SIDE as i32);
                    assert!(size.height.0 <= AVATAR_MAX_SIDE as i32);
                }
            }
            let _ = cache.trim_at(Instant::now() + KEEP_RECENT + Duration::from_secs(1), cx);
            assert!(
                cache.bytes <= AVATAR_BUDGET_BYTES,
                "avatar cache bytes {} exceeded 4 MiB budget {}",
                cache.bytes,
                AVATAR_BUDGET_BYTES
            );
            assert!(cache.entries.len() < 300);
        });
    }

    #[gpui::test]
    fn visible_avatar_is_not_evicted_while_offscreen_avatar_evicts(cx: &mut gpui::TestAppContext) {
        use gpui::{Bounds, IntoElement, Render, WindowBounds, WindowOptions, point, size};

        struct AvatarView {
            cache: Entity<AvatarCache>,
            show: bool,
            renders: usize,
        }
        impl Render for AvatarView {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                self.renders += 1;
                let view = window.current_view();
                let image = self.show.then(|| {
                    self.cache.update(cx, |cache, cx| {
                        cache.request(1, view, |_| async { Some(solid(64, 64)) }, cx)
                    })
                });
                div().size(px(80.)).when_some(image.flatten(), |d, image| {
                    d.child(img(image).size(px(32.)))
                })
            }
        }

        let cache = cx.update(|cx| AvatarCache::new(AVATAR_BUDGET_BYTES, cx));
        let offscreen_view = cx.update(|cx| cx.new(|_| ()).entity_id());
        let window = cx.update(|cx| {
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(0.), px(0.)),
                        size(px(120.), px(120.)),
                    ))),
                    ..Default::default()
                },
                |_, cx| {
                    cx.new(|_| AvatarView {
                        cache: cache.clone(),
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

        let _ = cx.update(|cx| {
            cache.update(cx, |cache, cx| {
                cache.request(2, offscreen_view, |_| async { Some(solid(64, 64)) }, cx)
            })
        });
        cx.run_until_parked();

        // Trimming renews the lease for the currently painted frame.
        let last_painted = Instant::now() + IDLE_EXPIRE + Duration::from_secs(5);
        let renders_before = window.update(cx, |view, _, _| view.renders).unwrap();
        cx.update(|cx| {
            cache.update(cx, |cache, cx| {
                let _ = cache.trim_at(last_painted, cx);
                assert!(cache.entries.contains_key(&1));
                assert!(!cache.entries.contains_key(&2));
            });
        });
        cx.run_until_parked();
        assert_eq!(
            window.update(cx, |view, _, _| view.renders).unwrap(),
            renders_before
        );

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
    fn repeated_hits_do_not_extend_failed_avatar_retry_deadline(cx: &mut gpui::TestAppContext) {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let cache = cx.update(|cx| AvatarCache::new(AVATAR_BUDGET_BYTES, cx));
        let view = cx.update(|cx| cx.new(|_| ()).entity_id());
        let online = Arc::new(AtomicBool::new(false));
        let attempts = Arc::new(AtomicUsize::new(0));
        let load = |cx: &mut gpui::TestAppContext| {
            let online = online.clone();
            let attempts = attempts.clone();
            cx.update(|cx| {
                cache.update(cx, |cache, cx| {
                    cache.request(
                        9,
                        view,
                        move |_| async move {
                            attempts.fetch_add(1, Ordering::SeqCst);
                            online.load(Ordering::SeqCst).then(|| solid(32, 32))
                        },
                        cx,
                    )
                })
            })
        };

        assert!(load(cx).is_none());
        cx.run_until_parked();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        let failed_at = cache.read_with(cx, |cache, _| match cache.entries.get(&9) {
            Some(Entry::Ready {
                result: None, used, ..
            }) => *used,
            _ => panic!("expected cached failure"),
        });

        std::thread::sleep(Duration::from_millis(5));
        assert!(load(cx).is_none());
        assert!(load(cx).is_none());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        cache.read_with(cx, |cache, _| match cache.entries.get(&9) {
            Some(Entry::Ready {
                result: None, used, ..
            }) => assert_eq!(*used, failed_at),
            _ => panic!("expected cached failure"),
        });

        online.store(true, Ordering::SeqCst);
        cache.update(cx, |cache, _| {
            if let Some(Entry::Ready { used, .. }) = cache.entries.get_mut(&9) {
                *used -= ERROR_TTL + Duration::from_secs(1);
            }
        });
        assert!(load(cx).is_none());
        cx.run_until_parked();
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert!(load(cx).is_some());
    }
}
