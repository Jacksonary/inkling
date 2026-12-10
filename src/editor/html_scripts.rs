//! Display-only inline HTML subscript/superscript projection.
//!
//! Native Rich keeps the Markdown source as its model and normally shapes one
//! source line directly. HTML script markup needs a second, compact display
//! string: `<sub>` and `</sub>` occupy no visible glyphs while the content is
//! represented by its Unicode script equivalent or a shaped script run. The
//! byte map lets shaping, caret geometry, hit testing and selection continue
//! to address the original source.
//!
//! Code spans, fenced code and an active caret/selection deliberately keep the
//! original markup visible. Nothing in this module mutates Markdown.

use std::ops::Range;

use super::inline_script::{InlineScript as ScriptKind, script_char};
use gpui::{Pixels, ShapedLine, SharedString, TextRun, Window};

#[derive(Clone, Debug, PartialEq, Eq)]
struct RawScriptSpan {
    /// The complete `<sub>…</sub>` or `<sup>…</sup>` range.
    range: Range<usize>,
    /// The bytes between the opening and closing tags.
    inner: Range<usize>,
    kind: ScriptKind,
    /// Use the existing Unicode equivalents only when the whole span maps.
    lightweight: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct GlyphOrigin {
    display_start: usize,
    display_end: usize,
    source_start: usize,
    source_end: usize,
}

/// One line's compact Rich display and the exact byte maps between it and the
/// source line. Both indices are local to their respective strings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LineProjection {
    display: String,
    source_len: usize,
    /// For every source byte boundary, the corresponding display boundary.
    source_to_display: Vec<usize>,
    /// Output glyphs in display order. Each glyph remembers the source
    /// character it came from, including replaced Unicode script glyphs.
    glyphs: Vec<GlyphOrigin>,
    /// Source body spans that require a smaller font and a baseline shift.
    shaped_scripts: Vec<(Range<usize>, ScriptKind)>,
}

/// Script layout attached to the same display byte range used by hit testing.
#[derive(Clone, Debug)]
pub(crate) struct ShapedScript {
    pub display: Range<usize>,
    pub text: ShapedLine,
    pub top_offset: Pixels,
}

pub(crate) fn shape_script_runs(
    shaped: &ShapedLine,
    runs: &[TextRun],
    available: Pixels,
    window: &Window,
    scripts: impl IntoIterator<Item = (Range<usize>, ScriptKind)>,
) -> Vec<ShapedScript> {
    // Bidi ordering belongs to the whole paragraph. Keep the Unicode
    // body in the original shaped line whenever splitting would upset it.
    if zorite_markdown::syntax::contains_rtl(&shaped.text) {
        return Vec::new();
    }
    let glyph_boundaries: Vec<_> = shaped
        .runs
        .iter()
        .flat_map(|run| run.glyphs.iter().map(|glyph| glyph.index))
        .collect();
    if !glyph_boundaries.is_sorted() {
        return Vec::new();
    }
    scripts
        .into_iter()
        .filter_map(|(display, kind)| {
            if display.is_empty()
                || !super::is_grapheme_boundary(&shaped.text, display.start)
                || !super::is_grapheme_boundary(&shaped.text, display.end)
                || glyph_boundaries.binary_search(&display.start).is_err()
                || (display.end != shaped.len()
                    && glyph_boundaries.binary_search(&display.end).is_err())
            {
                return None;
            }
            let mut offset = 0;
            let runs: Vec<_> = runs
                .iter()
                .filter_map(|run| {
                    let start = offset.max(display.start);
                    offset += run.len;
                    let end = offset.min(display.end);
                    (start < end).then(|| TextRun {
                        len: end - start,
                        ..run.clone()
                    })
                })
                .collect();
            // The exports use the same relative font size and rise.
            let text = window.text_system().shape_line(
                SharedString::from(shaped.text[display.clone()].to_owned()),
                shaped.font_size * 0.72,
                &runs,
                None,
            );
            // Very long runs still wrap as ordinary text.
            if text.width() > available {
                return None;
            }
            let rise = match kind {
                ScriptKind::Sub => -0.20,
                ScriptKind::Sup => 0.38,
            };
            // GPUI centers the typographic metrics in the line box.
            let baseline_delta = (shaped.ascent - shaped.descent - text.ascent + text.descent) / 2.;
            Some(ShapedScript {
                display,
                text,
                top_offset: baseline_delta - shaped.font_size * rise,
            })
        })
        .collect()
}

impl LineProjection {
    pub(crate) fn display(&self) -> &str {
        &self.display
    }

    pub(super) fn shape_scripts(
        &self,
        shaped: &ShapedLine,
        runs: &[TextRun],
        available: Pixels,
        window: &Window,
    ) -> Vec<ShapedScript> {
        if self.shaped_scripts.is_empty() {
            return Vec::new();
        }
        shape_script_runs(
            shaped,
            runs,
            available,
            window,
            self.shaped_scripts.iter().map(|(range, kind)| {
                (
                    self.display_index(range.start)..self.display_index(range.end),
                    *kind,
                )
            }),
        )
    }

    /// Project a source-local byte boundary into the shaped display string.
    /// Callers only pass UTF-8 character boundaries.
    pub(crate) fn display_index(&self, source_index: usize) -> usize {
        let index = source_index.min(self.source_len);
        self.source_to_display
            .get(index)
            .copied()
            .unwrap_or(self.display.len())
            .min(self.display.len())
    }

    /// Map a display byte boundary produced by shaping back into the source.
    /// For a replaced script glyph, its leading edge is the source character
    /// start and its trailing edge is the source character end.
    pub(crate) fn source_index(&self, display_index: usize) -> usize {
        let index = display_index.min(self.display.len());
        if index == self.display.len() {
            return self.source_len;
        }
        if index == 0
            && let Some(glyph) = self.glyphs.first()
        {
            return glyph.source_start;
        }
        if let Some(glyph) = self
            .glyphs
            .iter()
            .find(|glyph| glyph.display_start == index)
        {
            return glyph.source_start;
        }
        if let Some(glyph) = self
            .glyphs
            .iter()
            .rev()
            .find(|glyph| glyph.display_start < index && index <= glyph.display_end)
        {
            return glyph.source_end;
        }
        self.glyphs
            .iter()
            .find(|glyph| glyph.display_start > index)
            .map_or(self.source_len, |glyph| glyph.source_start)
    }
}

/// Build a compact display projection for one source line.
///
/// `line_start` and the caret/selection/literal ranges are absolute document
/// bytes. `literal_ranges` covers inline code and inline math; script markup in
/// those ranges must remain literal. Returning `None` means the caller should
/// shape the original source line unchanged.
pub(crate) fn project_line(
    line: &str,
    line_start: usize,
    cursor_byte: usize,
    selection_bytes: Option<(usize, usize)>,
    render_html: bool,
    code_literal: bool,
    literal_ranges: impl IntoIterator<Item = Range<usize>>,
) -> Option<LineProjection> {
    script_spans(
        line,
        line_start,
        cursor_byte,
        selection_bytes,
        render_html,
        code_literal,
        literal_ranges,
    )
    .and_then(|spans| build_projection(line, spans, Vec::new()))
}

pub(super) fn revealed_scripts(
    line: &str,
    render_html: bool,
    preserve: impl Fn(&Range<usize>) -> bool,
) -> impl Iterator<Item = Range<usize>> {
    let spans = if render_html && contains_script_tag(line) {
        raw_script_spans(line)
    } else {
        Vec::new()
    };
    spans
        .into_iter()
        .map(|span| span.range)
        .filter(move |range| preserve(range))
}

pub(super) fn project_with_hidden(line: &str, hidden: Vec<Range<usize>>) -> Option<LineProjection> {
    build_projection(line, Vec::new(), hidden)
}

impl LineProjection {
    /// Combine source marker omissions with an existing script projection.
    pub(super) fn omitting(self, source: &str, hidden: Vec<Range<usize>>) -> Self {
        if hidden.is_empty() {
            return self;
        }
        let (display, source_to_display, glyphs) =
            omit_glyphs(&self.display, self.source_to_display, self.glyphs, hidden);
        Self {
            display,
            source_to_display,
            glyphs,
            source_len: source.len(),
            shaped_scripts: self.shaped_scripts,
        }
    }

    /// Replace a visible ASCII prefix with its rendered label while retaining
    /// the exact source boundaries for editing, selection and hit testing.
    pub(super) fn replacing(mut self, source: Range<usize>, replacement: &str) -> Self {
        let start = self.display_index(source.start);
        let end = self.display_index(source.end);
        if start == end || self.display[start..end] == *replacement {
            return self;
        }
        self.display.replace_range(start..end, replacement);
        let new_end = start + replacement.len();
        for boundary in &mut self.source_to_display {
            if *boundary >= end {
                *boundary = new_end + (*boundary - end);
            } else if *boundary > start {
                *boundary = start;
            }
        }
        self.glyphs.retain_mut(|glyph| {
            if glyph.display_start >= end {
                glyph.display_start = new_end + (glyph.display_start - end);
                glyph.display_end = new_end + (glyph.display_end - end);
            } else if glyph.display_end > start {
                return false;
            }
            true
        });
        let at = self
            .glyphs
            .partition_point(|glyph| glyph.display_start < start);
        self.glyphs.insert(
            at,
            GlyphOrigin {
                display_start: start,
                display_end: new_end,
                source_start: source.start,
                source_end: source.end,
            },
        );
        self
    }
}

pub(super) fn project_with_label(
    line: &str,
    projection: Option<LineProjection>,
    marker: Range<usize>,
    label: &str,
) -> LineProjection {
    let projection = projection.unwrap_or_else(|| {
        let mut display = String::with_capacity(line.len());
        let mut source_to_display = vec![0; line.len() + 1];
        let mut glyphs = Vec::new();
        copy_source_range(
            line,
            0..line.len(),
            &mut display,
            &mut source_to_display,
            &mut glyphs,
        );
        LineProjection {
            display,
            source_to_display,
            glyphs,
            source_len: line.len(),
            shaped_scripts: Vec::new(),
        }
    });
    projection.replacing(marker, label)
}

fn script_spans(
    line: &str,
    line_start: usize,
    cursor_byte: usize,
    selection_bytes: Option<(usize, usize)>,
    render_html: bool,
    code_literal: bool,
    literal_ranges: impl IntoIterator<Item = Range<usize>>,
) -> Option<Vec<RawScriptSpan>> {
    if !render_html || code_literal || !contains_script_tag(line) {
        return None;
    }

    let code_ranges = inline_code_ranges(line);
    let literals: Vec<Range<usize>> = literal_ranges
        .into_iter()
        .filter_map(|range| {
            let start = range.start.saturating_sub(line_start);
            let end = range.end.checked_sub(line_start)?;
            (start < end && start < line.len())
                .then_some(start.min(line.len())..end.min(line.len()))
        })
        .chain(code_ranges)
        .collect();

    let mut spans = Vec::new();
    for raw in raw_script_spans(line) {
        let active = cursor_byte >= line_start + raw.range.start
            && cursor_byte <= line_start + raw.range.end;
        let selected = selection_bytes.is_some_and(|(start, end)| {
            start < line_start + raw.range.end && end > line_start + raw.range.start
        });
        let literal = literals
            .iter()
            .any(|range| range.start < raw.range.end && range.end > raw.range.start);
        if active || selected || literal {
            continue;
        }
        spans.push(raw);
    }
    if spans.is_empty() {
        return None;
    }

    Some(spans)
}

fn contains_script_tag(line: &str) -> bool {
    let lower = line.as_bytes();
    lower
        .windows(4)
        .any(|window| window.eq_ignore_ascii_case(b"<sub"))
        || lower
            .windows(4)
            .any(|window| window.eq_ignore_ascii_case(b"<sup"))
}

fn build_projection(
    line: &str,
    spans: Vec<RawScriptSpan>,
    hidden: Vec<Range<usize>>,
) -> Option<LineProjection> {
    if spans.is_empty() && hidden.is_empty() {
        return None;
    }
    let mut display = String::with_capacity(line.len());
    let mut source_to_display = vec![0usize; line.len() + 1];
    let mut glyphs = Vec::new();
    let mut source_cursor = 0usize;
    let mut shaped_scripts = Vec::new();

    for span in spans {
        copy_source_range(
            line,
            source_cursor..span.range.start,
            &mut display,
            &mut source_to_display,
            &mut glyphs,
        );

        // The opening tag has no display width. Every source boundary through
        // it therefore projects to the first inner display boundary.
        let script_display_start = display.len();
        if span.range.start <= span.inner.start {
            source_to_display[span.range.start..=span.inner.start].fill(script_display_start);
        }

        if span.lightweight {
            for (offset, source_char) in line[span.inner.clone()].char_indices() {
                let mapped = map_script_char(span.kind, source_char)
                    .expect("lightweight runs have a Unicode equivalent for every character");
                let source_start = span.inner.start + offset;
                let source_end = source_start + source_char.len_utf8();
                let display_start = display.len();
                display.push(mapped);
                let display_end = display.len();
                source_to_display[source_start] = display_start;
                source_to_display[source_end] = display_end;
                glyphs.push(GlyphOrigin {
                    display_start,
                    display_end,
                    source_start,
                    source_end,
                });
            }
        } else {
            copy_source_range(
                line,
                span.inner.clone(),
                &mut display,
                &mut source_to_display,
                &mut glyphs,
            );
            shaped_scripts.push((span.inner.clone(), span.kind));
        }
        source_to_display[span.inner.end] = display.len();

        // The closing tag also has no width. Its trailing boundary is the
        // display edge before the following source character.
        if span.inner.end <= span.range.end {
            source_to_display[span.inner.end..=span.range.end].fill(display.len());
        }
        source_cursor = span.range.end;
    }

    copy_source_range(
        line,
        source_cursor..line.len(),
        &mut display,
        &mut source_to_display,
        &mut glyphs,
    );
    source_to_display[line.len()] = display.len();

    let (display, source_to_display, glyphs) =
        omit_glyphs(&display, source_to_display, glyphs, hidden);
    Some(LineProjection {
        display,
        source_len: line.len(),
        source_to_display,
        glyphs,
        shaped_scripts,
    })
}

fn omit_glyphs(
    original: &str,
    mut source_to_display: Vec<usize>,
    glyphs: Vec<GlyphOrigin>,
    mut hidden: Vec<Range<usize>>,
) -> (String, Vec<usize>, Vec<GlyphOrigin>) {
    if hidden.is_empty() {
        return (original.to_owned(), source_to_display, glyphs);
    }
    hidden.sort_unstable_by_key(|range| range.start);
    let mut display = String::with_capacity(original.len());
    let mut display_to_output = vec![0; original.len() + 1];
    let mut retained = Vec::with_capacity(glyphs.len());
    let mut ignored = 0;
    for glyph in glyphs {
        while hidden
            .get(ignored)
            .is_some_and(|range| range.end <= glyph.source_start)
        {
            ignored += 1;
        }
        let start = display.len();
        display_to_output[glyph.display_start] = start;
        if !hidden
            .get(ignored)
            .is_some_and(|range| range.start <= glyph.source_start && glyph.source_end <= range.end)
        {
            display.push_str(&original[glyph.display_start..glyph.display_end]);
            retained.push(GlyphOrigin {
                display_start: start,
                display_end: display.len(),
                ..glyph
            });
        }
        display_to_output[glyph.display_end] = display.len();
    }
    for display_index in &mut source_to_display {
        *display_index = display_to_output[*display_index];
    }
    (display, source_to_display, retained)
}

fn copy_source_range(
    line: &str,
    range: Range<usize>,
    display: &mut String,
    source_to_display: &mut [usize],
    glyphs: &mut Vec<GlyphOrigin>,
) {
    for (relative, source_char) in line[range.clone()].char_indices() {
        let source_start = range.start + relative;
        let source_end = source_start + source_char.len_utf8();
        let display_start = display.len();
        display.push(source_char);
        let display_end = display.len();
        source_to_display[source_start] = display_start;
        source_to_display[source_end] = display_end;
        glyphs.push(GlyphOrigin {
            display_start,
            display_end,
            source_start,
            source_end,
        });
    }
}

fn raw_script_spans(line: &str) -> Vec<RawScriptSpan> {
    let mut spans = Vec::new();
    let mut stack = Vec::<(Range<usize>, ScriptKind)>::new();
    super::native_markup::for_each_inline_event(line, |event, range| {
        if !matches!(event, pulldown_cmark::Event::InlineHtml(_)) {
            return;
        }
        let Some(markup) = line[range.clone()]
            .strip_prefix('<')
            .and_then(|tag| tag.strip_suffix('>'))
        else {
            return;
        };
        let closing = markup.starts_with('/');
        let name = markup.strip_prefix('/').unwrap_or(markup).trim_end();
        let kind = if name.eq_ignore_ascii_case("sub") {
            ScriptKind::Sub
        } else if name.eq_ignore_ascii_case("sup") {
            ScriptKind::Sup
        } else {
            return;
        };
        if !closing {
            stack.push((range, kind));
            return;
        }
        let Some((open, open_kind)) = stack.pop() else {
            return;
        };
        if kind != open_kind {
            stack.clear();
            return;
        }
        let inner = open.end..range.start;
        let body = &line[inner.clone()];
        // The editable projection supports same-line text. Keep nested or
        // other raw HTML visible until the editor can represent its structure.
        if !stack.is_empty() || body.contains('<') {
            return;
        }
        spans.push(RawScriptSpan {
            range: open.start..range.end,
            inner,
            kind,
            lightweight: body.chars().all(|ch| map_script_char(kind, ch).is_some()),
        });
    });
    spans
}

fn escaped_at(line: &str, byte: usize) -> bool {
    let mut slashes = 0usize;
    let mut cursor = byte;
    while cursor > 0 && line.as_bytes()[cursor - 1] == b'\\' {
        slashes += 1;
        cursor -= 1;
    }
    slashes % 2 == 1
}

pub(super) fn inline_code_ranges(line: &str) -> Vec<Range<usize>> {
    let mut runs = Vec::new();
    let bytes = line.as_bytes();
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        if bytes[cursor] != b'`' {
            cursor += 1;
            continue;
        }
        if escaped_at(line, cursor) {
            cursor += 1;
            continue;
        }
        let start = cursor;
        while bytes.get(cursor) == Some(&b'`') {
            cursor += 1;
        }
        runs.push((start, cursor, cursor - start));
    }

    let mut ranges = Vec::new();
    let mut run = 0usize;
    while run < runs.len() {
        let (start, _, width) = runs[run];
        let mut close = None;
        for (candidate, (_, candidate_end, candidate_width)) in
            runs.iter().enumerate().skip(run + 1)
        {
            if *candidate_width == width {
                close = Some((candidate, *candidate_end));
                break;
            }
        }
        if let Some((candidate, end)) = close {
            ranges.push(start..end);
            run = candidate + 1;
        } else {
            // An unmatched backtick run may close on a later source line. Be
            // conservative on this line and keep everything after it literal.
            ranges.push(start..line.len());
            break;
        }
    }
    ranges
}

/// Unicode script equivalents that are visually safe and stable across common
/// system fonts. Other text is shaped as a complete script span.
fn map_script_char(kind: ScriptKind, source: char) -> Option<char> {
    if source.is_whitespace() {
        Some(source)
    } else {
        script_char(kind, source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn projection_contains_raw(projection: &LineProjection) -> bool {
        projection.display().contains("<sub>")
            || projection.display().contains("</sub>")
            || projection.display().contains("<sup>")
            || projection.display().contains("</sup>")
    }

    #[test]
    fn reported_h2o_subscripts_project_to_shifted_unicode_glyphs() {
        let source = "H<sub>2</sub>O";
        let projection = project_line(source, 0, 0, None, true, false, []).unwrap();
        assert_eq!(projection.display(), "H₂O");
        assert!(!projection_contains_raw(&projection));

        // H (0..1), the opening tag, the inner 2 (6..7), the closing tag, O.
        assert_eq!(projection.display_index(0), 0);
        assert_eq!(projection.display_index(1), 1);
        assert_eq!(projection.display_index(6), 1);
        assert_eq!(projection.display_index(7), 4);
        assert_eq!(projection.display_index(13), 4);
        assert_eq!(projection.display_index(14), 5);

        // Hit-testing the subscript glyph maps back to the source digit, not a
        // byte inside `<sub>` or `</sub>`.
        assert_eq!(projection.source_index(1), 6);
        assert_eq!(projection.source_index(2), 7);
        assert_eq!(projection.source_index(4), 13);
    }

    #[test]
    fn superscripts_and_utf8_context_keep_exact_source_boundaries() {
        let source = "前<sup>2</sup>后";
        let projection = project_line(source, 100, 100, None, true, false, []).unwrap();
        assert_eq!(projection.display(), "前²后");
        assert_eq!(&source[..3], "前");
        assert_eq!(projection.display_index(3), 3);
        assert_eq!(
            projection.display_index(source.find('后').unwrap()),
            3 + '²'.len_utf8()
        );
        assert_eq!(
            projection.display_index(source.len()),
            projection.display().len()
        );
        assert_eq!(projection.source_index(3), 8);
        assert_eq!(projection.source_index(4), 9);
    }

    #[test]
    fn active_construct_and_selection_reveal_exact_markup() {
        let source = "H<sub>2</sub>O and E=mc<sup>2</sup>";
        let inside_inner = source.find('2').unwrap();
        let projection = project_line(source, 0, inside_inner, None, true, false, []).unwrap();
        assert!(projection.display().contains("<sub>2</sub>"));
        assert!(projection.display().contains("²"));

        let selected = 1..source.len() - 1;
        assert!(
            project_line(
                source,
                0,
                0,
                Some((selected.start, selected.end)),
                true,
                false,
                [],
            )
            .is_none()
        );
    }

    #[test]
    fn render_html_false_fenced_code_and_inline_code_stay_literal() {
        let source = "H<sub>2</sub>O";
        assert!(project_line(source, 0, 0, None, false, false, []).is_none());
        assert!(project_line(source, 0, 0, None, true, true, []).is_none());

        let inline = "`H<sub>2</sub>O` and H<sub>2</sub>O";
        let projection = project_line(inline, 0, 0, None, true, false, []).unwrap();
        assert!(projection.display().starts_with("`H<sub>2</sub>O`"));
        assert!(projection.display().ends_with("H₂O"));
    }

    #[test]
    fn script_tags_in_nested_html_or_literal_text_stay_raw() {
        let nested = "H<sub><sup>2</sup></sub>O";
        assert!(project_line(nested, 0, 0, None, true, false, []).is_none());
        let escaped = r"H\<sub>2\</sub>O";
        assert!(project_line(escaped, 0, 0, None, true, false, []).is_none());
        let link = r#"[note](note.md "H<sub>2</sub>O")"#;
        assert!(project_line(link, 0, 0, None, true, false, []).is_none());
        let attribute = r#"<span data-test="H<sub>2</sub>O">example</span>"#;
        assert!(project_line(attribute, 0, 0, None, true, false, []).is_none());

        let comment = "<!-- H<sub>2</sub>O --> H<sub>2</sub>O";
        let projection = project_line(comment, 0, 0, None, true, false, []).unwrap();
        assert!(projection.display().contains("<!-- H<sub>2</sub>O -->"));
        assert!(projection.display().ends_with("H₂O"));
    }

    #[test]
    fn literal_ranges_from_inline_math_remain_raw() {
        let source = "H<sub>2</sub>O $x<sub>2</sub>$";
        let formula = source.find('$').unwrap()..source.len();
        let projection = project_line(source, 0, 0, None, true, false, [formula]).unwrap();
        assert_eq!(projection.display(), "H₂O $x<sub>2</sub>$");
    }

    #[test]
    fn inverted_script_boundaries_are_skipped_instead_of_panicking() {
        // The parser does not produce inverted ranges, but a defensive range
        // fill must silently skip them rather than panic.
        let opening_inverted = RawScriptSpan {
            range: 5..10,
            inner: 3..8,
            kind: ScriptKind::Sub,
            lightweight: true,
        };
        assert!(build_projection("0123456789", vec![opening_inverted], Vec::new()).is_some());

        let closing_inverted = RawScriptSpan {
            range: 0..4,
            inner: 1..6,
            kind: ScriptKind::Sup,
            lightweight: true,
        };
        assert!(build_projection("0123456789", vec![closing_inverted], Vec::new()).is_some());
    }
}
