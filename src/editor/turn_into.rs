//! Source edits for the Native Rich “Turn into” menu.

use std::ops::Range;

use super::{
    LineDoc,
    blocks::{BlockIndex, BlockKind},
    native_fence_closes, native_list_prefix_at, native_markup, native_task_toggle_at,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Text,
    Heading(u8),
    Bullet,
    Numbered,
    Task,
    Quote,
    Callout,
    Code,
    Math,
}

impl Kind {
    pub const MENU: [Self; 14] = [
        Self::Text,
        Self::Heading(1),
        Self::Heading(2),
        Self::Heading(3),
        Self::Heading(4),
        Self::Heading(5),
        Self::Heading(6),
        Self::Bullet,
        Self::Numbered,
        Self::Task,
        Self::Quote,
        Self::Callout,
        Self::Code,
        Self::Math,
    ];

    pub fn label(self, labels: &zorite_editor::Labels) -> gpui::SharedString {
        match self {
            Self::Text => labels.text.clone(),
            Self::Heading(1) => labels.heading_1.clone(),
            Self::Heading(2) => labels.heading_2.clone(),
            Self::Heading(3) => labels.heading_3.clone(),
            Self::Heading(4) => tr!("四级标题", "Heading 4").into(),
            Self::Heading(5) => tr!("五级标题", "Heading 5").into(),
            Self::Heading(6) => tr!("六级标题", "Heading 6").into(),
            Self::Heading(_) => labels.heading_3.clone(),
            Self::Bullet => labels.bulleted_list.clone(),
            Self::Numbered => labels.numbered_list.clone(),
            Self::Task => labels.todo.clone(),
            Self::Quote => labels.quote.clone(),
            Self::Callout => labels.callout.clone(),
            Self::Code => labels.code_block.clone(),
            Self::Math => labels.math_block.clone(),
        }
    }
}

pub(super) struct Target {
    pub kind: Kind,
    lines: Range<usize>,
}

pub(super) fn target(doc: &LineDoc, index: &BlockIndex, line: usize) -> Option<Target> {
    if index.source_len() != doc.total_bytes() || line >= doc.line_count() {
        return None;
    }
    let Some(block) = index.block_at_line(line) else {
        return Some(Target {
            kind: Kind::Text,
            lines: line..line + 1,
        });
    };
    let ancestors =
        || std::iter::once(block).chain(index.ancestors(block.id).filter_map(|id| index.block(id)));
    if ancestors().any(|block| {
        matches!(
            block.kind,
            BlockKind::Table
                | BlockKind::Metadata
                | BlockKind::Html
                | BlockKind::Image
                | BlockKind::TableStyleComment
                | BlockKind::Footnote
                | BlockKind::Rule
                | BlockKind::IndentedCode
        )
    }) {
        return None;
    }
    if let Some(fence) =
        ancestors().find(|block| block.kind.is_code() || block.kind == BlockKind::DisplayMath)
    {
        let kind = if fence.kind == BlockKind::DisplayMath {
            Kind::Math
        } else {
            Kind::Code
        };
        return Some(Target {
            kind,
            lines: fence.lines.clone(),
        });
    }
    if let BlockKind::Heading(level) = block.kind {
        return Some(Target {
            kind: Kind::Heading(level),
            lines: block.lines.clone(),
        });
    }
    let (kind, lines) = if native_task_toggle_at(doc, index, line).is_some() {
        (Kind::Task, line..line + 1)
    } else if let Some(list) =
        native_list_prefix_at(doc, index, line).filter(|list| !list.continuation)
    {
        (
            if list.number.is_some() {
                Kind::Numbered
            } else {
                Kind::Bullet
            },
            line..line + 1,
        )
    } else if let Some(quote) = ancestors()
        .filter(|block| block.kind == BlockKind::BlockQuote)
        .last()
    {
        let explicit = |row| !native_markup::quote_prefixes(doc.line(row)).is_empty();
        if explicit(line) {
            let mut first = line;
            let mut end = line + 1;
            while first > quote.lines.start && explicit(first - 1) {
                first -= 1;
            }
            while end < quote.lines.end && explicit(end) {
                end += 1;
            }
            let marker = quote_body(source_row(doc, first).text);
            let kind = if zorite_markdown::syntax::alert_prefix(marker).is_some() {
                Kind::Callout
            } else {
                Kind::Quote
            };
            (kind, first..end)
        } else {
            (Kind::Text, line..line + 1)
        }
    } else {
        (Kind::Text, line..line + 1)
    };
    Some(Target { kind, lines })
}

pub(super) struct Edit {
    pub range: Range<usize>,
    pub text: String,
    pub caret: usize,
}

struct Row<'a> {
    prefix: Option<&'a str>,
    text: &'a str,
    eol: &'a str,
}

fn source_row(doc: &LineDoc, row: usize) -> Row<'_> {
    let text = doc.line(row);
    if row + 1 == doc.line_count() {
        Row {
            prefix: None,
            text,
            eol: "",
        }
    } else if let Some(text) = text.strip_suffix('\r') {
        Row {
            prefix: None,
            text,
            eol: "\r\n",
        }
    } else {
        Row {
            prefix: None,
            text,
            eol: "\n",
        }
    }
}

fn quote_end(text: &str, depth: usize) -> usize {
    native_markup::quote_prefixes(text)
        .into_iter()
        .take(depth)
        .last()
        .map_or(0, |prefix| prefix.end)
}

fn quote_body(text: &str) -> &str {
    &text[quote_end(text, usize::MAX)..]
}

fn spaces(text: &str) -> usize {
    text.bytes()
        .take_while(|byte| matches!(byte, b' ' | b'\t'))
        .count()
}

struct ContainerPrefix {
    content_at: usize,
    quotes: usize,
    continuation: String,
}

/// Prefix bytes that surround, but do not belong to, the converted block.
/// Quotes and an enclosing list item's marker stay byte-for-byte intact while
/// the heading or item marker inside them is replaced.
fn container_prefix(
    doc: &LineDoc,
    index: &BlockIndex,
    line: usize,
    include_item: bool,
) -> Option<ContainerPrefix> {
    let text = doc.line(line);
    let quotes = quote_end(text, native_markup::quote_depth(index, line));
    let indent = spaces(&text[quotes..]);
    let mut content_at = quotes + indent;
    if include_item {
        // `native_list_prefix_at` intentionally rejects code-owned lines so
        // in-list tasks or markers cannot be edited as prose. A fence can only
        // belong to a list item when its opener follows the item marker, so
        // use the source marker there to keep that enclosing item exact.
        let list_end = native_list_prefix_at(doc, index, line)
            .filter(|list| !list.continuation)
            .map(|list| list.prefix_len)
            .or_else(|| {
                let (prefix_len, ..) = zorite_editor::list_prefix(&text[quotes..])?;
                let marker_end = quotes + prefix_len;
                Some(
                    marker_end
                        + text[marker_end..]
                            .bytes()
                            .take_while(|byte| matches!(byte, b' ' | b'\t'))
                            .count(),
                )
            });
        if let Some(list_end) = list_end {
            content_at = content_at.max(list_end);
        }
    }
    Some(ContainerPrefix {
        content_at,
        quotes,
        continuation: format!("{}{}", &text[..quotes], " ".repeat(content_at - quotes)),
    })
}

impl Target {
    pub fn edit(self, doc: &LineDoc, index: &BlockIndex, to: Kind) -> Option<Edit> {
        if self.kind == to {
            return None;
        }
        let mut rows = self
            .lines
            .clone()
            .map(|i| source_row(doc, i))
            .collect::<Vec<_>>();
        let terminal = rows.last()?.eol;
        let default_eol = rows
            .iter()
            .find_map(|row| (!row.eol.is_empty()).then_some(row.eol))
            .or_else(|| {
                self.lines
                    .start
                    .checked_sub(1)
                    .map(|row| source_row(doc, row).eol)
            })
            .unwrap_or("\n");
        let start = doc.line_byte_start(self.lines.start);
        let end = doc.line_byte_start(self.lines.end) - terminal.len();
        let bom = if start == 0 {
            rows[0]
                .text
                .strip_prefix('\u{feff}')
                .map_or(0, |_| '\u{feff}'.len_utf8())
        } else {
            0
        };
        rows[0].text = &rows[0].text[bom..];
        let plain_prefix = &rows[0].text[..spaces(rows[0].text)];
        let mut outer_first = plain_prefix.to_owned();
        let mut outer_next = plain_prefix.to_owned();

        match self.kind {
            Kind::Code | Kind::Math => {
                // Keep the outer container's source syntax. A fence can sit
                // after quote markers or on an indented list continuation.
                let container = container_prefix(doc, index, self.lines.start, true)?;
                let content_at = container.content_at.checked_sub(bom)?;
                let header = rows[0].text;
                let opener = &header[content_at..];
                outer_first = header[..content_at].to_owned();
                outer_next = container.continuation;
                for (i, row) in rows[1..].iter_mut().enumerate() {
                    let offset = quote_end(
                        row.text,
                        native_markup::quote_depth(index, self.lines.start + i + 1),
                    );
                    let padding =
                        spaces(&row.text[offset..]).min(container.content_at - container.quotes);
                    row.prefix = Some(&row.text[..offset + padding]);
                    row.text = &row.text[offset + padding..];
                }
                if self.kind == Kind::Code {
                    super::fence_marker(opener)?;
                    let closed = rows.len() > 1 && native_fence_closes(opener, rows.last()?.text);
                    if closed {
                        rows.pop();
                    }
                } else if opener.trim() == "$$" {
                    if rows.len() < 2 || rows.last()?.text.trim() != "$$" {
                        return None;
                    }
                    rows.pop();
                } else {
                    // A genuine one-line display equation.
                    let body = opener.trim_end().strip_prefix("$$")?.strip_suffix("$$")?;
                    rows[0].text = body;
                    return assemble(
                        start + bom..end,
                        rows,
                        &outer_first,
                        &outer_next,
                        default_eol,
                        to,
                    );
                }
                rows.remove(0);
                return assemble(
                    start + bom..end,
                    rows,
                    &outer_first,
                    &outer_next,
                    default_eol,
                    to,
                );
            }
            Kind::Quote | Kind::Callout => {
                outer_first.clear();
                outer_next.clear();
                for (i, row) in rows.iter_mut().enumerate() {
                    let end = quote_end(
                        row.text,
                        native_markup::quote_depth(index, self.lines.start + i),
                    );
                    row.text = &row.text[end..];
                }
                if self.kind == Kind::Callout {
                    let (_, marker_end, _) = zorite_markdown::syntax::alert_prefix(rows[0].text)?;
                    let title = &rows[0].text[marker_end..];
                    if title.trim().is_empty() {
                        rows.remove(0);
                    } else {
                        rows[0].text = title;
                    }
                }
            }
            Kind::Task => {
                let task = native_task_toggle_at(doc, index, self.lines.start)?;
                let container = container_prefix(doc, index, self.lines.start, false)?;
                let content_at = container.content_at.checked_sub(bom)?;
                outer_first = rows[0].text[..content_at].to_owned();
                outer_next = container.continuation;
                let at = task.marker_range.end - start - bom;
                rows[0].text = rows[0].text[at..].trim_start_matches([' ', '\t']);
            }
            Kind::Bullet | Kind::Numbered => {
                let list = native_list_prefix_at(doc, index, self.lines.start)?;
                let container = container_prefix(doc, index, self.lines.start, false)?;
                let content_at = container.content_at.checked_sub(bom)?;
                outer_first = rows[0].text[..content_at].to_owned();
                outer_next = container.continuation;
                rows[0].text = rows[0].text.get(list.prefix_len - bom..)?;
            }
            Kind::Heading(_) => {
                let container = container_prefix(doc, index, self.lines.start, true)?;
                let content_at = container.content_at.checked_sub(bom)?;
                outer_first = rows[0].text[..content_at].to_owned();
                outer_next = container.continuation;
                let content = &rows[0].text[content_at..];
                if let Some(prefix) = native_markup::heading_prefix(content, 0) {
                    rows[0].text = &content[prefix.end..];
                } else {
                    let underline = rows.last()?.text.trim();
                    if rows.len() < 2
                        || underline.is_empty()
                        || !(underline.bytes().all(|byte| byte == b'=')
                            || underline.bytes().all(|byte| byte == b'-'))
                    {
                        return None;
                    }
                    rows.pop();
                    rows[0].text = content;
                }
            }
            Kind::Text => rows[0].text = &rows[0].text[plain_prefix.len()..],
        }
        assemble(
            start + bom..end,
            rows,
            &outer_first,
            &outer_next,
            default_eol,
            to,
        )
    }
}

fn assemble(
    range: Range<usize>,
    mut rows: Vec<Row<'_>>,
    first_prefix: &str,
    next_prefix: &str,
    eol: &str,
    kind: Kind,
) -> Option<Edit> {
    if rows.is_empty() {
        rows.push(Row {
            prefix: None,
            text: "",
            eol: "",
        });
    }
    let mut text = String::new();
    let mut body_caret = None;
    let wrapper = match kind {
        Kind::Code => {
            // Use a longer fence if the literal body already contains one.
            let width = rows
                .iter()
                .map(|row| {
                    row.text
                        .trim_start()
                        .bytes()
                        .take_while(|&byte| byte == b'\x60')
                        .count()
                })
                .max()
                .unwrap_or(0)
                .saturating_add(1)
                .max(3);
            Some("\x60".repeat(width))
        }
        Kind::Math => {
            if rows.iter().any(|row| row.text.contains("$$")) {
                return None;
            }
            Some("$$".to_owned())
        }
        _ => None,
    };
    if let Some(marker) = &wrapper {
        text.push_str(first_prefix);
        text.push_str(marker);
        text.push_str(eol);
    } else if kind == Kind::Callout {
        text.push_str(first_prefix);
        text.push_str("> [!NOTE]");
        text.push_str(eol);
    }
    let count = rows.len();
    for (i, row) in rows.into_iter().enumerate() {
        let prefix = if i == 0 && wrapper.is_none() && kind != Kind::Callout {
            first_prefix
        } else {
            row.prefix.unwrap_or(next_prefix)
        };
        if i == 0 && wrapper.is_some() {
            body_caret = Some(text.len() + prefix.len());
        }
        text.push_str(prefix);
        match kind {
            Kind::Text | Kind::Code | Kind::Math => {}
            Kind::Heading(level) => {
                text.extend(std::iter::repeat_n('#', level as usize));
                text.push(' ');
            }
            Kind::Bullet => text.push_str("- "),
            Kind::Numbered => {
                use std::fmt::Write;
                let _ = write!(text, "{}. ", i + 1);
            }
            Kind::Task => text.push_str("- [ ] "),
            Kind::Quote | Kind::Callout => text.push_str("> "),
        }
        text.push_str(row.text);
        if i + 1 < count || wrapper.is_some() {
            text.push_str(if row.eol.is_empty() { eol } else { row.eol });
        }
    }
    if let Some(marker) = wrapper {
        text.push_str(next_prefix);
        text.push_str(&marker);
    }
    let caret = range.start + body_caret.unwrap_or(text.len());
    Some(Edit { range, text, caret })
}
