//! LiveAgentsPreview.tsx: the sidebar's card of working and unseen finished
//! sessions, across every project.
use super::*;

const LIVE_AGENT_MIN: usize = 2;
const LIVE_AGENT_CAP: usize = 4;
// Tailwind amber-400 and emerald-400.
const AMBER: u32 = 0xfbbf24;
const EMERALD: u32 = 0x34d399;

/// A child entity notifying its own timer still dirties every cached ancestor.
/// Paint beside the sidebar using the same clipped layer as working marks.
/// Keep the last shaped line so spinner frames do not reshape unchanged text.
fn elapsed_label(started: u64) -> AnyElement {
    gpui::canvas(
        |_, _, _| {},
        move |bounds, _, window, cx| {
            let style = window.text_style();
            let size = style.font_size.to_pixels(window.rem_size());
            let cached = std::cell::RefCell::new(None::<(u64, gpui::ShapedLine)>);
            crate::loop_layer::paint(bounds, window, cx, move |bounds, window, cx| {
                let elapsed = monocode_core::time::now_ms().saturating_sub(started);
                let rounded = (elapsed + 500) / 1000;
                let stamp = if rounded < 3600 {
                    rounded
                } else {
                    rounded / 60 * 60
                };
                let mut cached = cached.borrow_mut();
                if cached.as_ref().is_none_or(|(last, _)| *last != stamp) {
                    let text = live_elapsed(elapsed);
                    let run = gpui::TextRun {
                        len: text.len(),
                        font: style.font(),
                        color: style.color,
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    };
                    let line = window
                        .text_system()
                        .shape_line(text.into(), size, &[run], None);
                    *cached = Some((stamp, line));
                }
                if let Some((_, line)) = cached.as_ref() {
                    let _ = line.paint(
                        bounds.origin,
                        bounds.size.height,
                        gpui::TextAlign::Right,
                        Some(bounds.size.width),
                        window,
                        cx,
                    );
                }
            });
        },
    )
    .w(px(78.))
    .h(px(14.))
    .flex_shrink_0()
    .into_any_element()
}

struct LiveAgent {
    id: i64,
    cwd: String,
    provider: String,
    title: String,
    activity: String,
    started_at: Option<u64>,
    duration_ms: Option<u64>,
    needs_approval: bool,
    done: bool,
}

/// liveAgents.ts's formatLiveElapsed.
fn live_elapsed(ms: u64) -> String {
    let seconds = ((ms + 500) / 1000).max(1);
    if seconds < 60 {
        return format!("{seconds}秒");
    }
    let (minutes, rest) = (seconds / 60, seconds % 60);
    if minutes < 60 {
        return if rest > 0 {
            format!("{minutes}分钟{rest}秒")
        } else {
            format!("{minutes}分钟")
        };
    }
    let (hours, rest) = (minutes / 60, minutes % 60);
    if rest > 0 {
        format!("{hours}小时{rest}分钟")
    } else {
        format!("{hours}小时")
    }
}

/// Milliseconds until `live_elapsed` shows something else for a run this old:
/// labels count seconds for the first hour and minutes after that.
fn next_label_change(ms: u64) -> u64 {
    // live_elapsed rounds to the nearest second.
    let shown = ms + 500;
    let step = if shown >= 3_600_000 { 60_000 } else { 1_000 };
    step - shown % step
}

impl Shell {
    fn live_agents(&self, cx: &App) -> Vec<LiveAgent> {
        let mut agents: Vec<_> = self
            .order
            .iter()
            .filter_map(|id| {
                let view = self.sessions.get(id)?.read(cx);
                let done = !view.busy && self.unseen_finished.contains(id);
                if view.summary.archived || !(view.responding() || done) {
                    return None;
                }
                if view.settings.mono.is_some()
                    || self
                        .monos
                        .as_ref()
                        .is_some_and(|m| m.read(cx).is_mono_session(*id))
                {
                    return None;
                }
                let title = view.display_title();
                let transcript = view.transcript.read(cx);
                let history = if transcript.history_complete() {
                    transcript.history_rows()
                } else {
                    &[]
                };
                if monocode_core::mono::has_internal_prompt(&title, history) {
                    return None;
                }
                let (tool, started_at, duration_ms) = transcript.live_turn(&view.summary.cwd);
                let needs_approval = view.needs_approval();
                Some(LiveAgent {
                    id: *id,
                    cwd: view.summary.cwd.clone(),
                    provider: view.summary.provider.clone(),
                    title,
                    activity: if needs_approval {
                        "等待批准".into()
                    } else if done {
                        "已完成".into()
                    } else {
                        tool.unwrap_or_else(|| "处理中".into())
                    },
                    started_at,
                    duration_ms: duration_ms.filter(|_| done),
                    needs_approval,
                    done,
                })
            })
            .collect();
        // compareLiveAgents: approvals first, finished last, then oldest first.
        agents.sort_by_key(|a| (!a.needs_approval, a.done, a.started_at.unwrap_or(u64::MAX)));
        agents
    }

    pub(super) fn live_agents_preview(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let agents = if self.workspace.preferences.working_agents
            && self.workspace.sidebar_activity_visible
        {
            self.live_agents(cx)
        } else {
            Vec::new()
        };
        let shown = agents.len() >= LIVE_AGENT_MIN;
        self.live_marks
            .retain(|id, _| shown && agents.iter().any(|a| a.id == *id && !a.done));
        let now = monocode_core::time::now_ms();
        self.live_starts.clear();
        if shown {
            let visible = if self.live_agents_expanded {
                agents.len()
            } else {
                LIVE_AGENT_CAP
            };
            self.live_starts.extend(
                agents
                    .iter()
                    .take(visible)
                    .filter(|agent| !agent.done)
                    .filter_map(|agent| agent.started_at),
            );
        }
        if self.live_starts.is_empty() {
            self.live_tick = None;
        } else if self.live_tick.is_none() {
            self.live_tick = Some(cx.spawn(async move |this, cx| {
                loop {
                    let active = cx.update(crate::pulse::app_active);
                    let Ok(wait) = this.update(cx, |this, _| {
                        let now = monocode_core::time::now_ms();
                        let wait = this
                            .live_starts
                            .iter()
                            .map(|at| next_label_change(now.saturating_sub(*at)))
                            .min()
                            .unwrap_or(1000);
                        wait.max(if active { 50 } else { 5000 })
                    }) else {
                        break;
                    };
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(wait))
                        .await;
                    let result = this.update(cx, |this, cx| {
                        if crate::pulse::app_active(cx) {
                            this.sidebar_loops.update(cx, |_, cx| cx.notify_paint());
                        }
                    });
                    if result.is_err() {
                        break;
                    }
                }
            }));
        }
        if !shown {
            self.live_agents_expanded = false;
            return None;
        }
        let count = agents.len();
        let extra = count.saturating_sub(LIVE_AGENT_CAP);
        let expanded = self.live_agents_expanded;
        let cards: Vec<_> = agents
            .into_iter()
            .take(if expanded { count } else { LIVE_AGENT_CAP })
            .map(|agent| self.live_agent_card(agent, now, cx))
            .collect();
        Some(
            div()
                .id("live-agents")
                .debug_selector(|| "sidebar-activity-card".into())
                .role(Role::Group)
                .aria_label(format!("{count} 个智能体正在工作"))
                .flex_shrink_0()
                .px_2()
                .when(self.workspace.boxy_layout(), |d| d.pb_2())
                .child(
                    div()
                        .overflow_hidden()
                        .rounded_lg()
                        .bg(content(0.05))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .px(px(14.))
                                .py_1p5()
                                .child(
                                    div()
                                        .size(px(6.))
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .bg(accent_color())
                                        .shadow(vec![
                                            BoxShadow::new(px(0.), px(0.), accent_color())
                                                .blur_radius(px(8.)),
                                        ]),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(12.))
                                        .text_color(content(0.5))
                                        .child("处理中"),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(content(0.4))
                                        .child(count.to_string()),
                                ),
                        )
                        .child(
                            div()
                                .id("live-agents-list")
                                .flex()
                                .flex_col()
                                .gap_px()
                                .px_1()
                                .when(extra == 0, |d| d.pb_1())
                                .when(expanded, |d| d.max_h(px(360.)).overflow_y_scroll())
                                .children(cards),
                        )
                        .when(extra > 0, |d| {
                            d.child(
                                div()
                                    .id("live-agents-more")
                                    .group("live-agents-more")
                                    .role(Role::Button)
                                    .aria_expanded(expanded)
                                    .cursor_pointer()
                                    .w_full()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .gap_1()
                                    .px_2()
                                    .py_1p5()
                                    .text_size(px(11.))
                                    .text_color(content(0.5))
                                    .hover(|s| s.bg(content(0.08)).text_color(content(1.)))
                                    .child(
                                        icon(
                                            if expanded {
                                                "chevron-up"
                                            } else {
                                                "chevron-down"
                                            },
                                            12.,
                                        )
                                        .text_color(content(0.5))
                                        .group_hover("live-agents-more", |s| {
                                            s.text_color(content(1.))
                                        }),
                                    )
                                    .child(if expanded {
                                        "收起".to_owned()
                                    } else {
                                        format!("另有 {extra} 个")
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.live_agents_expanded = !this.live_agents_expanded;
                                        this.notify_sidebar(cx);
                                    })),
                            )
                        }),
                )
                .into_any(),
        )
    }

    fn live_agent_card(
        &mut self,
        agent: LiveAgent,
        now: u64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = agent.id;
        let project = self.project_label(&agent.cwd);
        let elapsed = if agent.done {
            agent.duration_ms.map(live_elapsed)
        } else {
            agent
                .started_at
                .map(|at| live_elapsed(now.saturating_sub(at)))
        };
        let selected = self.selected_sessions.contains(&id)
            || (self.workspace.active == Some(id) && !self.mono_active(cx));
        let status: AnyElement = if agent.needs_approval {
            icon("alert-circle", 12.)
                .text_color(rgb(AMBER))
                .into_any_element()
        } else if agent.done {
            icon("check", 12.)
                .text_color(rgb(EMERALD))
                .into_any_element()
        } else {
            let provider = agent.provider.clone();
            let mark = self
                .live_marks
                .entry(id)
                .or_insert_with(|| {
                    cx.new(|cx| {
                        let mut mark = SessionMark::tab(provider.clone());
                        mark.set(&provider, MarkState::Working, cx);
                        mark
                    })
                })
                .clone();
            div()
                .size(px(12.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .child(mark)
                .into_any_element()
        };
        let label = [
            Some(agent.title.clone()),
            Some(project.clone()),
            Some(agent.activity.clone()),
            elapsed.clone(),
        ]
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
        div()
            .id(("live-agent", id as usize))
            .debug_selector(move || format!("live-agent-{id}"))
            .role(Role::Button)
            .aria_label(label)
            .cursor_pointer()
            .w_full()
            .flex()
            .flex_col()
            .rounded_md()
            .px_2()
            .py_1p5()
            .when(selected, |d| d.bg(content(0.1)))
            .when(!selected, |d| d.hover(|s| s.bg(content(0.08))))
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(self.project_mark(&agent.cwd, 8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(13.))
                            .line_height(px(18.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(content(1.))
                            .child(agent.title),
                    ),
            )
            .child(
                div()
                    .mt_1()
                    .pl_4()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .text_size(px(11.))
                    .line_height(px(14.))
                    .text_color(if agent.needs_approval {
                        rgb(AMBER).into()
                    } else if agent.done {
                        rgb(EMERALD).into()
                    } else {
                        content(0.5)
                    })
                    .child(status)
                    .child(div().min_w_0().truncate().child(agent.activity)),
            )
            .child(
                div()
                    .mt_1()
                    .pl_4()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .text_size(px(11.))
                    .line_height(px(14.))
                    .text_color(content(0.45))
                    .child(provider_icon(&agent.provider, 12.))
                    .child(div().flex_1().min_w_0().truncate().child(project))
                    .children(match agent.started_at.filter(|_| !agent.done) {
                        Some(start) => Some(elapsed_label(start)),
                        None => elapsed
                            .map(|elapsed| div().flex_shrink_0().child(elapsed).into_any_element()),
                    }),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.selected_sessions.clear();
                this.selection_anchor = Some(id);
                this.open(id, window, cx);
                this.invalidate_chrome(cx);
                cx.notify();
            }))
            .into_any()
    }
}

#[cfg(test)]
#[gpui::test]
fn live_agents_exclude_internal_runs_before_and_after_completion(cx: &mut gpui::TestAppContext) {
    let (window, normal, side) = super::tests::window(cx);
    window
        .update(cx, |shell, _, cx| {
            shell.sessions[&normal].update(cx, |s, _| s.busy = true);
            shell.sessions[&side].update(cx, |s, _| {
                s.busy = true;
                s.summary.title = "claude · <monocode_context> MonoCode a...".into();
            });
            let ids = |shell: &Shell, cx: &App| {
                shell
                    .live_agents(cx)
                    .iter()
                    .map(|a| a.id)
                    .collect::<Vec<_>>()
            };
            assert_eq!(ids(shell, cx), [normal]);
            shell.sessions[&side].update(cx, |s, _| {
                s.busy = false;
                s.summary.title = "巡检结果".into();
            });
            shell.unseen_finished.insert(side);
            assert_eq!(ids(shell, cx).len(), 2);
            shell.monos.as_ref().unwrap().update(cx, |m, _| {
                m.roster.hidden_sessions.push(side);
            });
            assert_eq!(ids(shell, cx), [normal]);
        })
        .unwrap();
}

#[cfg(test)]
#[gpui::test]
fn live_agents_elapsed_ticks_do_not_redraw_sidebar_frame(cx: &mut gpui::TestAppContext) {
    let (window, first, second) = super::tests::window(cx);
    let started = monocode_core::time::now_ms().saturating_sub(2_000);
    window
        .update(cx, |shell, _, cx| {
            shell.workspace.preferences.working_agents = true;
            shell.workspace.sidebar_activity_visible = true;
            for id in [first, second] {
                shell.sessions[&id].update(cx, |session, cx| {
                    session.busy = true;
                    session.transcript.update(cx, |transcript, cx| {
                        transcript.patch(
                            0,
                            vec![monocode_core::transcript::Row {
                                role: "user".into(),
                                text: "work".into(),
                                first: true,
                                sent_at: Some(started),
                            }],
                            cx,
                        );
                    });
                });
            }
            shell.notify_sidebar(cx);
        })
        .unwrap();
    cx.run_until_parked();
    // TestAppContext::refresh queues a full-window effect. Render it now
    // so it cannot land on the first clock tick under measurement.
    cx.update(|cx| cx.refresh_windows());
    cx.run_until_parked();

    let before = window
        .read_with(cx, |shell, cx| {
            assert!(shell.live_tick.is_some());
            shell.sidebar_frame.read(cx).renders
        })
        .unwrap();

    for _ in 0..5 {
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
    }

    let after = window
        .read_with(cx, |shell, cx| shell.sidebar_frame.read(cx).renders)
        .unwrap();
    assert_eq!(
        after, before,
        "sidebar_frame must not redraw on 1Hz elapsed label ticks when agent state is unchanged"
    );
}
