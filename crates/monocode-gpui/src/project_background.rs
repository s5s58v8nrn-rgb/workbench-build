//! Prepare the React worker's texture once. Cover cropping, corner clipping and
//! view-relative masks happen while painting, including during live resize.
use crate::popover::AnchorSlot;
use gpui::{
    App, Asset, Bounds, Context, EntityId, ObjectFit, RenderImage, Role, Task, WeakEntity, Window,
    canvas, div, img, prelude::*, px,
};
#[cfg(any(target_os = "macos", test))]
use gpui::{Corners, Pixels};
#[cfg(target_os = "macos")]
use monocode_core::project_appearance::background_texture;
use monocode_core::project_appearance::{Background, Effect, read_image};
use std::{
    collections::{HashMap, HashSet},
    hash::{Hash, Hasher},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

const FADE: Duration = Duration::from_millis(240);
/// Keep recently released ready textures briefly so closing/reopening a tab or
/// toggling effects in settings reuses the prepared texture without a flash,
/// then drop them from GPUI's asset cache and sprite atlas.
const RELEASE_GRACE: Duration = Duration::from_secs(2);
/// Maximum unreferenced ready textures kept during [`RELEASE_GRACE`].
const MAX_WARM_IDLE: usize = 2;
/// Maximum distinct hidden-tab project backgrounds kept decoded while active.
const MAX_HIDDEN_BACKGROUNDS: usize = 2;

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    path: String,
    effect: Effect,
    #[cfg(not(target_os = "macos"))]
    empty: bool,
    #[cfg(not(target_os = "macos"))]
    preview: bool,
}

#[derive(Clone)]
struct TextureRequest {
    key: Key,
}
impl Hash for TextureRequest {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Imported images have content-addressed paths. Pixels and effects are
        // shared regardless of which tab asked first.
        self.key.hash(state);
    }
}
struct BackgroundTexture;
impl Asset for BackgroundTexture {
    type Source = TextureRequest;
    type Output = Result<Arc<RenderImage>, String>;

    fn load(
        request: TextureRequest,
        cx: &mut App,
    ) -> impl std::future::Future<Output = Self::Output> + Send + 'static {
        // The widest and tallest display at Retina scale; scaled display modes
        // draw windows at twice their logical size.
        let screen = cx
            .displays()
            .iter()
            .fold((0, 0), |(width, height), display| {
                let size = display.bounds().size;
                (
                    width.max((size.width.as_f32() * 2.).ceil() as u32),
                    height.max((size.height.as_f32() * 2.).ceil() as u32),
                )
            });
        prepare_texture(request, screen)
    }
}
/// The smallest size that still covers `screen` at full resolution, when the
/// artwork is larger. The view cover-crops it, so pixels past the screen are
/// never seen at native size; the GPU would only discard them while drawing.
fn covering_size(artwork: (u32, u32), screen: (u32, u32)) -> Option<(u32, u32)> {
    let (width, height) = artwork;
    if screen.0 == 0 || screen.1 == 0 || width == 0 || height == 0 {
        return None;
    }
    let scale = (screen.0 as f64 / width as f64).max(screen.1 as f64 / height as f64);
    (scale < 1.).then(|| {
        (
            ((width as f64 * scale).ceil() as u32).clamp(1, width),
            ((height as f64 * scale).ceil() as u32).clamp(1, height),
        )
    })
}
// Keep the UI-thread App out of the Send future run by the asset cache. The
// cache holds one finished sprite per effect: no decoded source, no PNG round
// trip, so each variant costs its pixels once in memory and once on the GPU.
async fn prepare_texture(
    request: TextureRequest,
    screen: (u32, u32),
) -> Result<Arc<RenderImage>, String> {
    let source = read_image(Path::new(&request.key.path))?;
    #[cfg(target_os = "macos")]
    let mut pixels = background_texture(source, request.key.effect);
    #[cfg(not(target_os = "macos"))]
    let mut pixels = {
        let pixels = monocode_core::project_appearance::software_background_texture(
            &source,
            request.key.effect,
            request.key.empty,
            request.key.preview,
        );
        drop(source);
        pixels
    };
    // Effects run at the artwork's resolution, as React's do; only the
    // finished texture is resampled.
    if let Some((width, height)) = covering_size(pixels.dimensions(), screen) {
        pixels = image::imageops::resize(
            &pixels,
            width,
            height,
            image::imageops::FilterType::Triangle,
        );
    }
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Ok(Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])))
}
#[derive(Default)]
struct BackgroundLeases {
    active: HashMap<Key, HashSet<EntityId>>,
    views: HashMap<EntityId, (WeakEntity<ProjectBackground>, u64)>,
    clock: u64,
    cap_deferred: bool,
    warm_idle: Vec<(Key, Instant)>,
    trim_task: Option<Task<()>>,
}
impl gpui::Global for BackgroundLeases {}

fn record_view(owner: EntityId, weak: WeakEntity<ProjectBackground>, cx: &mut App) {
    let leases = cx.default_global::<BackgroundLeases>();
    leases.clock = leases.clock.wrapping_add(1);
    let seq = leases.clock;
    leases.views.insert(owner, (weak, seq));
}

fn forget_view(owner: EntityId, cx: &mut App) {
    if cx.has_global::<BackgroundLeases>() {
        cx.global_mut::<BackgroundLeases>().views.remove(&owner);
    }
}

fn defer_enforce_hidden_cap(cx: &mut App) {
    let leases = cx.default_global::<BackgroundLeases>();
    if leases.cap_deferred {
        return;
    }
    leases.cap_deferred = true;
    cx.defer(|cx| enforce_hidden_cap(MAX_HIDDEN_BACKGROUNDS, cx));
}

fn enforce_hidden_cap(max_hidden: usize, cx: &mut App) {
    if !cx.has_global::<BackgroundLeases>() {
        return;
    }
    let visible = cx.painted_image_ids();
    let snapshot: Vec<(Key, Vec<(EntityId, WeakEntity<ProjectBackground>, u64)>)> = {
        let leases = cx.global_mut::<BackgroundLeases>();
        leases.cap_deferred = false;
        leases.views.retain(|_, (weak, _)| weak.upgrade().is_some());
        leases
            .active
            .iter()
            .map(|(key, owners)| {
                let items = owners
                    .iter()
                    .filter_map(|&id| {
                        leases
                            .views
                            .get(&id)
                            .map(|(weak, seq)| (id, weak.clone(), *seq))
                    })
                    .collect();
                (key.clone(), items)
            })
            .collect()
    };

    let mut hidden_keys: Vec<(u64, Key, Vec<(EntityId, WeakEntity<ProjectBackground>)>)> =
        Vec::new();
    for (key, owners) in snapshot {
        if owners.is_empty() {
            continue;
        }
        let mut any_visible_or_loading = false;
        let mut latest_seq = 0u64;
        let mut release_list = Vec::new();
        for (id, weak, seq) in owners {
            let Some(entity) = weak.upgrade() else {
                continue;
            };
            let bg = entity.read(cx);
            if bg.loading
                || bg
                    .image
                    .as_ref()
                    .is_some_and(|image| visible.contains(&image.id))
            {
                any_visible_or_loading = true;
                break;
            }
            latest_seq = latest_seq.max(seq);
            release_list.push((id, weak));
        }
        if !any_visible_or_loading && !release_list.is_empty() {
            hidden_keys.push((latest_seq, key, release_list));
        }
    }

    if hidden_keys.len() <= max_hidden {
        return;
    }
    hidden_keys.sort_by_key(|(seq, _, _)| *seq);
    let excess = hidden_keys.len() - max_hidden;
    for (_, key, owners) in hidden_keys.into_iter().take(excess) {
        for (id, weak) in owners {
            if let Some(entity) = weak.upgrade() {
                entity.update(cx, |bg, cx| {
                    if bg.key.as_ref() == Some(&key) {
                        bg.release_with_id(id, None, cx);
                    }
                });
            }
        }
        let still_active = cx.has_global::<BackgroundLeases>()
            && cx.global::<BackgroundLeases>().active.contains_key(&key);
        if !still_active {
            if cx.has_global::<BackgroundLeases>() {
                cx.global_mut::<BackgroundLeases>()
                    .warm_idle
                    .retain(|(idle_key, _)| idle_key != &key);
            }
            evict_key(key, None, cx);
        }
    }
}

fn evict_key(key: Key, window: Option<&mut Window>, cx: &mut App) {
    if let Some(Ok(image)) = cx.take_asset::<BackgroundTexture>(&TextureRequest { key }) {
        cx.drop_image(image, window);
    }
}

fn acquire_lease(key: &Key, owner: EntityId, cx: &mut App) {
    let leases = cx.default_global::<BackgroundLeases>();
    leases.active.entry(key.clone()).or_default().insert(owner);
    leases.warm_idle.retain(|(idle_key, _)| idle_key != key);
}

fn release_lease(
    key: Key,
    owner: EntityId,
    ready: bool,
    window: Option<&mut Window>,
    cx: &mut App,
) {
    let mut evict_now = Vec::new();
    let schedule_trim = {
        let leases = cx.default_global::<BackgroundLeases>();
        if let Some(owners) = leases.active.get_mut(&key) {
            owners.remove(&owner);
            if !owners.is_empty() {
                return;
            }
            leases.active.remove(&key);
        }
        if !ready {
            // Consumer left before the load finished: remove the pending (or
            // just-completed) asset immediately so it cannot leak unowned.
            leases.warm_idle.retain(|(idle_key, _)| idle_key != &key);
            evict_now.push(key);
            false
        } else {
            leases.warm_idle.retain(|(idle_key, _)| idle_key != &key);
            leases.warm_idle.push((key, Instant::now()));
            while leases.warm_idle.len() > MAX_WARM_IDLE {
                let (oldest, _) = leases.warm_idle.remove(0);
                evict_now.push(oldest);
            }
            leases.trim_task.is_none()
        }
    };
    let mut window = window;
    for evicted in evict_now {
        evict_key(evicted, window.as_deref_mut(), cx);
    }
    if schedule_trim {
        schedule_warm_trim(RELEASE_GRACE, cx);
    }
}

fn schedule_warm_trim(delay: Duration, cx: &mut App) {
    let delay = delay.max(Duration::from_millis(10));
    let task = cx.spawn(async move |cx| {
        cx.background_executor().timer(delay).await;
        cx.update(|cx| {
            flush_warm_idle(false, cx);
        });
    });
    cx.default_global::<BackgroundLeases>().trim_task = Some(task);
}

fn flush_warm_idle(force_all: bool, cx: &mut App) {
    let now = Instant::now();
    let (evict, next_delay) = {
        let leases = cx.default_global::<BackgroundLeases>();
        leases.trim_task = None;
        let mut evict = Vec::new();
        let mut kept = Vec::new();
        for (key, released_at) in leases.warm_idle.drain(..) {
            if leases.active.contains_key(&key) {
                continue;
            }
            if force_all || now.saturating_duration_since(released_at) >= RELEASE_GRACE {
                evict.push(key);
            } else {
                kept.push((key, released_at));
            }
        }
        let next_delay = kept
            .iter()
            .map(|(_, at)| RELEASE_GRACE.saturating_sub(now.saturating_duration_since(*at)))
            .min();
        leases.warm_idle = kept;
        (evict, next_delay)
    };
    for key in evict {
        evict_key(key, None, cx);
    }
    if let Some(delay) = next_delay {
        schedule_warm_trim(delay, cx);
    }
}

/// Immediately evict all hidden and unreferenced project background textures
/// while keeping backgrounds currently painted in open windows.
pub(crate) fn trim_idle(cx: &mut App) {
    if cx.has_global::<BackgroundLeases>() {
        enforce_hidden_cap(0, cx);
        flush_warm_idle(true, cx);
    }
}

#[derive(Default)]
pub(crate) struct ProjectBackground {
    preview: bool,
    settings: Option<Background>,
    empty: bool,
    clip: Option<AnchorSlot>,
    key: Option<Key>,
    image: Option<Arc<RenderImage>>,
    pub(crate) error: Option<String>,
    loading: bool,
    /// Set when the shell switches here from a tab drawing no background; the
    /// fade starts once the texture is ready, so a reload doesn't pop in.
    fade: Option<Instant>,
    _release: Option<gpui::Subscription>,
}
impl ProjectBackground {
    #[cfg(test)]
    pub(crate) fn prepared_image(&self) -> Option<Arc<RenderImage>> {
        self.image.clone()
    }
    pub(crate) fn preview() -> Self {
        Self {
            preview: true,
            ..Self::default()
        }
    }
    pub(crate) fn configure(
        &mut self,
        settings: Option<Background>,
        empty: bool,
        clip: Option<AnchorSlot>,
        cx: &mut Context<Self>,
    ) {
        let clip_changed = self.clip.is_some() != clip.is_some();
        self.clip = clip;
        if self.settings == settings && self.empty == empty && !clip_changed {
            return;
        }
        let owner = cx.entity_id();
        if self.settings.as_ref().map(|s| &s.path) != settings.as_ref().map(|s| &s.path)
            || settings.as_ref().is_none_or(|s| s.opacity(empty) <= 0.)
        {
            self.loading = false;
            self.release_with_id(owner, None, cx);
            self.error = None;
        }
        self.settings = settings;
        self.empty = empty;
        cx.notify();
    }
    /// Give back a texture no other view draws, using explicit consumer leases
    /// rather than fragile `Arc::strong_count` guesses.
    fn release_with_id(&mut self, owner: EntityId, window: Option<&mut Window>, cx: &mut App) {
        let Some(key) = self.key.take() else {
            self.image = None;
            self.loading = false;
            return;
        };
        let ready = self.image.take().is_some();
        self.loading = false;
        release_lease(key, owner, ready, window, cx);
    }
    pub(crate) fn fade_in(&mut self, cx: &mut Context<Self>) {
        if !cx.reduce_motion() {
            self.fade = Some(Instant::now());
            cx.notify();
        }
    }
    /// The fade's share of the configured opacity, 0 to 1.
    fn faded(&mut self, window: &mut Window) -> f32 {
        let Some(start) = self.fade else {
            return 1.;
        };
        if self.image.is_none() {
            self.fade = Some(Instant::now());
            return 0.;
        }
        let t = (start.elapsed().as_secs_f32() / FADE.as_secs_f32()).min(1.);
        if t >= 1. {
            self.fade = None;
        } else {
            window.request_animation_frame();
        }
        // Quadratic ease-out, as the tab strip's motion.
        1. - (1. - t) * (1. - t)
    }
    fn prepare(&mut self, key: Key, window: &mut Window, cx: &mut Context<Self>) {
        let owner = cx.entity_id();
        if self._release.is_none() {
            self._release = Some(cx.on_release(move |this, cx| {
                this.release_with_id(owner, None, cx);
                forget_view(owner, cx);
            }));
        }
        if self.key.as_ref() != Some(&key) {
            self.release_with_id(owner, Some(window), cx);
            acquire_lease(&key, owner, cx);
            self.key = Some(key.clone());
        }
        self.error = None;
        // GPUI shares pending jobs and completed textures across views. A warm
        // hit returns in this render, with the same Image ID and decoded asset.
        // Closing the first tab cannot cancel a load another tab is waiting on.
        match window.use_asset::<BackgroundTexture>(&TextureRequest { key }, cx) {
            Some(Ok(prepared)) => {
                self.image = Some(prepared);
                self.loading = false;
                defer_enforce_hidden_cap(cx);
            }
            Some(Err(error)) => {
                self.image = None;
                self.error = Some(error);
                self.loading = false;
            }
            None => self.loading = true,
        }
    }
    fn mask(&self, begin: bool, settings: &Background, opacity: f32) -> impl IntoElement {
        let clip = self.clip.clone();
        let preview = self.preview;
        let empty = self.empty;
        let haze = settings.effect == Effect::GradientBlur;
        canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                #[cfg(target_os = "macos")]
                window.paint_quad(
                    gpui::fill(bounds, gpui::black())
                        .corner_radii(corners(
                            bounds,
                            preview,
                            clip.as_ref().and_then(AnchorSlot::get),
                        ))
                        .border_widths(gpui::Edges {
                            left: px(1.),
                            ..Default::default()
                        })
                        .border_color(gpui_apple::metal_renderer::background_mask_marker(
                            begin, empty, haze, preview, opacity,
                        )),
                );
                #[cfg(not(target_os = "macos"))]
                if !begin {
                    // Other backends have an opaque chat surface. Reveal that
                    // surface with the same view-relative stops while it resizes.
                    use crate::theme::CHAT;
                    use monocode_core::project_appearance::background_fade;
                    let _ = (preview, &clip, opacity);
                    let height = bounds.size.height.as_f32().ceil() as usize;
                    for y in 0..height {
                        let mut color: gpui::Hsla = gpui::rgb(CHAT).into();
                        color.a =
                            1. - background_fade((y as f32 + 0.5) / height as f32, empty, haze);
                        window.paint_quad(gpui::fill(
                            Bounds::new(
                                gpui::point(bounds.left(), bounds.top() + px(y as f32)),
                                gpui::size(bounds.size.width, px(1.)),
                            ),
                            color,
                        ));
                    }
                }
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }
}

// Round only corners that meet the inset card's perimeter. Split headers,
// review panes and terminal docks retain their straight interior boundaries.
#[cfg(any(target_os = "macos", test))]
fn corners(bounds: Bounds<Pixels>, preview: bool, card: Option<Bounds<Pixels>>) -> Corners<Pixels> {
    if preview {
        return Corners::all(px(11.));
    }
    let Some(card) = card else {
        return Corners::default();
    };
    let near = |a: Pixels, b: Pixels| (a - b).abs() <= px(2.);
    let radius = px(9.)
        .min(bounds.size.width / 2.)
        .min(bounds.size.height / 2.);
    let left = near(bounds.left(), card.left());
    let right = near(bounds.right(), card.right());
    let top = near(bounds.top(), card.top());
    let bottom = near(bounds.bottom(), card.bottom());
    Corners {
        top_left: if top && left { radius } else { px(0.) },
        top_right: if top && right { radius } else { px(0.) },
        bottom_right: if bottom && right { radius } else { px(0.) },
        bottom_left: if bottom && left { radius } else { px(0.) },
    }
}
impl Render for ProjectBackground {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(settings) = self.settings.clone().filter(|s| s.opacity(self.empty) > 0.) else {
            self.release_with_id(cx.entity_id(), Some(window), cx);
            return div().into_any_element();
        };
        record_view(cx.entity_id(), cx.weak_entity(), cx);
        let key = Key {
            path: settings.path.clone(),
            effect: settings.effect,
            #[cfg(not(target_os = "macos"))]
            empty: settings.effect != Effect::GradientBlur || self.empty,
            #[cfg(not(target_os = "macos"))]
            preview: settings.effect == Effect::GradientBlur && self.preview,
        };
        if self.key.as_ref() != Some(&key) || self.loading {
            self.prepare(key, window, cx);
        }
        let opacity = settings.opacity(self.empty) * self.faded(window);
        div()
            .id("project-chat-background")
            .debug_selector(|| "project-chat-background".into())
            .role(Role::Image)
            .aria_label(crate::i18n::t("project_settings.bg_aria"))
            .absolute()
            .size_full()
            .overflow_hidden()
            .when_some(self.image.clone(), |d, image| {
                d.child(self.mask(true, &settings, opacity))
                    .child(img(image).size_full().object_fit(ObjectFit::Cover).when(
                        cfg!(not(target_os = "macos")),
                        |image| {
                            image.opacity(opacity).rounded(px(if self.preview {
                                11.
                            } else if self.clip.is_some() {
                                9.
                            } else {
                                0.
                            }))
                        },
                    ))
                    .child(self.mask(false, &settings, opacity))
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, point, size};

    #[test]
    fn textures_shrink_only_to_still_cover_the_largest_screen() {
        // A 13" MacBook Pro's default scaled mode draws at 2880×1800.
        assert_eq!(
            covering_size((3360, 2038), (2880, 1800)),
            Some((2968, 1800))
        );
        assert_eq!(
            covering_size((3266, 2324), (2880, 1800)),
            Some((2880, 2050))
        );
        assert_eq!(covering_size((2048, 1242), (2880, 1800)), None);
        assert_eq!(covering_size((3360, 2038), (0, 0)), None);
    }
    #[test]
    fn artwork_rounds_only_the_corners_on_the_card_perimeter() {
        let card = Bounds::new(point(px(20.), px(40.)), size(px(800.), px(600.)));
        let inset = Bounds::new(point(px(21.), px(41.)), size(px(798.), px(598.)));
        assert_eq!(corners(inset, false, Some(card)), Corners::all(px(9.)));
        let beside_review = Bounds::new(inset.origin, size(px(400.), inset.size.height));
        let rounded = corners(beside_review, false, Some(card));
        assert_eq!(rounded.top_left, px(9.));
        assert_eq!(rounded.bottom_left, px(9.));
        assert_eq!(rounded.top_right, px(0.));
        let below_header = Bounds::new(point(px(21.), px(70.)), size(px(798.), px(569.)));
        assert_eq!(corners(below_header, false, Some(card)).top_left, px(0.));
        assert_eq!(corners(inset, false, None), Corners::default());
        assert_eq!(corners(inset, true, None), Corners::all(px(11.)));
    }

    #[gpui::test]
    fn new_views_share_pending_artwork_and_draw_warm_images_on_the_first_frame(
        cx: &mut TestAppContext,
    ) {
        struct Surface(Vec<gpui::Entity<ProjectBackground>>);
        impl Render for Surface {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .relative()
                    .size_full()
                    .children(self.0.iter().cloned())
            }
        }
        let settings = Background {
            path: concat!(env!("CARGO_MANIFEST_DIR"), "/assets/monocode.png").into(),
            effect: Effect::Dither,
            ..Default::default()
        };
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    Surface(
                        (0..2)
                            .map(|_| {
                                cx.new(|_| ProjectBackground {
                                    settings: Some(settings.clone()),
                                    empty: true,
                                    ..Default::default()
                                })
                            })
                            .collect(),
                    )
                })
            })
            .unwrap()
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        let image = window
            .update(cx, |surface, _, cx| {
                let first = surface.0[0].read(cx).image.as_ref().unwrap();
                let second = surface.0[1].read(cx).image.as_ref().unwrap();
                assert!(
                    Arc::ptr_eq(first, second),
                    "concurrent views must share a single preparation job"
                );
                first.clone()
            })
            .unwrap();
        let warm = window
            .update(cx, |surface, _, cx| {
                // Drop the original views, as Close All does before its new tab
                // appears. The application's prepared artwork remains available.
                surface.0.clear();
                let warm = cx.new(|_| ProjectBackground {
                    preview: true,
                    settings: Some(Background {
                        empty_opacity: 0.24,
                        ..settings.clone()
                    }),
                    empty: true,
                    ..Default::default()
                });
                surface.0.push(warm.clone());
                cx.notify();
                warm
            })
            .unwrap();
        // Draw exactly once without giving a new worker a chance to finish.
        cx.update_window(window.into(), |_, window, cx| {
            window.simulate_next_frame(cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        warm.read_with(cx, |background, _| {
            assert!(!background.loading);
            assert!(Arc::ptr_eq(background.image.as_ref().unwrap(), &image));
        });
        warm.update(cx, |background, cx| {
            background.configure(
                Some(Background {
                    effect: Effect::None,
                    ..settings.clone()
                }),
                true,
                None,
                cx,
            );
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        warm.read_with(cx, |background, _| {
            assert!(
                !Arc::ptr_eq(background.image.as_ref().unwrap(), &image),
                "different effects need different textures"
            );
        });
        warm.update(cx, |background, cx| {
            background.configure(Some(settings), true, None, cx)
        });
        cx.update_window(window.into(), |_, window, cx| {
            window.simulate_next_frame(cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        warm.read_with(cx, |background, _| {
            assert!(!background.loading);
            assert!(
                Arc::ptr_eq(background.image.as_ref().unwrap(), &image),
                "returning to an effect reuses its prepared texture immediately"
            );
        });
    }

    #[gpui::test]
    fn live_resize_and_opacity_reuse_the_texture_without_a_background_job(cx: &mut TestAppContext) {
        struct Surface(gpui::Entity<ProjectBackground>);
        impl Render for Surface {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().relative().size_full().child(self.0.clone())
            }
        }
        let image = Arc::new(RenderImage::new(vec![image::Frame::new(
            image::RgbaImage::new(4, 4),
        )]));
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    Surface(cx.new(|_| ProjectBackground {
                        preview: true,
                        settings: Some(Background {
                            path: "prepared-artwork".into(),
                            effect: Effect::Dither,
                            ..Default::default()
                        }),
                        empty: true,
                        key: Some(Key {
                            path: "prepared-artwork".into(),
                            effect: Effect::Dither,
                            #[cfg(not(target_os = "macos"))]
                            empty: true,
                            #[cfg(not(target_os = "macos"))]
                            preview: false,
                        }),
                        image: Some(image.clone()),
                        ..Default::default()
                    }))
                })
            })
            .unwrap()
        });
        for dimensions in [size(px(640.), px(900.)), size(px(1400.), px(650.))] {
            cx.simulate_window_resize(window.into(), dimensions);
            cx.refresh().unwrap();
            window
                .update(cx, |surface, _window, cx| {
                    surface.0.update(cx, |background, cx| {
                        assert!(Arc::ptr_eq(background.image.as_ref().unwrap(), &image));
                        assert!(
                            !background.loading,
                            "resize must not schedule image processing"
                        );
                        #[cfg(target_os = "macos")]
                        {
                            let marker = gpui_apple::metal_renderer::background_mask_marker(
                                false, true, false, true, 0.24,
                            );
                            let quads = _window.painted_quads();
                            let mask = quads
                                .iter()
                                .find(|q| q.border_color == marker)
                                .unwrap_or_else(|| {
                                    panic!(
                                        "missing background mask in {} painted quads: {:?}",
                                        quads.len(),
                                        quads
                                            .iter()
                                            .map(|q| (q.bounds, q.border_color))
                                            .collect::<Vec<_>>()
                                    )
                                });
                            assert_eq!(
                                mask.bounds.origin,
                                gpui::point(gpui::ScaledPixels(0.), gpui::ScaledPixels(0.))
                            );
                            assert_eq!(
                                mask.bounds.size.width.0,
                                dimensions.width.as_f32() * _window.scale_factor()
                            );
                            assert_eq!(
                                mask.bounds.size.height.0,
                                dimensions.height.as_f32() * _window.scale_factor()
                            );
                            assert_eq!(mask.corner_radii.top_left.0, 11. * _window.scale_factor());
                        }
                        let mut settings = background.settings.clone().unwrap();
                        settings.empty_opacity = 0.24;
                        settings.session_opacity = 0.33;
                        background.configure(Some(settings), true, None, cx);
                    })
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn switching_and_closing_while_loading_cleans_up_pending_assets(cx: &mut TestAppContext) {
        struct Surface(Option<gpui::Entity<ProjectBackground>>);
        impl Render for Surface {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().relative().size_full().children(self.0.clone())
            }
        }
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| Surface(Some(cx.new(|_| ProjectBackground::default()))))
            })
            .unwrap()
        });
        let mut keys = Vec::new();
        for index in 0..50 {
            let path = format!("/nonexistent/bg-{index}.png");
            let key = Key {
                path: path.clone(),
                effect: Effect::None,
                #[cfg(not(target_os = "macos"))]
                empty: true,
                #[cfg(not(target_os = "macos"))]
                preview: false,
            };
            keys.push(key);
            window
                .update(cx, |surface, _, cx| {
                    surface.0.as_ref().unwrap().update(cx, |bg, cx| {
                        bg.configure(
                            Some(Background {
                                path,
                                effect: Effect::None,
                                ..Default::default()
                            }),
                            true,
                            None,
                            cx,
                        );
                    });
                })
                .unwrap();
            // Draw one frame so `prepare` starts the load, without waiting for it to finish.
            cx.update_window(window.into(), |_, window, cx| {
                window.simulate_next_frame(cx);
                window.draw(cx).clear(cx);
            })
            .unwrap();
        }
        // Drop the view while the last key is still loading.
        window
            .update(cx, |surface, _, cx| {
                surface.0 = None;
                cx.notify();
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            for key in keys {
                assert!(
                    !cx.has_asset::<BackgroundTexture>(&TextureRequest { key }),
                    "pending or switched background asset leaked"
                );
            }
        });
    }

    #[gpui::test]
    fn shared_background_evicts_after_last_consumer_even_with_extra_arc_and_zero_opacity(
        cx: &mut TestAppContext,
    ) {
        use monocode_core::project_appearance::Scope;

        struct Surface(Vec<gpui::Entity<ProjectBackground>>);
        impl Render for Surface {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .relative()
                    .size_full()
                    .children(self.0.iter().cloned())
            }
        }
        let settings = Background {
            path: concat!(env!("CARGO_MANIFEST_DIR"), "/assets/monocode.png").into(),
            effect: Effect::None,
            scope: Scope::Empty,
            ..Default::default()
        };
        let key = Key {
            path: settings.path.clone(),
            effect: Effect::None,
            #[cfg(not(target_os = "macos"))]
            empty: true,
            #[cfg(not(target_os = "macos"))]
            preview: false,
        };
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    Surface(
                        (0..2)
                            .map(|_| {
                                cx.new(|_| ProjectBackground {
                                    settings: Some(settings.clone()),
                                    empty: true,
                                    ..Default::default()
                                })
                            })
                            .collect(),
                    )
                })
            })
            .unwrap()
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();

        // Hold an extra Arc clone (simulating a cached Scene frame) so
        // `Arc::strong_count(&image) >= 3`.
        let extra_ref = window
            .update(cx, |surface, _, cx| {
                surface.0[0].read(cx).image.clone().unwrap()
            })
            .unwrap();
        assert!(Arc::strong_count(&extra_ref) >= 3);

        // Close first consumer: second still holds a lease, so texture stays.
        window
            .update(cx, |surface, _, cx| {
                surface.0.pop();
                cx.notify();
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(cx.has_asset::<BackgroundTexture>(&TextureRequest { key: key.clone() }));
        });

        // Second consumer switches to non-empty where Scope::Empty has opacity 0:
        // texture must be released immediately and evicted after RELEASE_GRACE
        // despite `extra_ref` keeping `strong_count > 2`.
        window
            .update(cx, |surface, _, cx| {
                surface.0[0].update(cx, |bg, cx| {
                    bg.configure(Some(settings.clone()), false, None, cx);
                });
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        window
            .update(cx, |surface, _, cx| {
                assert!(surface.0[0].read(cx).image.is_none());
            })
            .unwrap();
        cx.update(|cx| {
            let leases = cx.default_global::<BackgroundLeases>();
            for (_, at) in &mut leases.warm_idle {
                *at -= RELEASE_GRACE + Duration::from_secs(1);
            }
        });
        cx.executor()
            .advance_clock(RELEASE_GRACE + Duration::from_millis(100));
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(
                !cx.has_asset::<BackgroundTexture>(&TextureRequest { key }),
                "unreferenced background must be evicted even with an extra Arc clone"
            );
        });
        drop(extra_ref);
    }

    #[gpui::test]
    fn hidden_tabs_evict_excess_backgrounds_and_idle_trim_releases_all_hidden(
        cx: &mut TestAppContext,
    ) {
        struct TempDir(std::path::PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        struct TabHost {
            tabs: Vec<gpui::Entity<ProjectBackground>>,
            active: Option<usize>,
        }
        impl Render for TabHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().relative().size_full().when_some(
                    self.active.and_then(|ix| self.tabs.get(ix).cloned()),
                    |d, bg| d.child(bg),
                )
            }
        }

        let dir = TempDir(
            std::env::temp_dir().join(format!("monocode-project-bg-p3-03-{}", std::process::id())),
        );
        let _ = std::fs::remove_dir_all(&dir.0);
        std::fs::create_dir_all(&dir.0).unwrap();

        let mut keys = Vec::new();
        let mut backgrounds = Vec::new();
        for i in 0..4usize {
            let path = dir.0.join(format!("bg-{i}.png"));
            let pixels =
                image::RgbaImage::from_pixel(16, 16, image::Rgba([(i * 50) as u8, 80, 140, 255]));
            pixels.save(&path).unwrap();
            let path_str = path.to_string_lossy().into_owned();
            keys.push(Key {
                path: path_str.clone(),
                effect: Effect::None,
                #[cfg(not(target_os = "macos"))]
                empty: true,
                #[cfg(not(target_os = "macos"))]
                preview: false,
            });
            backgrounds.push(Background {
                path: path_str,
                effect: Effect::None,
                ..Default::default()
            });
        }

        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| TabHost {
                    tabs: backgrounds
                        .iter()
                        .map(|settings| {
                            cx.new(|_| ProjectBackground {
                                settings: Some(settings.clone()),
                                empty: true,
                                ..Default::default()
                            })
                        })
                        .collect(),
                    active: Some(0),
                })
            })
            .unwrap()
        });

        // Visit tabs 0, 1, 2, 3 in sequence while keeping all four entities alive.
        for ix in 0..4 {
            window
                .update(cx, |host, _, cx| {
                    host.active = Some(ix);
                    cx.notify();
                })
                .unwrap();
            cx.refresh().unwrap();
            cx.run_until_parked();
            cx.refresh().unwrap();
            cx.run_until_parked();
        }

        // Tab 3 is visible; tabs 0, 1, 2 are hidden. Only MAX_HIDDEN_BACKGROUNDS (2)
        // hidden backgrounds may stay decoded, so oldest hidden tab 0 was evicted.
        window
            .update(cx, |host, _, cx| {
                assert!(host.tabs[3].read(cx).image.is_some());
                assert!(host.tabs[0].read(cx).image.is_none());
                let hidden_loaded = (0..3)
                    .filter(|&ix| host.tabs[ix].read(cx).image.is_some())
                    .count();
                assert!(hidden_loaded <= MAX_HIDDEN_BACKGROUNDS);
            })
            .unwrap();
        cx.update(|cx| {
            assert!(!cx.has_asset::<BackgroundTexture>(&TextureRequest {
                key: keys[0].clone(),
            }));
            assert!(cx.has_asset::<BackgroundTexture>(&TextureRequest {
                key: keys[3].clone(),
            }));
        });

        // Idle trim keeps the visible tab 3 background and evicts all hidden tabs.
        cx.update(trim_idle);
        window
            .update(cx, |host, _, cx| {
                assert!(host.tabs[3].read(cx).image.is_some());
                for ix in 0..3 {
                    assert!(host.tabs[ix].read(cx).image.is_none());
                }
            })
            .unwrap();

        // Switching to a page without a project background (e.g. Notes) and
        // trimming idle releases the last background too.
        window
            .update(cx, |host, _, cx| {
                host.active = None;
                cx.notify();
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.update(trim_idle);
        window
            .update(cx, |host, _, cx| {
                for ix in 0..4 {
                    assert!(host.tabs[ix].read(cx).image.is_none());
                }
            })
            .unwrap();
        cx.update(|cx| {
            for key in &keys {
                assert!(!cx.has_asset::<BackgroundTexture>(&TextureRequest { key: key.clone() }));
            }
        });

        // Switching back to tab 0 reloads its background cleanly.
        window
            .update(cx, |host, _, cx| {
                host.active = Some(0);
                cx.notify();
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        window
            .update(cx, |host, _, cx| {
                assert!(host.tabs[0].read(cx).image.is_some());
            })
            .unwrap();
    }
}
