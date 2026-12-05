//! Disposable source-level probes for rendering code that has no GUI state.
//!
//! The production lexer is included directly. Tests call the same entry point
//! used by the HTML and PDF writers without copying or changing product code.

#[path = "../../../../src/rendering/syntax.rs"]
mod syntax;

/// Return the semantic CSS classes produced for a fenced-code sample.
pub fn highlighted_classes(language: &str, source: &str) -> Vec<&'static str> {
    syntax::highlight(Some(language), source)
        .into_iter()
        .map(|span| span.kind.css_class())
        .collect()
}

/// Verify that recognized spans are ordered, disjoint, non-empty and remain
/// inside the exact UTF-8 source. Whitespace and punctuation may be unstyled;
/// the renderers copy those gaps verbatim between spans.
pub fn spans_are_ordered_and_bounded(language: &str, source: &str) -> bool {
    let spans = syntax::highlight(Some(language), source);
    if spans.is_empty() {
        return false;
    }
    let mut at = 0;
    for span in spans {
        if span.range.start < at
            || span.range.end <= span.range.start
            || span.range.end > source.len()
            || !source.is_char_boundary(span.range.start)
            || !source.is_char_boundary(span.range.end)
        {
            return false;
        }
        at = span.range.end;
    }
    true
}
