//! Monocode: pacing between the renderer and the compositor.
//!
//! `CAMetalLayer.nextDrawable` blocks for about a second when the window
//! server holds every drawable, and nothing in the API says whether it will.
//! [`DrawableGate`] therefore calls it on a thread of its own: the main thread
//! only polls a ready slot, and a frame that found no free drawable
//! stays owed until one is, when the gate wakes the window to present it.
//!
//! [`UnshownRecovery`] and [`RestartBackoff`] decide when to retry frames the
//! compositor is not showing and display links that do not start. They hold no
//! platform state, so they are tested without a window.
use parking_lot::{Condvar, Mutex};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// Called from any thread once an owed frame can be presented.
pub type FrameWaker = Arc<dyn Fn() + Send + Sync>;

/// How long the acquiring thread rests after the layer refused a drawable, so
/// a layer that refuses at once is not asked in a loop. Doubles up to
/// [`MAX_REFUSED_RETRY`] while refusals keep coming.
const REFUSED_RETRY: Duration = Duration::from_millis(100);
const MAX_REFUSED_RETRY: Duration = Duration::from_secs(2);

const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;

unsafe extern "C" {
    fn pthread_set_qos_class_self_np(class: u32, relative_priority: i32) -> i32;
}

struct GateState<T> {
    /// A drawable acquired for a frame that has not been drawn yet.
    ready: Option<T>,
    /// The acquiring thread is currently inside `acquire()`.
    in_acquire: bool,
    /// The acquiring thread has been asked to acquire a drawable.
    requested: bool,
    /// Bumped when the layer changes size: an acquisition that started before
    /// then returns a drawable of the old size.
    epoch: u64,
    /// Since when a frame has been waiting to be presented.
    owed_since: Option<Instant>,
    /// Frames skipped since then.
    skipped: u64,
    waker: Option<FrameWaker>,
    closed: bool,
}

struct GateShared<T> {
    state: Mutex<GateState<T>>,
    asked: Condvar,
}

/// Hands drawables to the main thread without letting it block on the
/// compositor.
pub struct DrawableGate<T: Send + 'static> {
    shared: Arc<GateShared<T>>,
}

impl<T: Send + 'static> DrawableGate<T> {
    /// `acquire` runs on the gate's own thread and may block.
    pub fn new(acquire: impl FnMut() -> Option<T> + Send + 'static) -> Self {
        let shared = Arc::new(GateShared {
            state: Mutex::new(GateState {
                ready: None,
                in_acquire: false,
                requested: false,
                epoch: 0,
                owed_since: None,
                skipped: 0,
                waker: None,
                closed: false,
            }),
            asked: Condvar::new(),
        });
        let worker = shared.clone();
        std::thread::Builder::new()
            .name("gpui-drawable".into())
            .spawn(move || {
                // SAFETY: sets the calling thread's own QoS class.
                unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
                acquire_drawables(&worker, acquire);
            })
            .expect("failed to spawn the drawable thread");
        Self { shared }
    }

    /// What to call, from any thread, when an owed frame can be presented.
    pub fn set_waker(&self, waker: FrameWaker) {
        let wake_now = {
            let mut state = self.shared.state.lock();
            state.waker = Some(waker.clone());
            state.ready.is_some() && state.owed_since.is_some()
        };
        if wake_now {
            waker();
        }
    }

    /// Never wait on the acquisition thread, even for the first frame.
    pub fn take(&self) -> Option<T> {
        let mut state = self.shared.state.lock();
        if let Some(drawable) = state.ready.take() {
            let skipped = std::mem::take(&mut state.skipped);
            let owed_since = state.owed_since.take();
            drop(state);
            if let Some(since) = owed_since {
                let owed = since.elapsed();
                if owed >= Duration::from_millis(150) {
                    log::warn!(
                        "no drawable was free for {}ms; {skipped} frame(s) waited without blocking the main thread",
                        owed.as_millis()
                    );
                }
            }
            return Some(drawable);
        }
        state.skipped += 1;
        state.owed_since.get_or_insert_with(Instant::now);
        // Coalesce demand while the layer is busy.
        if !state.requested && !state.in_acquire {
            state.requested = true;
            self.shared.asked.notify_one();
        }
        None
    }

    pub(crate) fn waker(&self) -> Option<FrameWaker> {
        self.shared.state.lock().waker.clone()
    }

    /// Whether a frame is waiting to be presented.
    pub fn owes_frame(&self) -> bool {
        self.shared.state.lock().owed_since.is_some()
    }

    /// The layer changed size: drop drawables of the old one.
    pub fn invalidate(&self) {
        let stale = {
            let mut state = self.shared.state.lock();
            state.epoch += 1;
            if state.owed_since.is_some() && !state.in_acquire {
                state.requested = true;
                self.shared.asked.notify_one();
            }
            state.ready.take()
        };
        drop(stale);
    }

    /// Stop retrying an owed frame (for instance while the window is hidden or
    /// occluded) and drop any buffered drawable. Returns whether a frame was
    /// owed so the caller can mark a re-present for when the window returns.
    pub fn cancel_owed(&self) -> bool {
        let (was_owed, ready) = {
            let mut state = self.shared.state.lock();
            let was_owed = state.owed_since.take().is_some();
            state.epoch += 1;
            state.skipped = 0;
            state.requested = false;
            (was_owed, state.ready.take())
        };
        self.shared.asked.notify_one();
        drop(ready);
        was_owed
    }
}

impl<T: Send + 'static> Drop for DrawableGate<T> {
    fn drop(&mut self) {
        let ready = {
            let mut state = self.shared.state.lock();
            state.closed = true;
            state.waker = None;
            state.ready.take()
        };
        self.shared.asked.notify_one();
        drop(ready);
    }
}

fn acquire_drawables<T>(shared: &GateShared<T>, mut acquire: impl FnMut() -> Option<T>) {
    let mut refused_at: Option<Instant> = None;
    let mut refusals: u32 = 0;
    let mut state = shared.state.lock();
    loop {
        while !state.requested && !state.closed {
            shared.asked.wait(&mut state);
        }
        if let Some(at) = refused_at.take() {
            let delay = REFUSED_RETRY
                .saturating_mul(1 << refusals.saturating_sub(1).min(8))
                .min(MAX_REFUSED_RETRY);
            let until = at + delay;
            while !state.closed && state.requested {
                if shared.asked.wait_until(&mut state, until).timed_out() {
                    break;
                }
            }
            if !state.requested {
                refusals = 0;
                continue;
            }
        }
        if state.closed {
            return;
        }
        state.requested = false;
        state.in_acquire = true;
        let epoch = state.epoch;
        drop(state);
        let drawable = acquire();
        state = shared.state.lock();
        state.in_acquire = false;
        if state.closed {
            drop(state);
            drop(drawable);
            return;
        }
        if state.epoch != epoch {
            // The layer was resized meanwhile; only a new drawable fits it.
            state.requested = state.owed_since.is_some();
            refusals = 0;
            drop(state);
            drop(drawable);
            state = shared.state.lock();
            continue;
        }
        if drawable.is_none() {
            refusals = refusals.saturating_add(1);
            refused_at = Some(Instant::now());
            // An owed frame has nobody else to ask again for it.
            state.requested = state.owed_since.is_some();
        } else {
            refusals = 0;
        }
        state.ready = drawable;
        if state.ready.is_some() && state.owed_since.is_some() {
            let waker = state.waker.clone();
            drop(state);
            if let Some(wake) = waker {
                wake();
            }
            state = shared.state.lock();
        }
    }
}

/// Whether drawn frames reach the screen. A window can keep drawing every
/// frame while the compositor shows none of them (seen after a file drop);
/// Metal reports a presented time of 0 for each frame that was never shown.
#[derive(Default)]
pub struct PresentStats {
    submitted: AtomicU64,
    presented: AtomicU64,
    skipped: AtomicU64,
    // Presentation callbacks can arrive out of submission order. An older
    // success must not clear the debt of the final rejected frame.
    last_shown: AtomicU64,
    last_rejected: AtomicU64,
}

impl PresentStats {
    pub fn presented(&self) -> u64 {
        self.presented.load(Ordering::Relaxed)
    }
    pub fn skipped(&self) -> u64 {
        self.skipped.load(Ordering::Relaxed)
    }
    pub fn skipped_streak(&self) -> u64 {
        self.last_rejected
            .load(Ordering::Acquire)
            .saturating_sub(self.last_shown.load(Ordering::Acquire))
    }
    pub fn last_frame_rejected(&self) -> bool {
        let rejected = self.last_rejected.load(Ordering::Acquire);
        rejected != 0 && rejected == self.submitted.load(Ordering::Acquire)
    }
    /// Frames handed to the compositor that it has neither shown nor dropped.
    pub fn in_flight(&self) -> u64 {
        // The two outcomes are read first, so a frame finishing in between
        // cannot make the count wrap.
        let finished = self.presented() + self.skipped();
        self.submitted
            .load(Ordering::Relaxed)
            .saturating_sub(finished)
    }
    pub fn submit(&self) -> u64 {
        self.submitted.fetch_add(1, Ordering::Release) + 1
    }
    /// A rejection can arrive after the display link has parked. Wake the
    /// main queue to check for recovery even without another input event.
    pub fn settle(&self, frame: u64, shown: bool, waker: Option<&FrameWaker>) {
        if shown {
            self.presented.fetch_add(1, Ordering::Relaxed);
            self.last_shown.fetch_max(frame, Ordering::Release);
        } else {
            self.skipped.fetch_add(1, Ordering::Relaxed);
            self.last_rejected.fetch_max(frame, Ordering::Release);
            if self.last_frame_rejected()
                && let Some(wake) = waker
            {
                wake();
            }
        }
    }
}

/// Consecutive drawn frames the compositor never showed before a window that
/// keeps drawing tries to recover. Dropping one now and then is normal.
pub const UNSHOWN_FRAMES_RESET: u64 = 5;
const UNSHOWN_RETRY: Duration = Duration::from_millis(300);
const MAX_UNSHOWN_RETRY: Duration = Duration::from_secs(60);
/// Past this the window can park the display link; the sparse retry timer
/// still handles a rejected last frame.
const UNSHOWN_KEEP_ALIVE: Duration = Duration::from_secs(60);

/// What to do about frames that do not reach the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnshownAction {
    /// Present the current scene again, inside a Core Animation transaction.
    Resubmit,
    /// Also make the layer allocate its drawables afresh.
    Rebuild,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Recovered {
    pub after: Duration,
    pub attempts: u32,
}

/// Decides when to retry frames the compositor did not show. The window keeps
/// its size throughout, and nothing is tried while nobody could see it.
#[derive(Debug, Default)]
pub struct UnshownRecovery {
    /// When frames stopped reaching the screen, and the presented count then.
    since: Option<(Instant, u64)>,
    attempts: u32,
    checked: Option<Instant>,
    /// Unshown frames at the last attempt. A higher count means it failed.
    skipped: u64,
}

impl UnshownRecovery {
    /// Whether the window should keep its frames coming to retry.
    pub fn keeps_alive(&self, now: Instant) -> bool {
        self.since
            .is_some_and(|(at, _)| now.saturating_duration_since(at) < UNSHOWN_KEEP_ALIVE)
    }

    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    /// Reports frames reaching the screen again, once.
    pub fn recovered(&mut self, now: Instant, stats: &PresentStats) -> Option<Recovered> {
        let (started, presented) = self.since?;
        if stats.presented() <= presented || stats.skipped_streak() != 0 {
            return None;
        }
        let attempts = self.attempts;
        *self = Self::default();
        Some(Recovered {
            after: now.saturating_duration_since(started),
            attempts,
        })
    }

    /// `idle` is whether nothing else is about to draw: then even one unshown
    /// frame is stale content that would stay on screen. `visible` is asked
    /// only when an attempt is due.
    pub fn next_action(
        &mut self,
        now: Instant,
        stats: &PresentStats,
        idle: bool,
        visible: impl FnOnce() -> bool,
    ) -> Option<UnshownAction> {
        let needed = if idle { 1 } else { UNSHOWN_FRAMES_RESET };
        if stats.skipped_streak() < needed || (idle && !stats.last_frame_rejected()) {
            return None;
        }
        let wait = UNSHOWN_RETRY
            .saturating_mul(1 << self.attempts.saturating_sub(1).min(16))
            .min(MAX_UNSHOWN_RETRY);
        if self
            .checked
            .is_some_and(|at| now.saturating_duration_since(at) < wait)
        {
            return None;
        }
        if !visible() {
            // Frames also go unshown while the display sleeps or the screen is
            // locked. Start over once it is back.
            *self = Self {
                checked: Some(now),
                ..Self::default()
            };
            return None;
        }
        if self.attempts > 0 && stats.skipped() == self.skipped {
            // The last attempt's frame has not been settled yet.
            return None;
        }
        self.since.get_or_insert((now, stats.presented()));
        self.attempts += 1;
        self.checked = Some(now);
        self.skipped = stats.skipped();
        Some(if self.attempts == 1 {
            UnshownAction::Resubmit
        } else {
            UnshownAction::Rebuild
        })
    }
}

const RESTART_RETRY: Duration = Duration::from_millis(500);
const MAX_RESTART_RETRY: Duration = Duration::from_secs(60);

/// Spaces out attempts to restart a display link that does not tick.
#[derive(Debug, Default)]
pub struct RestartBackoff {
    attempts: u32,
    next: Option<Instant>,
    suspended: bool,
}

impl RestartBackoff {
    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    /// Frames arrive again.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Nobody can see the window, so leave its link alone. Once that changes
    /// the next attempt is immediate. Returns whether this is news.
    pub fn suspend(&mut self) -> bool {
        self.next = None;
        self.attempts = 0;
        !std::mem::replace(&mut self.suspended, true)
    }

    /// Whether to restart the link now; counts the attempt when it is.
    pub fn attempt(&mut self, now: Instant) -> bool {
        self.suspended = false;
        if self.next.is_some_and(|next| now < next) {
            return false;
        }
        let wait = RESTART_RETRY
            .saturating_mul(1 << self.attempts.min(16))
            .min(MAX_RESTART_RETRY);
        self.attempts += 1;
        self.next = Some(now + wait);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unshown_recovery_rebuilds_only_after_consecutive_rejections_and_stops_on_recovery() {
        let stats = PresentStats::default();
        let mut recovery = UnshownRecovery::default();
        let t0 = Instant::now();

        let f1 = stats.submit();
        stats.settle(f1, false, None);
        assert_eq!(
            recovery.next_action(t0, &stats, true, || true),
            Some(UnshownAction::Resubmit)
        );
        // Same unsettled rejection must not escalate or re-trigger.
        assert_eq!(
            recovery.next_action(t0 + Duration::from_secs(1), &stats, true, || true),
            None
        );

        // Second consecutive rejection escalates to Rebuild after backoff.
        let f2 = stats.submit();
        stats.settle(f2, false, None);
        assert_eq!(
            recovery.next_action(t0 + UNSHOWN_RETRY, &stats, true, || true),
            Some(UnshownAction::Rebuild)
        );

        // Once a frame reaches the screen, recovery resets and stops retrying.
        let f3 = stats.submit();
        stats.settle(f3, true, None);
        let recovered = recovery
            .recovered(t0 + Duration::from_secs(1), &stats)
            .expect("should report recovery once");
        assert_eq!(recovered.attempts, 2);
        assert_eq!(recovery.attempts(), 0);
        assert!(!recovery.keeps_alive(t0 + Duration::from_secs(1)));
        assert_eq!(
            recovery.next_action(t0 + Duration::from_secs(2), &stats, true, || true),
            None
        );
    }
}
