//! A small vertical scrollbar overlay shared by the document surfaces.
//!
//! The component owns no scroll state. It reads a positive
//! `(offset, max_offset)` pair from its owner after layout, maps pointer travel
//! through that range, and sends the result back through `scroll_to`. This keeps
//! native editor canvas and the virtualized Reader on the same
//! pointer behavior without coupling this module to any of them.
//!
//! The parent must be `position: relative`; the element places itself against
//! the parent's right edge and fills its height. Its mouse hitbox is a 12 px
//! strip, while the painted track and thumb stay narrow. The hitbox uses normal
//! hit-test behavior, so wheel events still reach the scrollable sibling below.

use std::{
    cell::RefCell,
    collections::HashMap,
    rc::Rc,
    sync::{Mutex, OnceLock},
};

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, Context, CursorStyle, DispatchPhase, Element, ElementId, Entity,
    GlobalElementId, Hitbox, HitboxBehavior, HitboxId, Hsla, InspectorElementId, IntoElement,
    LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Role, ScrollEvent,
    Style, StyleRefinement, Styled, Window, fill, point, px, size,
};

/// The pointer target. The painted bar is narrower; this gives a comfortable
/// grab zone without taking text selection away from the document column.
const HOT_ZONE_WIDTH: f32 = 12.;
/// Painted track / thumb width, right-aligned inside the hot zone.
const BAR_WIDTH: f32 = 5.;
const BAR_RIGHT_INSET: f32 = 3.;
const TRACK_INSET_Y: f32 = 4.;
/// A thumb this tall is still useful to grab in very long documents.
const MIN_THUMB_HEIGHT: f32 = 24.;
/// Below half a pixel there is nothing meaningful to scroll.
const MIN_OVERFLOW: f32 = 0.5;

/// Positive viewport offset and positive maximum offset.
pub(crate) type ScrollMetrics = (f32, f32);

type MetricsFn<T> = Rc<dyn Fn(&mut T, &mut Context<T>) -> ScrollMetrics>;
type ScrollToFn<T> = Rc<dyn Fn(&mut T, f32, &mut Window, &mut Context<T>)>;
type DragChangedFn<T> = Rc<dyn Fn(&mut T, bool, &mut Context<T>)>;

/// Viewport state shared by the two projections of a single open tab. The
/// source header line identifies the table until the editor rebuilds its index.
#[derive(Clone, Default)]
pub(crate) struct TableScroll(Rc<RefCell<TableScrollInner>>);

#[derive(Default)]
struct TableScrollInner {
    offsets: HashMap<usize, f32>,
    drag: Option<(usize, f32)>,
}

impl TableScroll {
    pub(crate) fn offset(&self, header: usize) -> f32 {
        self.0.borrow().offsets.get(&header).copied().unwrap_or(0.)
    }

    pub(crate) fn set(&self, header: usize, offset: f32) {
        let mut inner = self.0.borrow_mut();
        if offset == 0. {
            inner.offsets.remove(&header);
        } else {
            inner.offsets.insert(header, offset);
        }
    }

    pub(crate) fn clear(&self) {
        *self.0.borrow_mut() = TableScrollInner::default();
    }

    pub(crate) fn cancel_drag(&self) {
        self.0.borrow_mut().drag = None;
    }

    pub(crate) fn scroll_wheel(
        &self,
        header: usize,
        max: f32,
        event: &ScrollEvent,
        line_height: Pixels,
    ) -> bool {
        if max <= MIN_OVERFLOW {
            return false;
        }
        let delta = event.delta.pixel_delta(line_height);
        let dx = if event.modifiers.shift && delta.x == px(0.) {
            delta.y
        } else {
            delta.x
        };
        if dx == px(0.) || (!event.modifiers.shift && delta.x.abs() < delta.y.abs()) {
            return false;
        }
        self.set(header, (self.offset(header) - f32::from(dx)).clamp(0., max));
        true
    }
}

/// Height reserved for a table's horizontal scrollbar when its content is
/// wider than the writing column. A complete table grows by this amount so the
/// bar has a strip below its final grid row; an offscreen table uses the same
/// strip at the bottom of its visible viewport.
pub(crate) const TABLE_SCROLL_STRIP_HEIGHT: f32 = 12.;

/// A local horizontal scrollbar, shared by the Native canvas and the virtual
/// Reader list. Its hit target is exactly the strip supplied by the owner, so
/// it cannot cover a table row or its focus outline.
pub(crate) struct TableScrollbar {
    header: usize,
    hitbox: Hitbox,
    track: Bounds<Pixels>,
    thumb: ThumbGeometry,
}

impl TableScrollbar {
    pub(crate) fn prepaint(
        header: usize,
        strip: Bounds<Pixels>,
        offset: f32,
        max: f32,
        window: &mut Window,
    ) -> Option<Self> {
        let (track, width) = strip_geometry(strip)?;
        let thumb = thumb_geometry(width, offset, max)?;
        if thumb.travel <= 0. {
            return None;
        }
        let hitbox = window.insert_hitbox(strip, HitboxBehavior::Normal);
        Some(Self {
            header,
            hitbox,
            track,
            thumb,
        })
    }

    pub(crate) fn paint<T: 'static>(
        &self,
        state: &TableScroll,
        owner: &Entity<T>,
        palette: super::theme::DocumentPalette,
        window: &mut Window,
    ) {
        let header = self.header;
        let track = self.track;
        let thumb = self.thumb;
        let active = state
            .0
            .borrow()
            .drag
            .is_some_and(|(line, _)| line == header);
        window.paint_quad(fill(self.hitbox.bounds, palette.table_row_bg));
        window.paint_quad(fill(track, track_color(palette)).corner_radii(px(BAR_WIDTH * 0.5)));
        let thumb_bounds = Bounds::new(
            point(track.left() + px(thumb.top), track.top()),
            size(px(thumb.height), track.size.height),
        );
        window.paint_quad(
            fill(
                thumb_bounds,
                thumb_color(palette, active || self.hitbox.is_hovered(window)),
            )
            .corner_radii(px(BAR_WIDTH * 0.5)),
        );
        window.set_cursor_style(CursorStyle::OpenHand, &self.hitbox);
        if active {
            window.set_window_cursor_style(CursorStyle::ClosedHand);
        }

        let hitbox = self.hitbox.clone();
        let down = state.clone();
        let down_owner = owner.downgrade();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase != DispatchPhase::Capture
                || event.button != MouseButton::Left
                || !hitbox.is_hovered(window)
            {
                return;
            }
            let pointer = f32::from(event.position.x - track.left());
            let grab = if (thumb.top..=thumb.top + thumb.height).contains(&pointer) {
                pointer - thumb.top
            } else {
                let center = thumb.height / 2.;
                down.set(header, offset_for_pointer(thumb, pointer, center));
                center
            };
            down.0.borrow_mut().drag = Some((header, grab));
            _ = down_owner.update(cx, |_, cx| cx.notify());
            window.prevent_default();
            cx.stop_propagation();
        });

        let moving = state.clone();
        let move_owner = owner.downgrade();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
            if phase != DispatchPhase::Capture {
                return;
            }
            let Some((line, grab)) = moving.0.borrow().drag else {
                return;
            };
            if line != header {
                return;
            }
            if event.dragging() {
                let pointer = f32::from(event.position.x - track.left());
                moving.set(header, offset_for_pointer(thumb, pointer, grab));
            } else {
                moving.cancel_drag();
            }
            _ = move_owner.update(cx, |_, cx| cx.notify());
            cx.stop_propagation();
        });

        let up = state.clone();
        let up_owner = owner.downgrade();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
            if phase == DispatchPhase::Capture
                && event.button == MouseButton::Left
                && up.0.borrow().drag.is_some_and(|(line, _)| line == header)
            {
                up.cancel_drag();
                _ = up_owner.update(cx, |_, cx| cx.notify());
                cx.stop_propagation();
            }
        });
    }

    #[cfg(test)]
    pub(crate) fn thumb_at(
        strip: Bounds<Pixels>,
        offset: f32,
        max: f32,
    ) -> Option<gpui::Point<Pixels>> {
        let (track, width) = strip_geometry(strip)?;
        let thumb = thumb_geometry(width, offset, max)?;
        Some(point(
            track.left() + px(thumb.top + thumb.height / 2.),
            track.center().y,
        ))
    }
}

fn strip_geometry(strip: Bounds<Pixels>) -> Option<(Bounds<Pixels>, f32)> {
    let width = f32::from(strip.size.width) - 2. * TRACK_INSET_Y;
    if width <= 0. || strip.size.height < px(BAR_WIDTH + 1.) {
        return None;
    }
    Some((
        Bounds::new(
            point(
                strip.left() + px(TRACK_INSET_Y),
                strip.bottom() - px(BAR_WIDTH + 1.),
            ),
            size(px(width), px(BAR_WIDTH)),
        ),
        width,
    ))
}

/// Construct a right-edge vertical scrollbar overlay.
///
/// `metrics` is called during prepaint, after the sibling list/editor has laid
/// out. It must report positive numbers: the current offset clamped to
/// `[0, max]`, and the maximum offset. `scroll_to` receives the same positive
/// range. `drag_changed` brackets a drag so owners can freeze virtual layout
/// (for example `ListState::scrollbar_drag_started`).
pub(crate) fn vertical_scrollbar<T: 'static>(
    id: &'static str,
    owner: Entity<T>,
    palette: super::theme::DocumentPalette,
    metrics: impl Fn(&mut T, &mut Context<T>) -> ScrollMetrics + 'static,
    scroll_to: impl Fn(&mut T, f32, &mut Window, &mut Context<T>) + 'static,
    drag_changed: impl Fn(&mut T, bool, &mut Context<T>) + 'static,
) -> AnyElement {
    VerticalScrollbar {
        element_id: ElementId::Name(id.into()),
        a11y_id: id,
        owner,
        palette,
        metrics: Rc::new(metrics),
        scroll_to: Rc::new(scroll_to),
        drag_changed: Rc::new(drag_changed),
        style: StyleRefinement::default()
            .absolute()
            .top_0()
            .bottom_0()
            .right_0()
            .w(px(HOT_ZONE_WIDTH)),
    }
    .into_any_element()
}

struct VerticalScrollbar<T: 'static> {
    element_id: ElementId,
    a11y_id: &'static str,
    owner: Entity<T>,
    palette: super::theme::DocumentPalette,
    metrics: MetricsFn<T>,
    scroll_to: ScrollToFn<T>,
    drag_changed: DragChangedFn<T>,
    style: StyleRefinement,
}

impl<T: 'static> IntoElement for VerticalScrollbar<T> {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl<T: 'static> Styled for VerticalScrollbar<T> {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

/// State that must outlive a single frame while the pointer is captured.
#[derive(Clone, Copy)]
struct DragState {
    active: bool,
    hitbox: Option<HitboxId>,
    /// Pointer offset from the top of the thumb at press time.
    grab: f32,
}

impl Default for DragState {
    fn default() -> Self {
        Self {
            active: false,
            hitbox: None,
            grab: 0.,
        }
    }
}

struct ScrollbarPrepaint {
    hitbox: Option<Hitbox>,
    thumb_hitbox: Option<Hitbox>,
    geometry: Option<TrackGeometry>,
    drag: Rc<RefCell<DragState>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct TrackGeometry {
    /// Distance from the scrollbar's top edge to the track's first pixel.
    track_top: f32,
    track_height: f32,
    thumb: ThumbGeometry,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ThumbGeometry {
    /// Distance from the track's top edge to the thumb.
    top: f32,
    height: f32,
    /// Pixels of thumb travel available across the whole offset range.
    travel: f32,
    max_offset: f32,
}

fn sanitize_metrics(offset: f32, max_offset: f32) -> ScrollMetrics {
    if !max_offset.is_finite() || max_offset <= MIN_OVERFLOW {
        return (0., 0.);
    }
    let offset = if offset.is_finite() {
        offset.clamp(0., max_offset)
    } else {
        0.
    };
    (offset, max_offset)
}

/// Compute the visible thumb geometry, or `None` when the content fits.
fn thumb_geometry(track_height: f32, offset: f32, max_offset: f32) -> Option<ThumbGeometry> {
    if !track_height.is_finite() || track_height <= 0. {
        return None;
    }
    let (offset, max_offset) = sanitize_metrics(offset, max_offset);
    if max_offset <= 0. {
        return None;
    }
    let track_height = track_height.max(1.);
    let proportional = track_height * track_height / (track_height + max_offset);
    let height = proportional
        .clamp(MIN_THUMB_HEIGHT.min(track_height), track_height)
        .max(1.);
    let travel = (track_height - height).max(0.);
    let top = if max_offset > 0. {
        travel * (offset / max_offset).clamp(0., 1.)
    } else {
        0.
    };
    Some(ThumbGeometry {
        top,
        height,
        travel,
        max_offset,
    })
}

/// Map a pointer position (relative to the track) to a positive scroll offset.
/// `grab` is the distance from the thumb top to the initial press point.
fn offset_for_pointer(thumb: ThumbGeometry, pointer: f32, grab: f32) -> f32 {
    if thumb.travel <= 0. {
        return 0.;
    }
    let target = (pointer - grab) / thumb.travel;
    target.clamp(0., 1.) * thumb.max_offset
}

fn track_geometry(bounds: Bounds<Pixels>, offset: f32, max_offset: f32) -> Option<TrackGeometry> {
    let track_top = TRACK_INSET_Y;
    let track_height = f32::from(bounds.size.height) - TRACK_INSET_Y * 2.;
    thumb_geometry(track_height, offset, max_offset).map(|thumb| TrackGeometry {
        track_top,
        track_height: track_height.max(0.),
        thumb,
    })
}

impl<T: 'static> Element for VerticalScrollbar<T> {
    type RequestLayoutState = ();
    type PrepaintState = ScrollbarPrepaint;

    fn id(&self) -> Option<ElementId> {
        Some(self.element_id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.refine(&self.style);
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let metrics = self.metrics.clone();
        let (offset, max_offset) = self.owner.update(cx, |owner, cx| metrics(owner, cx));
        let (offset, max_offset) = sanitize_metrics(offset, max_offset);

        let drag = match id {
            Some(global_id) => window.with_element_state(
                global_id,
                |state: Option<Rc<RefCell<DragState>>>, _window| {
                    let drag = state.unwrap_or_default();
                    (drag.clone(), drag)
                },
            ),
            None => Rc::new(RefCell::new(DragState::default())),
        };

        let geometry = track_geometry(bounds, offset, max_offset);
        if geometry.is_none() && drag.borrow().active {
            drag.borrow_mut().active = false;
            drag.borrow_mut().hitbox = None;
            window.release_pointer();
            let drag_changed = self.drag_changed.clone();
            self.owner
                .update(cx, |owner, cx| drag_changed(owner, false, cx));
        }

        publish_a11y(
            self.a11y_id,
            geometry
                .map(|_| A11ySnapshot {
                    visible: true,
                    offset: f64::from(offset),
                    max_offset: f64::from(max_offset),
                })
                .unwrap_or_default(),
        );

        let hitbox = geometry
            .is_some()
            .then(|| window.insert_hitbox(bounds, HitboxBehavior::Normal));
        let thumb_hitbox = geometry.map(|track| {
            window.insert_hitbox(
                Bounds::new(
                    point(
                        bounds.left(),
                        bounds.top() + px(track.track_top + track.thumb.top),
                    ),
                    gpui::size(bounds.size.width, px(track.thumb.height)),
                ),
                HitboxBehavior::Normal,
            )
        });

        ScrollbarPrepaint {
            hitbox,
            thumb_hitbox,
            geometry,
            drag,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        _cx: &mut App,
    ) {
        let Some(geometry) = prepaint.geometry else {
            return;
        };
        let Some(hitbox) = prepaint.hitbox.as_ref() else {
            return;
        };

        let left = bounds.right() - px(BAR_RIGHT_INSET + BAR_WIDTH);
        let top = bounds.top() + px(geometry.track_top);
        let track_bounds = Bounds::from_corners(
            point(left, top),
            point(left + px(BAR_WIDTH), top + px(geometry.track_height)),
        );
        if geometry.track_height > 0. {
            window.paint_quad(
                fill(track_bounds, track_color(self.palette)).corner_radii(px(BAR_WIDTH * 0.5)),
            );
        }

        let thumb_top = top + px(geometry.thumb.top);
        let thumb_bounds = Bounds::from_corners(
            point(left, thumb_top),
            point(left + px(BAR_WIDTH), thumb_top + px(geometry.thumb.height)),
        );
        let active = prepaint.drag.borrow().active || hitbox.is_hovered(window);
        window.paint_quad(
            fill(thumb_bounds, thumb_color(self.palette, active)).corner_radii(px(BAR_WIDTH * 0.5)),
        );
        window.set_cursor_style(CursorStyle::PointingHand, hitbox);
        if prepaint.drag.borrow().active {
            window.set_window_cursor_style(CursorStyle::ClosedHand);
        } else if let Some(thumb_hitbox) = prepaint.thumb_hitbox.as_ref() {
            window.set_cursor_style(CursorStyle::OpenHand, thumb_hitbox);
        }

        let hitbox_id = hitbox.id;
        let hitbox = hitbox.clone();
        let track_height = geometry.track_height;
        let owner = self.owner.clone();
        let metrics = self.metrics.clone();
        let scroll_to = self.scroll_to.clone();
        let drag_changed = self.drag_changed.clone();
        let drag = prepaint.drag.clone();

        // Press inside the thumb starts tracking that point. A press elsewhere
        // in the track centers the thumb there and then keeps tracking it.
        window.on_mouse_event({
            let hitbox = hitbox.clone();
            let owner = owner.clone();
            let metrics = metrics.clone();
            let scroll_to = scroll_to.clone();
            let drag_changed = drag_changed.clone();
            let drag = drag.clone();
            move |event: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Capture
                    || event.button != MouseButton::Left
                    || !hitbox.is_hovered(window)
                {
                    return;
                }
                let (offset, max_offset) = owner.update(cx, |owner, cx| metrics(owner, cx));
                let (offset, max_offset) = sanitize_metrics(offset, max_offset);
                let Some(thumb) = thumb_geometry(track_height, offset, max_offset) else {
                    if drag.borrow().active {
                        *drag.borrow_mut() = DragState::default();
                        owner.update(cx, |owner, cx| drag_changed(owner, false, cx));
                        window.refresh();
                    }
                    return;
                };
                let pointer = f32::from(event.position.y)
                    - f32::from(hitbox.bounds.top())
                    - geometry.track_top;
                let on_thumb = pointer >= thumb.top && pointer <= thumb.top + thumb.height;
                let grab = if on_thumb {
                    pointer - thumb.top
                } else {
                    thumb.height * 0.5
                };
                let target = (!on_thumb).then(|| offset_for_pointer(thumb, pointer, grab));

                let already_dragging = drag.borrow().active;
                window.capture_pointer(hitbox_id);
                *drag.borrow_mut() = DragState {
                    active: true,
                    hitbox: Some(hitbox_id),
                    grab,
                };
                owner.update(cx, |owner, cx| {
                    if !already_dragging {
                        drag_changed(owner, true, cx);
                    }
                    if let Some(target) = target {
                        scroll_to(owner, target, window, cx);
                    }
                });
                cx.stop_propagation();
                window.refresh();
            }
        });

        window.on_mouse_event({
            let owner = owner.clone();
            let metrics = metrics.clone();
            let scroll_to = scroll_to.clone();
            let drag_changed = drag_changed.clone();
            let drag = drag.clone();
            move |event: &MouseMoveEvent, phase, window, cx| {
                if phase == DispatchPhase::Capture {
                    return;
                }
                let session = *drag.borrow();
                if !session.active {
                    return;
                }
                if window.captured_hitbox() != session.hitbox {
                    *drag.borrow_mut() = DragState::default();
                    owner.update(cx, |owner, cx| drag_changed(owner, false, cx));
                    window.refresh();
                    return;
                }
                let pointer = f32::from(event.position.y)
                    - f32::from(hitbox.bounds.top())
                    - geometry.track_top;
                let changed = owner.update(cx, |owner, cx| {
                    let (offset, max_offset) = metrics(owner, cx);
                    let (offset, max_offset) = sanitize_metrics(offset, max_offset);
                    let Some(thumb) = thumb_geometry(track_height, offset, max_offset) else {
                        return false;
                    };
                    let target = offset_for_pointer(thumb, pointer, session.grab);
                    if (target - offset).abs() <= 0.01 {
                        return false;
                    }
                    scroll_to(owner, target, window, cx);
                    true
                });
                cx.stop_propagation();
                if changed {
                    window.refresh();
                }
            }
        });

        window.on_mouse_event({
            let owner = owner.clone();
            let drag_changed = drag_changed.clone();
            let drag = drag.clone();
            move |event: &MouseUpEvent, phase, window, cx| {
                if phase == DispatchPhase::Capture || event.button != MouseButton::Left {
                    return;
                }
                if !drag.borrow().active {
                    return;
                }
                *drag.borrow_mut() = DragState::default();
                window.release_pointer();
                owner.update(cx, |owner, cx| drag_changed(owner, false, cx));
                cx.stop_propagation();
                window.refresh();
            }
        });
    }

    fn a11y_role(&self) -> Option<Role> {
        a11y_snapshot(self.a11y_id)
            .filter(|snapshot| snapshot.visible)
            .map(|_| Role::ScrollBar)
    }

    fn write_a11y_info(&self, node: &mut gpui::accesskit::Node) {
        node.set_label(crate::tr!("文档滚动条", "Document scrollbar").to_owned());
        if let Some(snapshot) = a11y_snapshot(self.a11y_id) {
            node.set_numeric_value(snapshot.offset);
            node.set_min_numeric_value(0.);
            node.set_max_numeric_value(snapshot.max_offset);
        }
    }
}

fn track_color(palette: super::theme::DocumentPalette) -> Hsla {
    let mut color = palette.marker;
    color.a = if palette.dark { 0.12 } else { 0.09 };
    color
}

fn thumb_color(palette: super::theme::DocumentPalette, active: bool) -> Hsla {
    let mut color = palette.marker;
    color.a = if active {
        0.68
    } else if palette.dark {
        0.46
    } else {
        0.38
    };
    color
}

#[derive(Clone, Copy, Default)]
struct A11ySnapshot {
    visible: bool,
    offset: f64,
    max_offset: f64,
}

fn a11y_registry() -> &'static Mutex<HashMap<&'static str, A11ySnapshot>> {
    static REGISTRY: OnceLock<Mutex<HashMap<&'static str, A11ySnapshot>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn publish_a11y(id: &'static str, snapshot: A11ySnapshot) {
    if let Ok(mut registry) = a11y_registry().lock() {
        registry.insert(id, snapshot);
    }
}

fn a11y_snapshot(id: &'static str) -> Option<A11ySnapshot> {
    a11y_registry()
        .lock()
        .ok()
        .and_then(|registry| registry.get(id).copied())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.001
    }

    #[test]
    fn content_that_fits_never_shows_a_thumb() {
        assert_eq!(thumb_geometry(400., 0., 0.), None);
        assert_eq!(thumb_geometry(400., 300., 0.), None);
        assert_eq!(thumb_geometry(400., 0., MIN_OVERFLOW * 0.5), None);
        assert_eq!(thumb_geometry(0., 100., 300.), None);
    }

    #[test]
    fn thumb_is_proportional_but_never_shorter_than_24px() {
        let short = thumb_geometry(200., 0., 300.).unwrap();
        assert!(close(short.height, 80.));
        assert!(close(short.travel, 120.));
        assert!(close(short.top, 0.));

        let capped = thumb_geometry(200., 0., 100_000.).unwrap();
        assert!(close(capped.height, MIN_THUMB_HEIGHT));
        assert!(close(capped.travel, 200. - MIN_THUMB_HEIGHT));

        let tiny_track = thumb_geometry(12., 0., 1_000.).unwrap();
        assert!(close(tiny_track.height, 12.));
        assert!(close(tiny_track.travel, 0.));
    }

    #[test]
    fn thumb_tracks_scroll_offset_from_top_to_bottom() {
        let top = thumb_geometry(300., 0., 900.).unwrap();
        assert!(close(top.top, 0.));
        assert!(close(top.height, 75.));

        let middle = thumb_geometry(300., 450., 900.).unwrap();
        assert!(close(middle.top, (300. - 75.) * 0.5));

        let bottom = thumb_geometry(300., 900., 900.).unwrap();
        assert!(close(bottom.top, 300. - 75.));
    }

    #[test]
    fn dragging_maps_pointer_travel_to_the_same_scroll_delta() {
        let thumb = thumb_geometry(300., 300., 900.).unwrap();
        let grab = 20.;
        let start_pointer = thumb.top + grab;
        let start = offset_for_pointer(thumb, start_pointer, grab);
        assert!(close(start, 300.));

        let moved = offset_for_pointer(thumb, start_pointer + 45., grab);
        assert!(close(moved - start, 45. / thumb.travel * thumb.max_offset));
    }

    #[test]
    fn clicking_the_track_centers_the_thumb_and_clamps() {
        let thumb = thumb_geometry(300., 0., 900.).unwrap();
        let grab = thumb.height * 0.5;
        let center = offset_for_pointer(thumb, 150., grab);
        assert!(close(center, 450.));
        assert!(close(offset_for_pointer(thumb, -10_000., grab), 0.));
        assert!(close(offset_for_pointer(thumb, 10_000., grab), 900.));
    }

    #[test]
    fn non_finite_or_negative_metrics_are_safe() {
        assert_eq!(sanitize_metrics(f32::NAN, 300.), (0., 300.));
        assert_eq!(sanitize_metrics(-50., 300.), (0., 300.));
        assert_eq!(sanitize_metrics(500., 300.), (300., 300.));
        assert_eq!(sanitize_metrics(10., f32::INFINITY), (0., 0.));
    }

    #[test]
    fn table_strip_keeps_track_and_thumb_inside_its_own_bounds() {
        let strip = Bounds::from_corners(point(px(100.), px(50.)), point(px(320.), px(58.)));
        let (track, width) = strip_geometry(strip).unwrap();
        assert!(track.top() >= strip.top());
        assert!(track.bottom() <= strip.bottom());
        assert!(track.left() >= strip.left());
        assert!(track.right() <= strip.right());
        let thumb = TableScrollbar::thumb_at(strip, 0., 300.).unwrap();
        assert!(close(width, 212.));
        assert!(strip.contains(&thumb));
    }

    #[test]
    fn table_strip_that_cannot_contain_a_track_is_hidden() {
        let strip = Bounds::from_corners(point(px(0.), px(0.)), point(px(100.), px(4.)));
        assert_eq!(strip_geometry(strip), None);
        assert_eq!(TableScrollbar::thumb_at(strip, 0., 300.), None);
    }

    #[test]
    fn track_insets_are_removed_from_available_travel() {
        let bounds = Bounds::from_corners(point(px(100.), px(50.)), point(px(112.), px(450.)));
        let geometry = track_geometry(bounds, 0., 400.).unwrap();
        assert!(close(geometry.track_top, 4.));
        assert!(close(geometry.track_height, 392.));
        assert!(geometry.thumb.height >= MIN_THUMB_HEIGHT);
    }
}
