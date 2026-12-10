// Derived from zorite-editor 0.11.7 (MIT); see THIRD_PARTY_NOTICES.
//! Geometry shared by every Inkling document surface for unordered list markers.
//!
//! Font glyphs for the browser list styles (`disc`, `circle`, `square`) vary in
//! size and weight across text faces, and some faces fill the hollow circle.
//! These markers therefore paint as small vector-like quads instead. The values
//! are logical pixels and scale with the body font so 15 pt text gets roughly
//! the browser's 5–6 px list markers.

/// The browser-equivalent `list-style-type` for one unordered nesting level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnorderedMarkerShape {
    /// First level: a filled circle (`disc`).
    Disc,
    /// Second level: an outlined circle (`circle`).
    Circle,
    /// Third and deeper levels: a filled square (`square`).
    Square,
}

/// Paint geometry for one unordered list marker.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UnorderedMarkerGeometry {
    pub shape: UnorderedMarkerShape,
    /// Outer width and height, in logical pixels.
    pub size: f32,
    /// Outline width for [`UnorderedMarkerShape::Circle`]; zero otherwise.
    pub stroke: f32,
}

/// Marker geometry for a zero-based list nesting level.
///
/// At 15 pt this yields a 5.5 px disc, a 6 px hollow circle with a 1.2 px
/// stroke, and a 5 px square. The outlined marker is slightly larger and the
/// square slightly smaller so the three shapes read with comparable weight.
pub fn unordered_marker_geometry(depth: usize, font_size: f32) -> UnorderedMarkerGeometry {
    let em = font_size.max(8.);
    match depth {
        0 => UnorderedMarkerGeometry {
            shape: UnorderedMarkerShape::Disc,
            size: em * 0.366_667,
            stroke: 0.,
        },
        1 => UnorderedMarkerGeometry {
            shape: UnorderedMarkerShape::Circle,
            size: em * 0.4,
            stroke: (em * 0.08).max(1.),
        },
        _ => UnorderedMarkerGeometry {
            shape: UnorderedMarkerShape::Square,
            size: em * (1. / 3.),
            stroke: 0.,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_match_miaoyan_disc_circle_square() {
        assert_eq!(
            unordered_marker_geometry(0, 15.).shape,
            UnorderedMarkerShape::Disc
        );
        assert_eq!(
            unordered_marker_geometry(1, 15.).shape,
            UnorderedMarkerShape::Circle
        );
        assert_eq!(
            unordered_marker_geometry(2, 15.).shape,
            UnorderedMarkerShape::Square
        );
        assert_eq!(
            unordered_marker_geometry(99, 15.).shape,
            UnorderedMarkerShape::Square
        );
    }

    #[test]
    fn marker_sizes_are_legible_and_weight_balanced_at_body_size() {
        let disc = unordered_marker_geometry(0, 15.);
        let circle = unordered_marker_geometry(1, 15.);
        let square = unordered_marker_geometry(2, 15.);
        assert!((5. ..=6.).contains(&disc.size), "{disc:?}");
        assert!((5. ..=6.).contains(&circle.size), "{circle:?}");
        assert!((5. ..=6.).contains(&square.size), "{square:?}");
        assert!((circle.stroke - 1.2).abs() < 0.01, "{circle:?}");
        assert!(disc.size > square.size);
    }
}
