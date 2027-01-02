use crate::i18n::{t, tf, usage as display};
use crate::{
    popover::{Anchor, AnchorSlot, Side, popover},
    theme::*,
};
use gpui::{
    App, Context, FocusHandle, FontWeight, KeyBinding, Role, Window, actions, div, prelude::*, px,
    rgb,
};
#[cfg(test)]
use monocode_core::usage::{FetchError, Snapshot};
use monocode_core::{provider::Kind, usage};
mod resets;
mod source;
use source::{Follow, Source};

actions!(usage_footer, [DismissUsage, ToggleUsage, RefreshUsage]);
pub(crate) fn bind(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("escape", DismissUsage, Some("UsageDetails")),
        KeyBinding::new("enter", ToggleUsage, Some("UsageChip")),
        KeyBinding::new("space", ToggleUsage, Some("UsageChip")),
        KeyBinding::new("enter", RefreshUsage, Some("UsageRefresh")),
        KeyBinding::new("space", RefreshUsage, Some("UsageRefresh")),
    ]);
}

use crate::accounts::{Cached as CachedUsage, Key};

/// Its own cached surface: clock ticks and probe completions don't rebuild chat.
pub(crate) struct UsageFooter {
    follow: Follow,
    manual: Option<Source>,
    choosing: bool,
    key: Option<Key>,
    compared_low: bool,
    _model: Option<(gpui::EntityId, gpui::Subscription)>,
    project: String,
    session: Option<i64>,
    show_accounts: bool,
    confirm_reset: Option<String>,
    _accounts_observation: Option<gpui::Subscription>,
    _account_events: Option<gpui::Subscription>,
    _tick: Option<gpui::Subscription>,
    // Only a projection of the exact selected entry in the shared account cache.
    state: CachedUsage,
    /// The Codex space shown beside it, which the account center derives.
    codex: Option<crate::accounts::codex_space::CodexDisplay>,
    anchor: AnchorSlot,
    trigger: FocusHandle,
    refresh_focus: FocusHandle,
    details: FocusHandle,
    previous_focus: Option<FocusHandle>,
    open: bool,
    /// UsageFooter's `footer` variant: the classic layout's bordered strip.
    classic: bool,
    show_remaining: bool,
}
impl UsageFooter {
    pub(crate) fn track(
        &mut self,
        view: Option<&gpui::Entity<crate::conversation::Conversation>>,
        project: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = view else {
            self._model = None;
            self.context(Follow::default(), project.to_owned(), None, cx);
            return;
        };
        if self._model.as_ref().map(|(id, _)| *id) != Some(view.entity_id()) {
            let sub = cx.subscribe(
                view,
                |this, view, _: &crate::conversation::UsageModelChanged, cx| {
                    if this._model.as_ref().map(|(id, _)| *id) == Some(view.entity_id()) {
                        this.follow_view(&view, cx);
                    }
                },
            );
            self._model = Some((view.entity_id(), sub));
        }
        self.follow_view(view, cx);
    }
    fn follow_view(
        &mut self,
        view: &gpui::Entity<crate::conversation::Conversation>,
        cx: &mut Context<Self>,
    ) {
        let view = view.read(cx);
        let (model, name) = view.usage_model();
        let mut follow = Follow::new(
            Kind::parse(&view.summary.provider),
            view.settings.account.clone(),
            model,
            name,
        );
        if let Some(key) = &mut follow.key {
            key.bind_pi(
                &view.summary.cwd,
                view.settings
                    .model_settings
                    .get(monocode_core::usage::pi_route::LAST),
            );
        }
        // A restored tab starts with the project's provisional account. Never
        // publish that account's badge or limits as the saved conversation's.
        if view.summary.has_messages && view.needs_history_restore() {
            follow.pending = true;
            follow.key = None;
        }
        let project = view.summary.cwd.clone();
        let session = Some(view.summary.id);
        self.context(follow, project, session, cx);
    }
    fn context(
        &mut self,
        follow: Follow,
        project: String,
        session: Option<i64>,
        cx: &mut Context<Self>,
    ) {
        let changed = self.project != project || self.session != session || self.follow != follow;
        self.project = project;
        self.session = session;
        self.follow = follow;
        if changed || self.key != self.displayed_key(cx) {
            self.open = false;
            self.choosing = false;
            self.show_accounts = false;
            self.confirm_reset = None;
            self.rebind(cx);
            self.request(false, true, cx);
            cx.notify();
        }
    }
    fn rebind(&mut self, cx: &App) {
        let key = self.displayed_key(cx);
        if self.key != key {
            self.key = key;
            self.state = Default::default();
            self.compared_low = false;
        }
    }
    fn is_remote(&self) -> bool {
        self.project.starts_with("remote://")
    }
    #[cfg(test)]
    pub(crate) fn new(kind: Kind, cx: &mut Context<Self>) -> Self {
        let mut this = Self::unbound(cx);
        this.context(
            Follow::new(Some(kind), Default::default(), None, None),
            String::new(),
            None,
            cx,
        );
        this
    }
    pub(crate) fn unbound(cx: &mut Context<Self>) -> Self {
        let observation = crate::accounts::get(cx).map(|center| {
            cx.observe(&center, |this, center, cx| {
                let next = this.displayed_key(cx);
                if this.key != next {
                    this.rebind(cx);
                    this.request(false, true, cx);
                    cx.notify();
                } else if let Some(key) = this.key.as_ref() {
                    let codex = this.codex_display(cx);
                    // The center announces every account's changes. Closed, the
                    // footer shows only its own.
                    if !this.open
                        && this.codex == codex
                        && same_usage(&this.state, center.read(cx).usage.get(key))
                    {
                        return;
                    }
                    this.codex = codex;
                    this.state = center.read(cx).usage.get(key).cloned().unwrap_or_default();
                    this.compare_if_low(cx);
                    cx.notify();
                }
            })
        });
        Self {
            _tick: crate::accounts::get(cx).map(|center| {
                cx.subscribe(&center, |this, _, _: &crate::accounts::UsageTick, cx| {
                    if this.key.is_some() {
                        this.refresh(false, cx);
                        if this.open
                            || this
                                .state
                                .snapshot
                                .as_ref()
                                .is_some_and(|s| s.windows.iter().any(|w| w.resets_at.is_some()))
                        {
                            cx.notify();
                        }
                    }
                })
            }),
            _model: None,
            _account_events: crate::accounts::get(cx).map(|center| {
                cx.subscribe(
                    &center,
                    |this, center, event: &crate::accounts::AccountEvent, cx| {
                        let selected = matches!(event, crate::accounts::AccountEvent::Selected(target, _)
                            if target.footer == cx.entity_id()
                                && this.key.as_ref().is_some_and(|key| key.kind == target.kind)
                                && target.project == this.project
                                && (target.session == this.session
                                    || (target.session.is_none() && !this.can_switch_session())));
                        let modal_auth =
                            matches!(event, crate::accounts::AccountEvent::AuthStarted)
                                && center.read(cx).has_modal_auth();
                        if modal_auth
                            || selected
                            || matches!(event, crate::accounts::AccountEvent::PickerDismiss(owner)
                                if *owner == cx.entity_id())
                            || matches!(event, crate::accounts::AccountEvent::Manage)
                        {
                            cx.spawn(async move |this, cx| {
                                let _ =
                                    this.update_in(cx, |this, window, cx| this.dismiss(window, cx));
                            })
                            .detach();
                        }
                    },
                )
            }),
            follow: Follow::default(),
            manual: None,
            choosing: false,
            key: None,
            compared_low: false,
            project: String::new(),
            session: None,
            show_accounts: false,
            confirm_reset: None,
            _accounts_observation: observation,
            state: Default::default(),
            codex: None,
            anchor: AnchorSlot::default(),
            trigger: cx.focus_handle(),
            refresh_focus: cx.focus_handle(),
            details: cx.focus_handle(),
            previous_focus: None,
            open: false,
            classic: false,
            show_remaining: false,
        }
    }
    pub(crate) fn set_remaining(&mut self, remaining: bool, cx: &mut Context<Self>) {
        if self.show_remaining != remaining {
            self.show_remaining = remaining;
            cx.notify();
        }
    }
    fn bar_values(&self, w: &usage::Window, now: i64) -> (f64, f32) {
        let used = w.used_at(now);
        (
            used,
            self.display_percent(used).clamp(0., 100.) as f32 / 100.,
        )
    }

    fn display_percent(&self, used: f64) -> f64 {
        if self.show_remaining {
            100. - used
        } else {
            used
        }
    }
    pub(crate) fn set_classic(&mut self, classic: bool, cx: &mut Context<Self>) {
        if self.classic != classic {
            self.classic = classic;
            cx.notify();
        }
    }
    fn refresh(&mut self, force: bool, cx: &mut Context<Self>) {
        self.request(force, false, cx);
    }
    fn request(&mut self, force: bool, opened: bool, cx: &mut Context<Self>) {
        let (Some(key), Some(center)) = (self.key.as_ref(), crate::accounts::get(cx)) else {
            return;
        };
        center.update(cx, |center, cx| {
            center.load_displayed(key.clone(), force, opened, cx)
        });
        self.state = center.read(cx).usage.get(key).cloned().unwrap_or_default();
        self.compare_if_low(cx);
    }
    // Preserve account suggestions and pre-send auto-switch without keeping
    // every account on a timer. Compare once on entering the low-quota band.
    fn compare_if_low(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.key.as_ref() else { return };
        let low = self.can_switch()
            && monocode_core::accounts::supports_profiles(key.kind)
            && self
                .state
                .snapshot
                .as_ref()
                .and_then(|s| s.headroom(usage::now_ms()))
                .is_some_and(|n| n <= 20.);
        if low
            && !self.compared_low
            && let Some(center) = crate::accounts::get(cx)
        {
            self.compared_low = true;
            center.update(cx, |c, cx| c.load_provider(key.kind, false, cx));
        }
        self.compared_low = low;
    }
    fn can_switch_session(&self) -> bool {
        !self.is_remote()
            && self.session.is_some()
            && self.key.is_some()
            && self.key == self.follow.key
            && self.key.as_ref().map(|k| k.kind) == self.follow.harness
    }
    fn can_switch_project(&self) -> bool {
        !self.is_remote()
            && self.key.as_ref().is_some_and(|key| {
                self.manual == Some(Source::Native(key.kind))
                    && monocode_core::accounts::supports_profiles(key.kind)
            })
    }
    fn can_switch(&self) -> bool {
        self.can_switch_session() || self.can_switch_project()
    }
    #[cfg(test)]
    pub(crate) fn kind(&self) -> Option<Kind> {
        self.key.as_ref().map(|key| key.kind)
    }
    #[cfg(test)]
    pub(crate) fn billing(&self) -> Option<&str> {
        self.key.as_ref().map(|key| key.billing.as_str())
    }
    #[cfg(test)]
    pub(crate) fn displayed_account_id(&self) -> Option<&str> {
        self.key.as_ref().map(|key| key.profile.id.as_str())
    }
    #[cfg(test)]
    pub(crate) fn displayed_used_percent(&self) -> Option<f64> {
        self.state
            .snapshot
            .as_ref()
            .and_then(|s| s.windows.first())
            .map(|w| w.used_percent)
    }
    fn toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_remote() {
            return;
        }
        if self.open {
            self.dismiss(window, cx);
        } else {
            self.previous_focus = window.focused(cx).filter(|f| *f != self.trigger);
            self.open = true;
            self.show_accounts = false;
            self.choosing = false;
            self.open_details(cx);
            window.focus(&self.details, cx);
            cx.notify();
        }
    }
    fn open_details(&mut self, cx: &mut Context<Self>) {
        if let (Some(key), Some(center)) = (&self.key, crate::accounts::get(cx)) {
            center.update(cx, |center, _| {
                if center
                    .reset_actions
                    .get(key)
                    .is_some_and(|a| !a.applying() && a.row.is_none())
                {
                    center.reset_actions.remove(key);
                }
                center.hide_emails();
            });
            // A newly opened low-quota card may need fresh alternatives.
            // The account center still enforces the per-key TTL and backoff.
            self.compared_low = false;
            self.request(false, true, cx);
        }
    }
    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A blank session can update its account (closing the card) before
        // the deferred selection handler restores the picker's focus.
        if !self.open && !self.details.contains_focused(window, cx) {
            return;
        }
        self.open = false;
        self.show_accounts = false;
        self.confirm_reset = None;
        window.focus(self.previous_focus.as_ref().unwrap_or(&self.trigger), cx);
        cx.notify();
    }
    fn login_view(&self, cx: &App) -> bool {
        let Some(key) = &self.key else { return false };
        let state = &self.state;
        monocode_core::accounts::login_arguments(
            key.kind,
            monocode_core::accounts::AuthAction::SignIn,
        )
        .is_some()
            && state.snapshot.as_ref().is_none_or(|s| s.windows.is_empty())
            && (state.error.as_ref().is_some_and(|e| e.unavailable)
                || crate::accounts::get(cx).is_some_and(|center| {
                    center.read(cx).has_footer_auth(key.kind, &key.profile.id)
                }))
    }
    fn account_label(&self, key: &Key, cx: &App) -> String {
        crate::accounts::get(cx)
            .and_then(|center| {
                let accounts = center.read(cx);
                accounts
                    .book
                    .list(key.kind)
                    .into_iter()
                    .find(|a| a.id == key.profile.id)
                    .map(|a| accounts.display_name(&a).to_owned())
            })
            .unwrap_or_else(|| t("usage.removed_account").into())
    }
    fn codex_display(&self, cx: &App) -> Option<crate::accounts::codex_space::CodexDisplay> {
        let key = self.key.as_ref()?;
        if key.kind != Kind::Codex || self.is_remote() {
            return None;
        }
        crate::accounts::get(cx)
            .and_then(|center| center.read(cx).codex_display_by_id(&key.profile.id))
    }
    /// React's AccountSwitchRow, above the sign-in panel.
    fn account_row(&self, key: &Key, cx: &mut Context<Self>) -> gpui::AnyElement {
        let codex_display = self.codex_display(cx);
        let label = codex_display
            .as_ref()
            .map(crate::accounts::codex_space::CodexDisplay::menu_label)
            .unwrap_or_else(|| self.account_label(key, cx));
        div()
            .id("usage-switch-account")
            .debug_selector(|| "usage-switch-account".into())
            .role(Role::Button)
            .aria_label(if self.can_switch() {
                tf("usage.switch_from", &[("account", &label)])
            } else {
                t("settings.accounts.manage").to_owned()
            })
            .h_8()
            .px(px(10.))
            .rounded_lg()
            .bg(content(0.045))
            .border_1()
            .border_color(content(0.06))
            .hover(|s| s.bg(content(0.08)))
            .cursor_pointer()
            .flex()
            .items_center()
            .gap_2()
            .text_size(px(11.))
            .children(codex_display.as_ref().map(|cd| {
                crate::accounts::codex_space::space_badge_element(cd.kind, cd.badge.clone())
            }))
            .child(div().flex_1().min_w_0().truncate().child(label))
            .child(
                div()
                    .text_size(px(10.))
                    .text_color(content(0.4))
                    .child(if self.can_switch() {
                        t("usage.switch")
                    } else {
                        t("settings.accounts.manage")
                    }),
            )
            .child(icon("chevron-right", 12.).text_color(content(0.35)))
            .on_click(cx.listener(|this, _, window, cx| this.open_accounts(window, cx)))
            .into_any_element()
    }
    fn details(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let dialog = div()
            .id("usage-details-content")
            .min_h_0()
            .overflow_y_scroll()
            .role(Role::Dialog)
            .aria_label(tf("usage.details", &[("provider", self.display_name())]))
            .track_focus(&self.details)
            .key_context("UsageDetails")
            .on_action(cx.listener(|this, _: &DismissUsage, window, cx| {
                if this.choosing {
                    this.toggle_sources(cx);
                    window.focus(&this.details, cx);
                } else {
                    this.dismiss(window, cx);
                }
            }))
            .flex()
            .flex_col()
            .text_size(px(11.))
            .text_color(content(1.));
        let Some(key) = self.key.as_ref().filter(|_| !self.choosing) else {
            return dialog
                .child(self.selector(cx))
                .when(!self.choosing, |d| {
                    d.child(div().p_2().text_color(content(0.65)).child(
                        match self.follow.harness {
                            _ if self.follow.pending => t("usage.loading"),
                            Some(Kind::Pi) => t("usage.message.pi_model"),
                            Some(_) => t("usage.unsupported_model"),
                            None => t("usage.no_model"),
                        },
                    ))
                })
                .into_any_element();
        };
        let kind = key.kind;
        if self.show_accounts
            && let Some(center) = crate::accounts::get(cx)
        {
            let target = self.account_target(kind, cx);
            let selected = key.profile.id.clone();
            let weak = cx.weak_entity();
            let picker = center.update(cx, |center, cx| {
                center.picker(
                    target,
                    &selected,
                    move |window, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.show_accounts = false;
                            window.focus(&this.details, cx);
                            cx.notify();
                        });
                    },
                    cx,
                )
            });
            return div()
                .id("footer-account-picker")
                .role(Role::Dialog)
                .aria_label(t("usage.choose_account"))
                .track_focus(&self.details)
                .key_context("UsageDetails")
                .on_action(
                    cx.listener(|this, _: &DismissUsage, window, cx| this.dismiss(window, cx)),
                )
                .child(picker)
                .into_any_element();
        }

        if self.login_view(cx)
            && let Some(center) = crate::accounts::get(cx)
        {
            let panel = center.update(cx, |center, cx| {
                center.footer_auth_panel(kind, &key.profile.id, cx)
            });
            return dialog
                .child(div().px(px(10.)).pt(px(10.)).child(self.selector(cx)))
                .when(monocode_core::accounts::supports_accounts(kind), |d| {
                    d.child(div().px(px(10.)).child(self.account_row(key, cx)))
                })
                .child(panel)
                .into_any_element();
        }
        let state = &self.state;
        let now = usage::now_ms();
        let updated = match &state.snapshot {
            Some(snapshot) if snapshot.updated_at > 0 => {
                match (now - snapshot.updated_at).max(0) / 60_000 {
                    0 => t("usage.updated_now").to_owned(),
                    minutes @ 1..60 => {
                        tf("usage.updated_minutes", &[("count", &minutes.to_string())])
                    }
                    minutes => tf(
                        "usage.updated_hours",
                        &[("count", &(minutes / 60).to_string())],
                    ),
                }
            }
            _ => t("usage.rate_details").into(),
        };
        let windows = state.snapshot.iter().flat_map(|s| &s.windows);
        let has_windows = state
            .snapshot
            .as_ref()
            .is_some_and(|s| !s.windows.is_empty());
        dialog
            .child(self.selector(cx))
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(10.))
                    .px_1()
                    .pt(px(2.))
                    .pb(px(10.))
                    .child(
                        div()
                            .size_7()
                            .flex_shrink_0()
                            .rounded_lg()
                            .bg(content(0.06))
                            .border_1()
                            .border_color(content(0.07))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(provider_icon(kind.id(), 16.)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .line_height(px(16.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(tf("usage.title", &[("provider", self.display_name())])),
                            )
                            .child(
                                div()
                                    .mt(px(2.))
                                    .text_size(px(10.))
                                    .line_height(px(16.))
                                    .text_color(content(0.4))
                                    .child(updated),
                            )
                            .when(monocode_core::accounts::supports_accounts(kind), |d| {
                                d.child(self.account_line(key, cx))
                            })
                            .when_some(
                                state.snapshot.as_ref().and_then(|s| {
                                    key.pi_binding.as_ref()?;
                                    let id = s.identity.as_ref()?;
                                    Some(format!("{} · {}", id.name.as_ref()?, id.plan.as_ref()?))
                                }),
                                |d, label| d.child(div().text_size(px(11.)).child(label)),
                            ),
                    )
                    .when(state.fetching, |d| {
                        d.child(
                            div()
                                .mt(px(2.))
                                .flex()
                                .items_center()
                                .gap_1()
                                .text_size(px(10.))
                                .text_color(content(0.4))
                                .child(icon("refresh", 10.).text_color(content(0.4)))
                                .child(t("usage.updating")),
                        )
                    }),
            )
            .when(
                state.error.is_some() && (has_windows || self.has_banked_resets()),
                |d| {
                    d.child(
                        div()
                            .mb_2()
                            .rounded_lg()
                            .px(px(10.))
                            .py_2()
                            .bg(gpui::rgba(0xfbbf241a))
                            .text_size(px(10.))
                            .line_height(px(16.))
                            .text_color(rgb(0xfcd34d))
                            .child(t("usage.stale")),
                    )
                },
            )
            .when(!has_windows && !self.has_banked_resets(), |d| {
                let loading = state.fetching;
                d.child(
                    div()
                        .rounded_lg()
                        .bg(content(0.04))
                        .border_1()
                        .border_color(content(0.06))
                        .px_3()
                        .py_4()
                        .flex()
                        .flex_col()
                        .items_center()
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(content(0.65))
                                .child(if loading {
                                    t("usage.loading")
                                } else if state.error.as_ref().is_some_and(|e| e.unmatched) {
                                    t("usage.unmatched")
                                } else if state.error.as_ref().is_some_and(|e| e.unavailable) {
                                    t("inbox.status.not_connected")
                                } else {
                                    t("usage.unavailable")
                                }),
                        )
                        .children(state.error.as_ref().map(|error| {
                            div()
                                .mt_1()
                                .max_w(px(240.))
                                .text_center()
                                .text_size(px(10.))
                                .line_height(px(16.))
                                .text_color(content(0.4))
                                .child(display::error(&error.message))
                        })),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .children(windows.map(|w| self.window_card(w, now))),
            )
            .children(
                state
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.extra_usage_balance)
                    .map(|balance| {
                        div()
                            .mt(px(6.))
                            .rounded_lg()
                            .bg(content(0.045))
                            .border_1()
                            .border_color(content(0.06))
                            .px_3()
                            .py(px(10.))
                            .flex()
                            .justify_between()
                            .items_baseline()
                            .gap_3()
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(content(0.65))
                                    .child(t("usage.extra_balance")),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(format!("${balance:.2}")),
                            )
                    }),
            )
            .children(self.suggestion(cx))
            .children(self.banked_resets(cx))
            .into_any()
    }
    /// The active account under the title: "Default account Pro · email ›",
    /// or for Codex: verified space title + badge + remark + email + space hints.
    fn account_line(&self, key: &Key, cx: &mut Context<Self>) -> gpui::AnyElement {
        let kind = key.kind;
        let id = key.profile.id.clone();
        let center = crate::accounts::get(cx);
        let codex_display = self.codex_display(cx);
        let label = codex_display
            .as_ref()
            .map(|cd| cd.title.clone())
            .unwrap_or_else(|| self.account_label(key, cx));
        let subtitle = center
            .and_then(|center| center.update(cx, |center, cx| center.subtitle(kind, &id, cx)));
        let codex_hints: Vec<String> = codex_display
            .as_ref()
            .map(|d| {
                [&d.mismatch_hint, &d.conflict_hint, &d.shared_hint]
                    .into_iter()
                    .flatten()
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let button = div()
            .id("usage-switch-account")
            .debug_selector(|| "usage-switch-account".into())
            .role(Role::Button)
            .aria_label(if self.can_switch() {
                tf("usage.switch_provider", &[("provider", kind.label())])
            } else {
                t("settings.accounts.manage").to_owned()
            })
            .mt_1()
            .ml(px(-4.))
            .max_w_full()
            .px_1()
            .py(px(2.))
            .rounded_sm()
            .flex()
            .items_center()
            .gap_1()
            .text_size(px(10.))
            .text_color(content(0.55))
            .cursor_pointer()
            .hover(|s| s.bg(content(0.1)))
            .child(
                div()
                    .max_w(gpui::relative(0.6))
                    .flex_shrink_0()
                    .truncate()
                    .child(label),
            )
            .children(codex_display.as_ref().map(|cd| {
                crate::accounts::codex_space::space_badge_element(cd.kind, cd.badge.clone())
            }))
            .children(
                codex_display
                    .as_ref()
                    .and_then(|cd| cd.remark.as_ref())
                    .map(|remark| {
                        div()
                            .flex_shrink_0()
                            .text_color(content(0.4))
                            .child(tf("accounts.space.remark", &[("name", remark)]))
                    }),
            )
            .children(subtitle.map(|d| d.text_color(content(0.35))))
            .child(icon("chevron-right", 10.).text_color(content(0.55)))
            .on_click(cx.listener(|this, _, window, cx| this.open_accounts(window, cx)));
        if codex_hints.is_empty() {
            return button.into_any_element();
        }
        div()
            .flex()
            .flex_col()
            .child(button)
            .children(codex_hints.into_iter().map(|hint| {
                div()
                    .mt(px(2.))
                    .text_size(px(10.))
                    .line_height(px(14.))
                    .text_color(rgb(0xfbbf24))
                    .child(hint)
            }))
            .into_any_element()
    }
    fn account_target(&self, kind: Kind, cx: &Context<Self>) -> crate::accounts::AccountTarget {
        crate::accounts::AccountTarget {
            footer: cx.entity_id(),
            kind,
            project: self.project.clone(),
            session: self.can_switch_session().then_some(self.session).flatten(),
        }
    }
    fn toggle_accounts_from_footer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_remote() || !self.can_switch() {
            return;
        }
        if self.open && self.show_accounts {
            self.dismiss(window, cx);
            return;
        }
        if !self.open {
            self.previous_focus = window.focused(cx).filter(|f| *f != self.trigger);
            self.open = true;
            self.choosing = false;
            self.open_details(cx);
        }
        self.open_accounts(window, cx);
    }
    fn open_accounts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = &self.key else { return };
        self.confirm_reset = None;
        if let Some(center) = crate::accounts::get(cx) {
            if !self.can_switch() {
                center.update(cx, |_, cx| cx.emit(crate::accounts::AccountEvent::Manage));
                return;
            }
            self.show_accounts = true;
            center.update(cx, |center, cx| {
                center.load_provider(key.kind, false, cx);
                center.open_picker(window, cx)
            });
        }
        cx.notify();
    }
    fn window_card(&self, w: &usage::Window, now: i64) -> gpui::Div {
        let used = card_used(w, now);
        let shown = self.display_percent(used);
        let label = window_card_title(w);
        div()
            .rounded_lg()
            .bg(content(0.045))
            .border_1()
            .border_color(content(0.06))
            .px_3()
            .py(px(10.))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_baseline()
                    .gap_3()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(content(0.65))
                            .child(label),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_weight(FontWeight::MEDIUM)
                            .child(display::percent(shown, self.show_remaining)),
                    ),
            )
            .child(
                div()
                    .mt_2()
                    .h(px(6.))
                    .w_full()
                    .rounded_full()
                    .bg(content(0.1))
                    .overflow_hidden()
                    .child(
                        div()
                            .h_full()
                            .w(gpui::relative(shown as f32 / 100.))
                            .rounded_full()
                            .bg(usage_color(used)),
                    ),
            )
            .child(
                div()
                    .mt(px(6.))
                    .flex()
                    .justify_between()
                    .gap_3()
                    .text_size(px(10.))
                    .line_height(px(16.))
                    .text_color(content(0.4))
                    .child(display::percent(100. - shown, !self.show_remaining))
                    .child(div().truncate().child(display::reset_label(w, now))),
            )
    }
    fn suggestion(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !self.can_switch() {
            return None;
        }
        let key = self.key.as_ref()?;
        let center = crate::accounts::get(cx)?;
        let kind = key.kind;
        let account = center.read(cx).suggestion(kind, &key.profile.id)?;
        let target = self.account_target(kind, cx);
        let (status, exhausted, label, codex_badge) = {
            let center = center.read(cx);
            let codex = (kind == Kind::Codex).then(|| center.codex_display(&account));
            (
                center.status(kind, &account.id),
                center.status(kind, &key.profile.id).tone == crate::accounts::Tone::Exhausted,
                codex
                    .as_ref()
                    .map(|cd| cd.title.clone())
                    .unwrap_or_else(|| center.display_name(&account).to_owned()),
                codex.map(|cd| (cd.kind, cd.badge)),
            )
        };
        Some(
            div()
                .mt_2()
                .rounded_lg()
                .bg(content(0.045))
                .border_1()
                .border_color(content(0.06))
                .px_3()
                .py(px(10.))
                .flex()
                .items_center()
                .gap(px(10.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(10.))
                                .line_height(px(16.))
                                .text_color(content(0.45))
                                .child(if exhausted {
                                    t("usage.exhausted_switch")
                                } else {
                                    t("usage.low_switch")
                                }),
                        )
                        .child(
                            div()
                                .mt(px(2.))
                                .flex()
                                .items_center()
                                .gap_2()
                                .min_w_0()
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(label),
                                )
                                .children(codex_badge.map(|(space_kind, badge)| {
                                    crate::accounts::codex_space::space_badge_element(
                                        space_kind, badge,
                                    )
                                }))
                                .child(
                                    crate::accounts::ui::status_label(&status).text_size(px(10.)),
                                ),
                        ),
                )
                .child(
                    crate::settings::widgets::primary_button(
                        "switch-suggested-account",
                        t("accounts.switch_account"),
                        false,
                    )
                    .h_7()
                    .flex_shrink_0()
                    .px(px(10.))
                    .rounded_md()
                    .text_size(px(11.))
                    .child(t("usage.switch"))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        center.update(cx, |center, cx| {
                            center.choose(target.clone(), account.id.clone(), cx)
                        });
                    })),
                )
                .into_any_element(),
        )
    }
}
fn window_card_title(w: &usage::Window) -> String {
    let period = match w.minutes {
        1_440 => t("usage.daily").to_owned(),
        10_080 => t("usage.weekly").to_owned(),
        43_200 => t("usage.monthly").to_owned(),
        300 => t("usage.five_hour").to_owned(),
        _ => tf(
            "usage.other_limit",
            &[("period", &display::compact(&w.label()))],
        ),
    };
    match w.group.as_deref().map(str::trim).filter(|g| !g.is_empty()) {
        Some(group) => format!("{group} · {period}"),
        None => period,
    }
}

use crate::accounts::ui::bar_color as usage_color;

/// Mini progress bar shared by the usage footer chip and inline model-picker badges.
pub(crate) fn mini_bar(used: f64, width_ratio: f32) -> gpui::Div {
    div()
        .w(px(32.))
        .h(px(4.))
        .flex_shrink_0()
        .rounded_full()
        .bg(content(0.1))
        .overflow_hidden()
        .child(
            div()
                .h_full()
                .w(gpui::relative(width_ratio.clamp(0., 1.)))
                .rounded_full()
                .bg(usage_color(used)),
        )
}

/// Identifies which cached subscription quota entry a model row displays.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QuotaTarget {
    pub kind: Kind,
    pub profile: monocode_core::accounts::Profile,
    pub model: Option<String>,
    pub model_name: Option<String>,
}
impl QuotaTarget {
    pub(crate) fn new(
        kind: Kind,
        profile: monocode_core::accounts::Profile,
        model: Option<String>,
        model_name: Option<String>,
    ) -> Self {
        Self {
            kind,
            profile,
            model,
            model_name,
        }
    }
    pub(crate) fn key(&self) -> Key {
        usage_key(self.kind, &self.profile, self.model.as_deref())
            .unwrap_or_else(|| Key::new(self.kind, self.profile.clone(), self.model.as_deref()))
    }
}

pub(crate) fn usage_key(
    kind: Kind,
    profile: &monocode_core::accounts::Profile,
    model: Option<&str>,
) -> Option<Key> {
    Source::for_model(kind, model).map(|source| source.key(kind, profile.clone()))
}

/// Whether `monocode_core::usage::fetch_for` can report subscription usage for this choice.
pub(crate) fn supports_quota(kind: Kind, model: Option<&str>) -> bool {
    Source::for_model(kind, model).is_some_and(|source| source != Source::PiOpenai)
}

/// Whether `monocode_core::usage::fetch_for` can either fetch quota or classify
/// the exact billing status locally (including `PiOpenai`).
pub(crate) fn can_probe_quota(kind: Kind, model: Option<&str>) -> bool {
    Source::for_model(kind, model).is_some()
}

/// Trigger cache-respecting background usage refreshes for `targets`.
/// One-shot reads only, reusing fresh cache entries,
/// deduplicating in-flight requests, and honoring backoff windows.
pub(crate) fn refresh_quota_targets(targets: impl IntoIterator<Item = QuotaTarget>, cx: &mut App) {
    let Some(center) = crate::accounts::get(cx) else {
        return;
    };
    let mut keys = Vec::new();
    for target in targets {
        if !can_probe_quota(target.kind, target.model.as_deref()) {
            continue;
        }
        let key = target.key();
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    if keys.is_empty() {
        return;
    }
    center.update(cx, |center, cx| {
        for key in keys {
            center.refresh_unreferenced(key, false, cx);
        }
    });
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum InlineQuota {
    Loading,
    Ready {
        used: f64,
        remaining: f64,
        percent_text: String,
        countdown_text: String,
        updating: bool,
        stale_reason: Option<String>,
        aria: String,
    },
    Unavailable {
        label: String,
        reason: String,
    },
    Unsupported {
        label: String,
        reason: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AgyGroup {
    Gemini,
    Argon,
    ThirdParty,
}
impl AgyGroup {
    fn for_model(model: Option<&str>, name: Option<&str>) -> Option<Self> {
        let text = format!("{} {}", model.unwrap_or_default(), name.unwrap_or_default())
            .to_ascii_lowercase();
        if text.contains("argon") {
            Some(Self::Argon)
        } else if text.contains("gemini") {
            Some(Self::Gemini)
        } else if [
            "claude", "opus", "sonnet", "haiku", "gpt", "openai", "codex",
        ]
        .iter()
        .any(|s| text.contains(*s))
        {
            Some(Self::ThirdParty)
        } else {
            None
        }
    }
    fn windows(self, windows: &[usage::Window]) -> Vec<&usage::Window> {
        let mut selected: Vec<_> = windows
            .iter()
            .filter(|w| Self::for_model(w.group.as_deref(), None) == Some(self))
            .collect();
        if selected.is_empty() {
            selected.extend(windows.iter().filter(|w| w.group.is_none()));
        }
        selected.sort_by_key(|w| (w.minutes != 300, w.minutes));
        selected
    }
}

fn compact_reset_text(w: &usage::Window, now: i64) -> String {
    match w.resets_at {
        None => display::compact(&w.label()),
        Some(at) if at <= now => t("settings.accounts.reset_due").into(),
        Some(at) => display::compact(&usage::duration(at - now)),
    }
}

fn primary_window<'a>(
    kind: Kind,
    model_id: Option<&str>,
    model_name: Option<&str>,
    windows: &'a [usage::Window],
    now: i64,
) -> Option<&'a usage::Window> {
    let candidates: Vec<&usage::Window> = if kind == Kind::Antigravity {
        if let Some(group) = AgyGroup::for_model(model_id, model_name) {
            group.windows(windows)
        } else if model_id.is_none() {
            AgyGroup::Gemini.windows(windows)
        } else {
            windows.iter().filter(|w| w.group.is_none()).collect()
        }
    } else {
        windows.iter().collect()
    };
    if candidates.is_empty() {
        return None;
    }
    // If any window in the group is exhausted, surface the blocking reset window.
    if let Some(exhausted) = candidates
        .iter()
        .copied()
        .filter(|w| w.used_at(now) >= 100.)
        .max_by_key(|w| (w.resets_at.unwrap_or(i64::MAX), w.minutes))
    {
        return Some(exhausted);
    }
    let session = candidates
        .iter()
        .copied()
        .min_by_key(|w| (w.minutes != 300, w.minutes))?;
    // If another window in the same group is critically low (>= 80% used) and
    // tighter than the session window, surface it so the user sees the real bottleneck.
    let tightest = candidates
        .iter()
        .copied()
        .max_by(|a, b| a.used_at(now).total_cmp(&b.used_at(now)))?;
    if tightest.used_at(now) >= 80. && tightest.used_at(now) > session.used_at(now) {
        Some(tightest)
    } else {
        Some(session)
    }
}

fn short_error_label(error: &usage::FetchError) -> String {
    let msg = error.message.as_str();
    if error.unmatched {
        if msg.contains("API key") {
            return "API 计费".into();
        }
        if msg.contains("custom Pi") {
            return "自定义端点".into();
        }
        if msg.contains("ChatGPT sign-in") {
            return "ChatGPT 暂不支持".into();
        }
        if msg.contains("agy sign-in") || msg.contains("which account") {
            return "未确认来源".into();
        }
        return "不支持额度".into();
    }
    if error.after_turn || msg.contains("expired") || msg.contains("next ") {
        return "待续期".into();
    }
    if msg.contains("429") {
        return "请求限流".into();
    }
    if msg.contains("not found") || msg.contains("not installed") || msg.contains("too old") {
        return "CLI 未就绪".into();
    }
    if msg.contains("Sign in") || msg.contains("not signed in") || msg.contains("not connected") {
        return "未登录".into();
    }
    if error.unavailable {
        return "暂无额度".into();
    }
    "获取失败".into()
}

pub(crate) fn resolve_inline_quota(
    target: &QuotaTarget,
    state: Option<&CachedUsage>,
    now: i64,
) -> InlineQuota {
    let source = Source::for_model(target.kind, target.model.as_deref());
    let Some(source) = source else {
        let (label, reason) = match (target.kind, target.model.as_deref()) {
            (Kind::Pi, None) => (
                "随模型".into(),
                "默认选项按所选模型对应的额度池显示".into(),
            ),
            (Kind::Pi, Some(_)) => (
                "不支持额度".into(),
                display::error("Subscription usage is unavailable for this Pi model"),
            ),
            (Kind::OpenCode, _) => (
                "不支持额度".into(),
                "仅 OpenCode Go 模型支持订阅额度查询".into(),
            ),
            (kind, _) => (
                "不支持额度".into(),
                display::error(&format!(
                    "No subscription usage is available for {}.",
                    kind.label()
                )),
            ),
        };
        return InlineQuota::Unsupported { label, reason };
    };
    if source == Source::PiOpenai {
        return match state {
            Some(state) if state.error.is_some() => {
                let err = state.error.as_ref().unwrap();
                InlineQuota::Unsupported {
                    label: short_error_label(err),
                    reason: display::error(&err.message),
                }
            }
            Some(state) if state.fetching => InlineQuota::Loading,
            _ => InlineQuota::Unsupported {
                label: "不支持额度".into(),
                reason: display::error(
                    "Could not confirm which account Pi's OpenAI provider uses.",
                ),
            },
        };
    }
    let Some(state) = state else {
        return InlineQuota::Loading;
    };
    if let Some(snapshot) = &state.snapshot {
        let Some(w) = primary_window(
            target.key().meter(),
            target.model.as_deref(),
            target.model_name.as_deref(),
            &snapshot.windows,
            now,
        ) else {
            return InlineQuota::Unavailable {
                label: "暂无数据".into(),
                reason: "暂无该模型池的额度数据".into(),
            };
        };
        let used = w.used_at(now);
        let remaining = (100. - used).clamp(0., 100.);
        let percent_text = display::percent(remaining, true);
        let countdown_text = compact_reset_text(w, now);
        let stale_reason = state.error.as_ref().map(|e| display::error(&e.message));
        let updating = state.fetching;
        let mut aria = format!("{percent_text} · {}", display::reset_label(w, now));
        if updating {
            aria.push_str(" · ");
            aria.push_str(t("usage.updating"));
        } else if let Some(reason) = &stale_reason {
            aria.push_str(" · ");
            aria.push_str(reason);
        }
        return InlineQuota::Ready {
            used,
            remaining,
            percent_text,
            countdown_text,
            updating,
            stale_reason,
            aria,
        };
    }
    if state.fetching || state.error.is_none() {
        return InlineQuota::Loading;
    }
    let err = state.error.as_ref().unwrap();
    let label = short_error_label(err);
    let reason = display::error(&err.message);
    if err.unmatched {
        InlineQuota::Unsupported { label, reason }
    } else {
        InlineQuota::Unavailable { label, reason }
    }
}

pub(crate) struct RenderedQuota {
    pub element: gpui::AnyElement,
    pub aria: String,
}

pub(crate) fn render_inline_quota(target: &QuotaTarget, cx: &App) -> RenderedQuota {
    let key = target.key();
    let quota = crate::accounts::get(cx)
        .map(|center| {
            let accounts = center.read(cx);
            let state = can_probe_quota(target.kind, target.model.as_deref())
                .then(|| accounts.usage.get(&key))
                .flatten();
            resolve_inline_quota(target, state, usage::now_ms())
        })
        .unwrap_or_else(|| resolve_inline_quota(target, None, usage::now_ms()));
    match quota {
        InlineQuota::Loading => RenderedQuota {
            aria: t("usage.loading").into(),
            element: div()
                .flex_shrink_0()
                .text_size(px(10.))
                .line_height(px(14.))
                .text_color(content(0.4))
                .child("加载中…")
                .into_any_element(),
        },
        InlineQuota::Unavailable { label, reason } => RenderedQuota {
            aria: format!("{label} · {reason}"),
            element: div()
                .flex_shrink_0()
                .max_w(px(104.))
                .truncate()
                .text_size(px(10.))
                .line_height(px(14.))
                .text_color(content(0.42))
                .child(label)
                .into_any_element(),
        },
        InlineQuota::Unsupported { label, reason } => RenderedQuota {
            aria: format!("{label} · {reason}"),
            element: div()
                .flex_shrink_0()
                .max_w(px(104.))
                .truncate()
                .text_size(px(10.))
                .line_height(px(14.))
                .text_color(content(0.32))
                .child(label)
                .into_any_element(),
        },
        InlineQuota::Ready {
            used,
            remaining,
            percent_text,
            countdown_text,
            updating,
            stale_reason,
            aria,
        } => {
            let percent_color: gpui::Hsla = if used >= 90. {
                rgb(0xf87171).into()
            } else if used >= 80. {
                rgb(0xfbbf24).into()
            } else {
                content(0.6)
            };
            RenderedQuota {
                aria,
                element: div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .text_size(px(10.))
                    .line_height(px(14.))
                    .child(mini_bar(used, remaining as f32 / 100.))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(percent_color)
                            .when(used >= 90., |d| d.font_weight(FontWeight::MEDIUM))
                            .child(percent_text),
                    )
                    .child(
                        div()
                            .max_w(px(76.))
                            .truncate()
                            .text_color(content(0.4))
                            .child(format!("· {countdown_text}")),
                    )
                    .when(updating, |d| {
                        d.child(
                            div()
                                .flex_shrink_0()
                                .text_color(content(0.35))
                                .child("· 更新中"),
                        )
                    })
                    .when(!updating && stale_reason.is_some(), |d| {
                        d.child(
                            div()
                                .flex_shrink_0()
                                .text_color(rgb(0xfbbf24))
                                .child("· 待更新"),
                        )
                    })
                    .into_any_element(),
            }
        }
    }
}

fn bar_window<'a>(windows: &[&'a usage::Window]) -> Option<&'a usage::Window> {
    windows.iter().copied().min_by_key(|w| w.minutes != 300)
}

fn footer_label_windows(kind: Kind, windows: &[usage::Window]) -> Vec<&usage::Window> {
    if kind == Kind::Antigravity {
        // A manual overview has no model. Prefer the main Gemini pool but
        // don't blend a separately metered Gemini Argon group into it.
        let main = AgyGroup::Gemini.windows(windows);
        if main.is_empty() {
            usage::compact_windows(windows)
        } else {
            main
        }
    } else {
        windows.iter().collect()
    }
}

impl Render for UsageFooter {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.is_remote() {
            return div().id("usage-footer").w_full();
        }
        let state = &self.state;
        let now = usage::now_ms();
        let kind = self.key.as_ref().map(|key| key.kind);
        let meter = self.key.as_ref().map(Key::meter);
        let windows = match (meter, &state.snapshot, self.follow.group) {
            (Some(Kind::Antigravity), Some(s), Some(group)) => group.windows(&s.windows),
            (Some(meter), Some(s), _) => footer_label_windows(meter, &s.windows),
            _ => Vec::new(),
        };
        let label = if kind.is_none() {
            if self.follow.pending {
                t("usage.loading")
            } else if self.follow.harness == Some(Kind::Pi) {
                t("usage.unmatched")
            } else if self.follow.harness.is_some() {
                t("usage.unavailable")
            } else {
                t("usage.provider_usage")
            }
            .to_owned()
        } else if !windows.is_empty() {
            windows
                .iter()
                .map(|w| {
                    format!(
                        "{:.0}% {}",
                        self.display_percent(w.used_at(now)),
                        display::compact(&w.countdown(now))
                    )
                })
                .collect::<Vec<_>>()
                .join(" · ")
        } else if state.fetching {
            "···".into()
        } else if state.error.as_ref().is_some_and(|e| e.unmatched) {
            t("usage.unmatched").into()
        } else if state.error.as_ref().is_some_and(|e| e.unavailable) {
            t("inbox.status.not_connected").into()
        } else {
            t("usage.unavailable").into()
        };
        let description = state
            .snapshot
            .as_ref()
            .map(|s| {
                s.windows
                    .iter()
                    .map(|w| {
                        let percent = display::percent(
                            self.display_percent(w.used_at(now)),
                            self.show_remaining,
                        );
                        let reset = display::reset_label(w, now);
                        match w.group.as_deref().map(str::trim).filter(|g| !g.is_empty()) {
                            Some(group) => format!("{group} · {percent} · {reset}"),
                            None => format!("{percent} · {reset}"),
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" · ")
            })
            .or_else(|| state.error.as_ref().map(|e| display::error(&e.message)))
            .unwrap_or_else(|| label.clone());
        let codex_chip_badge = self.codex_display(cx).map(|cd| (cd.kind, cd.badge));
        let fetching = state.fetching;
        let bar = bar_window(&windows).map(|w| self.bar_values(w, now));
        let weak = cx.weak_entity();
        let classic = self.classic;
        div()
            .id("usage-footer")
            .role(Role::Group)
            .aria_label(t("usage.provider_usage"))
            .h(px(if classic { 28. } else { 30. }))
            .w_full()
            .flex_shrink_0()
            .when(!classic, |d| d.pb(px(2.)))
            .flex()
            .items_center()
            .gap(px(6.))
            .text_size(px(11.))
            .text_color(content(0.55))
            .child(
                div()
                    .id("usage-provider-chip")
                    .debug_selector(|| "usage-provider-chip".into())
                    .role(Role::Button)
                    .aria_label(tf("usage.details", &[("provider", self.display_name())]))
                    .aria_description(description)
                    .track_focus(&self.trigger)
                    .key_context("UsageChip")
                    .tab_index(0)
                    .relative()
                    .h(px(20.))
                    .map(|d| {
                        if classic {
                            d.mx(px(-4.)).px(px(4.)).rounded_md()
                        } else {
                            d.px(px(8.)).rounded_full()
                        }
                    })
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .cursor_pointer()
                    .hover(|s| s.bg(content(0.1)).text_color(content(1.)))
                    .child(self.anchor.probe())
                    .when_some(kind.or(self.follow.harness), |d, kind| {
                        d.child(provider_icon(kind.id(), 12.))
                    })
                    .when_some(
                        self.key
                            .as_ref()
                            .and_then(|key| match key.billing.as_str() {
                                "anthropic" => Some("claude"),
                                "openai-codex" => Some("codex"),
                                "antigravity" => Some("antigravity"),
                                _ => None,
                            }),
                        |d, provider| d.child(provider_icon(provider, 11.)),
                    )
                    .when(self.manual.is_some(), |d| {
                        d.child(
                            div()
                                .rounded_sm()
                                .px_1()
                                .bg(content(0.07))
                                .text_size(px(10.))
                                .child(t("usage.view_only")),
                        )
                    })
                    .children(codex_chip_badge.map(|(space_kind, badge)| {
                        let element = crate::accounts::codex_space::space_badge_element(
                            space_kind, badge,
                        );
                        if self.can_switch() {
                            div()
                                .id("usage-footer-codex-badge")
                                .debug_selector(|| "usage-footer-codex-badge".into())
                                .role(Role::Button)
                                .aria_label(tf(
                                    "usage.switch_provider",
                                    &[("provider", Kind::Codex.label())],
                                ))
                                .cursor_pointer()
                                .rounded_sm()
                                .hover(|s| s.opacity(0.85))
                                .child(element)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.toggle_accounts_from_footer(window, cx);
                                }))
                                .into_any_element()
                        } else {
                            element.into_any_element()
                        }
                    }))
                    .when_some(bar, |d, (used, width)| d.child(mini_bar(used, width)))
                    .child(label)
                    .child(icon("chevron-up", 10.).text_color(content(0.45)))
                    .on_click(cx.listener(|this, _, window, cx| this.toggle(window, cx)))
                    .on_action(
                        cx.listener(|this, _: &ToggleUsage, window, cx| this.toggle(window, cx)),
                    ),
            )
            .when(kind.is_some(), |d| {
                d.child(
                    div()
                        .id("refresh-usage")
                        .role(Role::Button)
                        .aria_label(t("usage.refresh"))
                        .track_focus(&self.refresh_focus)
                        .tab_index(0)
                        .key_context("UsageRefresh")
                        .map(|d| {
                            if classic {
                                d.size(px(18.)).rounded_md()
                            } else {
                                d.size(px(20.)).ml(px(-4.)).rounded_full()
                            }
                        })
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .opacity(if fetching { 0.5 } else { 1. })
                        .when(!fetching, |d| d.hover(|s| s.bg(content(0.1))))
                        .child(icon("refresh", 12.))
                        .on_click(cx.listener(|this, _, _, cx| this.refresh(true, cx)))
                        .on_action(
                            cx.listener(|this, _: &RefreshUsage, _, cx| this.refresh(true, cx)),
                        ),
                )
            })
            .when(self.open, |d| {
                d.child(
                    popover("usage-details", Anchor::Slot(self.anchor.clone()))
                        .side(Side::Top)
                        .gap(7.)
                        .width(if self.show_accounts { 340. } else { 300. })
                        .max_height(460.)
                        .padding(
                            if !self.show_accounts && !self.choosing && self.login_view(cx) {
                                0.
                            } else {
                                10.
                            },
                        )
                        .on_dismiss(move |window, cx| {
                            let _ = weak.update(cx, |this, cx| this.dismiss(window, cx));
                        })
                        .child(self.details(cx)),
                )
            })
    }
}

/// Whether the cached usage would draw the same footer. Polling bookkeeping,
/// such as when a key was last referenced, is not shown.
fn same_usage(shown: &CachedUsage, current: Option<&CachedUsage>) -> bool {
    let error = |usage: &CachedUsage| {
        usage
            .error
            .as_ref()
            .map(|e| (e.message.clone(), e.unavailable, e.unmatched))
    };
    let Some(current) = current else {
        return shown.generation == 0
            && !shown.fetching
            && shown.snapshot.is_none()
            && shown.error.is_none();
    };
    shown.generation == current.generation
        && shown.fetching == current.fetching
        && shown.snapshot_at == current.snapshot_at
        && error(shown) == error(current)
        && shown.snapshot.as_ref().map(|s| (s.updated_at, &s.windows))
            == current
                .snapshot
                .as_ref()
                .map(|s| (s.updated_at, &s.windows))
}

/// A detail card's usage: a window whose reset already passed shows as
/// fresh (0%) until the next fetch, like the footer meters.
fn card_used(w: &usage::Window, now: i64) -> f64 {
    w.used_at(now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limit(group: Option<&str>, minutes: u64, used_percent: f64) -> usage::Window {
        usage::Window {
            group: group.map(String::from),
            minutes,
            used_percent,
            resets_at: Some(10),
        }
    }

    fn setup(cx: &mut App) -> gpui::Entity<crate::accounts::Accounts> {
        let db = monocode_core::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        crate::accounts::install(std::sync::Arc::new(std::sync::Mutex::new(db)), cx);
        crate::accounts::get(cx).unwrap()
    }

    fn native(kind: Kind) -> Follow {
        Follow::new(Some(kind), Default::default(), None, None)
    }

    fn footer_bar_window(kind: Kind, windows: &[usage::Window]) -> Option<&usage::Window> {
        bar_window(&footer_label_windows(kind, windows))
    }

    #[test]
    fn footer_prefers_session_without_reordering_plain_labels() {
        let windows = [limit(None, 10_080, 95.), limit(None, 300, 5.)];
        for kind in [Kind::Codex, Kind::Claude] {
            assert_eq!(footer_bar_window(kind, &windows), Some(&windows[1]));
            assert_eq!(
                footer_label_windows(kind, &windows),
                vec![&windows[0], &windows[1]]
            );
            assert_eq!(footer_bar_window(kind, &windows[..1]), Some(&windows[0]));
        }
    }

    #[test]
    fn antigravity_footer_prioritizes_gemini_then_falls_back() {
        let kind = Kind::Antigravity;
        let windows = [
            limit(Some("Claude and GPT models"), 10_080, 100.),
            limit(Some("Gemini Models"), 10_080, 15.),
            limit(Some("GEMINI Models"), 300, 2.),
        ];
        assert_eq!(footer_bar_window(kind, &windows), Some(&windows[2]));
        assert_eq!(
            footer_label_windows(kind, &windows),
            vec![&windows[2], &windows[1]]
        );
        let other = limit(Some("Other"), 300, 8.);
        let fallback = [windows[0].clone(), other, windows[1].clone()];
        assert_eq!(footer_bar_window(kind, &fallback), Some(&fallback[2]));
        assert_eq!(footer_bar_window(kind, &fallback[..2]), Some(&fallback[1]));
        assert_eq!(footer_label_windows(kind, &fallback[..2]).len(), 2);
        assert!(footer_bar_window(kind, &[]).is_none());
        let group = Follow::new(
            Some(kind),
            Default::default(),
            Some("opaque"),
            Some("Claude Opus"),
        )
        .group
        .unwrap();
        assert_eq!(group.windows(&windows), vec![&windows[0]]);
        assert!(group.windows(&windows[1..]).is_empty());
        let argon = [limit(Some("Gemini 4 Argon"), 300, 31.), windows[2].clone()];
        assert_eq!(AgyGroup::Argon.windows(&argon), vec![&argon[0]]);
        assert_eq!(AgyGroup::Gemini.windows(&argon), vec![&argon[1]]);
    }

    #[gpui::test]
    fn remote_footer_never_references_local_usage_even_with_the_same_provider(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            let center = setup(cx);
            let remote = "remote://env/home/code";
            let footer = cx.new(UsageFooter::unbound);
            footer.update(cx, |footer, cx| {
                footer.context(native(Kind::Codex), remote.into(), Some(2), cx);
                footer.refresh(true, cx);
                assert!(center.read(cx).usage.is_empty());
                footer.context(native(Kind::Codex), "/local".into(), Some(1), cx);
                assert!(
                    center
                        .read(cx)
                        .usage
                        .contains_key(footer.key.as_ref().unwrap())
                );
                footer.choose_source(Some(Source::PiCodex), cx);
                center.update(cx, |center, _| center.usage.clear());
                footer.open = true;
                footer.context(native(Kind::Codex), remote.into(), Some(2), cx);
                assert!(footer.key.is_none());
                assert!(!footer.open);
                footer.refresh(false, cx);
                assert!(center.read(cx).usage.is_empty());
            });
        });
    }

    #[test]
    fn routing_is_by_billing_provider_not_model_brand() {
        let profile =
            monocode_core::accounts::Profile::new("work", std::path::Path::new("/fixture"));
        let key = |kind, model| usage_key(kind, &profile, Some(model));
        assert_eq!(key(Kind::Codex, "gpt").unwrap().profile, profile);
        assert_eq!(key(Kind::Claude, "opus").unwrap().profile, profile);
        assert_eq!(
            key(Kind::Antigravity, "claude-opus").unwrap().kind,
            Kind::Antigravity
        );
        assert_eq!(
            key(Kind::Pi, "pi:claude-code/opus"),
            native(Kind::Claude).key
        );
        let pi = key(Kind::Pi, "pi:openai-codex/gpt").unwrap();
        assert_eq!(pi.kind, Kind::Pi);
        assert_eq!(pi.billing, "openai-codex");
        assert_eq!(pi.profile, Default::default());
        assert_ne!(Some(pi), key(Kind::Pi, "anthropic/gpt"));
        // Neither a bridge nor an API provider may share a native entry.
        for (model, billing) in [
            ("pi:antigravity/gemini-4-neon", "antigravity"),
            ("openai/gpt-6.3-astra", "openai"),
        ] {
            let routed = key(Kind::Pi, model).unwrap();
            assert_eq!((routed.kind, routed.billing.as_str()), (Kind::Pi, billing));
            assert_eq!(routed.profile, Default::default());
        }
        for model in [
            "",
            "openai-codex/",
            "openai/",
            "proxy/claude",
            "google-antigravity/gemini",
            "openrouter/openai/gpt",
            "gpt",
        ] {
            assert!(key(Kind::Pi, model).is_none(), "{model}");
        }
        assert!(key(Kind::OpenCode, "anthropic/claude").is_none());
        assert!(key(Kind::OpenCode, "opencode-go/model").is_some());
        assert!(
            Follow::new(Kind::parse("unknown"), profile, Some("gpt"), None)
                .key
                .is_none()
        );
    }

    #[gpui::test]
    fn another_accounts_usage_does_not_redraw_the_footer(cx: &mut gpui::TestAppContext) {
        let center = cx.update(setup);
        let other = center.update(cx, |c, _| {
            let account = c.book.add(Kind::Codex, "Work").unwrap();
            Key::new(Kind::Codex, c.profile(&account.id), None)
        });
        let footer = cx.update(|cx| cx.new(UsageFooter::unbound));
        footer.update(cx, |f, cx| {
            f.context(native(Kind::Codex), "/fixture".into(), Some(1), cx)
        });
        let own = native(Kind::Codex).key.unwrap();
        let used = |percent| Snapshot {
            windows: vec![limit(None, 300, percent)],
            ..Default::default()
        };
        center.update(cx, |c, cx| {
            c.usage.entry(own.clone()).or_default();
            cx.notify();
        });
        cx.run_until_parked();
        let drawn = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = drawn.clone();
        let _redraws = cx.update(|cx| cx.observe(&footer, move |_, _| count.set(count.get() + 1)));
        for percent in [10., 20., 30.] {
            center.update(cx, |c, cx| {
                let state = c.usage.entry(other.clone()).or_default();
                state.complete(Ok(used(percent)));
                // Being asked for again is bookkeeping, not news.
                c.usage.get_mut(&own).unwrap().referenced = Some(std::time::Instant::now());
                cx.notify();
            });
            cx.run_until_parked();
        }
        assert_eq!(drawn.get(), 0);
        center.update(cx, |c, cx| {
            c.usage.get_mut(&own).unwrap().complete(Ok(used(73.)));
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(drawn.get(), 1);
        footer.update(cx, |f, _| {
            let shown = f.state.snapshot.as_ref().unwrap();
            assert_eq!(shown.windows[0].used_percent, 73.);
        });
        // The open card lists every account, so it follows all of them.
        footer.update(cx, |f, _| f.open = true);
        center.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        assert_eq!(drawn.get(), 2);
    }

    #[gpui::test]
    fn selection_does_not_change_session_accounts_or_lease_visited_keys(
        cx: &mut gpui::TestAppContext,
    ) {
        let center = cx.update(setup);
        let work = center.update(cx, |c, _| {
            let account = c.book.add(Kind::Codex, "Work").unwrap();
            c.book.select(Kind::Codex, "/fixture", &account.id).unwrap();
            c.profile(&account.id)
        });
        let footer = cx.update(|cx| cx.new(UsageFooter::unbound));
        let personal = native(Kind::Codex).key.unwrap();
        footer.update(cx, |f, cx| {
            f.context(native(Kind::Codex), "/fixture".into(), Some(1), cx);
            assert_eq!(center.read(cx).usage.len(), 1);
            assert_eq!(f.key.as_ref(), Some(&personal));
            f.confirm_reset = Some("old".into());
            f.choose_source(Some(Source::PiAnthropic), cx);
            assert!(f.confirm_reset.is_none());
            assert!(!f.can_switch());
            assert_eq!(f.key.as_ref().unwrap().billing, "anthropic");
            assert_eq!(f.follow.key.as_ref(), Some(&personal));
            assert_eq!(f.session, Some(1));
            f.context(native(Kind::Claude), "/fixture".into(), Some(2), cx);
            assert_eq!(f.key.as_ref().unwrap().billing, "anthropic");
            f.choose_source(Some(Source::Native(Kind::Codex)), cx);
            assert_eq!(f.key.as_ref().unwrap().profile, work);
            assert!(!f.can_switch_session());
            assert!(f.can_switch());
            assert!(f.account_target(Kind::Codex, cx).session.is_none());
        });
        center.update(cx, |c, cx| {
            c.usage.get_mut(&personal).unwrap().complete(Ok(Snapshot {
                windows: vec![limit(None, 300, 73.)],
                ..Default::default()
            }));
            cx.notify();
        });
        cx.run_until_parked();
        footer.update(cx, |f, cx| {
            assert!(f.state.snapshot.is_none());
            f.choose_source(None, cx);
            assert_eq!(f.kind(), Some(Kind::Claude));
            assert!(f.can_switch());
            assert_eq!(center.read(cx).selected(Kind::Codex, "/fixture"), work);
            f.context(native(Kind::Codex), "/fixture".into(), Some(1), cx);
            assert_eq!(
                f.state.snapshot.as_ref().unwrap().windows[0].used_percent,
                73.
            );
            f.context(
                Follow::new(Some(Kind::Codex), work, None, None),
                "/fixture".into(),
                Some(1),
                cx,
            );
            assert!(f.state.snapshot.is_none());
            assert!(
                center
                    .read(cx)
                    .pollable(std::time::Instant::now())
                    .is_empty()
            );
        });
    }

    #[gpui::test]
    fn late_pi_result_and_invalidated_cache_never_cross_billing_pools(
        cx: &mut gpui::TestAppContext,
    ) {
        let center = cx.update(setup);
        let footer = cx.update(|cx| cx.new(UsageFooter::unbound));
        let pi = |model| Follow::new(Some(Kind::Pi), Default::default(), Some(model), None);
        footer.update(cx, |f, cx| {
            f.context(pi("anthropic/sonnet"), "/fixture".into(), Some(1), cx);
            f.context(pi("openai-codex/gpt"), "/fixture".into(), Some(1), cx);
        });
        center.update(cx, |c, cx| {
            let key = pi("pi:anthropic/opus").key.unwrap();
            c.usage.get_mut(&key).unwrap().complete(Ok(Snapshot {
                windows: vec![limit(None, 300, 27.)],
                ..Default::default()
            }));
            cx.notify();
        });
        cx.run_until_parked();
        footer.update(cx, |f, cx| {
            assert_eq!(f.key.as_ref().unwrap().billing, "openai-codex");
            assert!(f.state.snapshot.is_none());
            f.context(pi("anthropic/opus"), "/fixture".into(), Some(1), cx);
            assert_eq!(
                f.state.snapshot.as_ref().unwrap().windows[0].used_percent,
                27.
            );
        });
        center.update(cx, |c, cx| {
            c.usage.clear();
            cx.notify();
        });
        cx.run_until_parked();
        footer.update(cx, |f, cx| {
            assert!(f.state.snapshot.is_none());
            f.context(pi("custom/gpt"), "/fixture".into(), Some(1), cx);
            f.refresh(true, cx);
            assert!(f.key.is_none() && center.read(cx).usage.is_empty());
        });
    }

    #[gpui::test]
    fn one_chat_switching_pi_models_keeps_every_billing_route_apart(cx: &mut gpui::TestAppContext) {
        let center = cx.update(setup);
        let footer = cx.update(|cx| cx.new(UsageFooter::unbound));
        let pi = |model| Follow::new(Some(Kind::Pi), Default::default(), Some(model), None);
        let bridged = pi("antigravity/gemini-4-neon").key.unwrap();
        let openai = pi("openai/gpt-6.3-astra").key.unwrap();
        footer.update(cx, |f, cx| {
            f.context(
                pi("antigravity/gemini-4-neon"),
                "/fixture".into(),
                Some(1),
                cx,
            );
            assert_eq!(f.key.as_ref(), Some(&bridged));
            assert_eq!(f.display_name(), "Pi · Antigravity");
            assert_eq!(f.follow.group, Some(AgyGroup::Gemini));
            f.context(pi("openai/gpt-6.3-astra"), "/fixture".into(), Some(1), cx);
            assert_eq!(f.key.as_ref(), Some(&openai));
            assert_eq!(f.display_name(), "Pi · OpenAI");
            assert_eq!(f.follow.group, None);
        });
        // The bridge's report lands after the switch, beside the native pools.
        center.update(cx, |c, cx| {
            c.usage.get_mut(&bridged).unwrap().complete(Ok(Snapshot {
                windows: vec![limit(Some("Gemini Models"), 300, 27.)],
                ..Default::default()
            }));
            c.usage
                .get_mut(&openai)
                .unwrap()
                .complete(Err(FetchError::unmatched("API key")));
            assert_eq!(c.usage.len(), 2);
            cx.notify();
        });
        cx.run_until_parked();
        let codex = native(Kind::Codex).key;
        footer.update(cx, |f, cx| {
            assert!(f.state.snapshot.is_none());
            assert!(f.state.error.as_ref().unwrap().unmatched);
            // Another subscription can still be viewed, and stays put while
            // the chat moves on.
            f.choose_source(Some(Source::Native(Kind::Codex)), cx);
            f.context(
                pi("antigravity/gemini-4-carbon"),
                "/fixture".into(),
                Some(1),
                cx,
            );
            assert_eq!(f.key, codex);
            assert!(f.state.snapshot.is_none());
            f.choose_source(None, cx);
            assert_eq!(f.key.as_ref(), Some(&bridged));
            assert_eq!(
                f.state.snapshot.as_ref().unwrap().windows[0].used_percent,
                27.
            );
            // This computer's bridge says nothing about a remote one.
            f.context(
                pi("antigravity/gemini-4-carbon"),
                "remote://env/code".into(),
                Some(2),
                cx,
            );
            assert!(f.key.is_none() && f.state.snapshot.is_none());
        });
    }

    #[gpui::test]
    fn source_picker_works_without_a_model_and_returns_to_follow(cx: &mut gpui::TestAppContext) {
        let center = cx.update(setup);
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| cx.new(UsageFooter::unbound))
                .unwrap()
        });
        window
            .update(cx, |f, window, cx| f.toggle(window, cx))
            .unwrap();
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        for selector in [
            "usage-source-toggle",
            "usage-source-4",
            "usage-source-toggle",
            "usage-source-0",
        ] {
            visual.refresh().unwrap();
            let bounds = visual.debug_bounds(selector).unwrap();
            visual.simulate_click(bounds.center(), Default::default());
            visual.run_until_parked();
        }
        window
            .update(visual, |f, _, cx| {
                assert!(f.open && !f.choosing && f.manual.is_none() && f.key.is_none());
                let usage = &center.read(cx).usage;
                assert_eq!(usage.len(), 1);
                assert_eq!(usage.keys().next().unwrap().billing, "openai-codex");
            })
            .unwrap();
    }

    #[gpui::test]
    fn bar_width_tracks_remaining_and_reset(cx: &mut gpui::TestAppContext) {
        let footer = cx.update(|cx| cx.new(|cx| UsageFooter::new(Kind::Codex, cx)));
        footer.update(cx, |footer, _| {
            let w = limit(None, 300, 2.);
            footer.show_remaining = false;
            assert_eq!(footer.bar_values(&w, 9), (2., 0.02));
            assert_eq!(footer.bar_values(&w, 10), (0., 0.));
            footer.show_remaining = true;
            assert_eq!(footer.bar_values(&w, 9), (2., 0.98));
            assert_eq!(footer.bar_values(&w, 10), (0., 1.));
        });
    }

    #[gpui::test]
    fn details_open_with_keyboard_escape_restores_focus_and_provider_caches_stay_separate(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(bind);
        let center = cx.update(setup);
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| UsageFooter::new(Kind::Codex, cx))
            })
            .unwrap()
        });
        window
            .update(cx, |footer, w, cx| {
                footer.state.complete(Ok(Snapshot {
                    windows: vec![usage::Window {
                        used_percent: 28.,
                        group: None,
                        minutes: 300,
                        resets_at: None,
                    }],
                    updated_at: usage::now_ms(),
                    ..Default::default()
                }));
                w.focus(&footer.trigger, cx);
            })
            .unwrap();
        cx.refresh().unwrap();
        cx.simulate_keystrokes(window.into(), "enter");
        cx.run_until_parked();
        window
            .update(cx, |footer, w, cx| {
                assert!(footer.open);
                assert!(footer.details.is_focused(w));
                cx.notify();
            })
            .unwrap();
        cx.simulate_keystrokes(window.into(), "escape");
        cx.run_until_parked();
        window
            .update(cx, |footer, w, cx| {
                assert!(!footer.open);
                assert!(footer.trigger.is_focused(w));
                footer.choose_source(Some(Source::Native(Kind::Claude)), cx);
                assert!(footer.state.snapshot.is_none());
            })
            .unwrap();
        // A late Codex response belongs to Codex, while Claude stays in view.
        center.update(cx, |accounts, cx| {
            accounts
                .usage
                .get_mut(&native(Kind::Codex).key.unwrap())
                .unwrap()
                .complete(Ok(Snapshot {
                    windows: vec![limit(None, 300, 42.)],
                    ..Default::default()
                }));
            cx.notify();
        });
        cx.run_until_parked();
        window
            .update(cx, |footer, _, cx| {
                assert!(footer.state.snapshot.is_none());
                footer.choose_source(None, cx);
                assert_eq!(
                    footer.state.snapshot.as_ref().unwrap().windows[0].used_percent,
                    42.
                );
            })
            .unwrap();
    }
    #[test]
    fn failed_refresh_keeps_snapshot_but_sign_out_clears_it() {
        let mut state = CachedUsage {
            snapshot: Some(Snapshot::default()),
            fetching: true,
            ..Default::default()
        };
        state.complete(Err(FetchError::failed("Offline")));
        assert!(state.snapshot.is_some());
        assert!(!state.fetching);
        state.complete(Err(FetchError::unavailable("Signed out")));
        assert!(state.snapshot.is_none());
        state.complete(Ok(Snapshot::default()));
        assert!(state.error.is_none());
    }

    #[test]
    fn grouped_windows_prefix_group_name_while_codex_and_claude_stay_unchanged() {
        let plain_5h = usage::Window {
            used_percent: 25.,
            group: None,
            minutes: 300,
            resets_at: None,
        };
        let plain_wk = usage::Window {
            used_percent: 50.,
            group: None,
            minutes: 10_080,
            resets_at: None,
        };
        assert_eq!(window_card_title(&plain_5h), t("usage.five_hour"));
        assert_eq!(window_card_title(&plain_wk), t("usage.weekly"));

        let gemini_5h = usage::Window {
            used_percent: 12.,
            group: Some("Gemini Models".into()),
            minutes: 300,
            resets_at: None,
        };
        let third_party_wk = usage::Window {
            used_percent: 100.,
            group: Some("Claude and GPT models".into()),
            minutes: 10_080,
            resets_at: None,
        };
        assert_eq!(
            window_card_title(&gemini_5h),
            format!("Gemini Models · {}", t("usage.five_hour"))
        );
        assert_eq!(
            window_card_title(&third_party_wk),
            format!("Claude and GPT models · {}", t("usage.weekly"))
        );
    }

    #[test]
    fn detail_cards_do_not_keep_showing_a_window_that_already_reset() {
        let window = usage::Window {
            used_percent: 100.,
            group: None,
            minutes: 300,
            resets_at: Some(1_000),
        };
        assert_eq!(card_used(&window, 999), 100.);
        assert_eq!(card_used(&window, 1_000), 0.);
        assert_eq!(card_used(&window, 5_000), 0.);
    }

    #[test]
    fn supports_quota_matches_subscription_providers_and_pi_billing() {
        assert!(!supports_quota(Kind::OpenCode, None));
        assert!(supports_quota(Kind::OpenCode, Some("opencode-go/model")));
        for kind in [Kind::Claude, Kind::Codex, Kind::Antigravity, Kind::Devin] {
            assert!(supports_quota(kind, None), "{kind:?} should support quota");
        }
        assert!(supports_quota(Kind::Pi, Some("anthropic/claude-opus-4-6")));
        assert!(supports_quota(
            Kind::Pi,
            Some("pi:anthropic/claude-sonnet-4-6")
        ));
        assert!(supports_quota(Kind::Pi, Some("openai-codex/gpt-5")));
        assert!(supports_quota(Kind::Pi, Some("antigravity/gemini-4-neon")));
        assert!(!supports_quota(Kind::Pi, Some("openai/gpt-6.3-astra")));
        assert!(!supports_quota(Kind::Pi, None));
        assert!(!supports_quota(Kind::Pi, Some("google/gemini-2.5-pro")));
        for kind in [Kind::Cursor, Kind::Grok, Kind::Omp, Kind::Fx, Kind::Hermes] {
            assert!(!supports_quota(kind, Some("any")), "{kind:?} has no quota");
        }
    }

    #[test]
    fn inline_quota_resolves_antigravity_groups_per_model() {
        let now = 1_000_000;
        let snapshot = Snapshot {
            windows: vec![
                usage::Window {
                    group: Some("Gemini Models".into()),
                    minutes: 300,
                    used_percent: 25.,
                    resets_at: Some(now + 2 * 3_600_000),
                },
                usage::Window {
                    group: Some("Gemini Models".into()),
                    minutes: 10_080,
                    used_percent: 40.,
                    resets_at: Some(now + 4 * 86_400_000),
                },
                usage::Window {
                    group: Some("Claude and GPT models".into()),
                    minutes: 10_080,
                    used_percent: 92.,
                    resets_at: Some(now + 3 * 86_400_000),
                },
            ],
            updated_at: now,
            ..Default::default()
        };
        let state = CachedUsage {
            snapshot: Some(snapshot),
            ..Default::default()
        };
        let gemini = QuotaTarget::new(
            Kind::Antigravity,
            Default::default(),
            Some("gemini-4-neon".into()),
            Some("Gemini 4 Neon".into()),
        );
        let InlineQuota::Ready {
            remaining,
            percent_text,
            countdown_text,
            aria,
            ..
        } = resolve_inline_quota(&gemini, Some(&state), now)
        else {
            panic!("expected ready Gemini quota");
        };
        assert_eq!(remaining, 75.);
        assert_eq!(percent_text, "剩余 75%");
        assert_eq!(countdown_text, "2小时");
        assert!(aria.contains("剩余 75%") && aria.contains("后重置"));

        let bridged = QuotaTarget::new(
            Kind::Pi,
            Default::default(),
            Some("antigravity/gemini-4-neon".into()),
            None,
        );
        assert_eq!(
            resolve_inline_quota(&bridged, Some(&state), now),
            resolve_inline_quota(&gemini, Some(&state), now)
        );

        let claude_3p = QuotaTarget::new(
            Kind::Antigravity,
            Default::default(),
            Some("claude-opus-4-6".into()),
            Some("Claude Opus 4.6".into()),
        );
        let InlineQuota::Ready {
            remaining,
            percent_text,
            countdown_text,
            ..
        } = resolve_inline_quota(&claude_3p, Some(&state), now)
        else {
            panic!("expected ready 3P quota");
        };
        assert_eq!(remaining, 8.);
        assert_eq!(percent_text, "剩余 8%");
        assert_eq!(countdown_text, "3天");

        // When 3P quota group is absent, a 3P model shows explicit Unavailable rather than borrowing Gemini quota.
        let gemini_only = CachedUsage {
            snapshot: Some(Snapshot {
                windows: vec![usage::Window {
                    group: Some("Gemini Models".into()),
                    minutes: 300,
                    used_percent: 10.,
                    resets_at: Some(now + 3_600_000),
                }],
                updated_at: now,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(matches!(
            resolve_inline_quota(&claude_3p, Some(&gemini_only), now),
            InlineQuota::Unavailable { .. }
        ));
        let mut third_party_only = state;
        third_party_only
            .snapshot
            .as_mut()
            .unwrap()
            .windows
            .retain(|w| !w.is_gemini());
        assert!(matches!(
            resolve_inline_quota(&gemini, Some(&third_party_only), now),
            InlineQuota::Unavailable { .. }
        ));
    }

    #[test]
    fn inline_quota_surfaces_low_or_exhausted_weekly_and_handles_reset() {
        let now = 1_000_000;
        let target = QuotaTarget::new(Kind::Codex, Default::default(), None, None);

        // Healthy 5h and healthy weekly -> prefers 5h session window.
        let healthy = CachedUsage {
            snapshot: Some(Snapshot {
                windows: vec![
                    usage::Window {
                        group: None,
                        minutes: 300,
                        used_percent: 20.,
                        resets_at: Some(now + 90 * 60_000),
                    },
                    usage::Window {
                        group: None,
                        minutes: 10_080,
                        used_percent: 45.,
                        resets_at: Some(now + 3 * 86_400_000),
                    },
                ],
                updated_at: now,
                ..Default::default()
            }),
            ..Default::default()
        };
        let InlineQuota::Ready {
            remaining,
            countdown_text,
            ..
        } = resolve_inline_quota(&target, Some(&healthy), now)
        else {
            panic!("expected ready quota");
        };
        assert_eq!(remaining, 80.);
        assert_eq!(countdown_text, "1小时30分钟");

        // Critically low weekly (>= 80% used) overrides healthy 5h so user sees the bottleneck.
        let weekly_low = CachedUsage {
            snapshot: Some(Snapshot {
                windows: vec![
                    usage::Window {
                        group: None,
                        minutes: 300,
                        used_percent: 10.,
                        resets_at: Some(now + 60 * 60_000),
                    },
                    usage::Window {
                        group: None,
                        minutes: 10_080,
                        used_percent: 85.,
                        resets_at: Some(now + 2 * 86_400_000),
                    },
                ],
                updated_at: now,
                ..Default::default()
            }),
            ..Default::default()
        };
        let InlineQuota::Ready { remaining, .. } =
            resolve_inline_quota(&target, Some(&weekly_low), now)
        else {
            panic!("expected low weekly quota");
        };
        assert_eq!(remaining, 15.);

        // Exhausted weekly surfaces 0% remaining.
        let weekly_exhausted = CachedUsage {
            snapshot: Some(Snapshot {
                windows: vec![
                    usage::Window {
                        group: None,
                        minutes: 300,
                        used_percent: 0.,
                        resets_at: Some(now + 60 * 60_000),
                    },
                    usage::Window {
                        group: None,
                        minutes: 10_080,
                        used_percent: 100.,
                        resets_at: Some(now + 2 * 86_400_000),
                    },
                ],
                updated_at: now,
                ..Default::default()
            }),
            ..Default::default()
        };
        let InlineQuota::Ready { remaining, .. } =
            resolve_inline_quota(&target, Some(&weekly_exhausted), now)
        else {
            panic!("expected exhausted weekly quota");
        };
        assert_eq!(remaining, 0.);

        // A window whose reset timestamp already passed resets to 100% remaining and "待重置".
        let passed = CachedUsage {
            snapshot: Some(Snapshot {
                windows: vec![usage::Window {
                    group: None,
                    minutes: 300,
                    used_percent: 100.,
                    resets_at: Some(now),
                }],
                updated_at: now - 10_000,
                ..Default::default()
            }),
            ..Default::default()
        };
        let InlineQuota::Ready {
            remaining,
            percent_text,
            countdown_text,
            ..
        } = resolve_inline_quota(&target, Some(&passed), now)
        else {
            panic!("expected reset quota");
        };
        assert_eq!(remaining, 100.);
        assert_eq!(percent_text, "剩余 100%");
        assert_eq!(countdown_text, "待重置");
    }

    #[test]
    fn inline_quota_loading_cache_and_unavailable_states() {
        let now = 1_000_000;
        let codex = QuotaTarget::new(Kind::Codex, Default::default(), None, None);
        let pi_codex = QuotaTarget::new(
            Kind::Pi,
            Default::default(),
            Some("openai-codex/gpt-6-astra".into()),
            Some("GPT-6 Astra".into()),
        );
        let pi_openai = QuotaTarget::new(
            Kind::Pi,
            Default::default(),
            Some("openai/gpt-6.3-astra".into()),
            Some("GPT-6.3 Astra".into()),
        );
        let opencode = QuotaTarget::new(Kind::OpenCode, Default::default(), None, None);
        let cursor = QuotaTarget::new(Kind::Cursor, Default::default(), None, None);

        // Unfetched supported providers show Loading rather than blank.
        assert_eq!(resolve_inline_quota(&codex, None, now), InlineQuota::Loading);
        assert_eq!(
            resolve_inline_quota(&pi_codex, Some(&CachedUsage::default()), now),
            InlineQuota::Loading
        );
        // Unsupported providers always show explicit Unsupported placeholder, never 0% or blank.
        assert!(matches!(
            resolve_inline_quota(&cursor, None, now),
            InlineQuota::Unsupported { .. }
        ));
        assert!(matches!(
            resolve_inline_quota(&opencode, None, now),
            InlineQuota::Unsupported { .. }
        ));

        // Fetching with no cache -> Loading placeholder.
        let loading = CachedUsage {
            fetching: true,
            ..Default::default()
        };
        assert_eq!(
            resolve_inline_quota(&codex, Some(&loading), now),
            InlineQuota::Loading
        );
        assert!(matches!(
            resolve_inline_quota(&cursor, Some(&loading), now),
            InlineQuota::Unsupported { .. }
        ));

        // Fetching while cached snapshot exists -> keeps showing cached snapshot and marks updating.
        let refreshing = CachedUsage {
            fetching: true,
            snapshot: Some(Snapshot {
                windows: vec![usage::Window {
                    group: None,
                    minutes: 300,
                    used_percent: 30.,
                    resets_at: Some(now + 3_600_000),
                }],
                updated_at: now,
                account_tag: Some("acct-a".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(matches!(
            resolve_inline_quota(&pi_codex, Some(&refreshing), now),
            InlineQuota::Ready {
                remaining,
                updating: true,
                stale_reason: None,
                ..
            } if remaining == 70.
        ));

        // Transient error on same account retains last valid snapshot with stale_reason, then recovers.
        let mut stale = refreshing.clone();
        stale.complete(Err(FetchError::failed("Could not fetch Pi usage. Try refreshing.")
            .with_account_tag(Some("acct-a".into()))));
        assert!(matches!(
            resolve_inline_quota(&pi_codex, Some(&stale), now),
            InlineQuota::Ready {
                remaining,
                updating: false,
                stale_reason: Some(_),
                ..
            } if remaining == 70.
        ));

        // Account switch error (different account_tag) discards old snapshot rather than mixing accounts.
        stale.complete(Err(FetchError::failed("Could not fetch Pi usage. Try refreshing.")
            .with_account_tag(Some("acct-b".into()))));
        assert!(matches!(
            resolve_inline_quota(&pi_codex, Some(&stale), now),
            InlineQuota::Unavailable { .. }
        ));

        // Pi OpenAI reports its explicit unmatched billing reason instead of blank or 0%.
        let api_key = CachedUsage {
            error: Some(FetchError::unmatched(
                "Subscription usage is unavailable for Pi API keys.",
            )),
            ..Default::default()
        };
        assert!(matches!(
            resolve_inline_quota(&pi_openai, Some(&api_key), now),
            InlineQuota::Unsupported { ref label, .. } if label == "API 计费"
        ));

        // Failed / unavailable without cache shows explicit Unavailable placeholder (never 0%).
        let failed = CachedUsage {
            error: Some(FetchError::failed("Offline")),
            ..Default::default()
        };
        assert!(matches!(
            resolve_inline_quota(&codex, Some(&failed), now),
            InlineQuota::Unavailable { .. }
        ));
        assert!(matches!(
            resolve_inline_quota(&pi_codex, Some(&failed), now),
            InlineQuota::Unavailable { .. }
        ));
    }
}
