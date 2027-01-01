use super::*;
use crate::i18n::{t, tf};
use monocode_core::provider::{ToolWait, waits_on_ci};
use std::time::{Duration, Instant};

const SILENCE: Duration = Duration::from_secs(120);
/// How long a turn may show nothing new before a live "still working" line
/// says so, with the elapsed time, so a long silent step never looks frozen.
const HEARTBEAT: Duration = Duration::from_secs(20);
/// Slack past a tool's own time limit for its result to arrive.
const WAIT_GRACE: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Heartbeat {
    /// Seconds since the turn started.
    elapsed: u64,
    /// Seconds since anything new arrived.
    quiet: u64,
    /// A tool is running, so the silence is the tool's.
    tool: bool,
    /// The running command is waiting for GitHub Actions.
    ci: bool,
}

#[derive(Default)]
pub(super) struct Recovery {
    started: Option<Instant>,
    /// The last time the provider sent anything.
    last_activity: Option<Instant>,
    /// The last time the provider sent anything or was visibly busy (a running
    /// tool, an approval); the one-time warning counts from here.
    last_busy: Option<Instant>,
    pub(super) waiting: Option<u64>,
    pub(super) heartbeat: Option<Heartbeat>,
    warned: bool,
    /// Provider-reported tools: when to stop believing each, and whether it
    /// waits for CI.
    waits: Vec<(Instant, bool)>,
    pub(super) retry: Option<(String, Vec<std::path::PathBuf>)>,
    pub(super) restart: bool,
}

impl Recovery {
    fn activity(&mut self, now: Instant) {
        self.started.get_or_insert(now);
        self.last_activity = Some(now);
        self.last_busy = Some(now);
        self.waiting = None;
        self.heartbeat = None;
    }

    pub(super) fn set_waits(&mut self, waits: Vec<ToolWait>, now: Instant) {
        self.waits = waits
            .into_iter()
            .map(|wait| {
                let ci = wait.command.as_deref().is_some_and(waits_on_ci);
                (now + wait.timeout + WAIT_GRACE, ci)
            })
            .collect();
    }

    /// `tool` and `ci` describe what the transcript and the background list show
    /// running; provider-reported waits are added here.
    fn poll(&mut self, now: Instant, approval: bool, tool: bool, ci: bool) -> bool {
        self.waits.retain(|(until, _)| now < *until);
        let tool = tool || !self.waits.is_empty();
        let ci = ci || self.waits.iter().any(|(_, ci)| *ci);
        let since = |at: Option<Instant>| at.map_or(Duration::ZERO, |at| now.duration_since(at));
        let quiet = since(self.last_activity);
        // Report whole 5 second steps so the line does not redraw every tick.
        self.heartbeat = (quiet >= HEARTBEAT).then(|| Heartbeat {
            elapsed: since(self.started).as_secs() / 5 * 5,
            quiet: quiet.as_secs() / 5 * 5,
            tool,
            ci,
        });
        if approval || tool {
            self.last_busy = Some(now);
            self.waiting = None;
            return false;
        }
        let elapsed = since(self.last_busy);
        if elapsed < SILENCE {
            return false;
        }
        self.waiting = Some(elapsed.as_secs() / 60);
        !std::mem::replace(&mut self.warned, true)
    }
}

fn duration_label(seconds: u64) -> String {
    let (minutes, seconds) = (seconds / 60, seconds % 60);
    let (minutes, seconds) = (minutes.to_string(), seconds.to_string());
    if minutes == "0" {
        tf("run.duration_seconds", &[("seconds", &seconds)])
    } else if seconds == "0" {
        tf("run.duration_minutes", &[("minutes", &minutes)])
    } else {
        tf(
            "run.duration_minutes_seconds",
            &[("minutes", &minutes), ("seconds", &seconds)],
        )
    }
}

fn heartbeat_message(beat: Heartbeat) -> String {
    if beat.ci {
        return tf(
            "run.heartbeat_ci",
            &[("elapsed", &duration_label(beat.elapsed))],
        );
    }
    tf(
        if beat.tool {
            "run.heartbeat_tool"
        } else {
            "run.heartbeat_thinking"
        },
        &[
            ("elapsed", &duration_label(beat.elapsed)),
            ("quiet", &duration_label(beat.quiet)),
        ],
    )
}

pub(crate) struct TurnRecoveryNotice(pub String);
impl EventEmitter<TurnRecoveryNotice> for Conversation {}

pub(super) fn auth_error(error: &str) -> bool {
    let status = error.to_ascii_lowercase();
    [
        "not signed in",
        "not authenticated",
        "authentication required",
        "please log in",
        "please login",
        "login required",
        "token expired",
        "expired token",
        "token has expired",
        "invalid token",
        "unauthorized",
        "http 401",
    ]
    .iter()
    .any(|phrase| status.contains(phrase))
}

pub(crate) fn failure_message(error: &str, provider: Kind) -> String {
    if auth_error(error) {
        tf("run.recovery_auth", &[("provider", provider.label())])
    } else {
        crate::i18n::message_label(error).into()
    }
}

fn wait_message(minutes: u64) -> String {
    tf("run.recovery_wait", &[("minutes", &minutes.to_string())])
}

impl Conversation {
    pub(super) fn start_turn_recovery(&mut self, prompt: &str, cx: &mut Context<Self>) {
        self.turn_recovery = Recovery::default();
        self.turn_recovery.activity(Instant::now());
        self.turn_recovery.retry = Some((prompt.to_owned(), self.settings.attachments.clone()));
        let generation = self.submission_generation;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(5)).await;
                let active = this.update(cx, |this, cx| {
                    if this.submission_generation != generation || !this.busy || this.stopping {
                        return false;
                    }
                    let before = (this.turn_recovery.waiting, this.turn_recovery.heartbeat);
                    let transcript = this.transcript.read(cx);
                    let tool = !this.background.tasks.is_empty() || transcript.live_tool_running();
                    let ci = transcript.live_ci_wait()
                        || this
                            .background
                            .tasks
                            .iter()
                            .any(|task| task.command.as_deref().is_some_and(waits_on_ci));
                    let approval = this.needs_approval();
                    let warn = this.turn_recovery.poll(Instant::now(), approval, tool, ci);
                    if warn && let Some(minutes) = this.turn_recovery.waiting {
                        cx.emit(TurnRecoveryNotice(wait_message(minutes)));
                    }
                    if before != (this.turn_recovery.waiting, this.turn_recovery.heartbeat) {
                        cx.notify();
                    }
                    true
                });
                if !matches!(active, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn record_turn_activity(&mut self) {
        self.turn_recovery.activity(Instant::now());
    }

    pub(super) fn turn_recovery_notice(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let waiting = self.busy && self.turn_recovery.waiting.is_some();
        let heartbeat = self
            .turn_recovery
            .heartbeat
            .filter(|_| self.busy && !self.stopping && !self.needs_approval());
        if let Some(beat) = heartbeat.filter(|_| !waiting) {
            return Some(
                div()
                    .id("turn-heartbeat")
                    .debug_selector(|| "turn-heartbeat".into())
                    .mx_2()
                    .mb_2()
                    .px_3()
                    .text_size(px(12.))
                    .text_color(content(0.5))
                    .child(heartbeat_message(beat))
                    .into_any_element(),
            );
        }
        let interrupted = !self.busy && !self.stopping && crate::runtime::interrupted(&self.status);
        if !waiting
            && (!interrupted
                || (self.settings.mono.is_some() && self.status != crate::runtime::PARTIAL_EXIT))
        {
            return None;
        }
        let text = if waiting {
            wait_message(self.turn_recovery.waiting.unwrap_or_default())
        } else {
            failure_message(&self.status, Kind::from_id(&self.summary.provider))
        };
        let retry = self.turn_recovery.retry.is_some()
            && (!waiting || !self.transcript.read(cx).live_turn_has_output());
        Some(
            div()
                .mx_2()
                .mb_2()
                .p_3()
                .rounded_lg()
                .bg(content(0.08))
                .text_size(px(13.))
                .when_some(heartbeat.filter(|_| waiting), |d, beat| {
                    d.child(
                        div()
                            .text_size(px(12.))
                            .text_color(content(0.5))
                            .child(heartbeat_message(beat)),
                    )
                })
                .child(text)
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .when(waiting, |d| {
                            d.child(
                                crate::settings::widgets::secondary_button(
                                    "recovery-stop",
                                    t("run.recovery_stop"),
                                    true,
                                    false,
                                )
                                .child(t("run.recovery_stop"))
                                .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                            )
                        })
                        .when(retry, |d| {
                            d.child(
                                crate::settings::widgets::secondary_button(
                                    "recovery-retry",
                                    t("run.recovery_retry"),
                                    true,
                                    false,
                                )
                                .child(t("run.recovery_retry"))
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        if this.busy {
                                            if this.turn_recovery.waiting.is_some()
                                                && !this.transcript.read(cx).live_turn_has_output()
                                            {
                                                this.turn_recovery.restart = true;
                                                this.stop(cx);
                                            }
                                        } else if !this.stopping
                                            && crate::runtime::interrupted(&this.status)
                                        {
                                            this.restart_recovered_turn(cx);
                                        }
                                    },
                                )),
                            )
                        }),
                )
                .into_any_element(),
        )
    }

    pub(super) fn restart_recovered_turn(&mut self, cx: &mut Context<Self>) {
        if let Some((prompt, attachments)) = self.turn_recovery.retry.take() {
            self.settings.attachments = attachments;
            self.launch_prompt(prompt, cx);
        }
    }

    pub(crate) fn recovery_failure_notice(&self) -> Option<String> {
        (crate::runtime::interrupted(&self.status) || auth_error(&self.status))
            .then(|| failure_message(&self.status, Kind::from_id(&self.summary.provider)))
    }

    pub(crate) fn mono_restart_requested(&self) -> bool {
        self.turn_recovery.restart
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn tool_heartbeat_sits_above_the_background_card_flush_with_the_composer(
        cx: &mut gpui::TestAppContext,
    ) {
        use monocode_core::{provider::BackgroundTask, store::Store};
        use std::sync::Mutex;

        let store = Store::open(Path::new(":memory:")).unwrap();
        let summary = store.create("claude", "/tmp").unwrap();
        let window = cx.update(|cx| {
            input::bind(cx);
            cx.set_reduce_motion(true);
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, Arc::new(Mutex::new(store)), cx);
                    view.loaded = true;
                    view.summary.has_messages = true;
                    view.busy = true;
                    view.set_background(
                        vec![BackgroundTask {
                            id: "dev".into(),
                            description: "Dev server".into(),
                            agent: false,
                            command: Some("npm run dev".into()),
                            started_at: monocode_core::time::now_ms(),
                        }],
                        cx,
                    );
                    let start = Instant::now();
                    view.turn_recovery.activity(start);
                    view.turn_recovery
                        .poll(start + HEARTBEAT, false, true, false);
                    view
                })
            })
            .unwrap()
        });
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.refresh().unwrap();
        let heartbeat = visual.debug_bounds("turn-heartbeat").unwrap();
        let card = visual.debug_bounds("background-tasks-card").unwrap();
        let composer = visual.debug_bounds("composer-box").unwrap();
        assert!(heartbeat.bottom() <= card.top());
        assert_eq!(card.bottom(), composer.top());
    }

    #[test]
    fn a_quiet_turn_shows_a_heartbeat_with_elapsed_time() {
        let start = Instant::now();
        let mut recovery = Recovery::default();
        recovery.activity(start);
        assert!(!recovery.poll(start + Duration::from_secs(19), false, false, false));
        assert_eq!(recovery.heartbeat, None);
        recovery.poll(start + Duration::from_secs(47), false, false, false);
        assert_eq!(
            recovery.heartbeat,
            Some(Heartbeat {
                elapsed: 45,
                quiet: 45,
                tool: false,
                ci: false
            })
        );
        // A running tool keeps the heartbeat, labelled as the tool's.
        recovery.poll(start + Duration::from_secs(130), false, true, false);
        assert!(recovery.heartbeat.is_some_and(|beat| beat.tool));
        assert_eq!(recovery.waiting, None);
        // New output clears it; the elapsed time keeps counting from the start.
        recovery.activity(start + Duration::from_secs(140));
        assert_eq!(recovery.heartbeat, None);
        recovery.poll(start + Duration::from_secs(165), false, false, false);
        assert_eq!(
            recovery.heartbeat.map(|beat| (beat.elapsed, beat.quiet)),
            Some((165, 25))
        );
    }

    #[test]
    fn running_tools_reset_silence_and_notice_is_once_per_turn() {
        let start = Instant::now();
        let mut recovery = Recovery::default();
        recovery.activity(start);
        assert!(!recovery.poll(start + SILENCE, false, true, false));
        assert!(recovery.waiting.is_none());
        assert!(!recovery.poll(
            start + SILENCE * 2 - Duration::from_secs(1),
            false,
            false,
            false
        ));
        assert!(recovery.poll(start + SILENCE * 2, false, false, false));
        assert!(!recovery.poll(start + SILENCE * 3, false, false, false));
        assert_eq!(recovery.waiting, Some(4));
        recovery.activity(start + SILENCE * 3);
        assert_eq!(recovery.waiting, None);
        assert!(!recovery.poll(start + SILENCE * 4, false, false, false));
    }

    fn wait(command: &str, seconds: u64) -> ToolWait {
        ToolWait {
            command: Some(command.into()),
            timeout: Duration::from_secs(seconds),
        }
    }

    // The reported case: a Pi Claude turn sat in a CI poll for minutes without
    // sending a single event, and was labelled as thinking, then as stalled.
    #[test]
    fn a_reported_ci_wait_is_not_a_stall_until_it_ends() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut recovery = Recovery::default();
        recovery.activity(start);
        recovery.set_waits(vec![wait("sleep 500; gh run view 1", 600)], start);
        assert!(!recovery.poll(at(195), false, false, false));
        assert_eq!(recovery.waiting, None);
        assert!(recovery.heartbeat.is_some_and(|beat| beat.tool && beat.ci));
        // The result arrives (success, failure and cancel all clear the list);
        // silence is counted from there.
        recovery.activity(at(500));
        recovery.set_waits(Vec::new(), at(500));
        assert!(!recovery.poll(at(560), false, false, false));
        assert!(
            recovery
                .heartbeat
                .is_some_and(|beat| !beat.tool && !beat.ci)
        );
        assert!(recovery.poll(at(620), false, false, false));
        assert_eq!(recovery.waiting, Some(2));
    }

    #[test]
    fn a_tool_wait_expires_with_its_time_limit() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut recovery = Recovery::default();
        recovery.activity(start);
        recovery.set_waits(vec![wait("cargo check", 120)], start);
        assert!(!recovery.poll(at(149), false, false, false));
        assert!(recovery.heartbeat.is_some_and(|beat| beat.tool && !beat.ci));
        // Never cleared: past the limit the report is stale, and the ordinary
        // warning (with Stop) comes back once.
        assert!(!recovery.poll(at(150), false, false, false));
        assert!(recovery.heartbeat.is_some_and(|beat| !beat.tool));
        assert!(recovery.poll(at(269), false, false, false));
        assert!(!recovery.poll(at(400), false, false, false));
        assert!(recovery.waiting.is_some());
    }

    #[test]
    fn a_ci_heartbeat_names_the_wait_without_inventing_a_stage() {
        let beat = Heartbeat {
            elapsed: 800,
            quiet: 195,
            tool: true,
            ci: true,
        };
        assert_eq!(
            heartbeat_message(beat),
            tf("run.heartbeat_ci", &[("elapsed", &duration_label(800))])
        );
    }
}
