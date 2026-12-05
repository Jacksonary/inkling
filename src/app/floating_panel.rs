use std::{cell::Cell, rc::Rc};

use gpui::{
    AnyElement, App, Bounds, CursorStyle, DispatchPhase, Div, Element, ElementId, GlobalElementId,
    InspectorElementId, IntoElement, LayoutId, MouseButton, MouseMoveEvent, MouseUpEvent, Pixels,
    Point, Stateful, Window, point, prelude::*, px,
};

/// Keeps a panel's default layout and moves its content and hitboxes together.
#[derive(Default)]
pub(super) struct FloatingPanel(Rc<Cell<Placement>>);

#[derive(Clone, Copy, Default)]
struct Placement {
    offset: Point<Pixels>,
    min: Point<Pixels>,
    max: Point<Pixels>,
    press: Option<(Point<Pixels>, Point<Pixels>)>,
}

impl Placement {
    fn move_to(&mut self, offset: Point<Pixels>) {
        self.offset = point(
            offset.x.clamp(self.min.x, self.max.x),
            offset.y.clamp(self.min.y, self.max.y),
        );
    }
}

impl FloatingPanel {
    pub(super) fn reset(&self) {
        self.0.set(Placement::default());
    }

    pub(super) fn handle(&self, area: Stateful<Div>) -> Stateful<Div> {
        let state = self.0.clone();
        area.cursor(CursorStyle::OpenHand).on_mouse_down(
            MouseButton::Left,
            move |event, window, cx| {
                let mut placement = state.get();
                placement.press = Some((event.position, placement.offset));
                state.set(placement);
                // A handle press must not take focus from the input in the panel.
                window.prevent_default();
                cx.stop_propagation();
                window.refresh();
            },
        )
    }

    pub(super) fn wrap(&self, panel: Stateful<Div>, reserved_top: Pixels) -> impl IntoElement {
        PositionedPanel {
            panel: panel.into_any_element(),
            state: self.0.clone(),
            reserved_top,
        }
    }
}

struct PositionedPanel {
    panel: AnyElement,
    state: Rc<Cell<Placement>>,
    reserved_top: Pixels,
}

impl IntoElement for PositionedPanel {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for PositionedPanel {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.panel.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let arena = window.content_mask().bounds;
        let zero = px(0.);
        let mut placement = self.state.get();
        // Reserve the real window titlebar, and preserve the centered layout
        // on small windows where the panel already occupies all available room.
        placement.min = point(
            (arena.left() - bounds.left()).min(zero),
            (arena.top().max(self.reserved_top) - bounds.top()).min(zero),
        );
        placement.max = point(
            (arena.right() - bounds.right()).max(zero),
            (arena.bottom() - bounds.bottom()).max(zero),
        );
        placement.move_to(placement.offset);
        self.state.set(placement);
        window.with_element_offset(placement.offset, |window| self.panel.prepaint(window, cx));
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
        self.panel.paint(window, cx);
        if self.state.get().press.is_some() {
            window.set_window_cursor_style(CursorStyle::ClosedHand);
        }
        // Listen at window scope so dragging survives fast moves out of the
        // handle, including when the panel reaches an edge of its arena.
        let state = self.state.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if phase != DispatchPhase::Capture {
                return;
            }
            let mut placement = state.get();
            let Some((origin, offset)) = placement.press else {
                return;
            };
            if event.dragging() {
                placement.move_to(offset + event.position - origin);
                cx.stop_propagation();
            } else {
                placement.press = None;
            }
            state.set(placement);
            window.refresh();
        });

        let state = self.state.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
            if phase != DispatchPhase::Capture || event.button != MouseButton::Left {
                return;
            }
            let mut placement = state.get();
            if let Some((origin, offset)) = placement.press.take() {
                placement.move_to(offset + event.position - origin);
                state.set(placement);
                cx.stop_propagation();
                window.refresh();
            }
        });
    }
}
