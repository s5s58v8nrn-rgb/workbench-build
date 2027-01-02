//! Draws small endless loops over a cached view instead of inside it.
//!
//! GPUI redraws a cached view, and everything in it, whenever anything inside
//! it changes. A 12px spinner in the sidebar therefore rebuilt every visible
//! session card, 30 times a second, for as long as one session was working.
//!
//! [`capture`] wraps the cached view's contents. While they paint, a loop
//! hands its painter to the wrapper with [`paint`] instead of drawing. The
//! [`LoopLayer`] mounted right after the cached view then draws those loops,
//! at the same place and clip, on every frame. Their clock leases belong to
//! the layer, so a step repaints the loops and reuses the view beneath them.
//!
//! The layer sits above the whole view and knows nothing of inherited
//! opacity. Loops that something in the same view may cover, or that fade
//! with an ancestor, go through [`inline`] and draw in place as before.
use gpui::{
    AnyElement, App, Bounds, ContentMask, Context, Element, ElementId, GlobalElementId,
    InspectorElementId, IntoElement, LayoutId, Pixels, Render, Window, canvas, prelude::*,
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

type Painter = Rc<dyn Fn(Bounds<Pixels>, &mut Window, &mut App)>;

struct Mark {
    bounds: Bounds<Pixels>,
    mask: ContentMask<Pixels>,
    paint: Painter,
}

/// The loops a view held when it last painted.
#[derive(Clone, Default)]
pub(crate) struct Marks(Rc<RefCell<Vec<Mark>>>);

thread_local! {
    /// The wrappers being painted, innermost last. `None` draws in place.
    static CAPTURING: RefCell<Vec<Option<Marks>>> = const { RefCell::new(Vec::new()) };
    /// The part of a fading scroll area its edge fades leave untouched.
    static UNFADED: Cell<Option<Bounds<Pixels>>> = const { Cell::new(None) };
}

/// Ends the innermost wrapper, also when painting its contents panics.
struct Capturing;
impl Capturing {
    fn begin(marks: Option<Marks>) -> Self {
        CAPTURING.with_borrow_mut(|stack| stack.push(marks));
        Self
    }
}
impl Drop for Capturing {
    fn drop(&mut self) {
        CAPTURING.with_borrow_mut(|stack| {
            stack.pop();
        });
    }
}

/// Draws one frame of a loop: on the layer over the enclosing [`capture`],
/// or right here outside of one. `painter` asks [`crate::pulse`] for its next
/// frame itself, so the lease goes to whichever view draws it.
pub(crate) fn paint(
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
    painter: impl Fn(Bounds<Pixels>, &mut Window, &mut App) + 'static,
) {
    let marks = CAPTURING.with_borrow(|stack| stack.last().cloned().flatten());
    let faded = UNFADED
        .get()
        .is_some_and(|clear| bounds.top() < clear.top() || bounds.bottom() > clear.bottom());
    match marks {
        Some(marks) if !faded => marks.0.borrow_mut().push(Mark {
            bounds,
            mask: window.content_mask(),
            paint: Rc::new(painter),
        }),
        _ => painter(bounds, window, cx),
    }
}

/// Loops outside `clear` draw in place until [`end_fade`], where the edge
/// fades of the scroll area reach them.
pub(crate) fn begin_fade(clear: Bounds<Pixels>) {
    UNFADED.set(Some(clear));
}
pub(crate) fn end_fade() {
    UNFADED.set(None);
}

/// Collects the loops in `child` for the [`LoopLayer`] that owns `marks`.
pub(crate) fn capture(marks: Marks, child: impl IntoElement) -> AnyElement {
    Scope {
        marks: Some(marks),
        child: child.into_any_element(),
    }
    .into_any_element()
}

/// Draws the loops in `child` in place, within any [`capture`].
pub(crate) fn inline(child: impl IntoElement) -> AnyElement {
    Scope {
        marks: None,
        child: child.into_any_element(),
    }
    .into_any_element()
}

struct Scope {
    marks: Option<Marks>,
    child: AnyElement,
}
impl IntoElement for Scope {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}
impl Element for Scope {
    type RequestLayoutState = ();
    type PrepaintState = ();
    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }
    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }
    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.prepaint(window, cx);
    }
    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(marks) = &self.marks {
            marks.0.borrow_mut().clear();
        }
        let _capturing = Capturing::begin(self.marks.clone());
        self.child.paint(window, cx);
    }
}

/// Draws the loops its `marks` collected. Mount it uncached as the next
/// sibling of the cached view, so it follows that view on every frame.
pub(crate) struct LoopLayer {
    marks: Marks,
}
impl LoopLayer {
    pub(crate) fn new() -> Self {
        Self {
            marks: Marks::default(),
        }
    }
    pub(crate) fn marks(&self) -> Marks {
        self.marks.clone()
    }
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.marks.0.borrow().len()
    }
}
impl Render for LoopLayer {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let marks = self.marks.clone();
        canvas(
            |_, _, _| {},
            move |_, _, window, cx| {
                for mark in marks.0.borrow().iter() {
                    let mask = ContentMask {
                        bounds: mark.mask.bounds,
                    };
                    window.with_content_mask(Some(mask), |window| {
                        (mark.paint)(mark.bounds, window, cx)
                    });
                }
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pulse::{self, Rate};
    use gpui::{Entity, StyleRefinement, TestAppContext, div, px};
    use std::time::Duration;

    #[derive(Clone, Copy, PartialEq)]
    enum Place {
        Lifted,
        Inline,
        Faded,
    }

    struct Panel {
        marks: Marks,
        place: Place,
        renders: usize,
        steps: Rc<Cell<usize>>,
    }
    impl Render for Panel {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.renders += 1;
            let steps = self.steps.clone();
            let faded = self.place == Place::Faded;
            let spinner = canvas(
                |_, _, _| {},
                move |bounds, _, window, cx| {
                    if faded {
                        begin_fade(Bounds::new(
                            bounds.origin + gpui::point(px(0.), px(1.)),
                            bounds.size,
                        ));
                    }
                    let steps = steps.clone();
                    paint(bounds, window, cx, move |bounds, window, cx| {
                        pulse::request(Rate::Smooth, window, cx);
                        steps.set(steps.get() + 1);
                        window.paint_quad(gpui::fill(bounds, gpui::white()));
                    });
                    end_fade();
                },
            )
            .size(px(12.));
            let content = div().size_full().child(spinner);
            let content = if self.place == Place::Inline {
                inline(content)
            } else {
                content.into_any_element()
            };
            capture(self.marks.clone(), content)
        }
    }

    struct Root {
        panel: Entity<Panel>,
        layer: Entity<LoopLayer>,
        shown: bool,
    }
    impl Render for Root {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().relative().size_full().when(self.shown, |d| {
                d.child(
                    self.panel
                        .clone()
                        .cached(StyleRefinement::default().size_full()),
                )
                .child(self.layer.clone())
            })
        }
    }

    /// How often the panel rendered and the loop stepped over a second, after
    /// the first frame.
    fn run(place: Place, cx: &mut TestAppContext) -> (usize, usize, usize) {
        cx.update(|cx| cx.set_reduce_motion(false));
        let steps = Rc::new(Cell::new(0));
        let (root, cx) = cx.add_window_view(|_, cx| {
            let layer = cx.new(|_| LoopLayer::new());
            let marks = layer.read(cx).marks();
            let steps = steps.clone();
            Root {
                panel: cx.new(|_| Panel {
                    marks,
                    place,
                    renders: 0,
                    steps,
                }),
                layer,
                shown: true,
            }
        });
        cx.run_until_parked();
        let panel = root.read_with(cx, |root, _| root.panel.clone());
        let layer = root.read_with(cx, |root, _| root.layer.clone());
        let before = (panel.read_with(cx, |p, _| p.renders), steps.get());
        for _ in 0..40 {
            cx.executor().advance_clock(Duration::from_millis(33));
            cx.run_until_parked();
        }
        let counts = (
            panel.read_with(cx, |p, _| p.renders) - before.0,
            steps.get() - before.1,
            layer.read_with(cx, |layer, _| layer.len()),
        );
        // Unmounted, nothing keeps the clock awake.
        root.update(cx, |root, cx| {
            root.shown = false;
            cx.notify();
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        cx.update(|_, cx| assert!(!pulse::running(cx)));
        counts
    }

    #[gpui::test]
    fn a_lifted_loop_steps_without_rendering_the_view_beneath(cx: &mut TestAppContext) {
        let (renders, steps, marks) = run(Place::Lifted, cx);
        assert_eq!(renders, 0, "the cached panel must be reused");
        assert!(steps > 2, "the loop must keep moving, stepped {steps}");
        assert_eq!(marks, 1, "repainting must not collect a loop twice");
    }

    #[gpui::test]
    fn covered_or_faded_loops_draw_in_place(cx: &mut TestAppContext) {
        for place in [Place::Inline, Place::Faded] {
            let (renders, steps, marks) = run(place, cx);
            assert!(renders > 2, "an in-place loop repaints its own view");
            assert!(steps > 2);
            assert_eq!(marks, 0);
        }
    }
}
