//! Exact GFM table source operations and a bounded, native GPUI table surface.
//!
//! The document remains the source of truth. [`apply`] computes one exact byte
//! patch into the caller's document. [`TableView`] owns only a copy of one
//! table, renders visible rows with `uniform_list`, edits one cell through
//! Zorite's [`EditorState`](zorite_editor::EditorState), and emits
//! [`TablePatch`] values back to the host.
//!
//! The application mounts the table surface for the active table and routes
//! [`TableEvent::Patch`] values through the document's shared undo path. The
//! pure source model is also exercised by `tests/qa/table-harness`.

use std::ops::Range;

#[path = "tables/native.rs"]
mod native;

#[allow(unused_imports)]
pub use native::{DismissTable, TableEvent, TablePatch, TableView};

// ---------------------------------------------------------------------------
// Public source-edit API
// ---------------------------------------------------------------------------

/// A structural or cell edit. Row indexes count the header as row 0 and then
/// data rows in source order; the delimiter row is never addressable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableOp {
    InsertRow,
    InsertRowAbove,
    DuplicateRow,
    DeleteRow,
    InsertColumn,
    InsertColumnLeft,
    DeleteColumn,
    MoveRowUp,
    MoveRowDown,
    MoveColumnLeft,
    MoveColumnRight,
    AlignLeft,
    AlignCenter,
    AlignRight,
    SetCell {
        row: usize,
        column: usize,
        text: String,
    },
}

/// A compact table movement command used by the native surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TableMove {
    RowUp,
    RowDown,
    ColumnLeft,
    ColumnRight,
}

impl TableMove {
    pub(crate) fn operation(self) -> TableOp {
        match self {
            Self::RowUp => TableOp::MoveRowUp,
            Self::RowDown => TableOp::MoveRowDown,
            Self::ColumnLeft => TableOp::MoveColumnLeft,
            Self::ColumnRight => TableOp::MoveColumnRight,
        }
    }
}

/// Map the table surface's keyboard movement shortcuts.
///
/// Plain Alt+Arrow is reserved for moving a row or column. Shift, Control, and
/// Platform combinations remain available to the cell editor for text
/// selection and navigation.
pub(crate) fn move_shortcut(
    key: &str,
    shift: bool,
    alt: bool,
    control: bool,
    platform: bool,
) -> Option<TableMove> {
    if !alt || shift || control || platform {
        return None;
    }
    match key {
        "up" => Some(TableMove::RowUp),
        "down" => Some(TableMove::RowDown),
        "left" => Some(TableMove::ColumnLeft),
        "right" => Some(TableMove::ColumnRight),
        _ => None,
    }
}

/// Return the selection target for a move, or `None` when the command is a
/// boundary no-op. `rows` includes the non-movable header, as in `selected`.
pub(crate) fn move_target(
    selected: (usize, usize),
    movement: TableMove,
    rows: usize,
    columns: usize,
) -> Option<(usize, usize)> {
    let (row, column) = selected;
    match movement {
        TableMove::RowUp if row > 1 && row < rows => Some((row - 1, column)),
        TableMove::RowDown if row >= 1 && row.saturating_add(1) < rows => Some((row + 1, column)),
        TableMove::ColumnLeft if column > 0 && column < columns => Some((row, column - 1)),
        TableMove::ColumnRight if column.saturating_add(1) < columns => Some((row, column + 1)),
        _ => None,
    }
}

/// Apply `op` to the GFM table containing `offset`.
///
/// The returned `(range, replacement)` is an exact source patch. Replacing
/// `text[range]` with `replacement` performs the whole operation. A no-op is
/// represented by an empty range and an empty replacement, so callers can
/// safely splice every returned patch.
///
/// Only the containing table is copied for structural edits. Unrelated bytes,
/// BOM, indentation, escaped pipes, whitespace inside untouched cells, and
/// mixed LF/CRLF line endings remain byte-for-byte unchanged.
pub fn apply(text: &str, offset: usize, op: TableOp) -> Result<(Range<usize>, String), String> {
    let table = find_table(text, offset)?;
    apply_to_table(text, &table, offset, op)
}

/// Locate the root or blockquoted GFM table containing `offset`.
///
/// Tables inside backtick or tilde fenced code blocks are ignored. A table
/// requires a header and a delimiter row with the same number of columns.
/// Leading indentation, omitted outer pipes, escaped pipes, BOMs, and CRLF are
/// accepted.
pub fn find_table(text: &str, offset: usize) -> Result<TableLayout, String> {
    if offset > text.len() {
        return Err(tr!("光标位置超出文档", "The cursor is outside the document").into());
    }
    if !text.is_char_boundary(offset) {
        return Err(tr!(
            "无法定位光标位置，请重新点击表格单元格后再试",
            "Could not locate the cursor; click the table cell again and retry"
        )
        .into());
    }
    let total_lines = count_bytes_lines(text);
    if total_lines == 0 {
        return Err(tr!("文档为空", "The document is empty").into());
    }

    let active_start = line_start_at(text, offset);
    let active_index = count_newlines_before(text, active_start);
    if fenced_before(text, active_start) {
        return Err(tr!(
            "光标在代码块中，无法编辑表格",
            "The cursor is in a code block; the table cannot be edited"
        )
        .into());
    }

    let active = line_at(text, active_start);
    if fence_marker(active.content(text)).is_some() {
        return Err(tr!(
            "光标在代码块标记行，无法编辑表格",
            "The cursor is on a code fence line; the table cannot be edited"
        )
        .into());
    }
    let active_depth = blockquote_depth(active.content(text));
    if !row_candidate(active.content(text)) {
        return Err(tr!(
            "光标不在 Markdown 表格中",
            "The cursor is not inside a Markdown table"
        )
        .into());
    }

    // Find the local paragraph-like run of pipe-bearing lines. This scans only
    // adjacent rows; the fence check above is the only document-prefix scan.
    let mut first = active_index;
    let mut previous_start = active_start;
    while first > 0 {
        let Some(prev) = previous_line(text, previous_start) else {
            break;
        };
        let line = prev.content(text);
        if !row_candidate(line)
            || blockquote_depth(line) != active_depth
            || fence_marker(line).is_some()
        {
            break;
        }
        first -= 1;
        previous_start = prev.start;
    }

    let mut last = active_index;
    let mut cursor = active.end;
    while cursor < text.len() {
        let next = line_at(text, cursor);
        let line = next.content(text);
        if line.len() == 0
            || !row_candidate(line)
            || blockquote_depth(line) != active_depth
            || fence_marker(line).is_some()
        {
            break;
        }
        last += 1;
        cursor = next.end;
    }

    let mut lines = Vec::with_capacity(last - first + 1);
    let mut start = previous_start;
    for _ in first..=last {
        let line = line_at(text, start);
        if line.end <= start {
            break;
        }
        lines.push(line);
        start = line.end;
        if start >= text.len() {
            break;
        }
    }
    if lines.len() != last - first + 1 || active_index < first || active_index > last {
        return Err(tr!(
            "表格格式有误，无法确定表格范围",
            "The table is malformed; its bounds could not be determined"
        )
        .into());
    }

    let active_local = active_index - first;
    let mut delimiter_local = None;
    for i in 1..lines.len() {
        let delimiter_cells = delimiter_cells(lines[i].content(text));
        if delimiter_cells.is_empty() {
            continue;
        }
        let header_cells = parse_cells(lines[i - 1].content(text));
        if header_cells.len() != delimiter_cells.len() {
            continue;
        }
        if active_local >= i - 1 {
            delimiter_local = Some(i);
            break;
        }
    }
    let Some(delimiter_local) = delimiter_local else {
        return Err(tr!("表格格式不完整：缺少表头下的分隔行（如 | --- |）", "The table is incomplete: the separator row under the header is missing (for example, | --- |)").into());
    };
    if active_local < delimiter_local - 1 {
        return Err(tr!(
            "光标不在 Markdown 表格中",
            "The cursor is not inside a Markdown table"
        )
        .into());
    }
    let header_local = delimiter_local - 1;
    let columns = delimiter_cells(lines[delimiter_local].content(text)).len();

    let block_start = lines[header_local].start;
    let block_end = lines.last().map_or(block_start, |line| line.end);
    let mut rows = Vec::with_capacity(lines.len() - header_local);
    for (i, line) in lines.into_iter().enumerate().skip(header_local) {
        let mut cells = parse_cells(line.content(text));
        for cell in &mut cells {
            cell.raw = (line.content_start + cell.raw.start)..(line.content_start + cell.raw.end);
            cell.range =
                (line.content_start + cell.range.start)..(line.content_start + cell.range.end);
        }
        rows.push(TableRow {
            range: line.content_start..line.content_end,
            full_range: line.start..line.end,
            cells,
            kind: if i == header_local {
                RowKind::Header
            } else if i == delimiter_local {
                RowKind::Delimiter
            } else {
                RowKind::Body
            },
        });
    }
    if rows.len() < 2 {
        return Err(tr!(
            "表格格式不完整：缺少表头或分隔行",
            "The table is incomplete: the header or separator row is missing"
        )
        .into());
    }

    Ok(TableLayout {
        range: block_start..block_end,
        rows,
        columns,
    })
}

/// One parsed table row. Cell ranges are absolute document byte ranges.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableRow {
    /// The line content, excluding its EOL.
    pub range: Range<usize>,
    /// The full line, including its EOL when present.
    pub full_range: Range<usize>,
    pub cells: Vec<TableCell>,
    pub kind: RowKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    Header,
    Delimiter,
    Body,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableCell {
    /// Source bytes between delimiters, including surrounding whitespace.
    pub raw: Range<usize>,
    /// Non-whitespace content span. Replacing this span preserves cell padding.
    pub range: Range<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alignment {
    Default,
    Left,
    Center,
    Right,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableLayout {
    /// Full table range, including EOLs between rows and after the last row.
    pub range: Range<usize>,
    pub rows: Vec<TableRow>,
    pub columns: usize,
}

impl TableLayout {
    pub fn delimiter(&self) -> Option<&TableRow> {
        self.rows.iter().find(|row| row.kind == RowKind::Delimiter)
    }

    pub fn body_rows(&self) -> impl Iterator<Item = &TableRow> {
        self.rows.iter().filter(|row| row.kind == RowKind::Body)
    }

    /// Header plus data rows. Delimiter row is omitted.
    pub fn data_row_count(&self) -> usize {
        self.rows
            .iter()
            .filter(|row| matches!(row.kind, RowKind::Header | RowKind::Body))
            .count()
    }

    pub fn source_row_for_data_row(&self, row: usize) -> Option<&TableRow> {
        self.rows
            .iter()
            .filter(|row| matches!(row.kind, RowKind::Header | RowKind::Body))
            .nth(row)
    }

    pub(super) fn data_cell_at_offset(&self, text: &str, offset: usize) -> (usize, usize) {
        let mut display_row = 0;
        for row in &self.rows {
            if row.range.start <= offset && offset <= row.range.end {
                let missing = row.cells.len();
                let column = active_column(row, offset).unwrap_or_else(|| {
                    let content_end =
                        row.range.start + text[row.range.clone()].trim_ascii_end().len();
                    if missing < self.columns && offset >= content_end {
                        missing
                    } else {
                        0
                    }
                });
                let display_row = if row.kind == RowKind::Delimiter {
                    0
                } else {
                    display_row
                };
                return (display_row, column.min(self.columns.saturating_sub(1)));
            }
            if row.kind != RowKind::Delimiter {
                display_row += 1;
            }
        }
        (0, 0)
    }

    pub fn alignment(&self, text: &str, column: usize) -> Option<Alignment> {
        let cell = self.delimiter()?.cells.get(column)?;
        delimiter_alignment(&text[cell.range.clone()])
    }
}

// ---------------------------------------------------------------------------
// Layout parsing and line helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Line {
    start: usize,
    content_start: usize,
    content_end: usize,
    end: usize,
}

impl Line {
    fn content<'a>(&self, text: &'a str) -> &'a str {
        &text[self.content_start..self.content_end]
    }
}

fn count_bytes_lines(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.as_bytes().iter().filter(|&&b| b == b'\n').count() + 1
    }
}

fn line_start_at(text: &str, offset: usize) -> usize {
    text[..offset.min(text.len())]
        .rfind('\n')
        .map_or(0, |index| index + 1)
}

fn count_newlines_before(text: &str, end: usize) -> usize {
    text[..end.min(text.len())]
        .as_bytes()
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
}

fn line_at(text: &str, start: usize) -> Line {
    let end = text[start..]
        .find('\n')
        .map_or(text.len(), |relative| start + relative + 1);
    let content_end = if end > start && text.as_bytes()[end - 1] == b'\n' {
        end - 1
    } else {
        end
    };
    let content_end = if content_end > start && text.as_bytes()[content_end - 1] == b'\r' {
        content_end - 1
    } else {
        content_end
    };
    Line {
        start,
        content_start: start,
        content_end,
        end,
    }
}

fn previous_line(text: &str, start: usize) -> Option<Line> {
    if start == 0 {
        return None;
    }
    let previous_end = start.saturating_sub(1);
    Some(line_at(text, line_start_at(text, previous_end)))
}

/// Remove a leading BOM, up to three indentation spaces, and blockquote markers.
/// The returned index is a syntax offset, never a replacement range.
fn syntax_offset(line: &str) -> usize {
    let bytes = line.as_bytes();
    let mut i = if bytes.starts_with(b"\xEF\xBB\xBF") {
        3
    } else {
        0
    };
    let mut spaces = 0;
    while i < bytes.len() && bytes[i] == b' ' && spaces < 3 {
        i += 1;
        spaces += 1;
    }
    loop {
        if i >= bytes.len() || bytes[i] != b'>' {
            break;
        }
        i += 1;
        if i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
        while i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
    }
    i
}

/// The same indentation/quote prefix used to identify a table row.
pub(crate) fn table_line_prefix(line: &str) -> &str {
    &line[..syntax_offset(line)]
}

fn blockquote_depth(line: &str) -> usize {
    let mut i = 0;
    let bytes = line.as_bytes();
    if bytes.starts_with(b"\xEF\xBB\xBF") {
        i = 3;
    }
    while i < bytes.len() && bytes[i] == b' ' {
        i += 1;
    }
    let mut depth = 0;
    loop {
        if i >= bytes.len() || bytes[i] != b'>' {
            break;
        }
        depth += 1;
        i += 1;
        if i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
        while i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
    }
    depth
}

fn unescaped_pipe_positions(line: &str, start: usize) -> Vec<usize> {
    let mut pipes = Vec::new();
    let mut backslashes = 0usize;
    for (relative, byte) in line.as_bytes()[start.min(line.len())..].iter().enumerate() {
        let position = start + relative;
        match *byte {
            b'\\' => backslashes += 1,
            b'|' => {
                if backslashes % 2 == 0 {
                    pipes.push(position);
                }
                backslashes = 0;
            }
            _ => backslashes = 0,
        }
    }
    pipes
}

fn row_candidate(line: &str) -> bool {
    !is_atx_heading(line) && !unescaped_pipe_positions(line, syntax_offset(line)).is_empty()
}

/// CommonMark ATX headings end a table run even when their text contains a
/// pipe. The prefix walk mirrors the block quote and indentation part of the
/// Markdown parser; only an unescaped heading marker at the resulting block
/// start counts. A pipe later in the line is cell content, not a marker.
fn is_atx_heading(line: &str) -> bool {
    let Some(offset) = atx_content_offset(line) else {
        return false;
    };
    let rest = &line[offset..];
    let hashes = rest.bytes().take_while(|&byte| byte == b'#').count();
    (1..=6).contains(&hashes)
        && rest
            .as_bytes()
            .get(hashes)
            .is_none_or(u8::is_ascii_whitespace)
}

/// The indentation state pulldown's `LineStart` uses while it scans block
/// containers. Tabs advance to the next four-column stop and can be partly
/// consumed, with the unused columns remaining before the next byte.
#[derive(Clone)]
struct AtxLineStart<'a> {
    bytes: &'a [u8],
    ix: usize,
    tab_start: usize,
    spaces_remaining: usize,
}

impl<'a> AtxLineStart<'a> {
    fn new(bytes: &'a [u8], ix: usize) -> Self {
        Self {
            bytes,
            ix,
            tab_start: ix,
            spaces_remaining: 0,
        }
    }

    fn scan_space(&mut self, n_space: usize) -> bool {
        self.scan_space_inner(n_space) == 0
    }

    fn scan_space_upto(&mut self, n_space: usize) -> usize {
        n_space - self.scan_space_inner(n_space)
    }

    fn scan_space_inner(&mut self, mut n_space: usize) -> usize {
        let from_remaining = self.spaces_remaining.min(n_space);
        self.spaces_remaining -= from_remaining;
        n_space -= from_remaining;

        while n_space > 0 && self.ix < self.bytes.len() {
            match self.bytes[self.ix] {
                b' ' => {
                    self.ix += 1;
                    n_space -= 1;
                }
                b'\t' => {
                    let spaces = 4 - (self.ix - self.tab_start) % 4;
                    self.ix += 1;
                    self.tab_start = self.ix;
                    let consumed = spaces.min(n_space);
                    n_space -= consumed;
                    self.spaces_remaining = spaces - consumed;
                }
                _ => break,
            }
        }
        n_space
    }

    fn scan_ch(&mut self, byte: u8) -> bool {
        if self.bytes.get(self.ix) == Some(&byte) {
            self.ix += 1;
            true
        } else {
            false
        }
    }

    fn scan_blockquote_marker(&mut self) -> bool {
        if self.scan_ch(b'>') {
            let _ = self.scan_space(1);
            true
        } else {
            false
        }
    }
}

fn atx_content_offset(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let bom = usize::from(bytes.starts_with(b"\xEF\xBB\xBF")) * 3;
    let mut start = AtxLineStart::new(bytes, bom);

    loop {
        let save = start.clone();
        if start.scan_space_upto(4) == 4 || !start.scan_blockquote_marker() {
            start = save;
            break;
        }
    }

    (start.scan_space_upto(4) < 4).then_some(start.ix)
}

fn trim_range(line: &str, range: Range<usize>) -> Range<usize> {
    let raw = &line[range.clone()];
    if raw.trim_ascii().is_empty() {
        return range.start..range.start;
    }
    let lead = raw.len() - raw.trim_ascii_start().len();
    let start = range.start + lead;
    start..(start + raw.trim_ascii().len())
}

/// Parse cell padding/content spans. The outer pipes are delimiters, not cells.
fn parse_cells(line: &str) -> Vec<TableCell> {
    let content_start = syntax_offset(line);
    let content_end = line.trim_ascii_end().len();
    let mut pipes = unescaped_pipe_positions(line, content_start);
    let leading_pipe = pipes
        .first()
        .is_some_and(|&p| line[content_start..p].trim_ascii().is_empty());
    if leading_pipe {
        pipes.remove(0);
    }
    let trailing_pipe = pipes
        .last()
        .is_some_and(|&p| line[p + 1..content_end].trim_ascii().is_empty());
    if trailing_pipe {
        pipes.pop();
    }
    let start = if leading_pipe {
        unescaped_pipe_positions(line, content_start)
            .first()
            .copied()
            .map_or(content_start, |p| p + 1)
    } else {
        content_start
    };
    let end = if trailing_pipe {
        unescaped_pipe_positions(line, content_start)
            .last()
            .copied()
            .unwrap_or(content_end)
    } else {
        content_end
    };
    let mut cells = Vec::with_capacity(pipes.len() + 1);
    let mut from = start;
    for pipe in pipes {
        let raw = from..pipe;
        cells.push(TableCell {
            raw: raw.clone(),
            range: trim_range(line, raw),
        });
        from = pipe + 1;
    }
    let raw = from..end;
    cells.push(TableCell {
        raw: raw.clone(),
        range: trim_range(line, raw),
    });
    cells
}

fn delimiter_cells(line: &str) -> Vec<Alignment> {
    parse_cells(line)
        .into_iter()
        .map(|cell| delimiter_alignment(&line[cell.range]))
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default()
}

fn delimiter_alignment(cell: &str) -> Option<Alignment> {
    let cell = cell.trim_ascii();
    if cell.is_empty() {
        return None;
    }
    let left = cell.starts_with(':');
    let right = cell.ends_with(':');
    let start = usize::from(left);
    let end = cell.len().saturating_sub(usize::from(right));
    let Some(middle) = cell.get(start..end) else {
        return None;
    };
    if middle.is_empty() || !middle.bytes().all(|b| b == b'-') {
        return None;
    }
    Some(match (left, right) {
        (false, false) => Alignment::Default,
        (true, false) => Alignment::Left,
        (true, true) => Alignment::Center,
        (false, true) => Alignment::Right,
    })
}

fn alignment_marker(alignment: Alignment, previous: &str) -> String {
    let dashes = previous
        .trim_ascii()
        .trim_matches(':')
        .bytes()
        .filter(|&b| b == b'-')
        .count()
        .max(3);
    let dashes = "-".repeat(dashes);
    match alignment {
        Alignment::Default => dashes,
        Alignment::Left => format!(":{dashes}"),
        Alignment::Center => format!(":{dashes}:"),
        Alignment::Right => format!("{dashes}:"),
    }
}

// A deliberately small fence scanner. It keeps the common Markdown cases
// exact: backtick/tilde fences, up to three indentation spaces, block quote
// depth, and matching fence length. Container-relative fences in lists are
// documented as a limitation in the integration note.
#[derive(Clone, Copy)]
struct Fence {
    marker: u8,
    length: usize,
    depth: usize,
}

fn fence_marker(line: &str) -> Option<Fence> {
    let depth = blockquote_depth(line);
    let offset = syntax_offset(line);
    let rest = &line[offset..];
    let bytes = rest.as_bytes();
    let marker = *bytes.first()?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let length = bytes.iter().take_while(|&&b| b == marker).count();
    (length >= 3).then_some(Fence {
        marker,
        length,
        depth,
    })
}

fn is_fence_close(line: &str, fence: Fence) -> bool {
    if blockquote_depth(line) != fence.depth {
        return false;
    }
    let offset = syntax_offset(line);
    let rest = &line[offset..];
    let bytes = rest.as_bytes();
    let length = bytes.iter().take_while(|&&b| b == fence.marker).count();
    length >= fence.length && rest[length..].trim_ascii().is_empty()
}

fn fenced_before(text: &str, target_start: usize) -> bool {
    let mut active: Option<Fence> = None;
    let mut cursor = 0;
    while cursor < target_start {
        let line = line_at(text, cursor);
        let content = line.content(text);
        if let Some(fence) = active {
            if is_fence_close(content, fence) {
                active = None;
            }
        } else if let Some(fence) = fence_marker(content) {
            let offset = syntax_offset(content);
            let rest = &content[offset..];
            let open_len = rest.bytes().take_while(|&b| b == fence.marker).count();
            let info = &rest[open_len..];
            if fence.marker != b'`' || !info.contains('`') {
                active = Some(fence);
            }
        }
        cursor = line.end;
    }
    active.is_some()
}

// ---------------------------------------------------------------------------
// Operations
// ---------------------------------------------------------------------------

fn apply_to_table(
    text: &str,
    table: &TableLayout,
    offset: usize,
    op: TableOp,
) -> Result<(Range<usize>, String), String> {
    let active_row_index = table
        .rows
        .iter()
        .position(|row| row.range.contains(&offset) || offset == row.range.end)
        .ok_or_else(|| tr!("光标不在表格行中", "The cursor is not on a table row").to_string())?;
    let active_row = &table.rows[active_row_index];
    let active_column = active_column(active_row, offset).unwrap_or(0);

    match op {
        TableOp::SetCell {
            row,
            column,
            text: value,
        } => {
            validate_cell_text(&value)?;
            let target = table.source_row_for_data_row(row).ok_or_else(|| {
                tr!(
                    "目标行已不存在，表格可能已被修改，请重试",
                    "The target row no longer exists; the table may have changed. Try again."
                )
                .to_string()
            })?;
            if column >= table.columns {
                return Err(tr!(
                    "目标列已不存在，表格可能已被修改，请重试",
                    "The target column no longer exists; the table may have changed. Try again."
                )
                .to_string());
            }
            let Some(cell) = target.cells.get(column) else {
                if value.is_empty() {
                    return Ok(no_op(offset));
                }
                let (at, inserted, _) =
                    fill_missing_cell(&text[target.range.clone()], column, &value);
                let at = target.range.start + at;
                return Ok((at..at, inserted));
            };
            if &text[cell.range.clone()] == value {
                return Ok(no_op(offset));
            }
            Ok((cell.range.clone(), value))
        }
        TableOp::AlignLeft | TableOp::AlignCenter | TableOp::AlignRight => {
            let delimiter = table.delimiter().ok_or_else(|| {
                tr!("表格缺少分隔行", "The table is missing its separator row").to_string()
            })?;
            let cell = delimiter.cells.get(active_column).ok_or_else(|| {
                trf!(
                    "表格列 {column} 不存在",
                    "Column {column} does not exist",
                    column = active_column
                )
            })?;
            let alignment = match op {
                TableOp::AlignLeft => Alignment::Left,
                TableOp::AlignCenter => Alignment::Center,
                TableOp::AlignRight => Alignment::Right,
                _ => unreachable!(),
            };
            let old = &text[cell.range.clone()];
            let replacement = alignment_marker(alignment, old);
            if old == replacement {
                Ok(no_op(offset))
            } else {
                Ok((cell.range.clone(), replacement))
            }
        }
        TableOp::InsertRow | TableOp::InsertRowAbove | TableOp::DuplicateRow => {
            let anchor = if matches!(active_row.kind, RowKind::Header | RowKind::Delimiter) {
                table
                    .rows
                    .iter()
                    .find(|row| row.kind == RowKind::Delimiter)
                    .unwrap_or(active_row)
            } else {
                active_row
            };
            let generated = if op == TableOp::DuplicateRow {
                if active_row.kind == RowKind::Delimiter {
                    return Ok(no_op(offset));
                }
                text[active_row.range.clone()].to_owned()
            } else {
                let template = table.body_rows().next().unwrap_or(&table.rows[0]);
                let template_line = &text[template.range.clone()];
                let formatted = format_row(text, template, &vec![String::new(); table.columns]);
                if op == TableOp::InsertRowAbove || parse_cells(&formatted).len() != table.columns {
                    // A blank row following a template with omitted outer pipes
                    // can otherwise be parsed as fewer cells than the header.
                    let prefix = table_line_prefix(template_line);
                    format!("{prefix}|{}", "  |".repeat(table.columns))
                } else {
                    formatted
                }
            };
            let generated = generated.strip_prefix('\u{feff}').unwrap_or(&generated);
            let eol = eol_for_line(text, anchor);
            if op == TableOp::InsertRowAbove && active_row.kind == RowKind::Body {
                let point = anchor.full_range.start;
                Ok((point..point, format!("{generated}{eol}")))
            } else if anchor.full_range.end > anchor.range.end {
                let point = anchor.full_range.end;
                Ok((point..point, format!("{generated}{eol}")))
            } else {
                let point = anchor.range.end;
                Ok((point..point, format!("{eol}{generated}")))
            }
        }
        TableOp::DeleteRow => {
            if active_row.kind != RowKind::Body {
                return Err(tr!(
                    "不能删除表头或分隔行",
                    "The header or separator row cannot be deleted"
                )
                .into());
            }
            let point = if active_row.range.end < active_row.full_range.end {
                active_row.full_range.clone()
            } else if let Some(previous) = previous_line(text, active_row.full_range.start) {
                previous.content_end..active_row.full_range.end
            } else {
                active_row.full_range.clone()
            };
            Ok((point, String::new()))
        }
        TableOp::InsertColumn => rewrite_table_rows(
            text,
            table,
            |line, row, cells| insert_column_in_line(line, row, cells, active_column),
            offset,
        ),
        TableOp::InsertColumnLeft => rewrite_table_rows(
            text,
            table,
            |line, row, cells| insert_column_before(line, row, cells, active_column),
            offset,
        ),
        TableOp::DeleteColumn => {
            if table.columns <= 1 {
                return Err(tr!(
                    "不能删除表格的最后一列",
                    "The last column of the table cannot be deleted"
                )
                .into());
            }
            rewrite_table_rows(
                text,
                table,
                |line, row, cells| delete_column_from_line(line, row, cells, active_column),
                offset,
            )
        }
        TableOp::MoveRowUp => move_row(text, table, active_row_index, false, offset),
        TableOp::MoveRowDown => move_row(text, table, active_row_index, true, offset),
        TableOp::MoveColumnLeft => {
            if active_column == 0 {
                Ok(no_op(offset))
            } else {
                rewrite_table_rows(
                    text,
                    table,
                    |line, row, cells| {
                        swap_cells_in_line(line, row, cells, active_column - 1, active_column)
                    },
                    offset,
                )
            }
        }
        TableOp::MoveColumnRight => {
            if active_column + 1 >= table.columns {
                Ok(no_op(offset))
            } else {
                rewrite_table_rows(
                    text,
                    table,
                    |line, row, cells| {
                        swap_cells_in_line(line, row, cells, active_column, active_column + 1)
                    },
                    offset,
                )
            }
        }
    }
}

fn no_op(offset: usize) -> (Range<usize>, String) {
    (offset..offset, String::new())
}

fn active_column(row: &TableRow, offset: usize) -> Option<usize> {
    row.cells
        .iter()
        .position(|cell| cell.raw.contains(&offset) || cell.range.start == offset)
        .or_else(|| {
            row.cells
                .iter()
                .position(|cell| offset <= cell.range.start && offset < cell.raw.end)
        })
}

fn validate_cell_text(text: &str) -> Result<(), String> {
    if text.contains(['\r', '\n']) {
        return Err(tr!(
            "单元格不支持换行，请删除换行后重试",
            "Table cells do not support line breaks; remove the break and try again"
        )
        .into());
    }
    let mut backslashes = 0;
    for byte in text.bytes() {
        match byte {
            b'\\' => backslashes += 1,
            b'|' if backslashes % 2 == 0 => {
                return Err(tr!("单元格内的竖线需写成 \\|，否则会被当成列分隔符", "A vertical bar inside a cell must be written as \\|, otherwise it is treated as a column separator").into());
            }
            _ => backslashes = 0,
        }
    }
    Ok(())
}

/// Make typed or pasted cell input safe for one GFM row without changing its
/// visible text. Line breaks are flattened, and every unescaped pipe is
/// escaped so a keystroke cannot split the cell into a new column.
pub(crate) fn normalize_cell_input(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut backslashes = 0;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        let ch = if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            ' '
        } else if ch == '\n' {
            ' '
        } else {
            ch
        };
        match ch {
            '\\' => {
                result.push(ch);
                backslashes += 1;
            }
            '|' => {
                if backslashes % 2 == 0 {
                    result.push('\\');
                }
                result.push(ch);
                backslashes = 0;
            }
            _ => {
                result.push(ch);
                backslashes = 0;
            }
        }
    }
    result
}

fn eol_for_line(text: &str, line: &TableRow) -> String {
    if line.full_range.end > line.range.end {
        text[line.range.end..line.full_range.end].to_owned()
    } else if let Some(previous) = previous_line(text, line.full_range.start) {
        text[previous.content_end..previous.end].to_owned()
    } else {
        "\n".into()
    }
}

/// GFM pads short body rows with empty cells. The first edit of one of those
/// cells inserts only the missing delimiters and value, before the old EOL and
/// trailing whitespace. Return the value range within the inserted bytes so
/// Rich caret/IME positions stay inside the new cell.
pub(crate) fn fill_missing_cell(
    line: &str,
    column: usize,
    value: &str,
) -> (usize, String, Range<usize>) {
    let trimmed = line.trim_ascii_end();
    let at = trimmed.len();
    let cells = parse_cells(trimmed);
    let present = cells.len();
    debug_assert!(present <= column);
    let terminal_pipe = cells.last().is_some_and(|cell| cell.raw.end < at);
    let mut inserted = String::new();
    if !terminal_pipe {
        inserted.push_str(" |");
    }
    for _ in present..column {
        inserted.push_str("  |");
    }
    inserted.push(' ');
    let value_start = inserted.len();
    inserted.push_str(value);
    let value_end = inserted.len();
    inserted.push_str(" |");
    (at, inserted, value_start..value_end)
}

/// The first cell in an inserted row, after a possible leading EOL at EOF.
pub(crate) fn inserted_row_first_cell(inserted: &str) -> Option<usize> {
    let row = inserted
        .strip_prefix("\r\n")
        .or_else(|| inserted.strip_prefix('\n'))
        .unwrap_or(inserted);
    let leading_eol = inserted.len() - row.len();
    let row = row.lines().next()?;
    Some(leading_eol + parse_cells(row).first()?.range.start)
}

fn format_row(text: &str, template: &TableRow, values: &[String]) -> String {
    let line = &text[template.range.clone()];
    let first_start = template.cells.first().map_or(0, |cell| {
        cell.range.start.saturating_sub(template.range.start)
    });
    let last_end = template.cells.last().map_or(line.len(), |cell| {
        cell.range.end.saturating_sub(template.range.start)
    });
    let prefix = &line[..first_start];
    let suffix = &line[last_end.min(line.len())..];
    let cells = if values.is_empty() {
        String::new()
    } else {
        values.join(" | ")
    };
    format!("{prefix}{cells}{suffix}")
}

/// Rewrite only `table.range` while preserving each original row's EOL bytes.
fn rewrite_table_rows(
    text: &str,
    table: &TableLayout,
    mut rewrite: impl FnMut(&str, &TableRow, &[TableCell]) -> String,
    offset: usize,
) -> Result<(Range<usize>, String), String> {
    let mut result = String::with_capacity(table.range.len());
    for row in &table.rows {
        let line = &text[row.range.clone()];
        result.push_str(&rewrite(line, row, &row.cells));
        result.push_str(&text[row.range.end..row.full_range.end]);
    }
    if result == text[table.range.clone()] {
        Ok(no_op(offset))
    } else {
        Ok((table.range.clone(), result))
    }
}

fn insert_column_in_line(line: &str, row: &TableRow, cells: &[TableCell], column: usize) -> String {
    let value = if row.kind == RowKind::Delimiter {
        "---"
    } else {
        ""
    };
    let mut modified = line.to_owned();
    let insertion = format!("| {value} ");
    if let Some(next) = cells.get(column + 1) {
        let at = next.raw.start.saturating_sub(1) - row.range.start;
        modified.insert_str(at, &insertion);
    } else {
        // Insert before a trailing outer pipe so the new cell remains inside
        // the outer boundary. If outer pipes are omitted, append a delimiter and
        // the new cell at the trimmed line end.
        let trimmed_end = line.trim_ascii_end().len();
        let at = if line.as_bytes().get(trimmed_end.saturating_sub(1)) == Some(&b'|') {
            trimmed_end - 1
        } else {
            trimmed_end
        };
        modified.insert_str(at, &insertion);
    }
    modified
}

fn insert_column_before(line: &str, row: &TableRow, cells: &[TableCell], column: usize) -> String {
    let value = if row.kind == RowKind::Delimiter {
        "---"
    } else {
        ""
    };
    let mut modified = line.to_owned();
    if let Some(cell) = cells.get(column) {
        let at = cell.raw.start - row.range.start;
        if at == syntax_offset(line) {
            // Supply an outer pipe when the existing first cell has none.
            modified.insert_str(at, &format!("| {value} |"));
        } else {
            modified.insert_str(at, &format!(" {value} |"));
        }
    } else if let Some(last) = cells.last() {
        let at = last.raw.end - row.range.start;
        let outer = if line.as_bytes().get(at) == Some(&b'|') {
            ""
        } else {
            "|"
        };
        modified.insert_str(at, &format!("| {value} {outer}"));
    }
    modified
}

fn delete_column_from_line(
    line: &str,
    row: &TableRow,
    cells: &[TableCell],
    column: usize,
) -> String {
    let Some(_cell) = cells.get(column) else {
        return line.to_owned();
    };
    let (start, end) = if column == 0 {
        let Some(next) = cells.get(1) else {
            return line.to_owned();
        };
        (
            cells[0].range.start - row.range.start,
            next.range.start - row.range.start,
        )
    } else {
        (
            cells[column - 1].range.end - row.range.start,
            cells[column].range.end - row.range.start,
        )
    };
    let mut modified = line.to_owned();
    if start <= end && end <= modified.len() {
        modified.replace_range(start..end, "");
    } else {
        return line.to_owned();
    }
    modified
}

fn swap_cells_in_line(
    line: &str,
    row: &TableRow,
    cells: &[TableCell],
    a: usize,
    b: usize,
) -> String {
    if cells.get(a).is_none() || cells.get(b).is_none() {
        return line.to_owned();
    }
    let a_range = cells[a].range.start - row.range.start..cells[a].range.end - row.range.start;
    let b_range = cells[b].range.start - row.range.start..cells[b].range.end - row.range.start;
    let a_value = line[a_range.clone()].to_owned();
    let b_value = line[b_range.clone()].to_owned();
    let (first, second) = if a < b {
        (a_range, b_range)
    } else {
        (b_range, a_range)
    };
    let mut modified = String::with_capacity(line.len());
    modified.push_str(&line[..first.start]);
    modified.push_str(if a < b { &b_value } else { &a_value });
    modified.push_str(&line[first.end..second.start]);
    modified.push_str(if a < b { &a_value } else { &b_value });
    modified.push_str(&line[second.end..]);
    modified
}

fn move_row(
    text: &str,
    table: &TableLayout,
    active_row_index: usize,
    down: bool,
    offset: usize,
) -> Result<(Range<usize>, String), String> {
    let active = &table.rows[active_row_index];
    if active.kind != RowKind::Body {
        return Ok(no_op(offset));
    }
    let body_indexes: Vec<usize> = table
        .rows
        .iter()
        .enumerate()
        .filter_map(|(i, row)| (row.kind == RowKind::Body).then_some(i))
        .collect();
    let Some(body_position) = body_indexes.iter().position(|&i| i == active_row_index) else {
        return Ok(no_op(offset));
    };
    let other_position = if down {
        body_position + 1
    } else {
        body_position.checked_sub(1).unwrap_or(usize::MAX)
    };
    if other_position >= body_indexes.len() || other_position == usize::MAX {
        return Ok(no_op(offset));
    }
    let other_index = body_indexes[other_position];
    let (first_index, second_index) = if active_row_index < other_index {
        (active_row_index, other_index)
    } else {
        (other_index, active_row_index)
    };
    let first = &table.rows[first_index];
    let second = &table.rows[second_index];
    let separator = &text[first.range.end..second.range.start];
    let first_content = &text[first.range.clone()];
    let second_content = &text[second.range.clone()];
    Ok((
        first.range.start..second.range.end,
        format!("{second_content}{separator}{first_content}"),
    ))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn splice(text: &str, patch: (Range<usize>, String)) -> String {
        format!(
            "{}{}{}",
            &text[..patch.0.start],
            patch.1,
            &text[patch.0.end..]
        )
    }

    #[test]
    fn set_cell_is_exact_with_bom_escaped_pipes_crlf_and_suffix() {
        let text = "\u{feff}# 标题\r\n\r\n| Row | 中文 |\r\n| :--- | :---: |\r\n| 1 | 甲\\|乙  |\r\n\r\n[ref]: /链接  \r\n";
        let offset = text.find("甲").unwrap();
        let patch = apply(
            text,
            offset,
            TableOp::SetCell {
                row: 1,
                column: 1,
                text: "已改\\|中文".into(),
            },
        )
        .unwrap();
        assert_eq!(splice(text, patch), text.replace("甲\\|乙", "已改\\|中文"));
    }

    #[test]
    fn escaped_pipe_parsing_uses_backslash_parity() {
        let text = "| a\\|b | c |\n| --- | --- |\n| `x|y` | z |\n";
        let table = find_table(text, 2).unwrap();
        assert_eq!(table.columns, 2);
        assert_eq!(&text[table.rows[0].cells[0].range.clone()], "a\\|b");
        assert_eq!(&text[table.rows[0].cells[1].range.clone()], "c");
        assert_eq!(&text[table.rows[2].cells[0].range.clone()], "`x");
    }

    #[test]
    fn native_cell_input_escapes_unescaped_pipes_and_flattens_newlines() {
        assert_eq!(normalize_cell_input("a|b"), "a\\|b");
        assert_eq!(normalize_cell_input("a\\|b"), "a\\|b");
        assert_eq!(normalize_cell_input("a\\\\|b"), "a\\\\\\|b");
        assert_eq!(normalize_cell_input("第一行\r\n第二行"), "第一行 第二行");
    }

    #[test]
    fn set_cell_rejects_injection_and_preserves_surrounding_padding() {
        let text = "| A |  B  |\n| --- | --- |\n| 1 | 2 |\n";
        assert!(
            apply(
                text,
                0,
                TableOp::SetCell {
                    row: 0,
                    column: 1,
                    text: "x|y".into(),
                }
            )
            .is_err()
        );
        assert!(
            apply(
                text,
                0,
                TableOp::SetCell {
                    row: 0,
                    column: 1,
                    text: "x\ny".into(),
                }
            )
            .is_err()
        );
        let patch = apply(
            text,
            0,
            TableOp::SetCell {
                row: 0,
                column: 1,
                text: "Y".into(),
            },
        )
        .unwrap();
        assert_eq!(
            splice(text, patch),
            "| A |  Y  |\n| --- | --- |\n| 1 | 2 |\n"
        );
    }

    #[test]
    fn insert_and_delete_row_keep_crlf_and_other_tables() {
        let text = "before\r\n| A | B |\r\n| --- | --- |\r\n| 1 | 2 |\r\n| 3 | 4 |\r\nafter\r\n";
        let at = text.find("1 | 2").unwrap();
        let inserted = splice(text, apply(text, at, TableOp::InsertRow).unwrap());
        assert_eq!(
            inserted,
            "before\r\n| A | B |\r\n| --- | --- |\r\n| 1 | 2 |\r\n|  |  |\r\n| 3 | 4 |\r\nafter\r\n"
        );
        let delete_at = inserted.find("3 | 4").unwrap();
        let deleted = splice(
            &inserted,
            apply(&inserted, delete_at, TableOp::DeleteRow).unwrap(),
        );
        assert_eq!(
            deleted,
            "before\r\n| A | B |\r\n| --- | --- |\r\n| 1 | 2 |\r\n|  |  |\r\nafter\r\n"
        );
    }

    #[test]
    fn insert_column_updates_header_body_and_delimiter() {
        let text = "| A | B |\n| --- | :---: |\n| 1 | 2 |\n";
        let at = text.find('A').unwrap();
        let inserted = splice(text, apply(text, at, TableOp::InsertColumn).unwrap());
        assert_eq!(
            inserted,
            "| A |  | B |\n| --- | --- | :---: |\n| 1 |  | 2 |\n"
        );
        assert_eq!(find_table(&inserted, 0).unwrap().columns, 3);
    }

    #[test]
    fn delete_column_keeps_one_column_and_cannot_delete_last() {
        let text = "| A | B | C |\n| --- | --- | --- |\n| 1 | 2 | 3 |\n";
        let at = text.find('B').unwrap();
        let one = splice(text, apply(text, at, TableOp::DeleteColumn).unwrap());
        assert_eq!(one, "| A | C |\n| --- | --- |\n| 1 | 3 |\n");
        let at = one.find('A').unwrap();
        let again = splice(&one, apply(&one, at, TableOp::DeleteColumn).unwrap());
        assert_eq!(again, "| C |\n| --- |\n| 3 |\n");
        let at = again.find('C').unwrap();
        assert!(apply(&again, at, TableOp::DeleteColumn).is_err());
    }

    #[test]
    fn move_rows_preserves_each_line_ending_and_stops_at_edges() {
        let text = "| A |\n| --- |\n| 1 |\r\n| 2 |\n";
        let at = text.find('1').unwrap();
        let moved = splice(text, apply(text, at, TableOp::MoveRowDown).unwrap());
        assert_eq!(moved, "| A |\n| --- |\n| 2 |\r\n| 1 |\n");
        let at = moved.find("2 |").unwrap();
        assert_eq!(
            apply(&moved, at, TableOp::MoveRowUp).unwrap(),
            (at..at, String::new())
        );
    }

    #[test]
    fn move_columns_swaps_delimiter_and_all_rows() {
        let text = "| A | B | C |\n| :--- | :---: | ---: |\n| 1 | 2 | 3 |\n";
        let at = text.find('B').unwrap();
        let moved = splice(text, apply(text, at, TableOp::MoveColumnLeft).unwrap());
        assert_eq!(
            moved,
            "| B | A | C |\n| :---: | :--- | ---: |\n| 2 | 1 | 3 |\n"
        );
    }

    #[test]
    fn move_shortcuts_reserve_plain_alt_arrows_only() {
        assert_eq!(
            move_shortcut("up", false, true, false, false),
            Some(TableMove::RowUp)
        );
        assert_eq!(
            move_shortcut("down", false, true, false, false),
            Some(TableMove::RowDown)
        );
        assert_eq!(
            move_shortcut("left", false, true, false, false),
            Some(TableMove::ColumnLeft)
        );
        assert_eq!(
            move_shortcut("right", false, true, false, false),
            Some(TableMove::ColumnRight)
        );
        assert_eq!(TableMove::RowUp.operation(), TableOp::MoveRowUp);
        assert_eq!(TableMove::RowDown.operation(), TableOp::MoveRowDown);
        assert_eq!(TableMove::ColumnLeft.operation(), TableOp::MoveColumnLeft);
        assert_eq!(TableMove::ColumnRight.operation(), TableOp::MoveColumnRight);

        assert_eq!(move_shortcut("up", false, false, false, false), None);
        assert_eq!(move_shortcut("up", true, true, false, false), None);
        assert_eq!(move_shortcut("up", false, true, true, false), None);
        assert_eq!(move_shortcut("up", false, true, false, true), None);
        assert_eq!(move_shortcut("tab", false, true, false, false), None);
    }

    #[test]
    fn move_targets_follow_items_and_stop_at_table_edges() {
        assert_eq!(move_target((2, 1), TableMove::RowUp, 4, 3), Some((1, 1)));
        assert_eq!(move_target((1, 1), TableMove::RowDown, 4, 3), Some((2, 1)));
        assert_eq!(
            move_target((1, 1), TableMove::ColumnRight, 4, 3),
            Some((1, 2))
        );
        assert_eq!(
            move_target((3, 2), TableMove::ColumnLeft, 4, 3),
            Some((3, 1))
        );

        assert_eq!(move_target((0, 0), TableMove::RowDown, 4, 3), None);
        assert_eq!(move_target((1, 0), TableMove::RowUp, 4, 3), None);
        assert_eq!(move_target((3, 0), TableMove::RowDown, 4, 3), None);
        assert_eq!(move_target((2, 0), TableMove::ColumnLeft, 4, 3), None);
        assert_eq!(move_target((2, 2), TableMove::ColumnRight, 4, 3), None);
        assert_eq!(move_target((1, 1), TableMove::RowUp, 0, 0), None);
    }

    #[test]
    fn alignment_changes_only_active_delimiter_cell() {
        let text = "| A | B |\n| --- | --- |\n| 1 | 2 |\n";
        let at = text.find('2').unwrap();
        let centered = splice(text, apply(text, at, TableOp::AlignCenter).unwrap());
        assert_eq!(centered, "| A | B |\n| --- | :---: |\n| 1 | 2 |\n");
        assert_eq!(
            find_table(&centered, 0).unwrap().alignment(&centered, 1),
            Some(Alignment::Center)
        );
    }

    #[test]
    fn ignored_fenced_code_and_wrong_offset_are_errors() {
        let text = "```\n| A |\n| --- |\n```\n\n| C |\n| --- |\n| d |\n";
        let fenced = text.find('A').unwrap();
        assert!(find_table(text, fenced).is_err());
        let real = text.find('C').unwrap();
        assert_eq!(find_table(text, real).unwrap().columns, 1);
    }

    #[test]
    fn omitted_outer_pipes_bom_and_unicode_are_supported() {
        let text = "\u{feff}前言\nA | 中\n--- | ---\n甲 | 乙\n结束\n";
        let table = find_table(text, text.find('甲').unwrap()).unwrap();
        assert_eq!(table.columns, 2);
        let patch = apply(
            text,
            text.find('甲').unwrap(),
            TableOp::SetCell {
                row: 1,
                column: 0,
                text: "新".into(),
            },
        )
        .unwrap();
        assert_eq!(
            splice(text, patch),
            "\u{feff}前言\nA | 中\n--- | ---\n新 | 乙\n结束\n"
        );
    }

    #[test]
    fn blockquoted_table_is_parsed_and_edited_in_place() {
        let text = "> intro\n> | A | B |\n> | --- | --- |\n> | 1 | 2 |\noutro\n";
        let patch = apply(text, text.find('2').unwrap(), TableOp::AlignRight).unwrap();
        assert_eq!(
            splice(text, patch),
            "> intro\n> | A | B |\n> | --- | ---: |\n> | 1 | 2 |\noutro\n"
        );
    }

    #[test]
    fn atx_heading_with_a_pipe_ends_the_table_run_and_stays_byte_exact() {
        let text = concat!(
            "| A | B |\n",
            "|---|---|\n",
            "| one | two |\n",
            "# Keep | this heading\n",
            "\nAfter\n",
        );
        let table = find_table(text, text.find("one").unwrap()).unwrap();
        assert_eq!(
            &text[table.range.clone()],
            "| A | B |\n|---|---|\n| one | two |\n"
        );
        let patch = apply(text, text.find("one").unwrap(), TableOp::InsertColumnLeft).unwrap();
        assert_eq!(
            splice(text, patch),
            concat!(
                "|  | A | B |\n",
                "| --- |---|---|\n",
                "|  | one | two |\n",
                "# Keep | this heading\n",
                "\nAfter\n",
            )
        );
    }

    #[test]
    fn quoted_tab_indented_atx_stays_outside_an_exact_table_patch() {
        let text = concat!(
            "> | A | B |\n",
            "> |---|---|\n",
            "> | one | two |\n",
            "> \t# Keep | this heading\n",
            "\nAfter | title remains\n",
        );
        let table = find_table(text, text.find("one").unwrap()).unwrap();
        assert_eq!(
            &text[table.range.clone()],
            "> | A | B |\n> |---|---|\n> | one | two |\n"
        );
        let patch = apply(text, text.find("one").unwrap(), TableOp::InsertColumnLeft).unwrap();
        assert_eq!(
            splice(text, patch),
            concat!(
                "> |  | A | B |\n",
                "> | --- |---|---|\n",
                "> |  | one | two |\n",
                "> \t# Keep | this heading\n",
                "\nAfter | title remains\n",
            )
        );
    }

    #[test]
    fn atx_boundary_respects_bom_quote_indent_and_escaped_hashes() {
        assert!(is_atx_heading("# Keep |"));
        assert!(is_atx_heading("###### Keep |"));
        assert!(is_atx_heading("#\tKeep |"));
        assert!(is_atx_heading("   # Keep |"));
        assert!(is_atx_heading("\u{feff}  > ### Keep |"));
        assert!(is_atx_heading(">   ## Keep |"));
        assert!(is_atx_heading(">    ## Keep |"));
        assert!(is_atx_heading("> > ### Keep |"));
        assert!(is_atx_heading("> \t# Keep |"));
        assert!(is_atx_heading(">  \t# Keep |"));
        assert!(is_atx_heading("> >\t# Nested |"));
        assert!(!is_atx_heading(">   \t# Keep |"));
        assert!(!is_atx_heading("> \t\t# Keep |"));
        assert!(!is_atx_heading("> > \t# Nested |"));
        assert!(!is_atx_heading("\t# Keep |"));
        assert!(!is_atx_heading("  \t# Keep |"));
        assert!(!is_atx_heading("####### Keep |"));
        assert!(!is_atx_heading("#Keep |"));
        assert!(!is_atx_heading("    # Keep |"));
        assert!(!is_atx_heading(">     # Keep |"));
        assert!(!is_atx_heading("  >     ## Keep |"));
        assert!(!is_atx_heading("\\# Keep |"));
        assert!(!is_atx_heading("> \\# Keep |"));
        assert!(!is_atx_heading("| # Keep |"));

        let text = "\u{feff}> A | B\r\n> ---|---\r\n> one | two\r\n> # Keep | this heading\r\n";
        let table = find_table(text, text.find("one").unwrap()).unwrap();
        assert_eq!(
            &text[table.range.clone()],
            "\u{feff}> A | B\r\n> ---|---\r\n> one | two\r\n"
        );
        let patch = apply(text, text.find("one").unwrap(), TableOp::InsertColumnLeft).unwrap();
        assert_eq!(
            splice(text, patch),
            concat!(
                "\u{feff}> |  |A | B\r\n",
                "> | --- |---|---\r\n",
                "> |  |one | two\r\n",
                "> # Keep | this heading\r\n",
            )
        );
    }

    #[test]
    fn header_only_table_is_valid_and_can_accept_a_row() {
        let text = "before\n| A | B |\n| --- | --- |\nafter\n";
        let inserted = splice(
            text,
            apply(text, text.find('A').unwrap(), TableOp::InsertRow).unwrap(),
        );
        assert_eq!(
            inserted,
            "before\n| A | B |\n| --- | --- |\n|  |  |\nafter\n"
        );
    }

    #[test]
    fn deterministic_patch_fuzz_preserves_all_bytes_outside_patch() {
        let mut seed = 0x1234_5678_9abc_def0u64;
        let text = "\u{feff}head\r\n| alpha | b\\|eta | c |\r\n| :--- | ---: | :---: |\r\n| 一 | 二 | 三 |\r\n| x | y | z |\r\ntail  \r\n";
        let operations = || {
            vec![
                TableOp::InsertRow,
                TableOp::DeleteRow,
                TableOp::InsertColumn,
                TableOp::DeleteColumn,
                TableOp::MoveRowUp,
                TableOp::MoveRowDown,
                TableOp::MoveColumnLeft,
                TableOp::MoveColumnRight,
                TableOp::AlignLeft,
                TableOp::AlignCenter,
                TableOp::AlignRight,
                TableOp::SetCell {
                    row: 1,
                    column: 1,
                    text: "改".into(),
                },
            ]
        };
        for _ in 0..200 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let op = operations().remove((seed as usize) % 12);
            let at = text.find("二").unwrap();
            if let Ok((range, replacement)) = apply(text, at, op) {
                assert!(range.start <= range.end && range.end <= text.len());
                let result = splice(text, (range.clone(), replacement));
                assert!(result.starts_with("\u{feff}head\r\n"));
                assert!(result.ends_with("\r\ntail  \r\n"));
            }
        }
    }
    #[test]
    fn insert_after_last_column_and_delete_first_or_last_stay_valid() {
        let text = "| A | B |\n| :--- | ---: |\n| 1 | 2 |\n";
        let at = text.find('B').unwrap();
        let added = splice(text, apply(text, at, TableOp::InsertColumn).unwrap());
        assert_eq!(added, "| A | B |  |\n| :--- | ---: | --- |\n| 1 | 2 |  |\n");
        let table = find_table(&added, 0).unwrap();
        assert_eq!(table.columns, 3);

        let first = splice(
            &added,
            apply(&added, added.find('A').unwrap(), TableOp::DeleteColumn).unwrap(),
        );
        assert_eq!(first, "| B |  |\n| ---: | --- |\n| 2 |  |\n");
        let last_at = first.rfind("--- |").unwrap();
        let last = splice(
            &first,
            apply(&first, last_at, TableOp::DeleteColumn).unwrap(),
        );
        assert_eq!(last, "| B  |\n| ---: |\n| 2  |\n");
    }

    #[test]
    fn tilde_and_backtick_fences_are_both_ignored() {
        let text = "~~~md\n| no |\n| --- |\n~~~\n\n```md\n| no2 |\n| --- |\n```\n\n| yes |\n| --- |\n| x |\n";
        assert!(find_table(text, text.find("no").unwrap()).is_err());
        assert!(find_table(text, text.find("no2").unwrap()).is_err());
        assert_eq!(
            find_table(text, text.find("yes").unwrap()).unwrap().columns,
            1
        );
    }

    #[test]
    fn row_insert_uses_existing_mixed_eol_at_eof_without_adding_a_suffix_newline() {
        let text = "| A |\n| --- |\n| old |";
        let new = splice(
            text,
            apply(text, text.find("old").unwrap(), TableOp::InsertRow).unwrap(),
        );
        assert_eq!(new, "| A |\n| --- |\n| old |\n|  |");
    }

    #[test]
    fn selection_inside_second_table_resolves_that_table_only() {
        let text = "| one |\n| --- |\n| 1 |\n\npara\n\n| two |\n| --- |\n| 2 |\n";
        let first = find_table(text, text.find("one").unwrap()).unwrap();
        let second = find_table(text, text.find("two").unwrap()).unwrap();
        assert!(first.range.end < second.range.start);
        let patch = apply(
            text,
            text.find("2").unwrap(),
            TableOp::SetCell {
                row: 1,
                column: 0,
                text: "TWO".into(),
            },
        )
        .unwrap();
        assert_eq!(splice(text, patch), text.replace("| 2 |", "| TWO |"));
    }
    #[test]
    fn edits_at_the_end_of_a_multi_megabyte_document_remain_local_and_exact() {
        let filler = "plain paragraph text 12345\n".repeat(220_000);
        let text =
            format!("{filler}| A | B |\r\n| --- | --- |\r\n| old | keep |\r\n\r\nsuffix\r\n");
        assert!(text.len() > 5 * 1024 * 1024);
        let patch = apply(
            &text,
            text.find("old").unwrap(),
            TableOp::SetCell {
                row: 1,
                column: 0,
                text: "new".into(),
            },
        )
        .unwrap();
        let edited = splice(&text, patch);
        assert_eq!(&edited[..filler.len()], filler.as_str());
        assert!(edited.ends_with("| new | keep |\r\n\r\nsuffix\r\n"));
        assert!(edited.starts_with(filler.as_str()));
    }
    #[test]
    fn repeated_operations_converge_and_remain_parseable() {
        let mut document = "\u{feff}before\r\n| A | B | C |\r\n| :--- | :---: | ---: |\r\n| 1 | 2 | 3 |\r\n| 4 | 5 | 6 |\r\n\r\ntail\r\n".to_owned();
        let operations = [
            TableOp::InsertRow,
            TableOp::DeleteRow,
            TableOp::InsertColumn,
            TableOp::DeleteColumn,
            TableOp::MoveRowUp,
            TableOp::MoveRowDown,
            TableOp::MoveColumnLeft,
            TableOp::MoveColumnRight,
            TableOp::AlignLeft,
            TableOp::AlignCenter,
            TableOp::AlignRight,
        ];
        for (step, template) in (0..160).map(|i| (i, i % operations.len())) {
            let table = find_table(&document, document.find('|').unwrap()).unwrap();
            if table.rows.iter().any(|row| {
                row.cells
                    .iter()
                    .any(|cell| cell.range.start > cell.range.end)
            }) {
                panic!(
                    "invalid cells before step {step}: {:?}\n{}",
                    table.rows, document
                );
            }
            let data_row = table.data_row_count().saturating_sub(1).min(1);
            let cursor = table
                .source_row_for_data_row(data_row)
                .and_then(|row| row.cells.first())
                .map_or(0, |cell| cell.range.start);
            let op = match operations[template].clone() {
                TableOp::SetCell { .. } => unreachable!(),
                op => op,
            };
            if let Ok((range, replacement)) = apply(&document, cursor, op) {
                assert!(range.start <= range.end && range.end <= document.len());
                document = splice(&document, (range, replacement));
            }
            assert!(document.starts_with("\u{feff}before\r\n"));
            assert!(document.ends_with("\r\ntail\r\n"));
            let table = find_table(&document, document.find('|').unwrap()).unwrap();
            assert!(table.columns >= 1 && table.rows.len() >= 2);
            assert!(
                table
                    .rows
                    .iter()
                    .all(|row| row.full_range.start <= row.full_range.end),
                "iteration {step} produced a malformed layout"
            );
        }
    }
    #[test]
    fn insert_table_before_keeps_unpiped_rows_and_crlf() {
        let source = "A|B\r\n:---|---:\r\na\\|x|乙";
        let end = source.find('乙').unwrap();
        let row = apply(source, end, TableOp::InsertRowAbove).unwrap();
        assert_eq!(
            splice(source, row),
            "A|B\r\n:---|---:\r\n|  |  |\r\na\\|x|乙"
        );
        let duplicate = apply(source, end, TableOp::DuplicateRow).unwrap();
        assert_eq!(
            splice(source, duplicate),
            "A|B\r\n:---|---:\r\na\\|x|乙\r\na\\|x|乙"
        );
        let col = apply(source, 0, TableOp::InsertColumnLeft).unwrap();
        let result = splice(source, col);
        assert_eq!(result, "|  |A|B\r\n| --- |:---|---:\r\n|  |a\\|x|乙");
        assert_eq!(find_table(&result, 0).unwrap().columns, 3);
    }
}
