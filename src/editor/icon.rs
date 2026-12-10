// Derived from zorite-editor 0.11.7 (MIT); see THIRD_PARTY_NOTICES.
//! Small, dependency-free geometry helpers for editor and shell chrome.
//!
//! GPUI re-exports lyon's `StrokeOptions`, but not its line cap/join enums. The
//! chrome therefore paints round-capped and round-joined polylines with this
//! helper instead of adding a direct tessellation dependency.

use gpui::{Bounds, Hsla, PathBuilder, Pixels, Point, Window, point, px};

pub const STROKE_16: f32 = 1.3;
pub const STROKE_14: f32 = 1.2;
pub const CORNER_14: f32 = 1.15;
pub const CORNER_16: f32 = 1.35;

fn resolve(bounds: Bounds<Pixels>, points: &[(f32, f32)]) -> Vec<Point<Pixels>> {
    points
        .iter()
        .map(|&(x, y)| bounds.origin + point(px(x), px(y)))
        .collect()
}

fn distance(a: Point<Pixels>, b: Point<Pixels>) -> f32 {
    let dx = f32::from(b.x - a.x);
    let dy = f32::from(b.y - a.y);
    (dx * dx + dy * dy).sqrt()
}

fn normalized(a: Point<Pixels>, b: Point<Pixels>) -> (f32, f32) {
    let dx = f32::from(b.x - a.x);
    let dy = f32::from(b.y - a.y);
    let len = (dx * dx + dy * dy).sqrt();
    if len <= f32::EPSILON {
        (0., 0.)
    } else {
        (dx / len, dy / len)
    }
}

fn offset(p: Point<Pixels>, dx: f32, dy: f32, distance: f32) -> Point<Pixels> {
    p + point(px(dx * distance), px(dy * distance))
}

fn corner_geometry(
    points: &[Point<Pixels>],
    index: usize,
    radius: f32,
    closed: bool,
) -> Option<(Point<Pixels>, Point<Pixels>, Point<Pixels>)> {
    let len = points.len();
    let previous = if index > 0 {
        points[index - 1]
    } else if closed {
        points[len - 1]
    } else {
        return None;
    };
    let current = points[index];
    let next = if index + 1 < len {
        points[index + 1]
    } else if closed {
        points[0]
    } else {
        return None;
    };
    let before = distance(previous, current);
    let after = distance(current, next);
    if before <= f32::EPSILON || after <= f32::EPSILON {
        return None;
    }
    let radius = radius.min(before * 0.45).min(after * 0.45);
    if radius <= f32::EPSILON {
        return None;
    }
    let (in_x, in_y) = normalized(previous, current);
    let (out_x, out_y) = normalized(current, next);
    Some((
        offset(current, -in_x, -in_y, radius),
        current,
        offset(current, out_x, out_y, radius),
    ))
}

/// Paint an open or closed stroke with round adaptive corner joins and round
/// caps. Coordinates are in the local bounds used by the caller's icon grid.
pub fn paint_round_polyline(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    points: &[(f32, f32)],
    width: f32,
    corner_radius: f32,
    closed: bool,
    color: Hsla,
) {
    let points = resolve(bounds, points);
    if points.is_empty() {
        return;
    }
    if points.len() == 1 {
        paint_disc(window, points[0], width * 0.5, color);
        return;
    }

    let mut path = PathBuilder::stroke(px(width));
    if closed {
        let (_, _, start) = corner_geometry(&points, 0, corner_radius, true)
            .unwrap_or((points[0], points[0], points[0]));
        path.move_to(start);
        for index in 1..points.len() {
            if let Some((incoming, corner, outgoing)) =
                corner_geometry(&points, index, corner_radius, true)
            {
                path.line_to(incoming);
                path.curve_to(outgoing, corner);
            } else {
                path.line_to(points[index]);
            }
        }
        if let Some((incoming, corner, outgoing)) = corner_geometry(&points, 0, corner_radius, true)
        {
            path.line_to(incoming);
            path.curve_to(outgoing, corner);
        }
        path.close();
    } else {
        path.move_to(points[0]);
        for index in 1..points.len() - 1 {
            if let Some((incoming, corner, outgoing)) =
                corner_geometry(&points, index, corner_radius, false)
            {
                path.line_to(incoming);
                path.curve_to(outgoing, corner);
            } else {
                path.line_to(points[index]);
            }
        }
        path.line_to(points[points.len() - 1]);
    }
    if let Ok(path) = path.build() {
        window.paint_path(path, color);
    }

    if !closed {
        paint_disc(window, points[0], width * 0.5, color);
        paint_disc(window, points[points.len() - 1], width * 0.5, color);
    }
}

/// A filled polygon with softly rounded corners.
pub fn paint_rounded_polygon(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    points: &[(f32, f32)],
    corner_radius: f32,
    color: Hsla,
) {
    let points = resolve(bounds, points);
    if points.len() < 3 {
        return;
    }
    let Some((_, _, start)) = corner_geometry(&points, 0, corner_radius, true) else {
        return;
    };
    let mut path = PathBuilder::fill();
    path.move_to(start);
    for index in 1..points.len() {
        if let Some((incoming, corner, outgoing)) =
            corner_geometry(&points, index, corner_radius, true)
        {
            path.line_to(incoming);
            path.curve_to(outgoing, corner);
        } else {
            path.line_to(points[index]);
        }
    }
    if let Some((incoming, corner, outgoing)) = corner_geometry(&points, 0, corner_radius, true) {
        path.line_to(incoming);
        path.curve_to(outgoing, corner);
    }
    path.close();
    if let Ok(path) = path.build() {
        window.paint_path(path, color);
    }
}

/// A solid circle used for caps, dots, and compact affordances.
pub fn paint_disc(window: &mut Window, center: Point<Pixels>, radius: f32, color: Hsla) {
    let r = px(radius);
    let k = px(radius * 0.552_284_8);
    let mut path = PathBuilder::fill();
    path.move_to(center + point(r, px(0.)));
    path.cubic_bezier_to(
        center + point(px(0.), r),
        center + point(r, k),
        center + point(k, r),
    );
    path.cubic_bezier_to(
        center + point(-r, px(0.)),
        center + point(-k, r),
        center + point(-r, k),
    );
    path.cubic_bezier_to(
        center + point(px(0.), -r),
        center + point(-r, -k),
        center + point(-k, -r),
    );
    path.cubic_bezier_to(
        center + point(r, px(0.)),
        center + point(k, -r),
        center + point(r, -k),
    );
    path.close();
    if let Ok(path) = path.build() {
        window.paint_path(path, color);
    }
}

pub fn paint_circle_stroke(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    center: (f32, f32),
    radius: f32,
    width: f32,
    color: Hsla,
) {
    let center = bounds.origin + point(px(center.0), px(center.1));
    let r = px(radius);
    let k = px(radius * 0.552_284_8);
    let mut path = PathBuilder::stroke(px(width));
    path.move_to(center + point(r, px(0.)));
    path.cubic_bezier_to(
        center + point(px(0.), r),
        center + point(r, k),
        center + point(k, r),
    );
    path.cubic_bezier_to(
        center + point(-r, px(0.)),
        center + point(-k, r),
        center + point(-r, k),
    );
    path.cubic_bezier_to(
        center + point(px(0.), -r),
        center + point(-r, -k),
        center + point(-k, -r),
    );
    path.cubic_bezier_to(
        center + point(r, px(0.)),
        center + point(k, -r),
        center + point(r, -k),
    );
    path.close();
    if let Ok(path) = path.build() {
        window.paint_path(path, color);
    }
}

/// A small checkmark with round line ends and join.
pub fn paint_check(window: &mut Window, bounds: Bounds<Pixels>, width: f32, color: Hsla) {
    let size = f32::from(bounds.size.width.min(bounds.size.height));
    paint_round_polyline(
        window,
        bounds,
        &[
            (size * 0.23, size * 0.52),
            (size * 0.43, size * 0.72),
            (size * 0.79, size * 0.28),
        ],
        width,
        size * 0.12,
        false,
        color,
    );
}

/// A compact close mark for tab, search, and panel controls.
pub fn paint_close(window: &mut Window, bounds: Bounds<Pixels>, width: f32, color: Hsla) {
    let extent = f32::from(bounds.size.width.min(bounds.size.height)) * 0.28;
    paint_round_polyline(
        window,
        bounds,
        &[
            (extent, extent),
            (
                f32::from(bounds.size.width) - extent,
                f32::from(bounds.size.height) - extent,
            ),
        ],
        width,
        0.0,
        false,
        color,
    );
    paint_round_polyline(
        window,
        bounds,
        &[
            (f32::from(bounds.size.width) - extent, extent),
            (extent, f32::from(bounds.size.height) - extent),
        ],
        width,
        0.0,
        false,
        color,
    );
}

/// A restrained disclosure chevron (not a font glyph).
pub fn paint_chevron(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    expanded: bool,
    width: f32,
    color: Hsla,
) {
    let s = f32::from(bounds.size.width.min(bounds.size.height));
    let points = if expanded {
        [
            (s * 0.24, s * 0.38),
            (s * 0.5, s * 0.64),
            (s * 0.76, s * 0.38),
        ]
    } else {
        [
            (s * 0.38, s * 0.24),
            (s * 0.64, s * 0.5),
            (s * 0.38, s * 0.76),
        ]
    };
    paint_round_polyline(window, bounds, &points, width, s * 0.08, false, color);
}

/// A solid tree disclosure triangle with softly rounded corners. Direction is
/// preserved: down when expanded, right when folded.
pub fn paint_filled_disclosure(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    expanded: bool,
    color: Hsla,
) {
    let s = f32::from(bounds.size.width.min(bounds.size.height));
    let points = if expanded {
        [
            (s * 0.24, s * 0.31),
            (s * 0.76, s * 0.31),
            (s * 0.5, s * 0.69),
        ]
    } else {
        [
            (s * 0.31, s * 0.24),
            (s * 0.69, s * 0.5),
            (s * 0.31, s * 0.76),
        ]
    };
    paint_rounded_polygon(window, bounds, &points, s * 0.055, color);
}
