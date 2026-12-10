//! Byte-preserving omission of passive Markdown syntax. Input remains in
//! source coordinates; the painter applies these ranges to its display map.

use std::ops::Range;

use pulldown_cmark::{Event, LinkType, Tag, TagEnd};

use crate::rendering::markdown_input::fragment_events;

use super::{native_links, styled_inline};

pub(super) fn quote_prefixes(line: &str) -> Vec<Range<usize>> {
    let bytes = line.as_bytes();
    let mut start = 0;
    let mut ranges = Vec::new();
    while let Some(rest) = bytes.get(start..) {
        let spaces = rest.iter().take(3).take_while(|ch| **ch == b' ').count();
        let marker = start + spaces;
        if bytes.get(marker) != Some(&b'>') {
            break;
        }
        let end = marker + 1 + usize::from(matches!(bytes.get(marker + 1), Some(b' ' | b'\t')));
        ranges.push(start..end);
        start = end;
    }
    ranges
}

pub(super) fn heading_prefix(line: &str, after_quote: usize) -> Option<Range<usize>> {
    let text = line.get(after_quote..)?;
    let start = after_quote + text.len() - text.trim_start_matches(' ').len();
    let hashes = line[start..]
        .bytes()
        .take_while(|byte| *byte == b'#')
        .count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let padding = line[start + hashes..]
        .bytes()
        .take_while(|byte| matches!(byte, b' ' | b'\t'))
        .count();
    (padding != 0 || start + hashes == line.len()).then_some(start..start + hashes + padding)
}

/// Start byte of a trailing heading attribute block (`{#id}`, `{.class}`,
/// `{key=value}`), using the same backwards scan as pulldown-cmark.
pub(super) fn heading_attribute_start(line: &str, opening_end: usize) -> Option<usize> {
    let bytes = line.as_bytes();
    let end = line.trim_end_matches([' ', '\t', '\r']).len();
    if end <= opening_end || bytes.get(end - 1) != Some(&b'}') {
        return None;
    }
    let mut ix = end - 1;
    loop {
        if ix <= opening_end {
            return None;
        }
        ix -= 1;
        match bytes[ix] {
            b'{' => break,
            // Pulldown refuses blocks containing these bytes; anything that
            // it does not treat as attributes must stay prose.
            b'}' | b'<' | b'>' | b'\\' | b'\n' | b'\r' => return None,
            _ => {}
        }
    }
    Some(ix)
}

/// The trailing attribute block of a heading, including the whitespace that
/// separates it from the prose. Used for setext headings, which have no ATX
/// opening marker for [`heading_suffix`] to anchor on.
pub(super) fn heading_attribute_suffix(line: &str, body_start: usize) -> Option<Range<usize>> {
    let attribute_start = heading_attribute_start(line, body_start)?;
    let start = line[..attribute_start]
        .trim_end_matches([' ', '\t'])
        .len()
        .max(body_start);
    (start < line.len()).then_some(start..line.len())
}

/// Trailing structure of an ATX heading: optional heading attributes, an
/// optional closing hash run, and the separating/trailing whitespace. The
/// prose body ends at `range.start`.
///
/// A closing ATX hash run is structural only when preceded by whitespace.
/// The opening range already accounts for an empty heading such as `# ###`.
pub(super) fn heading_suffix(line: &str, opening: &Range<usize>) -> Option<Range<usize>> {
    let mut content_end = line.trim_end_matches([' ', '\t', '\r']).len();
    if let Some(attribute_start) = heading_attribute_start(line, opening.end) {
        // Pull the attribute block and the whitespace before it out of the
        // prose body before looking for a closing hash run.
        content_end = line[..attribute_start]
            .trim_end_matches([' ', '\t'])
            .len()
            .max(opening.end);
    }
    let trimmed = &line[..content_end];
    let body = trimmed.trim_end_matches('#');
    let start = if body.len() < trimmed.len() && body.ends_with([' ', '\t']) {
        body.trim_end_matches([' ', '\t']).len().max(opening.end)
    } else {
        trimmed.len()
    };
    (start < line.len() && start >= opening.end).then_some(start..line.len())
}

pub(super) fn quote_depth(index: &super::blocks::BlockIndex, line: usize) -> usize {
    use super::blocks::BlockKind;
    let Some(block) = index.block_at_line(line) else {
        return 0;
    };
    usize::from(block.kind == BlockKind::BlockQuote)
        + index
            .ancestors(block.id)
            .filter(|&id| {
                index
                    .block(id)
                    .is_some_and(|b| b.kind == BlockKind::BlockQuote)
            })
            .count()
}

pub(super) fn alert_label(kind: pulldown_cmark::BlockQuoteKind) -> &'static str {
    use pulldown_cmark::BlockQuoteKind;
    match kind {
        BlockQuoteKind::Note => tr!("备注", "Note"),
        BlockQuoteKind::Tip => tr!("提示", "Tip"),
        BlockQuoteKind::Important => tr!("重要", "Important"),
        BlockQuoteKind::Warning => tr!("警告", "Warning"),
        BlockQuoteKind::Caution => tr!("谨慎", "Caution"),
    }
}

/// Plain anchors have no rendered text. The rest of HTML remains editable
/// unless the sanitized media/HTML renderer owns it.
pub(super) fn is_empty_anchor(line: &str) -> bool {
    let line = line.trim();
    let Some(id) = line
        .strip_prefix("<a id=\"")
        .and_then(|line| line.strip_suffix("\"></a>"))
    else {
        return false;
    };
    !id.is_empty()
        && id
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_' | b'.' | b':'))
}

/// Infer inline delimiter ranges from actual Markdown events. The visible line
/// may be a bounded prefix; unmatched constructs stay literal. No rendered
/// string is copied back into the source, even if escapes are collapsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InlineStyle {
    Strong,
    Emphasis,
    Strike,
    Code,
    Link,
    TagLink,
    Highlight,
    StyledHtml(styled_inline::Appearance),
}

#[derive(Default)]
pub(super) struct InlineProjection {
    pub hidden: Vec<Range<usize>>,
    pub styles: Vec<(Range<usize>, InlineStyle)>,
    /// Full source ranges being edited, including descendants. Other
    /// replacements on the line must leave those bytes alone too.
    pub revealed: Vec<Range<usize>>,
    /// Paired emphasis/strong/code delimiters hidden at a collapsed caret
    /// immediately after the closer. The canvas still verifies the final map.
    pub backspace_pair: Option<[Range<usize>; 2]>,
    pub links: Vec<native_links::Link>,
}

/// Formatting parsed from a multi-line CommonMark construct. All ranges use
/// absolute source byte offsets so each native row can project its own slice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CrosslineInlineMarkup {
    pub source_range: Range<usize>,
    pub hidden: [Range<usize>; 2],
    pub style_range: Range<usize>,
    pub style: InlineStyle,
    pub link_target: Option<String>,
}

impl CrosslineInlineMarkup {
    pub(super) fn new(
        source_range: Range<usize>,
        style_range: Range<usize>,
        style: InlineStyle,
        link_target: Option<String>,
    ) -> Self {
        Self {
            hidden: [
                source_range.start..style_range.start,
                style_range.end..source_range.end,
            ],
            source_range,
            style_range,
            style,
            link_target,
        }
    }
}

pub(super) fn inline_delimiter_style(tag: &Tag<'_>, markup: &str) -> Option<(InlineStyle, usize)> {
    match tag {
        Tag::Strong => Some((InlineStyle::Strong, 2)),
        Tag::Emphasis => Some((InlineStyle::Emphasis, 1)),
        Tag::Strikethrough => Some((
            InlineStyle::Strike,
            if markup.starts_with("~~") { 2 } else { 1 },
        )),
        _ => None,
    }
}

pub(super) fn inline_markers(
    source: &str,
    preserve: impl Fn(&Range<usize>) -> bool,
    table_cell: bool,
) -> Vec<Range<usize>> {
    inline_projection(source, preserve, None, table_cell, false).hidden
}

pub(super) fn strike_at_caret(range: &Range<usize>, caret: Option<usize>) -> bool {
    // Keep both delimiter edges visible so the caret can move across and
    // remove their original bytes without the display changing mid-edit.
    caret.is_some_and(|caret| range.start <= caret && caret <= range.end)
}

pub(super) fn for_each_inline_event(source: &str, mut visit: impl FnMut(Event<'_>, Range<usize>)) {
    if source.is_empty() {
        return;
    }
    // A prefixed word and separating space prevent indentation, list markers
    // and other block syntax from swallowing inline content. The space also
    // keeps a leading single tilde eligible as a GFM strikethrough delimiter.
    const PREFIX: &str = "x ";
    let mut paragraph = String::with_capacity(source.len() + PREFIX.len());
    paragraph.push_str(PREFIX);
    paragraph.push_str(source);
    for (event, range) in fragment_events(&paragraph) {
        if range.start >= PREFIX.len() && range.end > range.start && range.end <= paragraph.len() {
            visit(event, range.start - PREFIX.len()..range.end - PREFIX.len());
        }
    }
}

pub(super) fn inline_projection(
    source: &str,
    preserve: impl Fn(&Range<usize>) -> bool,
    caret: Option<usize>,
    table_cell: bool,
    render_html: bool,
) -> InlineProjection {
    project_inline(
        source,
        preserve,
        caret,
        table_cell,
        render_html,
        None,
        Vec::new(),
    )
}

pub(super) fn line_projection(
    source: &str,
    preserve: impl Fn(&Range<usize>) -> bool,
    caret: Option<usize>,
    render_html: bool,
    protected: Option<Vec<Range<usize>>>,
    revealed: Vec<Range<usize>>,
) -> InlineProjection {
    project_inline(
        source,
        preserve,
        caret,
        false,
        render_html,
        protected,
        revealed,
    )
}

/// Revealed ranges are sorted and merged when the projection is constructed.
pub(super) fn overlaps_revealed(range: &Range<usize>, revealed: &[Range<usize>]) -> bool {
    let start = revealed.partition_point(|other| other.end <= range.start);
    revealed
        .get(start)
        .is_some_and(|other| other.start < range.end)
}

fn merge_revealed(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.sort_unstable_by_key(|range| range.start);
    let mut count = 0;
    for i in 0..ranges.len() {
        if count > 0 && ranges[i].start <= ranges[count - 1].end {
            ranges[count - 1].end = ranges[count - 1].end.max(ranges[i].end);
        } else {
            ranges[count] = ranges[i].clone();
            count += 1;
        }
    }
    ranges.truncate(count);
    ranges
}

fn project_inline(
    source: &str,
    preserve: impl Fn(&Range<usize>) -> bool,
    caret: Option<usize>,
    table_cell: bool,
    render_html: bool,
    mut link_protected: Option<Vec<Range<usize>>>,
    mut revealed: Vec<Range<usize>>,
) -> InlineProjection {
    let parse_events = source
        .bytes()
        .any(|byte| matches!(byte, b'*' | b'_' | b'~' | b'`' | b'[' | b'\\' | b'=' | b'<'))
        || (link_protected.is_some() && source.contains('$'));
    if !parse_events && link_protected.is_none() {
        return InlineProjection {
            revealed: merge_revealed(revealed),
            ..InlineProjection::default()
        };
    }
    let mut hidden = Vec::new();
    let mut styles = Vec::new();
    let mut literal = Vec::new();
    let mut styled = styled_inline::Pairing::default();
    let mut markdown_links = Vec::<(Range<usize>, usize)>::new();
    let mut backspace_pair = None;
    let event_source = if parse_events { source } else { "" };
    for_each_inline_event(event_source, |event, range| {
        if let Some((link, label_end)) = markdown_links.last_mut()
            && link.start < range.start
            && range.end < link.end
        {
            *label_end = (*label_end).max(range.end);
        }
        if matches!(
            event,
            Event::Code(_) | Event::InlineMath(_) | Event::DisplayMath(_) | Event::InlineHtml(_)
        ) {
            literal.push(range.clone());
        }
        // The parser excludes a consumed backslash from the start of its
        // text event. Code, math and HTML tags are separate event types and
        // keep their original characters here.
        if matches!(event, Event::Text(_))
            && range.start > 0
            && source.as_bytes()[range.start - 1] == b'\\'
            && source.as_bytes()[range.start].is_ascii_punctuation()
        {
            let slashes = source.as_bytes()[..range.start]
                .iter()
                .rev()
                .take_while(|&&byte| byte == b'\\')
                .count();
            if slashes % 2 == 1 && !preserve(&(range.start - 1..range.start + 1)) {
                hidden.push(range.start - 1..range.start);
            }
        }
        let markup = &source[range.clone()];
        if let Some(protected) = &mut link_protected
            && (matches!(
                event,
                Event::Code(_)
                    | Event::InlineMath(_)
                    | Event::DisplayMath(_)
                    | Event::InlineHtml(_)
                    | Event::Html(_)
                    | Event::FootnoteReference(_)
                    | Event::Start(Tag::Image { .. })
            ) || (matches!(event, Event::Start(Tag::Link { .. }))
                && markup.starts_with(['[', '<'])))
        {
            protected.push(range.clone());
        }
        if render_html && matches!(event, Event::InlineHtml(_)) {
            styled.push(markup, range.clone());
        }
        let paired = match event {
            Event::Start(ref tag @ (Tag::Strong | Tag::Emphasis | Tag::Strikethrough)) => {
                let (style, delimiter) = inline_delimiter_style(tag, markup).unwrap();
                Some((style, delimiter))
            }
            Event::Code(_) => Some((
                InlineStyle::Code,
                markup.bytes().take_while(|byte| *byte == b'`').count(),
            )),
            Event::Start(Tag::Link {
                link_type: LinkType::Inline,
                ..
            }) if markup.starts_with('[') => {
                markdown_links.push((range.clone(), range.start + 1));
                None
            }
            Event::End(TagEnd::Link) => {
                if markdown_links
                    .last()
                    .is_some_and(|(link, _)| link == &range)
                    && let Some((range, label_end)) = markdown_links.pop()
                    && let Some(relative_close) = source[label_end..range.end].find("](")
                {
                    let close = label_end + relative_close;
                    if preserve(&range) {
                        revealed.push(range.clone());
                    } else {
                        styles.push((range.start + 1..close, InlineStyle::Link));
                        hidden.push(range.start..range.start + 1);
                        hidden.push(close..range.end);
                    }
                    literal.push(close..range.end);
                }
                None
            }
            Event::Start(Tag::Link {
                link_type: LinkType::Autolink | LinkType::Email,
                ..
            }) if markup.starts_with('<') && markup.ends_with('>') => {
                if preserve(&range) {
                    revealed.push(range.clone());
                } else {
                    styles.push((range.start + 1..range.end - 1, InlineStyle::Link));
                    hidden.push(range.start..range.start + 1);
                    hidden.push(range.end - 1..range.end);
                }
                None
            }
            Event::Start(Tag::Link { .. }) if table_cell && !markup.starts_with(['[', '<']) => {
                // Bare links have no hidden delimiters to reveal.
                styles.push((range.clone(), InlineStyle::Link));
                None
            }
            _ => None,
        };
        if let Some((style, paired)) = paired
            && paired > 0
            && markup.len() > paired * 2
        {
            if preserve(&range) || (style == InlineStyle::Strike && strike_at_caret(&range, caret))
            {
                revealed.push(range);
                return;
            }
            let opening = range.start..range.start + paired;
            let closing = range.end - paired..range.end;
            if caret == Some(range.end) {
                backspace_pair = Some([opening.clone(), closing.clone()]);
            }
            styles.push((opening.end..closing.start, style));
            hidden.push(opening);
            hidden.push(closing);
        }
    });
    if source.contains("==") {
        let bytes = source.as_bytes();
        let mut offset = 0;
        while let Some(relative) = source[offset..].find("==") {
            let start = offset + relative;
            let count = bytes[start..]
                .iter()
                .take_while(|&&byte| byte == b'=')
                .count();
            offset = start + count;
            let escaped = bytes[..start]
                .iter()
                .rev()
                .take_while(|&&byte| byte == b'\\')
                .count()
                % 2
                == 1;
            if count != 2 || escaped || literal.iter().any(|range| range.contains(&start)) {
                continue;
            }
            let Some(end) = zorite_markdown::syntax::highlight_close(source, start) else {
                continue;
            };
            if literal.iter().any(|range| range.contains(&end)) {
                continue;
            }
            if preserve(&(start..end + 2)) {
                revealed.push(start..end + 2);
            } else {
                styles.push((start + 2..end, InlineStyle::Highlight));
                let opening = start..start + 2;
                let closing = end..end + 2;
                if caret == Some(closing.end) {
                    backspace_pair = Some([opening.clone(), closing.clone()]);
                }
                hidden.push(opening);
                hidden.push(closing);
            }
            offset = end + 2;
        }
    }
    if table_cell {
        // GFM table cells consume the pipe escape even inside a code span.
        let mut slashes = 0;
        for (i, byte) in source.bytes().enumerate() {
            if byte == b'\\' {
                slashes += 1;
            } else {
                if byte == b'|' && slashes % 2 == 1 && !preserve(&(i - 1..i + 1)) {
                    hidden.push(i - 1..i);
                }
                slashes = 0;
            }
        }
    }
    let mut links =
        link_protected.map_or_else(Vec::new, |ranges| native_links::find(source, ranges));
    for link in &links {
        if link.source != link.label {
            if preserve(&link.source) {
                revealed.push(link.source.clone());
                continue;
            }
            hidden.push(link.source.start..link.label.start);
            hidden.push(link.label.end..link.source.end);
        }
        let style = if source[link.source.clone()].starts_with('#') {
            InlineStyle::TagLink
        } else {
            InlineStyle::Link
        };
        styles.push((link.label.clone(), style));
    }
    // Outer declarations come first so an inner foreground or background
    // can override just its own property.
    for span in styled.spans.iter().rev() {
        if preserve(&span.whole()) {
            revealed.push(span.whole());
        } else {
            styles.push((span.body(), InlineStyle::StyledHtml(span.appearance())));
            let tags = span.tags();
            if caret == Some(tags[1].end) {
                backspace_pair = Some(tags.clone());
            }
            hidden.extend(tags);
        }
    }
    let revealed = merge_revealed(revealed);
    if !revealed.is_empty() {
        hidden.retain(|range| !overlaps_revealed(range, &revealed));
        styles.retain(|(range, _)| !overlaps_revealed(range, &revealed));
        links.retain(|link| !overlaps_revealed(&link.source, &revealed));
        backspace_pair = backspace_pair
            .filter(|pair| !overlaps_revealed(&(pair[0].start..pair[1].end), &revealed));
    }
    InlineProjection {
        hidden,
        styles,
        revealed,
        backspace_pair,
        links,
    }
}

pub(super) fn label_end(markup: &str) -> Option<usize> {
    if !markup.starts_with('[') {
        return None;
    }
    let mut depth = 0;
    let mut escaped = false;
    for (index, byte) in markup.bytes().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match byte {
            b'\\' => escaped = true,
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::html_scripts::project_with_hidden;

    #[test]
    fn full_demo_front_matter_is_one_editable_block_but_plain_rules_are_not() {
        use crate::editor::blocks::{BlockIndex, BlockKind};

        let source = include_str!("../../examples/full-demo/home.zh-en.md");
        let index = BlockIndex::new(source);
        let properties = index.block_at_line(0).unwrap();
        assert_eq!(properties.kind, BlockKind::Metadata);
        assert!(source[properties.source_range.clone()].contains("title:"));
        assert!(!source[properties.source_range.clone()].contains("demo-top"));
        let ordinary = BlockIndex::new("---\n\nOrdinary content\n\n---\n\nBody");
        assert_eq!(ordinary.block_at_line(0).unwrap().kind, BlockKind::Rule);
    }

    #[test]
    fn demo_markers_leave_labels_and_literal_code_intact() {
        let source = "**快捷导航**：[查看](#demo)，`**原样**`。";
        let hidden = inline_markers(source, |_| false, false);
        let projection = project_with_hidden(source, hidden).unwrap();
        assert_eq!(projection.display(), "快捷导航：查看，**原样**。");
        let source_index = source.find('查').unwrap();
        let display_index = projection.display().find('查').unwrap();
        assert_eq!(projection.source_index(display_index), source_index);
        assert_eq!(projection.display_index(source_index), display_index);
    }

    #[test]
    fn revealing_a_supported_inline_construct_hides_no_source_bytes_and_drops_its_style() {
        let cases = [
            ("**text**", InlineStyle::Strong),
            ("_text_", InlineStyle::Emphasis),
            ("~~text~~", InlineStyle::Strike),
            ("==text==", InlineStyle::Highlight),
            ("``text`still code``", InlineStyle::Code),
            ("[text](note.md)", InlineStyle::Link),
            ("[text `] literal`](note.md)", InlineStyle::Link),
            ("[[note|text]]", InlineStyle::Link),
            ("<https://text.test>", InlineStyle::Link),
        ];
        for (construct, style) in cases {
            let source = format!("Before {construct}, sibling **bold**");
            let cursor = source.find("text").unwrap();
            let start = source.find(construct).unwrap();
            let range = start..start + construct.len();
            let preview = |caret| {
                line_projection(
                    &source,
                    |range| caret.is_some_and(|caret| range.contains(&caret)),
                    caret,
                    true,
                    Some(Vec::new()),
                    Vec::new(),
                )
            };
            let passive = preview(None);
            assert!(
                passive
                    .styles
                    .iter()
                    .any(|(span, found)| *found == style && range.contains(&span.start)),
                "{construct}"
            );
            let has_hidden = |projection: &InlineProjection| {
                projection
                    .hidden
                    .iter()
                    .any(|span| range.start < span.end && span.start < range.end)
            };
            assert!(has_hidden(&passive), "{construct}");
            let active = preview(Some(cursor));
            assert!(!has_hidden(&active), "{construct}");
            assert!(
                active
                    .styles
                    .iter()
                    .all(|(span, _)| !range.contains(&span.start)),
                "{construct}"
            );
            let shown = project_with_hidden(&source, active.hidden).unwrap();
            assert_eq!(shown.display(), format!("Before {construct}, sibling bold"));
        }
    }

    #[test]
    fn table_preview_removes_escaped_pipes_without_removing_code_content() {
        let source = r"`alpha \| beta`";
        let projection =
            project_with_hidden(source, inline_markers(source, |_| false, true)).unwrap();
        assert_eq!(projection.display(), "alpha | beta");
    }

    #[test]
    fn single_tilde_strike_projects_chinese_text_and_hides_delimiters() {
        let source = "~过期 scenarioSet暂时下个周期清理（过期9.5KW，共1.6亿）~";
        let projection = inline_projection(source, |_| false, None, false, false);
        let hidden = projection.hidden;
        let styles = projection.styles;
        let projection = project_with_hidden(source, hidden).unwrap();
        assert_eq!(
            projection.display(),
            "过期 scenarioSet暂时下个周期清理（过期9.5KW，共1.6亿）"
        );
        assert_eq!(styles.len(), 1);
        assert_eq!(styles[0].1, InlineStyle::Strike);
    }

    #[test]
    fn crossline_strike_is_indexed_outside_blockquotes() {
        use crate::editor::blocks::{BlockIndex, BlockKind};

        let source = "~~first line\nsecond line~~";
        let index = BlockIndex::new(source);
        assert_eq!(index.block_at_line(0).unwrap().kind, BlockKind::Paragraph);
        let spans = index.inline_markup(0, source.len()).collect::<Vec<_>>();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].style, InlineStyle::Strike);
        assert_eq!(&source[spans[0].source_range.clone()], source);
    }
}
