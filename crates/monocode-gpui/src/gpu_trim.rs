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
    let latest = LAST_STREAM.get().unwrap_or(since).max(since);
    #[cfg(target_os = "macos")]
    let latest = gpui_apple::metal_renderer::last_pointer_activity()
        .unwrap_or(latest)
        .max(latest);
    latest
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
    let (base, quiet) = match inactive_since {
        Some(since) => (since.max(activity), BACKGROUND_AFTER),
        None => (activity, QUIET_AFTER),
    };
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
            let activity = latest_activity(typed.get().max(activated));
            match next_action(now, inactive_since, activity, trimmed) {
                TrimAction::TrimNow => {
                    // An unchanged idle window has already rebuilt its atlas
                    // once. Repeated full clears only recreate the same tiles.
                    if trimmed
                        .is_none_or(|at| at < activity.max(inactive_since.unwrap_or(activity)))
                    {
                        cx.update(trim);
                    }
                    trimmed = Some(now);
                }
                TrimAction::Sleep(delay) => {
                    wait_or_wake(cx.background_executor().timer(delay), &rx).await;
                }
            }
        }
    })
    .detach();
}

fn trim(cx: &mut App) {
    #[cfg(target_os = "macos")]
    gpui_apple::metal_renderer::trim();
    crate::image_memory::trim_idle(cx);
    crate::project_background::trim_idle(cx);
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
}
