//! Source facts for one immutable UTF-8 Markdown input, before HTML sanitizing.
//!
//! Events retain Pulldown's nesting; their spans are not a partition. Use
//! `segments()` to walk the original bytes without gaps or overlaps.

use std::{borrow::BorrowMut, ops::Range, sync::OnceLock, vec::IntoIter};

use pulldown_cmark::{CodeBlockKind, Event, OffsetIter, Options, Parser, Tag, TagEnd};

use super::{
    SourceDisclosure, block_compat, front, image_syntax, markdown_targets::ReferenceFacts,
    source_lines::lines_with_endings,
};

/// The fixed Markdown semantics shared by editing, Reading, and export.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MarkdownProfile {
    options: Options,
}

impl MarkdownProfile {
    pub(crate) const INKLING: Self = Self {
        options: Options::ENABLE_TABLES
            .union(Options::ENABLE_FOOTNOTES)
            .union(Options::ENABLE_STRIKETHROUGH)
            .union(Options::ENABLE_TASKLISTS)
            .union(Options::ENABLE_MATH)
            .union(Options::ENABLE_GFM)
            .union(Options::ENABLE_HEADING_ATTRIBUTES),
    };

    pub(crate) const fn options(self) -> Options {
        self.options
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PositionedEvent<'a> {
    /// Parser value; it can contain decoded text or a rewritten destination.
    pub event: Event<'a>,
    /// Byte range in the original source. Start and end events carry the whole
    /// construct's range, so e.g. an image has its own span inside a link.
    pub span: Range<usize>,
    /// Explicit display width of a Markdown image on its own line.
    pub image_width: Option<f32>,
}

impl<'a> PositionedEvent<'a> {
    pub(super) fn new(event: Event<'a>, span: Range<usize>) -> Self {
        Self {
            event,
            span,
            image_width: None,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ReferenceDefinition<S = String> {
    /// Label as recorded by Pulldown for its case insensitive matching.
    pub label: S,
    /// Resolved destination and title, which may differ from the original.
    pub destination: S,
    pub title: Option<S>,
    pub span: Range<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceSegmentKind {
    /// Verified byte identical content in a parser text, code, or math value.
    Literal,
    /// Markdown markup such as delimiters, markers, or a reference definition.
    Syntax,
    /// BOM or whitespace outside a recognized payload.
    Trivia,
    /// Raw HTML, metadata, a parser transformation, or other bytes without a
    /// verified breakdown. Read the bytes through the span.
    Opaque,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SourceSegment {
    pub kind: SourceSegmentKind,
    pub span: Range<usize>,
}

struct RawSnapshot {
    events: Vec<PositionedEvent<'static>>,
    definitions: Vec<ReferenceDefinition>,
}

/// One input for all projections. Use `&str` for a short lived input or pass
/// the revision's existing `Arc<str>` to cache it without copying the source.
pub(crate) struct PositionedMarkdown<S> {
    source: S,
    bom_end: usize,
    body_start: usize,
    front_matter: front::FrontMatter,
    raw: OnceLock<RawSnapshot>,
    projected: OnceLock<Option<Vec<PositionedEvent<'static>>>>,
    disclosures: OnceLock<Vec<SourceDisclosure>>,
    #[allow(dead_code, reason = "source consumers migrate in later batches")]
    segments: OnceLock<Vec<SourceSegment>>,
}

impl<S: AsRef<str>> PositionedMarkdown<S> {
    pub(crate) fn new(source: S) -> Self {
        let text = source.as_ref();
        let (front_matter, body) = front::split(text);
        let body_start = text.len() - body.len();
        let bom_end = if text.starts_with('\u{feff}') {
            '\u{feff}'.len_utf8()
        } else {
            0
        };
        Self {
            source,
            bom_end,
            body_start,
            front_matter,
            raw: OnceLock::new(),
            projected: OnceLock::new(),
            disclosures: OnceLock::new(),
            segments: OnceLock::new(),
        }
    }

    pub(crate) fn source(&self) -> &str {
        self.source.as_ref()
    }

    pub(crate) fn front_matter(&self) -> &front::FrontMatter {
        &self.front_matter
    }

    pub(crate) fn front_matter_span(&self) -> Option<Range<usize>> {
        (self.bom_end < self.body_start).then_some(self.bom_end..self.body_start)
    }

    #[allow(dead_code, reason = "source consumers migrate in later batches")]
    pub(crate) fn bom_span(&self) -> Range<usize> {
        0..self.bom_end
    }

    pub(crate) fn body_span(&self) -> Range<usize> {
        self.body_start..self.source().len()
    }

    /// Run one parse and lend its events to a single projection without keeping
    /// an owned event vector. Use the snapshot accessors for multiple projections.
    pub(crate) fn with_stream<R>(&self, project: impl FnOnce(RawEventStream<'_>) -> R) -> R {
        with_parser_stream(
            self.source(),
            self.body_start,
            MarkdownProfile::INKLING.options(),
            project,
        )
    }

    /// Pre-sanitizer events. First access captures the stream for reuse.
    pub(crate) fn raw_events(&self) -> &[PositionedEvent<'static>] {
        &self.raw_snapshot().events
    }

    /// Effective CommonMark reference definitions (first definition wins),
    /// ordered by their original byte position.
    pub(crate) fn reference_definitions(&self) -> &[ReferenceDefinition] {
        &self.raw_snapshot().definitions
    }

    /// Events for Reading and export only. This is synthesized from the one
    /// existing raw event stream, with exact source-mapped wiki links and
    /// normalized standalone image embeds. The editor keeps calling
    /// [`Self::raw_events`] so its source preview and editing behavior stay
    /// independent of this projection. Documents with no eligible wiki
    /// syntax borrow the raw events without a second parse or clone.
    pub(crate) fn projected_events(&self) -> &[PositionedEvent<'static>] {
        if !self.source()[self.body_start..].contains("[[") {
            return self.raw_events();
        }
        let raw = self.raw_events();
        match self
            .projected
            .get_or_init(|| super::obsidian::synthesize_events(self.source(), raw))
        {
            Some(events) => events,
            None => raw,
        }
    }

    pub(crate) fn source_disclosures(&self) -> &[SourceDisclosure] {
        self.disclosures
            .get_or_init(|| super::positioned_source_disclosures(self))
    }

    pub(crate) fn reference_facts(&self) -> ReferenceFacts {
        ReferenceFacts::collect(
            self.source(),
            self.projected_events(),
            self.reference_definitions().to_vec(),
        )
    }

    /// Keep the compact target and definition facts after projection without
    /// holding onto another copy of the full parser event sequence.
    #[cfg(test)]
    pub(crate) fn into_reference_facts(mut self) -> ReferenceFacts {
        self.raw_snapshot();
        let facts = ReferenceFacts::collect(
            self.source(),
            self.projected_events(),
            self.reference_definitions().to_vec(),
        );
        self.raw.take();
        self.projected.take();
        facts
    }

    /// The partition is computed only on demand. All segment bytes, including
    /// opaque ones, are always read back from `source()`.
    #[allow(dead_code, reason = "source consumers migrate in later batches")]
    pub(crate) fn segments(&self) -> &[SourceSegment] {
        self.segments.get_or_init(|| {
            source_segments(
                self.source(),
                self.bom_span(),
                self.front_matter_span(),
                self.raw_snapshot(),
            )
        })
    }

    fn raw_snapshot(&self) -> &RawSnapshot {
        self.raw.get_or_init(|| {
            self.with_stream(|stream| {
                let mut definitions = stream
                    .reference_definitions()
                    .map(|def| ReferenceDefinition {
                        label: def.label.to_owned(),
                        destination: def.destination.to_owned(),
                        title: def.title.map(str::to_owned),
                        span: def.span,
                    })
                    .collect::<Vec<_>>();
                definitions.sort_unstable_by_key(|definition| definition.span.start);
                let events = stream
                    .events()
                    .map(|positioned| PositionedEvent {
                        event: positioned.event.into_static(),
                        span: positioned.span,
                        image_width: positioned.image_width,
                    })
                    .collect();
                RawSnapshot {
                    events,
                    definitions,
                }
            })
        })
    }

    #[cfg(test)]
    pub(crate) fn materialized(&self) -> (bool, bool) {
        (self.raw.get().is_some(), self.segments.get().is_some())
    }
}

impl PositionedMarkdown<std::sync::Arc<str>> {
    pub(crate) fn shared_source(&self) -> std::sync::Arc<str> {
        self.source.clone()
    }
}

/// Asset retention can inspect an opaque source fragment whose markup the
/// canonical profile would hide. These legacy options apply only to the
/// recovery scan of that fragment, never the revision or its display.
pub(crate) fn with_reference_protection_fragment<R>(
    fragment: &str,
    project: impl FnOnce(RawEventStream<'_>) -> R,
) -> R {
    with_parser_stream(
        fragment,
        0,
        Options::ENABLE_GFM | Options::ENABLE_TABLES | Options::ENABLE_FOOTNOTES,
        project,
    )
}

/// Explicit inner Markdown, e.g. the contents of a raw HTML summary or a
/// paragraph wrapper used for inline markup. No front matter interpretation,
/// image rewrite, or committed source ranges are applied to this fragment.
pub(crate) fn fragment_events(source: &str) -> OffsetIter<'_> {
    Parser::new_ext(source, MarkdownProfile::INKLING.options()).into_offset_iter()
}

#[cfg(test)]
thread_local! {
    static FULL_PARSER_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn full_parser_runs() -> usize {
    FULL_PARSER_RUNS.with(std::cell::Cell::get)
}

fn with_parser_stream<R>(
    source: &str,
    body_start: usize,
    options: Options,
    project: impl FnOnce(RawEventStream<'_>) -> R,
) -> R {
    #[cfg(test)]
    FULL_PARSER_RUNS.with(|runs| runs.set(runs.get() + 1));
    let prepared = image_syntax::prepare(&source[body_start..]);
    let parser = Parser::new_ext(prepared.text(), options).into_offset_iter();
    project(RawEventStream {
        parser,
        source,
        prepared: &prepared,
        body_start,
        options,
    })
}

pub(crate) struct RawEventStream<'a> {
    parser: OffsetIter<'a>,
    source: &'a str,
    prepared: &'a image_syntax::PreparedMarkdown<'a>,
    body_start: usize,
    options: Options,
}

impl<'a> RawEventStream<'a> {
    pub(crate) fn reference_definitions(&self) -> impl Iterator<Item = ReferenceDefinition<&str>> {
        self.parser
            .reference_definitions()
            .iter()
            .map(|(label, def)| ReferenceDefinition {
                label,
                destination: def.dest.as_ref(),
                title: def.title.as_deref(),
                span: self.original_span(def.span.clone()),
            })
    }

    pub(crate) fn reference_spans(&self) -> impl Iterator<Item = Range<usize>> {
        self.reference_definitions().map(|def| def.span)
    }

    fn original_span(&self, range: Range<usize>) -> Range<usize> {
        original_span(self.source, self.prepared, self.body_start, range)
    }

    pub(crate) fn events(self) -> impl Iterator<Item = PositionedEvent<'a>> {
        positioned_events(
            self.parser,
            self.source,
            self.prepared,
            self.body_start,
            self.options,
        )
    }

    /// Borrow the event stream so a scan can consult definitions afterward.
    pub(crate) fn events_by_ref(&mut self) -> impl Iterator<Item = PositionedEvent<'a>> {
        positioned_events(
            &mut self.parser,
            self.source,
            self.prepared,
            self.body_start,
            self.options,
        )
    }
}

fn positioned_events<'a, 'b>(
    mut events: impl BorrowMut<OffsetIter<'a>> + 'b,
    source: &'a str,
    prepared: &'a image_syntax::PreparedMarkdown<'a>,
    body_start: usize,
    options: Options,
) -> impl Iterator<Item = PositionedEvent<'a>> + 'b
where
    'a: 'b,
{
    let mut pending: IntoIter<_> = Vec::new().into_iter();
    let mut depth = 0usize;
    let positioned = move |(event, range)| {
        PositionedEvent::new(event, original_span(source, prepared, body_start, range))
    };
    std::iter::from_fn(move || {
        if let Some(event) = pending.next() {
            return Some(event);
        }
        let events = events.borrow_mut();
        let next = positioned(events.next()?);
        if matches!(next.event, Event::Start(Tag::Paragraph))
            && block_compat::needs_projection(&source[next.span.clone()], depth == 0)
        {
            let body = events
                .by_ref()
                .take_while(|(event, _)| !matches!(event, Event::End(TagEnd::Paragraph)))
                .map(positioned)
                .collect();
            pending = block_compat::project(
                source,
                next.span,
                body,
                depth == 0,
                options,
                events.reference_definitions(),
            )
            .into_iter();
            return pending.next();
        }
        match next.event {
            Event::Start(_) => depth += 1,
            Event::End(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
        Some(next)
    })
}

fn original_span(
    source: &str,
    prepared: &image_syntax::PreparedMarkdown<'_>,
    body_start: usize,
    range: Range<usize>,
) -> Range<usize> {
    let range = prepared.original_range(range);
    let span = body_start + range.start..body_start + range.end;
    debug_assert!(source.get(span.clone()).is_some());
    span
}

fn source_segments(
    source: &str,
    bom: Range<usize>,
    metadata: Option<Range<usize>>,
    raw: &RawSnapshot,
) -> Vec<SourceSegment> {
    use SourceSegmentKind::{Literal, Opaque, Syntax, Trivia};

    let mut claims = Vec::new();
    let mut claim = |span: Range<usize>, kind| {
        if !span.is_empty() {
            claims.push(SourceSegment { kind, span });
        }
    };
    claim(bom, Trivia);
    if let Some(span) = metadata {
        claim(span, Opaque);
    }
    for definition in &raw.definitions {
        claim(definition.span.clone(), Syntax);
    }
    let mut link_labels = Vec::<LinkLabelSpan>::new();
    for PositionedEvent {
        event,
        span,
        image_width,
    } in &raw.events
    {
        if matches!(event, Event::End(TagEnd::Link | TagEnd::Image)) {
            if let Some(link) = link_labels.pop() {
                debug_assert_eq!(link.span, *span);
                if let Some(label) = link.label {
                    claim(span.start..label.start, Syntax);
                    claim(label.end..span.end, Syntax);
                } else {
                    claim(span.clone(), Syntax);
                }
            }
            continue;
        }
        if let Some(link) = link_labels.last_mut()
            && span.start >= link.span.start
            && span.end <= link.span.end
        {
            match &mut link.label {
                Some(label) => {
                    label.start = label.start.min(span.start);
                    label.end = label.end.max(span.end);
                }
                None => link.label = Some(span.clone()),
            }
        }
        let bytes = &source[span.clone()];
        match event {
            Event::Start(Tag::Link { .. } | Tag::Image { .. }) => {
                // Children supply the label bounds. The surrounding markup
                // can contain meaningful spaces in a destination or title.
                link_labels.push(LinkLabelSpan {
                    span: span.clone(),
                    label: None,
                });
                if image_width.is_some()
                    && let Some(width) = image_syntax::width_suffix(
                        source[span.end..]
                            .split(['\r', '\n'])
                            .next()
                            .unwrap_or_default(),
                        span.end,
                    )
                {
                    claim(width.attribute, Syntax);
                }
            }
            Event::Text(value) => claim(
                span.clone(),
                if bytes == value.as_ref() {
                    Literal
                } else {
                    Opaque
                },
            ),
            Event::Start(Tag::HtmlBlock) | Event::InlineHtml(_) => claim(span.clone(), Opaque),
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(_))) => {
                if let Some(first) = lines_with_endings(bytes).next() {
                    let len = first.trim_end_matches(['\r', '\n']).len();
                    claim(span.start..span.start + len, Syntax);
                }
            }
            Event::Code(value) | Event::InlineMath(value) | Event::DisplayMath(value) => {
                let (marker, count) = match event {
                    Event::Code(_) => (b'`', bytes.bytes().take_while(|&b| b == b'`').count()),
                    Event::InlineMath(_) => (b'$', 1),
                    _ => (b'$', 2),
                };
                if let Some(body) = exact_inline_body(bytes, value, marker, count) {
                    claim(span.start + body.start..span.start + body.end, Literal);
                } else {
                    claim(span.clone(), Opaque);
                }
            }
            Event::HardBreak => {
                let marker_len = bytes.trim_end_matches(['\r', '\n']).len();
                claim(span.start..span.start + marker_len, Syntax);
            }
            Event::TaskListMarker(_) | Event::FootnoteReference(_) => claim(span.clone(), Syntax),
            // Other containers and breaks don't own the bytes of their children
            // or trivia. Their punctuation is picked up in the remaining gaps.
            _ => {}
        }
    }

    claims.sort_unstable_by_key(|segment| segment.span.start);
    let mut segments = Vec::new();
    let mut pending: Option<SourceSegment> = None;
    let mut at = 0;
    for segment in claims {
        if let Some(previous) = &mut pending
            && segment.span.start < previous.span.end
        {
            // Parser leaves usually do not overlap. If they do, don't let a
            // literal claim win over a transformation with uncertain bounds.
            previous.span.end = previous.span.end.max(segment.span.end);
            if previous.kind != segment.kind {
                previous.kind = Opaque;
            }
            continue;
        }
        if let Some(previous) = pending.replace(segment) {
            append_gap(source, &mut segments, at..previous.span.start);
            at = previous.span.end;
            append_segment(&mut segments, previous);
        }
    }
    if let Some(previous) = pending {
        append_gap(source, &mut segments, at..previous.span.start);
        at = previous.span.end;
        append_segment(&mut segments, previous);
    }
    append_gap(source, &mut segments, at..source.len());
    segments
}

struct LinkLabelSpan {
    span: Range<usize>,
    label: Option<Range<usize>>,
}

/// Verify a contiguous inline payload against the original input. Multiline
/// normalization and other synthesized values fall back to an opaque atom.
fn exact_inline_body(raw: &str, value: &str, marker: u8, delimiter: usize) -> Option<Range<usize>> {
    let inner = delimiter..raw.len().checked_sub(delimiter)?;
    let body = raw.get(inner.clone())?;
    if delimiter == 0
        || !raw.as_bytes()[..inner.start]
            .iter()
            .chain(&raw.as_bytes()[inner.end..])
            .all(|&byte| byte == marker)
    {
        return None;
    }
    if body == value {
        return Some(inner);
    }
    if marker == b'`' && body.strip_prefix(' ')?.strip_suffix(' ')? == value {
        return Some(inner.start + 1..inner.end - 1);
    }
    None
}

fn append_gap(source: &str, segments: &mut Vec<SourceSegment>, span: Range<usize>) {
    let mut at = span.start;
    for part in source.as_bytes()[span].chunk_by(|&a, &b| gap_kind(a) == gap_kind(b)) {
        let end = at + part.len();
        append_segment(
            segments,
            SourceSegment {
                kind: gap_kind(part[0]),
                span: at..end,
            },
        );
        at = end;
    }
}

fn gap_kind(byte: u8) -> SourceSegmentKind {
    if matches!(byte, b' ' | b'\t' | b'\r' | b'\n') {
        SourceSegmentKind::Trivia
    } else if byte.is_ascii_punctuation() {
        SourceSegmentKind::Syntax
    } else {
        // Pulldown can drop source content with no event (e.g. excess table
        // cells). Don't call unaccounted text a literal or a Markdown token.
        SourceSegmentKind::Opaque
    }
}

fn append_segment(segments: &mut Vec<SourceSegment>, segment: SourceSegment) {
    if let Some(last) = segments.last_mut()
        && last.kind == segment.kind
    {
        last.span.end = segment.span.end;
    } else {
        segments.push(segment);
    }
}

#[cfg(test)]
mod tests {
    use super::{SourceSegmentKind::*, *};

    fn assert_source_partition(input: &PositionedMarkdown<impl AsRef<str>>) {
        let source = input.source();
        let mut at = 0;
        let mut bytes = Vec::new();
        for segment in input.segments() {
            assert_eq!(segment.span.start, at, "{segment:?}");
            assert!(!segment.span.is_empty());
            bytes.extend_from_slice(source.get(segment.span.clone()).unwrap().as_bytes());
            at = segment.span.end;
        }
        assert_eq!(at, source.len());
        assert_eq!(bytes, source.as_bytes());
        for PositionedEvent { event, span, .. } in input.raw_events() {
            assert!(source.get(span.clone()).is_some(), "{event:?} at {span:?}");
            assert!(span.start >= input.body_span().start);
        }
        for definition in input.reference_definitions() {
            assert!(
                source.get(definition.span.clone()).is_some(),
                "{definition:?}"
            );
        }
    }

    #[test]
    fn projected_wiki_facts_reuse_the_one_positioned_parse() {
        for (source, expected_wiki) in [
            ("plain text with no wiki syntax\n", false),
            ("`[[code]]` stays literal\n", false),
            ("[[One]] [[Two|Label]]\n", true),
        ] {
            let before = full_parser_runs();
            let input = PositionedMarkdown::new(source);
            let raw = input.raw_events();
            assert_eq!(full_parser_runs() - before, 1);
            assert!(std::ptr::eq(raw, input.raw_events()));
            let projected = input.projected_events();
            assert_eq!(full_parser_runs() - before, 1);
            assert_eq!(std::ptr::eq(projected, input.raw_events()), !expected_wiki);
            let _ = input.reference_facts();
            assert_eq!(full_parser_runs() - before, 1);
        }
    }

    #[test]
    fn implicit_table_keeps_original_cell_references_and_literal_examples() {
        let table = "Name | Target\r\n:---|-:\r\nA | [ref][LABEL]\r\n";
        let source = format!("\u{feff}Intro\r\n{table}After\r\n\r\n[label]: note.md \"Title\"\r\n");
        let input = PositionedMarkdown::new(source.as_str());
        assert_source_partition(&input);
        let events = input.raw_events();
        let table_event = events
            .iter()
            .find(|positioned| matches!(positioned.event, Event::Start(Tag::Table(_))))
            .expect("implicit table");
        assert_eq!(&source[table_event.span.clone()], table);
        let reference = events.iter().find(|positioned| matches!(
            &positioned.event, Event::Start(Tag::Link { link_type: pulldown_cmark::LinkType::Reference, dest_url, title, .. })
                if dest_url.as_ref() == "note.md" && title.as_ref() == "Title"
        )).expect("resolved reference");
        assert_eq!(&source[reference.span.clone()], "[ref][LABEL]");
        for example in [
            "`\nA | B\n-|-\nx | y\n`",
            "```\nA | B\n-|-\nx | y\n```",
            "<pre>\nA | B\n-|-\nx | y\n</pre>",
            "Intro\nA `inline|literal`\n-|-\nx | y",
            "Intro\nA $a|b$\n-|-\nx | y",
            "Intro\nA | B | C\n-|-\nx | y",
            "Intro\nA | B\n-|-\nprose",
        ] {
            let input = PositionedMarkdown::new(example);
            assert_source_partition(&input);
            assert!(
                input
                    .raw_events()
                    .iter()
                    .all(|positioned| !matches!(positioned.event, Event::Start(Tag::Table(_)))),
                "literal or ambiguous text must survive: {example}"
            );
        }
    }

    #[test]
    fn image_width_never_consumes_malformed_attributes_or_same_line_prose() {
        for source in [
            "![sample](asset.png){width=0}\nAfter",
            "![sample](asset.png){width=bad}\nAfter",
            "![sample](asset.png){width=120} trailing\nAfter",
            "See ![sample](asset.png){width=120}\nAfter",
        ] {
            let input = PositionedMarkdown::new(source);
            assert_source_partition(&input);
            assert_eq!(
                input
                    .raw_events()
                    .iter()
                    .filter(|positioned| {
                        matches!(positioned.event, Event::Start(Tag::Paragraph))
                    })
                    .count(),
                1,
                "{source}",
            );
            assert!(input.raw_events().iter().any(|positioned| {
                matches!(&positioned.event, Event::Text(value) if value.contains("{width="))
            }));
            assert!(
                input
                    .raw_events()
                    .iter()
                    .all(|positioned| positioned.image_width.is_none())
            );
        }
    }

    fn expect_segment(
        input: &PositionedMarkdown<impl AsRef<str>>,
        bytes: &str,
        kind: SourceSegmentKind,
    ) {
        let start = input.source().find(bytes).unwrap();
        let end = start + bytes.len();
        let segment = input
            .segments()
            .iter()
            .find(|segment| segment.span.contains(&start))
            .unwrap();
        assert_eq!(segment.kind, kind, "segment for {bytes:?}");
        assert!(segment.span.end >= end, "{bytes:?} crosses {segment:?}");
    }

    #[test]
    fn exact_bom_metadata_and_physical_endings() {
        for ending in ["\n", "\r\n", "\r"] {
            let metadata = ["---", "title: 原文", "render_html: false", "...", ""].join(ending);
            let heading = format!("# 正文{ending}");
            let text = format!("\u{feff}{metadata}{ending}{heading}{ending}结尾");
            let input = PositionedMarkdown::new(text.as_str());
            assert_eq!(&input.source()[input.bom_span()], "\u{feff}");
            assert_eq!(
                &input.source()[input.front_matter_span().unwrap()],
                metadata
            );
            assert_eq!(
                &input.source()[input.body_span()],
                format!("{ending}{heading}{ending}结尾")
            );
            assert_eq!(input.front_matter().title(), Some("原文"));
            assert!(!input.front_matter().render_html());
            assert_source_partition(&input);
            let event = input
                .raw_events()
                .iter()
                .find(|event| matches!(event.event, Event::Start(Tag::Heading { .. })))
                .unwrap();
            // Pulldown does not consistently treat a lone CR as a block
            // terminator. This index retains its event semantics and exact
            // original range; physical metadata boundaries are independent.
            let raw_heading = &text[event.span.clone()];
            assert_eq!(event.span.start, input.body_span().start + ending.len());
            assert!(raw_heading.starts_with(&heading));
            if ending != "\r" {
                assert_eq!(raw_heading, heading);
            }
            expect_segment(&input, "\u{feff}", Trivia);
            expect_segment(&input, &metadata, Opaque);
            expect_segment(&input, "正文", Literal);
        }

        let input =
            PositionedMarkdown::new("\u{feff}---\r\ntitle: 混用\r...\n\r\n# 正文\r\n段落\r尾巴\n");
        assert_eq!(input.front_matter().title(), Some("混用"));
        assert_eq!(
            &input.source()[input.body_span()],
            "\r\n# 正文\r\n段落\r尾巴\n"
        );
        assert_source_partition(&input);
        let blank = input.body_span().start;
        assert!(
            input
                .segments()
                .iter()
                .any(|segment| { segment.kind == Trivia && segment.span == (blank..blank + 2) })
        );
    }

    #[test]
    fn bom_and_whitespace_need_no_markdown_events_and_a_rule_is_not_metadata() {
        for source in ["", "\u{feff}", "\r\n\n\t\r", "\u{feff}\r\n\n\t\r"] {
            let input = PositionedMarkdown::new(source);
            assert!(input.raw_events().is_empty());
            assert!(input.front_matter_span().is_none());
            assert_source_partition(&input);
            assert!(
                input
                    .segments()
                    .iter()
                    .all(|segment| segment.kind == Trivia)
            );
        }
        let input = PositionedMarkdown::new("\u{feff}---\r\n\r\n未关闭\r\n");
        assert!(input.front_matter_span().is_none());
        assert!(matches!(input.raw_events()[0].event, Event::Rule));
        assert_source_partition(&input);
    }

    #[test]
    fn literal_slices_keep_source_bytes_through_escapes_entities_and_html() {
        let source = "汉 &amp; \\*星 and ` spaced ` plus $α$. <unknown attr='&gt;'>值</unknown>\n\n`one\r\ntwo`\n\n<alien>\r\nraw &gt;\r</alien>\n";
        let input = PositionedMarkdown::new(source);
        assert_source_partition(&input);
        expect_segment(&input, "汉 ", Literal);
        expect_segment(&input, "&amp;", Opaque);
        expect_segment(&input, "\\", Syntax);
        expect_segment(&input, "*星", Literal);
        expect_segment(&input, "spaced", Literal);
        expect_segment(&input, "α", Literal);
        expect_segment(&input, "<unknown attr='&gt;'>", Opaque);
        expect_segment(&input, "值", Literal);
        expect_segment(&input, "`one\r\ntwo`", Opaque);
        expect_segment(&input, "<alien>\r\nraw &gt;\r</alien>", Opaque);
        assert!(input.raw_events().iter().any(|positioned| {
            matches!(&positioned.event, Event::Text(value) if value.as_ref() == "&")
                && &source[positioned.span.clone()] == "&amp;"
        }));
        assert!(input.raw_events().iter().any(|positioned| {
            matches!(&positioned.event, Event::Code(value) if value.as_ref().split_whitespace().eq(["one", "two"]))
                && &source[positioned.span.clone()] == "`one\r\ntwo`"
        }));
    }

    #[test]
    fn rewritten_images_and_reference_definitions_use_original_offsets() {
        let source = "\u{feff}---\rtitle: 图\r---\r![图](assets/有 空 格.png \"说明\")\r\n\n[图键]: <assets/a&amp;b.png> \"标题\"\r\n[link]: next.md\r\n[LINK]: shadow.md\r\n\n[正文][link] ![复用][图键]\n";
        let input = PositionedMarkdown::new(source);
        assert_source_partition(&input);
        let definitions = input.reference_definitions();
        assert_eq!(definitions.len(), 2);
        assert_eq!(definitions[0].label, "图键");
        assert_eq!(definitions[0].destination, "assets/a&b.png");
        assert_eq!(definitions[0].title.as_deref(), Some("标题"));
        assert_eq!(
            &source[definitions[0].span.clone()],
            "[图键]: <assets/a&amp;b.png> \"标题\""
        );
        assert_eq!(definitions[1].label, "link");
        assert_eq!(definitions[1].destination, "next.md");
        assert_eq!(&source[definitions[1].span.clone()], "[link]: next.md");
        expect_segment(&input, "assets/有 空 格.png", Syntax);
        let images = input
            .raw_events()
            .iter()
            .filter_map(|positioned| {
                let Event::Start(Tag::Image { dest_url, .. }) = &positioned.event else {
                    return None;
                };
                Some((dest_url.as_ref(), &source[positioned.span.clone()]))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            images,
            [
                (
                    "assets/有%20空%20格.png",
                    "![图](assets/有 空 格.png \"说明\")"
                ),
                ("assets/a&b.png", "![复用][图键]"),
            ]
        );
    }

    #[test]
    fn nested_and_repeated_entities_have_independent_spans() {
        let text = "[![图](img.png)](target.md) ![图](img.png)";
        let input = PositionedMarkdown::new(text);
        assert_source_partition(&input);
        let (mut links, mut images) = (Vec::new(), Vec::new());
        for positioned in input.raw_events() {
            match &positioned.event {
                Event::Start(Tag::Link { dest_url, .. }) => {
                    assert_eq!(dest_url.as_ref(), "target.md");
                    links.push(positioned.span.clone());
                }
                Event::Start(Tag::Image { dest_url, .. }) => {
                    assert_eq!(dest_url.as_ref(), "img.png");
                    images.push(positioned.span.clone());
                }
                _ => {}
            }
        }
        assert_eq!(links.len(), 1);
        assert_eq!(&text[links[0].clone()], "[![图](img.png)](target.md)");
        assert_eq!(images.len(), 2);
        assert!(links[0].start < images[0].start && images[0].end < links[0].end);
        assert!(links[0].end < images[1].start);
        assert!(
            images
                .iter()
                .all(|span| &text[span.clone()] == "![图](img.png)")
        );
    }

    #[test]
    fn table_and_fence_facts_do_not_turn_literal_examples_into_images_or_definitions() {
        let source = "| 表 | 值 |\r\n| :- | -: |\r\n| a\\|b | **粗** | 未投影 |\r\n\r\n~~~md\r\n![图](assets/有 空.png)\r\n[fake]: other.md\r\n~~~\r\n";
        let input = PositionedMarkdown::new(source);
        assert_source_partition(&input);
        assert!(input.reference_definitions().is_empty());
        assert!(
            !input
                .raw_events()
                .iter()
                .any(|event| matches!(event.event, Event::Start(Tag::Image { .. })))
        );
        let table = input
            .raw_events()
            .iter()
            .find(|event| matches!(event.event, Event::Start(Tag::Table(_))))
            .unwrap();
        assert_eq!(
            &source[table.span.clone()],
            "| 表 | 值 |\r\n| :- | -: |\r\n| a\\|b | **粗** | 未投影 |\r\n"
        );
        let fence = input
            .raw_events()
            .iter()
            .find(|event| matches!(event.event, Event::Start(Tag::CodeBlock(_))))
            .unwrap();
        assert_eq!(
            &source[fence.span.clone()],
            "~~~md\r\n![图](assets/有 空.png)\r\n[fake]: other.md\r\n~~~"
        );
        expect_segment(&input, ":-", Syntax);
        expect_segment(&input, "未投影", Opaque);
        expect_segment(&input, "\\", Syntax);
        expect_segment(&input, "|b", Literal);
        expect_segment(&input, "~~~md", Syntax);
        expect_segment(&input, "![图](assets/有 空.png)", Literal);
    }
}
