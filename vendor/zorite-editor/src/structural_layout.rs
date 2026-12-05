//! Source row metadata for Rich layout. Parsing is cached per document edit.

use std::ops::Range;

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

#[derive(Clone, Default, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Row {
    pub quote_depth: usize,
    pub quote_prefix_len: usize,
    pub heading: Option<Heading>,
    pub setext_underline: bool,
    pub code_block: bool,
    pub quoted_code: bool,
    pub indented_code: bool,
    pub list: Option<ListRow>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ListRow {
    pub item_row: usize,
    pub depth: usize,
    pub prefix_len: usize,
    pub marker_start: usize,
    pub number: Option<u64>,
    pub task: Option<(usize, bool)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Heading {
    pub level: u8,
    pub top_level: bool,
    pub opening: Range<usize>,
    pub closing: Range<usize>,
}

/// Parser ranges begin at the first heading byte, after any quote/list markers.
pub(crate) fn atx_delimiters(line: &str, start: usize) -> Option<(Range<usize>, Range<usize>)> {
    let text = line.get(start..)?.trim_end_matches('\r');
    let hashes = text.bytes().take_while(|&byte| byte == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after_hashes = &text[hashes..];
    let body = after_hashes.trim_start_matches([' ', '\t']);
    if !after_hashes.is_empty() && body.len() == after_hashes.len() {
        return None;
    }
    let opening_end = start + text.len() - body.len();
    let end = text.trim_end_matches([' ', '\t']);
    let end_hashes = end.trim_end_matches('#');
    let closing_start = if end_hashes.len() < end.len() && end_hashes.ends_with([' ', '\t']) {
        (start + end_hashes.trim_end_matches([' ', '\t']).len()).max(opening_end)
    } else {
        start + end.len()
    };
    Some((start..opening_end, closing_start..line.len()))
}

pub(crate) fn parse_layout(
    source: &str,
    mut visit: impl FnMut(&Event<'_>, Range<usize>),
) -> Vec<Row> {
    let starts: Vec<usize> = std::iter::once(0)
        .chain(source.match_indices('\n').map(|(offset, _)| offset + 1))
        .collect();
    let row_at = |offset| {
        starts
            .partition_point(|start| *start <= offset)
            .saturating_sub(1)
    };
    let line_at = |row: usize| {
        let end = starts.get(row + 1).map_or(source.len(), |end| end - 1);
        &source[starts[row]..end]
    };
    let mut rows = vec![Row::default(); starts.len()];
    // Range deltas avoid walking all descendant lines for each nested quote.
    let mut quote_deltas = vec![0isize; starts.len() + 1];
    let mut containers = 0usize;
    let mut quote_depth = 0usize;
    let mut code_depth = 0usize;
    let mut lists = Vec::new();
    let mut items = Vec::new();
    let options = Options::ENABLE_GFM
        | Options::ENABLE_TABLES
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_MATH
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
    for (event, range) in Parser::new_ext(source, options).into_offset_iter() {
        visit(&event, range.clone());
        match event {
            Event::Start(Tag::BlockQuote(_)) => {
                quote_deltas[row_at(range.start)] += 1;
                quote_deltas[row_at(range.end.saturating_sub(1)) + 1] -= 1;
                containers += 1;
                quote_depth += 1;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                containers = containers.saturating_sub(1);
                quote_depth = quote_depth.saturating_sub(1);
            }
            Event::Start(Tag::List(start)) => lists.push(start),
            Event::End(TagEnd::List(_)) => {
                lists.pop();
            }
            Event::Start(Tag::Item) => {
                containers += 1;
                let row = row_at(range.start);
                let marker_start = range.start - starts[row];
                let item = ListRow {
                    item_row: row,
                    depth: lists.len().saturating_sub(1),
                    prefix_len: marker_start + list_marker_end(&line_at(row)[marker_start..]),
                    marker_start,
                    number: lists.last_mut().and_then(|number| {
                        let value = (*number)?;
                        *number = Some(value.saturating_add(1));
                        Some(value)
                    }),
                    task: None,
                };
                rows[row].list = Some(item);
                items.push(row);
            }
            Event::End(TagEnd::Item) => {
                containers = containers.saturating_sub(1);
                items.pop();
            }
            Event::Start(Tag::FootnoteDefinition(_)) => containers += 1,
            Event::End(TagEnd::FootnoteDefinition) => {
                containers = containers.saturating_sub(1);
            }
            Event::TaskListMarker(checked) => {
                let row = row_at(range.start);
                if let Some(item) = rows[row].list.as_mut() {
                    item.task = Some((range.start - starts[row] + 1, checked));
                    let tail = &line_at(row)[range.end - starts[row]..];
                    item.prefix_len = range.end - starts[row]
                        + tail
                            .bytes()
                            .take_while(|&byte| matches!(byte, b' ' | b'\t'))
                            .count();
                }
            }
            Event::Start(Tag::Heading { level, .. }) => {
                let first = row_at(range.start);
                let last = row_at(range.end.saturating_sub(1));
                let heading = Heading {
                    level: level as u8,
                    top_level: containers == 0,
                    opening: 0..0,
                    closing: 0..0,
                };
                if first == last {
                    if let Some((opening, closing)) =
                        atx_delimiters(line_at(first), range.start - starts[first])
                    {
                        rows[first].heading = Some(Heading {
                            opening,
                            closing,
                            ..heading
                        });
                    }
                } else {
                    rows[last].setext_underline = true;
                    for (offset, row) in rows[first..last].iter_mut().enumerate() {
                        row.heading = Some(Heading {
                            top_level: heading.top_level && offset == 0,
                            ..heading.clone()
                        });
                    }
                }
            }
            Event::Start(Tag::CodeBlock(ref kind)) => {
                code_depth += 1;
                for row in &mut rows[row_at(range.start)..=row_at(range.end.saturating_sub(1))] {
                    row.code_block = true;
                    row.quoted_code = quote_depth > 0;
                    row.indented_code = *kind == pulldown_cmark::CodeBlockKind::Indented;
                }
            }
            Event::End(TagEnd::CodeBlock) => code_depth = code_depth.saturating_sub(1),
            Event::Text(_) | Event::Code(_) | Event::InlineMath(_) | Event::InlineHtml(_)
                if code_depth == 0 =>
            {
                let row = row_at(range.start);
                if let Some(&item_row) = items.last()
                    && rows[row].list.is_none()
                {
                    rows[row].list = rows[item_row].list;
                }
            }
            _ => {}
        }
    }
    let mut depth = 0isize;
    for (index, row) in rows.iter_mut().enumerate() {
        depth += quote_deltas[index];
        row.quote_depth = depth.max(0) as usize;
        if row.quote_depth > 0 {
            row.quote_prefix_len = quote_prefix(line_at(index), row.quote_depth).0;
        }
        if let Some(list) = row.list.as_mut().filter(|list| list.item_row != index) {
            let rest = &line_at(index)[row.quote_prefix_len..];
            list.prefix_len = row.quote_prefix_len
                + rest
                    .bytes()
                    .take_while(|&byte| matches!(byte, b' ' | b'\t'))
                    .count();
        }
    }
    rows
}

/// Byte length of an already recognized parser list marker, including spacing.
pub(crate) fn list_marker_end(text: &str) -> usize {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let end = (digits + 1).min(text.len());
    end + text.as_bytes()[end..]
        .iter()
        .take_while(|&&byte| matches!(byte, b' ' | b'\t'))
        .count()
}

/// Explicit quote markers can carry up to three leading spaces per level.
/// A lazy continuation has no explicit marker. Limit consumption to the AST
/// depth so a literal `>` in a code block stays visible.
pub(crate) fn quote_prefix(line: &str, limit: usize) -> (usize, usize) {
    let bytes = line.as_bytes();
    let mut end = 0;
    let mut depth = 0;
    while depth < limit {
        let rest = &bytes[end..];
        let spaces = rest
            .iter()
            .take(3)
            .take_while(|&&byte| byte == b' ')
            .count();
        let marker = end + spaces;
        if bytes.get(marker) != Some(&b'>') {
            break;
        }
        end = marker + 1 + usize::from(matches!(bytes.get(marker + 1), Some(b' ' | b'\t')));
        depth += 1;
    }
    (end, depth)
}
