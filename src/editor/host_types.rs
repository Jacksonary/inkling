// Derived from zorite-editor 0.11.7 (MIT); see THIRD_PARTY_NOTICES.
//! Host-facing labels, palette constants, and shared geometry used by the
//! Native editor and Reader.

use gpui::SharedString;

/// The selection menu's text-color swatches (`0xRRGGBBAA`): mid-tones that
/// read on light and dark themes alike.
pub(crate) const TEXT_COLORS: [u32; 7] = [
    0xe5484dff, 0xf76b15ff, 0xd4a017ff, 0x30a46cff, 0x3e63ddff, 0x8e4ec6ff, 0x8b8d98ff,
];

/// Line height as a multiple of the font size. The reader's code rows mirror
/// the editor's row rhythm.
pub(crate) const LINE_HEIGHT_RATIO: f32 = 1.45;

/// Host-injectable labels for the Native "Turn into" block-conversion menu.
///
/// Only the labels that menu actually renders live here. Every other native
/// menu reads its copy from `tr!` directly, so carrying extra unused fields
/// would keep a second copy of the same strings that could drift.
#[derive(Clone)]
pub(crate) struct Labels {
    pub text: SharedString,
    pub heading_1: SharedString,
    pub heading_2: SharedString,
    pub heading_3: SharedString,
    pub bulleted_list: SharedString,
    pub numbered_list: SharedString,
    pub todo: SharedString,
    pub quote: SharedString,
    pub callout: SharedString,
    pub code_block: SharedString,
    pub math_block: SharedString,
}
