use super::panels::{button, empty_state, matches_query, search_bar};
use super::*;
use monocode_core::mono::habits::{Run, Schedule};
use monocode_core::mono::heartbeat;
use monocode_core::time::now_ms;

struct ClaimedHabit {
    habit: Habit,
    claimed_at: u64,
    prev_next_run_at: u64,
    prev_run_requested: bool,
    was_retry: bool,
}
enum Claimed {
    Habit(Box<ClaimedHabit>),
    Heartbeat(String),
}
/// What a worker needs to decide whether a Mono's heartbeat is due.
struct HeartbeatCandidate {
    mono: Mono,
    /// The Mono's own chat, habit runs and other app-hidden sessions.
    skip: HashSet<i64>,
    /// Earlier tries could not read everything; go on without the rest.
    incomplete: bool,
}
/// A heartbeat that could not read everything keeps its cursor, so nothing it
/// missed is skipped, and waits this long before it looks again.
const HEARTBEAT_HOLD_MS: u64 = 5 * 60_000;
const HEARTBEAT_HOLDS: u32 = 3;
#[derive(Clone, Copy, Default)]
pub(super) struct HeartbeatHold {
    failures: u32,
    until: u64,
}
/// Items, and why some providers' are missing.
type Inbox = (Vec<monocode_core::inbox::Item>, Option<String>);
/// The user's inbox across the Mono's projects. Fetched without holding the
/// database: providers are network calls.
fn fetch_inbox(store: &Database, mono: &Mono) -> Inbox {
    let Some(cwd) = mono.projects.first() else {
        return Default::default();
    };
    let Ok(Some((data_dir, state))) = crate::shell::read_apart(store, |db| {
        Ok(db
            .data_dir()
            .map(|dir| (dir.to_path_buf(), monocode_core::inbox::ViewState::load(db))))
    }) else {
        return Default::default();
    };
    let service = monocode_core::inbox::Service {
        data_dir,
        cwd: cwd.into(),
    };
    let projects: Vec<std::path::PathBuf> = mono.projects.iter().map(Into::into).collect();
    let snapshot = service.list(&projects, &state);
    let missing = snapshot
        .errors
        .iter()
        .map(|(provider, error)| format!("{provider}: {error}"))
        .next();
    (snapshot.items, missing)
}
/// A limit whose reset has passed only waits for the user to continue the chat.
/// It must not silently hold back scheduled work nobody is watching.
fn limit_in_force(limit: Option<&monocode_core::usage::Limit>) -> bool {
    limit.is_some_and(|limit| limit.in_force(monocode_core::usage::now_ms()))
}
/// Runs on a worker. Advances the cursor once a due heartbeat has read what
/// changed, even when nothing did, so a quiet Mono costs no model call.
fn prepare_heartbeat(
    store: &Database,
    root: &std::path::Path,
    beat: &HeartbeatCandidate,
    now: u64,
    inbox: fn(&Database, &Mono) -> Inbox,
) -> Result<Option<String>, String> {
    let mono = &beat.mono;
    let state = heartbeat::load(root, &mono.id)?;
    if state.last_run_at == 0 {
        // Enabling heartbeats or a first launch is not inactivity.
        heartbeat::update(root, &mono.id, |s| s.last_run_at = now)?;
        return Ok(None);
    }
    let since = state.last_run_at;
    let read = crate::shell::read_apart(store, |db| {
        let chat = mono
            .session_id
            .map(|id| db.mono_session(id))
            .transpose()?
            .flatten();
        if let Some(session_id) = mono.session_id
            && limit_in_force(
                db.agent_settings(session_id)?
                    .and_then(|settings| settings.usage_limit)
                    .as_ref(),
            )
        {
            return Ok(None);
        }
        let activity = chat.as_ref().map_or(0, |s| s.updated_at);
        if !heartbeat::due(mono.heartbeat_minutes, &state, activity, now) {
            return Ok(None);
        }
        let rows = chat
            .map(|s| db.load(s.id))
            .transpose()?
            .map(|t| t.rows)
            .unwrap_or_default();
        let all = db.sessions()?;
        let mut sessions = Vec::new();
        for s in heartbeat::idle_sessions(
            &all,
            &mono.projects,
            |id| beat.skip.contains(&id),
            since,
            now,
        )
        .into_iter()
        .take(5)
        {
            let (user, agent) = heartbeat::last_exchange(&db.load(s.id)?.rows);
            sessions.push(heartbeat::SessionLead {
                id: s.id,
                title: s.title.clone(),
                idle_ms: now.saturating_sub(s.updated_at),
                user,
                agent,
            });
        }
        let notes = heartbeat::changed_notes(&db.list_notes()?, &mono.projects, since, now);
        Ok(Some((rows, sessions, notes, activity)))
    })?;
    let Some((rows, sessions, notes, activity)) = read else {
        return Ok(None);
    };
    let (items, missing) = inbox(store, mono);
    if let Some(missing) = missing.filter(|_| !beat.incomplete) {
        return Err(missing);
    }
    let inbox = heartbeat::changed_inbox(&items, &mono.projects, since, now);
    let files = mono::load_files(root, mono)?;
    heartbeat::update(root, &mono.id, |s| {
        if activity > since {
            s.quiet_streak = 0;
        }
        s.last_run_at = now;
    })?;
    let standing = files
        .soul
        .as_deref()
        .and_then(heartbeat::standing_instructions);
    let digest = heartbeat::digest(sessions, notes, inbox);
    if digest.is_empty() && standing.is_none() {
        return Ok(None);
    }
    let brief = heartbeat::brief(&rows);
    Ok(Some(heartbeat::message(
        standing.as_deref(),
        &digest,
        &state.recent,
        &brief,
        since,
        now,
    )))
}

/// Waits before a habit whose session never got going is tried again. Past the
/// last one it waits for its next scheduled time.
const START_RETRY_MS: [u64; 3] = [60_000, 5 * 60_000, 15 * 60_000];
const HABIT_RETRIES_SETTING: &str = "mono-habit-retries";

/// Start failures of one habit since its last scheduled or manual launch.
#[derive(Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct HabitRetry {
    attempts: usize,
    at: Option<u64>,
    model_error: bool,
    failed_at: u64,
    scheduled_next: Option<u64>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredHabitRetry {
    mono: String,
    habit: String,
    #[serde(flatten)]
    retry: HabitRetry,
}

pub(super) fn load_habit_retries(
    store: &Database,
    roster: &Roster,
    now: u64,
) -> HashMap<(String, String), HabitRetry> {
    let entries: Vec<StoredHabitRetry> = locked(store)
        .ok()
        .and_then(|db| db.setting(HABIT_RETRIES_SETTING).ok().flatten())
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    entries
        .into_iter()
        .filter(|entry| {
            roster.get(&entry.mono).is_some()
                && entry.retry.attempts > 0
                && entry.retry.attempts <= START_RETRY_MS.len()
                && entry
                    .retry
                    .at
                    .is_some_and(|at| now.saturating_sub(at) <= habits::GRACE_MS)
        })
        .map(|entry| ((entry.mono, entry.habit), entry.retry))
        .collect()
}

pub(super) type ModelCatalog = fn(
    Kind,
    &monocode_core::accounts::Profile,
) -> Result<Vec<monocode_core::catalog::Model>, String>;

#[cfg(test)]
pub(super) type HabitDispatch = fn(&mut Conversation, &Message, &mut Context<Conversation>) -> bool;

/// Tests never probe an installed CLI; they install the catalog they need.
pub(super) fn model_catalog() -> ModelCatalog {
    if cfg!(test) {
        |_, _| Err("No model catalog in tests".into())
    } else {
        monocode_core::catalog::models_for
    }
}

/// Whether a provider's catalog offers this model. No model means the
/// provider's own default, which every provider has.
fn model_offered(provider: &str, model: &str, models: &[monocode_core::catalog::Model]) -> bool {
    let native = |id: &str| {
        monocode_core::store::native_model(id, provider).map(|id| id.to_ascii_lowercase())
    };
    let Some(wanted) = native(model) else {
        return true;
    };
    models.iter().any(|m| {
        native(&m.id).as_ref() == Some(&wanted)
            || m.alias_target.as_deref().and_then(native).as_ref() == Some(&wanted)
    })
}

fn is_model_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    [
        "model_not_found",
        "model not found",
        "invalid_model",
        "invalid model",
        "unknown model",
        "unsupported model",
        "no such model",
        "model does not exist",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Models whose syntax or family unmistakably belongs to a different provider
/// even when the target provider's model catalog cannot be loaded.
fn known_foreign_model(provider: &str, model: &str) -> bool {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Some((prefix, _)) = trimmed.split_once(':')
        && Kind::parse(prefix).is_some_and(|kind| kind.id() != provider)
    {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    match provider {
        "claude" => {
            lower.contains("--")
                || lower.contains('/')
                || lower.starts_with("gpt-")
                || lower.starts_with("o1")
                || lower.starts_with("o3")
                || lower.starts_with("o4-")
                || lower.starts_with("codex-")
        }
        "codex" => {
            lower.contains("--")
                || lower.contains('/')
                || lower.starts_with("claude-")
                || matches!(lower.as_str(), "sonnet" | "opus" | "haiku")
        }
        _ => false,
    }
}

/// A model left over from another provider fails every launch. Replace it with
/// the user's model for this provider, or the provider's default, and drop the
/// effort, speed and tier that were chosen for the old one.
fn repair_model(
    settings: &mut Settings,
    provider: &str,
    preferred: Option<&str>,
    models: &[monocode_core::catalog::Model],
    strict: bool,
    model_rejected: bool,
) {
    let Some(current) = settings.model.as_deref() else {
        return;
    };
    if models.is_empty() {
        let foreign = known_foreign_model(provider, current);
        if !foreign && !(strict && model_rejected) {
            return;
        }
        settings.model = if foreign {
            preferred
                .filter(|id| *id != current && !known_foreign_model(provider, id))
                .map(str::to_owned)
        } else {
            None
        };
        settings.effort = None;
        settings.fast = false;
        settings.thinking = None;
        settings.service_tier = None;
        settings.model_settings.clear();
        return;
    }
    if model_offered(provider, current, models) {
        return;
    }
    // Claude accepts full ids its picker does not list. Doubt one only after
    // it has already failed to start.
    if !strict
        && provider == Kind::Claude.id()
        && monocode_core::store::native_model(current, provider)
            .is_some_and(|id| id.starts_with("claude-"))
    {
        return;
    }
    let replacement = preferred
        .filter(|id| model_offered(provider, id, models))
        .map(str::to_owned)
        .or_else(|| models.iter().find(|m| m.default).map(|m| m.id.clone()));
    settings.effort = replacement
        .as_deref()
        .and_then(|id| models.iter().find(|m| m.id == id))
        .and_then(|m| {
            settings
                .effort
                .clone()
                .filter(|effort| m.efforts.contains(effort))
                .or_else(|| m.default_effort.clone())
        });
    settings.model = replacement;
    settings.fast = false;
    settings.thinking = None;
    settings.service_tier = None;
    settings.model_settings.clear();
}

#[derive(Default)]
pub(super) struct HabitUi {
    saving: bool,
    revision: u64,
    error: Option<String>,
    picker_field: Option<&'static str>,
    expanded: HashSet<(String, u64)>,
}

fn duration(ms: u64) -> String {
    let seconds = (ms.saturating_add(500) / 1000).max(1);
    if seconds < 60 {
        format!("{seconds}秒")
    } else if seconds.is_multiple_of(60) {
        format!("{}分钟", seconds / 60)
    } else {
        format!("{}分钟{}秒", seconds / 60, seconds % 60)
    }
}
fn when(at: u64, now: u64) -> String {
    let Some(at) = chrono::DateTime::from_timestamp_millis(at as i64) else {
        return String::new();
    };
    let at = at.with_timezone(&chrono::Local);
    let today = chrono::DateTime::from_timestamp_millis(now as i64)
        .map(|d| d.with_timezone(&chrono::Local).date_naive());
    if Some(at.date_naive()) == today {
        crate::i18n::tf(
            "monos.scheduler.today_at",
            &[("time", &at.format("%H:%M").to_string())],
        )
    } else {
        at.format("%-m月%-d日 %H:%M").to_string()
    }
}
fn same_day(a: u64, b: u64) -> bool {
    let day = |at| {
        chrono::DateTime::from_timestamp_millis(at as i64)
            .map(|d| d.with_timezone(&chrono::Local).date_naive())
    };
    day(a).is_some() && day(a) == day(b)
}
/// One row per habit, following HabitsList's today/upcoming/done/later order.
fn grouped_habits(
    habits: &[Habit],
    now: u64,
    running: impl Fn(&Habit) -> Option<u64>,
) -> [Vec<usize>; 3] {
    let mut upcoming = Vec::new();
    let mut done = Vec::new();
    let mut later = Vec::new();
    for (ix, h) in habits.iter().enumerate() {
        if let Some(since) = running(h) {
            upcoming.push((0, since, ix));
        } else if h.run_requested || h.enabled && h.next_run_at <= now {
            upcoming.push((1, now, ix));
        } else if h.enabled && same_day(h.next_run_at, now) {
            upcoming.push((2, h.next_run_at, ix));
        } else if let Some(last) = h
            .runs
            .first()
            .map(|r| r.at)
            .or(h.last_run_at)
            .filter(|at| same_day(*at, now))
        {
            done.push((last, ix));
        } else {
            later.push((!h.enabled, h.next_run_at, ix));
        }
    }
    upcoming.sort_by_key(|item| (item.0, item.1));
    done.sort_by_key(|item| item.0);
    later.sort_by_key(|item| (item.0, item.1));
    [
        upcoming.into_iter().map(|item| item.2).collect(),
        done.into_iter().map(|item| item.1).collect(),
        later.into_iter().map(|item| item.2).collect(),
    ]
}
fn section(title: &'static str) -> gpui::Div {
    div()
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .border_t_1()
        .border_color(content(0.1))
        .px_2()
        .pt_3()
        .pb_4()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .px_2()
                .text_size(px(11.))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(content(0.4))
                .child(title),
        )
}
fn property(label: &'static str, value: impl IntoElement) -> gpui::Div {
    div()
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .flex()
        .items_start()
        .gap_2()
        .text_size(px(12.))
        .line_height(px(28.))
        .child(
            div()
                .w(px(80.))
                .flex_shrink_0()
                .text_color(content(0.45))
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_color(content(0.85))
                .child(value),
        )
}
/// Fixed controls must never be compressed by a large, scrollable draft.
fn habit_field(field: Entity<Input>) -> gpui::Div {
    div()
        .px_2()
        .py_1()
        .rounded_md()
        .hover(|s| s.bg(content(0.05)))
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .overflow_hidden()
        .child(field)
}
fn habit_icon_button(
    id: SharedString,
    label: &'static str,
    glyph: &'static str,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .flex_shrink_0()
        .size(px(24.))
        .flex()
        .items_center()
        .justify_center()
        .rounded_md()
        .text_color(content(0.5))
        .hover(|s| s.bg(content(0.08)).text_color(content(1.)))
        .child(icon(glyph, 14.))
}
impl Monos {
    pub(super) fn attention_views(&self, id: &str, cx: &App) -> Vec<Entity<Conversation>> {
        let mut views = Vec::new();
        for (&session, run) in self.running.iter().filter(|(_, r)| r.mono == id) {
            if run.view.read(cx).needs_approval() {
                views.push(run.view.clone());
            }
            if let Some(owner) = self.owner.upgrade() {
                for launch in self
                    .roster
                    .monos
                    .iter()
                    .flat_map(|m| m.launches.iter())
                    .filter(|l| {
                        (l.origin_turn >> 32) as i64 == session && !l.completed && !l.dismissed
                    })
                {
                    if let Some(view) = owner
                        .read(cx)
                        .mono_session_entity(launch.session_id)
                        .filter(|v| v.read(cx).needs_approval())
                    {
                        views.push(view);
                    }
                }
            }
        }
        views
    }

    pub(super) fn habit_running_since(&self, habit: &Habit) -> Option<u64> {
        self.running
            .values()
            .find(|r| r.habit == habit.id && self.active.as_deref() == Some(r.mono.as_str()))
            .map(|r| r.launched)
            .or(habit.running_since)
    }
    fn habit_busy(&self, habit: &Habit) -> bool {
        self.habit_running_since(habit).is_some()
            || habit.run_requested
            || habit.enabled && habit.next_run_at <= now_ms()
    }
    pub(super) fn habits_list(&mut self, mono: &Mono, cx: &mut Context<Self>) -> AnyElement {
        let filter = self.field(
            "mono-habit-search",
            crate::i18n::t("monos.scheduler.search_habits"),
            String::new(),
            false,
            cx,
        );
        let query = filter.read(cx).content.to_string();
        let groups =
            grouped_habits(&self.habits, now_ms(), |h| self.habit_running_since(h)).map(|items| {
                items
                    .into_iter()
                    .filter(|ix| {
                        let h = &self.habits[*ix];
                        matches_query(
                            &query,
                            &format!(
                                "{} {} {}",
                                h.name,
                                h.instructions,
                                crate::i18n::habit_schedule(&h.schedule)
                            ),
                        )
                    })
                    .collect::<Vec<_>>()
            });
        let no_matches = !self.habits.is_empty() && groups.iter().all(|items| items.is_empty());
        let list = div()
            .id("mono-habits-list")
            .debug_selector(|| "mono-habits-list".into())
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_y_scroll()
            .p_2()
            .flex()
            .flex_col()
            .gap_4()
            .when(no_matches, |d| {
                d.child(empty_state(
                    "search-01",
                    crate::i18n::t("monos.scheduler.no_matches"),
                ))
            })
            .when(self.habits.is_empty(), |d| {
                d.child(
                    div()
                        .flex_1()
                        .min_h(px(160.))
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap_3()
                        .px_6()
                        .py_10()
                        .text_center()
                        .text_size(px(12.))
                        .line_height(px(18.))
                        .text_color(content(0.55))
                        .child(icon("clock", 18.))
                        .child(crate::i18n::tf(
                            "monos.scheduler.empty",
                            &[("name", &mono.label())],
                        )),
                )
            })
            .children(
                [
                    crate::i18n::t("monos.scheduler.group_up_next_today"),
                    crate::i18n::t("monos.scheduler.group_done_today"),
                    crate::i18n::t("monos.scheduler.group_later"),
                ]
                .into_iter()
                .zip(groups)
                .filter(|(_, items)| !items.is_empty())
                .map(|(title, items)| {
                    div()
                        .flex_shrink_0()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1p5()
                        .child(
                            div()
                                .px_2()
                                .text_size(px(11.))
                                .text_color(content(0.4))
                                .child(title),
                        )
                        .children(
                            items
                                .into_iter()
                                .map(|ix| self.habit_row(&self.habits[ix], mono, cx)),
                        )
                }),
            );
        div()
            .size_full()
            .min_w_0()
            .flex()
            .flex_col()
            .when(!self.habits.is_empty(), |d| d.child(search_bar(filter)))
            .child(list)
            .into_any_element()
    }
    fn habit_row(&self, h: &Habit, mono: &Mono, cx: &mut Context<Self>) -> AnyElement {
        let id = h.id.clone();
        let since = self.habit_running_since(h);
        let subtitle = if let Some(since) = since {
            crate::i18n::tf(
                "monos.scheduler.running_duration",
                &[("duration", &duration(now_ms().saturating_sub(since)))],
            )
        } else if self.habit_busy(h) {
            crate::i18n::t("monos.scheduler.starting_ellipsis").into()
        } else if h.enabled {
            crate::i18n::habit_schedule(&h.schedule)
        } else {
            crate::i18n::tf(
                "monos.scheduler.paused_schedule",
                &[("schedule", &crate::i18n::habit_schedule(&h.schedule))],
            )
        };
        super::panels::outlined(div().id(SharedString::from(format!("mono-habit-{id}"))))
            .debug_selector({
                let id = id.clone();
                move || format!("mono-habit-{id}")
            })
            .group("mono-habit")
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .flex()
            .items_center()
            .child(
                div()
                    .id(SharedString::from(format!("mono-habit-open-{id}")))
                    .role(Role::Button)
                    .aria_label(h.name.clone())
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .px(px(10.))
                    .py_2()
                    .child(
                        div()
                            .size(px(28.))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_md()
                            .bg(content(0.06))
                            .child(if since.is_some() {
                                div()
                                    .size(px(8.))
                                    .rounded_full()
                                    .bg(rgb(mono.color))
                                    .into_any_element()
                            } else {
                                icon("clock", 14.)
                                    .text_color(content(if h.enabled { 0.6 } else { 0.3 }))
                                    .into_any_element()
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .line_height(px(20.))
                                    .truncate()
                                    .text_color(content(if h.enabled || since.is_some() {
                                        0.85
                                    } else {
                                        0.45
                                    }))
                                    .child(h.name.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .line_height(px(16.))
                                    .truncate()
                                    .text_color(content(0.4))
                                    .child(subtitle),
                            ),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.route = Some(Route::Habit(id.clone()));
                        this.clear_habit_fields();
                        cx.notify();
                    })),
            )
            .child(self.habit_actions(h, false, cx).pr_2())
            .into_any_element()
    }
    fn habit_actions(&self, h: &Habit, page: bool, cx: &mut Context<Self>) -> gpui::Div {
        let busy = self.habit_busy(h);
        let running = self.habit_running_since(h).is_some();
        let run = h.id.clone();
        let toggle = h.id.clone();
        let remove = h.id.clone();
        let suffix = if page {
            String::new()
        } else {
            format!("-{}", h.id)
        };
        div()
            .when(!page, |d| {
                d.opacity(0.).group_hover("mono-habit", |s| s.opacity(1.))
            })
            .flex_shrink_0()
            .flex()
            .items_center()
            .child(
                habit_icon_button(
                    SharedString::from(format!("mono-habit-run{suffix}")),
                    if running {
                        crate::i18n::t("monos.scheduler.already_running")
                    } else if busy {
                        crate::i18n::t("monos.scheduler.starting")
                    } else {
                        crate::i18n::t("monos.scheduler.run_now")
                    },
                    "zap",
                )
                .debug_selector({
                    let suffix = suffix.clone();
                    move || format!("mono-habit-run{suffix}")
                })
                .when(busy, |d| d.opacity(0.35))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !busy {
                        this.request_habit(&run, cx);
                    }
                })),
            )
            .child(
                habit_icon_button(
                    SharedString::from(format!("mono-habit-toggle{suffix}")),
                    if h.enabled {
                        crate::i18n::t("monos.scheduler.pause")
                    } else {
                        crate::i18n::t("monos.scheduler.resume")
                    },
                    if h.enabled {
                        "queue-pause"
                    } else {
                        "queue-play"
                    },
                )
                .debug_selector({
                    let suffix = suffix.clone();
                    move || format!("mono-habit-toggle{suffix}")
                })
                .on_click(cx.listener(move |this, _, _, cx| this.habit_toggle(&toggle, cx))),
            )
            .child(
                habit_icon_button(
                    SharedString::from(format!("mono-habit-delete{suffix}")),
                    crate::i18n::t("monos.scheduler.remove"),
                    "trash",
                )
                .debug_selector(move || format!("mono-habit-delete{suffix}"))
                .on_click(cx.listener(move |this, _, _, cx| this.remove_habit(&remove, cx))),
            )
    }
    pub(super) fn clear_habit_fields(&mut self) {
        self.fields.retain(|key, _| !key.starts_with("habit-"));
        self.habit_ui.error = None;
        self.habit_ui.revision = self.habit_ui.revision.wrapping_add(1);
    }
    pub(super) fn persist_habit_retries(&mut self, cx: &mut Context<Self>) {
        let entries: Vec<StoredHabitRetry> = self
            .habit_retries
            .iter()
            .filter(|(_, retry)| retry.at.is_some())
            .map(|((mono, habit), retry)| StoredHabitRetry {
                mono: mono.clone(),
                habit: habit.clone(),
                retry: *retry,
            })
            .collect();
        let Ok(json) = serde_json::to_string(&entries) else {
            return;
        };
        let store = self.store.clone();
        let previous = self.writes.take();
        self.writes = Some(cx.spawn(async move |_, cx| {
            if let Some(previous) = previous {
                previous.await;
            }
            let _ = cx
                .background_executor()
                .spawn(async move { locked(&store)?.save_setting(HABIT_RETRIES_SETTING, &json) })
                .await;
        }));
    }
    pub(super) fn invalidate_habit(&mut self, mono: &str, habit: &str, cx: &mut Context<Self>) {
        let key = (mono.to_string(), habit.to_string());
        *self.habit_generations.entry(key.clone()).or_default() += 1;
        if self.habit_retries.remove(&key).is_some() {
            self.persist_habit_retries(cx);
        }
    }
    pub(super) fn invalidate_mono(&mut self, mono: &str, cx: &mut Context<Self>) {
        *self.mono_generations.entry(mono.to_string()).or_default() += 1;
        let before = self.habit_retries.len();
        self.habit_retries.retain(|(m, _), _| m != mono);
        self.habit_generations.retain(|(m, _), _| m != mono);
        if self.habit_retries.len() != before {
            self.persist_habit_retries(cx);
        }
    }
    pub(super) fn habit_toggle(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(mono) = self.active.clone() else {
            return;
        };
        if self
            .habits
            .iter()
            .find(|h| h.id == id)
            .is_some_and(|h| h.enabled)
        {
            self.invalidate_habit(&mono, id, cx);
        }
        let root = self.root.clone();
        let target = mono.clone();
        let id = id.to_string();
        let toggled = id.clone();
        self.pending_habit_writes += 1;
        let work = cx.background_executor().spawn(async move {
            habits::update(&root, &target, |all| {
                let h = all
                    .iter_mut()
                    .find(|h| h.id == id)
                    .ok_or(crate::i18n::t("monos.scheduler.not_found"))?;
                h.enabled = !h.enabled;
                if h.enabled {
                    h.next_run_at = h.schedule.next(now_ms())?;
                } else {
                    h.run_requested = false;
                }
                Ok(h.enabled)
            })
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.pending_habit_writes = this.pending_habit_writes.saturating_sub(1);
                match result {
                    Ok(enabled) => {
                        if !enabled {
                            this.invalidate_habit(&mono, &toggled, cx);
                        }
                        this.reload_files(&mono, cx);
                    }
                    Err(e) => this.error = Some(e),
                }
                this.changed(cx);
            });
        })
        .detach();
    }
    pub(super) fn habit_page(
        &mut self,
        mono: &Mono,
        id: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(id) = id {
            let Some(h) = self.habits.iter().find(|h| h.id == id).cloned() else {
                return div()
                    .size_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(self.page_header(crate::i18n::t("monos.scheduler.habit"), cx))
                    .child(
                        div()
                            .p_4()
                            .text_size(px(12.))
                            .text_color(content(0.45))
                            .child(crate::i18n::t("monos.scheduler.unavailable")),
                    )
                    .into_any_element();
            };
            return self.habit_detail(mono, h, cx);
        }
        self.new_habit_page(window, cx)
    }
    fn habit_detail(&self, mono: &Mono, h: Habit, cx: &mut Context<Self>) -> AnyElement {
        let since = self.habit_running_since(&h);
        let mut info = div()
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .px_4()
            .py_3()
            .flex()
            .flex_col()
            .gap_0p5()
            .child(property(
                crate::i18n::t("monos.scheduler.runs"),
                if h.enabled {
                    crate::i18n::habit_schedule(&h.schedule)
                } else {
                    crate::i18n::t("monos.scheduler.paused").into()
                },
            ));
        if since.is_none() && self.habit_busy(&h) {
            info = info.child(property(
                crate::i18n::t("monos.scheduler.next"),
                crate::i18n::t("monos.scheduler.starting_ellipsis"),
            ));
        } else if h.enabled {
            info = info.child(property(
                crate::i18n::t("monos.scheduler.next"),
                when(h.next_run_at, now_ms()),
            ));
        }
        let mut history = section(crate::i18n::t("monos.scheduler.recent_runs"));
        if let Some(since) = since {
            history = history.child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .px_2()
                    .py_2()
                    .text_size(px(12.))
                    .child(
                        div()
                            .size(px(8.))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(rgb(mono.color)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(crate::i18n::t("monos.scheduler.running_now")),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(content(0.4))
                            .child(duration(now_ms().saturating_sub(since))),
                    ),
            );
        }
        if h.runs.is_empty() && since.is_none() {
            history = history.child(
                div()
                    .px_2()
                    .py_3()
                    .text_size(px(12.))
                    .text_color(content(0.4))
                    .child(crate::i18n::t("monos.scheduler.not_run_yet")),
            );
        }
        for run in &h.runs {
            history = history.child(self.habit_run_row(mono, &h, run, cx));
        }
        div()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                self.page_header(&h.name, cx)
                    .child(self.habit_actions(&h, true, cx)),
            )
            .child(
                div()
                    .id("mono-habit-editor")
                    .debug_selector(|| "mono-habit-editor".into())
                    .w_full()
                    .min_w_0()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .child(info)
                    .child(
                        section(crate::i18n::t("monos.scheduler.what_it_does")).child(
                            div()
                                .id("mono-habit-instructions")
                                .debug_selector(|| "mono-habit-instructions".into())
                                .w_full()
                                .min_w_0()
                                .flex_shrink_0()
                                .px_2()
                                .text_size(px(12.))
                                .line_height(px(20.))
                                .text_color(content(0.75))
                                .child(h.instructions.clone()),
                        ),
                    )
                    .child(history),
            )
            .into_any_element()
    }
    fn habit_run_row(
        &self,
        mono: &Mono,
        h: &Habit,
        run: &Run,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = (h.id.clone(), run.at);
        let expanded = self.habit_ui.expanded.contains(&key);
        let detail = run
            .report
            .as_ref()
            .or(run.error.as_ref())
            .is_some_and(|text| !text.is_empty());
        let (label, color) = match run.outcome.as_str() {
            "posted" => (
                crate::i18n::t("monos.scheduler.outcome_posted"),
                rgb(mono.color).into(),
            ),
            "quiet" => (
                crate::i18n::t("monos.scheduler.outcome_quiet"),
                content(0.25),
            ),
            _ => (
                crate::i18n::t("monos.scheduler.outcome_failed"),
                rgb(0xf87171).into(),
            ),
        };
        let time = format!(
            "{}{}",
            when(run.at, now_ms()),
            if run.duration_ms > 0 {
                format!(" · {}", duration(run.duration_ms))
            } else {
                String::new()
            }
        );
        let mut card = div()
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .rounded_md()
            .when(expanded && detail, |d| d.bg(content(0.05)))
            .child(
                div()
                    .id(SharedString::from(format!(
                        "mono-habit-history-{}-{}",
                        h.id, run.at
                    )))
                    .debug_selector({
                        let id = h.id.clone();
                        let at = run.at;
                        move || format!("mono-habit-history-{id}-{at}")
                    })
                    .role(Role::Button)
                    .aria_label(format!("{label}, {time}"))
                    .w_full()
                    .min_w_0()
                    .px_2()
                    .py_2()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2p5()
                    .text_size(px(12.))
                    .when(detail, |d| {
                        d.aria_expanded(expanded).hover(|s| s.bg(content(0.05)))
                    })
                    .child(div().size(px(8.)).flex_shrink_0().rounded_full().bg(color))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(72.))
                            .truncate()
                            .text_color(content(0.85))
                            .child(label),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(content(0.4))
                            .child(time),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if detail {
                            if !this.habit_ui.expanded.remove(&key) {
                                this.habit_ui.expanded.insert(key.clone());
                            }
                            cx.notify();
                        }
                    })),
            );
        if expanded && detail {
            let mut body = div()
                .id(SharedString::from(format!(
                    "mono-habit-report-{}-{}",
                    h.id, run.at
                )))
                .debug_selector({
                    let id = h.id.clone();
                    let at = run.at;
                    move || format!("mono-habit-report-{id}-{at}")
                })
                .w_full()
                .min_w_0()
                .flex_shrink_0()
                .overflow_hidden()
                .pl(px(26.))
                .pr_3()
                .pb_3()
                .text_size(px(12.))
                .line_height(px(20.));
            if let Some(report) = &run.report {
                for (ix, mut row) in crate::markdown_model::parse_full(report)
                    .blocks
                    .iter()
                    .flat_map(|b| crate::markdown::rows(&b.block))
                    .enumerate()
                {
                    crate::markdown::resolve_file_links(
                        &mut row,
                        &mono.projects.first().cloned().unwrap_or_default(),
                    );
                    body = body.child(div().w_full().min_w_0().flex_shrink_0().child(
                        crate::markdown::body(
                            &row,
                            format!("habit-report-{}-{}-{ix}", h.id, run.at).into(),
                            crate::markdown::Tone::Normal,
                            None,
                            std::time::Instant::now(),
                        ),
                    ));
                }
            } else if let Some(error) = &run.error {
                body = body.child(div().text_color(rgb(0xf87171)).child(error.clone()));
            }
            card = card.child(body);
        }
        card.into_any_element()
    }
    fn new_habit_page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let fresh = !self.fields.contains_key("habit-name");
        let name = self.field(
            "habit-name",
            crate::i18n::t("monos.scheduler.name"),
            String::new(),
            false,
            cx,
        );
        let instructions = if let Some(field) = self.fields.get("habit-instructions") {
            field.clone()
        } else {
            let field = cx.new(Input::habit_instructions);
            self.observations
                .push(cx.subscribe(&field, |_, _, _: &input::Changed, cx| cx.notify()));
            self.fields
                .insert("habit-instructions".into(), field.clone());
            field
        };
        if fresh {
            // Views are rendered lazily during prepaint. The chat composer may
            // already have claimed this frame's accessibility focus, so moving
            // focus here would let the new field claim it a second time.
            let manager = cx.weak_entity();
            let focus = name.focus_handle(cx);
            let field_id = name.entity_id();
            let revision = self.habit_ui.revision;
            window.on_next_frame(move |window, cx| {
                let _ = manager.update(cx, |this, cx| {
                    if this.route == Some(Route::NewHabit)
                        && this.habit_ui.revision == revision
                        && this
                            .fields
                            .get("habit-name")
                            .is_some_and(|field| field.entity_id() == field_id)
                    {
                        window.focus(&focus, cx);
                    }
                });
            });
            name.update(cx, |f, _| f.set_max_chars(80));
            instructions.update(cx, |f, _| {
                f.set_max_chars(4000);
                f.set_font_size(12.);
                f.set_line_height(20.);
            });
            for field in [&name, &instructions] {
                self.observations
                    .push(cx.subscribe(field, |this, _, _: &input::Submitted, cx| {
                        this.save_habit(cx)
                    }));
            }
        }
        for (key, text) in [
            ("habit-kind", "daily"),
            ("habit-time", "09:00"),
            ("habit-minute", "0"),
            ("habit-weekday", "1"),
        ] {
            self.field(key, key, text.into(), false, cx);
        }
        self.fields["habit-time"].update(cx, |f, _| f.set_max_chars(5));
        let ready = !self.habit_ui.saving
            && !self.value("habit-name", cx).trim().is_empty()
            && !self.value("habit-instructions", cx).trim().is_empty();
        let next = self
            .habit_schedule(cx)
            .next(now_ms())
            .map(|at| when(at, now_ms()))
            .unwrap_or_else(|_| crate::i18n::t("monos.scheduler.invalid_time").into());
        div()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                self.page_header(crate::i18n::t("monos.scheduler.new_habit"), cx)
                    .child(
                        button(
                            "mono-habit-save",
                            if self.habit_ui.saving {
                                crate::i18n::t("monos.scheduler.creating")
                            } else {
                                crate::i18n::t("monos.scheduler.create")
                            },
                        )
                        .debug_selector(|| "mono-habit-save".into())
                        .flex_shrink_0()
                        .h(px(24.))
                        .py_0()
                        .px_2()
                        .bg(content(0.1))
                        .when(!ready, |d| d.opacity(0.4))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if ready {
                                this.save_habit(cx);
                            }
                        })),
                    ),
            )
            .child(
                div()
                    .id("mono-habit-editor")
                    .debug_selector(|| "mono-habit-editor".into())
                    .w_full()
                    .min_w_0()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .id("mono-habit-name-field")
                            .debug_selector(|| "mono-habit-name-field".into())
                            .w_full()
                            .min_w_0()
                            .flex_shrink_0()
                            .px_2()
                            .pt_3()
                            .child(
                                habit_field(name)
                                    .h(px(32.))
                                    .py_1p5()
                                    .font_weight(gpui::FontWeight::MEDIUM),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex_shrink_0()
                            .px_4()
                            .py_3()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(property(
                                crate::i18n::t("monos.scheduler.runs"),
                                self.schedule_controls(cx),
                            ))
                            .child(property(crate::i18n::t("monos.scheduler.next"), next)),
                    )
                    .child(
                        section(crate::i18n::t("monos.scheduler.what_it_does"))
                            .child(
                                div()
                                    .id("mono-habit-prompt-field")
                                    .debug_selector(|| "mono-habit-prompt-field".into())
                                    .w_full()
                                    .min_w_0()
                                    .flex_shrink_0()
                                    .child(habit_field(instructions)),
                            )
                            .when_some(self.habit_ui.error.clone(), |d, error| {
                                d.child(
                                    div()
                                        .px_2()
                                        .pt_2()
                                        .text_size(px(12.))
                                        .text_color(rgb(0xf87171))
                                        .child(error),
                                )
                            }),
                    ),
            )
            .into_any_element()
    }
    fn habit_schedule(&self, cx: &App) -> Schedule {
        Schedule {
            schedule_kind: self.value("habit-kind", cx),
            time: self.value("habit-time", cx).trim().into(),
            minute: self.value("habit-minute", cx).parse().unwrap_or(60),
            day_of_week: self.value("habit-weekday", cx).parse().unwrap_or(7),
        }
    }
    fn schedule_picker(
        &self,
        field: &'static str,
        label: &'static str,
        current: String,
        choices: Vec<(String, String)>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected = choices
            .iter()
            .find(|(value, _)| value == &current)
            .map(|(_, label)| label.clone())
            .unwrap_or_else(|| current.clone());
        let anchor = AnchorSlot::default();
        let focus = self.fields[field].focus_handle(cx);
        let keyboard_choices = choices.clone();
        let keyboard_anchor = anchor.clone();
        let expanded = self.picker.is_some() && self.habit_ui.picker_field == Some(field);
        div()
            .id(field)
            .debug_selector(move || format!("mono-{field}-picker"))
            .role(Role::ComboBox)
            .aria_label(format!("{label}: {selected}"))
            .aria_expanded(expanded)
            .track_focus(&focus)
            .tab_index(0)
            .relative()
            .h(px(28.))
            .max_w_full()
            .flex_shrink_0()
            .px_2()
            .rounded_md()
            .bg(content(0.1))
            .hover(|s| s.bg(content(0.14)))
            .flex()
            .items_center()
            .gap_1()
            .text_size(px(12.))
            .line_height(px(16.))
            .child(anchor.probe())
            .child(div().min_w_0().truncate().child(selected))
            .child(icon("chevron-down", 12.))
            .on_key_down(
                cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                    if matches!(
                        event.keystroke.key.as_str(),
                        "enter" | "space" | "down" | "up"
                    ) {
                        this.open_schedule_picker(
                            field,
                            label,
                            keyboard_choices.clone(),
                            keyboard_anchor.clone(),
                            window,
                            cx,
                        );
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                }),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                window.focus(&this.fields[field].focus_handle(cx), cx);
                this.open_schedule_picker(
                    field,
                    label,
                    choices.clone(),
                    anchor.clone(),
                    window,
                    cx,
                );
            }))
            .into_any_element()
    }
    fn open_schedule_picker(
        &mut self,
        field: &'static str,
        label: &'static str,
        choices: Vec<(String, String)>,
        anchor: AnchorSlot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.value(field, cx);
        let items = choices
            .into_iter()
            .map(|(value, label)| {
                crate::popover::MenuAction::new(value.clone(), label)
                    .checked(value == current)
                    .into()
            })
            .collect();
        let menu = cx.new(|cx| {
            Menu::new(label, items, window, cx)
                .width(240.)
                .select_value(&current)
        });
        let picked = cx.subscribe(&menu, move |this, _, event: &MenuEvent, cx| {
            if let MenuEvent::Picked(value, _) = event
                && let Some(input) = this.fields.get(field)
            {
                input.update(cx, |input, cx| input.set_text(value.to_string(), cx));
            }
            this.picker = None;
            this.habit_ui.picker_field = None;
            cx.notify();
        });
        self.habit_ui.picker_field = Some(field);
        self.picker = Some(OpenPicker {
            menu,
            anchor: Anchor::Slot(anchor),
            width: 240.,
            align: crate::popover::Align::Start,
            _events: vec![picked],
        });
        cx.notify();
    }
    fn schedule_controls(&self, cx: &mut Context<Self>) -> AnyElement {
        let kind = self.value("habit-kind", cx);
        let choices = |items: &[(&str, &str)]| {
            items
                .iter()
                .map(|(value, label)| (value.to_string(), label.to_string()))
                .collect()
        };
        let days = [
            crate::i18n::t("monos.scheduler.day_sunday"),
            crate::i18n::t("monos.scheduler.day_monday"),
            crate::i18n::t("monos.scheduler.day_tuesday"),
            crate::i18n::t("monos.scheduler.day_wednesday"),
            crate::i18n::t("monos.scheduler.day_thursday"),
            crate::i18n::t("monos.scheduler.day_friday"),
            crate::i18n::t("monos.scheduler.day_saturday"),
        ];
        div()
            .id("mono-habit-schedule")
            .debug_selector(|| "mono-habit-schedule".into())
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .py_0p5()
            .child(self.schedule_picker(
                "habit-kind",
                crate::i18n::t("monos.scheduler.repeats"),
                kind.clone(),
                choices(&[
                    ("daily", crate::i18n::t("monos.scheduler.freq_daily")),
                    ("weekdays", crate::i18n::t("monos.scheduler.freq_weekdays")),
                    ("weekly", crate::i18n::t("monos.scheduler.freq_weekly")),
                    ("hourly", crate::i18n::t("monos.scheduler.freq_hourly")),
                ]),
                cx,
            ))
            .when(kind == "weekly", |d| {
                d.child(
                    div()
                        .text_color(content(0.45))
                        .child(crate::i18n::t("monos.scheduler.on")),
                )
                .child(
                    self.schedule_picker(
                        "habit-weekday",
                        crate::i18n::t("monos.scheduler.day"),
                        self.value("habit-weekday", cx),
                        days.into_iter()
                            .enumerate()
                            .map(|(ix, label)| (ix.to_string(), label.into()))
                            .collect(),
                        cx,
                    ),
                )
            })
            .child(
                div()
                    .text_color(content(0.45))
                    .child(crate::i18n::t("monos.scheduler.at")),
            )
            .when(kind == "hourly", |d| {
                d.child(
                    self.schedule_picker(
                        "habit-minute",
                        crate::i18n::t("monos.scheduler.minute"),
                        self.value("habit-minute", cx),
                        [0, 15, 30, 45]
                            .into_iter()
                            .map(|minute| (minute.to_string(), format!(":{minute:02}")))
                            .collect(),
                        cx,
                    ),
                )
            })
            .when(kind != "hourly", |d| {
                d.child(
                    habit_field(self.fields["habit-time"].clone())
                        .w(px(84.))
                        .h(px(28.))
                        .bg(content(0.1)),
                )
            })
            .into_any_element()
    }
    fn save_habit(&mut self, cx: &mut Context<Self>) {
        if self.habit_ui.saving || self.route != Some(Route::NewHabit) {
            return;
        }
        let Some(mono) = self.active.clone() else {
            return;
        };
        let name = self
            .value("habit-name", cx)
            .trim()
            .chars()
            .take(80)
            .collect();
        let instructions = self
            .value("habit-instructions", cx)
            .trim()
            .chars()
            .take(4000)
            .collect();
        let habit = match Habit::new(name, instructions, self.habit_schedule(cx), now_ms()) {
            Ok(h) => h,
            Err(error) => {
                self.habit_ui.error = Some(error);
                cx.notify();
                return;
            }
        };
        self.habit_ui.saving = true;
        self.habit_ui.error = None;
        let root = self.root.clone();
        let target = mono.clone();
        let revision = self.habit_ui.revision;
        let work = cx.background_executor().spawn(async move {
            habits::update(&root, &target, |all| {
                all.push(habit.clone());
                Ok(())
            })
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.habit_ui.saving = false;
                match result {
                    Ok(()) => {
                        this.reload_files(&mono, cx);
                        if this.active.as_deref() == Some(&mono)
                            && this.route == Some(Route::NewHabit)
                            && this.habit_ui.revision == revision
                        {
                            this.route = None;
                            this.clear_habit_fields();
                        }
                    }
                    Err(error) => {
                        if this.active.as_deref() == Some(&mono)
                            && this.habit_ui.revision == revision
                        {
                            this.habit_ui.error = Some(error);
                        }
                    }
                }
                this.changed(cx);
            });
        })
        .detach();
        cx.notify();
    }
    fn request_habit(&mut self, id: &str, cx: &mut Context<Self>) {
        if self
            .habits
            .iter()
            .find(|h| h.id == id)
            .is_none_or(|h| self.habit_busy(h))
        {
            return;
        }
        let Some(mono) = self.active.clone() else {
            return;
        };
        let root = self.root.clone();
        let target = mono.clone();
        let id = id.to_string();
        if let Some(h) = self.habits.iter_mut().find(|h| h.id == id) {
            h.run_requested = true;
        }
        let work = cx.background_executor().spawn(async move {
            habits::update(&root, &target, |all| {
                all.iter_mut()
                    .find(|h| h.id == id)
                    .ok_or(crate::i18n::t("monos.scheduler.not_found"))?
                    .run_requested = true;
                Ok(())
            })
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if let Err(error) = result {
                    this.error = Some(error);
                }
                this.reload_files(&mono, cx);
                this.check_habits(cx);
                this.changed(cx);
            });
        })
        .detach();
        cx.notify();
    }
    fn remove_habit(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(mono) = self.active.clone() else {
            return;
        };
        self.invalidate_habit(&mono, id, cx);
        let root = self.root.clone();
        let target = mono.clone();
        let id = id.to_string();
        let removed = id.clone();
        self.pending_habit_writes += 1;
        let work = cx.background_executor().spawn(async move {
            habits::update(&root, &target, |all| {
                all.retain(|h| h.id != id);
                Ok(())
            })
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.pending_habit_writes = this.pending_habit_writes.saturating_sub(1);
                match result {
                    Ok(()) => {
                        this.reload_files(&mono, cx);
                        if this.active.as_deref() == Some(&mono)
                            && this.route == Some(Route::Habit(removed.clone()))
                        {
                            this.route = None;
                            this.clear_habit_fields();
                        }
                    }
                    Err(error) => this.error = Some(error),
                }
                this.changed(cx);
            });
        })
        .detach();
    }
    /// Monos whose chat is idle with nothing queued; habits run first.
    fn heartbeat_eligible(&self, m: &Mono, cx: &App) -> bool {
        m.heartbeat_minutes > 0
            && m.session_id.is_some()
            && m.outbox.is_empty()
            && !self.inflight.contains_key(&m.id)
            && !self.chats.get(&m.id).is_some_and(|v| {
                let chat = v.read(cx);
                chat.busy
                    || chat.mono_stopping()
                    || limit_in_force(chat.settings.usage_limit.as_ref())
            })
    }
    fn heartbeat_candidates(&self, cx: &App) -> Vec<HeartbeatCandidate> {
        let now = now_ms();
        let held = |id: &str| {
            self.heartbeat_holds
                .get(id)
                .is_some_and(|hold| hold.until > now)
        };
        if !self
            .roster
            .monos
            .iter()
            .any(|m| !held(&m.id) && self.heartbeat_eligible(m, cx))
        {
            return Vec::new();
        }
        let mut skip: HashSet<i64> = self.roster.hidden_sessions.iter().copied().collect();
        for m in &self.roster.monos {
            skip.extend(m.session_id);
            skip.extend(m.habit_sessions.iter().copied());
        }
        self.roster
            .monos
            .iter()
            .filter(|m| !held(&m.id) && self.heartbeat_eligible(m, cx))
            .map(|m| HeartbeatCandidate {
                mono: m.clone(),
                skip: skip.clone(),
                incomplete: self
                    .heartbeat_holds
                    .get(&m.id)
                    .is_some_and(|hold| hold.failures >= HEARTBEAT_HOLDS),
            })
            .collect()
    }
    /// Hold back a heartbeat that could not read everything.
    fn heartbeat_checked(&mut self, id: String, error: Option<String>) {
        let Some(error) = error else {
            self.heartbeat_holds.remove(&id);
            return;
        };
        log::warn!("heartbeat of {id} is waiting for its sources: {error}");
        let hold = self.heartbeat_holds.entry(id).or_default();
        hold.failures = hold.failures.saturating_add(1);
        hold.until = now_ms() + HEARTBEAT_HOLD_MS;
    }
    /// Removes a hidden habit/heartbeat session that should leave nothing behind.
    fn discard_session(&mut self, mono: &str, session: i64, cx: &mut Context<Self>) {
        let mut removed = false;
        if let Some(m) = self.roster.get_mut(mono) {
            let before = m.habit_sessions.len();
            m.habit_sessions.retain(|&s| s != session);
            removed |= m.habit_sessions.len() != before;
        }
        let before = self.roster.hidden_sessions.len();
        self.roster.hidden_sessions.retain(|&s| s != session);
        removed |= self.roster.hidden_sessions.len() != before;
        if removed {
            self.save(cx);
        }
        self.pending_habit_writes += 1;
        let store = self.store.clone();
        let work = cx.background_executor().spawn(async move {
            if locked(&store).and_then(|mut db| db.delete(session)).is_ok() {
                monocode_core::visual_bridge::remove_session(session);
            }
        });
        cx.spawn(async move |this, cx| {
            work.await;
            let _ = this.update(cx, |this, _| {
                this.pending_habit_writes = this.pending_habit_writes.saturating_sub(1);
            });
        })
        .detach();
    }
    /// A quiet heartbeat leaves nothing behind: no hidden session, no history.
    fn discard_quiet_heartbeat(&mut self, mono: &str, session: i64, cx: &mut Context<Self>) {
        self.discard_session(mono, session, cx);
    }
    /// Releases a claimed habit that never dispatched, optionally restoring the
    /// due schedule it held before claiming.
    fn unclaim_habit(
        &mut self,
        id: &str,
        claimed: &ClaimedHabit,
        restore_schedule: bool,
        cx: &mut Context<Self>,
    ) {
        self.pending_habit_writes += 1;
        let root = self.root.clone();
        let target = id.to_string();
        let habit_id = claimed.habit.id.clone();
        let claimed_at = claimed.claimed_at;
        let claimed_next = claimed.habit.next_run_at;
        let prev_next = claimed.prev_next_run_at;
        let prev_requested = claimed.prev_run_requested;
        let work = cx.background_executor().spawn(async move {
            habits::update(&root, &target, |all| {
                if let Some(h) = all
                    .iter_mut()
                    .find(|h| h.id == habit_id && h.running_since == Some(claimed_at))
                {
                    h.running_since = None;
                    if restore_schedule {
                        if h.next_run_at == claimed_next {
                            h.next_run_at = prev_next;
                        }
                        h.run_requested |= prev_requested;
                    }
                }
                Ok(())
            })
        });
        let reload = id.to_string();
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.pending_habit_writes = this.pending_habit_writes.saturating_sub(1);
                match result {
                    Ok(()) => this.reload_files(&reload, cx),
                    Err(error) => this.error = Some(error),
                }
                this.changed(cx);
            });
        })
        .detach();
    }
    pub(super) fn tick(&mut self, cx: &mut Context<Self>) {
        self.check_habits(cx);
        if self.active.is_some() && crate::pulse::app_visible(cx) {
            cx.notify();
        }
    }
    fn check_habits(&mut self, cx: &mut Context<Self>) {
        let now = now_ms();
        if let Some(id) = self.active.clone() {
            self.refresh_work(&id, cx);
        }
        self.refresh_cards(cx);
        let waiting_monos = self
            .running
            .values()
            .filter(|r| !self.attention_views(&r.mono, cx).is_empty())
            .map(|r| r.mono.clone())
            .collect::<HashSet<_>>();
        let timed_out: Vec<_> = self
            .running
            .iter_mut()
            .filter_map(|(&id, run)| {
                let waiting = waiting_monos.contains(&run.mono);
                if waiting {
                    let since = *run.waiting_since.get_or_insert(now);
                    (now.saturating_sub(since) > habits::APPROVAL_WAIT_MS).then_some(id)
                } else {
                    if let Some(since) = run.waiting_since.take() {
                        run.started += now.saturating_sub(since);
                    }
                    (now.saturating_sub(run.started) > habits::TIMEOUT_MS).then_some(id)
                }
            })
            .collect();
        for id in timed_out {
            if let Some(run) = self.running.get_mut(&id) {
                run.failure = Some(crate::i18n::t("monos.scheduler.timed_out").into());
                run.mailbox.clear();
                run.view.update(cx, |v, cx| v.mono_stop(cx));
            }
            let children = self
                .roster
                .monos
                .iter_mut()
                .flat_map(|m| m.launches.iter_mut())
                .filter(|l| (l.origin_turn >> 32) as i64 == id && !l.completed && !l.dismissed)
                .map(|l| {
                    l.dismissed = true;
                    l.session_id
                })
                .collect::<Vec<_>>();
            if let Some(owner) = self.owner.upgrade() {
                for child in children {
                    if let Some(view) = owner.read(cx).mono_session_entity(child) {
                        view.update(cx, |v, cx| v.stop_if_busy(cx));
                    }
                }
            }
            self.habit_changed(id, cx);
        }
        self.check_completions(cx);
        if self.scheduling
            || self.active_run.is_some()
            || self.pending_habit_writes > 0
            || crate::shell::exit::in_progress(cx)
        {
            return;
        }
        let retries = self.due_habit_retries(now, cx);
        let ids: Vec<_> = self
            .roster
            .monos
            .iter()
            .filter(|m| {
                !self
                    .chats
                    .get(&m.id)
                    .is_some_and(|v| limit_in_force(v.read(cx).settings.usage_limit.as_ref()))
            })
            .map(|m| {
                let unloaded_session = (!self.chats.contains_key(&m.id))
                    .then_some(m.session_id)
                    .flatten();
                (m.id.clone(), unloaded_session)
            })
            .collect();
        let beats = self.heartbeat_candidates(cx);
        if ids.is_empty() && beats.is_empty() {
            return;
        }
        self.scheduling = true;
        let mono_gens_before = self.mono_generations.clone();
        let habit_gens_before = self.habit_generations.clone();
        let root = self.root.clone();
        let store = self.store.clone();
        let work = cx.background_executor().spawn(async move {
            let mut checked = Vec::new();
            let mut lapsed_retries = Vec::new();
            for (id, unloaded_session) in ids {
                if let Some(session_id) = unloaded_session
                    && crate::shell::read_apart(&store, |db| {
                        Ok(limit_in_force(
                            db.agent_settings(session_id)?
                                .and_then(|settings| settings.usage_limit)
                                .as_ref(),
                        ))
                    })
                    .unwrap_or(true)
                {
                    continue;
                }
                let (claimed, invalid_here) = habits::update(&root, &id, |all| {
                    let mut invalid_here = Vec::new();
                    let retry_valid = |h: &Habit, retry: &HabitRetry| {
                        h.enabled
                            && h.running_since.is_none()
                            && retry
                                .scheduled_next
                                .is_none_or(|expected| h.next_run_at == expected)
                            && (retry.failed_at == 0
                                || (h.last_run_at.is_none_or(|last| last <= retry.failed_at)
                                    && !h.runs.first().is_some_and(|r| {
                                        r.at >= retry.failed_at && r.outcome != "failed"
                                    })))
                    };
                    // A process restart cannot resume an old provider turn.
                    // Record the interruption instead of leaving it claimed forever.
                    for h in all.iter_mut() {
                        if let Some(start) = h.running_since {
                            h.finish(Run {
                                at: start,
                                duration_ms: now.saturating_sub(start),
                                outcome: "interrupted".into(),
                                report: None,
                                error: Some(crate::i18n::t("monos.scheduler.app_closed").into()),
                            })?;
                        }
                        if h.enabled
                            && h.next_run_at < now
                            && now - h.next_run_at > habits::GRACE_MS
                        {
                            h.next_run_at = h.schedule.next(now)?;
                        }
                        let key = (id.clone(), h.id.clone());
                        if let Some(retry) = retries.get(&key)
                            && !retry_valid(h, retry)
                        {
                            invalid_here.push(key);
                        }
                    }
                    for (mono_id, habit_id) in retries.keys() {
                        if mono_id == &id && !all.iter().any(|h| &h.id == habit_id) {
                            invalid_here.push((mono_id.clone(), habit_id.clone()));
                        }
                    }
                    let due_retry = |h: &Habit| {
                        retries
                            .get(&(id.clone(), h.id.clone()))
                            .is_some_and(|retry| retry_valid(h, retry))
                    };
                    if let Some(h) = all.iter_mut().find(|h| h.due(now) || due_retry(h)) {
                        let prev_next_run_at = h.next_run_at;
                        let prev_run_requested = h.run_requested;
                        let was_retry = !h.due(now);
                        h.running_since = Some(now);
                        let manual = std::mem::take(&mut h.run_requested);
                        if !was_retry && (!manual || h.next_run_at <= now) {
                            h.next_run_at = h.schedule.next(now)?;
                        }
                        return Ok((
                            Some(ClaimedHabit {
                                habit: h.clone(),
                                claimed_at: now,
                                prev_next_run_at,
                                prev_run_requested,
                                was_retry,
                            }),
                            invalid_here,
                        ));
                    }
                    Ok((None, invalid_here))
                })?;
                lapsed_retries.extend(invalid_here);
                if let Some(claimed) = claimed {
                    return Ok::<_, String>((
                        Some((id, Claimed::Habit(Box::new(claimed)))),
                        checked,
                        lapsed_retries,
                    ));
                }
            }
            for beat in beats {
                let prepared = prepare_heartbeat(&store, &root, &beat, now, fetch_inbox);
                let id = beat.mono.id;
                checked.push((id.clone(), prepared.as_ref().err().cloned()));
                if let Ok(Some(text)) = prepared {
                    return Ok((
                        Some((id, Claimed::Heartbeat(text))),
                        checked,
                        lapsed_retries,
                    ));
                }
            }
            Ok((None, checked, lapsed_retries))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.scheduling = false;
                let result = result.map(|(claimed, checked, lapsed_retries)| {
                    for (id, error) in checked {
                        this.heartbeat_checked(id, error);
                    }
                    let mut retries_changed = false;
                    for key in lapsed_retries {
                        retries_changed |= this.habit_retries.remove(&key).is_some();
                    }
                    if retries_changed {
                        this.persist_habit_retries(cx);
                    }
                    claimed
                });
                if crate::shell::exit::in_progress(cx) {
                    if let Ok(Some((id, Claimed::Habit(claimed)))) = result {
                        let key = (id.clone(), claimed.habit.id.clone());
                        let valid = this.roster.get(&id).is_some()
                            && this.mono_generations.get(&id) == mono_gens_before.get(&id)
                            && this.habit_generations.get(&key) == habit_gens_before.get(&key);
                        this.unclaim_habit(&id, &claimed, valid, cx);
                    }
                    return;
                }
                match result {
                    Ok(Some((id, Claimed::Habit(claimed)))) => {
                        let key = (id.clone(), claimed.habit.id.clone());
                        let still_valid = this.roster.get(&id).is_some()
                            && this.mono_generations.get(&id) == mono_gens_before.get(&id)
                            && this.habit_generations.get(&key) == habit_gens_before.get(&key);
                        if !still_valid {
                            this.unclaim_habit(&id, &claimed, false, cx);
                        } else {
                            this.start_habit(&id, *claimed, cx);
                        }
                    }
                    Ok(Some((id, Claimed::Heartbeat(text)))) => {
                        if this.roster.get(&id).is_some()
                            && this.mono_generations.get(&id) == mono_gens_before.get(&id)
                        {
                            this.start_heartbeat(&id, text, cx);
                        }
                    }
                    Ok(None) => (),
                    Err(e) => {
                        this.error = Some(e);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }
    fn start_habit(&mut self, id: &str, claimed: ClaimedHabit, cx: &mut Context<Self>) {
        if crate::shell::exit::in_progress(cx) {
            self.unclaim_habit(id, &claimed, true, cx);
            return;
        }
        let text = format!(
            "[Scheduled habit: {}]\n{}\n\nDo this scheduled work independently. Return a concise report; if nothing requires attention, reply exactly NOTHING_TO_REPORT. Any session you start belongs to this habit. Do not change the habit unless asked.",
            claimed.habit.name, claimed.habit.instructions
        );
        let key = (id.to_string(), claimed.habit.id.clone());
        let retry_snapshot = self.habit_retries.get(&key).copied();
        let now = now_ms();
        let retries_changed = match self.habit_retries.get_mut(&key) {
            Some(retry) if claimed.was_retry && retry.at.is_some_and(|at| at <= now) => {
                retry.at = None;
                true
            }
            // A scheduled or manual run gets its own full set of retries.
            _ => self.habit_retries.remove(&key).is_some(),
        };
        if retries_changed {
            self.persist_habit_retries(cx);
        }
        let run_id = claimed.habit.id.clone();
        let name = claimed.habit.name.clone();
        let retry = claimed.habit.enabled;
        self.start_run(
            id,
            run_id,
            name,
            text,
            false,
            retry,
            Some(claimed),
            retry_snapshot,
            cx,
        );
    }
    /// Habits whose retry has come due. One that could not be picked up for
    /// hours (the Mac slept) is dropped rather than run out of the blue.
    fn due_habit_retries(
        &mut self,
        now: u64,
        cx: &mut Context<Self>,
    ) -> HashMap<(String, String), HabitRetry> {
        let before = self.habit_retries.len();
        self.habit_retries.retain(|_, retry| {
            retry
                .at
                .is_none_or(|at| now.saturating_sub(at) <= habits::GRACE_MS)
        });
        if self.habit_retries.len() != before {
            self.persist_habit_retries(cx);
        }
        self.habit_retries
            .iter()
            .filter(|(_, retry)| retry.at.is_some_and(|at| at <= now))
            .map(|(key, retry)| (key.clone(), *retry))
            .collect()
    }
    fn finish_habit(&mut self, id: &str, habit: &str, result: Run, cx: &mut Context<Self>) {
        let root = self.root.clone();
        let id = id.to_string();
        let habit = habit.to_string();
        self.file_work(
            id.clone(),
            move || {
                habits::update(&root, &id, |all| {
                    if let Some(h) = all.iter_mut().find(|h| h.id == habit) {
                        h.finish(result.clone())?;
                    }
                    Ok(())
                })
            },
            cx,
        );
    }
    /// A habit session that ended before doing anything is safe to start
    /// again. Tell the user the first time and once the retries run out.
    #[allow(clippy::too_many_arguments)]
    fn habit_start_failed(
        &mut self,
        id: &str,
        habit: &str,
        name: &str,
        error: &str,
        retry: bool,
        failed_at: u64,
        scheduled_next: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        let key = (id.to_string(), habit.to_string());
        let mut state = self.habit_retries.remove(&key).unwrap_or_default();
        let delay = START_RETRY_MS
            .get(state.attempts)
            .copied()
            .filter(|_| retry);
        let first = state.attempts == 0;
        if let Some(delay) = delay {
            state.attempts += 1;
            state.at = Some(now_ms() + delay);
            state.model_error |= is_model_error(error);
            state.failed_at = failed_at;
            state.scheduled_next = scheduled_next;
            self.habit_retries.insert(key, state);
        }
        self.persist_habit_retries(cx);
        if !first && delay.is_some() {
            return;
        }
        let error: String = error
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("未知错误")
            .chars()
            .take(300)
            .collect();
        let next = match delay {
            Some(delay) => format!(
                "将在 {} 分钟后自动重试，最多 {} 次。",
                delay / 60_000,
                START_RETRY_MS.len()
            ),
            None if first => "可在习惯页面手动重新运行。".into(),
            None => format!(
                "已自动重试 {} 次仍未成功，会等到下一次计划时间再运行。请检查此 Mono 的服务商、账户和模型。",
                state.attempts
            ),
        };
        let Some(mono) = self.roster.get_mut(id) else {
            return;
        };
        mono.pending_reports.push(format!(
            "**习惯启动失败**\n\n「{name}」没有启动：{error}\n\n{next}"
        ));
        self.ensure_chat(id, cx);
        self.save(cx);
        self.dispatch(id, cx);
    }
    pub(super) fn start_heartbeat(&mut self, id: &str, text: String, cx: &mut Context<Self>) {
        self.start_run(
            id,
            heartbeat::RUN_ID.into(),
            crate::i18n::t("monos.scheduler.heartbeat").into(),
            text,
            true,
            false,
            None,
            None,
            cx,
        );
    }
    /// Habits and heartbeats run alike: a hidden side session that reports
    /// back into the Mono's chat only when it has something to say.
    #[allow(clippy::too_many_arguments)]
    fn start_run(
        &mut self,
        id: &str,
        run_id: String,
        name: String,
        text: String,
        triage: bool,
        retry: bool,
        claimed: Option<ClaimedHabit>,
        retry_snapshot: Option<HabitRetry>,
        cx: &mut Context<Self>,
    ) {
        if crate::shell::exit::in_progress(cx) {
            if let Some(claimed) = claimed {
                if let Some(retry) = retry_snapshot {
                    self.habit_retries
                        .insert((id.to_string(), claimed.habit.id.clone()), retry);
                    self.persist_habit_retries(cx);
                }
                self.unclaim_habit(id, &claimed, true, cx);
            }
            return;
        }
        let Some(mono) = self.roster.get(id).cloned() else {
            return;
        };
        // The inbox probe may finish after the user disabled this heartbeat.
        if triage && !self.heartbeat_eligible(&mono, cx) {
            return;
        }
        self.active_run = Some(-1);
        self.ensure_chat(id, cx);
        let chat = self.chats.get(id).map(|v| v.read(cx));
        let selection = |view: &Conversation| {
            (
                view.summary.id,
                view.summary.provider.clone(),
                view.settings.account.id.clone(),
                view.mono_model_revision,
            )
        };
        let selected = chat.map(selection);
        // The chat's own selection, never the settings copy beside it: that
        // may still name a model of the provider it was switched away from.
        let live = chat
            .filter(|chat| chat.settings.revision != 0 || !chat.needs_history_restore())
            .map(|chat| {
                let mut settings = chat.settings.clone();
                settings.model = chat.mono_model();
                settings
            });
        let saved = live.is_none().then_some(mono.session_id).flatten();
        let mut inherited = live
            .or_else(|| chat.map(|chat| chat.settings.clone()))
            .unwrap_or_default();
        let mut provider = chat
            .map(|chat| chat.summary.provider.clone())
            .unwrap_or_else(|| "codex".into());
        let chat_cwd = chat
            .map(|chat| chat.summary.cwd.clone())
            .unwrap_or_else(|| std::env::var("HOME").unwrap_or_else(|_| ".".into()));
        let accounts_snapshot = crate::accounts::get(cx).map(|center| {
            let center = center.read(cx);
            (center.book.clone(), center.root.clone())
        });
        let retry_state = self
            .habit_retries
            .get(&(id.to_string(), run_id.clone()))
            .copied();
        let strict = retry_state.is_some_and(|retry| retry.attempts > 0);
        let model_rejected = retry_state.is_some_and(|retry| retry.model_error)
            || claimed
                .as_ref()
                .and_then(|c| c.habit.last_error.as_deref())
                .is_some_and(is_model_error);
        let preferred = self.prefs.default_models.clone();
        let catalog = self.model_catalog;
        let launched = now_ms();
        let title = name.clone();
        let store = self.store.clone();
        let root_for_check = self.root.clone();
        let target = id.to_string();
        let target_for_check = target.clone();
        let mono_gen = self.mono_generations.get(id).copied().unwrap_or(0);
        let habit_gen = self
            .habit_generations
            .get(&(id.to_string(), run_id.clone()))
            .copied()
            .unwrap_or(0);
        let verify_habit = claimed
            .as_ref()
            .map(|c| (c.habit.id.clone(), c.claimed_at, c.prev_run_requested));
        let work = cx.background_executor().spawn(async move {
            let db = locked(&store)?;
            let mut account_project = chat_cwd;
            // A chat that has not loaded yet still has its saved selection.
            if let Some(chat) = saved
                && let Some(summary) = db.mono_session(chat)?
            {
                provider = summary.provider;
                account_project = summary.cwd;
                if let Some(settings) = db.agent_settings(chat)? {
                    inherited = settings;
                }
            }
            if let Some(kind) = Kind::parse(&provider)
                && let Some((book, root)) = &accounts_snapshot
            {
                if inherited.account.id != monocode_core::accounts::DEFAULT
                    && !book.exists(kind, &inherited.account.id)
                {
                    let selected = book.selected(kind, &account_project);
                    inherited.account = monocode_core::accounts::Profile::new(&selected, root);
                } else if inherited.account.id != monocode_core::accounts::DEFAULT
                    && inherited.account.root.is_none()
                {
                    inherited.account =
                        monocode_core::accounts::Profile::new(&inherited.account.id, root);
                }
            }
            // These belong to the chat's own next turn and its history.
            inherited.handoff = None;
            inherited.auto_resume = None;
            inherited.pending_provider_switch = None;
            inherited.turns.clear();
            if !limit_in_force(inherited.usage_limit.as_ref()) {
                inherited.usage_limit = None;
            }
            let cwd = std::env::var("HOME").unwrap_or_else(|_| ".".into());
            drop(db);
            if !triage || inherited.usage_limit.is_none() {
                // The catalog is cached for a few minutes; a miss keeps the Mono's model.
                let models = Kind::parse(&provider)
                    .and_then(|kind| catalog(kind, &inherited.account).ok())
                    .unwrap_or_default();
                repair_model(
                    &mut inherited,
                    &provider,
                    preferred.get(&provider).map(String::as_str),
                    &models,
                    strict,
                    model_rejected,
                );
                if triage
                    && let Some((model, effort)) =
                        heartbeat::model(&provider, inherited.model.as_deref(), &models)
                {
                    inherited.model = Some(model);
                    inherited.effort = effort;
                    inherited.model_settings.clear();
                    inherited.fast = false;
                    inherited.service_tier = None;
                }
            }
            if let Some((habit_id, claimed_at, manual)) = verify_habit {
                let still_valid = habits::load(&root_for_check, &target_for_check)?
                    .into_iter()
                    .any(|h| {
                        h.id == habit_id
                            && h.running_since == Some(claimed_at)
                            && (manual || h.enabled)
                    });
                if !still_valid {
                    return Ok(None);
                }
            }
            // No hidden row is created until all fallible reads have finished.
            let mut db = locked(&store)?;
            let mut s = db.create(&provider, &cwd)?;
            s.title = format!("{} · {}", mono.label(), title);
            if let Err(error) = db.title(s.id, &s.title) {
                db.delete(s.id)?;
                return Err(error);
            }
            Ok::<_, String>(Some((s, mono, inherited)))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                // Invalidation wins even over a simultaneous quit or read
                // error: never restore a paused manual request or its retry.
                let valid = this.roster.get(&target).is_some()
                    && this.mono_generations.get(&target).copied().unwrap_or(0) == mono_gen
                    && (triage
                        || this
                            .habit_generations
                            .get(&(target.clone(), run_id.clone()))
                            .copied()
                            .unwrap_or(0)
                            == habit_gen);
                let changed = selected.is_some()
                    && this.chats.get(&target).map(|v| selection(v.read(cx))) != selected;
                if !valid || changed || crate::shell::exit::in_progress(cx) {
                    this.active_run = None;
                    if let Ok(Some((summary, _, _))) = result {
                        this.discard_session(&target, summary.id, cx);
                    }
                    if let Some(claimed) = claimed {
                        if valid && let Some(retry) = retry_snapshot {
                            this.habit_retries
                                .insert((target.clone(), claimed.habit.id.clone()), retry);
                            this.persist_habit_retries(cx);
                        }
                        this.unclaim_habit(&target, &claimed, valid, cx);
                    }
                    this.changed(cx);
                    return;
                }
                match result {
                    Ok(None) => {
                        this.active_run = None;
                        if let Some(claimed) = claimed {
                            this.unclaim_habit(&target, &claimed, false, cx);
                        }
                    }
                    Err(e) => {
                        this.active_run = None;
                        if !triage {
                            let scheduled_next = claimed.as_ref().map(|c| c.habit.next_run_at);
                            let failed = Run {
                                at: launched,
                                duration_ms: now_ms().saturating_sub(launched),
                                outcome: "failed".into(),
                                report: None,
                                error: Some(e.clone()),
                            };
                            this.finish_habit(&target, &run_id, failed, cx);
                            this.habit_start_failed(
                                &target,
                                &run_id,
                                &name,
                                &e,
                                retry,
                                launched,
                                scheduled_next,
                                cx,
                            );
                        }
                        this.error = Some(e);
                    }
                    Ok(Some((summary, mono, mut settings))) => {
                        let session = summary.id;
                        if triage
                            && !this.roster.get(&target).is_some_and(|current| {
                                this.heartbeat_eligible(current, cx)
                                    && current.session_id == mono.session_id
                            })
                        {
                            this.active_run = None;
                            this.discard_session(&target, session, cx);
                            if let Some(claimed) = claimed {
                                this.unclaim_habit(&target, &claimed, false, cx);
                            }
                            this.changed(cx);
                            return;
                        }
                        // An active chat may hit its quota during discovery.
                        // The hidden session must not dispatch on an old snapshot.
                        if let Some(chat) = this.chats.get(&target)
                            && let Some(limit) = chat.read(cx).settings.usage_limit.clone()
                            && limit_in_force(Some(&limit))
                        {
                            settings.usage_limit = Some(limit);
                        }
                        let view = cx.new(|cx| Conversation::new(summary, this.store.clone(), cx));
                        let root = this.root.clone();
                        let env = this
                            .bridge
                            .as_ref()
                            .map(|b| b.environment(session))
                            .unwrap_or_default();
                        if !triage {
                            settings.access = AccessMode::FullAccess;
                        }
                        settings.internal_message = true;
                        settings.mono = None;
                        settings.environment.clear();
                        view.update(cx, |v, cx| {
                            v.install_transfer(settings, None, cx);
                            v.configure_mono(mono, root, env, cx);
                        });
                        let changed = cx
                            .subscribe(&view, move |this, _, _: &SessionChanged, cx| {
                                this.habit_changed(session, cx)
                            });
                        let message = Message {
                            sent_at: Some(monocode_core::time::now_ms()),
                            id: mono::new_id(),
                            text,
                            internal: true,
                            error: None,
                            attachments: Vec::new(),
                        };
                        if !this.dispatch_habit_view(&view, &message, cx) {
                            drop(changed);
                            this.active_run = None;
                            this.discard_session(&target, session, cx);
                            let reason = view.read(cx).mono_dispatch_error();
                            if triage {
                                this.heartbeat_checked(target, Some(reason));
                            } else {
                                let scheduled_next = claimed.as_ref().map(|c| c.habit.next_run_at);
                                let failed = Run {
                                    at: launched,
                                    duration_ms: now_ms().saturating_sub(launched),
                                    outcome: "failed".into(),
                                    report: None,
                                    error: Some(reason.clone()),
                                };
                                this.finish_habit(&target, &run_id, failed, cx);
                                this.habit_start_failed(
                                    &target,
                                    &run_id,
                                    &name,
                                    &reason,
                                    retry,
                                    launched,
                                    scheduled_next,
                                    cx,
                                );
                            }
                            this.changed(cx);
                            return;
                        }
                        this.running.insert(
                            session,
                            RunningHabit {
                                _session_changed: changed,
                                mono: target.clone(),
                                habit: run_id,
                                name,
                                retry,
                                scheduled_next: claimed.as_ref().map(|c| c.habit.next_run_at),
                                view: view.clone(),
                                started: now_ms(),
                                launched: now_ms(),
                                failure: None,
                                waiting_since: None,
                                cards: Vec::new(),
                                mailbox: Vec::new(),
                            },
                        );
                        this.active_run = Some(session);
                        this.roster.hidden_sessions.push(session);
                        if let Some(m) = this.roster.get_mut(&target) {
                            m.habit_sessions.push(session);
                        }
                        this.save(cx);
                    }
                }
                this.changed(cx);
            });
        })
        .detach();
    }
    fn dispatch_habit_view(
        &self,
        view: &Entity<Conversation>,
        message: &Message,
        cx: &mut Context<Self>,
    ) -> bool {
        #[cfg(test)]
        {
            let dispatch = self.habit_dispatch;
            view.update(cx, |v, cx| dispatch(v, message, cx))
        }
        #[cfg(not(test))]
        {
            view.update(cx, |v, cx| v.mono_dispatch(message, cx))
        }
    }
    pub(super) fn habit_changed(&mut self, session: i64, cx: &mut Context<Self>) {
        cx.emit(NotificationChanged);
        let Some(run) = self.running.get(&session) else {
            return;
        };
        if run.view.read(cx).busy {
            self.changed(cx);
            return;
        }
        if crate::shell::exit::in_progress(cx)
            && let Some(run) = self.running.get_mut(&session)
        {
            // Stop must not be followed by a new provider call while the
            // coordinator is waiting for the last habit receipt.
            run.mailbox.clear();
        }
        if let Some(text) = self.running.get_mut(&session).and_then(|r| {
            if r.mailbox.is_empty() {
                None
            } else {
                Some(r.mailbox.remove(0))
            }
        }) {
            let view = self.running[&session].view.clone();
            let message = Message {
                id: mono::new_id(),
                text,
                sent_at: Some(monocode_core::time::now_ms()),
                internal: true,
                error: None,
                attachments: Vec::new(),
            };
            if self.dispatch_habit_view(&view, &message, cx) {
                return;
            }
            if let Some(run) = self.running.get_mut(&session)
                && run.failure.is_none()
            {
                run.failure = Some(view.read(cx).mono_dispatch_error());
            }
        }
        if self
            .roster
            .monos
            .iter()
            .flat_map(|m| m.launches.iter())
            .any(|l| {
                (l.origin_turn >> 32) as i64 == session
                    && l.notify_on_complete
                    && !l.completed
                    && !l.dismissed
            })
        {
            self.changed(cx);
            return;
        }
        let run = self.running.remove(&session).unwrap();
        self.active_run = None;
        let completion = {
            let view = run.view.read(cx);
            NotificationFinished {
                summary: view.summary.clone(),
                body: view.notification_reply_body(cx),
                habit: true,
                was_cancelled: view.notification_was_cancelled(),
            }
        };
        cx.emit(completion);
        let (mut ok, mut text) = run.view.read(cx).external_outcome(cx);
        if let Some(error) = run.failure {
            ok = false;
            text = error;
        }
        let report = ok
            .then(|| {
                habits::report(&monocode_core::response::final_prose(
                    run.view.read(cx).mono_rows(cx),
                ))
            })
            .flatten();
        // Anything the agent said or did makes a second run a repeat, not a
        // retry. A run the user stopped was not a failure to start.
        let never_started = {
            let view = run.view.read(cx);
            !ok && !view.notification_was_cancelled()
                && !view.mono_rows(cx).iter().any(|row| {
                    matches!(
                        row.role.as_str(),
                        "assistant" | "reasoning" | "tool" | "mono-card"
                    )
                })
        };
        let root = self.root.clone();
        let id = run.mono.clone();
        let habit = run.habit.clone();
        let at = run.launched;
        let duration = now_ms().saturating_sub(at);
        let error = (!ok).then_some(text);
        let stored = report.clone();
        let result = Run {
            at,
            duration_ms: duration,
            outcome: if ok {
                if report.is_some() { "posted" } else { "quiet" }
            } else {
                "failed"
            }
            .into(),
            report: stored,
            error,
        };
        let beat = habit == heartbeat::RUN_ID;
        if beat {
            let remembered = report.clone();
            let quiet = ok && report.is_none();
            self.file_work(
                id.clone(),
                move || {
                    heartbeat::update(&root, &id, |state| {
                        if let Some(report) = &remembered {
                            state.remember(report);
                            state.quiet_streak = 0;
                        } else if quiet {
                            state.quiet_streak = state.quiet_streak.saturating_add(1);
                        }
                    })
                },
                cx,
            );
            if ok && report.is_none() && run.cards.is_empty() {
                self.discard_quiet_heartbeat(&run.mono, session, cx);
            }
        } else {
            let reason = result.error.clone().unwrap_or_default();
            self.finish_habit(&id, &habit, result, cx);
            if never_started {
                self.habit_start_failed(
                    &id,
                    &habit,
                    &run.name,
                    &reason,
                    run.retry,
                    at,
                    run.scheduled_next,
                    cx,
                );
            } else if self.habit_retries.remove(&(id, habit)).is_some() {
                self.persist_habit_retries(cx);
            }
        }
        if let Some(report) = report {
            if let Some(m) = self.roster.get_mut(&run.mono) {
                m.pending_reports.push(if beat {
                    report
                } else {
                    crate::i18n::tf("monos.scheduler.habit_report", &[("report", &report)])
                });
                for card in &run.cards {
                    m.pending_reports.push(format!("mono-card:{card}"));
                }
            }
            self.ensure_chat(&run.mono, cx);
            self.save(cx);
            self.dispatch(&run.mono, cx);
        }
        self.changed(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn heartbeat_seeds_waits_for_quiet_then_raises_a_left_session_once() {
        let dir = std::env::temp_dir().join(format!("mono-heartbeat-{}", mono::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let project = dir.to_string_lossy().to_string();
        let store: Database = std::sync::Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open(&dir.join("native.sqlite")).unwrap(),
        ));
        let root = dir.join("monos");
        let (chat, left) = {
            let mut db = locked(&store).unwrap();
            let chat = db.create("codex", &project).unwrap();
            let left = db.create("codex", &project).unwrap();
            db.title(left.id, "Hermes effort").unwrap();
            let mut t = monocode_core::transcript::Transcript::default();
            t.begin("user");
            t.append("lets do option B");
            t.begin("assistant");
            t.append("Plan ready. Want me to start?");
            db.write_rows(left.id, 0, &t.rows).unwrap();
            (chat.id, left.id)
        };
        let beat = HeartbeatCandidate {
            mono: Mono {
                session_id: Some(chat),
                heartbeat_minutes: heartbeat::ENABLED_MINUTES,
                projects: vec![project.clone()],
                ..Default::default()
            },
            skip: HashSet::from([chat]),
            incomplete: false,
        };
        let no_inbox: fn(&Database, &Mono) -> Inbox = |_, _| Default::default();
        let t = now_ms();
        let min = 60_000;
        let prepare = |at| prepare_heartbeat(&store, &root, &beat, at, no_inbox).unwrap();
        assert_eq!(prepare(t), None, "the first sight only seeds the cursor");
        assert_eq!(prepare(t + 10 * min), None, "not quiet for long enough");
        let text =
            prepare(t + 2 * heartbeat::IDLE_MS).expect("a left session is worth a heartbeat");
        assert!(text.contains(&format!("\"Hermes effort\" (sessionId {left})")));
        assert!(text.contains("lets do option B"));
        assert!(text.contains("Want me to start?"));
        assert_eq!(
            prepare(t + 2 * heartbeat::IDLE_MS + 31 * min),
            None,
            "nothing new and no standing instructions costs no model call"
        );
        assert_eq!(
            heartbeat::load(&root, &beat.mono.id).unwrap().last_run_at,
            t + 2 * heartbeat::IDLE_MS + 31 * min
        );

        // A provider that cannot be read now may still hold something from
        // this window, so the cursor waits for it, but not for ever.
        let offline: fn(&Database, &Mono) -> Inbox =
            |_, _| (Vec::new(), Some("github: offline".into()));
        let later = t + 2 * heartbeat::IDLE_MS + 120 * min;
        let missed = prepare_heartbeat(&store, &root, &beat, later, offline);
        assert_eq!(missed, Err("github: offline".into()));
        assert_eq!(
            heartbeat::load(&root, &beat.mono.id).unwrap().last_run_at,
            t + 2 * heartbeat::IDLE_MS + 31 * min
        );
        let beat = HeartbeatCandidate {
            incomplete: true,
            ..beat
        };
        prepare_heartbeat(&store, &root, &beat, later, offline).unwrap();
        assert_eq!(
            heartbeat::load(&root, &beat.mono.id).unwrap().last_run_at,
            later
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn habits_list_groups_today_with_running_first_and_paused_last() {
        let at = |day, hour| {
            chrono::Local
                .with_ymd_and_hms(2026, 10, day, hour, 0, 0)
                .single()
                .unwrap()
                .timestamp_millis() as u64
        };
        let now = at(12, 12);
        let make = |name: &str, next_run_at| {
            let mut h = Habit::new(
                name.into(),
                "Check updates".into(),
                Schedule::default(),
                now,
            )
            .unwrap();
            h.id = name.into();
            h.next_run_at = next_run_at;
            h
        };
        let mut morning = make("Morning", at(13, 9));
        morning.last_run_at = Some(at(12, 8));
        let mut paused = make("Paused", at(13, 7));
        paused.enabled = false;
        let mut starting = make("Starting", at(13, 9));
        starting.run_requested = true;
        let habits = [
            make("Weekly", at(16, 9)),
            make("Evening", at(12, 18)),
            morning,
            paused,
            starting,
            make("Running", at(13, 9)),
        ];
        assert_eq!(
            grouped_habits(&habits, now, |h| (h.id == "Running").then_some(at(12, 11))),
            [vec![5, 4, 1], vec![2], vec![0, 3]]
        );
    }

    #[test]
    fn a_habit_that_ran_and_is_due_again_today_is_only_upcoming() {
        let now = chrono::Local
            .with_ymd_and_hms(2026, 10, 12, 12, 0, 0)
            .single()
            .unwrap()
            .timestamp_millis() as u64;
        let mut h = Habit::new(
            "Hourly".into(),
            "Check builds".into(),
            Schedule {
                schedule_kind: "hourly".into(),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        h.last_run_at = Some(now - 60_000);
        assert_eq!(
            grouped_habits(&[h], now, |_| None),
            [vec![0], vec![], vec![]]
        );
        assert_eq!(duration(72_000), "1分钟12秒");
        assert_eq!(duration(60_000), "1分钟");
    }

    fn offered(id: &str, default: bool) -> monocode_core::catalog::Model {
        monocode_core::catalog::Model {
            id: id.into(),
            name: id.into(),
            alias_target: None,
            efforts: vec!["low".into(), "high".into()],
            default_effort: Some("high".into()),
            fast: false,
            thinking: false,
            default,
            tiers: Vec::new(),
            controls: Vec::new(),
        }
    }

    #[test]
    fn only_a_model_its_provider_does_not_offer_is_replaced() {
        let models = [offered("sonnet", true), offered("opus", false)];
        let old = Settings {
            model: Some("deepseek-account--deepseek-flash".into()),
            effort: Some("turbo".into()),
            fast: true,
            service_tier: Some("priority".into()),
            thinking: Some(true),
            model_settings: [("context".into(), "1m".into())].into(),
            ..Default::default()
        };
        // The user's model for this provider, then the provider's default.
        for (preferred, expected) in [
            (Some("opus"), "opus"),
            (Some("retired"), "sonnet"),
            (None, "sonnet"),
        ] {
            let mut settings = old.clone();
            repair_model(&mut settings, "claude", preferred, &models, false, false);
            assert_eq!(settings.model.as_deref(), Some(expected));
            assert_eq!(settings.effort.as_deref(), Some("high"));
            assert!(!settings.fast && settings.thinking.is_none());
            assert!(settings.service_tier.is_none() && settings.model_settings.is_empty());
        }
        // Nothing marked as default: leave the choice to the provider.
        let mut settings = old.clone();
        repair_model(
            &mut settings,
            "claude",
            None,
            &[offered("opus", false)],
            false,
            false,
        );
        assert_eq!((settings.model, settings.effort), (None, None));

        // Offered, unlisted but plausible, unset or unverifiable: untouched.
        for (model, models) in [
            (Some("opus[1m]"), &models[..]),
            (Some("claude-opus-4-6"), &models[..]),
            (None, &models[..]),
            (Some("deepseek-flash"), &models[..0]),
        ] {
            let before = Settings {
                model: model.map(Into::into),
                ..old.clone()
            };
            let mut settings = before.clone();
            repair_model(&mut settings, "claude", None, models, false, false);
            assert_eq!(settings.model, before.model);
            assert_eq!(settings.effort, before.effort);
            assert_eq!(settings.service_tier, before.service_tier);
        }
        // An unlisted id that already failed to start loses the benefit of doubt.
        let mut settings = Settings {
            model: Some("claude-opus-4-6".into()),
            ..Default::default()
        };
        repair_model(&mut settings, "claude", None, &models, true, false);
        assert_eq!(settings.model.as_deref(), Some("sonnet"));

        // With an empty/failing catalog, known cross-provider ids are cleared immediately
        // and ambiguous ids are cleared on a model_not_found retry.
        let mut foreign = old.clone();
        repair_model(&mut foreign, "claude", None, &[], false, false);
        assert!(foreign.model.is_none() && foreign.effort.is_none());
        assert!(!foreign.fast && foreign.thinking.is_none());
        assert!(foreign.service_tier.is_none() && foreign.model_settings.is_empty());

        let mut retried = Settings {
            model: Some("deepseek-flash".into()),
            ..old
        };
        repair_model(&mut retried, "claude", None, &[], true, true);
        assert!(retried.model.is_none() && retried.effort.is_none());
        assert!(!retried.fast && retried.thinking.is_none());
        assert!(retried.service_tier.is_none() && retried.model_settings.is_empty());
    }

    /// A window hosting only the Mono runtime, with one Mono and its chat.
    fn manager(cx: &mut gpui::TestAppContext) -> (gpui::WindowHandle<Monos>, String) {
        let dir = std::env::temp_dir().join(format!("mono-habit-start-{}", mono::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let project = dir.to_string_lossy().to_string();
        let store: Database = std::sync::Arc::new(std::sync::Mutex::new(
            monocode_core::store::Store::open(&dir.join("native.sqlite")).unwrap(),
        ));
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    Monos::new(
                        store,
                        WeakEntity::new_invalid(),
                        Default::default(),
                        None,
                        AnchorSlot::default(),
                        cx,
                    )
                })
            })
            .unwrap()
        });
        window
            .update(cx, |m, window, cx| {
                m.create(vec![project.clone()], window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        let id = window
            .update(cx, |m, _, _| m.current().unwrap().id.clone())
            .unwrap();
        (window, id)
    }

    fn claude_catalog(
        kind: Kind,
        _: &monocode_core::accounts::Profile,
    ) -> Result<Vec<monocode_core::catalog::Model>, String> {
        assert_eq!(kind, Kind::Claude, "the habit follows the chat's provider");
        Ok(vec![offered("sonnet", true), offered("opus", false)])
    }

    /// Saves a habit due now and keeps its session from reaching a provider.
    fn due_habit(m: &mut Monos, id: &str) -> Habit {
        let mut habit = Habit::new(
            "Digest".into(),
            "Check".into(),
            Schedule::default(),
            now_ms(),
        )
        .unwrap();
        habit.run_requested = true;
        habits::update(&m.root, id, |all| {
            all.push(habit.clone());
            Ok(())
        })
        .unwrap();
        habit
    }

    #[gpui::test]
    fn a_habit_follows_the_chat_to_its_new_provider(cx: &mut gpui::TestAppContext) {
        for (chosen, expected) in [
            (Some("opus"), Some("opus")),
            (Some("deepseek-account--deepseek-flash"), Some("sonnet")),
            (None, None),
        ] {
            let (window, id) = manager(cx);
            window
                .update(cx, |m, _, cx| {
                    m.model_catalog = claude_catalog;
                    m.habit_dispatch = |_, _, _| true;
                    m.chats[&id].update(cx, |chat, cx| {
                        chat.test_usage_model(Kind::Claude, chosen.unwrap_or_default(), cx);
                        if chosen.is_none() {
                            chat.install_transfer(Settings::default(), None, cx);
                        }
                        // What the pick leaves behind: the old provider's model
                        // and a handoff meant only for the chat's next turn.
                        chat.settings.model = Some("deepseek-account--deepseek-flash".into());
                        chat.settings.handoff = Some(monocode_core::agent::Handoff {
                            from: "devin".into(),
                            brief: "secret chat history".into(),
                        });
                    });
                    due_habit(m, &id);
                    m.check_habits(cx);
                })
                .unwrap();
            cx.run_until_parked();
            window
                .update(cx, |m, _, cx| {
                    let run = &m.running[&m.active_run.expect("the habit got a session")];
                    let view = run.view.read(cx);
                    assert_eq!(view.summary.provider, "claude");
                    assert_eq!(view.mono_model().as_deref(), expected);
                    assert!(view.settings.handoff.is_none());
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn a_habit_that_cannot_start_is_reported_and_retried_a_limited_number_of_times(
        cx: &mut gpui::TestAppContext,
    ) {
        let (window, id) = manager(cx);
        let habit = window
            .update(cx, |m, _, _| {
                m.habit_dispatch = |_, _, _| true;
                due_habit(m, &id)
            })
            .unwrap();
        let key = (id.clone(), habit.id.clone());
        let notices = |m: &Monos, cx: &App| {
            let posted = m.chats[&id]
                .read(cx)
                .mono_rows(cx)
                .iter()
                .filter(|row| row.text.contains("习惯启动失败"))
                .count();
            posted
                + m.roster
                    .get(&id)
                    .unwrap()
                    .pending_reports
                    .iter()
                    .filter(|report| report.contains("习惯启动失败"))
                    .count()
        };
        for attempt in 0..=START_RETRY_MS.len() {
            window.update(cx, |m, _, cx| m.check_habits(cx)).unwrap();
            cx.run_until_parked();
            window
                .update(cx, |m, _, cx| {
                    let session = m.active_run.expect("the habit starts again");
                    m.running.get_mut(&session).unwrap().failure = Some("model_not_found".into());
                    m.habit_changed(session, cx);
                })
                .unwrap();
            cx.run_until_parked();
            window
                .update(cx, |m, _, cx| {
                    let saved = habits::load(&m.root, &id).unwrap().remove(0);
                    assert_eq!(saved.runs.len(), attempt + 1);
                    assert_eq!(saved.last_error.as_deref(), Some("model_not_found"));
                    assert!(saved.next_run_at > now_ms(), "the schedule is untouched");
                    let last = attempt == START_RETRY_MS.len();
                    assert_eq!(notices(m, cx), if last { 2 } else { 1 });
                    // Not before its delay has passed.
                    m.check_habits(cx);
                    match m.habit_retries.get_mut(&key) {
                        Some(retry) => {
                            assert!(!last && retry.at.unwrap() > now_ms());
                            retry.at = Some(now_ms());
                        }
                        None => assert!(last, "attempt {attempt} must be retried"),
                    }
                })
                .unwrap();
            cx.run_until_parked();
            window
                .update(cx, |m, _, _| assert!(m.active_run.is_none()))
                .unwrap();
        }
        window.update(cx, |m, _, cx| m.check_habits(cx)).unwrap();
        cx.run_until_parked();
        window
            .update(cx, |m, _, _| {
                assert!(m.active_run.is_none(), "the retries are used up")
            })
            .unwrap();
    }

    #[gpui::test]
    fn exit_waits_for_habit_finish_without_dispatching_mailbox(cx: &mut gpui::TestAppContext) {
        let (window, id) = manager(cx);
        window
            .update(cx, |m, _, cx| {
                m.habit_dispatch = |_, _, _| true;
                due_habit(m, &id);
                m.check_habits(cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |m, _, cx| {
                let session = m.active_run.unwrap();
                m.running
                    .get_mut(&session)
                    .unwrap()
                    .mailbox
                    .push("late".into());
                m.habit_dispatch = |_, _, _| panic!("mailbox after exit");
                crate::shell::exit::request(crate::shell::exit::Exit::Quit, cx);
                m.habit_changed(session, cx);
                assert!(m.active_run.is_none() && m.pending_habit_writes > 0 && m.saving());
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |m, _, _| {
                assert_eq!(m.pending_habit_writes, 0);
                assert!(
                    habits::load(&m.root, &id).unwrap()[0]
                        .running_since
                        .is_none()
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn exit_during_habit_claim_unclaims_and_preserves_due_schedule(cx: &mut gpui::TestAppContext) {
        let (window, id) = manager(cx);
        let due_at = now_ms().saturating_sub(10_000);
        let chat_session = window
            .update(cx, |m, _, cx| {
                m.habit_dispatch = |_, _, _| panic!("habit must not dispatch during exit");
                let mut habit = Habit::new(
                    "Exit claim".into(),
                    "Check".into(),
                    Schedule::default(),
                    now_ms(),
                )
                .unwrap();
                habit.next_run_at = due_at;
                habits::update(&m.root, &id, |all| {
                    all.push(habit.clone());
                    Ok(())
                })
                .unwrap();
                m.check_habits(cx);
                assert!(m.scheduling);
                assert!(m.saving());
                m.roster.get(&id).unwrap().session_id.unwrap()
            })
            .unwrap();
        cx.update(|cx| crate::shell::exit::request(crate::shell::exit::Exit::Quit, cx));
        cx.run_until_parked();
        window
            .update(cx, |m, _, _| {
                assert!(!m.scheduling);
                assert!(m.active_run.is_none());
                assert!(m.running.is_empty());
                assert!(!m.saving());
                assert!(m.roster.get(&id).unwrap().habit_sessions.is_empty());
                let saved = habits::load(&m.root, &id).unwrap().remove(0);
                assert!(saved.running_since.is_none());
                assert_eq!(saved.next_run_at, due_at);
                assert!(saved.runs.is_empty());
                let sessions = locked(&m.store).unwrap().sessions().unwrap();
                assert!(sessions.iter().all(|s| s.id == chat_session));
            })
            .unwrap();
    }

    #[gpui::test]
    fn exit_during_habit_startup_discards_session_and_unclaims_without_dispatch(
        cx: &mut gpui::TestAppContext,
    ) {
        let (window, id) = manager(cx);
        let due_at = now_ms().saturating_sub(10_000);
        let claimed_at = now_ms();
        let chat_session = window
            .update(cx, |m, _, cx| {
                m.habit_dispatch = |_, _, _| panic!("habit must not dispatch during exit");
                let mut habit = Habit::new(
                    "Exit startup".into(),
                    "Check".into(),
                    Schedule::default(),
                    now_ms(),
                )
                .unwrap();
                let next_after = habit.next_run_at;
                habit.running_since = Some(claimed_at);
                habits::update(&m.root, &id, |all| {
                    all.push(habit.clone());
                    Ok(())
                })
                .unwrap();
                let claimed = ClaimedHabit {
                    habit,
                    claimed_at,
                    prev_next_run_at: due_at,
                    prev_run_requested: false,
                    was_retry: false,
                };
                assert_eq!(claimed.habit.next_run_at, next_after);
                m.start_habit(&id, claimed, cx);
                assert_eq!(m.active_run, Some(-1));
                assert!(m.saving());
                m.roster.get(&id).unwrap().session_id.unwrap()
            })
            .unwrap();
        cx.update(|cx| crate::shell::exit::request(crate::shell::exit::Exit::Quit, cx));
        cx.run_until_parked();
        window
            .update(cx, |m, _, _| {
                assert!(m.active_run.is_none());
                assert!(m.running.is_empty());
                assert!(!m.saving());
                assert!(m.roster.get(&id).unwrap().habit_sessions.is_empty());
                let saved = habits::load(&m.root, &id).unwrap().remove(0);
                assert!(saved.running_since.is_none());
                assert_eq!(saved.next_run_at, due_at);
                assert!(saved.runs.is_empty());
                let sessions = locked(&m.store).unwrap().sessions().unwrap();
                assert!(sessions.iter().all(|s| s.id == chat_session));
            })
            .unwrap();
    }

    #[gpui::test]
    fn provider_change_during_catalog_lookup_returns_the_claim(cx: &mut gpui::TestAppContext) {
        let (window, id) = manager(cx);
        window
            .update(cx, |m, _, cx| {
                let mut habit = due_habit(m, &id);
                let claimed_at = now_ms();
                let prev_next_run_at = habit.next_run_at;
                habit.running_since = Some(claimed_at);
                habit.run_requested = false;
                habits::update(&m.root, &id, |all| {
                    all[0] = habit.clone();
                    Ok(())
                })
                .unwrap();
                m.habit_dispatch = |_, _, _| panic!("stale provider dispatched");
                m.start_habit(
                    &id,
                    ClaimedHabit {
                        habit,
                        claimed_at,
                        prev_next_run_at,
                        prev_run_requested: true,
                        was_retry: false,
                    },
                    cx,
                );
                m.chats[&id].update(cx, |chat, cx| {
                    chat.mono_config(Kind::Claude, None, Default::default(), cx)
                        .unwrap();
                });
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |m, _, _| {
                let saved = habits::load(&m.root, &id).unwrap().remove(0);
                assert!(saved.run_requested && saved.running_since.is_none());
                assert!(m.active_run.is_none() && m.running.is_empty());
            })
            .unwrap();
    }

    #[gpui::test]
    fn provider_switch_in_mono_settings_reselects_account_and_allows_habit_launch(
        cx: &mut gpui::TestAppContext,
    ) {
        let (window, id) = manager(cx);
        let (store, chat_cwd) = window
            .update(cx, |m, _, cx| {
                (m.store.clone(), m.chats[&id].read(cx).summary.cwd.clone())
            })
            .unwrap();
        let (codex_work, claude_work) = cx.update(|cx| {
            crate::accounts::install(store.clone(), cx);
            crate::accounts::get(cx).unwrap().update(cx, |center, _| {
                let codex = center.book.add(Kind::Codex, "Work Codex").unwrap();
                let claude = center.book.add(Kind::Claude, "Work Claude").unwrap();
                center
                    .book
                    .select(Kind::Claude, &chat_cwd, &claude.id)
                    .unwrap();
                (codex, claude)
            })
        });

        // Switch provider from Codex (with a Codex-only account) to Claude via Mono settings.
        let chat_session = window
            .update(cx, |m, _, cx| {
                let codex_profile = crate::accounts::get(cx)
                    .unwrap()
                    .read(cx)
                    .profile(&codex_work.id);
                m.chats[&id].update(cx, |chat, cx| {
                    chat.summary.provider = Kind::Codex.id().into();
                    chat.settings.account = codex_profile;
                    chat.settings.fast = true;
                    chat.settings.service_tier = Some("priority".into());
                    chat.settings.thinking = Some(true);
                    chat.mono_config(Kind::Claude, Some("sonnet".into()), Default::default(), cx)
                        .unwrap();
                });
                m.roster.get(&id).unwrap().session_id.unwrap()
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |m, _, cx| {
                let chat = m.chats[&id].read(cx);
                assert_eq!(chat.summary.provider, Kind::Claude.id());
                assert_eq!(chat.settings.account.id, claude_work.id);
                assert_eq!(chat.mono_model().as_deref(), Some("sonnet"));
                assert!(!chat.settings.fast);
                assert!(chat.settings.service_tier.is_none());
                assert!(chat.settings.thinking.is_none());
                let persisted = locked(&m.store)
                    .unwrap()
                    .agent_settings(chat_session)
                    .unwrap()
                    .unwrap();
                assert_eq!(persisted.account.id, claude_work.id);

                // A habit launched after switching receives the Claude account (not Codex's).
                m.model_catalog = |kind, profile| {
                    assert_eq!(kind, Kind::Claude);
                    assert_ne!(profile.id, monocode_core::accounts::DEFAULT);
                    Ok(vec![offered("sonnet", true), offered("opus", false)])
                };
                m.habit_dispatch = |view, _, cx| {
                    let center = crate::accounts::get(cx).unwrap();
                    assert!(
                        center
                            .read(cx)
                            .book
                            .exists(Kind::Claude, &view.settings.account.id),
                        "dispatched habit must hold a valid Claude account"
                    );
                    true
                };
                due_habit(m, &id);
                m.check_habits(cx);
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |m, _, cx| {
                let session = m.active_run.expect("habit dispatched with valid account");
                let view = m.running[&session].view.read(cx);
                assert_eq!(view.summary.provider, Kind::Claude.id());
                assert_eq!(view.settings.account.id, claude_work.id);
                assert_eq!(view.mono_model().as_deref(), Some("sonnet"));
            })
            .unwrap();

        // Also verify real mono_dispatch rejects a stale foreign account and accepts the reselected one.
        let (window2, id2) = manager(cx);
        window2
            .update(cx, |m, _, cx| {
                let foreign = crate::accounts::get(cx)
                    .unwrap()
                    .read(cx)
                    .profile(&claude_work.id);
                m.chats[&id2].update(cx, |chat, cx| {
                    chat.summary.provider = "fixture".into();
                    chat.settings.account = foreign;
                    let msg = Message {
                        id: "stale-account-check".into(),
                        text: "ping".into(),
                        sent_at: Some(now_ms()),
                        internal: true,
                        error: None,
                        attachments: Vec::new(),
                    };
                    assert!(
                        !chat.mono_dispatch(&msg, cx),
                        "a foreign account id must be rejected by real mono_dispatch"
                    );
                    assert!(!chat.busy);
                    chat.mono_config(Kind::Codex, Some("gpt-5".into()), Default::default(), cx)
                        .unwrap();
                    assert_eq!(chat.settings.account.id, monocode_core::accounts::DEFAULT);
                    chat.summary.provider = "fixture".into();
                    let msg2 = Message {
                        id: "valid-account-check".into(),
                        ..msg
                    };
                    assert!(
                        chat.mono_dispatch(&msg2, cx),
                        "after provider switch reselects account, real mono_dispatch starts"
                    );
                    assert!(chat.busy);
                });
            })
            .unwrap();
    }

    #[gpui::test]
    fn provider_switch_clears_stale_usage_limit_so_habit_dispatches(cx: &mut gpui::TestAppContext) {
        let (window, id) = manager(cx);
        let chat_session = window
            .update(cx, |m, _, cx| {
                m.chats[&id].update(cx, |chat, cx| {
                    chat.summary.provider = Kind::Codex.id().into();
                    chat.settings.usage_limit = Some(monocode_core::usage::Limit {
                        resets_at: Some(monocode_core::usage::now_ms() + 3_600_000),
                        resume_at_reset: true,
                    });
                    chat.mono_config(Kind::Claude, Some("sonnet".into()), Default::default(), cx)
                        .unwrap();
                });
                m.roster.get(&id).unwrap().session_id.unwrap()
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |m, _, cx| {
                let chat = m.chats[&id].read(cx);
                assert!(chat.settings.usage_limit.is_none());
                let persisted = locked(&m.store)
                    .unwrap()
                    .agent_settings(chat_session)
                    .unwrap()
                    .unwrap();
                assert!(persisted.usage_limit.is_none());

                // Run a due habit through real mono_dispatch after switching to Claude.
                m.model_catalog = claude_catalog;
                m.habit_dispatch = |view, message, cx| {
                    assert_eq!(view.summary.provider, Kind::Claude.id());
                    assert!(view.settings.usage_limit.is_none());
                    // Switch to fixture right before launch so real mono_dispatch
                    // runs all checks and enters busy without spawning an external CLI.
                    view.summary.provider = "fixture".into();
                    let started = view.mono_dispatch(message, cx);
                    assert!(
                        started,
                        "real mono_dispatch must succeed after stale limit cleared"
                    );
                    assert!(view.busy, "habit turn must actually enter busy");
                    started
                };
                due_habit(m, &id);
                m.check_habits(cx);
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |m, _, _| {
                assert!(
                    m.active_run.is_none(),
                    "completed/failed fixture turn releases running slot"
                );
                let saved = habits::load(&m.root, &id).unwrap().remove(0);
                assert_eq!(
                    saved.runs.len(),
                    1,
                    "habit actually started and ran after stale usage limit was cleared"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_passed_usage_limit_does_not_hold_back_due_habits(cx: &mut gpui::TestAppContext) {
        let (window, id) = manager(cx);
        let passed = monocode_core::usage::Limit {
            resets_at: Some(monocode_core::usage::now_ms() - 60_000),
            resume_at_reset: false,
        };
        window
            .update(cx, |m, _, cx| {
                m.chats[&id].update(cx, |chat, _| {
                    chat.settings.usage_limit = Some(passed.clone());
                });
                m.habit_dispatch = |view, _, _| {
                    assert!(view.settings.usage_limit.is_none());
                    view.busy = true;
                    true
                };
                due_habit(m, &id);
                m.check_habits(cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |m, _, cx| {
                assert_eq!(m.running.len(), 1, "the due habit runs on its own");
                let saved = habits::load(&m.root, &id).unwrap().remove(0);
                assert!(saved.running_since.is_some());
                assert!(saved.runs.is_empty(), "nothing failed to start");
                // Only the user continues the chat itself.
                assert_eq!(
                    m.chats[&id].read(cx).settings.usage_limit.as_ref(),
                    Some(&passed)
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn active_usage_limit_defers_claim_and_rejected_dispatch_releases_slot(
        cx: &mut gpui::TestAppContext,
    ) {
        let (window, id) = manager(cx);
        let due_at = now_ms().saturating_sub(10_000);
        let (chat_session, habit) = window
            .update(cx, |m, _, cx| {
                m.chats[&id].update(cx, |chat, _| {
                    chat.settings.usage_limit = Some(monocode_core::usage::Limit {
                        resets_at: Some(monocode_core::usage::now_ms() + 3_600_000),
                        resume_at_reset: false,
                    });
                });
                let mut habit = Habit::new(
                    "Rate limited".into(),
                    "Check".into(),
                    Schedule::default(),
                    now_ms(),
                )
                .unwrap();
                habit.next_run_at = due_at;
                habits::update(&m.root, &id, |all| {
                    all.push(habit.clone());
                    Ok(())
                })
                .unwrap();
                m.check_habits(cx);
                (m.roster.get(&id).unwrap().session_id.unwrap(), habit)
            })
            .unwrap();
        cx.run_until_parked();

        // Real usage limit on the same provider defers claiming before creating any session.
        window
            .update(cx, |m, _, _| {
                assert!(m.active_run.is_none());
                assert!(m.running.is_empty());
                let saved = habits::load(&m.root, &id).unwrap().remove(0);
                assert!(saved.running_since.is_none());
                assert_eq!(saved.next_run_at, due_at);
                assert!(saved.runs.is_empty());
            })
            .unwrap();

        // If dispatch is still rejected after startup (e.g. limit appeared mid-flight),
        // the running slot is released, the hidden session is removed, and the user is notified.
        let claimed_at = now_ms();
        window
            .update(cx, |m, _, cx| {
                let limit = m.chats[&id].update(cx, |chat, _| chat.settings.usage_limit.take());
                let mut claimed_habit = habit.clone();
                claimed_habit.running_since = Some(claimed_at);
                habits::update(&m.root, &id, |all| {
                    all[0].running_since = Some(claimed_at);
                    Ok(())
                })
                .unwrap();
                m.start_habit(
                    &id,
                    ClaimedHabit {
                        habit: claimed_habit,
                        claimed_at,
                        prev_next_run_at: due_at,
                        prev_run_requested: false,
                        was_retry: false,
                    },
                    cx,
                );
                m.chats[&id].update(cx, |chat, _| chat.settings.usage_limit = limit);
            })
            .unwrap();
        cx.run_until_parked();

        window
            .update(cx, |m, _, cx| {
                assert!(
                    m.active_run.is_none(),
                    "rejected dispatch must release slot"
                );
                assert!(m.running.is_empty());
                assert!(m.roster.get(&id).unwrap().habit_sessions.is_empty());
                let sessions = locked(&m.store).unwrap().sessions().unwrap();
                assert!(
                    sessions.iter().all(|s| s.id == chat_session),
                    "rejected habit's hidden session must be cleaned up"
                );
                let saved = habits::load(&m.root, &id).unwrap().remove(0);
                assert!(saved.running_since.is_none());
                assert_eq!(saved.runs.len(), 1);
                assert_eq!(saved.runs[0].outcome, "failed");
                assert!(
                    saved.runs[0]
                        .error
                        .as_deref()
                        .is_some_and(|e| e.contains("用量限额"))
                );
                let noticed = m.chats[&id]
                    .read(cx)
                    .mono_rows(cx)
                    .iter()
                    .any(|r| r.text.contains("习惯启动失败"))
                    || m.roster
                        .get(&id)
                        .unwrap()
                        .pending_reports
                        .iter()
                        .any(|r| r.contains("习惯启动失败"));
                assert!(noticed, "user must be informed why the habit did not start");
                assert!(
                    m.habit_retries
                        .contains_key(&(id.clone(), habit.id.clone()))
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn deleting_habit_during_startup_aborts_launch_and_cleans_up_session(
        cx: &mut gpui::TestAppContext,
    ) {
        let (window, id) = manager(cx);
        let claimed_at = now_ms();
        let due_at = claimed_at.saturating_sub(10_000);
        let chat_session = window
            .update(cx, |m, _, cx| {
                m.habit_dispatch = |_, _, _| panic!("deleted habit must never dispatch");
                let mut habit = Habit::new(
                    "Delete mid-startup".into(),
                    "Run dangerous command".into(),
                    Schedule::default(),
                    claimed_at,
                )
                .unwrap();
                habit.running_since = Some(claimed_at);
                habits::update(&m.root, &id, |all| {
                    all.push(habit.clone());
                    Ok(())
                })
                .unwrap();
                let habit_id = habit.id.clone();
                m.start_habit(
                    &id,
                    ClaimedHabit {
                        habit,
                        claimed_at,
                        prev_next_run_at: due_at,
                        prev_run_requested: false,
                        was_retry: false,
                    },
                    cx,
                );
                assert_eq!(m.active_run, Some(-1));
                m.remove_habit(&habit_id, cx);
                m.roster.get(&id).unwrap().session_id.unwrap()
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |m, _, _| {
                assert!(m.active_run.is_none());
                assert!(m.running.is_empty());
                assert!(m.roster.get(&id).unwrap().habit_sessions.is_empty());
                assert!(habits::load(&m.root, &id).unwrap().is_empty());
                let sessions = locked(&m.store).unwrap().sessions().unwrap();
                assert!(sessions.iter().all(|s| s.id == chat_session));
            })
            .unwrap();
    }

    #[gpui::test]
    fn pause_and_exit_during_claim_do_not_restore_a_manual_request(cx: &mut gpui::TestAppContext) {
        let (window, id) = manager(cx);
        window
            .update(cx, |m, _, cx| {
                m.habit_dispatch = |_, _, _| panic!("paused habit dispatched");
                let habit = due_habit(m, &id);
                m.habits = vec![habit.clone()];
                m.check_habits(cx);
                m.habit_toggle(&habit.id, cx);
                crate::shell::exit::request(crate::shell::exit::Exit::Quit, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |m, _, _| {
                let saved = habits::load(&m.root, &id).unwrap().remove(0);
                assert!(!saved.enabled && !saved.run_requested && saved.running_since.is_none());
                assert!(m.active_run.is_none() && !m.saving());
            })
            .unwrap();
    }

    #[gpui::test]
    fn deleting_habit_during_claim_prevents_startup(cx: &mut gpui::TestAppContext) {
        let (window, id) = manager(cx);
        let chat_session = window
            .update(cx, |m, _, cx| {
                m.habit_dispatch = |_, _, _| panic!("deleted habit must never dispatch");
                let habit = due_habit(m, &id);
                m.check_habits(cx);
                assert!(m.scheduling);
                m.remove_habit(&habit.id, cx);
                m.roster.get(&id).unwrap().session_id.unwrap()
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |m, _, _| {
                assert!(!m.scheduling);
                assert!(m.active_run.is_none());
                assert!(m.running.is_empty());
                assert!(m.roster.get(&id).unwrap().habit_sessions.is_empty());
                assert!(habits::load(&m.root, &id).unwrap().is_empty());
                let sessions = locked(&m.store).unwrap().sessions().unwrap();
                assert!(sessions.iter().all(|s| s.id == chat_session));
            })
            .unwrap();
    }

    #[gpui::test]
    fn empty_catalog_clears_foreign_and_rejected_models_for_habit_launch(
        cx: &mut gpui::TestAppContext,
    ) {
        // Case 1: known cross-provider residual model in saved DB settings with failing catalog.
        let (window, id) = manager(cx);
        window
            .update(cx, |m, _, cx| {
                m.model_catalog = |_, _| Err("catalog offline".into());
                m.habit_dispatch = |view, message, cx| {
                    assert_eq!(view.summary.provider, Kind::Claude.id());
                    assert!(
                        view.mono_model().is_none(),
                        "foreign residual model must fall back to provider default"
                    );
                    assert!(view.settings.effort.is_none());
                    assert!(view.settings.service_tier.is_none());
                    view.summary.provider = "fixture".into();
                    let started = view.mono_dispatch(message, cx);
                    assert!(started && view.busy);
                    started
                };
                m.chats[&id].update(cx, |chat, cx| {
                    chat.test_usage_model(Kind::Claude, "deepseek-account--deepseek-flash", cx);
                    chat.settings.effort = Some("turbo".into());
                    chat.settings.service_tier = Some("priority".into());
                });
                due_habit(m, &id);
                m.check_habits(cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |m, _, _| {
                assert!(m.active_run.is_none());
                let saved = habits::load(&m.root, &id).unwrap().remove(0);
                assert_eq!(saved.runs.len(), 1);
            })
            .unwrap();

        // Case 2: ambiguous model fails with model_not_found; retry clears model even without catalog.
        let (window2, id2) = manager(cx);
        let habit = window2
            .update(cx, |m, _, cx| {
                m.model_catalog = |_, _| Err("catalog offline".into());
                m.habit_dispatch = |_, _, _| true;
                m.chats[&id2].update(cx, |chat, cx| {
                    chat.test_usage_model(Kind::Claude, "deepseek-flash", cx);
                    chat.settings.service_tier = Some("priority".into());
                });
                due_habit(m, &id2)
            })
            .unwrap();
        window2.update(cx, |m, _, cx| m.check_habits(cx)).unwrap();
        cx.run_until_parked();
        window2
            .update(cx, |m, _, cx| {
                let session = m.active_run.expect("attempt 0 started");
                assert_eq!(
                    m.running[&session].view.read(cx).mono_model().as_deref(),
                    Some("deepseek-flash")
                );
                m.running.get_mut(&session).unwrap().failure = Some("model_not_found".into());
                m.habit_changed(session, cx);
                let retry = m
                    .habit_retries
                    .get_mut(&(id2.clone(), habit.id.clone()))
                    .expect("retry scheduled");
                assert!(retry.model_error);
                retry.at = Some(now_ms());
                m.habit_dispatch = |view, message, cx| {
                    assert!(
                        view.mono_model().is_none(),
                        "model_not_found retry must clear model when catalog is unavailable"
                    );
                    assert!(view.settings.service_tier.is_none());
                    view.summary.provider = "fixture".into();
                    let started = view.mono_dispatch(message, cx);
                    assert!(started && view.busy);
                    started
                };
            })
            .unwrap();
        cx.run_until_parked();
        window2.update(cx, |m, _, cx| m.check_habits(cx)).unwrap();
        cx.run_until_parked();
        window2
            .update(cx, |m, _, _| {
                let saved = habits::load(&m.root, &id2).unwrap().remove(0);
                assert_eq!(saved.runs.len(), 2);
            })
            .unwrap();
    }

    #[gpui::test]
    fn pausing_habit_across_retry_time_and_resuming_does_not_run_stale_retry(
        cx: &mut gpui::TestAppContext,
    ) {
        let (window, id) = manager(cx);
        let habit = window
            .update(cx, |m, _, _| {
                m.habit_dispatch = |_, _, _| true;
                due_habit(m, &id)
            })
            .unwrap();
        let key = (id.clone(), habit.id.clone());

        // First launch fails and schedules an automatic retry.
        window.update(cx, |m, _, cx| m.check_habits(cx)).unwrap();
        cx.run_until_parked();
        window
            .update(cx, |m, _, cx| {
                let session = m.active_run.expect("initial run started");
                m.running.get_mut(&session).unwrap().failure = Some("temporary error".into());
                m.habit_changed(session, cx);
                assert!(m.habit_retries.contains_key(&key));
            })
            .unwrap();
        cx.run_until_parked();

        // Pause the habit, let its retry window pass (still within GRACE_MS), then resume it.
        window
            .update(cx, |m, _, cx| {
                m.habit_dispatch = |_, _, _| panic!("resumed habit must not fire stale retry");
                m.habit_toggle(&habit.id, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |m, _, cx| {
                assert!(
                    !m.habit_retries.contains_key(&key),
                    "pausing must clear the pending retry"
                );
                let saved = habits::load(&m.root, &id).unwrap().remove(0);
                assert!(!saved.enabled);
                assert!(!saved.run_requested);
                // Even if a stale retry somehow lingered while paused, polling while paused drops it.
                m.habit_retries.insert(
                    key.clone(),
                    HabitRetry {
                        attempts: 1,
                        at: Some(now_ms().saturating_sub(60_000)),
                        model_error: false,
                        failed_at: 0,
                        scheduled_next: None,
                    },
                );
                m.check_habits(cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |m, _, cx| {
                assert!(!m.habit_retries.contains_key(&key));
                assert!(m.active_run.is_none());
                // Resume the habit: next_run_at is in the future, so polling must NOT launch it.
                m.habit_toggle(&habit.id, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window.update(cx, |m, _, cx| m.check_habits(cx)).unwrap();
        cx.run_until_parked();
        window
            .update(cx, |m, _, _| {
                assert!(m.active_run.is_none());
                assert!(m.running.is_empty());
                let saved = habits::load(&m.root, &id).unwrap().remove(0);
                assert!(saved.enabled);
                assert!(!saved.run_requested);
                assert!(saved.next_run_at > now_ms());
                assert_eq!(saved.runs.len(), 1, "no stale retry ran after resume");
            })
            .unwrap();
    }

    #[gpui::test]
    fn promised_habit_retry_survives_restart_and_runs_when_due(cx: &mut gpui::TestAppContext) {
        let (window, id) = manager(cx);
        let (store, habit) = window
            .update(cx, |m, _, _| {
                m.habit_dispatch = |_, _, _| true;
                (m.store.clone(), due_habit(m, &id))
            })
            .unwrap();
        let key = (id.clone(), habit.id.clone());

        // First launch fails and promises a retry in 1 minute.
        window.update(cx, |m, _, cx| m.check_habits(cx)).unwrap();
        cx.run_until_parked();
        window
            .update(cx, |m, _, cx| {
                let session = m.active_run.expect("initial run started");
                m.running.get_mut(&session).unwrap().failure = Some("provider offline".into());
                m.habit_changed(session, cx);
                assert_eq!(m.habit_retries.get(&key).map(|r| r.attempts), Some(1));
            })
            .unwrap();
        cx.run_until_parked();

        // Simulate an app restart: create a brand-new Monos instance on the same Store.
        let restarted = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    Monos::new(
                        store.clone(),
                        WeakEntity::new_invalid(),
                        Default::default(),
                        Some(id.clone()),
                        AnchorSlot::default(),
                        cx,
                    )
                })
            })
            .unwrap()
        });
        cx.run_until_parked();

        // Restored instance kept the pending retry; once its retry timestamp is reached, it dispatches.
        restarted
            .update(cx, |m, _, cx| {
                let retry = m
                    .habit_retries
                    .get_mut(&key)
                    .expect("pending retry must survive restart");
                assert_eq!(retry.attempts, 1);
                assert!(retry.at.is_some());
                retry.at = Some(now_ms());
                m.habit_dispatch = |view, message, cx| {
                    view.summary.provider = "fixture".into();
                    let started = view.mono_dispatch(message, cx);
                    assert!(
                        started && view.busy,
                        "restored retry must actually dispatch"
                    );
                    started
                };
                m.check_habits(cx);
            })
            .unwrap();
        cx.run_until_parked();

        restarted
            .update(cx, |m, _, _| {
                let saved = habits::load(&m.root, &id).unwrap().remove(0);
                assert_eq!(
                    saved.runs.len(),
                    2,
                    "restored habit retry ran after restart"
                );
            })
            .unwrap();

        // A retry persisted past GRACE_MS or after the habit was paused is discarded on restart.
        restarted
            .update(cx, |m, _, cx| {
                m.habit_retries.insert(
                    key.clone(),
                    HabitRetry {
                        attempts: 1,
                        at: Some(now_ms().saturating_sub(habits::GRACE_MS + 60_000)),
                        model_error: false,
                        failed_at: 0,
                        scheduled_next: None,
                    },
                );
                m.persist_habit_retries(cx);
            })
            .unwrap();
        cx.run_until_parked();
        let after_grace = cx.update(|cx| {
            cx.open_window(Default::default(), |_, cx| {
                cx.new(|cx| {
                    Monos::new(
                        store,
                        WeakEntity::new_invalid(),
                        Default::default(),
                        Some(id.clone()),
                        AnchorSlot::default(),
                        cx,
                    )
                })
            })
            .unwrap()
        });
        cx.run_until_parked();
        after_grace
            .update(cx, |m, _, _| {
                assert!(
                    !m.habit_retries.contains_key(&key),
                    "expired retries past GRACE_MS must not be restored"
                );
            })
            .unwrap();
    }
}
