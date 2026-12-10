//! Shared conservative text metrics.
//!
//! Reading and Rich/Source editing both estimate the height of rows that have
//! not been shaped yet. Those estimates must be upper bounds: an
//! underestimated virtual list cannot reach the real document bottom, while a
//! slightly generous one is corrected when the row is painted. Keeping one
//! table and one greedy wrapper here prevents the two views from drifting (a
//! narrower estimate used to make the editor and Reading disagree about the
//! same line).
//!
//! Wide-character coverage is the union of the Reading and editor tables:
//! Reading additionally classified General Punctuation/Dingbats (U+2329,
//! U+2600..=U+27BF, U+2B00..=U+2BFF), while the editor's CJK block spelled out
//! U+2E80..=U+303E, U+3041..=U+33FF, U+3400..=U+4DBF, U+4E00..=U+9FFF and
//! U+A000..=U+A4CF separately. The union below is at least as wide as either
//! table, so neither caller can underestimate a glyph the other charged as
//! full-width.

use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;

/// Multiplier applied to every provisional advance. A shaped result can be a
/// little narrower, never wider, than this estimate.
pub const ESTIMATE_SAFETY: f32 = 1.05;
/// Baseline advance in em for narrow punctuation and separators.
pub const BODY_GLYPH_EM: f32 = 0.56;
/// Advance in em for one monospace cell. Reading used 0.6 and the editor 0.7;
/// the union takes the larger value so code lines are never underestimated.
pub const CODE_GLYPH_EM: f32 = 0.7;
pub const TAB_EM: f32 = 8.0;

pub fn is_code_offset(code_ranges: &[Range<usize>], offset: usize) -> bool {
    code_ranges
        .iter()
        .any(|range| range.start <= offset && offset < range.end)
}

pub fn is_wide_character(character: char) -> bool {
    matches!(
        character as u32,
        0x1100..=0x115f
            | 0x2329..=0x232a
            | 0x2600..=0x27bf
            | 0x2b00..=0x2bff
            | 0x2e80..=0xa4cf
            | 0xac00..=0xd7a3
            | 0xf900..=0xfaff
            | 0xfe10..=0xfe19
            | 0xfe30..=0xfe6f
            | 0xff00..=0xff60
            | 0xffe0..=0xffe6
            | 0x1f300..=0x1faff
            | 0x20000..=0x3fffd
    )
}

/// Per-character advance in em. `monospace` switches to the inline-code/code
/// block model, where a tab is [`TAB_EM`] wide and every other cell is at least
/// [`CODE_GLYPH_EM`].
pub fn glyph_em(character: char, monospace: bool) -> f32 {
    if monospace {
        return match character {
            '\t' => TAB_EM,
            '\n' | '\r' => 0.,
            _ => CODE_GLYPH_EM * code_character_columns(character),
        };
    }
    match character {
        '\t' => TAB_EM,
        '\n' | '\r' => 0.,
        ' ' => BODY_GLYPH_EM,
        // Narrow ASCII punctuation and the narrowest lowercase letters.
        'i' | 'j' | 'l' | '.' | ',' | '\'' | '!' | '|' | ':' | ';' => 0.5,
        ch if ch.is_ascii_digit() => 0.7,
        ch if ch.is_ascii_uppercase() => 1.1,
        ch if ch.is_ascii_lowercase() => 1.,
        ch if ch.is_alphabetic() => 1.2,
        ch if is_wide_character(ch) => 1.4,
        _ => 1.,
    }
}

/// Advance in em for one grapheme. Combining marks are charged separately, so
/// a composed grapheme cannot borrow the narrower base advance.
pub fn grapheme_em(grapheme: &str, monospace: bool) -> f32 {
    let mut units = 0.;
    for character in grapheme.chars() {
        units += glyph_em(character, monospace);
    }
    units.max(BODY_GLYPH_EM)
}

/// Monospace cells occupied by one grapheme. Tabs keep the editor's [`TAB_EM`]
/// width instead of the old four-cell code count.
pub fn code_grapheme_columns(grapheme: &str) -> f32 {
    let mut columns = 0.;
    for character in grapheme.chars() {
        columns += code_character_columns(character);
    }
    columns
}

fn code_character_columns(character: char) -> f32 {
    if character == '\t' {
        TAB_EM / CODE_GLYPH_EM
    } else if is_wide_character(character) {
        2.
    } else {
        1.
    }
}

/// Widest line in `text`, including the safety factor. `base` is the absolute
/// byte offset of `text` so inline-code ranges resolve.
pub fn max_line_width(
    text: &str,
    base: usize,
    code_ranges: &[Range<usize>],
    font_size: f32,
) -> f32 {
    let mut offset = base;
    let mut widest: f32 = 0.;
    for line in text.split('\n') {
        let mut line_offset = offset;
        let mut em: f32 = 0.;
        for grapheme in line.graphemes(true) {
            em += grapheme_em(grapheme, is_code_offset(code_ranges, line_offset));
            line_offset += grapheme.len();
        }
        widest = widest.max(em);
        offset = line_offset.saturating_add(1);
    }
    widest * font_size.max(1.) * ESTIMATE_SAFETY
}

/// Conservative visual-line count for proportional text.
///
/// `columns` (implicitly `width / font_size`) is expressed in ems. Inline code
/// ranges are charged at [`CODE_GLYPH_EM`] per monospace cell, at or above the
/// painted mono advance after [`ESTIMATE_SAFETY`].
pub fn wrapped_lines(text: &str, font_size: f32, width: f32) -> f32 {
    wrapped_lines_in(text, 0, &[], font_size, width)
}

pub fn wrapped_lines_in(
    text: &str,
    base: usize,
    code_ranges: &[Range<usize>],
    font_size: f32,
    width: f32,
) -> f32 {
    let size = font_size.max(1.);
    let available = width.max(1.);
    let mut offset = base;
    let mut rows = 0.;
    for line in text.split('\n') {
        rows += line_rows(line, offset, code_ranges, available, size);
        offset = offset.saturating_add(line.len()).saturating_add(1);
    }
    rows.max(1.)
}

/// Greedy word wrap used by both views. Word boundaries matter: a column that
/// fits one wide word per line can paint far more rows than
/// `ceil(chars / columns)` suggests. `line_start` is the line's absolute byte
/// offset so inline code ranges can be resolved.
fn line_rows(
    line: &str,
    line_start: usize,
    code_ranges: &[Range<usize>],
    available: f32,
    size: f32,
) -> f32 {
    if line.is_empty() {
        return 1.;
    }
    let mut rows: f32 = 1.;
    let mut used: f32 = 0.;
    let mut word_start = line_start;
    for (index, word) in line.split(' ').enumerate() {
        // The separator before this word is the byte just before `word_start`;
        // a leading space is the word start itself. Charging a code-span space
        // at the mono advance matters: a narrow proportional space would fall
        // below the painted mono cell and could hide a wrapped row.
        let separator_offset = if index == 0 {
            word_start
        } else {
            word_start.saturating_sub(1)
        };
        let separator_em = if is_code_offset(code_ranges, separator_offset) {
            CODE_GLYPH_EM
        } else {
            BODY_GLYPH_EM
        } * size
            * ESTIMATE_SAFETY;
        let mut offset = word_start;
        let mut word_em = 0.;
        for grapheme in word.graphemes(true) {
            word_em += grapheme_em(grapheme, is_code_offset(code_ranges, offset));
            offset += grapheme.len();
        }
        let units = word_em * size * ESTIMATE_SAFETY;
        word_start = offset.saturating_add(1);
        if units <= 0. {
            used += separator_em;
            // A run of repeated/trailing spaces must wrap like any other
            // unbreakable token; otherwise a whitespace-only line stays at one
            // row while paint moves it to the next visual row.
            while used > available {
                rows += 1.;
                used = (used - available).max(0.);
            }
            continue;
        }
        let separator = if used > 0. { separator_em } else { 0. };
        if used > 0. && used + separator + units > available {
            rows += 1.;
            used = units;
        } else {
            used += separator + units;
        }
        // Unbreakable runs (CJK text and very long identifiers) wrap at
        // grapheme boundaries.
        while used > available {
            rows += 1.;
            used = (used - available).max(0.);
        }
    }
    rows
}

/// Monospace soft wraps. Every source line is measured independently because
/// `whitespace_normal()` still wraps overlong lines instead of clipping them.
/// Code uses the same greedy word-pack model as prose: wrapping at spaces
/// wastes the tail of each visual row, so `ceil(chars / columns)` can be far
/// below what is painted for lines made of long tokens.
pub fn code_lines(text: &str, font_size: f32, width: f32) -> f32 {
    let size = font_size.max(1.);
    let available = width.max(1.);
    let text = code_display_text(text);
    text.split('\n')
        .map(|line| code_line_rows(line, available, size))
        .sum::<f32>()
        .max(1.)
}

/// Single-line monospace row count, including the newline-free
/// [`code_lines`] path.
fn code_line_rows(line: &str, available: f32, size: f32) -> f32 {
    if line.is_empty() {
        return 1.;
    }
    // One monospace cell per space, inflated by the same safety factor as the
    // glyphs so the estimate stays at or above the shaped result.
    let space = CODE_GLYPH_EM * size * ESTIMATE_SAFETY;
    let mut rows: f32 = 1.;
    let mut used: f32 = 0.;
    for word in line.split(' ') {
        let units: f32 = code_grapheme_columns(word) * CODE_GLYPH_EM * size * ESTIMATE_SAFETY;
        if units <= 0. {
            used += space;
            while used > available {
                rows += 1.;
                used = (used - available).max(0.);
            }
            continue;
        }
        let separator = if used > 0. { space } else { 0. };
        if used > 0. && used + separator + units > available {
            rows += 1.;
            used = units;
        } else {
            used += separator + units;
        }
        // Unbreakable runs (URLs and other long identifiers) wrap at grapheme
        // boundaries.
        while used > available {
            rows += 1.;
            used = (used - available).max(0.);
        }
    }
    rows
}

/// Whole-row estimate shared by Source edit and Rich provisional layout.
/// `monospace` selects the code model; `text` may contain newlines and each
/// source line is counted independently.
pub fn wrap_rows(text: &str, font_size: f32, width: f32, monospace: bool) -> usize {
    let rows = if monospace {
        code_lines(text, font_size, width)
    } else {
        wrapped_lines(text, font_size, width)
    };
    (rows.ceil() as usize).max(1)
}

pub fn code_display_text(text: &str) -> &str {
    // GPUI paints a line after every newline, including the one that merely
    // terminates each virtualized fragment. Keep any actual blank lines.
    text.strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_character_table_is_the_union_of_both_views() {
        for character in ['中', 'あ', '한', 'Ａ', '〈', '☀', '⭐', '⬛', '😀', '🫠'] {
            assert!(is_wide_character(character), "{character:?}");
        }
        assert!(!is_wide_character('A'));
        assert!(!is_wide_character('é'));
    }

    #[test]
    fn grapheme_advances_cover_wide_emoji_and_combining_marks() {
        assert!(grapheme_em("😀", false) >= 1.4);
        assert!(grapheme_em("e\u{301}", false) > grapheme_em("e", false));
        assert!(grapheme_em("中", true) >= 2. * CODE_GLYPH_EM);
        assert!(grapheme_em("\t", true) >= TAB_EM);
    }

    #[test]
    fn code_advance_is_at_least_the_editor_and_reading_models() {
        // Reading's old cell was 0.6 em and the editor's 0.7 em. The union
        // must not regress below either.
        let advance = grapheme_em("W", true);
        assert!(advance >= 0.7, "{advance}");
    }

    #[test]
    fn greedy_wrap_counts_long_words_and_wide_glyphs() {
        let width = 100.;
        let size = 10.;
        assert!(wrapped_lines(&"W".repeat(100), size, width) > 1.);
        assert!(wrapped_lines("中文段落", size, 20.) > 1.);
        assert!(wrapped_lines("a b c", size, 10_000.) >= 1.);
        assert_eq!(wrapped_lines("", size, width), 1.);
    }

    #[test]
    fn inline_code_ranges_never_lower_the_proportional_estimate() {
        let text = "iijl W iijl W";
        let code = 5..9; // " W i"? range only needs to mark some narrow glyphs
        let proportional = wrapped_lines(text, 16., 40.);
        let with_code = wrapped_lines_in(text, 0, &[code], 16., 40.);
        assert!(with_code >= proportional);
    }

    #[test]
    fn code_rows_handle_tabs_and_wide_glyphs() {
        let rows = code_lines("\tfn main() { println!(\"中\"); }", 14., 80.);
        assert!(rows >= 2., "{rows}");
        assert_eq!(code_lines("", 14., 80.), 1.);
    }
}
