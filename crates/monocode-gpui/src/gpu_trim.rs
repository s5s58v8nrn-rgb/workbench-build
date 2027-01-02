//! Gives GPU memory back once the app goes quiet. Sprite atlases keep every
//! glyph, icon and image any frame drew, and renderers keep the buffers of
//! their busiest frame, so without this the footprint only ever grows.
//! Trimming clears them and redraws once; only what is on screen comes back.
use gpui::App;
use std::{
    cell::Cell,
    future::Future,
    pin::pin,
    rc::Rc,
    sync::OnceLock,
    task::Poll,
    time::{Duration, Instant},
};

/// How long every window has to be in the background first.
const BACKGROUND_AFTER: Duration = Duration::from_secs(10);
/// How long an active window has to go without input or streaming first.
const QUIET_AFTER: Duration = Duration::from_secs(120);
/// How long the app has to be in the background, or go without input, before
/// hidden conversations give up their histories.
const RELEASE_AFTER: Duration = Duration::from_secs(60);
/// Recheck spare renderer memory after a long idle period.
const AGAIN_AFTER: Duration = Duration::from_secs(300);

thread_local! {
    static LAST_STREAM: Cell<Option<Instant>> = const { Cell::new(None) };
}

pub(crate) fn note_stream_activity() {
    LAST_STREAM.set(Some(Instant::now()));
}

// New activity can only postpone the deadline. Read it on waking instead
// of cancelling and rescheduling a timer for every scroll event or token.
fn latest_activity(since: Instant) -> Instant {
    latest_input(LAST_STREAM.get().unwrap_or(since).max(since))
}

fn latest_input(since: Instant) -> Instant {
    #[cfg(target_os = "macos")]
    let since = gpui_apple::metal_renderer::last_pointer_activity()
        .unwrap_or(since)
        .max(since);
    since
}

static WAKE: OnceLock<async_channel::Sender<()>> = OnceLock::new();

/// Wakes the trim scheduler when window activation or user activity changes.
pub(crate) fn notify_state_change() {
    if let Some(tx) = WAKE.get() {
        let _ = tx.try_send(());
    }
}

#[derive(Debug, PartialEq, Eq)]
enum TrimAction {
    TrimNow,
    Sleep(Duration),
}

fn next_action(
    now: Instant,
    inactive_since: Option<Instant>,
    activity: Instant,
    trimmed: Option<Instant>,
) -> TrimAction {
    match inactive_since {
        Some(since) => after(now, since.max(activity), BACKGROUND_AFTER, trimmed),
        None => after(now, activity, QUIET_AFTER, trimmed),
    }
}

/// Text streaming into a hidden conversation does not keep the others: only
/// the user does, by typing or by coming back.
fn next_release(
    now: Instant,
    inactive_since: Option<Instant>,
    used: Instant,
    released: Option<Instant>,
) -> TrimAction {
    let base = inactive_since.map_or(used, |since| since.max(used));
    after(now, base, RELEASE_AFTER, released)
}

fn after(now: Instant, base: Instant, quiet: Duration, trimmed: Option<Instant>) -> TrimAction {
    let target = match trimmed {
        // A window in the background can still be in view, with agents
        // drawing in it: it needs trimming again too.
        Some(at) if at >= base => (base + quiet).max(at + AGAIN_AFTER),
        _ => base + quiet,
    };
    match target.checked_duration_since(now) {
        Some(wait) if !wait.is_zero() => TrimAction::Sleep(wait),
        _ => TrimAction::TrimNow,
    }
}

fn should_full_trim(
    trimmed: Option<Instant>,
    activity: Instant,
    inactive_since: Option<Instant>,
) -> bool {
    trimmed.is_none_or(|at| at < activity.max(inactive_since.unwrap_or(activity)))
}

fn next_sleep(
    trim_wait: Duration,
    release: TrimAction,
    cache_expiry: Option<Duration>,
) -> Duration {
    let delay = match release {
        TrimAction::Sleep(release) => trim_wait.min(release),
        TrimAction::TrimNow => trim_wait,
    };
    match cache_expiry {
        Some(wait) => delay.min(wait.max(Duration::from_millis(10))),
        None => delay,
    }
}

async fn wait_or_wake(timer: impl Future<Output = ()>, wake: &async_channel::Receiver<()>) {
    let mut timer = pin!(timer);
    let mut recv = pin!(wake.recv());
    std::future::poll_fn(|cx| {
        if timer.as_mut().poll(cx).is_ready() || recv.as_mut().poll(cx).is_ready() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    while wake.try_recv().is_ok() {}
}

pub(crate) fn start(cx: &mut App) {
    crate::conversation::Conversation::watch_patch_gaps(cx);
    let typed = Rc::new(Cell::new(Instant::now()));
    let (tx, rx) = async_channel::bounded(1);
    let _ = WAKE.set(tx.clone());
    cx.observe_keystrokes({
        let typed = typed.clone();
        move |_, _, _| {
            typed.set(Instant::now());
            let _ = tx.try_send(());
        }
    })
    .detach();
    cx.spawn(async move |cx| {
        let mut activated = Instant::now();
        let mut inactive_since = None;
        let mut trimmed: Option<Instant> = None;
        let mut released: Option<Instant> = None;
        loop {
            let active = cx.update(crate::pulse::app_active);
            let now = Instant::now();
            if active {
                if inactive_since.take().is_some() {
                    activated = now;
                }
            } else {
                inactive_since.get_or_insert(now);
            }
            let used = latest_input(typed.get().max(activated));
            let release = next_release(now, inactive_since, used, released);
            if release == TrimAction::TrimNow {
                cx.update(release_histories);
                released = Some(now);
                continue;
            }
            let cache_expiry = cx.update(|cx| crate::transcript::next_idle_expiry(now, cx));
            if cache_expiry == Some(Duration::ZERO) {
                cx.update(trim_expired_caches);
                continue;
            }
            let activity = latest_activity(used);
            match next_action(now, inactive_since, activity, trimmed) {
                TrimAction::TrimNow => {
                    // An unchanged idle window has already rebuilt its atlas
                    // once. Repeated full clears only recreate the same tiles,
                    // while time-based cache expiry must still run.
                    if should_full_trim(trimmed, activity, inactive_since) {
                        cx.update(trim);
                    } else {
                        cx.update(trim_expired_caches);
                    }
                    trimmed = Some(now);
                }
                TrimAction::Sleep(delay) => {
                    let delay = next_sleep(delay, release, cache_expiry);
                    wait_or_wake(cx.background_executor().timer(delay), &rx).await;
                }
            }
        }
    })
    .detach();
}

fn release_histories(cx: &mut App) {
    for window in cx.windows() {
        if let Some(shell) = window.downcast::<crate::shell::Shell>() {
            let _ = shell.update(cx, |shell, _, cx| {
                shell.release_hidden_histories(cx);
                shell.tidy_store(cx);
            });
        }
    }
}

/// Reclaim time-expired caches without clearing sprite atlases on an unchanged
/// idle window.
fn trim_expired_caches(cx: &mut App) {
    crate::image_memory::trim_idle(cx);
    crate::project_background::trim_idle(cx);
    crate::review::trim_idle(cx);
    crate::transcript::trim_idle(cx);
}

fn trim(cx: &mut App) {
    #[cfg(target_os = "macos")]
    gpui_apple::metal_renderer::trim();
    trim_expired_caches(cx);
    cx.clear_sprite_atlases();
}

#[cfg(all(test, target_os = "macos"))]
mod renderer_tests;

#[cfg(test)]
mod tests {
    use gpui::{ImageSource, IntoElement, RenderImage, TestAppContext, img, point, px, size};
    use std::sync::Arc;

    #[gpui::test]
    fn trimming_empties_the_sprite_atlas(cx: &mut TestAppContext) {
        let frame = image::Frame::new(image::RgbaImage::from_pixel(1, 1, image::Rgba([0; 4])));
        let image = Arc::new(RenderImage::new(vec![frame]));
        let window = cx.add_empty_window();
        window.draw(point(px(0.), px(0.)), size(px(10.), px(10.)), |_, _| {
            img(ImageSource::Render(image.clone())).into_any_element()
        });
        assert!(window.update(|window, _| window.has_image_atlas_entry(&image)));

        let app: &TestAppContext = window;
        app.update(super::trim);
        assert!(!window.update(|window, _| window.has_image_atlas_entry(&image)));
    }

    #[test]
    fn scrolling_or_streaming_postpones_even_a_background_trim() {
        use super::*;
        let now = Instant::now();
        let start = now - Duration::from_secs(180);
        #[cfg(target_os = "macos")]
        {
            gpui_apple::metal_renderer::note_pointer_activity();
            assert!(matches!(
                next_action(now, None, latest_activity(start), None),
                TrimAction::Sleep(_)
            ));
        }
        note_stream_activity();
        assert!(matches!(
            next_action(now, Some(start), latest_activity(start), None),
            TrimAction::Sleep(_)
        ));
    }

    #[test]
    fn hidden_histories_wait_for_the_user_not_for_streaming() {
        use super::*;
        let t0 = Instant::now();
        let minute = Duration::from_secs(60);
        assert_eq!(next_release(t0, None, t0, None), TrimAction::Sleep(minute));
        note_stream_activity();
        assert_eq!(
            next_release(t0 + minute, None, t0, None),
            TrimAction::TrimNow
        );
        // In the background, counted from leaving the app.
        assert_eq!(
            next_release(t0 + minute, Some(t0 + minute / 2), t0, None),
            TrimAction::Sleep(minute / 2)
        );
        // Once is enough until something may have been loaded again.
        assert_eq!(
            next_release(t0 + minute, None, t0, Some(t0 + minute)),
            TrimAction::Sleep(AGAIN_AFTER)
        );
    }

    #[test]
    fn trim_sleeps_to_exact_deadlines_and_repeats_in_the_background() {
        use super::*;
        let t0 = Instant::now();
        // Active window sleeps the exact quiet window instead of polling every 5s.
        assert_eq!(
            next_action(t0, None, t0, None),
            TrimAction::Sleep(QUIET_AFTER)
        );
        assert_eq!(
            next_action(t0 + QUIET_AFTER, None, t0, None),
            TrimAction::TrimNow
        );
        assert_eq!(
            next_action(t0 + QUIET_AFTER, None, t0, Some(t0 + QUIET_AFTER)),
            TrimAction::Sleep(AGAIN_AFTER)
        );
        // A background window trims after BACKGROUND_AFTER, then every AGAIN_AFTER:
        // agents may keep drawing in it while it stays in view.
        assert_eq!(
            next_action(t0, Some(t0), t0, None),
            TrimAction::Sleep(BACKGROUND_AFTER)
        );
        let bg_trim = t0 + BACKGROUND_AFTER;
        assert_eq!(
            next_action(bg_trim, Some(t0), t0, None),
            TrimAction::TrimNow
        );
        assert_eq!(
            next_action(bg_trim, Some(t0), t0, Some(bg_trim)),
            TrimAction::Sleep(AGAIN_AFTER)
        );
        assert_eq!(
            next_action(bg_trim + AGAIN_AFTER, Some(t0), t0, Some(bg_trim)),
            TrimAction::TrimNow
        );
    }

    #[gpui::test]
    fn idle_cache_expiry_runs_without_reclearing_sprite_atlas(cx: &mut TestAppContext) {
        use super::*;
        let t0 = Instant::now();
        let first_trim = t0 + QUIET_AFTER;
        assert!(should_full_trim(None, t0, None));
        assert!(!should_full_trim(Some(first_trim), t0, None));
        // Sleep deadline honors an earlier diagram/link cache expiry.
        assert_eq!(
            next_sleep(
                AGAIN_AFTER,
                TrimAction::Sleep(AGAIN_AFTER),
                Some(Duration::from_secs(180)),
            ),
            Duration::from_secs(180)
        );
        // `trim_expired_caches` keeps the sprite atlas intact on an unchanged idle window.
        let frame = image::Frame::new(image::RgbaImage::from_pixel(1, 1, image::Rgba([0; 4])));
        let image = Arc::new(RenderImage::new(vec![frame]));
        let window = cx.add_empty_window();
        window.draw(point(px(0.), px(0.)), size(px(10.), px(10.)), |_, _| {
            img(ImageSource::Render(image.clone())).into_any_element()
        });
        assert!(window.update(|window, _| window.has_image_atlas_entry(&image)));
        let app: &TestAppContext = window;
        app.update(trim_expired_caches);
        assert!(window.update(|window, _| window.has_image_atlas_entry(&image)));
    }
}
