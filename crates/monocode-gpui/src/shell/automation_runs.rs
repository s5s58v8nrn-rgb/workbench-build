//! Runs use the same conversation lifecycle as an ordinary native submission.
use super::*;
use monocode_core::automations::{self, DueAutomationRun, Service};
use std::collections::VecDeque;

pub(super) type ServiceHandle = Arc<Mutex<Service>>;

/// Runs going at once. Waking from sleep, or a full Inbox, can make dozens due
/// together; the rest wait their turn.
const MAX_RUNS: usize = 4;
const MAX_PER_PROJECT: usize = 2;
const MAX_PER_ACCOUNT: usize = 3;

/// What runs compete for: a checkout, and a provider account's allowance.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Lane {
    project: String,
    account: String,
}
impl Lane {
    fn fits(&self, active: &[Lane]) -> bool {
        active.len() < MAX_RUNS
            && active.iter().filter(|a| a.project == self.project).count() < MAX_PER_PROJECT
            && active.iter().filter(|a| a.account == self.account).count() < MAX_PER_ACCOUNT
    }
}

/// Over the Automations page: how many runs wait, and a way to drop them.
pub(super) struct Waiting {
    owner: gpui::WeakEntity<Shell>,
    count: usize,
}
impl Render for Waiting {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let owner = self.owner.clone();
        div()
            .debug_selector(|| "automations-waiting".into())
            .w_full()
            .flex_shrink_0()
            .px_4()
            .py_2()
            .flex()
            .items_center()
            .gap_3()
            .text_size(px(12.))
            .text_color(content(0.6))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(format!("{} 个自动化任务正在排队，将依次启动", self.count)),
            )
            .child(
                div()
                    .id("cancel-waiting-automations")
                    .role(Role::Button)
                    .aria_label("取消排队的自动化任务")
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(content(0.06))
                    .hover(|s| s.bg(content(0.1)))
                    .child("取消排队")
                    .on_click(move |_, _, cx| {
                        let _ = owner.update(cx, |shell, cx| shell.cancel_waiting_automations(cx));
                    }),
            )
    }
}

/// A prepared run: its session, what to send it with, and the durable grant.
type Prepared = (
    Session,
    monocode_core::agent::Settings,
    Result<automations::AutomationRun, String>,
);

pub(super) struct Running {
    run_id: String,
    lane: Lane,
    submitting: bool,
    generation_before: u64,
}

pub(super) struct State {
    pub service: Option<ServiceHandle>,
    pub open_requested: Option<u64>,
    opening: bool,
    polling: bool,
    recovered: bool,
    started_before: i64,
    /// Runs being prepared.
    pending: HashMap<String, Lane>,
    /// Due runs without a place yet, oldest first. They are still pending in
    /// the store, so a restart finds them again.
    waiting: VecDeque<DueAutomationRun>,
    notice: Option<Entity<Waiting>>,
    #[cfg(test)]
    peak: usize,
    pub(super) running: HashMap<i64, Running>,
    pub(super) reserved: HashSet<i64>,
    writes: Option<gpui::Task<()>>,
    event_retries: HashMap<String, monocode_core::inbox::Item>,
    events_polling: bool,
    retry_revision: Arc<AtomicU64>,
    pub session_automations: HashMap<i64, String>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            service: None,
            open_requested: None,
            opening: false,
            polling: false,
            recovered: false,
            started_before: now(),
            pending: HashMap::new(),
            waiting: VecDeque::new(),
            notice: None,
            #[cfg(test)]
            peak: 0,
            running: HashMap::new(),
            reserved: HashSet::new(),
            writes: None,
            event_retries: HashMap::new(),
            events_polling: false,
            retry_revision: Arc::new(AtomicU64::new(0)),
            session_automations: HashMap::new(),
        }
    }
}

impl State {
    /// Queued run receipts have not reached the store yet.
    pub(super) fn saving(&self) -> bool {
        !self.pending.is_empty() || self.writes.as_ref().is_some_and(|task| !task.is_ready())
    }
}

fn now() -> i64 {
    monocode_core::time::now_ms().min(i64::MAX as u64) as i64
}

fn service_lock(service: &ServiceHandle) -> Result<std::sync::MutexGuard<'_, Service>, String> {
    service
        .lock()
        .map_err(|_| crate::i18n::t("automations.unavailable").into())
}

impl Shell {
    pub(super) fn initialize_automations(&mut self, cx: &mut Context<Self>) {
        if self.automation_state.opening || self.automation_state.service.is_some() {
            return;
        }
        self.automation_state.opening = true;
        let store = self.store.clone();
        let work = cx.background_executor().spawn(async move {
            let path = locked(&store)?.database_path().to_path_buf();
            let service = Service::open(&path).map(|service| Arc::new(Mutex::new(service)))?;
            let retries = locked(&store)?
                .setting("native-automation-inbox-retries")?
                .and_then(|raw| serde_json::from_str::<Vec<monocode_core::inbox::Item>>(&raw).ok())
                .unwrap_or_default();
            let sessions = read_apart(&store, |store| store.automation_session_ids())?;
            Ok::<_, String>((service, retries, sessions))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.automation_state.opening = false;
                match result {
                    Ok((service, retries, sessions)) => {
                        this.automation_state.session_automations = sessions;
                        this.automation_state.service = Some(service);
                        for item in retries {
                            this.automation_state.event_retries.insert(item.key(), item);
                        }
                        if !cfg!(test) {
                            this.ensure_background_inbox(window, cx);
                        }
                        this.poll_automations(cx);
                        if this
                            .automation_state
                            .open_requested
                            .take()
                            .is_some_and(|revision| revision == this.navigation_revision)
                        {
                            this.open_automations(window, cx);
                        } else if this.navigation_revision == 0
                            && this.active_app_view.is_none()
                            && this.settings.is_none()
                        {
                            let saved = this.workspace.scope_focus.get(&this.tab_scope()).cloned();
                            if let Some(tab @ TitleTab::App(_)) = saved {
                                this.open_title_tab(&tab, window, cx);
                            }
                        }
                    }
                    Err(error) => {
                        this.error = Some(crate::i18n::tf(
                            "automations.error.open",
                            &[("error", &error)],
                        ));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn poll_automations(&mut self, cx: &mut Context<Self>) {
        // A rejected or deferred submission still needs a terminal receipt.
        let sessions: Vec<_> = self.automation_state.running.keys().copied().collect();
        for id in sessions {
            self.automation_session_changed(id, cx);
        }
        let Some(service) = self.automation_state.service.clone() else {
            self.initialize_automations(cx);
            return;
        };
        if self.automation_state.polling {
            return;
        }
        self.automation_state.polling = true;
        // One that waits for an answer gives up its place meanwhile.
        self.start_waiting_automations(cx);
        let waiting: HashSet<String> = self
            .automation_state
            .waiting
            .iter()
            .map(|due| due.run.id.clone())
            .collect();
        let recover = !self.automation_state.recovered;
        let cutoff = self.automation_state.started_before;
        let work = cx.background_executor().spawn(async move {
            let mut service = service_lock(&service)?;
            let mut runs = if recover {
                service.recover(cutoff, now())?
            } else {
                Vec::new()
            };
            runs.extend(service.claim_due(now())?);
            let automations = service.list()?;
            let enabled: HashMap<String, bool> = automations
                .iter()
                .map(|automation| (automation.id.clone(), automation.enabled))
                .collect();
            let has_events = automations.iter().any(|automation| {
                automation.enabled
                    && automation.triggers.as_ref().is_some_and(|triggers| {
                        triggers.iter().any(|trigger| trigger.kind != "time")
                    })
            });
            Ok::<_, String>((runs, has_events, enabled))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.automation_state.polling = false;
                match result {
                    Ok((runs, has_events, enabled)) => {
                        this.automation_state.recovered = true;
                        this.drop_stopped_automations(&waiting, &enabled, cx);
                        for run in runs {
                            this.launch_automation(run, false, cx);
                        }
                        if has_events {
                            this.ensure_background_inbox(window, cx);
                        }
                    }
                    Err(error) => {
                        this.error = Some(crate::i18n::tf(
                            "automations.error.evaluate",
                            &[("error", &error)],
                        ));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn inbox_automation_events(
        &mut self,
        items: Vec<monocode_core::inbox::Item>,
        cx: &mut Context<Self>,
    ) {
        for item in items {
            self.automation_state.event_retries.insert(item.key(), item);
        }
        if self.automation_state.event_retries.len() > 500 {
            let mut items = self
                .automation_state
                .event_retries
                .values()
                .cloned()
                .collect::<Vec<_>>();
            items.sort_by_key(|item| std::cmp::Reverse(item.updated_ms()));
            self.automation_state.event_retries = items
                .into_iter()
                .take(500)
                .map(|item| (item.key(), item))
                .collect();
        }
        if self.automation_state.events_polling || self.automation_state.event_retries.is_empty() {
            return;
        }
        let Some(service) = self.automation_state.service.clone() else {
            return;
        };
        self.automation_state.events_polling = true;
        let items = self
            .automation_state
            .event_retries
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let store = self.store.clone();
        let attempted = items.clone();
        let revision = self
            .automation_state
            .retry_revision
            .fetch_add(1, Ordering::SeqCst)
            + 1;
        let generation = self.automation_state.retry_revision.clone();
        let work = cx.background_executor().spawn(async move {
            // Persist before claiming so a transient failure can retry after a restart.
            let saved = serde_json::to_string(&items).map_err(|error| error.to_string())?;
            {
                let store = locked(&store)?;
                if generation.load(Ordering::SeqCst) == revision {
                    store.save_setting("native-automation-inbox-retries", &saved)?;
                }
            }
            let mut service = service_lock(&service)?;
            automations::claim_inbox_events_retry(&mut service, &items, now())
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.automation_state.events_polling = false;
                match result {
                    Ok((runs, retry)) => {
                        for item in attempted {
                            this.automation_state.event_retries.remove(&item.key());
                        }
                        for item in retry {
                            this.automation_state.event_retries.insert(item.key(), item);
                        }
                        for run in runs {
                            this.launch_automation(run, false, cx);
                        }
                        let store = this.store.clone();
                        let pending = this
                            .automation_state
                            .event_retries
                            .values()
                            .cloned()
                            .collect::<Vec<_>>();
                        let revision = this
                            .automation_state
                            .retry_revision
                            .fetch_add(1, Ordering::SeqCst)
                            + 1;
                        let generation = this.automation_state.retry_revision.clone();
                        cx.background_executor()
                            .spawn(async move {
                                if let Ok(saved) = serde_json::to_string(&pending) {
                                    let _ = locked(&store).and_then(|store| {
                                        if generation.load(Ordering::SeqCst) == revision {
                                            store.save_setting(
                                                "native-automation-inbox-retries",
                                                &saved,
                                            )
                                        } else {
                                            Ok(())
                                        }
                                    });
                                }
                            })
                            .detach();
                    }
                    Err(error) => {
                        this.error = Some(crate::i18n::tf(
                            "automations.error.evaluate_inbox",
                            &[("error", &error)],
                        ));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Start a due run, or queue it when enough are going. `reveal` is the
    /// user's own click, which never waits.
    pub(super) fn launch_automation(
        &mut self,
        due: DueAutomationRun,
        reveal: bool,
        cx: &mut Context<Self>,
    ) {
        let state = &mut self.automation_state;
        if state.pending.contains_key(&due.run.id)
            || state.running.values().any(|run| run.run_id == due.run.id)
        {
            return;
        }
        let known = state.waiting.iter().position(|w| w.run.id == due.run.id);
        if reveal {
            if let Some(at) = known {
                state.waiting.remove(at);
                self.sync_waiting_notice(cx);
            }
            let lane = self.automation_lane(&due.automation, cx);
            self.start_automation(due, lane, true, cx);
        } else if known.is_none() {
            state.waiting.push_back(due);
            self.start_waiting_automations(cx);
        }
    }

    fn automation_lane(&self, automation: &automations::Automation, cx: &App) -> Lane {
        let kind = Kind::from_id(&automation.harness);
        let account = crate::accounts::get(cx)
            .map(|accounts| accounts.read(cx).selected(kind, &automation.cwd).id)
            .unwrap_or_default();
        Lane {
            project: monocode_core::files::path_key(&automation.cwd),
            account: format!("{}:{account}", automation.harness),
        }
    }

    /// The places taken. A run waiting for the user's answer does not hold
    /// one, or a few unanswered questions would stop every automation.
    fn active_automations(&self, cx: &App) -> Vec<Lane> {
        let running = self.automation_state.running.iter().filter(|(id, _)| {
            !self
                .sessions
                .get(*id)
                .is_some_and(|view| view.read(cx).needs_approval())
        });
        self.automation_state
            .pending
            .values()
            .chain(running.map(|(_, run)| &run.lane))
            .cloned()
            .collect()
    }

    /// Start waiting runs, oldest first, passing over those whose project or
    /// account is taken.
    fn start_waiting_automations(&mut self, cx: &mut Context<Self>) {
        if self.automation_state.waiting.is_empty() || super::exit::in_progress(cx) {
            return;
        }
        let mut at = 0;
        while let Some(due) = self.automation_state.waiting.get(at) {
            let lane = self.automation_lane(&due.automation, cx);
            let active = self.active_automations(cx);
            if active.len() >= MAX_RUNS {
                break;
            }
            if !lane.fits(&active) {
                at += 1;
                continue;
            }
            if let Some(due) = self.automation_state.waiting.remove(at) {
                self.start_automation(due, lane, false, cx);
            }
        }
        self.sync_waiting_notice(cx);
    }

    /// Runs not started yet, for the Automations page.
    pub(super) fn waiting_automations(&self) -> usize {
        self.automation_state.waiting.len()
    }

    pub(super) fn cancel_waiting_automations(&mut self, cx: &mut Context<Self>) {
        for due in std::mem::take(&mut self.automation_state.waiting) {
            self.cancel_waiting_run(due, cx);
        }
        self.sync_waiting_notice(cx);
    }

    fn cancel_waiting_run(&mut self, due: DueAutomationRun, cx: &mut Context<Self>) {
        self.update_automation_run(
            due.run.id,
            "cancelled",
            None,
            Some("排队期间已取消，未启动。".into()),
            cx,
        );
    }

    /// Of the runs that `waited` when the poll began, drop those whose
    /// automation has been turned off or deleted since.
    fn drop_stopped_automations(
        &mut self,
        waited: &HashSet<String>,
        enabled: &HashMap<String, bool>,
        cx: &mut Context<Self>,
    ) {
        let (stopped, waiting): (VecDeque<_>, VecDeque<_>) =
            std::mem::take(&mut self.automation_state.waiting)
                .into_iter()
                .partition(|due| {
                    waited.contains(&due.run.id) && enabled.get(&due.automation.id) != Some(&true)
                });
        self.automation_state.waiting = waiting;
        if stopped.is_empty() {
            return;
        }
        for due in stopped {
            // A deleted automation took its receipts with it.
            if enabled.contains_key(&due.automation.id) {
                self.cancel_waiting_run(due, cx);
            }
        }
        self.sync_waiting_notice(cx);
    }

    fn sync_waiting_notice(&mut self, cx: &mut Context<Self>) {
        let count = self.waiting_automations();
        match &self.automation_state.notice {
            Some(notice) if notice.read(cx).count == count => {}
            Some(notice) if count > 0 => notice.update(cx, |notice, cx| {
                notice.count = count;
                cx.notify();
            }),
            Some(_) => {
                self.automation_state.notice = None;
                cx.notify();
            }
            None if count > 0 => {
                let owner = cx.weak_entity();
                self.automation_state.notice = Some(cx.new(|_| Waiting { owner, count }));
                cx.notify();
            }
            None => {}
        }
    }
    pub(super) fn waiting_notice(&self) -> Option<Entity<Waiting>> {
        self.automation_state.notice.clone()
    }

    fn start_automation(
        &mut self,
        due: DueAutomationRun,
        lane: Lane,
        reveal: bool,
        cx: &mut Context<Self>,
    ) {
        self.automation_state
            .pending
            .insert(due.run.id.clone(), lane.clone());
        #[cfg(test)]
        {
            let active = self.active_automations(cx).len();
            self.automation_state.peak = self.automation_state.peak.max(active);
        }
        let automation = &due.automation;
        let kind = Kind::from_id(&automation.harness);
        let reuse = automation
            .reuse_session
            .then_some(automation.last_session_id.as_deref())
            .flatten()
            .and_then(|id| {
                read_now(&self.store, |store| {
                    Ok(store.resolve_existing_session_id(id))
                })
                .ok()?
            })
            .filter(|id| {
                !self.automation_state.running.contains_key(id)
                    && !self.automation_state.reserved.contains(id)
            })
            .filter(|id| {
                self.session_summaries.get(id).is_some_and(|summary| {
                    summary.provider == automation.harness
                        && !summary.archived
                        && !self.draft_sessions.contains(id)
                        && !self.pending_usage_resumes.contains_key(id)
                        && !self.deleting.contains(id)
                        && self
                            .sessions
                            .get(id)
                            .is_none_or(|view| view.read(cx).available_for_managed_run(cx))
                        && match automation.workspace_mode.as_str() {
                            "current" => {
                                self.session_worktrees
                                    .get(id)
                                    .and_then(Option::as_deref)
                                    .is_none()
                                    && monocode_core::files::path_key(&summary.cwd)
                                        == monocode_core::files::path_key(&automation.cwd)
                            }
                            "existing" => self
                                .session_worktrees
                                .get(id)
                                .and_then(Option::as_deref)
                                .is_some_and(|cwd| {
                                    monocode_core::files::path_key(cwd)
                                        == monocode_core::files::path_key(&automation.worktree_cwd)
                                }),
                            _ => false,
                        }
                })
            });
        if let Some(id) = reuse {
            self.ensure_session(id, cx);
        }
        let account = crate::accounts::get(cx)
            .map(|accounts| accounts.read(cx).selected(kind, &automation.cwd))
            .unwrap_or_default();
        if let Some(id) = reuse {
            self.automation_state.reserved.insert(id);
        }
        let mut settings = reuse
            .and_then(|id| {
                self.sessions
                    .get(&id)
                    .map(|view| view.read(cx).settings.clone())
            })
            .unwrap_or_default();
        settings.account = account;
        settings.model = monocode_core::store::native_model(&automation.model, kind.id());
        settings.model_settings = automation.model_settings.clone();
        settings.effort = [
            "effort",
            "reasoning",
            "reasoningEffort",
            "reasoning_effort",
            "variant",
        ]
        .into_iter()
        .find_map(|key| automation.model_settings.get(key).cloned());
        settings.fast = automation
            .model_settings
            .get("fast")
            .is_some_and(|value| value == "true");
        settings.service_tier = automation
            .model_settings
            .get("serviceTier")
            .or_else(|| automation.model_settings.get("service_tier"))
            .cloned();
        settings.thinking = automation
            .model_settings
            .get("thinking")
            .and_then(|value| value.parse().ok());
        settings.access = monocode_core::agent::AccessMode::from_id(&automation.runtime_mode);
        settings.new_worktree = automation.workspace_mode == "worktree";
        settings.worktree_base = (automation.workspace_mode == "worktree").then(|| "HEAD".into());
        settings.worktree_cwd =
            (automation.workspace_mode == "existing").then(|| automation.worktree_cwd.clone());
        settings.plan = false;
        settings.operator = false;
        settings.orchestrator = false;
        settings.prepared_prompt = None;
        let store = self.store.clone();
        let launch = due.clone();
        let service = self.automation_state.service.clone();
        let revision = self.navigation_revision;
        let work = cx.background_executor().spawn(async move {
            if Kind::parse(&launch.automation.harness).is_none() {
                return Err(crate::i18n::t("automations.error.agent_unavailable").into());
            }
            if !std::path::Path::new(&launch.automation.cwd).is_dir() {
                return Err(crate::i18n::t("automations.error.project_unavailable").into());
            }
            if launch.automation.workspace_mode == "existing"
                && !std::path::Path::new(&launch.automation.worktree_cwd).is_dir()
            {
                return Err(crate::i18n::t("automations.error.worktree_unavailable").into());
            }
            let store = locked(&store)?;
            let mut settings = settings;
            let mut summary = if let Some(id) = reuse {
                if let Some(previous) = store.agent_settings(id)? {
                    settings.turns = previous.turns;
                    settings.revision = previous.revision;
                }
                store
                    .sessions()?
                    .into_iter()
                    .find(|session| session.id == id)
                    .ok_or(crate::i18n::t("automations.error.session_missing"))?
            } else {
                let mut summary =
                    store.create(&launch.automation.harness, &launch.automation.cwd)?;
                if launch.run.trigger != "event" {
                    summary.title = launch.automation.name.clone();
                    store.title(summary.id, &summary.title)?;
                }
                summary
            };
            store.set_automation_id(summary.id, &launch.automation.id)?;
            if let Some(item) = automation_work_item(&launch.run) {
                store.set_work_item(summary.id, Some(&item))?;
                summary.work_item = Some(item);
            }
            if reuse.is_none() {
                store.save_agent_settings(summary.id, &settings)?;
            }
            let persisted = store.persisted_session_id(summary.id)?;
            drop(store);
            // This receipt is a grant to send, not asynchronous bookkeeping.
            // Keep a declined grant separate from a preparation failure: the
            // run may already belong to another dispatcher.
            let grant = service
                .as_ref()
                .ok_or_else(|| crate::i18n::t("automations.unavailable").to_owned())
                .and_then(|service| {
                    service_lock(service)?.update_run(
                        &launch.run.id,
                        "running",
                        Some(persisted),
                        None,
                        now(),
                    )
                });
            Ok::<_, String>((summary, settings, grant))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.automation_prepared(due, lane, reuse, (reveal, revision), result, window, cx);
                this.start_waiting_automations(cx);
            });
        })
        .detach();
    }

    #[allow(clippy::too_many_arguments)]
    fn automation_prepared(
        &mut self,
        due: DueAutomationRun,
        lane: Lane,
        reuse: Option<i64>,
        (reveal, revision): (bool, u64),
        result: Result<Prepared, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // As the continuation of `start_automation`.
        let this = self;
        this.automation_state.pending.remove(&due.run.id);
        if let Some(id) = reuse {
            this.automation_state.reserved.remove(&id);
        }
        match result {
            Ok((_, _, Err(error))) => {
                this.error = Some(crate::i18n::tf(
                    "automations.error.save_result",
                    &[("error", &error)],
                ));
                cx.notify();
            }
            Ok((summary, settings, Ok(grant))) => {
                let id = summary.id;
                // A later run of this automation may have been queued before
                // this one had its session to carry on in.
                for waiting in &mut this.automation_state.waiting {
                    if waiting.automation.id == due.automation.id {
                        waiting.automation.last_session_id = grant.session_id.clone();
                    }
                }
                if super::exit::in_progress(cx)
                    || this.deleting.contains(&id)
                    || this.pending_usage_resumes.contains_key(&id)
                    || (reuse.is_some()
                        && this
                            .sessions
                            .get(&id)
                            .is_none_or(|view| !view.read(cx).available_for_managed_run(cx)))
                {
                    this.update_automation_run(
                        due.run.id.clone(),
                        "cancelled",
                        None,
                        Some(crate::i18n::t("automations.error.session_start_failed").into()),
                        cx,
                    );
                    return;
                }
                let linked = summary.work_item.clone();
                this.add(summary, cx);
                if let Some(linked) = linked {
                    this.sessions[&id].update(cx, |view, _| view.summary.work_item = Some(linked));
                }
                this.automation_state
                    .session_automations
                    .insert(id, due.automation.id.clone());
                this.automation_state.running.insert(
                    id,
                    Running {
                        run_id: due.run.id.clone(),
                        lane,
                        submitting: true,
                        generation_before: this.sessions[&id].read(cx).submission_generation,
                    },
                );
                if !due.automation.session_folder_id.is_empty() {
                    let folder = &due.automation.session_folder_id;
                    let _ = this.change_groups(
                        &due.automation.cwd,
                        "保存自动化文件夹",
                        cx,
                        |groups| groups.add_to_folder(folder, id),
                    );
                }
                // Background runs append a tab without changing the focused project.
                if !this.workspace.tabs.contains(&id) {
                    this.workspace.tabs.push(id);
                    this.workspace.title_order.push(TitleTab::Session(id));
                }
                let prompt = due
                    .run
                    .prompt
                    .clone()
                    .unwrap_or_else(|| due.automation.prompt.clone());
                this.sessions[&id].update(cx, |view, cx| view.quick_submit(prompt, settings, cx));
                if let Some(run) = this.automation_state.running.get_mut(&id) {
                    run.submitting = false;
                }
                this.automation_session_changed(id, cx);
                if reveal && this.navigation_revision == revision {
                    this.activate_session(id, window, cx);
                }
                this.persist(cx);
            }
            Err(error) => {
                this.update_automation_run(
                    due.run.id.clone(),
                    "failed",
                    None,
                    Some(error.clone()),
                    cx,
                );
                if reveal {
                    this.error = Some(error);
                    cx.notify();
                }
            }
        }
    }

    pub(super) fn automation_session_changed(&mut self, id: i64, cx: &mut Context<Self>) {
        let Some(run) = self.automation_state.running.get(&id) else {
            return;
        };
        if run.submitting {
            return;
        }
        let Some(view) = self.sessions.get(&id) else {
            return;
        };
        let view = view.read(cx);
        if view.external_submission_pending() {
            return;
        }
        let cancelled = view.notification_was_cancelled();
        let (mut ok, mut message) = view.external_outcome(cx);
        if view.submission_generation == run.generation_before {
            ok = false;
            message = crate::i18n::t("automations.error.session_start_failed").into();
        }
        let status = if cancelled {
            "cancelled"
        } else if ok {
            "succeeded"
        } else {
            "failed"
        };
        let run = self.automation_state.running.remove(&id).unwrap();
        self.update_automation_run(
            run.run_id,
            status,
            None,
            (!ok && !cancelled).then_some(message),
            cx,
        );
        self.start_waiting_automations(cx);
    }

    fn update_automation_run(
        &mut self,
        run_id: String,
        status: &str,
        session: Option<String>,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(service) = self.automation_state.service.clone() else {
            return;
        };
        let previous = self.automation_state.writes.take();
        let status = status.to_string();
        self.automation_state.writes = Some(cx.spawn(async move |this, cx| {
            if let Some(previous) = previous {
                previous.await;
            }
            let work = cx.background_executor().spawn(async move {
                service_lock(&service)?.update_run(&run_id, &status, session, error, now())
            });
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if let Err(error) = result {
                    this.error = Some(crate::i18n::tf(
                        "automations.error.save_result",
                        &[("error", &error)],
                    ));
                }
                if let Some(view) = &this.automations {
                    view.update(cx, |view, cx| view.refresh(cx));
                }
                cx.notify();
            });
        }));
    }
}

fn automation_work_item(
    run: &monocode_core::automations::AutomationRun,
) -> Option<monocode_core::session_groups::WorkItem> {
    if run.trigger != "event" || run.event_kind.as_deref() != Some("github") {
        return None;
    }
    let mut parts = run.event_key.as_deref()?.split(':');
    if parts.next()? != "github" {
        return None;
    }
    let kind = match parts.next()? {
        "pr" => "pull",
        "issue" => "issues",
        _ => return None,
    };
    let repo = parts.next()?;
    let number = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    monocode_core::session_groups::parse_github_work_item(&format!(
        "https://github.com/{repo}/{kind}/{number}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use monocode_core::automations::{AutomationEventClaim, AutomationTrigger, AutomationUpsert};

    /// `count` runs each of automations in `projects` projects that do not
    /// exist, so preparing one fails without starting an agent.
    fn due(
        service: &ServiceHandle,
        projects: usize,
        count: usize,
        now: i64,
    ) -> Vec<DueAutomationRun> {
        let mut service = service_lock(service).unwrap();
        let mut runs = Vec::new();
        for project in 0..projects {
            let mut draft = AutomationUpsert::new(
                format!("/missing-fixture/project-{project}"),
                "codex".into(),
                "fixture-model".into(),
            );
            draft.name = format!("Automation {project}");
            draft.prompt = "Look at it".into();
            draft.triggers = Some(vec![AutomationTrigger::new("github", "issue_opened")]);
            draft.sync_triggers(now);
            let id = service.upsert(draft).unwrap().id;
            for issue in 0..count {
                let claim = AutomationEventClaim {
                    event_key: format!("github:issue:o/r{project}:{issue}"),
                    event_kind: "github".into(),
                    event: "issue_opened".into(),
                    prompt: "Look at it".into(),
                    scheduled_for: now,
                };
                runs.push(service.claim_event(&id, claim, now).unwrap().unwrap());
            }
        }
        runs
    }
    fn statuses(service: &ServiceHandle, runs: &[DueAutomationRun]) -> Vec<String> {
        let mut service = service_lock(service).unwrap();
        let mut ids: Vec<_> = runs.iter().map(|due| due.automation.id.clone()).collect();
        ids.sort();
        ids.dedup();
        ids.iter()
            .flat_map(|id| service.runs(id).unwrap())
            .map(|run| run.status)
            .collect()
    }
    fn service() -> ServiceHandle {
        Arc::new(Mutex::new(
            Service::open(std::path::Path::new(":memory:")).unwrap(),
        ))
    }

    #[test]
    fn a_lane_is_full_by_project_by_account_and_over_all() {
        let lane = |project: &str, account: &str| Lane {
            project: project.into(),
            account: account.into(),
        };
        let active = [lane("/a", "codex:1"), lane("/a", "claude:1")];
        assert!(!lane("/a", "gemini:1").fits(&active));
        assert!(lane("/b", "codex:1").fits(&active));
        let active = [
            lane("/a", "codex:1"),
            lane("/b", "codex:1"),
            lane("/c", "codex:1"),
        ];
        assert!(!lane("/d", "codex:1").fits(&active));
        assert!(lane("/d", "codex:2").fits(&active));
        let active: Vec<_> = (0..MAX_RUNS)
            .map(|ix| lane(&format!("/{ix}"), &format!("codex:{ix}")))
            .collect();
        assert!(!lane("/z", "codex:z").fits(&active));
    }

    #[gpui::test]
    fn fifty_runs_due_at_once_start_a_few_at_a_time(cx: &mut TestAppContext) {
        let (window, _, _) = crate::shell::tests::window(cx);
        let service = service();
        let runs = due(&service, 10, 5, now());
        window
            .update(cx, |shell, _, cx| {
                shell.automation_state.service = Some(service.clone());
                for run in &runs {
                    shell.launch_automation(run.clone(), false, cx);
                    // A second delivery of one run changes nothing.
                    shell.launch_automation(run.clone(), false, cx);
                }
                let started = shell.automation_state.pending.len();
                assert!((1..=MAX_RUNS).contains(&started));
                assert_eq!(shell.waiting_automations(), 50 - started);
                assert!(shell.waiting_notice().is_some());
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |shell, _, _| {
                assert_eq!(shell.waiting_automations(), 0);
                assert!(shell.waiting_notice().is_none());
                assert!(shell.automation_state.pending.is_empty());
                assert!(shell.automation_state.peak <= MAX_RUNS);
            })
            .unwrap();
        let statuses = statuses(&service, &runs);
        assert!(!statuses.is_empty());
        assert!(
            statuses.iter().all(|status| status == "failed"),
            "every run got its turn"
        );
    }

    #[gpui::test]
    fn waiting_runs_are_cancelled_by_the_user_or_with_their_automation(cx: &mut TestAppContext) {
        let (window, _, _) = crate::shell::tests::window(cx);
        let service = service();
        let runs = due(&service, 10, 5, now());
        let off = runs.last().unwrap().automation.id.clone();
        let started = window
            .update(cx, |shell, _, cx| {
                shell.automation_state.service = Some(service.clone());
                for run in &runs {
                    shell.launch_automation(run.clone(), false, cx);
                }
                let waited: HashSet<String> = runs.iter().map(|due| due.run.id.clone()).collect();
                let enabled: HashMap<String, bool> = runs
                    .iter()
                    .map(|due| (due.automation.id.clone(), due.automation.id != off))
                    .collect();
                let before = shell.waiting_automations();
                shell.drop_stopped_automations(&waited, &enabled, cx);
                assert_eq!(shell.waiting_automations(), before - 5);
                // The user's own click does not wait for a place.
                let clicked = shell.automation_state.waiting.back().cloned().unwrap();
                shell.launch_automation(clicked, true, cx);
                assert_eq!(shell.waiting_automations(), before - 6);
                shell.cancel_waiting_automations(cx);
                assert_eq!(shell.waiting_automations(), 0);
                shell.automation_state.pending.len()
            })
            .unwrap();
        cx.run_until_parked();
        let statuses = statuses(&service, &runs);
        let of = |status: &str| statuses.iter().filter(|s| *s == status).count();
        assert_eq!(of("failed"), started);
        assert_eq!(of("cancelled"), statuses.len() - started);
    }
}
