//! Two note formats that can appear inside a CommonMark paragraph: an image
//! on its own line, and a pipe table without an
//! opening pipe after prose. Keep their positions in the original source.

use std::ops::Range;

use pulldown_cmark::{BrokenLink, Event, LinkType, Options, Parser, RefDefs, Tag, TagEnd};

use super::{image_syntax::width_suffix, markdown_input::PositionedEvent};

pub(super) fn needs_projection(raw: &str, at_root: bool) -> bool {
    let possible_image = raw.contains("![")
        && (raw.contains("{width=")
            || raw.contains('\n')
                && raw
                    .lines()
                    .any(|line| line.trim_ascii_start().starts_with("![")));
    possible_image || at_root && raw.contains('|') && raw.lines().any(table_delimiter)
}

pub(super) fn project<'a>(
    source: &'a str,
    span: Range<usize>,
    mut body: Vec<PositionedEvent<'a>>,
    at_root: bool,
    options: Options,
    definitions: &RefDefs<'_>,
) -> Vec<PositionedEvent<'a>> {
    let lines = paragraph_lines(source, span.clone(), &body);
    let mut blocks = Vec::new();
    let mut preceding = 0;
    let mut at = 0;
    while let Some(line) = lines.get(at) {
        if let Some((image_end, width)) = image_line(source, line, &body) {
            push_paragraph(&mut blocks, &lines[preceding..at], &mut body);
            body[line.events.start].image_width = width;
            push_paragraph(
                &mut blocks,
                &[Line {
                    events: line.events.start..image_end,
                    span: line.span.clone(),
                    single: true,
                }],
                &mut body,
            );
            at += 1;
            preceding = at;
        } else if at_root
            && at > 0
            && let Some(end) = table_end(source, &lines, at, &body)
            && let Some(table) = parse_table(
                source,
                line.span.start..lines[end - 1].span.end,
                options,
                definitions,
            )
        {
            push_paragraph(&mut blocks, &lines[preceding..at], &mut body);
            blocks.extend(table);
            at = end;
            preceding = at;
        } else {
            at += 1;
        }
    }
    push_paragraph(&mut blocks, &lines[preceding..], &mut body);
    blocks
}

struct Line {
    // The source span includes the line ending, the event range excludes the
    // top level soft break. A line can span several physical lines if inline
    // markup or a hard break joins them.
    span: Range<usize>,
    events: Range<usize>,
    single: bool,
}

fn paragraph_lines(source: &str, span: Range<usize>, body: &[PositionedEvent<'_>]) -> Vec<Line> {
    let mut lines = Vec::new();
    let mut depth = 0usize;
    let mut start = span.start;
    let mut first_event = 0;
    for (at, positioned) in body.iter().enumerate() {
        match positioned.event {
            Event::Start(_) => depth += 1,
            Event::End(_) => depth = depth.saturating_sub(1),
            Event::SoftBreak if depth == 0 => {
                let end = positioned.span.end;
                lines.push(line(source, start..end, first_event..at));
                start = end;
                first_event = at + 1;
            }
            _ => {}
        }
    }
    lines.push(line(source, start..span.end, first_event..body.len()));
    lines
}

fn line(source: &str, span: Range<usize>, events: Range<usize>) -> Line {
    let single = !source[span.clone()]
        .trim_end_matches(['\r', '\n'])
        .contains(['\r', '\n']);
    Line {
        span,
        events,
        single,
    }
}

fn push_paragraph<'a>(
    output: &mut Vec<PositionedEvent<'a>>,
    lines: &[Line],
    body: &mut [PositionedEvent<'a>],
) {
    let (Some(first), Some(last)) = (lines.first(), lines.last()) else {
        return;
    };
    let span = first.span.start..last.span.end;
    output.push(PositionedEvent::new(
        Event::Start(Tag::Paragraph),
        span.clone(),
    ));
    output.extend(
        body[first.events.start..last.events.end]
            .iter_mut()
            .map(|positioned| {
                std::mem::replace(positioned, PositionedEvent::new(Event::SoftBreak, 0..0))
            }),
    );
    output.push(PositionedEvent::new(Event::End(TagEnd::Paragraph), span));
}

fn image_line(
    source: &str,
    line: &Line,
    body: &[PositionedEvent<'_>],
) -> Option<(usize, Option<f32>)> {
    if !line.single {
        return None;
    }
    let events = &body[line.events.clone()];
    let image = events.first()?;
    let Event::Start(Tag::Image { dest_url, .. }) = &image.event else {
        return None;
    };
    if !super::safe_image_source(dest_url)
        || !source[line.span.start..image.span.start]
            .trim_ascii()
            .is_empty()
    {
        return None;
    }
    let suffix = &source[image.span.end..line.span.end];
    let width = if suffix.trim().is_empty() {
        None
    } else {
        Some(width_suffix(suffix, image.span.end)?.value)
    };
    let end = events.iter().position(|positioned| {
        matches!(positioned.event, Event::End(TagEnd::Image)) && positioned.span == image.span
    })? + 1;
    Some((line.events.start + end, width))
}

fn table_delimiter(line: &str) -> bool {
    let line = line.trim_ascii();
    let cells = line.strip_prefix('|').unwrap_or(line);
    let cells = cells.strip_suffix('|').unwrap_or(cells);
    cells.contains('|')
        && cells.split('|').all(|cell| {
            let cell = cell.trim_ascii();
            let dashes = cell.strip_prefix(':').unwrap_or(cell);
            let dashes = dashes.strip_suffix(':').unwrap_or(dashes);
            !dashes.is_empty() && dashes.bytes().all(|byte| byte == b'-')
        })
}

fn table_end(
    source: &str,
    lines: &[Line],
    start: usize,
    body: &[PositionedEvent<'_>],
) -> Option<usize> {
    let header = source[lines[start].span.clone()].trim_ascii();
    let delimiter = lines.get(start + 1)?;
    let separator = &source[delimiter.span.clone()];
    if !lines[start].single
        || header.starts_with('|')
        || !delimiter.single
        || !table_delimiter(separator)
    {
        return None;
    }
    let columns = separator.trim_ascii().trim_matches('|').split('|').count();
    if pipe_columns(header) != Some(columns) || !plain_pipes(source, &lines[start], body) {
        return None;
    }
    // In a paragraph, require a body row as extra evidence that the
    // separator is a table and the pipe-bearing header is not prose.
    let mut end = start + 2;
    for line in &lines[end..] {
        let raw = &source[line.span.clone()];
        let Some(row_columns) = pipe_columns(raw) else {
            break;
        };
        if !line.single || row_columns != columns || !plain_pipes(source, line, body) {
            return None;
        }
        end += 1;
    }
    (end > start + 2).then_some(end)
}

fn pipe_columns(line: &str) -> Option<usize> {
    let line = line.trim_ascii();
    let mut escaped = false;
    let mut columns = 1;
    let mut found_pipe = false;
    for (at, byte) in line.bytes().enumerate() {
        if escaped {
            escaped = false;
        } else if byte == b'\\' {
            escaped = true;
        } else if byte == b'|' {
            found_pipe = true;
            if at > 0 && at + 1 < line.len() {
                columns += 1;
            }
        }
    }
    found_pipe.then_some(columns)
}

/// Avoid reinterpreting pipes that already belong to an inline construct,
/// for example an inline formula or an attribute in raw HTML.
fn plain_pipes(source: &str, line: &Line, body: &[PositionedEvent<'_>]) -> bool {
    body[line.events.clone()].iter().all(|positioned| {
        match positioned.event {
            Event::Text(_) => true,
            // A local table parse cannot consult the document's footnotes.
            Event::FootnoteReference(_) => false,
            _ => pipe_columns(&source[positioned.span.clone()]).is_none(),
        }
    })
}

fn parse_table<'a>(
    source: &'a str,
    span: Range<usize>,
    options: Options,
    definitions: &RefDefs<'_>,
) -> Option<Vec<PositionedEvent<'a>>> {
    let fragment = &source[span.clone()];
    let indent = fragment.bytes().take_while(|&byte| byte == b' ').count();
    if indent > 3 {
        return None;
    }
    let mut events = Parser::new_with_broken_link_callback(
        fragment,
        options,
        Some(|link: BrokenLink<'a>| {
            let definition = definitions.get(&link.reference)?;
            Some((
                definition.dest.clone().into_static(),
                definition
                    .title
                    .clone()
                    .map_or("".into(), |title| title.into_static()),
            ))
        }),
    )
    .into_offset_iter();
    let (start, range) = events.next()?;
    // Pulldown places the opening event after the header's indentation.
    // The fragment must still consist of exactly one table.
    if !matches!(start, Event::Start(Tag::Table(_))) || range != (indent..span.len()) {
        return None;
    }
    let mut table = vec![PositionedEvent::new(start, span.start + indent..span.end)];
    table.extend(events.map(|(mut event, range)| {
        // Definitions are present in the document; only the fragment lacks
        // them. Preserve ordinary reference kinds for source navigation.
        if let Event::Start(Tag::Link { link_type, .. } | Tag::Image { link_type, .. }) = &mut event
        {
            *link_type = match *link_type {
                LinkType::ReferenceUnknown => LinkType::Reference,
                LinkType::CollapsedUnknown => LinkType::Collapsed,
                LinkType::ShortcutUnknown => LinkType::Shortcut,
                kind => kind,
            };
        }
        PositionedEvent::new(event, span.start + range.start..span.start + range.end)
    }));
    Some(table)
}
