use super::*;
use gpui::App;
use monocode_core::{
    accounts::Profile,
    usage::{self, Limit},
};
#[derive(Clone, Debug, Default)]
pub(crate) struct UsageResumed {
    pub(crate) resend: Option<(String, Vec<std::path::PathBuf>)>,
}
impl EventEmitter<UsageResumed> for Conversation {}

#[derive(Default)]
pub(super) struct CodexAutoSwitchState {
    /// Set when the user explicitly selects an account for this conversation;
    /// prevents auto-switch from overriding the user's choice for the next message.
    pub(super) manual_account_pin: bool,
    /// Active pin for the message currently in flight.
    pub(super) turn_account_pinned: bool,
    /// Guard against ping-ponging: at most one automatic space switch per user message.
    pub(super) auto_switch_used_for_message: bool,
    /// Original user prompt + attachments for the current turn, used only when
    /// quota exhaustion happens before any tool call or output.
    pub(super) active_turn_prompt: Option<(String, Vec<std::path::PathBuf>)>,
    /// True when the provider explicitly reported a structured quota-exhausted error.
    pub(super) active_turn_explicit_limit: bool,
}

pub(super) struct AutoSwitchPendingLaunch {
    pub(super) prompt: String,
    pub(super) attachments: Vec<std::path::PathBuf>,
    pub(super) mono_message_id: Option<String>,
    pub(super) mono_sent_at: Option<u64>,
    pub(super) internal_message: bool,
}

pub(super) const MAX_AUTO_RESUME_ATTEMPTS: u8 = 4;
const AUTO_RESUME_BACKOFF_BASE_MS: i64 = 30_000;
const AUTO_RESUME_BACKOFF_MAX_MS: i64 = 300_000;

#[derive(Default, Debug, Clone)]
pub(super) struct AutoResumeState {
    /// True while a turn launched by auto-resume is running or awaiting its outcome.
    pub(super) in_flight: bool,
    /// Separates a productive long-running turn from immediate reset failures.
    pub(super) started_at: Option<i64>,
    /// Consecutive auto-resume attempts that hit a usage limit again without succeeding.
    pub(super) attempts: u8,
    /// Earliest wall-clock timestamp (ms) for the next automatic retry after a failed resume.
    pub(super) retry_after: Option<i64>,
    /// Prevents queueing duplicate deferred history-restore resume callbacks.
    pub(super) pending_restore: bool,
}

impl AutoResumeState {
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(super) fn backoff_ms(attempt: u8) -> i64 {
        let shift = u32::from(attempt.saturating_sub(1).min(4));
        AUTO_RESUME_BACKOFF_BASE_MS
            .saturating_mul(1_i64 << shift)
            .min(AUTO_RESUME_BACKOFF_MAX_MS)
    }
}

pub(super) enum AutoSwitchAction {
    LaunchPending(AutoSwitchPendingLaunch),
    ResendOriginal(String, Vec<std::path::PathBuf>),
    Continue,
}
impl Conversation {
    /// Update notifications refresh the account-specific picker after a CLI update.
    pub(crate) fn refresh_models_after_harness_update(&mut self, cx: &mut Context<Self>) {
        monocode_core::catalog::invalidate(
            Kind::from_id(&self.summary.provider),
            &self.settings.account,
        );
        self.refresh_catalog(cx);
        cx.notify();
    }

    pub(super) fn auth_notice(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let kind = Kind::from_id(&self.summary.provider);
        let action = monocode_core::accounts::AuthAction::SignIn;
        if self.busy || monocode_core::accounts::login_arguments(kind, action).is_none() {
            return None;
        }
        if !super::turn_recovery::auth_error(&self.status)
            && !self
                .mono_ui
                .pending
                .first()
                .and_then(|head| head.error.as_deref())
                .is_some_and(super::turn_recovery::auth_error)
        {
            return None;
        }
        let id = self.settings.account.id.clone();
        Some(
            div()
                .mx_2()
                .mb_2()
                .p_3()
                .rounded_lg()
                .bg(content(0.04))
                .flex()
                .items_center()
                .gap_2()
                .child(provider_icon(kind.id(), 20.))
                .child(div().flex_1().child(crate::i18n::tf(
                    "run.sign_in_to",
                    &[("provider", kind.label())],
                )))
                .child(
                    crate::settings::widgets::secondary_button(
                        "conversation-sign-in",
                        crate::i18n::t("run.sign_in"),
                        true,
                        false,
                    )
                    .child(crate::i18n::t("run.sign_in"))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        if let Some(center) = crate::accounts::get(cx) {
                            center.update(cx, |center, cx| {
                                center.begin_auth(kind, &id, action, None, cx)
                            });
                        }
                    })),
                )
                .into_any_element(),
        )
    }
    pub(crate) fn attach_account(&mut self, cx: &App) {
        if self.is_remote() {
            self.settings.account = Default::default();
            return;
        }
        if self.settings.account.id == monocode_core::accounts::DEFAULT {
            self.settings.account.root = None;
            return;
        }
        if let Some(center) = crate::accounts::get(cx) {
            self.settings.account.root = Some(center.read(cx).root.clone());
        }
    }
    pub(crate) fn account_model(&self) -> Option<&str> {
        self.usage_model().0
    }
    fn usage_key(&self) -> Option<crate::accounts::Key> {
        if self.is_remote() {
            return None;
        }
        crate::usage_footer::usage_key(
            Kind::parse(&self.summary.provider)?,
            &self.settings.account,
            self.account_model(),
        )
    }
    pub(crate) fn account_selection_blocked(&self) -> bool {
        self.stopping || self.account_switching || self.editing_last_turn.pending()
    }
    fn account_switch_failed(key: &'static str, cx: &mut Context<Self>) {
        if let Some(center) = crate::accounts::get(cx) {
            let owner = cx.entity_id();
            center.update(cx, |_, cx| {
                cx.emit(crate::accounts::AccountEvent::SelectionFailed(owner, key));
            });
        }
        cx.notify();
    }
    fn check_account_save(task: gpui::Task<Result<(), String>>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            if task.await.is_err() {
                let _ = this.update(cx, |_, cx| {
                    Self::account_switch_failed("accounts.switch_session_save_failed", cx);
                });
            }
        })
        .detach();
    }
    pub(crate) fn pin_manual_account(&mut self) {
        self.codex_auto_switch.manual_account_pin = true;
    }
    pub(crate) fn set_blank_account(&mut self, profile: Profile, cx: &mut Context<Self>) {
        if self.busy || self.summary.has_messages {
            return;
        }
        self.codex_auto_switch.manual_account_pin = true;
        self.settings.account = profile;
        self.catalog.clear();
        self.resolved_model = None;
        self.refresh_catalog(cx);
        Self::check_account_save(self.save_settings_task(cx), cx);
        cx.emit(SessionChanged);
        cx.notify();
    }
    pub(super) fn append_system_notice(&mut self, text: String, cx: &mut Context<Self>) {
        if text.trim().is_empty() {
            return;
        }
        let row = monocode_core::transcript::Row {
            role: "system".into(),
            text,
            first: true,
            sent_at: Some(monocode_core::time::now_ms()),
        };
        let at = self.transcript.read(cx).source_rows().len();
        let (id, saved) = (self.summary.id, row.clone());
        let _ = self.writes.write(
            &self.store,
            Box::new(move |store| store.write_rows(id, at, &[saved])),
            cx,
        );
        self.transcript
            .update(cx, |v, cx| v.patch(at, vec![row], cx));
    }
    fn codex_auto_switch_enabled(cx: &App) -> bool {
        cx.try_global::<crate::settings::Preferences>()
            .map_or(true, |p| p.auto_switch_codex_space)
    }
    fn codex_switch_notice_text(
        center: &crate::accounts::Accounts,
        from_id: &str,
        to_id: &str,
    ) -> String {
        let from = center
            .codex_display_by_id(from_id)
            .map(|d| d.notice_label().to_owned())
            .unwrap_or_else(|| crate::i18n::t("accounts.space.unconfirmed").into());
        let to = center
            .codex_display_by_id(to_id)
            .map(|d| d.notice_label().to_owned())
            .unwrap_or_else(|| crate::i18n::t("accounts.space.unconfirmed").into());
        crate::i18n::tf(
            "accounts.space.auto_switched",
            &[("from", &from), ("to", &to)],
        )
    }
    /// Pre-send Codex auto-switch: if fresh usage data shows the current space is
    /// exhausted and another verified space of the same user has fresh headroom,
    /// switch before sending. Returns `true` when async migration has taken over
    /// launching the prompt (caller must return early).
    pub(super) fn try_pre_send_codex_auto_switch(
        &mut self,
        prompt: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let kind = Kind::from_id(&self.summary.provider);
        if self.is_remote()
            || kind != Kind::Codex
            || self.codex_auto_switch.turn_account_pinned
            || self.codex_auto_switch.auto_switch_used_for_message
            || !Self::codex_auto_switch_enabled(cx)
        {
            return false;
        }
        let Some(center) = crate::accounts::get(cx) else {
            return false;
        };
        let current_id = self.settings.account.id.clone();
        let (target_profile, notice) = {
            let accounts = center.read(cx);
            let Some(target) =
                accounts.codex_auto_switch_target(&current_id, true, true, usage::now_ms())
            else {
                return false;
            };
            let notice = Self::codex_switch_notice_text(&accounts, &current_id, &target.id);
            (accounts.profile(&target.id), notice)
        };
        self.codex_auto_switch.auto_switch_used_for_message = true;
        if !self.summary.has_messages {
            self.settings.account = target_profile;
            self.catalog.clear();
            self.resolved_model = None;
            self.refresh_catalog(cx);
            self.save_settings(cx);
            self.append_system_notice(notice, cx);
            cx.emit(SessionChanged);
            return false;
        }
        let mut attachments = std::mem::take(&mut self.settings.attachments);
        attachments.extend(self.take_composer_attachments());
        let pending = AutoSwitchPendingLaunch {
            prompt: prompt.to_owned(),
            attachments,
            mono_message_id: self.settings.mono_message_id.take(),
            mono_sent_at: self.settings.mono_sent_at.take(),
            internal_message: std::mem::take(&mut self.settings.internal_message),
        };
        self.auto_switch_codex_account(
            target_profile,
            notice,
            AutoSwitchAction::LaunchPending(pending),
            cx,
        );
        true
    }
    fn always_resume(&self) -> bool {
        self.settings
            .auto_resume
            .as_ref()
            .is_some_and(|saved| saved.session_id == self.summary.id)
    }

    pub(super) fn restore_resume_backoff(&mut self) {
        if self.always_resume()
            && self.settings.usage_limit.is_some()
            && let Some(saved) = &self.settings.auto_resume
        {
            self.auto_resume.attempts = saved.attempts;
            self.auto_resume.retry_after = saved.retry_after;
        }
    }

    pub(super) fn resume_blocked_by_draft(&self, cx: &App) -> bool {
        let input = self.input.read(cx);
        self.restoring_composer
            || input.is_composing()
            || !input.content.is_empty()
            || self.loading_attachments()
            || !self.attachments.is_empty()
            || self.has_saved_draft()
            || self.follow_ups.edit.is_some()
            || self.editing_last_turn.pending()
    }

    pub(super) fn detect_usage_limit(&mut self, cx: &mut Context<Self>) {
        let explicit_limit = self.codex_auto_switch.active_turn_explicit_limit
            || self.settings.usage_limit.is_some();
        if let Some(mut limit) = self
            .settings
            .usage_limit
            .clone()
            .or_else(|| Limit::from_error(&self.status))
        {
            if let (Some(center), Some(key)) = (crate::accounts::get(cx), self.usage_key()) {
                center.update(cx, |center, cx| center.refresh_unreferenced(key, true, cx));
            }
            if !self.resume_blocked_by_draft(cx)
                && self.try_post_limit_codex_auto_switch(explicit_limit, cx)
            {
                // The switched turn still belongs to the same resume attempt.
                return;
            }
            if let Some(pending) = &mut self.settings.pending_provider_switch {
                pending.skip_outgoing_recap = true;
            }
            let was_auto_resume = std::mem::take(&mut self.auto_resume.in_flight);
            // A resumed turn may do hours of work before hitting the next
            // quota window, with no intervening successful finish event.
            let productive = was_auto_resume
                && self.auto_resume.started_at.is_some_and(|at| {
                    usage::now_ms().saturating_sub(at) >= AUTO_RESUME_BACKOFF_MAX_MS
                })
                && self.transcript.read(cx).live_turn_has_output();
            if self.always_resume() && (!was_auto_resume || productive) {
                self.auto_resume.clear();
                limit.resume_at_reset = true;
            } else if was_auto_resume {
                if self.auto_resume.attempts < MAX_AUTO_RESUME_ATTEMPTS {
                    limit.resume_at_reset = true;
                    let backoff = AutoResumeState::backoff_ms(self.auto_resume.attempts);
                    self.auto_resume.retry_after = Some(usage::now_ms().saturating_add(backoff));
                } else {
                    // Retry cap reached: stop auto-retrying so we never loop forever.
                    limit.resume_at_reset = false;
                    self.auto_resume.retry_after = None;
                }
            }
            if let Some(saved) = &mut self.settings.auto_resume {
                saved.attempts = self.auto_resume.attempts;
                saved.retry_after = self.auto_resume.retry_after;
            }
            self.settings.usage_limit = Some(limit);
            self.save_settings(cx);
            self.follow_ups.state.paused = true;
            self.save_follow_ups(cx);
            self.tick_usage(cx);
        } else if self.auto_resume.in_flight {
            self.auto_resume.clear();
        }
    }
    fn try_post_limit_codex_auto_switch(
        &mut self,
        explicit_limit: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let kind = Kind::from_id(&self.summary.provider);
        if self.is_remote()
            || kind != Kind::Codex
            || self.codex_auto_switch.turn_account_pinned
            || self.codex_auto_switch.auto_switch_used_for_message
            || !Self::codex_auto_switch_enabled(cx)
            || !crate::accounts::codex_space::is_codex_quota_exhausted_error(
                &self.status,
                explicit_limit,
            )
        {
            return false;
        }
        let Some(center) = crate::accounts::get(cx) else {
            return false;
        };
        let current_id = self.settings.account.id.clone();
        let (target_profile, notice) = {
            let accounts = center.read(cx);
            let Some(target) =
                accounts.codex_auto_switch_target(&current_id, true, false, usage::now_ms())
            else {
                return false;
            };
            let notice = Self::codex_switch_notice_text(&accounts, &current_id, &target.id);
            (accounts.profile(&target.id), notice)
        };
        let had_work = self.transcript.read(cx).live_turn_has_work_or_output();
        let action = if !had_work
            && let Some((prompt, attachments)) = self.codex_auto_switch.active_turn_prompt.take()
        {
            AutoSwitchAction::ResendOriginal(prompt, attachments)
        } else {
            self.codex_auto_switch.active_turn_prompt = None;
            AutoSwitchAction::Continue
        };
        self.codex_auto_switch.auto_switch_used_for_message = true;
        self.settings.usage_limit = None;
        self.status = "Ready".into();
        self.auto_switch_codex_account(target_profile, notice, action, cx);
        true
    }
    /// Account recovery also works for saved conversations from before native
    /// limit metadata was recorded, and after dismissing the banner. Inspect
    /// only the final error/notice: an older limit must not affect a later turn.
    pub(crate) fn account_recovery_limit(&self, cx: &App) -> Option<Limit> {
        self.settings
            .usage_limit
            .clone()
            .or_else(|| Limit::from_error(&self.status))
            .or_else(|| {
                let rows = self.transcript.read(cx).source_rows();
                let last = rows.last()?;
                if !matches!(last.role.as_str(), "error" | "system") {
                    return None;
                }
                let start = rows.iter().rposition(|row| row.first).unwrap_or(0);
                let text: String = rows[start..].iter().map(|row| row.text.as_str()).collect();
                Limit::from_error(&text)
            })
    }
    /// Computes the next single-shot delay for `sync_usage_clock` from wall-clock
    /// time `now`. Returns `None` when no background wake is needed.
    pub(super) fn next_usage_wake_delay(&self, now: i64) -> Option<std::time::Duration> {
        let limit = self.settings.usage_limit.as_ref()?;
        if self.is_remote() || self.settings.worktree_removed {
            return None;
        }
        if limit.resume_at_reset {
            if self.auto_resume.pending_restore || self.history_failures != 0 {
                return None;
            }
            if self.busy || self.stopping || self.account_switching {
                return Some(
                    limit
                        .resume_delay_with_floor(now, self.auto_resume.retry_after)
                        .map_or(std::time::Duration::from_secs(2), |d| {
                            d.max(std::time::Duration::from_secs(2))
                        }),
                );
            }
            let Some(resume_delay) =
                limit.resume_delay_with_floor(now, self.auto_resume.retry_after)
            else {
                // Armed but reset time is still unknown: poll snapshot periodically.
                return Some(std::time::Duration::from_secs(15));
            };
            if let Some(resets_at) = limit.resets_at
                && resets_at > now
            {
                let until_reset = std::time::Duration::from_millis((resets_at - now) as u64);
                // Wake at reset (or every 60s for countdown text) so the UI flips to
                // "即将自动继续" right on time, then schedules the final grace wait.
                return Some(
                    until_reset
                        .min(std::time::Duration::from_secs(60))
                        .min(resume_delay),
                );
            }
            return Some(resume_delay);
        }
        // Unarmed: only wake while waiting for the countdown / reset flip.
        let resets_at = limit.resets_at?;
        (resets_at > now)
            .then(|| std::time::Duration::from_millis((resets_at - now).min(60_000) as u64))
    }

    /// Re-evaluates wall-clock reset timing after system wake, restart, or window focus.
    pub(crate) fn wake_usage_resume(&mut self, cx: &mut Context<Self>) {
        if self.settings.usage_limit.is_none() || crate::shell::exit::in_progress(cx) {
            self.usage_clock = None;
            return;
        }
        self.tick_usage(cx);
        self.sync_usage_clock(cx);
    }

    pub(super) fn tick_usage(&mut self, cx: &mut Context<Self>) {
        let Some(limit) = self.settings.usage_limit.clone() else {
            self.usage_clock = None;
            return;
        };
        let now = usage::now_ms();
        if let Some(key) = self.usage_key() {
            if limit.resets_at.is_none()
                && let Some(center) = crate::accounts::get(cx)
            {
                center.update(cx, |center, cx| {
                    center.refresh_unreferenced(key.clone(), false, cx)
                });
            }
            let snapshot_reset = crate::accounts::get(cx).and_then(|center| {
                let state = center.read(cx).usage.get(&key)?;
                let snap = state.snapshot.as_ref()?;
                let at = snap.exhausted_reset()?;
                Some((at, snap.updated_at))
            });
            if let Some((at, updated_at)) = snapshot_reset {
                let should_adopt = match limit.resets_at {
                    None => true,
                    Some(current) => {
                        at > now
                            && updated_at > 0
                            && ((at > current && (at - current) >= 5_000)
                                || (current > now
                                    && updated_at >= current.saturating_sub(3_600_000)
                                    && (at - current).abs() >= 5_000))
                    }
                };
                if should_adopt
                    && let Some(current) = self.settings.usage_limit.as_mut()
                    && current.resets_at != Some(at)
                {
                    current.resets_at = Some(at);
                    self.save_settings(cx);
                }
            }
        }
        if !self.is_remote()
            && !self.settings.worktree_removed
            && !crate::shell::exit::in_progress(cx)
            && self.settings.usage_limit.as_ref().is_some_and(|l| {
                l.resume_due_with_floor(now, self.busy, self.auto_resume.retry_after)
            })
        {
            self.resume_usage_auto(cx);
        }
        cx.notify();
    }
    pub(crate) fn resume_usage(&mut self, cx: &mut Context<Self>) {
        self.resume_usage_inner(false, cx);
    }
    pub(super) fn resume_usage_auto(&mut self, cx: &mut Context<Self>) {
        self.resume_usage_inner(true, cx);
    }
    fn resume_usage_inner(&mut self, automatic: bool, cx: &mut Context<Self>) {
        if self.settings.worktree_removed {
            return;
        }
        if automatic && crate::shell::exit::in_progress(cx) {
            self.usage_clock = None;
            return;
        }
        if self.history_failures != 0 {
            if !automatic && !self.loading {
                self.retry_history_load(cx);
            }
            return;
        }
        if automatic && self.resume_blocked_by_draft(cx) {
            self.sync_usage_clock(cx);
            return;
        }
        if self.needs_history_restore() {
            if automatic {
                if self.auto_resume.pending_restore {
                    return;
                }
                // The load completion re-arms the clock. Never leave a
                // callback in history_actions when a read fails.
                self.auto_resume.pending_restore = true;
                self.load(cx);
            } else {
                self.auto_resume.clear();
                self.defer_history_action(|this, cx| this.resume_usage_inner(false, cx), cx);
            }
            return;
        }
        if self.busy || self.stopping || self.account_switching {
            if automatic {
                self.sync_usage_clock(cx);
            }
            return;
        }
        if automatic
            && !self
                .settings
                .usage_limit
                .as_ref()
                .is_some_and(|l| l.resume_at_reset)
        {
            return;
        }
        if self.settings.usage_limit.take().is_none() {
            return;
        }
        self.usage_clock = None;
        if automatic {
            self.auto_resume.in_flight = true;
            self.auto_resume.started_at = Some(usage::now_ms());
            self.auto_resume.attempts = self.auto_resume.attempts.saturating_add(1);
            self.auto_resume.retry_after = None;
            self.auto_resume.pending_restore = false;
        } else {
            self.auto_resume.clear();
        }
        self.status = "Ready".into();
        self.follow_ups.state.paused = false;
        for message in &mut self.follow_ups.state.messages {
            message.error = None;
        }
        self.save_settings(cx);
        self.save_follow_ups(cx);
        if self.settings.mono.is_some() {
            let _ = self.mono_take_failures();
            cx.emit(UsageResumed::default());
            cx.emit(SessionChanged);
            cx.notify();
            return;
        }
        self.launch_separate_prompt(
            "Continue from where you left off.".into(),
            Vec::new(),
            false,
            cx,
        );
        cx.emit(SessionChanged);
        cx.notify();
    }
    pub(super) fn recover_usage_after_model_change(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.stopping || self.settings.usage_limit.take().is_none() {
            return;
        }
        self.auto_resume.clear();
        self.usage_clock = None;
        self.status = "Ready".into();
        self.follow_ups.state.paused = false;
        for message in &mut self.follow_ups.state.messages {
            message.error = None;
        }
        self.save_settings(cx);
        self.save_follow_ups(cx);
        if self.settings.mono.is_some() && self.mono_ui.pending.is_empty() {
            cx.emit(UsageResumed::default());
        }
        cx.emit(SessionChanged);
        cx.notify();
    }
    /// Moves this conversation to another account in place. A limited
    /// session resumes on the new account; an idle one just waits for the
    /// next message there.
    pub(crate) fn switch_account(&mut self, profile: Profile, cx: &mut Context<Self>) {
        if self.busy || self.account_selection_blocked() {
            return Self::account_switch_failed("accounts.switch_busy", cx);
        }
        if self.needs_history_restore() {
            self.defer_history_action(move |this, cx| this.switch_account(profile, cx), cx);
            return;
        }
        if self.settings.account.id == profile.id {
            self.pin_manual_account();
            return;
        }
        let limit = self.account_recovery_limit(cx);
        let limited = limit.is_some();
        if limited {
            self.settings.usage_limit = limit;
        }
        self.transfer_to_account(profile, limited, None, None, cx);
    }
    /// Automatic Codex space switch: reuses the exact same session transfer /
    /// handoff pipeline as manual switching, leaves project defaults untouched,
    /// posts a one-line notice, and either resends or continues without duplicating work.
    pub(super) fn auto_switch_codex_account(
        &mut self,
        profile: Profile,
        notice: String,
        action: AutoSwitchAction,
        cx: &mut Context<Self>,
    ) {
        if self.busy
            || self.stopping
            || self.account_switching
            || self.settings.account.id == profile.id
        {
            return;
        }
        self.transfer_to_account(profile, false, Some(notice), Some(action), cx);
    }
    fn transfer_to_account(
        &mut self,
        profile: Profile,
        limited: bool,
        auto_notice: Option<String>,
        auto_action: Option<AutoSwitchAction>,
        cx: &mut Context<Self>,
    ) {
        let is_auto = auto_action.is_some();
        self.attach_account(cx);
        let from = self.settings.account.clone();
        let thread = self.summary.provider_id.clone();
        let expected = thread.clone();
        let project = self.summary.cwd.clone();
        let kind = Kind::from_id(&self.summary.provider);
        let can_transfer = !(kind == Kind::Codex && self.settings.mono.is_some());
        let to = profile.clone();
        self.account_switching = true;
        let work = cx.background_executor().spawn(async move {
            thread
                .as_ref()
                .is_some_and(|id| can_transfer && from.transfer(&to, kind, id).is_ok())
        });
        let old = self.settings.account.id.clone();
        cx.spawn(async move |this, cx| {
            let carried = work.await;
            let _ = this.update(cx, |this, cx| {
                this.account_switching = false;
                if this.busy
                    || this.account_selection_blocked()
                    || this.summary.provider != kind.id()
                    || this.summary.cwd != project
                    || (limited && this.settings.usage_limit.is_none())
                    || this.settings.account.id != old
                    || this.summary.provider_id != expected
                    || crate::accounts::get(cx)
                        .is_some_and(|center| !center.read(cx).book.exists(kind, &profile.id))
                {
                    this.sync_usage_clock(cx);
                    return Self::account_switch_failed("accounts.switch_stale", cx);
                }
                if !is_auto {
                    this.pin_manual_account();
                }
                if !carried && (this.summary.has_messages || this.summary.provider_id.is_some()) {
                    if this.settings.pending_provider_switch.is_none() {
                        this.settings.pending_provider_switch =
                            Some(monocode_core::agent::ProviderSwitch {
                                from: this.summary.provider.clone(),
                                model_label: this.model_label().to_string(),
                                cwd: this.execution_cwd().to_owned(),
                                model: this.model.clone(),
                                model_settings: this.settings.model_settings.clone(),
                                effort: this.settings.effort.clone(),
                                fast: this.settings.fast,
                                service_tier: this.settings.service_tier.clone(),
                                thinking: this.settings.thinking,
                                skip_outgoing_recap: limited || is_auto,
                                account: this.settings.account.clone(),
                                provider_id: this.summary.provider_id.clone(),
                            });
                    }
                    this.summary.provider_id = None;
                    let store = this.store.clone();
                    let id = this.summary.id;
                    let expected = expected.clone();
                    let writes = this.writes.clone();
                    let reset = cx.background_executor().spawn(async move {
                        writes.settle(&store);
                        locked(&store)?.reset_provider_id_if(id, expected.as_deref())
                    });
                    Self::check_account_save(reset, cx);
                    this.settings.handoff = Some(monocode_core::agent::Handoff {
                        from: this.summary.provider.clone(),
                        brief: monocode_core::response::handoff(
                            this.transcript.read(cx).source_rows(),
                        ),
                    });
                } else if carried && let Some(id) = &this.summary.provider_id {
                    monocode_core::provider::forget_session(
                        kind,
                        id,
                        &old,
                        Path::new(this.execution_cwd()),
                    );
                }
                this.settings.account = profile;
                this.catalog.clear();
                this.resolved_model = None;
                this.refresh_catalog(cx);
                Self::check_account_save(this.save_settings_task(cx), cx);
                if let Some(notice) = auto_notice {
                    this.append_system_notice(notice, cx);
                }
                if let Some(action) = auto_action {
                    this.settings.usage_limit = None;
                    this.status = "Ready".into();
                    this.follow_ups.state.paused = false;
                    this.save_settings(cx);
                    match action {
                        AutoSwitchAction::LaunchPending(pending) => {
                            this.settings.mono_message_id = pending.mono_message_id;
                            this.settings.mono_sent_at = pending.mono_sent_at;
                            this.settings.internal_message = pending.internal_message;
                            this.launch_separate_prompt(
                                pending.prompt,
                                pending.attachments,
                                true,
                                cx,
                            );
                        }
                        AutoSwitchAction::ResendOriginal(prompt, attachments) => {
                            if this.settings.mono.is_some() {
                                cx.emit(UsageResumed {
                                    resend: Some((prompt, attachments)),
                                });
                            } else {
                                this.launch_separate_prompt(prompt, attachments, true, cx);
                            }
                        }
                        AutoSwitchAction::Continue => {
                            if this.settings.mono.is_some() {
                                cx.emit(UsageResumed::default());
                            } else {
                                this.launch_separate_prompt(
                                    "Continue from where you left off.".into(),
                                    Vec::new(),
                                    true,
                                    cx,
                                );
                            }
                        }
                    }
                    cx.emit(SessionChanged);
                    cx.notify();
                } else if limited {
                    this.resume_usage(cx);
                } else {
                    cx.emit(SessionChanged);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }
    pub(crate) fn account_unavailable(&mut self, cx: &mut Context<Self>) {
        self.stop_if_busy(cx);
        self.follow_ups.state.paused = true;
        self.follow_ups.requested = None;
        self.save_follow_ups(cx);
        self.catalog_epoch += 1;
        self.catalog.clear();
        self.status = crate::i18n::t("accounts.signed_out_status").into();
        cx.notify();
    }
    pub(crate) fn account_authenticated(&mut self, cx: &mut Context<Self>) {
        self.attach_account(cx);
        self.refresh_catalog(cx);
        cx.notify();
    }
    pub(super) fn usage_notice(&self, mono: bool, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.account_switching && self.settings.usage_limit.is_none() {
            return Some(
                div()
                    .id("account-switch-status")
                    .role(Role::Status)
                    .text_size(px(11.))
                    .text_color(content(0.65))
                    .child(crate::i18n::t("accounts.switching"))
                    .into_any_element(),
            );
        }
        let limit = self.settings.usage_limit.as_ref()?;
        let now = usage::now_ms();
        let waiting = limit.waiting(now);
        let armed = limit.resume_at_reset;
        let switching = self.account_switching;
        let kind = Kind::from_id(&self.summary.provider);
        let reset = usage_reset_label(limit, now);
        let codex_multi_reset = (kind == Kind::Codex)
            .then(|| {
                crate::accounts::get(cx).and_then(|center| {
                    let entries = center.read(cx).codex_exhausted_space_resets(
                        &self.settings.account.id,
                        limit.resets_at,
                        now,
                    );
                    if entries.len() < 2 {
                        return None;
                    }
                    let parts: Vec<String> = entries
                        .into_iter()
                        .map(|(name, at)| {
                            let timing = at
                                .and_then(|at| {
                                    usage_reset_label(
                                        &Limit {
                                            resets_at: Some(at),
                                            resume_at_reset: false,
                                        },
                                        now,
                                    )
                                })
                                .unwrap_or_else(|| {
                                    crate::i18n::t("accounts.space.reset_unknown").to_owned()
                                });
                            format!("{name}（{timing}）")
                        })
                        .collect();
                    Some(crate::i18n::tf(
                        "accounts.space.all_exhausted_resets",
                        &[("details", &parts.join(" · "))],
                    ))
                })
            })
            .flatten();
        let reset_display = codex_multi_reset.or(reset);
        let mut controls = div()
            .flex()
            .when(!mono, |d| d.flex_shrink_0())
            .items_center()
            .gap(px(if mono { 12. } else { 8. }))
            .when(mono, |d| d.flex_wrap().gap_y(px(6.)))
            .when(mono, |d| {
                d.child(
                    usage_button(
                        "usage-model-picker",
                        crate::i18n::t("run.choose_model"),
                        false,
                        switching,
                        true,
                    )
                    .h(px(26.))
                    .gap(px(4.))
                    .text_size(px(11.))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(content(1.))
                    .bg(content(0.1))
                    .child(crate::i18n::t("run.choose_model"))
                    .child(icon("chevron-down", 11.).text_color(content(0.5)))
                    .when(!switching, |d| {
                        d.on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_menu(ComposerMenu::Model, window, cx)
                        }))
                    }),
                )
            });
        if monocode_core::accounts::supports_profiles(kind)
            && crate::accounts::get(cx).is_some_and(|center| {
                center
                    .read(cx)
                    .book
                    .list(kind)
                    .iter()
                    .any(|a| a.id != self.settings.account.id)
            })
        {
            controls = controls.child(
                usage_button(
                    "usage-account-picker",
                    crate::i18n::t("accounts.choose_another"),
                    false,
                    switching,
                    mono,
                )
                .relative()
                .gap(px(4.))
                .when(mono, |d| {
                    d.h(px(26.))
                        .text_size(px(11.))
                        .text_color(content(1.))
                        .bg(content(0.1))
                })
                .child(self.account_anchor.probe())
                .child(if switching {
                    crate::i18n::t("accounts.switching")
                } else if mono {
                    crate::i18n::t("accounts.choose_another")
                } else {
                    crate::i18n::t("accounts.switch_account")
                })
                .child(icon("chevron-down", 12.).text_color(content(0.5)))
                .when(!switching, |d| {
                    d.on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_menu(ComposerMenu::Account, window, cx)
                    }))
                }),
            );
        }
        let starting_soon = limit.resume_pending(now);
        let persistent = self.always_resume();
        let resume = if persistent {
            crate::i18n::t(if !armed {
                "accounts.auto_resume_paused"
            } else if self.history_failures >= MAX_AUTO_RESUME_ATTEMPTS {
                "accounts.auto_resume_history"
            } else if self.resume_blocked_by_draft(cx) {
                "accounts.auto_resume_draft"
            } else {
                "accounts.auto_resume_always"
            })
        } else if waiting {
            if armed {
                crate::i18n::t("accounts.resuming_at_reset")
            } else {
                crate::i18n::t("accounts.resume_at_reset")
            }
        } else if starting_soon {
            crate::i18n::t("accounts.resuming_soon")
        } else {
            crate::i18n::t("accounts.resume")
        };
        let armed_visual = persistent || armed;
        controls = controls
            .when(starting_soon || (persistent && !waiting), |controls| {
                controls.child(
                    usage_button(
                        "resume-usage-now",
                        crate::i18n::t("accounts.resume_now"),
                        false,
                        switching,
                        false,
                    )
                    .when(mono, |d| d.text_color(content(0.6)))
                    .child(
                        icon("play", 14.)
                            .text_color(content(if mono { 0.6 } else { 0.55 }))
                            .group_hover("resume-usage-now", |s| s.text_color(content(1.))),
                    )
                    .child(crate::i18n::t("accounts.resume_now"))
                    .when(!switching, |d| {
                        d.on_click(cx.listener(|this, _, _, cx| this.resume_usage(cx)))
                    }),
                )
            })
            .child(
                usage_button(
                    "resume-usage-limit",
                    if armed_visual {
                        crate::i18n::t("accounts.cancel_auto_resume")
                    } else {
                        resume
                    },
                    armed_visual,
                    switching,
                    false,
                )
                .when(mono && !armed_visual, |d| d.text_color(content(0.6)))
                .child(
                    icon(
                        if waiting || starting_soon {
                            "clock"
                        } else {
                            "play"
                        },
                        14.,
                    )
                    .text_color(if armed_visual {
                        gpui::rgb(AMBER_400).into()
                    } else {
                        content(if mono { 0.6 } else { 0.55 })
                    })
                    .group_hover("resume-usage-limit", |s| s.text_color(content(1.))),
                )
                .child(resume)
                .when(!switching, |d| {
                    d.on_click(cx.listener(move |this, _, _, cx| {
                        if this.always_resume() {
                            this.set_usage_resume_at_reset(false, cx);
                        } else if waiting || starting_soon {
                            if let Some(limit) = &this.settings.usage_limit {
                                let enabled = !limit.resume_at_reset;
                                this.set_usage_resume_at_reset(enabled, cx);
                            }
                        } else {
                            this.resume_usage(cx);
                        }
                    }))
                }),
            )
            .when(!mono, |controls| {
                controls.child(
                    usage_button(
                        "dismiss-usage-limit",
                        crate::i18n::t("run.dismiss_limit"),
                        false,
                        false,
                        false,
                    )
                    .w(px(24.))
                    .px_0()
                    .child(
                        icon("close", 14.)
                            .text_color(content(0.55))
                            .group_hover("dismiss-usage-limit", |s| s.text_color(content(1.))),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.auto_resume.clear();
                        this.usage_clock = None;
                        this.settings.usage_limit = None;
                        this.save_settings(cx);
                        cx.notify();
                    })),
                )
            });
        let heading = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(8.))
            .whitespace_nowrap()
            .child(icon("gauge", 14.).text_color(gpui::rgb(AMBER_400)))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(content(0.85))
                    .child(if mono {
                        crate::i18n::tf("run.provider_limit", &[("provider", kind.label())])
                    } else {
                        crate::i18n::t("run.limit_reached").into()
                    }),
            );
        let notice = div()
            .id("usage-limit-notice")
            .debug_selector(|| "usage-limit-notice".into())
            .role(Role::Status)
            .aria_label(crate::i18n::t("run.limit_reached"))
            .text_size(px(12.))
            .line_height(px(16.))
            .text_color(content(if mono { 0.6 } else { 0.55 }));
        Some(if mono {
            notice
                .mx(px(6.))
                .mb(px(8.))
                .rounded(px(8.))
                .border_1()
                .border_color(tint(AMBER_400, 0.2))
                .bg(tint(AMBER_400, 0.06))
                .px(px(12.))
                .py(px(10.))
                .child(heading)
                .child(
                    div()
                        .pl(px(22.))
                        .child(
                            div()
                                .mt(px(4.))
                                .text_size(px(12.))
                                .line_height(px(19.5))
                                .text_color(content(0.6))
                                .child(crate::i18n::t("run.saved_keep_going")),
                        )
                        .children(
                            reset_display.clone().map(|label| {
                                div().mt(px(4.)).text_color(content(0.45)).child(label)
                            }),
                        )
                        .child(controls.mt(px(8.))),
                )
                .into_any_element()
        } else {
            notice
                .px(px(8.))
                .child(
                    div()
                        .id("usage-limit-banner")
                        .debug_selector(|| "usage-limit-banner".into())
                        .h(px(32.))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .rounded_t(px(10.))
                        .border_1()
                        .border_b_0()
                        .border_color(tint(AMBER_400, 0.25))
                        .bg(tint(AMBER_400, 0.1))
                        .px(px(8.))
                        .child(heading)
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .child(reset_display.unwrap_or_default()),
                        )
                        .child(controls),
                )
                .into_any_element()
        })
    }
}

fn usage_button(
    id: &'static str,
    label: &'static str,
    primary: bool,
    disabled: bool,
    raised: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .debug_selector(move || id.into())
        .group(id)
        .role(Role::Button)
        .aria_label(label)
        .h(px(24.))
        .px(px(6.))
        .rounded_md()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .text_size(px(12.))
        .line_height(px(16.))
        .whitespace_nowrap()
        .text_color(if primary {
            gpui::rgb(AMBER_400).into()
        } else {
            content(0.55)
        })
        .when(disabled, |d| d.opacity(0.45))
        .when(!disabled, |d| {
            d.cursor_pointer().hover(move |s| {
                s.bg(content(if raised { 0.15 } else { 0.1 }))
                    .text_color(content(1.))
            })
        })
}

/// Shared reset wording for desktop and its paired phone.
pub(super) fn usage_reset_label(limit: &Limit, now: i64) -> Option<String> {
    limit.resets_at.map(|at| {
        if at <= now {
            return crate::i18n::t("accounts.limit_has_reset").to_owned();
        }
        let when = chrono::DateTime::from_timestamp_millis(at)
            .map(|d| {
                let local = d.with_timezone(&chrono::Local);
                let today = chrono::Local::now().date_naive() == local.date_naive();
                local
                    .format(if today { "%H:%M" } else { "%b %-d, %-I:%M %p" })
                    .to_string()
            })
            .unwrap_or_default();
        let countdown = crate::i18n::usage::compact(
            &usage::Window {
                used_percent: 100.,
                group: None,
                minutes: 300,
                resets_at: Some(at),
            }
            .countdown(now),
        );
        crate::i18n::tf(
            "accounts.resets_at",
            &[("when", &when), ("countdown", &countdown)],
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn account_recovery_uses_the_terminal_limit_without_reviving_an_older_failure(
        cx: &mut gpui::TestAppContext,
    ) {
        use monocode_core::transcript::Row;
        let store = Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        ));
        let summary = locked(&store)
            .unwrap()
            .create("claude", "/fixture")
            .unwrap();
        let view = cx.new(|cx| Conversation::new(summary, store, cx));
        view.update(cx, |view, cx| {
            let row = |role: &str, text: &str| Row {
                role: role.into(),
                text: text.into(),
                first: true,
                sent_at: None,
            };
            for role in ["error", "system"] {
                view.transcript.update(cx, |v, cx| {
                    v.patch(
                        0,
                        vec![row("user", "Keep going"), row(role, "rate_limit")],
                        cx,
                    );
                });
                assert!(view.account_recovery_limit(cx).is_some());
            }
            view.transcript.update(cx, |v, cx| {
                v.patch(
                    2,
                    vec![row("user", "Try again"), row("assistant", "Completed")],
                    cx,
                );
            });
            assert!(view.account_recovery_limit(cx).is_none());
            view.transcript.update(cx, |v, cx| {
                v.patch(4, vec![row("system", "Network timeout")], cx);
            });
            assert!(view.account_recovery_limit(cx).is_none());
        });
    }

    #[gpui::test]
    fn claude_limit_code_opens_recovery_and_preserves_the_reported_reset(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        ));
        let summary = locked(&store)
            .unwrap()
            .create("claude", "/fixture")
            .unwrap();
        let view = cx.new(|cx| Conversation::new(summary, store, cx));
        view.update(cx, |view, cx| {
            view.status = "rate_limit".into();
            view.detect_usage_limit(cx);
            assert!(view.settings.usage_limit.is_some());
            assert!(view.follow_ups.state.paused);
            let reported = Limit {
                resets_at: Some(usage::now_ms() + 3_600_000),
                resume_at_reset: false,
            };
            view.settings.usage_limit = Some(reported.clone());
            view.detect_usage_limit(cx);
            assert_eq!(view.settings.usage_limit, Some(reported));
        });
    }

    #[gpui::test]
    fn usage_banner_matches_the_composer_and_can_arm_cancel_and_dismiss(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        ));
        let mut summary = locked(&store)
            .unwrap()
            .create("claude", "/fixture")
            .unwrap();
        summary.has_messages = true;
        let id = summary.id;
        let saved = store.clone();
        let window = cx.update(|cx| {
            crate::accounts::install(store.clone(), cx);
            crate::accounts::get(cx).unwrap().update(cx, |center, _| {
                center.book.add(Kind::Claude, "Other account").unwrap();
            });
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, store, cx);
                    view.loaded = true;
                    view.status = "Claude Code reached its usage limit.".into();
                    view.settings.usage_limit = Some(Limit {
                        resets_at: Some(usage::now_ms() + 3_600_000),
                        resume_at_reset: false,
                    });
                    view
                })
            })
            .unwrap()
        });
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.refresh().unwrap();
        let banner = visual.debug_bounds("usage-limit-banner").unwrap();
        let composer = visual.debug_bounds("composer-box").unwrap();
        let resume = visual.debug_bounds("resume-usage-limit").unwrap();
        let account = visual.debug_bounds("usage-account-picker").unwrap();
        let dismiss = visual.debug_bounds("dismiss-usage-limit").unwrap();
        assert_eq!(banner.size.height, px(32.));
        assert_eq!(resume.size.height, px(24.));
        assert_eq!(dismiss.size, gpui::size(px(24.), px(24.)));
        assert_eq!(banner.bottom(), composer.top());
        assert_eq!(banner.left(), composer.left() + px(8.));
        assert_eq!(banner.right(), composer.right() - px(8.));
        assert_eq!(account.right() + px(8.), resume.left());
        assert_eq!(resume.right() + px(8.), dismiss.left());
        assert!(visual.debug_bounds("usage-model-picker").is_none());
        assert!(visual.debug_bounds("provider-status").is_none());

        visual.simulate_click(resume.center(), Default::default());
        assert!(
            window
                .update(visual, |v, _, _| v
                    .settings
                    .usage_limit
                    .as_ref()
                    .unwrap()
                    .resume_at_reset)
                .unwrap()
        );
        assert!(
            locked(&saved)
                .unwrap()
                .agent_settings(id)
                .unwrap()
                .unwrap()
                .usage_limit
                .unwrap()
                .resume_at_reset
        );
        visual.refresh().unwrap();
        let resume = visual.debug_bounds("resume-usage-limit").unwrap();
        visual.simulate_click(resume.center(), Default::default());
        assert!(
            !window
                .update(visual, |v, _, _| v
                    .settings
                    .usage_limit
                    .as_ref()
                    .unwrap()
                    .resume_at_reset)
                .unwrap()
        );

        // Unknown or elapsed reset times keep a manual Resume control and the
        // same right-aligned actions, as in React's composer variant.
        for resets_at in [None, Some(usage::now_ms() - 1_000)] {
            window
                .update(visual, |v, _, cx| {
                    v.settings.usage_limit.as_mut().unwrap().resets_at = resets_at;
                    cx.notify();
                })
                .unwrap();
            visual.refresh().unwrap();
            assert_eq!(
                visual.debug_bounds("resume-usage-limit").unwrap().right(),
                resume.right()
            );
        }
        visual.simulate_click(dismiss.center(), Default::default());
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("usage-limit-notice").is_none());
        assert!(
            window
                .update(visual, |v, _, _| v.settings.usage_limit.is_none())
                .unwrap()
        );
    }

    #[gpui::test]
    fn subscription_limits_persist_and_release_a_mono_only_once_when_armed(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        ));
        let summary = locked(&store).unwrap().create("codex", "/fixture").unwrap();
        let id = summary.id;
        let view = cx.new(|cx| Conversation::new(summary, store.clone(), cx));
        cx.run_until_parked();
        view.update(cx, |v, cx| {
            v.settings.mono = Some(monocode_core::agent::MonoContext {
                mono: Default::default(),
                root: "/fixture".into(),
                executable: "/fixture/binary".into(),
            });
            v.status = "Usage limit reached: Fixture subscription exhausted".into();
            v.detect_usage_limit(cx);
            assert!(v.settings.usage_limit.is_some());
            assert!(v.follow_ups.state.paused);
        });
        cx.run_until_parked();
        assert!(
            locked(&store)
                .unwrap()
                .agent_settings(id)
                .unwrap()
                .unwrap()
                .usage_limit
                .is_some()
        );
        let resumed = std::rc::Rc::new(std::cell::Cell::new(0));
        cx.update(|cx| {
            let count = resumed.clone();
            cx.subscribe(&view, move |_, _: &UsageResumed, _| {
                count.set(count.get() + 1)
            })
            .detach();
        });
        view.update(cx, |v, cx| {
            v.settings.usage_limit.as_mut().unwrap().resets_at = Some(usage::now_ms() - 31_000);
            v.tick_usage(cx);
            assert!(v.settings.usage_limit.is_some());
            v.settings.usage_limit.as_mut().unwrap().resume_at_reset = true;
            v.tick_usage(cx);
            assert!(v.settings.usage_limit.is_none());
            v.tick_usage(cx);
        });
        cx.run_until_parked();
        assert_eq!(resumed.get(), 1);
    }

    #[gpui::test]
    fn codex_auto_switch_resends_only_when_no_work_occurred_and_switches_at_most_once(
        cx: &mut gpui::TestAppContext,
    ) {
        use monocode_core::{
            accounts::{CodexSpace, Identity},
            tool::{ToolCall, ToolState},
            transcript::Row,
            usage::{Snapshot, Window},
        };

        let store = Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        ));
        let now = usage::now_ms();
        let make_identity = |plan: &str, ws: Option<&str>, space_id: &str| {
            let (kind, plan_label) = CodexSpace::classify_plan(Some(plan));
            Identity {
                email: Some("dev@example.test".into()),
                name: None,
                plan: plan_label.clone(),
                organization: None,
                codex_space: Some(CodexSpace {
                    kind,
                    plan_raw: Some(plan.into()),
                    plan_label,
                    workspace_name: ws.map(String::from),
                    source_conflict: false,
                    space_id: Some(space_id.into()),
                    user_id: Some("uid-example-1".into()),
                }),
            }
        };
        let make_cached = |used: f64, resets_at: i64| crate::accounts::Cached {
            snapshot: Some(Snapshot {
                windows: vec![Window {
                    used_percent: used,
                    group: None,
                    minutes: 300,
                    resets_at: Some(resets_at),
                }],
                updated_at: now - 5_000,
                ..Default::default()
            }),
            ..Default::default()
        };

        let alt_id = cx.update(|cx| {
            cx.set_global(crate::settings::Preferences::default());
            crate::accounts::install(store.clone(), cx);
            let center = crate::accounts::get(cx).unwrap();
            center.update(cx, |center, _| {
                let alt = center.book.add(Kind::Codex, "Business").unwrap();
                center.identities.insert(
                    (Kind::Codex, monocode_core::accounts::DEFAULT.into()),
                    make_identity("team", Some("Demo Team"), "space-biz-1"),
                );
                center.identities.insert(
                    (Kind::Codex, alt.id.clone()),
                    make_identity("plus", None, "space-personal-2"),
                );
                let def_key = crate::accounts::Key::new(
                    Kind::Codex,
                    center.profile(monocode_core::accounts::DEFAULT),
                    None,
                );
                let alt_key = crate::accounts::Key::new(Kind::Codex, center.profile(&alt.id), None);
                center
                    .usage
                    .insert(def_key, make_cached(100., now + 600_000));
                center
                    .usage
                    .insert(alt_key, make_cached(15., now + 600_000));
                alt.id
            })
        });

        // Case 1: Mono turn rejected by quota BEFORE any tool call or output -> resends original prompt.
        let summary_zero = locked(&store).unwrap().create("codex", "/fixture").unwrap();
        let view_zero = cx.new(|cx| Conversation::new(summary_zero, store.clone(), cx));
        let received_zero = std::rc::Rc::new(std::cell::RefCell::new(Vec::<Option<String>>::new()));
        cx.update(|cx| {
            let log = received_zero.clone();
            cx.subscribe(&view_zero, move |_, event: &UsageResumed, _| {
                log.borrow_mut()
                    .push(event.resend.as_ref().map(|(text, _)| text.clone()));
            })
            .detach();
        });
        view_zero.update(cx, |v, cx| {
            v.loaded = true;
            v.summary.has_messages = true;
            v.settings.mono = Some(monocode_core::agent::MonoContext {
                mono: Default::default(),
                root: "/fixture".into(),
                executable: "/fixture/binary".into(),
            });
            v.transcript.update(cx, |t, cx| {
                t.patch(
                    0,
                    vec![
                        Row {
                            role: "user".into(),
                            text: "Run check".into(),
                            first: true,
                            sent_at: None,
                        },
                        Row {
                            role: "assistant".into(),
                            text: String::new(),
                            first: true,
                            sent_at: None,
                        },
                        Row {
                            role: "error".into(),
                            text: "Usage limit reached: quota exhausted".into(),
                            first: true,
                            sent_at: None,
                        },
                    ],
                    cx,
                );
            });
            v.codex_auto_switch.active_turn_prompt = Some(("Run check".into(), Vec::new()));
            v.codex_auto_switch.active_turn_explicit_limit = true;
            v.status = "Usage limit reached: quota exhausted".into();
            v.detect_usage_limit(cx);
        });
        cx.run_until_parked();
        view_zero.update(cx, |v, cx| {
            assert_eq!(v.settings.account.id, alt_id);
            assert!(v.settings.usage_limit.is_none());
            assert!(v.codex_auto_switch.auto_switch_used_for_message);
            assert!(v.transcript.read(cx).source_rows().iter().any(|row| {
                row.role == "system"
                    && row.text.contains("Business · Demo Team")
                    && row.text.contains("个人 · Plus")
            }));
            // Project default was NOT silently changed.
            let center = crate::accounts::get(cx).unwrap();
            assert_eq!(
                center.read(cx).book.selected(Kind::Codex, "/fixture"),
                monocode_core::accounts::DEFAULT
            );
            // Second quota error on the SAME message MUST stop (no ping-pong back to default).
            v.codex_auto_switch.active_turn_explicit_limit = true;
            v.status = "Usage limit reached: second space also exhausted".into();
            v.detect_usage_limit(cx);
            assert_eq!(v.settings.account.id, alt_id);
            assert!(v.settings.usage_limit.is_some());
        });
        assert_eq!(*received_zero.borrow(), vec![Some("Run check".to_string())]);

        // Case 2: Turn already ran a tool call -> switches & continues WITHOUT resending original prompt.
        let summary_tool = locked(&store).unwrap().create("codex", "/fixture").unwrap();
        let view_tool = cx.new(|cx| Conversation::new(summary_tool, store.clone(), cx));
        let received_tool = std::rc::Rc::new(std::cell::RefCell::new(Vec::<Option<String>>::new()));
        cx.update(|cx| {
            let log = received_tool.clone();
            cx.subscribe(&view_tool, move |_, event: &UsageResumed, _| {
                log.borrow_mut()
                    .push(event.resend.as_ref().map(|(text, _)| text.clone()));
            })
            .detach();
        });
        view_tool.update(cx, |v, cx| {
            v.loaded = true;
            v.summary.has_messages = true;
            v.settings.mono = Some(monocode_core::agent::MonoContext {
                mono: Default::default(),
                root: "/fixture".into(),
                executable: "/fixture/binary".into(),
            });
            let mut call = ToolCall::new("t1", "Bash");
            call.state = ToolState::Running;
            v.transcript.update(cx, |t, cx| {
                t.patch(
                    0,
                    vec![
                        Row {
                            role: "user".into(),
                            text: "Deploy now".into(),
                            first: true,
                            sent_at: None,
                        },
                        Row {
                            role: "tool".into(),
                            text: serde_json::to_string(&call).unwrap(),
                            first: true,
                            sent_at: None,
                        },
                    ],
                    cx,
                );
            });
            v.codex_auto_switch.active_turn_prompt = Some(("Deploy now".into(), Vec::new()));
            v.codex_auto_switch.active_turn_explicit_limit = true;
            v.status = "Usage limit reached: mid-turn quota exhausted".into();
            v.detect_usage_limit(cx);
        });
        cx.run_until_parked();
        view_tool.update(cx, |v, _| {
            assert_eq!(v.settings.account.id, alt_id);
        });
        assert_eq!(*received_tool.borrow(), vec![None]);

        // Case 3: Manual account pin prevents overriding user's choice for this message.
        let summary_pin = locked(&store).unwrap().create("codex", "/fixture").unwrap();
        let view_pin = cx.new(|cx| Conversation::new(summary_pin, store.clone(), cx));
        view_pin.update(cx, |v, cx| {
            v.loaded = true;
            v.pin_manual_account();
            v.codex_auto_switch.turn_account_pinned =
                std::mem::take(&mut v.codex_auto_switch.manual_account_pin);
            assert!(!v.try_pre_send_codex_auto_switch("Keep current space", cx));
            assert_eq!(v.settings.account.id, monocode_core::accounts::DEFAULT);
            v.status = "Usage limit reached".into();
            v.detect_usage_limit(cx);
            assert_eq!(v.settings.account.id, monocode_core::accounts::DEFAULT);
            assert!(v.settings.usage_limit.is_some());
        });

        // Case 4: Setting disabled -> never auto-switches.
        cx.update(|cx| {
            cx.update_global::<crate::settings::Preferences, _>(|p, _| {
                p.auto_switch_codex_space = false;
            });
        });
        let summary_off = locked(&store).unwrap().create("codex", "/fixture").unwrap();
        let view_off = cx.new(|cx| Conversation::new(summary_off, store.clone(), cx));
        view_off.update(cx, |v, cx| {
            v.loaded = true;
            assert!(!v.try_pre_send_codex_auto_switch("Hello", cx));
            v.status = "Usage limit reached".into();
            v.detect_usage_limit(cx);
            assert_eq!(v.settings.account.id, monocode_core::accounts::DEFAULT);
            assert!(v.settings.usage_limit.is_some());
        });

        // Case 5: Setting re-enabled but BOTH spaces exhausted -> stops & reports both resets.
        cx.update(|cx| {
            cx.update_global::<crate::settings::Preferences, _>(|p, _| {
                p.auto_switch_codex_space = true;
            });
            let center = crate::accounts::get(cx).unwrap();
            center.update(cx, |center, _| {
                let alt_key = crate::accounts::Key::new(Kind::Codex, center.profile(&alt_id), None);
                center
                    .usage
                    .insert(alt_key, make_cached(100., now + 1_200_000));
            });
        });
        let summary_both = locked(&store).unwrap().create("codex", "/fixture").unwrap();
        let view_both = cx.new(|cx| Conversation::new(summary_both, store.clone(), cx));
        view_both.update(cx, |v, cx| {
            v.loaded = true;
            v.status = "Usage limit reached".into();
            v.detect_usage_limit(cx);
            assert_eq!(v.settings.account.id, monocode_core::accounts::DEFAULT);
            assert!(v.settings.usage_limit.is_some());
            let center = crate::accounts::get(cx).unwrap();
            let resets = center.read(cx).codex_exhausted_space_resets(
                &v.settings.account.id,
                v.settings.usage_limit.as_ref().and_then(|l| l.resets_at),
                now,
            );
            assert_eq!(resets.len(), 2);
            assert_eq!(resets[0].1, Some(now + 600_000));
            assert_eq!(resets[1].1, Some(now + 1_200_000));
        });
    }

    #[gpui::test]
    fn usage_banner_shows_starting_soon_with_immediate_and_cancel_controls(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        ));
        let mut summary = locked(&store)
            .unwrap()
            .create("claude", "/fixture")
            .unwrap();
        summary.has_messages = true;
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    let mut view = Conversation::new(summary, store, cx);
                    view.loaded = true;
                    view.status = "Claude Code reached its usage limit.".into();
                    view.settings.usage_limit = Some(Limit {
                        // Reset just passed, still inside the brief grace interval.
                        resets_at: Some(usage::now_ms() - 1_000),
                        resume_at_reset: true,
                    });
                    view
                })
            })
            .unwrap()
        });
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        visual.refresh().unwrap();

        let now_btn = visual
            .debug_bounds("resume-usage-now")
            .expect("starting-soon state offers immediate resume");
        let cancel_btn = visual
            .debug_bounds("resume-usage-limit")
            .expect("starting-soon state shows auto-resume status/cancel");
        assert!(now_btn.right() < cancel_btn.left());

        // Clicking cancel disarms auto-resume and prevents automatic firing.
        visual.simulate_click(cancel_btn.center(), Default::default());
        visual.refresh().unwrap();
        assert!(visual.debug_bounds("resume-usage-now").is_none());
        window
            .update(visual, |v, _, cx| {
                let limit = v.settings.usage_limit.as_mut().unwrap();
                assert!(!limit.resume_at_reset);
                limit.resets_at = Some(usage::now_ms() - 10_000);
                v.tick_usage(cx);
                assert!(v.settings.usage_limit.is_some());
            })
            .unwrap();
    }

    #[gpui::test]
    fn auto_resume_uses_targeted_single_shot_delay_and_zero_timer_when_idle(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        ));
        let summary = locked(&store).unwrap().create("codex", "/fixture").unwrap();
        let view = cx.new(|cx| Conversation::new(summary, store, cx));
        let resumed = std::rc::Rc::new(std::cell::Cell::new(0));
        cx.update(|cx| {
            let count = resumed.clone();
            cx.subscribe(&view, move |_, _: &UsageResumed, _| {
                count.set(count.get() + 1);
            })
            .detach();
        });
        cx.run_until_parked();

        view.update(cx, |v, cx| {
            v.loaded = true;
            v.settings.mono = Some(monocode_core::agent::MonoContext {
                mono: Default::default(),
                root: "/fixture".into(),
                executable: "/fixture/binary".into(),
            });
            // Idle session holds zero timers.
            assert!(v.usage_clock.is_none());
            assert_eq!(v.next_usage_wake_delay(1_000_000), None);

            // Armed 10s before reset wakes right at reset; at reset wakes after 5s grace.
            v.settings.usage_limit = Some(Limit {
                resets_at: Some(1_010_000),
                resume_at_reset: true,
            });
            assert_eq!(
                v.next_usage_wake_delay(1_000_000),
                Some(std::time::Duration::from_secs(10))
            );
            assert_eq!(
                v.next_usage_wake_delay(1_010_000),
                Some(std::time::Duration::from_millis(
                    Limit::RESUME_GRACE_MS as u64
                ))
            );
            assert_eq!(
                v.next_usage_wake_delay(1_015_000),
                Some(std::time::Duration::ZERO)
            );

            // Unarmed elapsed limit keeps zero timers.
            v.settings.usage_limit.as_mut().unwrap().resume_at_reset = false;
            assert_eq!(v.next_usage_wake_delay(1_015_000), None);

            // Armed past-due limit fires automatically via sync_usage_clock once and clears timer.
            v.settings.usage_limit = Some(Limit {
                resets_at: Some(usage::now_ms() - Limit::RESUME_GRACE_MS - 1_000),
                resume_at_reset: true,
            });
            v.sync_usage_clock(cx);
            assert!(v.usage_clock.is_some());
        });
        cx.run_until_parked();
        assert_eq!(resumed.get(), 1);
        view.update(cx, |v, _| {
            assert!(v.settings.usage_limit.is_none());
            assert!(v.usage_clock.is_none());
        });
    }

    #[gpui::test]
    fn armed_history_read_retries_twice_then_resumes_once(cx: &mut gpui::TestAppContext) {
        let root = std::env::temp_dir().join(monocode_core::mono::new_id());
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("restore.db");
        let store = monocode_core::store::Store::open(&path).unwrap();
        let mut summary = store.create("codex", "/fixture").unwrap();
        summary.has_messages = true;
        let settings = Settings {
            usage_limit: Some(Limit {
                resets_at: Some(usage::now_ms() - 10_000),
                resume_at_reset: true,
            }),
            ..Default::default()
        };
        store.save_agent_settings(summary.id, &settings).unwrap();
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("ALTER TABLE native_rows RENAME TO unavailable")
            .unwrap();
        let view =
            cx.new(|cx| Conversation::new(summary, Arc::new(std::sync::Mutex::new(store)), cx));
        let resumed = std::rc::Rc::new(std::cell::Cell::new(0));
        cx.update(|cx| {
            let count = resumed.clone();
            cx.subscribe(&view, move |_, _: &UsageResumed, _| {
                count.set(count.get() + 1)
            })
            .detach();
        });
        view.update(cx, |v, cx| {
            v.settings.mono = Some(monocode_core::agent::MonoContext {
                mono: Default::default(),
                root: "/fixture".into(),
                executable: "/fixture/binary".into(),
            });
            v.load(cx);
        });
        for attempt in 1..=2 {
            cx.run_until_parked();
            view.update(cx, |v, cx| {
                v.wake_usage_resume(cx);
                assert_eq!(v.history_failures, attempt);
                assert!(v.history_retry.is_some());
                assert!(!v.auto_resume.pending_restore);
                assert!(v.history_actions.is_empty());
                assert!(!v.loading);
            });
            if attempt == 2 {
                db.execute_batch("ALTER TABLE unavailable RENAME TO native_rows")
                    .unwrap();
            }
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(
                    AutoResumeState::backoff_ms(attempt) as u64,
                ));
        }
        cx.run_until_parked();
        assert_eq!(resumed.get(), 1);
        view.update(cx, |v, _| {
            assert!(v.history_loaded());
            assert!(v.history_retry.is_none());
            assert!(v.settings.usage_limit.is_none());
        });
        drop(db);
        drop(view);
        let _ = std::fs::remove_dir_all(root);
    }

    #[gpui::test]
    fn persistent_resume_survives_success_restart_second_limit_and_cancel(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        ));
        let summary = locked(&store).unwrap().create("codex", "/fixture").unwrap();
        let now = usage::now_ms();
        let view = cx.new(|cx| Conversation::new(summary.clone(), store.clone(), cx));
        let mono = monocode_core::agent::MonoContext {
            mono: Default::default(),
            root: "/fixture".into(),
            executable: "/fixture/binary".into(),
        };
        let resumed = std::rc::Rc::new(std::cell::Cell::new(0));
        for round in 0..2 {
            let view = if round == 0 {
                view.clone()
            } else {
                let reopened = cx.new(|cx| Conversation::new(summary.clone(), store.clone(), cx));
                reopened.update(cx, |v, cx| v.load(cx));
                cx.run_until_parked();
                reopened
            };
            cx.update(|cx| {
                let count = resumed.clone();
                cx.subscribe(&view, move |_, _: &UsageResumed, _| {
                    count.set(count.get() + 1);
                })
                .detach();
            });
            view.update(cx, |v, cx| {
                if round == 0 {
                    v.loaded = true;
                    assert!(!v.always_resume());
                } else {
                    assert!(v.always_resume());
                    assert!(v.settings.usage_limit.is_none());
                }
                v.settings.usage_limit = Some(Limit {
                    resets_at: Some(now + 3_600_000 * (round + 1)),
                    resume_at_reset: false,
                });
                v.detect_usage_limit(cx);
                if round == 0 {
                    v.set_usage_resume_at_reset(true, cx);
                }
                assert!(v.settings.usage_limit.as_ref().unwrap().resume_at_reset);
                v.settings.mono = Some(mono.clone());
                v.settings.usage_limit.as_mut().unwrap().resets_at = Some(now - 10_000);
                v.tick_usage(cx);
                assert!(v.settings.usage_limit.is_none());
                v.detect_usage_limit(cx); // Successful turn.
                assert_eq!(v.auto_resume.attempts, 0);
                if round == 1 {
                    v.settings.usage_limit = Some(Limit::default());
                    v.detect_usage_limit(cx);
                    v.set_usage_resume_at_reset(false, cx);
                    v.settings.usage_limit = Some(Limit {
                        resets_at: Some(now - 10_000),
                        resume_at_reset: false,
                    });
                    v.detect_usage_limit(cx);
                    assert!(!v.settings.usage_limit.as_ref().unwrap().resume_at_reset);
                }
            });
            cx.run_until_parked();
            assert_eq!(resumed.get(), round + 1);
        }
        let saved = locked(&store)
            .unwrap()
            .agent_settings(summary.id)
            .unwrap()
            .unwrap();
        assert!(saved.auto_resume.is_none());
    }

    #[gpui::test]
    fn auto_resume_preserves_armed_state_with_backoff_and_caps_retries(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        ));
        let summary = locked(&store).unwrap().create("codex", "/fixture").unwrap();
        let view = cx.new(|cx| Conversation::new(summary, store, cx));
        let resumed = std::rc::Rc::new(std::cell::Cell::new(0));
        cx.update(|cx| {
            let count = resumed.clone();
            cx.subscribe(&view, move |_, _: &UsageResumed, _| {
                count.set(count.get() + 1);
            })
            .detach();
        });
        cx.run_until_parked();

        view.update(cx, |v, cx| {
            v.loaded = true;
            v.settings.mono = Some(monocode_core::agent::MonoContext {
                mono: Default::default(),
                root: "/fixture".into(),
                executable: "/fixture/binary".into(),
            });
            v.settings.usage_limit = Some(Limit {
                resets_at: Some(usage::now_ms() - 10_000),
                resume_at_reset: true,
            });

            // Attempts 1..MAX_AUTO_RESUME_ATTEMPTS - 1 stay armed with backoff floor.
            for attempt in 1..MAX_AUTO_RESUME_ATTEMPTS {
                v.tick_usage(cx);
                assert!(v.settings.usage_limit.is_none());
                assert!(v.auto_resume.in_flight);
                assert_eq!(v.auto_resume.attempts, attempt);

                // Resumed turn hits the limit again with a fresh Limit (resume_at_reset = false).
                v.status = "Usage limit reached".into();
                v.settings.usage_limit = Some(Limit {
                    resets_at: Some(usage::now_ms() - 10_000),
                    resume_at_reset: false,
                });
                v.detect_usage_limit(cx);
                let limit = v.settings.usage_limit.as_ref().unwrap();
                assert!(limit.resume_at_reset, "attempt {attempt} stays armed");
                assert!(v.auto_resume.retry_after.is_some());
                // Backoff prevents immediate tight-loop re-firing.
                v.tick_usage(cx);
                assert!(v.settings.usage_limit.is_some());
                // Simulate backoff elapsing before next attempt.
                v.auto_resume.retry_after = Some(usage::now_ms() - 1);
            }

            // Final allowed attempt hits the limit again -> disarms at retry cap.
            v.tick_usage(cx);
            assert_eq!(v.auto_resume.attempts, MAX_AUTO_RESUME_ATTEMPTS);
            v.status = "Usage limit reached".into();
            v.settings.usage_limit = Some(Limit {
                resets_at: Some(usage::now_ms() - 10_000),
                resume_at_reset: false,
            });
            v.detect_usage_limit(cx);
            let final_limit = v.settings.usage_limit.as_ref().unwrap();
            assert!(!final_limit.resume_at_reset, "retry cap must disarm");
            assert!(v.auto_resume.retry_after.is_none());
            v.tick_usage(cx);
            assert!(v.settings.usage_limit.is_some());
        });
        cx.run_until_parked();
        assert_eq!(resumed.get(), usize::from(MAX_AUTO_RESUME_ATTEMPTS));
    }

    #[gpui::test]
    fn auto_resume_realigns_snapshot_reset_and_respects_cancel_during_history_restore(
        cx: &mut gpui::TestAppContext,
    ) {
        use monocode_core::usage::{Snapshot, Window};
        let store = Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        ));
        let now = usage::now_ms();
        cx.update(|cx| {
            crate::accounts::install(store.clone(), cx);
            let center = crate::accounts::get(cx).unwrap();
            center.update(cx, |center, _| {
                let key = crate::accounts::Key::new(
                    Kind::Codex,
                    center.profile(monocode_core::accounts::DEFAULT),
                    None,
                );
                center.usage.insert(
                    key,
                    crate::accounts::Cached {
                        snapshot: Some(Snapshot {
                            windows: vec![
                                Window {
                                    used_percent: 100.,
                                    group: None,
                                    minutes: 300,
                                    resets_at: Some(now + 120_000),
                                },
                                Window {
                                    used_percent: 100.,
                                    group: None,
                                    minutes: 10_080,
                                    resets_at: Some(now + 3_600_000),
                                },
                            ],
                            updated_at: now,
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                );
            });
        });

        let mut summary = locked(&store).unwrap().create("codex", "/fixture").unwrap();
        summary.has_messages = true;
        let view = cx.new(|cx| Conversation::new(summary, store.clone(), cx));
        let resumed = std::rc::Rc::new(std::cell::Cell::new(0));
        cx.update(|cx| {
            let count = resumed.clone();
            cx.subscribe(&view, move |_, _: &UsageResumed, _| {
                count.set(count.get() + 1);
            })
            .detach();
        });

        // 1. Unknown reset populates from the later exhausted window (weekly over 5h),
        //    and later snapshot drift re-aligns resets_at.
        view.update(cx, |v, cx| {
            v.loaded = true;
            v.settings.usage_limit = Some(Limit {
                resets_at: None,
                resume_at_reset: true,
            });
            v.tick_usage(cx);
            assert_eq!(
                v.settings.usage_limit.as_ref().unwrap().resets_at,
                Some(now + 3_600_000)
            );
        });
        cx.update(|cx| {
            let center = crate::accounts::get(cx).unwrap();
            center.update(cx, |center, _| {
                let key = crate::accounts::Key::new(
                    Kind::Codex,
                    center.profile(monocode_core::accounts::DEFAULT),
                    None,
                );
                center
                    .usage
                    .get_mut(&key)
                    .unwrap()
                    .snapshot
                    .as_mut()
                    .unwrap()
                    .windows[1]
                    .resets_at = Some(now + 4_200_000);
            });
        });
        view.update(cx, |v, cx| {
            v.tick_usage(cx);
            assert_eq!(
                v.settings.usage_limit.as_ref().unwrap().resets_at,
                Some(now + 4_200_000)
            );
        });

        // 2. Cancelling while history restore is pending prevents firing once loaded.
        view.update(cx, |v, cx| {
            v.loaded = false;
            v.history_unloaded = true;
            v.settings.mono = Some(monocode_core::agent::MonoContext {
                mono: Default::default(),
                root: "/fixture".into(),
                executable: "/fixture/binary".into(),
            });
            v.settings.usage_limit = Some(Limit {
                resets_at: Some(now - 10_000),
                resume_at_reset: true,
            });
            v.resume_usage_auto(cx);
            assert!(v.auto_resume.pending_restore);
            // User cancels before history finishes loading.
            v.set_usage_resume_at_reset(false, cx);
        });
        cx.run_until_parked();
        assert_eq!(resumed.get(), 0);
    }
}
