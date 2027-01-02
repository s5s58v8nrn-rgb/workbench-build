//! The vendored renderer's pacing and texture reuse. Its own crate's tests do
//! not run in CI, so the parts that need no GPU are covered here.
use gpui_apple::{
    present::{
        DrawableGate, PresentStats, RestartBackoff, UNSHOWN_FRAMES_RESET, UnshownAction,
        UnshownRecovery,
    },
    scratch::{SCRATCH_IDLE, ScratchAccount, ScratchPool, ScratchUse},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

/// Long enough for a loaded CI machine to run another thread.
const SOON: Duration = Duration::from_secs(10);

/// A layer whose `nextDrawable` blocks until a test frees a drawable.
fn starved_layer() -> (DrawableGate<u32>, mpsc::Sender<u32>, mpsc::Receiver<()>) {
    let (free, drawables) = mpsc::channel();
    let (woken, wakes) = mpsc::channel();
    let gate = DrawableGate::new(move || drawables.recv().ok());
    gate.set_waker(Arc::new(move || {
        let _ = woken.send(());
    }));
    (gate, free, wakes)
}

#[test]
fn a_free_drawable_is_handed_over_without_owing_a_frame() {
    let (gate, free, wakes) = starved_layer();
    free.send(1).unwrap();
    assert_eq!(gate.take(), None);
    wakes.recv_timeout(SOON).unwrap();
    assert_eq!(gate.take(), Some(1));
    assert!(!gate.owes_frame());
    assert!(wakes.try_recv().is_err());
}

#[test]
fn starved_frames_never_block_and_the_last_one_is_presented_once_a_drawable_frees() {
    let (gate, free, wakes) = starved_layer();
    let started = Instant::now();
    // A second's worth of frames while the compositor holds every drawable.
    for _ in 0..120 {
        assert_eq!(gate.take(), None);
    }
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "no frame may wait: took {:?}",
        started.elapsed()
    );
    assert!(gate.owes_frame());

    free.send(7).unwrap();
    wakes
        .recv_timeout(SOON)
        .expect("the owed frame is asked for again");
    assert_eq!(gate.take(), Some(7));
    assert!(!gate.owes_frame());
}

#[test]
fn a_resize_discards_drawables_of_the_old_size() {
    let (gate, free, wakes) = starved_layer();
    assert_eq!(gate.take(), None);
    free.send(1).unwrap();
    wakes.recv_timeout(SOON).unwrap();
    // Even a completed acquisition must be replaced without any more ticks.
    gate.invalidate();
    free.send(2).unwrap();
    wakes.recv_timeout(SOON).unwrap();
    assert_eq!(gate.take(), Some(2));
    assert!(!gate.owes_frame());
}

#[test]
fn a_layer_that_refuses_a_drawable_is_asked_again_for_the_owed_frame() {
    let (woken, wakes) = mpsc::channel();
    let mut refusals = 2;
    let gate = DrawableGate::new(move || {
        if refusals > 0 {
            refusals -= 1;
            None
        } else {
            Some(3)
        }
    });
    gate.set_waker(Arc::new(move || {
        let _ = woken.send(());
    }));
    // Nothing asks again after this one frame, as in an idle window.
    assert_eq!(gate.take(), None);
    wakes.recv_timeout(SOON).unwrap();
    assert_eq!(gate.take(), Some(3));
}

fn unshown(stats: &PresentStats, frames: u64) {
    for _ in 0..frames {
        stats.settle(stats.submit(), false, None);
    }
}

#[test]
fn unshown_frames_are_retried_with_growing_pauses() {
    let stats = PresentStats::default();
    let mut recovery = UnshownRecovery::default();
    let start = Instant::now();
    unshown(&stats, UNSHOWN_FRAMES_RESET - 1);
    assert_eq!(recovery.next_action(start, &stats, false, || true), None);
    unshown(&stats, 1);
    assert_eq!(
        recovery.next_action(start, &stats, false, || true),
        Some(UnshownAction::Resubmit)
    );
    // Ten minutes of 120Hz frames that all stay unshown.
    let mut attempts = 0;
    for frame in 1..72_000u32 {
        unshown(&stats, 1);
        let now = start + Duration::from_micros(8_333) * frame;
        if let Some(action) = recovery.next_action(now, &stats, false, || true) {
            assert_eq!(action, UnshownAction::Rebuild);
            attempts += 1;
        }
    }
    assert!(
        (10..=20).contains(&attempts),
        "{attempts} attempts in ten minutes"
    );

    stats.settle(stats.submit(), true, None);
    let now = start + Duration::from_secs(600);
    let recovered = recovery.recovered(now, &stats).unwrap();
    assert_eq!(recovered.after, Duration::from_secs(600));
    assert_eq!(recovered.attempts, attempts + 1);
    assert_eq!(recovery.recovered(now, &stats), None, "reported once");
}

#[test]
fn nothing_is_retried_while_nobody_can_see_the_window() {
    let stats = PresentStats::default();
    let mut recovery = UnshownRecovery::default();
    let start = Instant::now();
    for second in 0..600 {
        unshown(&stats, 120);
        let now = start + Duration::from_secs(second);
        assert_eq!(recovery.next_action(now, &stats, false, || false), None);
        assert!(!recovery.keeps_alive(now));
    }
    // Unlocked: the first attempt comes at once and starts from the gentlest.
    unshown(&stats, 1);
    let now = start + Duration::from_secs(601);
    assert_eq!(
        recovery.next_action(now, &stats, false, || true),
        Some(UnshownAction::Resubmit)
    );
}

#[test]
fn the_last_frame_before_a_window_goes_idle_is_not_lost() {
    let stats = PresentStats::default();
    let mut recovery = UnshownRecovery::default();
    let now = Instant::now();
    let frame = stats.submit();
    assert_eq!(
        recovery.next_action(now, &stats, true, || true),
        None,
        "still on its way"
    );
    let (tx, rx) = mpsc::channel();
    let wake: gpui_apple::present::FrameWaker = Arc::new(move || tx.send(()).unwrap());
    assert_eq!(stats.in_flight(), 1);
    stats.settle(frame, false, Some(&wake));
    rx.try_recv()
        .expect("late rejection must wake a parked window");
    assert_eq!(stats.in_flight(), 0);
    assert_eq!(
        recovery.next_action(now, &stats, false, || true),
        None,
        "a drawing window replaces it anyway"
    );
    assert_eq!(
        recovery.next_action(now, &stats, true, || true),
        Some(UnshownAction::Resubmit)
    );
}

#[test]
fn out_of_order_completions_preserve_only_the_latest_frame_debt() {
    let stats = PresentStats::default();
    let mut recovery = UnshownRecovery::default();
    let now = Instant::now();
    let older = stats.submit();
    let last = stats.submit();
    stats.settle(last, false, None);
    assert!(stats.last_frame_rejected());
    assert_eq!(stats.in_flight(), 1);
    assert_eq!(
        recovery.next_action(now, &stats, true, || true),
        Some(UnshownAction::Resubmit)
    );
    stats.settle(older, true, None);
    assert_eq!(recovery.recovered(now, &stats), None);
    assert!(stats.last_frame_rejected());
    let retry = stats.submit();
    let newest = stats.submit();
    stats.settle(newest, true, None);
    stats.settle(retry, false, None);
    assert!(!stats.last_frame_rejected());
    assert_eq!(stats.skipped_streak(), 0);
    assert_eq!(stats.in_flight(), 0);
    assert!(recovery.recovered(now, &stats).is_some());
}

#[test]
fn parked_rejection_is_retryable_after_the_link_keep_alive_ends() {
    let stats = PresentStats::default();
    let mut recovery = UnshownRecovery::default();
    let now = Instant::now();
    unshown(&stats, 1);
    assert_eq!(
        recovery.next_action(now, &stats, true, || true),
        Some(UnshownAction::Resubmit)
    );
    unshown(&stats, 1);
    assert_eq!(recovery.next_action(now, &stats, true, || true), None);
    let parked = now + Duration::from_secs(61);
    assert!(!recovery.keeps_alive(parked));
    assert!(stats.last_frame_rejected());
    assert_eq!(
        recovery.next_action(parked, &stats, true, || true),
        Some(UnshownAction::Rebuild)
    );
}

#[test]
fn a_display_link_that_cannot_start_is_retried_ever_less_often() {
    let mut backoff = RestartBackoff::default();
    let start = Instant::now();
    let attempts = (0..1200)
        .filter(|half_second| backoff.attempt(start + Duration::from_millis(500) * *half_second))
        .count();
    assert!(
        (8..=20).contains(&attempts),
        "{attempts} attempts in ten minutes"
    );

    // A covered window is left alone, then started the moment it is back.
    let now = start + Duration::from_secs(601);
    assert!(backoff.suspend());
    assert!(!backoff.suspend(), "reported once");
    assert!(backoff.attempt(now));
    assert!(!backoff.attempt(now));
    backoff.reset();
    assert_eq!(backoff.attempts(), 0);
}

#[test]
fn a_steady_picture_makes_no_textures() {
    let mut pool = ScratchPool::default();
    // Sidebar strips, transcript strips, tab labels, and two glass panels: the
    // mix that used to replace one shared texture several times a frame.
    let effects = [
        (ScratchUse::Copy, 480, 56),
        (ScratchUse::Copy, 480, 80),
        (ScratchUse::Copy, 1800, 64),
        (ScratchUse::Copy, 1800, 320),
        (ScratchUse::Copy, 211, 32),
        (ScratchUse::Copy, 187, 32),
        // Partially clipped horizontal and vertical fade markers.
        (ScratchUse::Copy, 5120, 1),
        (ScratchUse::Copy, 2, 2880),
        (ScratchUse::Blur, 1500, 300),
        (ScratchUse::Blur, 90, 90),
    ];
    let mut after_warming_up = 0;
    for frame in 0..122 {
        pool.begin_frame();
        for (usage, width, height) in effects {
            let lease = pool.acquire(usage, width, height, |width, height| (width, height));
            let (first, second) = *pool.textures(lease).0;
            assert!(first >= width && second >= height);
            pool.release(lease);
        }
        if frame == 1 {
            after_warming_up = pool.created();
        }
    }
    assert_eq!(pool.created(), after_warming_up);
}

#[test]
fn groups_open_at_once_get_textures_of_their_own() {
    let mut pool = ScratchPool::default();
    pool.begin_frame();
    let make = |width, height| (width, height);
    let outer = pool.acquire(ScratchUse::Copy, 200, 200, make);
    let inner = pool.acquire(ScratchUse::Copy, 100, 100, make);
    assert_ne!(outer, inner);
    pool.release(inner);
    assert_eq!(pool.acquire(ScratchUse::Copy, 50, 50, make), inner);
    // A blur reads its texture's edges, so a larger one will not do.
    pool.release(inner);
    let blur = pool.acquire(ScratchUse::Blur, 100, 100, make);
    assert_eq!(*pool.textures(blur).0, (100, 100));
}

#[test]
fn a_live_resize_keeps_few_textures_and_idling_drops_them_all() {
    let mut pool = ScratchPool::default();
    for width in 0..300 {
        pool.begin_frame();
        let lease = pool.acquire(ScratchUse::Blur, 1000 + width, 800, |_, _| ());
        pool.release(lease);
    }
    assert!(
        pool.bytes() <= 9 * 2 * 1300 * 800 * 4,
        "{} bytes",
        pool.bytes()
    );
    pool.release_idle(Instant::now());
    assert!(pool.bytes() > 0, "just used");
    pool.release_idle(Instant::now() + SCRATCH_IDLE);
    assert_eq!(pool.bytes(), 0);
}

#[test]
fn cancelling_an_owed_frame_stops_retrying_and_allows_a_fresh_take() {
    let (gate, free, wakes) = starved_layer();
    assert!(!gate.cancel_owed());
    assert_eq!(gate.take(), None);
    assert!(gate.owes_frame());
    assert!(gate.cancel_owed());
    assert!(!gate.owes_frame());

    assert_eq!(gate.take(), None);
    // If an old request was already running, its completion is discarded.
    free.send(9).unwrap();
    free.send(9).unwrap();
    wakes.recv_timeout(SOON).unwrap();
    assert_eq!(gate.take(), Some(9));
    assert!(!gate.owes_frame());
}

#[test]
fn scratch_account_sums_multiple_windows_and_subtracts_on_drop() {
    static TOTAL: AtomicU64 = AtomicU64::new(0);
    let mut first = ScratchAccount::new(&TOTAL);
    let mut second = ScratchAccount::new(&TOTAL);

    first.set(1_000);
    second.set(2_500);
    assert_eq!(TOTAL.load(Ordering::Relaxed), 3_500);

    first.set(400);
    assert_eq!(TOTAL.load(Ordering::Relaxed), 2_900);

    drop(second);
    assert_eq!(TOTAL.load(Ordering::Relaxed), 400);

    drop(first);
    assert_eq!(TOTAL.load(Ordering::Relaxed), 0);
}

#[test]
#[ignore = "Requires a Metal device; run explicitly on macOS"]
fn metal_steady_effects_create_zero_scratch_textures_and_merge_passes() {
    use gpui::{
        Bounds, ContentMask, Corners, DevicePixels, Edges, Hsla, Quad, ScaledPixels, Scene, black,
        point, size, transparent_black, white,
    };
    use gpui_apple::metal_renderer::{
        InstanceBufferPool, MetalRenderer, backdrop_blur_marker, edge_fade_marker,
    };

    let mut renderer = MetalRenderer::new_headless(Arc::new(parking_lot::Mutex::new(
        InstanceBufferPool::default(),
    )));
    let full = Bounds::new(
        point(ScaledPixels(0.), ScaledPixels(0.)),
        size(ScaledPixels(240.), ScaledPixels(160.)),
    );
    let quad = |order, bounds, background: Hsla, border_color| Quad {
        order,
        border_style: Default::default(),
        bounds,
        content_mask: ContentMask { bounds: full },
        background: background.into(),
        border_color,
        corner_radii: Corners::all(ScaledPixels(0.)),
        border_widths: Edges::default(),
    };
    let mut scene = Scene::default();
    scene.insert_primitive(quad(0, full, black(), Default::default()));
    let strips = [
        Bounds::new(
            point(ScaledPixels(0.), ScaledPixels(0.)),
            size(ScaledPixels(80.), ScaledPixels(24.)),
        ),
        Bounds::new(
            point(ScaledPixels(0.), ScaledPixels(120.)),
            size(ScaledPixels(200.), ScaledPixels(32.)),
        ),
        Bounds::new(
            point(ScaledPixels(100.), ScaledPixels(10.)),
            size(ScaledPixels(96.), ScaledPixels(16.)),
        ),
    ];
    for strip in strips {
        scene.insert_primitive(quad(1, strip, black(), edge_fade_marker(true, 12., 12.)));
    }
    scene.insert_primitive(quad(2, full, white(), Default::default()));
    for strip in strips {
        scene.insert_primitive(quad(3, strip, black(), edge_fade_marker(false, 12., 12.)));
    }
    scene.insert_primitive(quad(
        4,
        Bounds::new(
            point(ScaledPixels(16.), ScaledPixels(40.)),
            size(ScaledPixels(64.), ScaledPixels(32.)),
        ),
        transparent_black(),
        backdrop_blur_marker(4.),
    ));
    scene.insert_primitive(quad(
        5,
        Bounds::new(
            point(ScaledPixels(120.), ScaledPixels(40.)),
            size(ScaledPixels(80.), ScaledPixels(48.)),
        ),
        transparent_black(),
        backdrop_blur_marker(6.),
    ));
    scene.finish();

    let mut after_warmup = 0;
    for frame in 0..122 {
        renderer
            .render_scene_to_image(&scene, size(DevicePixels(240), DevicePixels(160)))
            .unwrap();
        if frame == 1 {
            after_warmup = renderer.scratch_textures_created();
        }
    }
    assert_eq!(renderer.scratch_textures_created(), after_warmup);
    // Disjoint edge fades share passes instead of opening one per marker.
    assert!(
        renderer.render_passes() <= 6,
        "unexpectedly many render passes: {}",
        renderer.render_passes()
    );
}

#[test]
#[ignore = "Requires a Metal device; run explicitly on macOS"]
fn metal_two_renderers_sum_scratch_bytes_and_drop_cleanly() {
    use gpui::{
        Bounds, ContentMask, Corners, DevicePixels, Edges, Quad, ScaledPixels, Scene, black, point,
        size, white,
    };
    use gpui_apple::metal_renderer::{
        InstanceBufferPool, MetalRenderer, edge_fade_marker, gpu_memory,
    };

    let base = gpu_memory().scratch;
    let make_scene = |w: f32, h: f32| {
        let full = Bounds::new(
            point(ScaledPixels(0.), ScaledPixels(0.)),
            size(ScaledPixels(w), ScaledPixels(h)),
        );
        let quad = |order, background, border_color| Quad {
            order,
            border_style: Default::default(),
            bounds: full,
            content_mask: ContentMask { bounds: full },
            background,
            border_color,
            corner_radii: Corners::all(ScaledPixels(0.)),
            border_widths: Edges::default(),
        };
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0, black().into(), Default::default()));
        scene.insert_primitive(quad(1, black().into(), edge_fade_marker(true, 8., 8.)));
        scene.insert_primitive(quad(2, white().into(), Default::default()));
        scene.insert_primitive(quad(3, black().into(), edge_fade_marker(false, 8., 8.)));
        scene.finish();
        scene
    };

    let mut first = MetalRenderer::new_headless(Arc::new(parking_lot::Mutex::new(
        InstanceBufferPool::default(),
    )));
    first
        .render_scene_to_image(
            &make_scene(64., 64.),
            size(DevicePixels(64), DevicePixels(64)),
        )
        .unwrap();
    let after_first = gpu_memory().scratch;
    assert!(after_first > base);

    let mut second = MetalRenderer::new_headless(Arc::new(parking_lot::Mutex::new(
        InstanceBufferPool::default(),
    )));
    second
        .render_scene_to_image(
            &make_scene(128., 64.),
            size(DevicePixels(128), DevicePixels(64)),
        )
        .unwrap();
    let after_both = gpu_memory().scratch;
    let first_share = after_first - base;
    let second_share = after_both - after_first;
    assert!(second_share > first_share);

    drop(first);
    assert_eq!(gpu_memory().scratch, base + second_share);
    drop(second);
    assert_eq!(gpu_memory().scratch, base);
}

#[gpui::test]
fn oversized_render_image_is_shrunk_and_paints_for_sixty_frames(cx: &mut gpui::TestAppContext) {
    use gpui::{
        DevicePixels, ImageSource, IntoElement, MAX_IMAGE_SIDE, RenderImage, img, point, px, size,
    };

    let frame = image::Frame::new(image::RgbaImage::from_pixel(
        100,
        20_000,
        image::Rgba([0x20, 0x40, 0x60, 0xff]),
    ));
    let image = Arc::new(RenderImage::new(vec![frame]));
    let shrunk = image.size(0);
    assert_eq!(shrunk.height, DevicePixels(MAX_IMAGE_SIDE as i32));
    assert_eq!(shrunk.width, DevicePixels(82));
    assert_eq!(&image.as_bytes(0).unwrap()[..4], &[0x20, 0x40, 0x60, 0xff]);

    let window = cx.add_empty_window();
    for _ in 0..60 {
        window.draw(point(px(0.), px(0.)), size(px(100.), px(200.)), |_, _| {
            img(ImageSource::Render(image.clone())).into_any_element()
        });
    }
    assert!(window.update(|window, _| window.has_image_atlas_entry(&image)));
}

#[test]
#[ignore = "Requires a Metal device; run explicitly on macOS"]
fn metal_atlas_rejects_oversized_tile_without_allocating_texture() {
    use gpui::{AtlasKey, DevicePixels, ImageId, PlatformAtlas, RenderImageParams, size};
    use gpui_apple::{
        metal_atlas::atlas_memory,
        metal_renderer::{InstanceBufferPool, MetalRenderer},
    };
    use std::borrow::Cow;

    let renderer = MetalRenderer::new_headless(Arc::new(parking_lot::Mutex::new(
        InstanceBufferPool::default(),
    )));
    let atlas = renderer.sprite_atlas();
    let pixels = vec![0u8; 16 * 20_000 * 4];
    let before = atlas_memory().textures;
    for frame in 0..60 {
        let key = AtlasKey::Image(RenderImageParams {
            image_id: ImageId(usize::MAX - frame),
            frame_index: 0,
        });
        let result = atlas.get_or_insert_with(key, &mut || {
            Ok(Some((
                size(DevicePixels(16), DevicePixels(20_000)),
                Cow::Borrowed(&pixels),
            )))
        });
        assert!(result.is_err());
    }
    assert_eq!(atlas_memory().textures, before);
}

#[test]
#[ignore = "Requires a Metal device; run explicitly on macOS"]
fn metal_long_screenshot_uses_one_exact_texture_for_sixty_frames() {
    use gpui::{AtlasKey, PlatformAtlas, RenderImage, RenderImageParams};
    use gpui_apple::{
        metal_atlas::atlas_memory,
        metal_renderer::{InstanceBufferPool, MetalRenderer},
    };
    use std::borrow::Cow;

    let renderer = MetalRenderer::new_headless(Arc::new(parking_lot::Mutex::new(
        InstanceBufferPool::default(),
    )));
    let atlas = renderer.sprite_atlas();
    let image = RenderImage::new(vec![image::Frame::new(image::RgbaImage::new(100, 20_000))]);
    let key = AtlasKey::Image(RenderImageParams {
        image_id: image.id,
        frame_index: 0,
    });
    let before = atlas_memory();
    let mut uploads = 0;
    for _ in 0..60 {
        let tile = atlas
            .get_or_insert_with(key.clone(), &mut || {
                uploads += 1;
                Ok(Some((
                    image.size(0),
                    Cow::Borrowed(image.as_bytes(0).unwrap()),
                )))
            })
            .unwrap()
            .unwrap();
        assert_eq!(tile.bounds.size, image.size(0));
    }
    assert_eq!(uploads, 1);
    assert_eq!(atlas_memory().textures, before.textures + 1);
    assert_eq!(
        atlas_memory().polychrome - before.polychrome,
        82 * 16_384 * 4
    );
    atlas.remove(&key);
    assert_eq!(atlas_memory().polychrome, before.polychrome);
}

#[test]
#[ignore = "Requires a Metal device; run explicitly on macOS"]
fn metal_narrow_edge_strips_match_full_pane_fade_pixels_with_less_scratch() {
    use gpui::{
        Bounds, ContentMask, Corners, DevicePixels, Edges, Quad, ScaledPixels, Scene, black, point,
        size, white,
    };
    use gpui_apple::metal_renderer::{
        InstanceBufferPool, MetalRenderer, edge_fade_marker, gpu_memory,
    };

    let full = Bounds::new(
        point(ScaledPixels(0.), ScaledPixels(0.)),
        size(ScaledPixels(200.), ScaledPixels(600.)),
    );
    let quad = |order, bounds, background, border_color| Quad {
        order,
        border_style: Default::default(),
        bounds,
        content_mask: ContentMask { bounds: full },
        background,
        border_color,
        corner_radii: Corners::all(ScaledPixels(0.)),
        border_widths: Edges::default(),
    };
    let build = |strips_only: bool| {
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0, full, black().into(), Default::default()));
        if strips_only {
            let top = Bounds::new(
                point(ScaledPixels(0.), ScaledPixels(0.)),
                size(ScaledPixels(200.), ScaledPixels(24.)),
            );
            let bottom = Bounds::new(
                point(ScaledPixels(0.), ScaledPixels(560.)),
                size(ScaledPixels(200.), ScaledPixels(40.)),
            );
            scene.insert_primitive(quad(
                1,
                top,
                black().into(),
                edge_fade_marker(true, 24., 0.),
            ));
            scene.insert_primitive(quad(
                1,
                bottom,
                black().into(),
                edge_fade_marker(true, 0., 40.),
            ));
            scene.insert_primitive(quad(2, full, white().into(), Default::default()));
            scene.insert_primitive(quad(
                3,
                top,
                black().into(),
                edge_fade_marker(false, 24., 0.),
            ));
            scene.insert_primitive(quad(
                3,
                bottom,
                black().into(),
                edge_fade_marker(false, 0., 40.),
            ));
        } else {
            scene.insert_primitive(quad(
                1,
                full,
                black().into(),
                edge_fade_marker(true, 24., 40.),
            ));
            scene.insert_primitive(quad(2, full, white().into(), Default::default()));
            scene.insert_primitive(quad(
                3,
                full,
                black().into(),
                edge_fade_marker(false, 24., 40.),
            ));
        }
        scene.finish();
        scene
    };

    let base = gpu_memory().scratch;
    let mut full_renderer = MetalRenderer::new_headless(Arc::new(parking_lot::Mutex::new(
        InstanceBufferPool::default(),
    )));
    let full_pixels = full_renderer
        .render_scene_to_image(&build(false), size(DevicePixels(200), DevicePixels(600)))
        .unwrap();
    let full_scratch = gpu_memory().scratch - base;
    drop(full_renderer);

    let mut strip_renderer = MetalRenderer::new_headless(Arc::new(parking_lot::Mutex::new(
        InstanceBufferPool::default(),
    )));
    let strip_pixels = strip_renderer
        .render_scene_to_image(&build(true), size(DevicePixels(200), DevicePixels(600)))
        .unwrap();
    let strip_scratch = gpu_memory().scratch - base;
    drop(strip_renderer);

    assert_eq!(full_pixels, strip_pixels);
    assert!(
        strip_scratch * 3 < full_scratch,
        "narrow strips ({strip_scratch}B) must use far less scratch than full pane ({full_scratch}B)"
    );
}
