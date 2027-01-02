//! Shared provider accounts, identities and per-account subscription snapshots.
pub(crate) mod codex_space;
mod masked;
pub(crate) mod resets;
mod signin;
pub(crate) mod ui;
use crate::{
    input::{self, Input},
    runtime::{Database, locked, read_store},
};
use gpui::{
    App, Context, Entity, EventEmitter, Focusable, Global, Subscription, Task, Window, prelude::*,
};
use monocode_core::{
    accounts::{self, Account, AuthAction, Book, Profile},
    provider::Kind,
    usage::{self, FetchError, Snapshot},
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub(crate) struct Shared(pub Entity<Accounts>);
impl Global for Shared {}
pub(crate) fn get(cx: &App) -> Option<Entity<Accounts>> {
    cx.try_global::<Shared>().map(|s| s.0.clone())
}
pub(crate) fn install(store: Database, cx: &mut App) {
    if get(cx).is_some() {
        return;
    }
    let (root, book) = read_store(&store, |db| {
        Ok((
            db.data_dir().map(Path::to_path_buf),
            db.provider_accounts()?,
        ))
    })
    .unwrap_or_else(|_| {
        let root = locked(&store)
            .ok()
            .and_then(|db| db.data_dir().map(Path::to_path_buf));
        (root, Book::default())
    });
    let root = root.unwrap_or_else(|| {
        std::env::temp_dir().join(format!(
            "monocode-test-accounts-{}",
            monocode_core::mono::new_id()
        ))
    });
    let center = cx.new(|cx| Accounts::new(root, book, store, cx));
    cx.set_global(Shared(center));
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    pub kind: Kind,
    pub profile: Profile,
    pub billing: String,
    // A Pi OAuth grant belongs to one project, not the global Pi meter.
    pub pi_binding: Option<(String, String)>,
}
impl Key {
    pub(crate) fn new(kind: Kind, profile: Profile, model: Option<&str>) -> Self {
        let billing = if kind == Kind::Pi {
            model
                .unwrap_or("")
                .trim()
                .trim_start_matches("pi:")
                .split('/')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        } else {
            String::new()
        };
        Self {
            kind,
            profile,
            billing,
            pi_binding: None,
        }
    }
    pub(crate) fn bind_pi(&mut self, project: &str, tag: Option<&String>) {
        if self.kind == Kind::Pi
            && matches!(self.billing.as_str(), "openai" | "openai-codex")
            && !project.is_empty()
        {
            self.pi_binding = Some((project.into(), tag.cloned().unwrap_or_default()));
        }
    }
    /// The provider whose usage report a refresh reads. Pi's Antigravity
    /// bridge asks `agy`, so its windows and pace are Antigravity's.
    pub(crate) fn meter(&self) -> Kind {
        if self.kind == Kind::Pi && self.billing == "antigravity" {
            Kind::Antigravity
        } else {
            self.kind
        }
    }
    fn model(&self) -> Option<String> {
        (!self.billing.is_empty()).then(|| format!("{}/", self.billing))
    }
}
/// A usage key no view asked about for this long stops being polled.
pub(crate) const POLL_TTL: Duration = Duration::from_secs(10 * 60);
/// A fetch still running after this long is abandoned so the key can recover.
pub(crate) const FETCH_WATCHDOG: Duration = Duration::from_secs(120);
/// Backoff after a fetch was abandoned by the watchdog.
const WATCHDOG_BACKOFF: Duration = Duration::from_secs(60);
/// Re-check account identity after this interval so plan or workspace changes never stay cached forever.
const IDENTITY_REFRESH_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Clone, Default)]
pub(crate) struct Cached {
    pub snapshot: Option<Snapshot>,
    pub snapshot_at: Option<Instant>,
    pub fetching: bool,
    pub error: Option<FetchError>,
    pub attempted: Option<Instant>,
    pub next_allowed: Option<Instant>,
    pub generation: u64,
    pub queued: bool,
    /// When a view last asked for this key. Only recently referenced keys
    /// are polled in the background.
    pub referenced: Option<Instant>,
    /// Identifies the running fetch, so the watchdog and a late result from
    /// an abandoned fetch cannot clobber a newer one.
    pub fetch_id: u64,
}
impl Cached {
    pub(crate) fn recently_referenced(&self, now: Instant) -> bool {
        self.referenced
            .is_some_and(|at| now.saturating_duration_since(at) < POLL_TTL)
    }
    /// Start a fetch; returns its id.
    pub(crate) fn begin_fetch(&mut self, now: Instant) -> u64 {
        self.fetching = true;
        self.attempted = Some(now);
        self.fetch_id += 1;
        self.fetch_id
    }
    /// The watchdog fired for fetch `id`: give up on it if it still runs.
    pub(crate) fn abandon_fetch(&mut self, id: u64, now: Instant) -> bool {
        if !self.fetching || self.fetch_id != id {
            return false;
        }
        self.fetching = false;
        self.fetch_id += 1;
        self.next_allowed = Some(now + WATCHDOG_BACKOFF);
        self.error = Some(FetchError::failed(
            "Usage request did not finish. It will retry shortly.",
        ));
        true
    }
    /// A turn with this provider just finished: its CLI renewed the token,
    /// so an "updates after your next message" backoff no longer applies.
    pub(crate) fn clear_after_turn(&mut self) -> bool {
        if !self.error.as_ref().is_some_and(|error| error.after_turn) {
            return false;
        }
        self.next_allowed = None;
        self.attempted = None;
        true
    }
    pub(crate) fn complete(&mut self, result: Result<Snapshot, FetchError>) {
        self.complete_at(result, Instant::now());
    }
    pub(crate) fn complete_at(
        &mut self,
        result: Result<Snapshot, FetchError>,
        started_at: Instant,
    ) {
        self.fetching = false;
        match result {
            Ok(snapshot) => {
                self.snapshot = Some(snapshot);
                self.snapshot_at = Some(started_at);
                self.error = None;
                self.next_allowed = None;
            }
            Err(error) => {
                let account_changed = error.account_tag.is_some()
                    && self
                        .snapshot
                        .as_ref()
                        .and_then(|s| s.account_tag.as_ref())
                        .is_some_and(|cached| Some(cached) != error.account_tag.as_ref());
                if error.unavailable || account_changed {
                    self.snapshot = None;
                    self.snapshot_at = None;
                }
                self.next_allowed = error
                    .backoff_secs
                    .map(|secs| Instant::now() + Duration::from_secs(secs));
                self.error = Some(error);
            }
        }
    }
    pub(crate) fn in_backoff(&self, now: Instant) -> bool {
        self.next_allowed.is_some_and(|until| now < until)
    }
}
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Tone {
    Ready,
    Low,
    Exhausted,
    Checking,
    Unknown,
}
pub(crate) struct Status {
    pub tone: Tone,
    pub label: String,
    pub detail: Option<String>,
}
/// Accounts is app-global. A selection belongs to one footer, not every window
/// displaying this project (or even the same saved conversation).
#[derive(Clone)]
pub(crate) struct AccountTarget {
    pub footer: gpui::EntityId,
    pub kind: Kind,
    pub project: String,
    /// None means project default only, never infer a conversation from focus.
    pub session: Option<i64>,
}
#[derive(Clone)]
pub(crate) enum AccountEvent {
    Updated,
    AuthStarted,
    PickerDismiss(gpui::EntityId),
    Manage,
    Authenticated(Kind, String),
    Removing(Kind, String),
    Choose(AccountTarget, String),
    Selected(AccountTarget, String),
    SelectionFailed(gpui::EntityId, &'static str),
}
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Surface {
    Settings,
    InlineSettings,
    Footer,
}
struct Editor {
    kind: Kind,
    id: Option<String>,
    input: Entity<Input>,
    surface: Surface,
    previous_focus: Option<gpui::FocusHandle>,
    _submit: Subscription,
    _changed: Subscription,
}
struct SignIn {
    kind: Kind,
    profile: Profile,
    action: AuthAction,
    surface: Surface,
    cancel: Arc<AtomicBool>,
    complete: bool,
    error: Option<String>,
    adding: Option<Account>,
    started: Instant,
}
struct Picker {
    footer: gpui::EntityId,
    index: usize,
}
pub(crate) struct Accounts {
    pub book: Book,
    pub root: PathBuf,
    pub usage: HashMap<Key, Cached>,
    pub reset_actions: HashMap<Key, resets::ResetAction>,
    pub identities: HashMap<(Kind, String), accounts::Identity>,
    identity_loading: std::collections::HashSet<(Kind, String)>,
    identity_loaded_at: HashMap<(Kind, String), Instant>,
    identity_generation: HashMap<(Kind, String), u64>,
    store: Database,
    editor: Option<Editor>,
    signin: Option<SignIn>,
    pub error: Option<String>,
    working: bool,
    pub mask_emails: bool,
    pub show_remaining: bool,
    revealed: std::collections::HashSet<(Kind, String)>,
    dialog_focus: gpui::FocusHandle,
    dialog_presented: bool,
    previous_focus: Option<gpui::FocusHandle>,
    picker_focus: gpui::FocusHandle,
    picker: Option<Picker>,
    _clock: Task<()>,
}
impl EventEmitter<AccountEvent> for Accounts {}
/// Single foreground cadence for every window, including on reactivation.
pub(crate) struct UsageTick;
impl EventEmitter<UsageTick> for Accounts {}
impl Accounts {
    fn new(root: PathBuf, book: Book, store: Database, cx: &mut Context<Self>) -> Self {
        let clock = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(30))
                    .await;
                if this
                    .update(cx, |this, cx| {
                        // Nobody sees usage while Monocode is in the background;
                        // reactivation refreshes what is on screen.
                        if crate::pulse::app_active(cx) {
                            this.poll(cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        Self {
            book,
            root,
            store,
            usage: HashMap::new(),
            reset_actions: HashMap::new(),
            identities: HashMap::new(),
            identity_loading: Default::default(),
            identity_loaded_at: HashMap::new(),
            identity_generation: Default::default(),
            editor: None,
            signin: None,
            error: None,
            working: false,
            mask_emails: true,
            show_remaining: false,
            revealed: Default::default(),
            dialog_focus: cx.focus_handle(),
            dialog_presented: false,
            previous_focus: None,
            picker_focus: cx.focus_handle(),
            picker: None,
            _clock: clock,
        }
    }
    pub(crate) fn profile(&self, id: &str) -> Profile {
        Profile::new(id, &self.root)
    }
    pub(crate) fn hide_emails(&mut self) {
        self.revealed.clear();
    }
    pub(crate) fn open_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.picker = None;
        window.focus(&self.picker_focus, cx);
        cx.notify();
    }
    fn picker_key(
        &mut self,
        target: &AccountTarget,
        selected: &str,
        event: &gpui::KeyDownEvent,
        cx: &mut Context<Self>,
    ) {
        let rows = self.book.list(target.kind);
        if rows.is_empty() {
            return;
        }
        if self
            .picker
            .as_ref()
            .is_none_or(|p| p.footer != target.footer)
        {
            self.picker = Some(Picker {
                footer: target.footer,
                index: rows
                    .iter()
                    .position(|a| a.id == selected)
                    .unwrap_or_default(),
            });
        }
        let picker = self.picker.as_mut().unwrap();
        match event.keystroke.key.as_str() {
            "down" => picker.index = (picker.index + 1) % rows.len(),
            "up" => picker.index = (picker.index + rows.len() - 1) % rows.len(),
            "home" => picker.index = 0,
            "end" => picker.index = rows.len() - 1,
            "enter" | "space" => {
                let id = rows[picker.index.min(rows.len() - 1)].id.clone();
                self.choose(target.clone(), id, cx);
            }
            "escape" | "tab" => cx.emit(AccountEvent::PickerDismiss(target.footer)),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }
    pub(crate) fn suggestion(&self, kind: Kind, selected: &str) -> Option<Account> {
        let now = usage::now_ms();
        let selected_space = (kind == Kind::Codex)
            .then(|| {
                self.identities
                    .get(&(Kind::Codex, selected.to_owned()))
                    .and_then(|i| i.codex_space.as_ref())
                    .and_then(accounts::CodexSpace::verified_space_id)
            })
            .flatten();
        let room = |id: &str| {
            self.usage
                .get(&Key::new(kind, self.profile(id), None))?
                .snapshot
                .as_ref()?
                .headroom(now)
        };
        if room(selected)? > 20. {
            return None;
        }
        self.book
            .list(kind)
            .into_iter()
            .filter(|a| a.id != selected)
            .filter(|a| {
                if kind != Kind::Codex {
                    return true;
                }
                let cand_space = self
                    .identities
                    .get(&(Kind::Codex, a.id.clone()))
                    .and_then(|i| i.codex_space.as_ref());
                if cand_space.is_some_and(|s| s.source_conflict) {
                    return false;
                }
                match (
                    selected_space,
                    cand_space.and_then(accounts::CodexSpace::verified_space_id),
                ) {
                    (Some(a_id), Some(b_id)) => a_id != b_id,
                    _ => false,
                }
            })
            .filter_map(|a| {
                let n = room(&a.id)?;
                (n > 20.).then_some((a, n))
            })
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(a, _)| a)
    }
    pub(crate) fn has_custom_label(&self, account: &Account) -> bool {
        if !account.is_default() {
            return true;
        }
        self.book.accounts.iter().any(|saved| {
            saved.is_default()
                && saved.provider == account.provider
                && !saved.label.trim().is_empty()
                && saved.label != "Default account"
        })
    }
    pub(crate) fn codex_display(&self, account: &Account) -> codex_space::CodexDisplay {
        let list = self.book.list(Kind::Codex);
        let peers =
            codex_space::shared_space_peer_names(&account.id, &list, &self.identities, |a| {
                self.display_name(a).to_owned()
            });
        codex_space::describe_codex_account(
            account,
            self.display_name(account),
            self.has_custom_label(account),
            self.identities.get(&(Kind::Codex, account.id.clone())),
            peers,
        )
    }
    pub(crate) fn codex_display_by_id(&self, id: &str) -> Option<codex_space::CodexDisplay> {
        self.book
            .list(Kind::Codex)
            .into_iter()
            .find(|a| a.id == id)
            .map(|account| self.codex_display(&account))
    }
    pub(crate) fn codex_auto_switch_target(
        &self,
        current_id: &str,
        enabled: bool,
        require_current_exhausted: bool,
        now_ms: i64,
    ) -> Option<Account> {
        let accounts = self.book.list(Kind::Codex);
        codex_space::select_auto_switch_target(
            enabled,
            Kind::Codex,
            current_id,
            &accounts,
            &self.identities,
            |id| {
                self.usage
                    .get(&Key::new(Kind::Codex, self.profile(id), None))
            },
            now_ms,
            require_current_exhausted,
        )
    }
    pub(crate) fn codex_exhausted_space_resets(
        &self,
        current_id: &str,
        current_reset: Option<i64>,
        now_ms: i64,
    ) -> Vec<(String, Option<i64>)> {
        let accounts = self.book.list(Kind::Codex);
        codex_space::exhausted_space_resets(
            current_id,
            current_reset,
            &accounts,
            &self.identities,
            |id| {
                self.usage
                    .get(&Key::new(Kind::Codex, self.profile(id), None))
            },
            |account| self.codex_display(account),
            now_ms,
        )
    }
    pub(crate) fn selected(&self, kind: Kind, project: &str) -> Profile {
        self.profile(&self.book.selected(kind, project))
    }
    /// React's `accountStatus`: a tone, a word, and an optional detail.
    pub(crate) fn status(&self, kind: Kind, id: &str) -> Status {
        let key = Key::new(kind, self.profile(id), None);
        let checking = Status {
            tone: Tone::Checking,
            label: crate::i18n::t("run.checking").into(),
            detail: None,
        };
        let Some(state) = self.usage.get(&key) else {
            return checking;
        };
        let now = usage::now_ms();
        if let Some(snapshot) = &state.snapshot
            && let Some(headroom) = snapshot.headroom(now)
        {
            if headroom <= 0. {
                return Status {
                    tone: Tone::Exhausted,
                    label: crate::i18n::t("run.exhausted").into(),
                    detail: snapshot
                        .exhausted_reset()
                        .filter(|at| *at > now)
                        .map(|at| format!("back in {}", usage::duration(at - now))),
                };
            }
            if headroom <= 20. {
                return Status {
                    tone: Tone::Low,
                    label: crate::i18n::t("run.running_low").into(),
                    detail: Some(format!("{headroom:.0}% left")),
                };
            }
            return Status {
                tone: Tone::Ready,
                label: crate::i18n::t("run.ready").into(),
                detail: None,
            };
        }
        if state.fetching || (state.snapshot.is_none() && state.error.is_none()) {
            return checking;
        }
        Status {
            tone: Tone::Unknown,
            label: state
                .error
                .as_ref()
                .map(|e| e.message.clone())
                .unwrap_or_else(|| "Usage unavailable".into()),
            detail: None,
        }
    }
    /// Keys a view asked about within [`POLL_TTL`].
    pub(crate) fn pollable(&self, now: Instant) -> Vec<Key> {
        self.usage
            .iter()
            .filter(|(_, state)| state.recently_referenced(now))
            .map(|(key, _)| key.clone())
            .collect()
    }
    /// Background cadence: refresh only keys still referenced by a view.
    fn poll(&mut self, cx: &mut Context<Self>) {
        cx.emit(UsageTick);
        for key in self.pollable(Instant::now()) {
            self.refresh_unreferenced(key, false, cx);
        }
    }
    /// A view asks for `key`: keep it polled and refresh it when due.
    pub(crate) fn refresh(&mut self, key: Key, force: bool, cx: &mut Context<Self>) {
        self.usage.entry(key.clone()).or_default().referenced = Some(Instant::now());
        self.refresh_unreferenced(key, force, cx);
    }
    /// A one-shot read. Menus and the footer must not lease every visited
    /// provider/account to the ten-minute background poller.
    pub(crate) fn refresh_unreferenced(&mut self, key: Key, force: bool, cx: &mut Context<Self>) {
        let state = self.usage.entry(key.clone()).or_default();
        if cfg!(test) {
            return;
        }
        if state.fetching {
            state.queued |= force;
            return;
        }
        let now = Instant::now();
        if !force && state.in_backoff(now) {
            return;
        }
        let reset = state.snapshot.as_ref().is_some_and(|s| {
            s.windows.iter().any(|w| {
                w.resets_at
                    .is_some_and(|at| at > s.updated_at && at <= usage::now_ms())
            })
        });
        let interval = usage::refresh_interval_secs(key.meter(), reset);
        if !force
            && state
                .attempted
                .is_some_and(|at| at.elapsed() < Duration::from_secs(interval))
        {
            return;
        }
        if force {
            state.next_allowed = None;
        }
        self.spawn_refresh(key, cx);
    }
    /// Event-driven fast refresh (after a turn completes or when opening the
    /// usage popover). Respects active fetches and 429/401 backoff windows.
    pub(crate) fn refresh_if_stale(&mut self, key: Key, max_age: Duration, cx: &mut Context<Self>) {
        let max_age = max_age.max(Duration::from_secs(usage::min_auto_refresh_secs(
            key.meter(),
        )));
        let state = self.usage.entry(key.clone()).or_default();
        if cfg!(test) {
            return;
        }
        if state.fetching || state.in_backoff(Instant::now()) {
            return;
        }
        if state.attempted.is_some_and(|at| at.elapsed() < max_age) {
            return;
        }
        self.spawn_refresh(key, cx);
    }
    /// A turn with `key`'s provider finished: clear an expired-token backoff
    /// (the CLI just renewed the token) and refresh right away.
    pub(crate) fn turn_finished(&mut self, key: Key, cx: &mut Context<Self>) {
        let state = self.usage.entry(key.clone()).or_default();
        if state.clear_after_turn() {
            if state.fetching {
                state.queued = true;
                return;
            }
            self.refresh_unreferenced(key, true, cx);
            return;
        }
        self.refresh_if_stale(key, Duration::from_secs(15), cx);
    }
    fn spawn_refresh(&mut self, key: Key, cx: &mut Context<Self>) {
        let fetch_started = Instant::now();
        let state = self.usage.entry(key.clone()).or_default();
        let fetch = state.begin_fetch(fetch_started);
        let generation = state.generation;
        // The fetch runs blocking probes; never let one stuck probe leave the
        // key "checking" forever.
        let watchdog = key.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(FETCH_WATCHDOG).await;
            let _ = this.update(cx, |this, cx| {
                if let Some(state) = this.usage.get_mut(&watchdog)
                    && state.abandon_fetch(fetch, Instant::now())
                {
                    log::warn!("usage fetch for {} timed out", watchdog.kind.id());
                    cx.notify();
                }
            });
        })
        .detach();
        let request = key.clone();
        let work = cx.background_executor().spawn(async move {
            if let Some((project, tag)) = &request.pi_binding {
                usage::pi_route::fetch_bound(std::path::Path::new(project), &request.billing, tag)
            } else {
                usage::fetch_for(request.kind, &request.profile, request.model().as_deref())
            }
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if key.profile.id != accounts::DEFAULT
                    && !this.book.exists(key.kind, &key.profile.id)
                {
                    return;
                }
                let state = this.usage.entry(key.clone()).or_default();
                if state.generation != generation || state.fetch_id != fetch {
                    return;
                }
                let queued = std::mem::take(&mut state.queued);
                let refreshed = result.is_ok();
                let unavailable = matches!(&result, Err(e) if e.unavailable);
                state.complete_at(result, fetch_started);
                let snapshot = state.snapshot.clone();
                if refreshed
                    && let Some(action) = this.reset_actions.get_mut(&key)
                    && !action.applying()
                {
                    action.row = None;
                }
                if refreshed && let Some(snapshot) = snapshot.as_ref() {
                    this.handle_refreshed_snapshot_identity(&key, snapshot, fetch_started, cx);
                } else if unavailable && key.kind == Kind::Codex {
                    this.identity_loaded_at
                        .remove(&(key.kind, key.profile.id.clone()));
                }
                if queued {
                    this.refresh(key, true, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    pub(crate) fn apply_snapshot_identity(&mut self, key: &Key, snapshot: &Snapshot) {
        // Project-bound Pi names live only on the scoped snapshot. Publishing
        // one under (Pi, default) would relabel concurrent projects.
        if key.pi_binding.is_some() {
            return;
        }
        if let Some(identity) = snapshot.identity.clone() {
            self.identities
                .insert((key.kind, key.profile.id.clone()), identity);
        }
        if key.kind == Kind::Codex
            && let Some(meta) = snapshot.codex_meta.as_ref()
        {
            let id_key = (Kind::Codex, key.profile.id.clone());
            if let Some(existing) = self.identities.get_mut(&id_key) {
                existing.apply_codex_usage_update(
                    meta.plan_type.as_deref(),
                    meta.account_id.as_deref(),
                );
            } else if let Some(partial) = accounts::Identity::from_codex_usage_meta(
                meta.plan_type.as_deref(),
                meta.account_id.as_deref(),
            ) {
                self.identities.insert(id_key, partial);
            }
        }
    }
    /// Apply a freshly fetched usage snapshot to cached identity.
    /// Returns `true` when a Codex space conflict was just detected against an identity
    /// loaded before `fetch_started`, so the caller can re-read identity once to distinguish
    /// a space switch on disk from a genuine live conflict.
    pub(crate) fn apply_refreshed_snapshot_identity(
        &mut self,
        key: &Key,
        snapshot: &Snapshot,
        fetch_started: Instant,
    ) -> bool {
        let id_key = (key.kind, key.profile.id.clone());
        let had_conflict = self
            .identities
            .get(&id_key)
            .and_then(|i| i.codex_space.as_ref())
            .is_some_and(|s| s.source_conflict);
        self.apply_snapshot_identity(key, snapshot);
        if key.kind != Kind::Codex {
            return false;
        }
        let has_conflict = self
            .identities
            .get(&id_key)
            .and_then(|i| i.codex_space.as_ref())
            .is_some_and(|s| s.source_conflict);
        let loaded_before_fetch = self
            .identity_loaded_at
            .get(&id_key)
            .is_some_and(|at| *at < fetch_started);
        !had_conflict && has_conflict && loaded_before_fetch
    }
    pub(crate) fn handle_refreshed_snapshot_identity(
        &mut self,
        key: &Key,
        snapshot: &Snapshot,
        fetch_started: Instant,
        cx: &mut Context<Self>,
    ) {
        if self.apply_refreshed_snapshot_identity(key, snapshot, fetch_started) {
            let id_key = (key.kind, key.profile.id.clone());
            // Supersede any stale in-flight identity read so the conflict recheck always runs.
            self.identity_loading.remove(&id_key);
            self.identity_loaded_at.remove(&id_key);
            *self.identity_generation.entry(id_key).or_default() += 1;
            self.identity_with_usage_floor(key.kind, &key.profile.id, Some(fetch_started), cx);
        }
    }
    /// Only the account actually shown, never the provider's whole book.
    pub(crate) fn load_displayed(
        &mut self,
        key: Key,
        force: bool,
        opened: bool,
        cx: &mut Context<Self>,
    ) {
        let kind = key.kind;
        let id = &key.profile.id;
        if self.usage.get(&key).is_some_and(|s| s.fetching) {
            return;
        }
        if accounts::supports_accounts(kind) {
            if !self.book.exists(kind, id) {
                return;
            }
            if force {
                self.recheck_account_pair(kind, id, cx);
                return;
            }
            self.identity_with_usage_floor(kind, id, None, cx);
        }
        if opened {
            self.refresh_if_stale(key, Duration::from_secs(30), cx);
        } else {
            self.refresh_unreferenced(key, force, cx);
        }
    }
    pub(crate) fn load_provider(&mut self, kind: Kind, force: bool, cx: &mut Context<Self>) {
        let usage_floor = force.then(Instant::now);
        for account in self.book.list(kind) {
            let key = Key::new(kind, self.profile(&account.id), None);
            if force {
                if let Some(state) = self.usage.get_mut(&key) {
                    // Supersede any pre-force in-flight usage fetch so its stale response
                    // cannot clobber the freshly loaded identity.
                    state.generation += 1;
                    state.fetching = false;
                    state.queued = false;
                    state.next_allowed = None;
                }
                self.identities.remove(&(kind, account.id.clone()));
                self.identity_loading.remove(&(kind, account.id.clone()));
                self.identity_loaded_at.remove(&(kind, account.id.clone()));
                *self
                    .identity_generation
                    .entry((kind, account.id.clone()))
                    .or_default() += 1;
            }
            self.refresh_unreferenced(key, force, cx);
            self.identity_with_usage_floor(kind, &account.id, usage_floor, cx);
        }
    }
    /// Store a freshly loaded identity and merge eligible cached Codex usage metadata.
    /// Returns `true` when a non-forced identity load hit a new conflict against a cached usage
    /// snapshot started before `identity_started`, signaling a single paired refresh to distinguish
    /// a space switch on disk from a genuine live conflict.
    pub(crate) fn finish_identity(
        &mut self,
        key: (Kind, String),
        identity: Option<accounts::Identity>,
        identity_started: Instant,
        usage_floor: Option<Instant>,
    ) -> bool {
        self.identity_loaded_at.insert(key.clone(), Instant::now());
        if let Some(mut identity) = identity {
            let mut recheck_stale_usage = false;
            if key.0 == Kind::Codex {
                let had_conflict = identity
                    .codex_space
                    .as_ref()
                    .is_some_and(|s| s.source_conflict);
                let usage_key = Key::new(Kind::Codex, self.profile(&key.1), None);
                if let Some(state) = self
                    .usage
                    .get(&usage_key)
                    .filter(|s| !s.fetching && s.error.is_none())
                    .filter(|s| {
                        usage_floor.is_none_or(|floor| s.snapshot_at.is_some_and(|at| at >= floor))
                    })
                    && let Some(meta) = state.snapshot.as_ref().and_then(|s| s.codex_meta.as_ref())
                {
                    identity.apply_codex_usage_update(
                        meta.plan_type.as_deref(),
                        meta.account_id.as_deref(),
                    );
                    let has_conflict = identity
                        .codex_space
                        .as_ref()
                        .is_some_and(|s| s.source_conflict);
                    let usage_older_than_identity =
                        state.snapshot_at.is_some_and(|at| at < identity_started);
                    if usage_floor.is_none()
                        && !had_conflict
                        && has_conflict
                        && usage_older_than_identity
                    {
                        recheck_stale_usage = true;
                    }
                }
            }
            self.identities.insert(key, identity);
            recheck_stale_usage
        } else {
            self.identities.remove(&key);
            false
        }
    }
    fn recheck_account_pair(&mut self, kind: Kind, id: &str, cx: &mut Context<Self>) {
        let floor = Instant::now();
        let key = Key::new(kind, self.profile(id), None);
        if let Some(state) = self.usage.get_mut(&key) {
            state.generation += 1;
            state.fetching = false;
            state.queued = false;
            state.next_allowed = None;
        }
        let id_key = (kind, id.to_owned());
        self.identity_loading.remove(&id_key);
        self.identity_loaded_at.remove(&id_key);
        *self.identity_generation.entry(id_key).or_default() += 1;
        self.refresh_unreferenced(key, true, cx);
        self.identity_with_usage_floor(kind, id, Some(floor), cx);
    }
    fn identity_with_usage_floor(
        &mut self,
        kind: Kind,
        id: &str,
        usage_floor: Option<Instant>,
        cx: &mut Context<Self>,
    ) {
        let key = (kind, id.to_owned());
        if cfg!(test)
            || self
                .identity_loaded_at
                .get(&key)
                .is_some_and(|at| at.elapsed() < IDENTITY_REFRESH_TTL)
            || !self.identity_loading.insert(key.clone())
        {
            return;
        }
        let identity_started = Instant::now();
        let profile = self.profile(id);
        let generation = *self.identity_generation.entry(key.clone()).or_default();
        let work = cx
            .background_executor()
            .spawn(async move { profile.identity(kind) });
        cx.spawn(async move |this, cx| {
            let identity = work.await;
            let _ = this.update(cx, |this, cx| {
                this.identity_loading.remove(&key);
                if this
                    .identity_generation
                    .get(&key)
                    .copied()
                    .unwrap_or_default()
                    != generation
                    || !this.book.exists(key.0, &key.1)
                {
                    return;
                }
                let id_copy = key.1.clone();
                let kind_copy = key.0;
                if this.finish_identity(key, identity, identity_started, usage_floor) {
                    this.recheck_account_pair(kind_copy, &id_copy, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }
    fn persist(
        &mut self,
        book: Book,
        selection: Option<(AccountTarget, String)>,
        cx: &mut Context<Self>,
    ) {
        self.working = true;
        if let Some(editor) = &self.editor {
            editor
                .input
                .update(cx, |input, _| input.set_read_only(true));
        }
        self.error = None;
        let store = self.store.clone();
        let saved = book.clone();
        let work = cx
            .background_executor()
            .spawn(async move { locked(&store)?.save_provider_accounts(&saved) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.working = false;
                if let Some(editor) = &this.editor {
                    editor
                        .input
                        .update(cx, |input, _| input.set_read_only(false));
                }
                match result {
                    Ok(()) => {
                        let added: Vec<_> = book
                            .accounts
                            .iter()
                            .filter(|a| !this.book.exists(Kind::from_id(&a.provider), &a.id))
                            .cloned()
                            .collect();
                        this.book = book;
                        this.editor = None;
                        for account in added {
                            this.invalidate(Kind::from_id(&account.provider), &account.id, cx);
                        }
                        if let Some((target, id)) = selection {
                            cx.emit(AccountEvent::Selected(target, id));
                        }
                        cx.emit(AccountEvent::Updated);
                    }
                    Err(error) => {
                        if let Some((target, _)) = selection {
                            cx.emit(AccountEvent::SelectionFailed(
                                target.footer,
                                "accounts.switch_save_failed",
                            ));
                        } else {
                            this.error = Some(error);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    pub(crate) fn choose(&self, target: AccountTarget, id: String, cx: &mut Context<Self>) {
        // The owning shell validates the session before we change the default.
        cx.emit(AccountEvent::Choose(target, id));
    }
    pub(crate) fn save_selection(
        &mut self,
        target: AccountTarget,
        id: String,
        cx: &mut Context<Self>,
    ) {
        if self.working {
            cx.emit(AccountEvent::SelectionFailed(
                target.footer,
                "accounts.switch_busy",
            ));
            return;
        }
        let mut book = self.book.clone();
        if book.select(target.kind, &target.project, &id).is_err() {
            cx.emit(AccountEvent::SelectionFailed(
                target.footer,
                "error.account_missing",
            ));
            return;
        }
        self.persist(book, Some((target, id)), cx);
    }
    pub(crate) fn start_edit(
        &mut self,
        kind: Kind,
        id: Option<String>,
        surface: Surface,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.working {
            return;
        }
        let value = id
            .as_ref()
            .and_then(|id| self.book.list(kind).into_iter().find(|a| a.id == *id))
            .map(|a| self.display_name(&a).to_owned())
            .unwrap_or_default();
        let input = cx.new(|cx| {
            let mut input = Input::field(
                crate::i18n::tf(
                    if id.is_some() {
                        "usage.rename_account_field"
                    } else {
                        "usage.new_account_field"
                    },
                    &[("provider", kind.label())],
                ),
                crate::i18n::t("usage.account_placeholder"),
                crate::theme::content(0.25),
                cx,
            );
            input.set_font_size(12.);
            input.set_max_chars(48);
            input
        });
        input.update(cx, |input, cx| input.set_text(value, cx));
        let submit = cx.subscribe_in(&input, window, |this, _, _: &input::Submitted, _, cx| {
            this.submit_editor(cx)
        });
        let changed = cx.subscribe(&input, |_, _, _: &input::Changed, cx| cx.notify());
        let previous_focus = window.focused(cx);
        window.focus(&input.read(cx).focus_handle(cx), cx);
        self.editor = Some(Editor {
            kind,
            id,
            input,
            surface,
            previous_focus,
            _submit: submit,
            _changed: changed,
        });
        self.error = None;
        cx.notify();
    }
    fn submit_editor(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &self.editor else {
            return;
        };
        if self.working {
            return;
        }
        let label = editor.input.read(cx).content.to_string();
        if label.trim().is_empty() {
            return;
        }
        let kind = editor.kind;
        let id = editor.id.clone();
        let mut book = self.book.clone();
        if let Some(id) = id {
            match book.rename(kind, &id, &label) {
                Ok(()) => self.persist(book, None, cx),
                Err(error) => {
                    self.error = Some(error);
                    cx.notify();
                }
            }
        } else {
            match book.add(kind, &label) {
                Ok(account) => self.begin_auth(
                    kind,
                    &account.id.clone(),
                    AuthAction::SignIn,
                    Some(account),
                    cx,
                ),
                Err(error) => {
                    self.error = Some(error);
                    cx.notify();
                }
            }
        }
    }
    pub(crate) fn begin_auth(
        &mut self,
        kind: Kind,
        id: &str,
        action: AuthAction,
        adding: Option<Account>,
        cx: &mut Context<Self>,
    ) {
        let surface = self
            .editor
            .as_ref()
            .filter(|_| adding.is_some())
            .map_or(Surface::Settings, |editor| editor.surface);
        self.start_auth(kind, id, action, adding, surface, cx);
    }
    pub(crate) fn begin_footer_auth(&mut self, kind: Kind, id: &str, cx: &mut Context<Self>) {
        self.start_auth(kind, id, AuthAction::SignIn, None, Surface::Footer, cx);
    }
    fn start_auth(
        &mut self,
        kind: Kind,
        id: &str,
        action: AuthAction,
        adding: Option<Account>,
        surface: Surface,
        cx: &mut Context<Self>,
    ) {
        if self.working
            || self
                .signin
                .as_ref()
                .is_some_and(|s| !s.complete && s.error.is_none())
        {
            return;
        }
        let surface = if surface == Surface::Settings && adding.is_some() {
            Surface::InlineSettings
        } else {
            surface
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let request = cancel.clone();
        if surface != Surface::Footer || adding.is_some() {
            self.working = true;
        }
        self.error = None;
        let profile = self.profile(id);
        if self.signin.is_none() {
            self.dialog_presented = false;
        }
        if action == AuthAction::SignOut {
            cx.emit(AccountEvent::Removing(kind, id.into()));
        }
        self.signin = Some(SignIn {
            kind,
            profile: profile.clone(),
            action,
            surface,
            cancel: cancel.clone(),
            complete: false,
            error: None,
            adding,
            started: Instant::now(),
        });
        if self.has_modal_auth() {
            cx.emit(AccountEvent::AuthStarted);
        }
        if let Some(editor) = &self.editor {
            editor
                .input
                .update(cx, |input, _| input.set_read_only(true));
        }
        let work = cx.background_executor().spawn(async move {
            if action == AuthAction::SignOut {
                accounts::stop_processes(kind, &profile);
            }
            let result = accounts::authenticate(kind, &profile, action, cancel);
            monocode_core::catalog::invalidate(kind, &profile);
            result
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                let Some(signin) = &mut this.signin else {
                    return;
                };
                let kind = signin.kind;
                let id = signin.profile.id.clone();
                if !Arc::ptr_eq(&signin.cancel, &request) || signin.cancel.load(Ordering::Relaxed) {
                    return;
                }
                if signin.surface != Surface::Footer || signin.adding.is_some() {
                    this.working = false;
                }
                if let Some(editor) = &this.editor {
                    editor
                        .input
                        .update(cx, |input, _| input.set_read_only(false));
                }
                match result {
                    Err(error) => {
                        signin.error = Some(error.clone());
                        if signin.adding.is_some() {
                            this.error = Some(error);
                        }
                    }
                    Ok(()) => {
                        signin.complete = true;
                        let adding = signin.adding.take();
                        if let Some(account) = adding {
                            let mut book = this.book.clone();
                            book.accounts.push(account);
                            this.persist(book, None, cx);
                        }
                        this.invalidate(kind, &id, cx);
                        cx.emit(AccountEvent::Authenticated(kind, id));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    fn invalidate(&mut self, kind: Kind, id: &str, cx: &mut Context<Self>) {
        self.reset_actions
            .retain(|key, _| key.kind != kind || key.profile.id != id);
        self.identities.remove(&(kind, id.to_owned()));
        self.identity_loading.remove(&(kind, id.to_owned()));
        self.identity_loaded_at.remove(&(kind, id.to_owned()));
        *self
            .identity_generation
            .entry((kind, id.to_owned()))
            .or_default() += 1;
        let usage_floor = Instant::now();
        for (key, state) in &mut self.usage {
            if key.kind == kind && key.profile.id == id {
                state.generation += 1;
                state.fetching = false;
                state.queued = false;
                state.snapshot = None;
                state.snapshot_at = None;
                state.attempted = None;
                state.next_allowed = None;
            }
        }
        self.refresh(Key::new(kind, self.profile(id), None), true, cx);
        self.identity_with_usage_floor(kind, id, Some(usage_floor), cx);
    }
    fn remove(&mut self, account: Account, window: &mut Window, cx: &mut Context<Self>) {
        if self.working || account.is_default() {
            return;
        }
        let answer = window.prompt(
            gpui::PromptLevel::Warning,
            &crate::i18n::tf("dialog.remove_quoted", &[("name", &account.label)]),
            Some(crate::i18n::t("dialog.remove_account_detail")),
            &[
                crate::i18n::t("dialog.remove_account"),
                crate::i18n::t("common.cancel"),
            ],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if !matches!(answer.await, Ok(0)) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                let kind = Kind::from_id(&account.provider);
                let profile = this.profile(&account.id);
                let mut book = this.book.clone();
                if book.remove(kind, &account.id).is_err() {
                    return;
                }
                this.working = true;
                cx.emit(AccountEvent::Removing(kind, account.id.clone()));
                let store = this.store.clone();
                let saved = book.clone();
                let work = cx.background_executor().spawn(async move {
                    accounts::stop_processes(kind, &profile);
                    profile.remove_credentials(kind)?;
                    locked(&store)?.save_provider_accounts(&saved)
                });
                cx.spawn(async move |this, cx| {
                    let result = work.await;
                    let _ = this.update(cx, |this, cx| {
                        this.working = false;
                        match result {
                            Ok(()) => {
                                this.book = book;
                                this.usage.retain(|key, _| {
                                    key.kind != kind || key.profile.id != account.id
                                });
                                this.reset_actions.retain(|key, _| {
                                    key.kind != kind || key.profile.id != account.id
                                });
                                this.identities.remove(&(kind, account.id.clone()));
                                this.identity_loading.remove(&(kind, account.id.clone()));
                                this.identity_loaded_at.remove(&(kind, account.id.clone()));
                                this.identity_generation.remove(&(kind, account.id));
                                cx.emit(AccountEvent::Updated);
                            }
                            Err(error) => this.error = Some(error),
                        }
                        cx.notify();
                    });
                })
                .detach();
                cx.notify();
            });
        })
        .detach();
    }
}
impl Accounts {
    /// Monocode came back to the front while a browser sign-in is still
    /// waiting. A finished login reaches the CLI within a second or two, so if
    /// it is still waiting after a short grace the browser was closed or
    /// abandoned: reset to Sign in instead of waiting out the CLI's 10 minutes.
    pub(crate) fn app_reactivated(&mut self, cx: &mut Context<Self>) {
        // Periodic polling paused in the background: catch up on what views
        // still show (each key keeps its own interval and backoff).
        self.poll(cx);
        let Some(signin) = &self.signin else {
            return;
        };
        if signin.complete
            || signin.error.is_some()
            || signin.action != AuthAction::SignIn
            || signin.started.elapsed() < Duration::from_secs(2)
        {
            return;
        }
        let attempt = signin.cancel.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(5)).await;
            let _ = this.update(cx, |this, cx| {
                let waiting = this.signin.as_ref().is_some_and(|s| {
                    Arc::ptr_eq(&s.cancel, &attempt) && !s.complete && s.error.is_none()
                });
                if waiting {
                    this.cancel_auth(cx);
                }
            });
        })
        .detach();
    }
}
impl Drop for Accounts {
    fn drop(&mut self) {
        if let Some(signin) = &self.signin {
            signin.cancel.store(true, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn usage_cache_preserves_stale_data_on_errors_and_separates_accounts_and_pi_billing() {
        let snapshot = Snapshot {
            windows: vec![usage::Window {
                used_percent: 40.,
                group: None,
                minutes: 300,
                resets_at: None,
            }],
            ..Default::default()
        };
        let mut state = Cached::default();
        state.complete(Ok(snapshot));
        state.complete(Err(FetchError::failed("Offline").with_backoff(600)));
        assert!(state.in_backoff(Instant::now()));
        assert_eq!(
            state.snapshot.as_ref().unwrap().windows[0].used_percent,
            40.
        );
        state.complete(Err(FetchError::unavailable("Not signed in")));
        assert!(state.snapshot.is_none());
        assert!(!state.in_backoff(Instant::now()));
        assert_ne!(
            Key::new(Kind::Codex, Profile::new("a", Path::new("/fixture")), None),
            Key::new(Kind::Codex, Profile::new("b", Path::new("/fixture")), None)
        );
        assert_eq!(
            Key::new(Kind::Pi, Profile::default(), Some("anthropic/model-a")),
            Key::new(Kind::Pi, Profile::default(), Some("pi:anthropic/model-b"))
        );
        assert_ne!(
            Key::new(Kind::Pi, Profile::default(), Some("anthropic/model")),
            Key::new(Kind::Pi, Profile::default(), Some("openai-codex/model"))
        );
        // The bridge starts `agy` too, so it keeps that CLI's slower pace
        // without sharing the native entry.
        let bridged = Key::new(Kind::Pi, Profile::default(), Some("antigravity/model"));
        assert_eq!(bridged.meter(), Kind::Antigravity);
        assert_ne!(
            bridged,
            Key::new(Kind::Antigravity, Profile::default(), None)
        );
        assert_eq!(
            Key::new(Kind::Pi, Profile::default(), Some("openai/model")).meter(),
            Kind::Pi
        );
    }
    #[test]
    fn pi_subscription_meters_are_isolated_by_project_and_grant() {
        let mut key = Key::new(Kind::Pi, Profile::default(), Some("pi:openai-codex/m"));
        let default = key.clone();
        key.bind_pi("/one", Some(&"personal".into()));
        assert_ne!(key, default);
        let first = key.clone();
        key.bind_pi("/one", Some(&"work".into()));
        assert_ne!(key, first);
        key.bind_pi("/two", Some(&"personal".into()));
        assert_ne!(key, first);
    }

    #[gpui::test]
    fn bound_pi_identity_does_not_relabel_the_global_account(cx: &mut gpui::TestAppContext) {
        let store = Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        ));
        let center = cx.update(|cx| {
            install(store, cx);
            get(cx).unwrap()
        });
        center.update(cx, |center, _| {
            let mut key = Key::new(Kind::Pi, Profile::default(), Some("openai-codex/m"));
            key.bind_pi("/project", Some(&"approved".into()));
            let snapshot = Snapshot {
                identity: Some(accounts::Identity {
                    name: Some("project-only".into()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            center.apply_snapshot_identity(&key, &snapshot);
            assert!(!center.identities.contains_key(&(Kind::Pi, key.profile.id)));
        });
    }

    #[test]
    fn only_recently_referenced_keys_are_polled() {
        let now = Instant::now();
        let mut state = Cached::default();
        assert!(!state.recently_referenced(now));
        state.referenced = Some(now);
        assert!(state.recently_referenced(now + POLL_TTL - Duration::from_secs(1)));
        assert!(!state.recently_referenced(now + POLL_TTL));
    }
    #[test]
    fn the_watchdog_releases_a_stuck_fetch_and_ignores_finished_ones() {
        let now = Instant::now();
        let mut state = Cached::default();
        let first = state.begin_fetch(now);
        assert!(state.abandon_fetch(first, now + FETCH_WATCHDOG));
        assert!(!state.fetching);
        assert!(state.error.is_some());
        assert!(state.in_backoff(now + FETCH_WATCHDOG));
        // A late watchdog for an older fetch leaves the new one alone.
        let second = state.begin_fetch(now);
        assert!(!state.abandon_fetch(first, now));
        assert!(state.fetching);
        state.complete(Ok(Snapshot::default()));
        assert!(!state.abandon_fetch(second, now));
        assert!(state.error.is_none());
    }
    #[test]
    fn a_finished_turn_clears_only_an_expired_token_backoff() {
        let mut state = Cached::default();
        state.complete(Err(FetchError::failed(
            "Codex usage updates after your next Codex message.",
        )
        .with_backoff(60)
        .after_turn()));
        assert!(state.in_backoff(Instant::now()));
        assert!(state.clear_after_turn());
        assert!(!state.in_backoff(Instant::now()));
        state.complete(Err(FetchError::failed("429").with_backoff(600)));
        assert!(!state.clear_after_turn());
        assert!(state.in_backoff(Instant::now()));
    }
    #[gpui::test]
    fn codex_usage_refresh_updates_plan_and_detects_space_conflicts(cx: &mut gpui::TestAppContext) {
        let store = Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        ));
        let center = cx.update(|cx| {
            install(store, cx);
            get(cx).unwrap()
        });
        center.update(cx, |center, _| {
            let alt = center.book.add(Kind::Codex, "Alt").unwrap();
            let now = usage::now_ms();
            let make_id = |plan: &str, space_id: &str| accounts::Identity {
                email: Some("user@example.test".into()),
                name: None,
                plan: Some(plan.into()),
                organization: None,
                codex_space: Some(accounts::CodexSpace {
                    kind: accounts::CodexSpace::classify_plan(Some(plan)).0,
                    plan_raw: Some(plan.into()),
                    plan_label: accounts::CodexSpace::classify_plan(Some(plan)).1,
                    workspace_name: Some("Studio".into()),
                    source_conflict: false,
                    space_id: Some(space_id.into()),
                    user_id: Some("u-1".into()),
                }),
            };
            center.identities.insert(
                (Kind::Codex, accounts::DEFAULT.into()),
                make_id("team", "space-1"),
            );
            center
                .identities
                .insert((Kind::Codex, alt.id.clone()), make_id("team", "space-1"));

            // Same space ID → suggestion skips the duplicate space.
            let exhausted = Snapshot {
                windows: vec![usage::Window {
                    used_percent: 95.,
                    group: None,
                    minutes: 300,
                    resets_at: Some(now + 600_000),
                }],
                updated_at: now,
                ..Default::default()
            };
            let roomy = Snapshot {
                windows: vec![usage::Window {
                    used_percent: 10.,
                    group: None,
                    minutes: 300,
                    resets_at: Some(now + 600_000),
                }],
                updated_at: now,
                ..Default::default()
            };
            let def_key = Key::new(Kind::Codex, center.profile(accounts::DEFAULT), None);
            let alt_key = Key::new(Kind::Codex, center.profile(&alt.id), None);
            center.usage.insert(
                def_key.clone(),
                Cached {
                    snapshot: Some(exhausted),
                    ..Default::default()
                },
            );
            center.usage.insert(
                alt_key,
                Cached {
                    snapshot: Some(roomy),
                    ..Default::default()
                },
            );
            assert!(center.suggestion(Kind::Codex, accounts::DEFAULT).is_none());

            // Usage refresh brings a new plan_type ("plus") for the same space ID: updates dynamically.
            let updated = Snapshot {
                codex_meta: Some(usage::CodexUsageMeta {
                    plan_type: Some("plus".into()),
                    account_id: Some("space-1".into()),
                }),
                ..Default::default()
            };
            center.apply_snapshot_identity(&def_key, &updated);
            let space = center.identities[&(Kind::Codex, accounts::DEFAULT.into())]
                .codex_space
                .as_ref()
                .unwrap();
            assert_eq!(space.kind, accounts::CodexSpaceKind::Personal);
            assert_eq!(space.plan_label.as_deref(), Some("Plus"));
            assert_eq!(space.workspace_name, None);

            // Usage refresh with a conflicting account ID marks unconfirmed.
            let conflicting = Snapshot {
                codex_meta: Some(usage::CodexUsageMeta {
                    plan_type: Some("team".into()),
                    account_id: Some("space-other".into()),
                }),
                ..Default::default()
            };
            center.apply_snapshot_identity(&def_key, &conflicting);
            let space = center.identities[&(Kind::Codex, accounts::DEFAULT.into())]
                .codex_space
                .as_ref()
                .unwrap();
            assert!(space.source_conflict);
            assert_eq!(space.kind, accounts::CodexSpaceKind::Unconfirmed);
        });
    }

    #[gpui::test]
    fn codex_forced_refresh_ignores_stale_usage_and_rechecks_space_switch_while_keeping_real_conflicts(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        ));
        let center = cx.update(|cx| {
            install(store, cx);
            get(cx).unwrap()
        });
        center.update(cx, |center, _| {
            let alt = center.book.add(Kind::Codex, "Personal").unwrap();
            let now = usage::now_ms();
            let make_id = |plan: &str, ws: Option<&str>, space_id: &str| accounts::Identity {
                email: Some("user@example.test".into()),
                name: None,
                plan: accounts::CodexSpace::classify_plan(Some(plan)).1,
                organization: None,
                codex_space: Some(accounts::CodexSpace {
                    kind: accounts::CodexSpace::classify_plan(Some(plan)).0,
                    plan_raw: Some(plan.into()),
                    plan_label: accounts::CodexSpace::classify_plan(Some(plan)).1,
                    workspace_name: ws.map(String::from),
                    source_conflict: false,
                    space_id: Some(space_id.into()),
                    user_id: Some("u-1".into()),
                }),
            };
            let def_key = Key::new(Kind::Codex, center.profile(accounts::DEFAULT), None);
            let alt_key = Key::new(Kind::Codex, center.profile(&alt.id), None);
            let old_time = Instant::now();
            let refresh_floor = old_time + Duration::from_secs(1);

            // Pre-refresh usage still holds an old space ("space-old") while a forced refresh is in flight.
            center.usage.insert(
                def_key.clone(),
                Cached {
                    snapshot: Some(Snapshot {
                        windows: vec![usage::Window {
                            used_percent: 100.,
                            group: None,
                            minutes: 300,
                            resets_at: Some(now + 600_000),
                        }],
                        updated_at: now - 60_000,
                        codex_meta: Some(usage::CodexUsageMeta {
                            plan_type: Some("plus".into()),
                            account_id: Some("space-old".into()),
                        }),
                        ..Default::default()
                    }),
                    snapshot_at: Some(old_time),
                    fetching: true,
                    ..Default::default()
                },
            );

            // Fresh identity arrives BEFORE the new usage fetch completes: must NOT trigger a false conflict.
            assert!(!center.finish_identity(
                (Kind::Codex, accounts::DEFAULT.into()),
                Some(make_id("team", Some("Studio"), "space-biz")),
                refresh_floor,
                Some(refresh_floor),
            ));
            let space = center.identities[&(Kind::Codex, accounts::DEFAULT.into())]
                .codex_space
                .as_ref()
                .unwrap();
            assert!(!space.source_conflict);
            assert_eq!(space.kind, accounts::CodexSpaceKind::Business);
            assert_eq!(space.verified_space_id(), Some("space-biz"));

            // Matching fresh usage arrives for both same-email spaces -> bidirectional auto-switch is eligible.
            let biz_exhausted = Snapshot {
                windows: vec![usage::Window {
                    used_percent: 100.,
                    group: None,
                    minutes: 300,
                    resets_at: Some(now + 600_000),
                }],
                updated_at: now,
                codex_meta: Some(usage::CodexUsageMeta {
                    plan_type: Some("team".into()),
                    account_id: Some("space-biz".into()),
                }),
                ..Default::default()
            };
            center
                .usage
                .get_mut(&def_key)
                .unwrap()
                .complete_at(Ok(biz_exhausted.clone()), refresh_floor);
            assert!(!center.apply_refreshed_snapshot_identity(
                &def_key,
                &biz_exhausted,
                refresh_floor
            ));
            let plus_roomy = Snapshot {
                windows: vec![usage::Window {
                    used_percent: 15.,
                    group: None,
                    minutes: 300,
                    resets_at: Some(now + 600_000),
                }],
                updated_at: now,
                codex_meta: Some(usage::CodexUsageMeta {
                    plan_type: Some("plus".into()),
                    account_id: Some("space-plus".into()),
                }),
                ..Default::default()
            };
            center.usage.insert(
                alt_key.clone(),
                Cached {
                    snapshot: Some(plus_roomy),
                    snapshot_at: Some(refresh_floor),
                    ..Default::default()
                },
            );
            assert!(!center.finish_identity(
                (Kind::Codex, alt.id.clone()),
                Some(make_id("plus", None, "space-plus")),
                refresh_floor,
                Some(refresh_floor),
            ));
            assert_eq!(
                center
                    .codex_auto_switch_target(accounts::DEFAULT, true, true, now)
                    .map(|a| a.id),
                Some(alt.id.clone())
            );
            assert_eq!(
                center
                    .codex_display_by_id(accounts::DEFAULT)
                    .map(|d| d.title),
                Some("Business · Studio".into())
            );
            assert_eq!(
                center.codex_display_by_id(&alt.id).map(|d| d.title),
                Some("个人 · Plus".into())
            );

            // Reverse direction (Personal Plus exhausted -> Business roomy) is also eligible.
            center.usage.get_mut(&def_key).unwrap().complete_at(
                Ok(Snapshot {
                    windows: vec![usage::Window {
                        used_percent: 20.,
                        group: None,
                        minutes: 300,
                        resets_at: Some(now + 600_000),
                    }],
                    updated_at: now,
                    codex_meta: Some(usage::CodexUsageMeta {
                        plan_type: Some("team".into()),
                        account_id: Some("space-biz".into()),
                    }),
                    ..Default::default()
                }),
                refresh_floor,
            );
            center.usage.get_mut(&alt_key).unwrap().complete_at(
                Ok(Snapshot {
                    windows: vec![usage::Window {
                        used_percent: 100.,
                        group: None,
                        minutes: 300,
                        resets_at: Some(now + 600_000),
                    }],
                    updated_at: now,
                    codex_meta: Some(usage::CodexUsageMeta {
                        plan_type: Some("plus".into()),
                        account_id: Some("space-plus".into()),
                    }),
                    ..Default::default()
                }),
                refresh_floor,
            );
            assert_eq!(
                center
                    .codex_auto_switch_target(&alt.id, true, true, now)
                    .map(|a| a.id),
                Some(accounts::DEFAULT.into())
            );

            // Restore exhausted default + roomy alt before testing disk switch & real conflict.
            center
                .usage
                .get_mut(&def_key)
                .unwrap()
                .complete_at(Ok(biz_exhausted.clone()), refresh_floor);
            center.usage.get_mut(&alt_key).unwrap().complete_at(
                Ok(Snapshot {
                    windows: vec![usage::Window {
                        used_percent: 15.,
                        group: None,
                        minutes: 300,
                        resets_at: Some(now + 600_000),
                    }],
                    updated_at: now,
                    codex_meta: Some(usage::CodexUsageMeta {
                        plan_type: Some("plus".into()),
                        account_id: Some("space-plus".into()),
                    }),
                    ..Default::default()
                }),
                refresh_floor,
            );

            // Simulate a periodic usage poll after a disk switch (identity loaded before fetch_started):
            // immediately flags conflict AND asks caller to re-read identity once.
            let poll_started = refresh_floor + Duration::from_secs(1);
            center
                .identity_loaded_at
                .insert((Kind::Codex, accounts::DEFAULT.into()), old_time);
            let switched_usage = Snapshot {
                windows: biz_exhausted.windows.clone(),
                updated_at: now,
                codex_meta: Some(usage::CodexUsageMeta {
                    plan_type: Some("enterprise".into()),
                    account_id: Some("space-ent".into()),
                }),
                ..Default::default()
            };
            center
                .usage
                .get_mut(&def_key)
                .unwrap()
                .complete_at(Ok(switched_usage.clone()), poll_started);
            assert!(center.apply_refreshed_snapshot_identity(
                &def_key,
                &switched_usage,
                poll_started
            ));
            assert!(
                center.identities[&(Kind::Codex, accounts::DEFAULT.into())]
                    .codex_space
                    .as_ref()
                    .unwrap()
                    .source_conflict
            );
            // If re-read identity still disagrees with fresh usage (genuine conflict), stays unconfirmed
            // and auto-switch remains blocked (without requesting another recheck).
            assert!(!center.finish_identity(
                (Kind::Codex, accounts::DEFAULT.into()),
                Some(make_id("team", Some("Studio"), "space-biz")),
                poll_started,
                Some(poll_started),
            ));
            let space = center.identities[&(Kind::Codex, accounts::DEFAULT.into())]
                .codex_space
                .as_ref()
                .unwrap();
            assert!(space.source_conflict);
            assert_eq!(space.kind, accounts::CodexSpaceKind::Unconfirmed);
            assert!(
                center
                    .codex_auto_switch_target(accounts::DEFAULT, true, true, now)
                    .is_none()
            );

            // If re-read identity matches the switched space on disk, recovers cleanly.
            assert!(!center.finish_identity(
                (Kind::Codex, accounts::DEFAULT.into()),
                Some(make_id("enterprise", Some("Acme Corp"), "space-ent")),
                poll_started,
                Some(poll_started),
            ));
            let space = center.identities[&(Kind::Codex, accounts::DEFAULT.into())]
                .codex_space
                .as_ref()
                .unwrap();
            assert!(!space.source_conflict);
            assert_eq!(space.kind, accounts::CodexSpaceKind::Enterprise);
            assert_eq!(space.verified_space_id(), Some("space-ent"));

            // Non-forced identity TTL refresh arriving after a disk switch while older cached usage
            // still reflects the previous space: stays fail-closed immediately AND requests one
            // paired recheck so a subsequent fresh usage/identity pair can recover cleanly.
            let ttl_started = poll_started + Duration::from_secs(1);
            assert!(center.finish_identity(
                (Kind::Codex, accounts::DEFAULT.into()),
                Some(make_id("team", Some("Studio"), "space-biz")),
                ttl_started,
                None,
            ));
            let space = center.identities[&(Kind::Codex, accounts::DEFAULT.into())]
                .codex_space
                .as_ref()
                .unwrap();
            assert!(space.source_conflict);
            assert!(
                center
                    .codex_auto_switch_target(accounts::DEFAULT, true, true, now)
                    .is_none()
            );
        });
    }

    #[gpui::test]
    fn codex_same_plus_space_with_business_remark_never_forges_business_or_suggests_switch(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open(Path::new(":memory:")).unwrap(),
        ));
        let center = cx.update(|cx| {
            install(store, cx);
            get(cx).unwrap()
        });
        center.update(cx, |center, _| {
            let biz_remarked = center.book.add(Kind::Codex, "Business").unwrap();
            let unconfirmed_alt = center.book.add(Kind::Codex, "Unconfirmed").unwrap();
            let now = usage::now_ms();
            let plus_same = |space_id: &str| accounts::Identity {
                email: Some("user@example.test".into()),
                name: None,
                plan: Some("Plus".into()),
                organization: None,
                codex_space: Some(accounts::CodexSpace {
                    kind: accounts::CodexSpaceKind::Personal,
                    plan_raw: Some("plus".into()),
                    plan_label: Some("Plus".into()),
                    workspace_name: None,
                    source_conflict: false,
                    space_id: Some(space_id.into()),
                    user_id: Some("u-1".into()),
                }),
            };
            // Both profiles point to the exact same Personal Plus space despite the "Business" remark.
            center.identities.insert(
                (Kind::Codex, accounts::DEFAULT.into()),
                plus_same("space-plus-same"),
            );
            center.identities.insert(
                (Kind::Codex, biz_remarked.id.clone()),
                plus_same("space-plus-same"),
            );
            // Third profile has no confirmed space_id yet.
            center.identities.insert(
                (Kind::Codex, unconfirmed_alt.id.clone()),
                accounts::Identity {
                    email: Some("user@example.test".into()),
                    codex_space: Some(accounts::CodexSpace::default()),
                    ..Default::default()
                },
            );

            let low_snap = Snapshot {
                windows: vec![usage::Window {
                    used_percent: 100.,
                    group: None,
                    minutes: 300,
                    resets_at: Some(now + 600_000),
                }],
                updated_at: now,
                ..Default::default()
            };
            let roomy_snap = Snapshot {
                windows: vec![usage::Window {
                    used_percent: 10.,
                    group: None,
                    minutes: 300,
                    resets_at: Some(now + 600_000),
                }],
                updated_at: now,
                ..Default::default()
            };
            let def_key = Key::new(Kind::Codex, center.profile(accounts::DEFAULT), None);
            let biz_key = Key::new(Kind::Codex, center.profile(&biz_remarked.id), None);
            let unc_key = Key::new(Kind::Codex, center.profile(&unconfirmed_alt.id), None);
            center.usage.insert(
                def_key,
                Cached {
                    snapshot: Some(low_snap),
                    ..Default::default()
                },
            );
            center.usage.insert(
                biz_key,
                Cached {
                    snapshot: Some(roomy_snap.clone()),
                    ..Default::default()
                },
            );
            center.usage.insert(
                unc_key,
                Cached {
                    snapshot: Some(roomy_snap),
                    ..Default::default()
                },
            );

            // Display never forges Business from the remark and flags both mismatch and shared quota.
            let display = center.codex_display_by_id(&biz_remarked.id).unwrap();
            assert_eq!(display.kind, accounts::CodexSpaceKind::Personal);
            assert_eq!(display.title, "个人 · Plus");
            assert!(display.mismatch_hint.is_some());
            assert!(display.shared_hint.is_some());

            // Same-space and unconfirmed candidates must NEVER be auto-switched or suggested.
            assert!(
                center
                    .codex_auto_switch_target(accounts::DEFAULT, true, true, now)
                    .is_none()
            );
            assert!(center.suggestion(Kind::Codex, accounts::DEFAULT).is_none());

            // Once a distinct verified Business space is confirmed, both auto-switch and suggestion work.
            center.identities.insert(
                (Kind::Codex, biz_remarked.id.clone()),
                accounts::Identity {
                    email: Some("user@example.test".into()),
                    name: None,
                    plan: Some("Business".into()),
                    organization: None,
                    codex_space: Some(accounts::CodexSpace {
                        kind: accounts::CodexSpaceKind::Business,
                        plan_raw: Some("team".into()),
                        plan_label: Some("Business".into()),
                        workspace_name: Some("Studio".into()),
                        source_conflict: false,
                        space_id: Some("space-biz-distinct".into()),
                        user_id: Some("u-1".into()),
                    }),
                },
            );
            assert_eq!(
                center
                    .codex_auto_switch_target(accounts::DEFAULT, true, true, now)
                    .map(|a| a.id),
                Some(biz_remarked.id.clone())
            );
            assert_eq!(
                center
                    .suggestion(Kind::Codex, accounts::DEFAULT)
                    .map(|a| a.id),
                Some(biz_remarked.id)
            );
        });
    }
}
