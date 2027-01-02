//! Session visuals are a bounded native component tree, with no browser surface.
use crate::theme::{accent_color, content};
use gpui::{
    AnyElement, Bounds, Context, Div, EventEmitter, FontWeight, Hsla, IntoElement, MouseButton,
    PathBuilder, Pixels, Point, Render, Role, SharedString, Stateful, Window, canvas, div, fill,
    point, prelude::*, px, relative, size,
};
use monocode_core::visual::{
    Camera, Node, SceneObject, Shape, TextSize, ThemeColor, VisualDocument,
};
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    hash::{DefaultHasher, Hash, Hasher},
    rc::Rc,
};

mod charts;
pub(crate) mod dither;
mod scene;
#[cfg(test)]
mod tests;
mod worker;

/// What a visual is given while its program starts, before it was ever shown.
const UNKNOWN_HEIGHT: f32 = 120.;
const HEIGHTS: usize = 512;
/// How soon a redraw may start the same visual again after an eviction.
const REVIVE_PAUSE: std::time::Duration = std::time::Duration::from_secs(10);
thread_local! {
    /// How tall each visual was last drawn. One that is scrolled back to takes
    /// up this much until its program has started again.
    static DRAWN: RefCell<HashMap<u64, f32>> = RefCell::default();
}

/// The transcript must remeasure this row when its content changes.
pub(crate) struct VisualChanged;
pub(crate) struct VisualView {
    document: VisualDocument,
    program: worker::Program,
    /// The control whose event the program is handling, by its place in the
    /// tree, or "" while the program starts.
    handling: Option<String>,
    /// Events that wait for it. Handlers belong to one tree, so these name the
    /// control and its handler is looked up when the event is sent.
    events: VecDeque<(String, Value)>,
    _work: gpui::Task<()>,
    /// Identifies this program's height among those drawn before.
    height_key: u64,
    tree: Option<Node>,
    error: Option<String>,
    reset_notice: bool,
    /// When an evicted program was last started again.
    revived: Option<std::time::Instant>,
    width: Rc<Cell<f32>>,
    tracks: HashMap<String, Rc<Cell<Option<Bounds<Pixels>>>>>,
    slider_drag: Option<SliderDrag>,
    orbits: HashMap<String, scene::Orbit>,
    scene_drag: Option<(String, Point<Pixels>)>,
    inputs: HashMap<String, InputSlot>,
    active: HashSet<String>,
    revision: u64,
    scene_cache: HashMap<String, Rc<RefCell<Option<SceneCache>>>>,
    /// Placed in an answer's prose: no title bar, its caption underneath.
    inline: Option<String>,
    /// When the visual first appeared, for its charts' entrances.
    motion: dither::Motion,
}
impl EventEmitter<VisualChanged> for VisualView {}
struct SliderDrag {
    key: String,
    min: f64,
    max: f64,
    step: f64,
}
struct InputSlot {
    input: gpui::Entity<crate::input::Input>,
    source_value: String,
    _subscription: gpui::Subscription,
}
struct SceneCache {
    revision: u64,
    dimensions: [f32; 2],
    orbit: scene::Orbit,
    projection: Rc<scene::Projection>,
}

fn color(token: &ThemeColor) -> Hsla {
    // Semantic hues need darker variants when the interface uses dark ink.
    let light_surface = content(1.).l < 0.5;
    let hue = |dark, light| gpui::rgb(if light_surface { light } else { dark }).into();
    // Series 1 is the user's accent. A later series of the same hue would be
    // indistinguishable, so it takes the first spare hue that differs.
    let series = |dark, light| {
        let accent = accent_color();
        let near = |c: Hsla| {
            let d = (c.h - accent.h).abs();
            accent.s > 0.25 && d.min(1. - d) < 30. / 360.
        };
        let own: Hsla = hue(dark, light);
        if !near(own) {
            return own;
        }
        [
            (0x2dd4bf, 0x0d7f73),
            (0xe2c541, 0x8a6d00),
            (0xfc5855, 0xd01d21),
        ]
        .into_iter()
        .map(|(dark, light)| hue(dark, light))
        .find(|c| !near(*c))
        .unwrap_or(own)
    };
    match token {
        ThemeColor::Ink => content(1.),
        ThemeColor::Muted => content(0.6),
        ThemeColor::Faint => content(0.2),
        ThemeColor::Accent | ThemeColor::Series1 => accent_color(),
        // Series hues, tuned separately for dark and light surfaces.
        // Semantic colours keep their meaning even when close to the accent.
        ThemeColor::Positive => hue(0x4fd57f, 0x0a924b),
        ThemeColor::Negative => hue(0xfc5855, 0xd01d21),
        ThemeColor::Warning => hue(0xfea247, 0xd96700),
        ThemeColor::Series2 => series(0x4fd57f, 0x0a924b),
        ThemeColor::Series3 => series(0xb77df8, 0x863ad2),
        ThemeColor::Series4 => series(0xfea247, 0xd96700),
        ThemeColor::Series5 => series(0xfa78b2, 0xd12c80),
        ThemeColor::Series6 => series(0x3faff3, 0x0077d7),
    }
}
fn control(id: impl Into<SharedString>) -> Stateful<Div> {
    div()
        .id(id.into())
        .role(Role::Button)
        .focusable()
        .tab_stop(true)
        .h(px(26.))
        .px(px(9.))
        .flex()
        .items_center()
        .justify_center()
        .rounded_md()
        .text_size(px(12.))
        .line_height(px(16.))
        .cursor_pointer()
}
fn button(id: impl Into<SharedString>) -> Stateful<Div> {
    control(id)
        .border_1()
        .border_color(content(0.12))
        .text_color(content(0.8))
        .hover(|s| s.bg(content(0.06)).text_color(content(1.)))
        .focus(|s| s.border_color(accent_color()))
}
fn tab_button(id: impl Into<SharedString>, selected: bool) -> Stateful<Div> {
    let light = content(1.).l < 0.5;
    let selected_fill: Hsla = gpui::rgb(if light { 0x000000 } else { 0xffffff }).into();
    let selected_text: Hsla = gpui::rgb(if light { 0xffffff } else { 0x141414 }).into();
    control(id)
        .text_color(if selected {
            selected_text
        } else {
            content(0.6)
        })
        .when(selected, |d| d.bg(selected_fill))
        .hover(move |s| {
            if selected {
                s.bg(selected_fill).text_color(selected_text)
            } else {
                s.bg(content(0.06)).text_color(content(1.))
            }
        })
        .focus_visible(move |s| {
            s.bg(if selected {
                selected_fill
            } else {
                content(0.08)
            })
        })
}

fn activated(event: &gpui::KeyDownEvent) -> bool {
    matches!(event.keystroke.key.as_str(), "enter" | "space" | " ")
}

impl VisualView {
    pub(crate) fn new(document: VisualDocument, cx: &mut Context<Self>) -> Self {
        let (program, tree) = worker::Program::open(document.clone());
        let mut height_key = DefaultHasher::new();
        (&document.id, &document.source).hash(&mut height_key);
        Self {
            document,
            program,
            handling: Some(String::new()),
            events: VecDeque::new(),
            _work: Self::await_tree(tree, cx),
            height_key: height_key.finish(),
            tree: None,
            error: None,
            reset_notice: false,
            revived: None,
            width: Rc::new(Cell::new(640.)),
            tracks: HashMap::new(),
            slider_drag: None,
            orbits: HashMap::new(),
            scene_drag: None,
            inputs: HashMap::new(),
            active: HashSet::new(),
            revision: 0,
            scene_cache: HashMap::new(),
            inline: None,
            motion: dither::Motion(std::time::Instant::now()),
        }
    }
    /// Restart immediately if the global worker reclaimed this visual's
    /// interpreter while it was away, so the user sees the real state and a
    /// reset notice instead of clicking stale controls.
    ///
    /// Redraws call this, so it must not feed itself: more visuals on screen
    /// than the worker keeps would evict and restart each other forever, and
    /// one that fails to start would be tried every frame. A click still does.
    pub(crate) fn ensure_live(&mut self, cx: &mut Context<Self>) {
        if self.error.is_some() || self.revived.is_some_and(|at| at.elapsed() < REVIVE_PAUSE) {
            return;
        }
        self.restart_evicted(cx);
    }
    fn restart_evicted(&mut self, cx: &mut Context<Self>) {
        if self.handling.is_some() || !self.program.is_evicted() {
            return;
        }
        self.revived = Some(std::time::Instant::now());
        self.events.clear();
        self.slider_drag = None;
        self.scene_drag = None;
        self.reset_notice = true;
        let reply = self.program.restart();
        self.handling = Some(String::new());
        self._work = Self::await_tree(reply, cx);
    }
    /// Draws the visual inside an answer, captioned, or back in its own row.
    pub(crate) fn set_inline(&mut self, caption: Option<String>, cx: &mut Context<Self>) {
        if self.inline != caption {
            self.inline = caption;
            self.changed(cx);
        }
    }
    fn await_tree(reply: worker::Reply, cx: &mut Context<Self>) -> gpui::Task<()> {
        cx.spawn(async move |this, cx| {
            let result = worker::tree(reply).await;
            let _ = this.update(cx, |this, cx| this.handled(result, cx));
        })
    }
    fn changed(&self, cx: &mut Context<Self>) {
        cx.emit(VisualChanged);
        cx.notify();
    }
    /// Send an event of the control at `key` to the program, after the ones
    /// before it. Moving a slider or typing replaces what has not been sent.
    fn dispatch(&mut self, key: &str, value: Value, cx: &mut Context<Self>) {
        if self.program.is_evicted() && self.handling.is_none() {
            self.restart_evicted(cx);
            self.changed(cx);
            return;
        }
        let Some(tree) = &self.tree else {
            return;
        };
        let continuous = matches!(
            node_at(tree, key),
            Some(Node::Slider { .. } | Node::Input { .. })
        );
        match self.events.back_mut() {
            Some((waiting, latest)) if continuous && waiting.as_str() == key => *latest = value,
            _ => self.events.push_back((key.to_owned(), value)),
        }
        self.send(cx);
    }
    fn send(&mut self, cx: &mut Context<Self>) {
        while self.handling.is_none()
            && let Some((key, value)) = self.events.pop_front()
        {
            // An earlier event can have removed the control.
            let Some((handler, value)) = self
                .tree
                .as_ref()
                .and_then(|tree| bind(node_at(tree, &key)?, value))
            else {
                continue;
            };
            let reply = self.program.event(handler, value);
            self.handling = Some(key);
            self._work = Self::await_tree(reply, cx);
        }
    }
    /// The program has yet to see everything that was typed here.
    fn awaits(&self, key: &str) -> bool {
        self.handling.as_deref() == Some(key) || self.events.iter().any(|(event, _)| event == key)
    }
    fn handled(&mut self, result: Result<Node, String>, cx: &mut Context<Self>) {
        let was_event = self.handling.as_deref().is_some_and(|key| !key.is_empty());
        let restarted = self.program.take_restarted();
        self.handling = None;
        match result {
            Ok(tree) => {
                self.revision = self.revision.wrapping_add(1);
                if restarted {
                    self.reset_notice = true;
                    self.events.clear();
                    self.slider_drag = None;
                    self.scene_drag = None;
                } else if was_event {
                    self.reset_notice = false;
                }
                // A pointer drag survives the new tree, with its new range.
                if let Some(drag) = self.slider_drag.as_mut() {
                    if let Some(Node::Slider { min, max, step, .. }) = node_at(&tree, &drag.key) {
                        drag.min = *min;
                        drag.max = *max;
                        drag.step = *step;
                    } else {
                        self.slider_drag = None;
                    }
                }
                if self.tree.is_none() {
                    self.motion = dither::Motion(std::time::Instant::now());
                }
                self.tree = Some(tree);
                self.error = None;
            }
            Err(error) => {
                self.error = Some(error);
                self.events.clear();
                self.slider_drag = None;
                self.scene_drag = None;
            }
        }
        self.send(cx);
        self.changed(cx);
    }
    fn slide(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let Some(drag) = &self.slider_drag else {
            return;
        };
        let Some(bounds) = self.tracks.get(&drag.key).and_then(|b| b.get()) else {
            return;
        };
        let fraction = ((x - bounds.left()).as_f32() / bounds.size.width.as_f32().max(1.))
            .clamp(0., 1.) as f64;
        let raw = drag.min + (drag.max - drag.min) * fraction;
        let value = (drag.min + ((raw - drag.min) / drag.step).round() * drag.step)
            .clamp(drag.min, drag.max);
        let key = drag.key.clone();
        self.dispatch(&key, json!(value), cx);
    }
    fn node(&mut self, node: &Node, key: String, cx: &mut Context<Self>) -> AnyElement {
        self.active.insert(key.clone());
        match node {
            Node::Column { children, gap }
            | Node::Row { children, gap }
            | Node::Grid { children, gap, .. }
            | Node::Card { children, gap } => {
                let mut layout = div().w_full().min_w_0().gap(px(*gap));
                if matches!(node, Node::Card { .. }) {
                    layout = layout
                        .p_4()
                        .rounded_xl()
                        .bg(content(0.03))
                        .border_1()
                        .border_color(content(0.08));
                }
                if let Node::Grid { columns, .. } = node {
                    let responsive =
                        ((*columns).min((self.width.get() / 180.).floor().max(1.) as usize)).max(1);
                    layout = layout.grid().grid_cols(responsive as u16);
                } else if matches!(node, Node::Row { .. }) {
                    layout = layout.flex().flex_wrap().items_start();
                } else {
                    layout = layout.flex().flex_col();
                }
                for (i, child) in children.iter().enumerate() {
                    let element = self.node(child, format!("{key}/{i}"), cx);
                    layout = layout.child(
                        div()
                            .min_w_0()
                            .when(matches!(node, Node::Row { .. }), |d| {
                                d.flex_1().min_w(px(120.))
                            })
                            .child(element),
                    );
                }
                layout.into_any_element()
            }
            Node::Text {
                text,
                size,
                color: token,
            } => {
                let font_size = match size {
                    TextSize::Caption => 11.,
                    TextSize::Small => 12.,
                    TextSize::Body => 14.,
                    TextSize::Subtitle => 17.,
                    TextSize::Title => 22.,
                    TextSize::Hero => 34.,
                };
                div()
                    .min_w_0()
                    .text_size(px(font_size))
                    .line_height(px(font_size * 1.45))
                    .text_color(color(token))
                    .when(
                        matches!(size, TextSize::Subtitle | TextSize::Title | TextSize::Hero),
                        |d| d.font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(text.clone())
                    .into_any_element()
            }
            Node::Stat {
                label,
                value,
                detail,
                color: token,
                delta,
                trend,
                lower_is_better,
            } => {
                let (delta, detail) = match (delta, detail) {
                    (Some(delta), detail) => (Some(delta.clone()), detail.clone()),
                    (None, Some(detail)) => match charts::split_delta(detail) {
                        Some((delta, rest)) => (
                            Some(delta.to_owned()),
                            (!rest.is_empty()).then(|| rest.to_owned()),
                        ),
                        None => (None, Some(detail.clone())),
                    },
                    (None, None) => (None, None),
                };
                let tint = if matches!(
                    token,
                    ThemeColor::Ink | ThemeColor::Muted | ThemeColor::Faint
                ) {
                    accent_color()
                } else {
                    color(token)
                };
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(content(0.6))
                            .truncate()
                            .child(label.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(30.))
                            .line_height(px(38.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .font_features(crate::right_panel::tabular())
                            .text_color(color(token))
                            .child(value.clone()),
                    )
                    .when(delta.is_some() || detail.is_some(), |d| {
                        d.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_x_2()
                                .children(
                                    delta.as_deref().map(|d| charts::delta(d, *lower_is_better)),
                                )
                                .children(detail.map(|detail| {
                                    div()
                                        .text_size(px(12.))
                                        .text_color(content(0.55))
                                        .child(detail)
                                })),
                        )
                    })
                    .when(trend.len() > 1, |d| {
                        d.child(
                            div()
                                .pt_2()
                                .child(charts::trend(trend.clone(), tint, self.motion)),
                        )
                    })
                    .into_any_element()
            }
            Node::Table { columns, rows } => {
                let mut table = div()
                    .id(SharedString::from(format!("visual-table-{key}")))
                    .w_full()
                    .overflow_x_scroll()
                    .flex()
                    .flex_col()
                    .text_size(px(12.));
                let count = columns.len().max(1);
                let width = (self.width.get() / count as f32).max(100.);
                let row = |cells: &[String], header: bool| {
                    div()
                        .flex()
                        .min_w(px(width * count as f32))
                        .border_b_1()
                        .border_color(content(0.08))
                        .when(header, |d| {
                            d.font_weight(FontWeight::SEMIBOLD)
                                .text_color(content(0.65))
                        })
                        .children(cells.iter().map(|cell| {
                            div()
                                .w(px(width))
                                .flex_shrink_0()
                                .px_2()
                                .py_2()
                                .child(cell.clone())
                        }))
                };
                table = table.child(row(columns, true));
                for cells in rows {
                    table = table.child(row(cells, false));
                }
                table.into_any_element()
            }
            Node::Button {
                label, disabled, ..
            } => {
                let pressed = key.clone();
                let keyboard = key.clone();
                button(SharedString::from(format!("visual-button-{key}")))
                    .debug_selector(move || format!("visual-button-{key}"))
                    .aria_label(label.clone())
                    .child(label.clone())
                    .when(*disabled, |d| d.opacity(0.4).cursor_default())
                    .when(!disabled, |d| {
                        d.on_click(cx.listener(move |this, _, _, cx| {
                            this.dispatch(&pressed, Value::Null, cx)
                        }))
                        .on_key_down(cx.listener(
                            move |this, event, _, cx| {
                                if activated(event) {
                                    this.dispatch(&keyboard, Value::Null, cx);
                                    cx.stop_propagation();
                                }
                            },
                        ))
                    })
                    .into_any_element()
            }
            Node::Toggle { label, value, .. } => {
                let next = !*value;
                let pressed = key.clone();
                let keyboard = key.clone();
                div()
                    .id(SharedString::from(format!("visual-toggle-{key}")))
                    .debug_selector(move || format!("visual-toggle-{key}"))
                    .role(Role::Switch)
                    .aria_label(label.clone())
                    .aria_toggled(if *value {
                        gpui::Toggled::True
                    } else {
                        gpui::Toggled::False
                    })
                    .focusable()
                    .tab_stop(true)
                    .flex()
                    .items_center()
                    .gap_2()
                    .py_1()
                    .cursor_pointer()
                    .child(
                        div()
                            .w(px(30.))
                            .h(px(18.))
                            .rounded_full()
                            .bg(if *value {
                                accent_color()
                            } else {
                                content(0.18)
                            })
                            .relative()
                            .child(
                                div()
                                    .absolute()
                                    .top(px(3.))
                                    .left(px(if *value { 15. } else { 3. }))
                                    .size(px(12.))
                                    .rounded_full()
                                    .bg(content(1.)),
                            ),
                    )
                    .child(label.clone())
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.dispatch(&pressed, json!(next), cx)),
                    )
                    .on_key_down(cx.listener(move |this, event, _, cx| {
                        if activated(event) {
                            this.dispatch(&keyboard, json!(next), cx);
                            cx.stop_propagation();
                        }
                    }))
                    .into_any_element()
            }
            Node::Slider {
                label,
                value,
                min,
                max,
                step,
                ..
            } => {
                let fraction =
                    ((*value - *min) / (*max - *min).max(f64::EPSILON)).clamp(0., 1.) as f32;
                let bounds = self
                    .tracks
                    .entry(key.clone())
                    .or_insert_with(|| Rc::new(Cell::new(None)))
                    .clone();
                let min = *min;
                let max = *max;
                let step = *step;
                let current = *value;
                let keyboard = key.clone();
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .min_w(px(120.))
                    .child(
                        div()
                            .flex()
                            .justify_between()
                            .gap_3()
                            .text_size(px(12.))
                            .child(label.clone())
                            .child(format_number(*value)),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("visual-slider-{key}")))
                            .debug_selector({
                                let key = key.clone();
                                move || format!("visual-slider-{key}")
                            })
                            .role(Role::Slider)
                            .aria_label(label.clone())
                            .focusable()
                            .tab_stop(true)
                            .w_full()
                            .h(px(20.))
                            .flex()
                            .items_center()
                            .relative()
                            .cursor_pointer()
                            .child(
                                canvas(move |rect, _, _| bounds.set(Some(rect)), |_, _, _, _| {})
                                    .absolute()
                                    .size_full(),
                            )
                            .child(div().w_full().h(px(4.)).rounded_full().bg(content(0.12)))
                            .child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .top(px(8.))
                                    .h(px(4.))
                                    .w(relative(fraction))
                                    .rounded_full()
                                    .bg(accent_color()),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .top(px(4.))
                                    .left(relative(fraction))
                                    .ml(px(-6.))
                                    .size(px(12.))
                                    .rounded_full()
                                    .bg(accent_color()),
                            )
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                                    this.slider_drag = Some(SliderDrag {
                                        key: key.clone(),
                                        min,
                                        max,
                                        step,
                                    });
                                    this.slide(event.position.x, cx);
                                    cx.stop_propagation();
                                }),
                            )
                            .on_key_down(cx.listener(
                                move |this, event: &gpui::KeyDownEvent, _, cx| {
                                    let next = match event.keystroke.key.as_str() {
                                        "left" | "down" => current - step,
                                        "right" | "up" => current + step,
                                        "home" => min,
                                        "end" => max,
                                        _ => return,
                                    };
                                    this.dispatch(&keyboard, json!(next.clamp(min, max)), cx);
                                    cx.stop_propagation();
                                },
                            )),
                    )
                    .into_any_element()
            }
            Node::Tabs {
                labels, selected, ..
            } => {
                let mut tabs = div().flex().flex_wrap().gap_1();
                for (i, label) in labels.iter().enumerate() {
                    let pressed = key.clone();
                    let keyboard = key.clone();
                    tabs =
                        tabs.child(
                            tab_button(
                                SharedString::from(format!("visual-tab-{key}-{i}")),
                                i == *selected,
                            )
                            .debug_selector({
                                let key = key.clone();
                                move || format!("visual-tab-{key}-{i}")
                            })
                            .aria_label(label.clone())
                            .aria_toggled(if i == *selected {
                                gpui::Toggled::True
                            } else {
                                gpui::Toggled::False
                            })
                            .child(label.clone())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.dispatch(&pressed, json!(i), cx)
                            }))
                            .on_key_down(cx.listener(
                                move |this, event, _, cx| {
                                    if activated(event) {
                                        this.dispatch(&keyboard, json!(i), cx);
                                        cx.stop_propagation();
                                    }
                                },
                            )),
                        );
                }
                tabs.into_any_element()
            }
            Node::Input {
                label,
                value,
                placeholder,
                ..
            } => {
                if !self.inputs.contains_key(&key) {
                    let input = cx.new(|cx| {
                        let mut input = crate::input::Input::field(
                            label.clone(),
                            placeholder.clone().unwrap_or_default(),
                            content(0.4),
                            cx,
                        );
                        input.set_max_chars(4096);
                        input.set_text(value.clone(), cx);
                        input
                    });
                    let changed_key = key.clone();
                    let subscription =
                        cx.subscribe(&input, move |this, input, _: &crate::input::Changed, cx| {
                            let value = input.read(cx).content.to_string();
                            let Some(slot) = this.inputs.get_mut(&changed_key) else {
                                return;
                            };
                            if value == slot.source_value {
                                return;
                            }
                            slot.source_value = value.clone();
                            this.dispatch(&changed_key, json!(value), cx);
                        });
                    self.inputs.insert(
                        key.clone(),
                        InputSlot {
                            input,
                            source_value: value.clone(),
                            _subscription: subscription,
                        },
                    );
                }
                let awaits = self.awaits(&key);
                let slot = self.inputs.get_mut(&key).unwrap();
                // The tree is behind while typing is on its way to the program.
                if !awaits {
                    slot.source_value = value.clone();
                    if slot.input.read(cx).content.as_ref() != value {
                        slot.input
                            .update(cx, |input, cx| input.set_text(value.clone(), cx));
                    }
                }
                // The placeholder says what to type; the label stays for
                // assistive technology only.
                div()
                    .id(SharedString::from(format!("visual-input-{key}")))
                    .debug_selector({
                        let key = key.clone();
                        move || format!("visual-input-{key}")
                    })
                    .aria_label(label.clone())
                    .min_w_0()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .border_color(content(0.14))
                    .child(slot.input.clone())
                    .into_any_element()
            }
            Node::Select {
                label,
                options,
                selected,
                ..
            } => {
                // The options name themselves; the label stays for assistive
                // technology only.
                let mut choices = div()
                    .id(SharedString::from(format!("visual-select-{key}")))
                    .role(Role::Group)
                    .aria_label(label.clone())
                    .flex()
                    .flex_wrap()
                    .gap_1();
                for (i, option) in options.iter().enumerate() {
                    let pressed = key.clone();
                    let keyboard = key.clone();
                    choices = choices.child(
                        button(SharedString::from(format!("visual-option-{key}-{i}")))
                            .debug_selector({
                                let key = key.clone();
                                move || format!("visual-option-{key}-{i}")
                            })
                            .aria_label(option.clone())
                            .child(option.clone())
                            .when(i == *selected, |d| {
                                d.bg(content(0.09))
                                    .border_color(accent_color())
                                    .text_color(content(1.))
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.dispatch(&pressed, json!(i), cx)
                            }))
                            .on_key_down(cx.listener(move |this, event, _, cx| {
                                if activated(event) {
                                    this.dispatch(&keyboard, json!(i), cx);
                                    cx.stop_propagation();
                                }
                            })),
                    );
                }
                choices.into_any_element()
            }
            Node::Chart {
                chart_type,
                series,
                labels,
                height,
            } => charts::chart(
                *chart_type,
                series.clone(),
                labels.clone(),
                *height,
                self.motion,
                format!("visual-chart-{key}").into(),
            ),
            Node::Gauge {
                label,
                value,
                min,
                max,
                unit,
                color: token,
            } => charts::gauge(
                label.clone(),
                *value,
                *min,
                *max,
                unit.clone(),
                *token,
                self.motion,
            ),
            Node::Donut {
                slices,
                label,
                value,
            } => charts::donut(
                slices.clone(),
                label.clone(),
                value.clone(),
                self.motion,
                format!("visual-donut-{key}").into(),
            ),
            Node::Heatmap {
                values,
                rows,
                columns,
                color: token,
            } => charts::heatmap(
                values.clone(),
                rows.clone(),
                columns.clone(),
                *token,
                self.motion,
                format!("visual-heatmap-{key}").into(),
            ),
            Node::Progress {
                label,
                value,
                max,
                detail,
                color: token,
            } => charts::progress(
                label.clone(),
                *value,
                *max,
                detail.clone(),
                *token,
                self.motion,
            ),
            Node::Canvas {
                width,
                height,
                shapes,
            } => drawing(*width, *height, shapes.clone()),
            Node::Scene {
                width: _,
                height,
                objects,
                camera,
            } => self.scene(key, *height, objects.clone(), camera.clone(), cx),
        }
    }
    fn scene(
        &mut self,
        key: String,
        height: f32,
        objects: Vec<SceneObject>,
        camera: Camera,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let orbit = *self.orbits.entry(key.clone()).or_default();
        let wheel_key = key.clone();
        let reset_key = key.clone();
        let keyboard_key = key.clone();
        let reset_keyboard = key.clone();
        let cache = self.scene_cache.entry(key.clone()).or_default().clone();
        let revision = self.revision;
        div()
            .flex()
            .flex_col()
            .gap_1()
            .w_full()
            .child(
                div()
                    .id(SharedString::from(format!("visual-scene-{key}")))
                    .debug_selector({
                        let key = key.clone();
                        move || format!("visual-scene-{key}")
                    })
                    .w_full()
                    .focusable()
                    .tab_stop(true)
                    .aria_label("三维场景。用方向键旋转，加减键缩放，按 0 重置视角")
                    .h(px(height))
                    .overflow_hidden()
                    .rounded_lg()
                    .border_1()
                    .border_color(content(0.08))
                    .cursor(gpui::CursorStyle::OpenHand)
                    .child(
                        canvas(
                            |_, _, _| {},
                            move |bounds, _, window, _| {
                                let dimensions =
                                    [bounds.size.width.as_f32(), bounds.size.height.as_f32()];
                                let mut cached = cache.borrow_mut();
                                if cached.as_ref().is_none_or(|c| {
                                    c.revision != revision
                                        || c.dimensions != dimensions
                                        || c.orbit != orbit
                                }) {
                                    *cached = Some(SceneCache {
                                        revision,
                                        dimensions,
                                        orbit,
                                        projection: Rc::new(scene::project(
                                            &objects,
                                            &camera,
                                            orbit,
                                            dimensions[0],
                                            dimensions[1],
                                        )),
                                    });
                                }
                                let projection = cached.as_ref().unwrap().projection.clone();
                                drop(cached);
                                window.with_content_mask(
                                    Some(gpui::ContentMask { bounds }),
                                    |window| {
                                        for surface in &projection.order {
                                            match surface {
                                                scene::Surface::Face(index) => {
                                                    let face = &projection.faces[*index];
                                                    let mut fill = color(&face.color);
                                                    fill.l *= face.light;
                                                    paint_path(
                                                        &face.points,
                                                        bounds.origin,
                                                        1.,
                                                        0.,
                                                        true,
                                                        fill,
                                                        window,
                                                    );
                                                }
                                                scene::Surface::Stroke(index) => {
                                                    let stroke = &projection.strokes[*index];
                                                    paint_path(
                                                        &stroke.points,
                                                        bounds.origin,
                                                        1.,
                                                        stroke.width,
                                                        false,
                                                        color(&stroke.color),
                                                        window,
                                                    );
                                                }
                                            }
                                        }
                                    },
                                );
                            },
                        )
                        .size_full(),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                            this.scene_drag = Some((key.clone(), event.position));
                            cx.stop_propagation();
                        }),
                    )
                    .on_scroll_wheel(cx.listener(
                        move |this, event: &gpui::ScrollWheelEvent, _, cx| {
                            // Modifier zoom leaves ordinary transcript scrolling available.
                            if event.modifiers.control || event.modifiers.platform {
                                let orbit = this.orbits.entry(wheel_key.clone()).or_default();
                                orbit.zoom = (orbit.zoom
                                    * (event.delta.pixel_delta(px(16.)).y.as_f32() * 0.008).exp())
                                .clamp(0.15, 8.);
                                cx.notify();
                                cx.stop_propagation();
                            }
                        },
                    ))
                    .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
                        let orbit = this.orbits.entry(keyboard_key.clone()).or_default();
                        match event.keystroke.key.as_str() {
                            "left" => orbit.yaw -= 0.12,
                            "right" => orbit.yaw += 0.12,
                            "up" => orbit.pitch = (orbit.pitch - 0.12).max(-1.45),
                            "down" => orbit.pitch = (orbit.pitch + 0.12).min(1.45),
                            "+" | "=" => orbit.zoom = (orbit.zoom / 1.2).max(0.15),
                            "-" => orbit.zoom = (orbit.zoom * 1.2).min(8.),
                            "0" => *orbit = scene::Orbit::default(),
                            _ => return,
                        }
                        cx.notify();
                        cx.stop_propagation();
                    })),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(11.))
                    .text_color(content(0.45))
                    .child(div().flex_1().child("拖动旋转 · 按住 ⌘/Ctrl 并滚动缩放"))
                    .child(
                        button(SharedString::from(format!(
                            "visual-camera-reset-{reset_key}"
                        )))
                        .aria_label("重置场景视角")
                        .child("重置视角")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.orbits.remove(&reset_key);
                            cx.notify();
                        }))
                        .on_key_down(cx.listener(
                            move |this, event, _, cx| {
                                if activated(event) {
                                    this.orbits.remove(&reset_keyboard);
                                    cx.notify();
                                    cx.stop_propagation();
                                }
                            },
                        )),
                    ),
            )
            .into_any_element()
    }
}

impl Render for VisualView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_live(cx);
        let title = self.document.title.clone();
        let tree = self.tree.clone();
        let width = self.width.clone();
        let entity = cx.entity().downgrade();
        self.active.clear();
        let body = if let Some(tree) = tree {
            self.node(&tree, "root".into(), cx)
        } else {
            div().into_any_element()
        };
        self.inputs.retain(|key, _| self.active.contains(key));
        self.tracks.retain(|key, _| self.active.contains(key));
        self.orbits.retain(|key, _| self.active.contains(key));
        self.scene_cache.retain(|key, _| self.active.contains(key));
        let height_key = self.height_key;
        let drawn = self.tree.is_some();
        let starting = (!drawn && self.error.is_none()).then(|| {
            DRAWN
                .with_borrow(|heights| heights.get(&height_key).copied())
                .unwrap_or(UNKNOWN_HEIGHT)
        });
        let inline = self.inline.clone();
        // A visual in its own row is titled; placed in prose, it is captioned.
        let header = inline.is_none().then(|| {
            div()
                .min_w_0()
                .font_weight(FontWeight::SEMIBOLD)
                .child(title)
        });
        div()
            .id("native-session-visual")
            .debug_selector(|| "native-session-visual".into())
            .relative()
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap_3()
            .text_size(px(13.))
            .text_color(content(1.))
            .child(
                canvas(
                    move |bounds, _, cx| {
                        let old = (width.get() / 180.).floor();
                        width.set(bounds.size.width.as_f32());
                        if old != (width.get() / 180.).floor() {
                            let _ = entity.update(cx, |this, cx| this.changed(cx));
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .w_full()
                .h(px(1.)),
            )
            .children(header)
            .children(self.error.iter().map(|error| {
                div()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(color(&ThemeColor::Negative))
                    .text_size(px(12.))
                    .text_color(color(&ThemeColor::Negative))
                    .child(format!("图表更新失败：{error}"))
            }))
            .when(self.reset_notice, |d| {
                d.child(
                    div()
                        .id("visual-reset-notice")
                        .debug_selector(|| "visual-reset-notice".into())
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .border_1()
                        .border_color(color(&ThemeColor::Warning))
                        .text_size(px(12.))
                        .text_color(color(&ThemeColor::Warning))
                        .child("交互状态因超出同时运行上限已重置，请重新操作。"),
                )
            })
            .child(
                div()
                    .id("visual-content")
                    .debug_selector(|| "visual-content".into())
                    .relative()
                    .w_full()
                    .min_w_0()
                    .flex_shrink_0()
                    .when_some(starting, |d, height| d.min_h(px(height)))
                    .when(drawn, |d| {
                        d.child(
                            canvas(
                                move |bounds, _, _| {
                                    DRAWN.with_borrow_mut(|heights| {
                                        if heights.len() >= HEIGHTS
                                            && !heights.contains_key(&height_key)
                                        {
                                            heights.clear();
                                        }
                                        heights.insert(height_key, bounds.size.height.as_f32());
                                    })
                                },
                                |_, _, _, _| {},
                            )
                            .absolute()
                            .size_full(),
                        )
                    })
                    .child(body),
            )
            .children(inline.as_ref().filter(|c| !c.is_empty()).map(|caption| {
                div()
                    .text_size(px(12.))
                    .text_color(content(0.5))
                    .child(caption.clone())
            }))
            .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, cx| {
                if !event.dragging() {
                    this.slider_drag = None;
                    this.scene_drag = None;
                    return;
                }
                if this.slider_drag.is_some() {
                    this.slide(event.position.x, cx);
                    cx.stop_propagation();
                }
                if let Some((key, last)) = &mut this.scene_drag {
                    let delta = event.position - *last;
                    *last = event.position;
                    let orbit = this.orbits.entry(key.clone()).or_default();
                    orbit.yaw += delta.x.as_f32() * 0.01;
                    orbit.pitch = (orbit.pitch + delta.y.as_f32() * 0.01).clamp(-1.45, 1.45);
                    cx.notify();
                    cx.stop_propagation();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| {
                    this.slider_drag = None;
                    this.scene_drag = None;
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| {
                    this.slider_drag = None;
                    this.scene_drag = None;
                }),
            )
    }
}

/// The handler that now belongs to a control, and the value it accepts.
fn bind(node: &Node, value: Value) -> Option<(String, Value)> {
    let (handler, accepted) = match node {
        Node::Button {
            handler, disabled, ..
        } => (handler, !disabled && value.is_null()),
        Node::Toggle { handler, .. } => (handler, value.is_boolean()),
        Node::Input { handler, .. } => (handler, value.is_string()),
        Node::Select {
            handler, options, ..
        } => (
            handler,
            value.as_u64().is_some_and(|i| i < options.len() as u64),
        ),
        Node::Tabs {
            handler, labels, ..
        } => (
            handler,
            value.as_u64().is_some_and(|i| i < labels.len() as u64),
        ),
        Node::Slider {
            handler, min, max, ..
        } => {
            // The range can have changed since the pointer moved.
            let value = value.as_f64()?.max(*min).min(*max);
            return Some((handler.clone(), json!(value)));
        }
        _ => return None,
    };
    accepted.then(|| (handler.clone(), value))
}

fn node_at<'a>(mut node: &'a Node, key: &str) -> Option<&'a Node> {
    let mut parts = key.split('/');
    if parts.next() != Some("root") {
        return None;
    }
    for part in parts {
        let index = part.parse::<usize>().ok()?;
        node = match node {
            Node::Column { children, .. }
            | Node::Row { children, .. }
            | Node::Grid { children, .. }
            | Node::Card { children, .. } => children.get(index)?,
            _ => return None,
        };
    }
    Some(node)
}

fn format_number(value: f64) -> String {
    if value.abs() >= 1_000_000. {
        format!("{:.1}m", value / 1_000_000.)
    } else if value.abs() >= 10_000. {
        format!("{:.1}k", value / 1_000.)
    } else if value.fract().abs() < 0.00001 {
        format!("{value:.0}")
    } else {
        format!("{value:.2}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned()
    }
}
fn paint_path(
    points: &[[f32; 2]],
    origin: Point<Pixels>,
    scale: f32,
    width: f32,
    closed: bool,
    color: Hsla,
    window: &mut Window,
) {
    if points.is_empty() {
        return;
    }
    let mut path = if closed {
        PathBuilder::fill()
    } else {
        PathBuilder::stroke(px(width))
    };
    for (i, p) in points.iter().enumerate() {
        let p = origin + point(px(p[0] * scale), px(p[1] * scale));
        if i == 0 {
            path.move_to(p);
        } else {
            path.line_to(p);
        }
    }
    if closed {
        path.close();
    }
    if let Ok(path) = path.build() {
        window.paint_path(path, color);
    }
}
fn paint_label(
    text: String,
    at: Point<Pixels>,
    token: &ThemeColor,
    font_size: f32,
    window: &mut Window,
    cx: &mut gpui::App,
) {
    let style = window.text_style();
    let run = gpui::TextRun {
        len: text.len(),
        font: style.font(),
        color: color(token),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let line = window
        .text_system()
        .shape_line(text.into(), px(font_size), &[run], None);
    // A label's y is its baseline, as in SVG text and canvas fillText. A line
    // box of ascent + descent has no padding, so its top is one ascent above
    // the baseline.
    let _ = line.paint(
        at - point(px(0.), line.ascent),
        line.ascent + line.descent,
        gpui::TextAlign::Left,
        None,
        window,
        cx,
    );
}
fn drawing(width: f32, height: f32, shapes: Vec<Shape>) -> AnyElement {
    div()
        .w_full()
        .aspect_ratio(width / height)
        .max_h(px(height))
        .overflow_hidden()
        .child(
            canvas(
                |_, _, _| {},
                move |bounds, _, window, cx| {
                    let scale = (bounds.size.width.as_f32() / width)
                        .min(bounds.size.height.as_f32() / height);
                    let origin = bounds.origin
                        + point(
                            px((bounds.size.width.as_f32() - width * scale) / 2.),
                            px(0.),
                        );
                    window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
                        for shape in &shapes {
                            match shape {
                                Shape::Rect {
                                    x,
                                    y,
                                    width,
                                    height,
                                    color: token,
                                } => window.paint_quad(fill(
                                    Bounds::new(
                                        origin + point(px(x * scale), px(y * scale)),
                                        size(px(width * scale), px(height * scale)),
                                    ),
                                    color(token),
                                )),
                                Shape::Circle {
                                    x,
                                    y,
                                    radius,
                                    color: token,
                                } => {
                                    let points = (0..48)
                                        .map(|i| {
                                            let a = i as f32 * std::f32::consts::TAU / 48.;
                                            [x + radius * a.cos(), y + radius * a.sin()]
                                        })
                                        .collect::<Vec<_>>();
                                    paint_path(
                                        &points,
                                        origin,
                                        scale,
                                        0.,
                                        true,
                                        color(token),
                                        window,
                                    );
                                }
                                Shape::Line {
                                    x1,
                                    y1,
                                    x2,
                                    y2,
                                    width,
                                    color: token,
                                } => paint_path(
                                    &[[*x1, *y1], [*x2, *y2]],
                                    origin,
                                    scale,
                                    width * scale,
                                    false,
                                    color(token),
                                    window,
                                ),
                                Shape::Polyline {
                                    points,
                                    width,
                                    color: token,
                                } => paint_path(
                                    points,
                                    origin,
                                    scale,
                                    width * scale,
                                    false,
                                    color(token),
                                    window,
                                ),
                                Shape::Label {
                                    x,
                                    y,
                                    text,
                                    color: token,
                                } => paint_label(
                                    text.clone(),
                                    origin + point(px(x * scale), px(y * scale)),
                                    token,
                                    12. * scale.max(0.7),
                                    window,
                                    cx,
                                ),
                            }
                        }
                    });
                },
            )
            .size_full(),
        )
        .into_any_element()
}
