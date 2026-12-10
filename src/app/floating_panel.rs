use gpui::{
    AnyElement, App, Bounds, Div, Element, ElementId, GlobalElementId, InspectorElementId,
    InteractiveElement, IntoElement, LayoutId, Pixels, Stateful, Window, point, px,
};

/// Keeps a window-local panel at its fixed, centered position. Settings, image
/// properties and image preview are in-window modals, not movable windows, so
/// this type deliberately exposes no drag gesture.
#[derive(Default)]
pub(super) struct FloatingPanel;

impl FloatingPanel {
    pub(super) fn wrap(&self, panel: Stateful<Div>, reserved_top: Pixels) -> impl IntoElement {
        PositionedPanel {
            // The backdrop below the panel owns the titlebar drag strip. When the
            // window is short enough that the centered panel reaches that strip,
            // the panel's top edge must still hit the panel, not the window drag
            // area. This parent hitbox only blocks the surface behind it; the
            // panel's own child hitboxes stay on top and keep their input.
            panel: panel.occlude().into_any_element(),
            reserved_top,
        }
    }
}

struct PositionedPanel {
    panel: AnyElement,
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
        // Keep the fixed, centered panel inside the usable arena and below the
        // native titlebar on windows small enough for it to reach an edge.
        let min = point(
            (arena.left() - bounds.left()).min(zero),
            (arena.top().max(self.reserved_top) - bounds.top()).min(zero),
        );
        let max = point(
            (arena.right() - bounds.right()).max(zero),
            (arena.bottom() - bounds.bottom()).max(zero),
        );
        let offset = point(zero.clamp(min.x, max.x), zero.clamp(min.y, max.y));
        window.with_element_offset(offset, |window| self.panel.prepaint(window, cx));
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
    }
}
