//! Warm paper colors shared by Inkling's shell and document surfaces.
//!
//! The palette follows MiaoYan's dark theme: one warm near-black field through
//! the window, sidebar and editor; warm neutral selection plates; and jade only
//! for links and active accents. It deliberately stays independent of
//! `crate::rendering`, because the isolated editor harness copies this module.

use gpui::{Hsla, StrikethroughStyle, Window, WindowAppearance, px, rgb, rgba};
use std::cell::Cell;

const LIGHT_BACKGROUND: u32 = 0xfdfcf9;
const LIGHT_SURFACE: u32 = 0xf5f4ed;
const LIGHT_PANEL_HOVER: u32 = 0xedebe3;
const LIGHT_BORDER: u32 = 0xe2dfd6;
const LIGHT_TEXT: u32 = 0x363433;
const LIGHT_SECONDARY: u32 = 0x504e49;
const LIGHT_TERTIARY: u32 = 0x6b6a64;
const LIGHT_ACCENT: u32 = 0x1c5d33;
const LIGHT_SELECTION: u32 = 0xe8e6dc;
const LIGHT_DANGER: u32 = 0xa34538;

const DARK_BACKGROUND: u32 = 0x1e1d1b;
const DARK_PANEL: u32 = DARK_BACKGROUND;
const DARK_PANEL_HOVER: u32 = 0x292825;
const DARK_BORDER: u32 = 0x2e2d2b;
const DARK_TEXT: u32 = 0xf2f0ea;
const DARK_BODY: u32 = 0xd6d1c6;
const DARK_SECONDARY: u32 = 0xb5b1a7;
const DARK_TERTIARY: u32 = 0x8e8b83;
const DARK_ACCENT: u32 = 0x54c59f;
const DARK_SELECTION: u32 = 0x2e2d2b;
const DARK_MODE_SELECTED_BG: u32 = 0x35332e;
const DARK_DANGER: u32 = 0xe18a7c;

pub(crate) fn is_dark(appearance: WindowAppearance) -> bool {
    matches!(
        appearance,
        WindowAppearance::Dark | WindowAppearance::VibrantDark
    )
}

thread_local! {
    /// The shell resolves a system appearance change before GPUI finishes
    /// updating `Window::appearance()`. Keep the resolved value on the UI
    /// thread so all document surfaces use the same snapshot as the shell.
    static EFFECTIVE_DARK: Cell<Option<bool>> = const { Cell::new(None) };
    /// High contrast is an accessibility preference independent from the
    /// light/dark palette. Keep it on the UI thread with the resolved theme.
    static EFFECTIVE_HIGH_CONTRAST: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn set_effective_dark(dark: bool) {
    EFFECTIVE_DARK.with(|value| value.set(Some(dark)));
}

pub(crate) fn clear_effective_dark() {
    EFFECTIVE_DARK.with(|value| value.set(None));
}

pub(crate) fn set_effective_high_contrast(high_contrast: bool) {
    EFFECTIVE_HIGH_CONTRAST.with(|value| value.set(high_contrast));
}

pub(crate) fn clear_effective_high_contrast() {
    EFFECTIVE_HIGH_CONTRAST.with(|value| value.set(false));
}

pub(crate) fn effective_is_high_contrast() -> bool {
    EFFECTIVE_HIGH_CONTRAST.with(Cell::get)
}

fn effective_dark(window_dark: bool) -> bool {
    EFFECTIVE_DARK
        .with(|value| value.get())
        .unwrap_or(window_dark)
}

/// Resolve document colors from the application's latest theme decision.
/// `Window::appearance()` remains the fallback for isolated editor probes and
/// components rendered outside the Inkling shell.
pub(crate) fn effective_is_dark(window: &Window) -> bool {
    effective_dark(is_dark(window.appearance()))
}

/// Window chrome and navigation colors. Kept in this module so shell roles and
/// document roles read from the same warm paper, ink and jade sources.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ShellPalette {
    pub background: u32,
    pub panel: u32,
    pub panel_hover: u32,
    pub border: u32,
    pub text: u32,
    pub secondary: u32,
    pub tertiary: u32,
    pub accent: u32,
    pub selection: u32,
    pub search_match_bg: u32,
    pub search_match_text: u32,
    pub mode_selected_bg: u32,
    pub mode_selected_text: u32,
    pub danger: u32,
}

impl ShellPalette {
    #[cfg(test)]
    pub(crate) fn for_dark(dark: bool) -> Self {
        Self::for_preferences(dark, false)
    }

    pub(crate) fn for_preferences(dark: bool, high_contrast: bool) -> Self {
        if high_contrast {
            Self::high_contrast(dark)
        } else if dark {
            Self::dark()
        } else {
            Self::light()
        }
    }

    pub(crate) fn for_document(palette: &DocumentPalette) -> Self {
        Self::for_preferences(palette.dark, palette.high_contrast)
    }

    fn high_contrast(dark: bool) -> Self {
        if dark {
            Self {
                background: 0x000000,
                panel: 0x000000,
                panel_hover: 0x202020,
                border: 0xffffff,
                text: 0xffffff,
                secondary: 0xf2f2f2,
                tertiary: 0xd6d6d6,
                accent: 0x69d8ff,
                selection: 0x00345a,
                search_match_bg: 0xffeb3b,
                search_match_text: 0x000000,
                mode_selected_bg: 0x00345a,
                mode_selected_text: 0xffffff,
                danger: 0xffb4ad,
            }
        } else {
            Self {
                background: 0xffffff,
                panel: 0xffffff,
                panel_hover: 0xe6e6e6,
                border: 0x121212,
                text: 0x000000,
                secondary: 0x1d1d1f,
                tertiary: 0x3a3a3c,
                accent: 0x0047a8,
                selection: 0xcfe6ff,
                search_match_bg: 0xffeb3b,
                search_match_text: 0x000000,
                mode_selected_bg: 0xcfe6ff,
                mode_selected_text: 0x000000,
                danger: 0x9b0000,
            }
        }
    }

    fn light() -> Self {
        Self {
            background: LIGHT_BACKGROUND,
            panel: LIGHT_SURFACE,
            panel_hover: LIGHT_PANEL_HOVER,
            border: LIGHT_BORDER,
            text: LIGHT_TEXT,
            secondary: LIGHT_SECONDARY,
            tertiary: LIGHT_TERTIARY,
            accent: LIGHT_ACCENT,
            selection: LIGHT_SELECTION,
            search_match_bg: 0xf7d78a,
            search_match_text: 0x4d2c05,
            mode_selected_bg: LIGHT_SELECTION,
            mode_selected_text: LIGHT_TEXT,
            danger: LIGHT_DANGER,
        }
    }

    fn dark() -> Self {
        Self {
            background: DARK_BACKGROUND,
            panel: DARK_PANEL,
            panel_hover: DARK_PANEL_HOVER,
            border: DARK_BORDER,
            text: DARK_TEXT,
            secondary: DARK_SECONDARY,
            tertiary: DARK_TERTIARY,
            accent: DARK_ACCENT,
            selection: DARK_SELECTION,
            search_match_bg: 0x80551f,
            search_match_text: 0xffedbd,
            mode_selected_bg: DARK_MODE_SELECTED_BG,
            mode_selected_text: DARK_TEXT,
            danger: DARK_DANGER,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct DocumentPalette {
    pub dark: bool,
    pub high_contrast: bool,
    pub background: Hsla,
    pub body: Hsla,
    pub secondary: Hsla,
    pub marker: Hsla,
    pub accent: Hsla,
    pub link: Hsla,
    pub code_text: Hsla,
    pub code_inline_bg: Hsla,
    pub code_block_bg: Hsla,
    pub quote_text: Hsla,
    pub quote_border: Hsla,
    pub table_header_bg: Hsla,
    pub table_stripe_bg: Hsla,
    pub table_row_bg: Hsla,
    pub table_border: Hsla,
    pub table_header_text: Hsla,
    pub table_body_text: Hsla,
    pub selection: Hsla,
    pub caret: Hsla,
    pub checkbox_bg: Hsla,
    pub checkbox_border: Hsla,
    pub checkbox_mark: Hsla,
    pub anchor_bg: Hsla,
    pub anchor_border: Hsla,
    pub error_bg: Hsla,
    pub error_text: Hsla,
    pub rule: Hsla,
    pub highlight_bg: Hsla,
}

impl DocumentPalette {
    pub(crate) fn for_window(window: &Window) -> Self {
        Self::for_preferences(effective_is_dark(window), effective_is_high_contrast())
    }

    pub(crate) fn for_dark(dark: bool) -> Self {
        Self::for_preferences(dark, false)
    }

    pub(crate) fn for_preferences(dark: bool, high_contrast: bool) -> Self {
        if high_contrast {
            Self::high_contrast(dark)
        } else if dark {
            Self::dark()
        } else {
            Self::light()
        }
    }

    /// Keep strikes distinct from both the background and the text's own
    /// strokes, without changing the text color or weight.
    pub(crate) fn strikethrough_style(self) -> StrikethroughStyle {
        StrikethroughStyle {
            thickness: px(1.4),
            color: Some(self.secondary),
        }
    }

    /// Disabled menu text must remain legible without reading as an enabled
    /// action. These values clear 4.5:1 against the popover surface. The
    /// independent high-contrast palette needs its own disabled values; reusing
    /// the normal grey would fall below the high-contrast floor.
    pub(crate) fn menu_disabled_text(self) -> Hsla {
        match (self.dark, self.high_contrast) {
            (true, true) => rgb(0xb8b8b8).into(),
            (true, false) => rgb(0x938f87).into(),
            (false, true) => rgb(0x595959).into(),
            (false, false) => rgb(LIGHT_TERTIARY).into(),
        }
    }

    fn light() -> Self {
        Self {
            dark: false,
            high_contrast: false,
            background: rgb(LIGHT_BACKGROUND).into(),
            body: rgb(LIGHT_TEXT).into(),
            secondary: rgb(LIGHT_SECONDARY).into(),
            marker: rgb(LIGHT_TERTIARY).into(),
            accent: rgb(LIGHT_ACCENT).into(),
            link: rgb(LIGHT_ACCENT).into(),
            code_text: rgb(LIGHT_TEXT).into(),
            code_inline_bg: rgba(0x36343314).into(),
            code_block_bg: rgb(LIGHT_SURFACE).into(),
            quote_text: rgb(LIGHT_TERTIARY).into(),
            quote_border: rgb(0xd8d4c9).into(),
            table_header_bg: rgb(LIGHT_SURFACE).into(),
            table_stripe_bg: rgb(0xf8f7f1).into(),
            table_row_bg: rgb(LIGHT_BACKGROUND).into(),
            table_border: rgb(LIGHT_BORDER).into(),
            table_header_text: rgb(LIGHT_TEXT).into(),
            table_body_text: rgb(LIGHT_TEXT).into(),
            selection: rgb(LIGHT_SELECTION).into(),
            caret: rgb(LIGHT_ACCENT).into(),
            checkbox_bg: rgb(LIGHT_ACCENT).into(),
            checkbox_border: rgb(LIGHT_SECONDARY).into(),
            checkbox_mark: rgb(LIGHT_BACKGROUND).into(),
            anchor_bg: rgb(0xf5f0da).into(),
            anchor_border: rgb(0xb8a55d).into(),
            error_bg: rgb(0xf7efed).into(),
            error_text: rgb(0x92483e).into(),
            rule: rgb(LIGHT_BORDER).into(),
            highlight_bg: rgba(0xe2bd4d45).into(),
        }
    }

    fn dark() -> Self {
        Self {
            dark: true,
            high_contrast: false,
            background: rgb(DARK_BACKGROUND).into(),
            body: rgb(DARK_BODY).into(),
            secondary: rgb(DARK_SECONDARY).into(),
            marker: rgb(DARK_TERTIARY).into(),
            accent: rgb(DARK_ACCENT).into(),
            link: rgb(DARK_ACCENT).into(),
            code_text: rgb(DARK_BODY).into(),
            code_inline_bg: rgba(0xd6d1c614).into(),
            code_block_bg: rgb(0x282724).into(),
            quote_text: rgb(DARK_SECONDARY).into(),
            quote_border: rgb(0x4a4843).into(),
            table_header_bg: rgb(0x242320).into(),
            table_stripe_bg: rgb(0x23221f).into(),
            table_row_bg: rgb(DARK_BACKGROUND).into(),
            table_border: rgb(DARK_BORDER).into(),
            table_header_text: rgb(DARK_TEXT).into(),
            table_body_text: rgb(DARK_BODY).into(),
            selection: rgb(DARK_SELECTION).into(),
            caret: rgb(DARK_ACCENT).into(),
            checkbox_bg: rgb(DARK_ACCENT).into(),
            checkbox_border: rgb(DARK_TERTIARY).into(),
            checkbox_mark: rgb(DARK_BACKGROUND).into(),
            anchor_bg: rgb(0x322f28).into(),
            anchor_border: rgb(0xb49a56).into(),
            error_bg: rgb(0x2a1f1e).into(),
            error_text: rgb(0xe3a097).into(),
            rule: rgb(DARK_BORDER).into(),
            highlight_bg: rgba(0x8f763741).into(),
        }
    }

    fn high_contrast(dark: bool) -> Self {
        if dark {
            Self {
                dark: true,
                high_contrast: true,
                background: rgb(0x000000).into(),
                body: rgb(0xffffff).into(),
                secondary: rgb(0xf2f2f2).into(),
                marker: rgb(0xd6d6d6).into(),
                accent: rgb(0x69d8ff).into(),
                link: rgb(0x69d8ff).into(),
                code_text: rgb(0xffffff).into(),
                code_inline_bg: rgb(0x1c1c1c).into(),
                code_block_bg: rgb(0x121212).into(),
                quote_text: rgb(0xf2f2f2).into(),
                quote_border: rgb(0xffffff).into(),
                table_header_bg: rgb(0x181818).into(),
                table_stripe_bg: rgb(0x232323).into(),
                table_row_bg: rgb(0x000000).into(),
                table_border: rgb(0xffffff).into(),
                table_header_text: rgb(0xffffff).into(),
                table_body_text: rgb(0xffffff).into(),
                selection: rgb(0x00345a).into(),
                caret: rgb(0x69d8ff).into(),
                checkbox_bg: rgb(0x69d8ff).into(),
                checkbox_border: rgb(0xffffff).into(),
                checkbox_mark: rgb(0x000000).into(),
                anchor_bg: rgb(0x302c00).into(),
                anchor_border: rgb(0xffeb3b).into(),
                error_bg: rgb(0x210000).into(),
                error_text: rgb(0xffb4ad).into(),
                rule: rgb(0xffffff).into(),
                highlight_bg: rgba(0xffeb3b66).into(),
            }
        } else {
            Self {
                dark: false,
                high_contrast: true,
                background: rgb(0xffffff).into(),
                body: rgb(0x000000).into(),
                secondary: rgb(0x1d1d1f).into(),
                marker: rgb(0x3a3a3c).into(),
                accent: rgb(0x0047a8).into(),
                link: rgb(0x0047a8).into(),
                code_text: rgb(0x000000).into(),
                code_inline_bg: rgb(0xe6e6e6).into(),
                code_block_bg: rgb(0xf2f2f2).into(),
                quote_text: rgb(0x1d1d1f).into(),
                quote_border: rgb(0x121212).into(),
                table_header_bg: rgb(0xe6e6e6).into(),
                table_stripe_bg: rgb(0xf5f5f5).into(),
                table_row_bg: rgb(0xffffff).into(),
                table_border: rgb(0x121212).into(),
                table_header_text: rgb(0x000000).into(),
                table_body_text: rgb(0x000000).into(),
                selection: rgb(0xcfe6ff).into(),
                caret: rgb(0x0047a8).into(),
                checkbox_bg: rgb(0x0047a8).into(),
                checkbox_border: rgb(0x121212).into(),
                checkbox_mark: rgb(0xffffff).into(),
                anchor_bg: rgb(0xfff3b0).into(),
                anchor_border: rgb(0x6b5300).into(),
                error_bg: rgb(0xfff0f0).into(),
                error_text: rgb(0x8b0000).into(),
                rule: rgb(0x121212).into(),
                highlight_bg: rgba(0xffeb3b66).into(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui::Rgba;

    use super::*;

    fn luminance(color: Hsla) -> f32 {
        let rgba = Rgba::from(color);
        let channel = |value: f32| {
            if value <= 0.04045 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(rgba.r) + 0.7152 * channel(rgba.g) + 0.0722 * channel(rgba.b)
    }

    fn contrast(a: Hsla, b: Hsla) -> f32 {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    fn contrast_rgb(a: u32, b: u32) -> f32 {
        contrast(rgb(a).into(), rgb(b).into())
    }

    fn rgb_channels(color: Hsla) -> [u8; 3] {
        let rgba = Rgba::from(color);
        [
            (rgba.r * 255.0).round() as u8,
            (rgba.g * 255.0).round() as u8,
            (rgba.b * 255.0).round() as u8,
        ]
    }

    #[test]
    fn explicit_appearance_overrides_a_stale_window_snapshot() {
        set_effective_dark(true);
        assert!(effective_dark(false));
        set_effective_dark(false);
        assert!(!effective_dark(true));
        clear_effective_dark();
        assert!(effective_dark(true));
        assert!(!effective_dark(false));
    }

    #[test]
    fn document_palettes_keep_semantic_text_legible() {
        for dark in [false, true] {
            let palette = DocumentPalette::for_dark(dark);
            assert!(contrast(palette.body, palette.background) >= 7.0);
            assert!(contrast(palette.secondary, palette.background) >= 4.5);
            assert!(contrast(palette.marker, palette.background) >= 4.5);
            assert!(contrast(palette.accent, palette.background) >= 4.5);
            assert!(contrast(palette.link, palette.background) >= 4.5);
            assert!(contrast(palette.body, palette.selection) >= 4.5);
            assert!(contrast(palette.quote_text, palette.background) >= 4.5);
            assert!(contrast(palette.code_text, palette.code_block_bg) >= 7.0);
            assert!(contrast(palette.table_header_text, palette.table_header_bg) >= 4.5);
            assert!(contrast(palette.table_body_text, palette.table_row_bg) >= 7.0);
            assert!(contrast(palette.error_text, palette.error_bg) >= 4.5);
            assert!(contrast(palette.checkbox_mark, palette.checkbox_bg) >= 4.5);
            assert!(contrast(palette.menu_disabled_text(), palette.code_block_bg) >= 4.5);
            assert!(
                contrast(palette.body, palette.code_block_bg)
                    > contrast(palette.menu_disabled_text(), palette.code_block_bg)
            );
        }
    }

    #[test]
    fn shell_palettes_keep_text_and_mode_selection_legible() {
        for dark in [false, true] {
            let palette = ShellPalette::for_dark(dark);
            assert!(contrast_rgb(palette.text, palette.background) >= 7.0);
            assert!(contrast_rgb(palette.text, palette.panel) >= 7.0);
            assert!(contrast_rgb(palette.secondary, palette.panel) >= 4.5);
            assert!(contrast_rgb(palette.tertiary, palette.background) >= 4.5);
            assert!(contrast_rgb(palette.accent, palette.background) >= 4.5);
            assert!(contrast_rgb(palette.mode_selected_text, palette.mode_selected_bg) >= 4.5);
        }

        let dark = ShellPalette::for_dark(true);
        assert_eq!(dark.background, DARK_BACKGROUND);
        assert_eq!(dark.selection, DARK_SELECTION);
        assert_eq!(dark.mode_selected_bg, DARK_MODE_SELECTED_BG);
        assert_eq!(dark.accent, DARK_ACCENT);
    }

    #[test]
    fn high_contrast_palettes_use_independent_tokens_and_exceed_wcag_contrast() {
        for dark in [false, true] {
            let normal = ShellPalette::for_dark(dark);
            let shell = ShellPalette::for_preferences(dark, true);
            assert_ne!(normal.border, shell.border);
            assert_ne!(normal.selection, shell.selection);
            assert_ne!(normal.search_match_bg, shell.search_match_bg);
            assert!(contrast_rgb(shell.text, shell.background) >= 7.0);
            assert!(contrast_rgb(shell.secondary, shell.background) >= 7.0);
            assert!(contrast_rgb(shell.tertiary, shell.background) >= 7.0);
            assert!(contrast_rgb(shell.accent, shell.background) >= 4.5);
            assert!(contrast_rgb(shell.border, shell.background) >= 7.0);
            assert!(contrast_rgb(shell.mode_selected_text, shell.mode_selected_bg) >= 7.0);
            assert!(contrast_rgb(shell.search_match_text, shell.search_match_bg) >= 7.0);

            let document = DocumentPalette::for_preferences(dark, true);
            assert!(document.high_contrast);
            assert!(contrast(document.body, document.background) >= 7.0);
            assert!(contrast(document.secondary, document.background) >= 7.0);
            assert!(contrast(document.accent, document.background) >= 4.5);
            assert!(contrast(document.body, document.selection) >= 7.0);
            assert!(contrast(document.table_header_text, document.table_header_bg) >= 7.0);
            assert!(contrast(document.table_body_text, document.table_row_bg) >= 7.0);
            assert!(contrast(document.table_border, document.table_row_bg) >= 7.0);
            assert!(contrast(document.checkbox_mark, document.checkbox_bg) >= 7.0);
            assert!(contrast(document.error_text, document.error_bg) >= 7.0);
        }
    }

    #[test]
    fn high_contrast_tokens_cover_body_secondary_focus_selection_danger_and_disabled() {
        for dark in [false, true] {
            let shell = ShellPalette::for_preferences(dark, true);
            let document = DocumentPalette::for_preferences(dark, true);
            assert!(document.high_contrast);
            assert!(contrast(document.body, document.background) >= 7.0);
            assert!(contrast(document.secondary, document.background) >= 7.0);
            assert!(contrast(document.body, document.selection) >= 4.5);
            assert!(contrast_rgb(shell.accent, shell.background) >= 4.5);
            assert!(contrast_rgb(shell.danger, shell.background) >= 4.5);
            assert!(contrast_rgb(shell.mode_selected_text, shell.mode_selected_bg) >= 4.5);
            assert!(contrast(document.menu_disabled_text(), document.background) >= 4.5);
            assert!(contrast(document.menu_disabled_text(), document.code_block_bg) >= 4.5);
        }
        assert_ne!(
            ShellPalette::for_preferences(true, true).background,
            ShellPalette::for_dark(true).background
        );
        assert_ne!(
            DocumentPalette::for_preferences(false, true).body,
            DocumentPalette::for_dark(false).body
        );
        set_effective_high_contrast(true);
        assert!(effective_is_high_contrast());
        clear_effective_high_contrast();
        assert!(!effective_is_high_contrast());
    }

    #[test]
    fn dark_palette_matches_the_sampled_warm_paper_and_ink() {
        let shell = ShellPalette::for_dark(true);
        assert_eq!(shell.background, 0x1e1d1b);
        assert_eq!(shell.panel, 0x1e1d1b);
        assert_eq!(shell.text, 0xf2f0ea);
        assert_eq!(shell.selection, 0x2e2d2b);
        assert_eq!(shell.mode_selected_bg, 0x35332e);
        assert_ne!(shell.mode_selected_bg, shell.selection);
        assert_eq!(shell.accent, 0x54c59f);

        let document = DocumentPalette::for_dark(true);
        assert_eq!(rgb_channels(document.background), [0x1e, 0x1d, 0x1b]);
        assert_eq!(rgb_channels(document.body), [0xd6, 0xd1, 0xc6]);
        assert_eq!(rgb_channels(document.code_text), [0xd6, 0xd1, 0xc6]);
        assert_eq!(rgb_channels(document.table_body_text), [0xd6, 0xd1, 0xc6]);
        assert_eq!(rgb_channels(document.selection), [0x2e, 0x2d, 0x2b]);
        assert_eq!(rgb_channels(document.code_block_bg), [0x28, 0x27, 0x24]);
        assert_eq!(rgb_channels(document.accent), [0x54, 0xc5, 0x9f]);
    }
}
