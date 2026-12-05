//! AccessKit projection for the custom native editor surface.
//!
//! The document remains authoritative in `Editor::doc`. This module only
//! materializes the source rows and table cells that the latest prepaint
//! actually exposed. Synthetic nodes are therefore bounded by the viewport,
//! inclusive of conservative byte and node caps for pathological inputs.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Range,
};

use gpui::{
    A11ySubtreeBuilder, Bounds, Pixels, Role,
    accesskit::{Node, NodeId, Rect, TextPosition, TextSelection},
};

use super::{Editor, LineDoc, Mode, PAD_Y, TableCellHit, ViewRow};

/// A viewport that renders more than this many source runs is reduced to the
/// first runs in painting order. The cap is deliberately far above a normal
/// desktop viewport while keeping platform accessibility trees bounded.
const MAX_TEXT_RUNS: usize = 512;
const MAX_TEXT_BYTES: usize = 64 * 1024;
const MAX_TABLE_CELLS: usize = 512;
const MAX_TABLE_BYTES: usize = 64 * 1024;

pub(super) fn role(editable: bool) -> Role {
    if editable {
        Role::MultilineTextInput
    } else {
        Role::Document
    }
}

fn editor_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Source => tr!("轻墨 Markdown 源码编辑器", "Inkling Markdown source editor"),
        Mode::Rich => tr!("轻墨 Markdown 编辑器", "Inkling Markdown editor"),
        Mode::Reading => tr!("轻墨 Markdown 阅读视图", "Inkling Markdown reading view"),
    }
}

fn editor_description(mode: Mode, editable: bool) -> &'static str {
    if !editable {
        tr!(
            "只读 Markdown 文档，仅提供屏幕上可见的内容",
            "Read-only Markdown document. Only on-screen content is exposed."
        )
    } else {
        match mode {
            Mode::Source => tr!(
                "可编辑的 Markdown 源码，仅提供屏幕上可见的行。",
                "Editable Markdown source. Only on-screen lines are exposed."
            ),
            Mode::Rich | Mode::Reading => tr!(
                "可编辑的 Markdown 文档，仅提供屏幕上可见的行。",
                "Editable Markdown document. Only on-screen lines are exposed."
            ),
        }
    }
}

pub(super) fn write_parent_info(mode: Mode, editable: bool, node: &mut Node) {
    node.set_label(editor_name(mode));
    node.set_description(editor_description(mode, editable));
    if !editable {
        node.set_read_only();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum NodeKey {
    SourceLine(usize),
    Table(usize),
    TableRow {
        block: usize,
        row: usize,
    },
    TableCell {
        block: usize,
        row: usize,
        column: usize,
    },
    TableCellText {
        block: usize,
        row: usize,
        column: usize,
    },
}

#[derive(Clone, Debug, PartialEq)]
struct TextRunSnapshot {
    key: NodeKey,
    value: String,
    character_lengths: Vec<u8>,
    source_range: Range<usize>,
    bounds: Option<Rect>,
}

impl TextRunSnapshot {
    fn new(key: NodeKey, value: String, source_range: Range<usize>, bounds: Option<Rect>) -> Self {
        let character_lengths = character_lengths(&value);
        Self {
            key,
            value,
            character_lengths,
            source_range,
            bounds,
        }
    }

    fn node(&self) -> Node {
        let mut node = Node::new(Role::TextRun);
        node.set_value(self.value.clone());
        node.set_character_lengths(self.character_lengths.clone());
        if let Some(bounds) = self.bounds {
            node.set_bounds(bounds);
        }
        node
    }
}

#[derive(Clone, Debug, PartialEq)]
struct TableCellSnapshot {
    key: NodeKey,
    text: TextRunSnapshot,
    row: usize,
    column: usize,
    bounds: Rect,
}

#[derive(Clone, Debug, PartialEq)]
struct TableRowSnapshot {
    key: NodeKey,
    row: usize,
    cells: Vec<TableCellSnapshot>,
    bounds: Option<Rect>,
}

#[derive(Clone, Debug, PartialEq)]
struct TableSnapshot {
    key: NodeKey,
    source_line: usize,
    row_count: usize,
    column_count: usize,
    rows: Vec<TableRowSnapshot>,
    bounds: Option<Rect>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
    Text(usize),
    Table(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SelectionPoint {
    key: NodeKey,
    character_index: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SelectionSnapshot {
    anchor: SelectionPoint,
    focus: SelectionPoint,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct A11ySnapshot {
    text_runs: Vec<TextRunSnapshot>,
    tables: Vec<TableSnapshot>,
    items: Vec<Item>,
    selection: Option<SelectionSnapshot>,
    truncated: bool,
}

fn ordered_items(text_runs: &[TextRunSnapshot], tables: &[TableSnapshot]) -> Vec<Item> {
    let mut items = Vec::with_capacity(text_runs.len() + tables.len());
    items.extend((0..text_runs.len()).map(Item::Text));
    items.extend((0..tables.len()).map(Item::Table));
    items.sort_by_key(|item| match *item {
        Item::Text(index) => match text_runs[index].key {
            NodeKey::SourceLine(line) => (line, 0usize),
            _ => (usize::MAX, 0usize),
        },
        Item::Table(index) => (tables[index].source_line, 1usize),
    });
    items
}

impl A11ySnapshot {
    pub(super) fn build(
        editor: &Editor,
        bounds: Bounds<Pixels>,
        rows: &[ViewRow],
        table_cells: &[TableCellHit],
        scale_factor: f32,
        editable: bool,
    ) -> Self {
        let scale = if scale_factor.is_finite() && scale_factor > 0. {
            scale_factor
        } else {
            1.
        };
        let mut text_runs = Vec::new();
        let mut text_bytes = 0usize;
        let mut truncated = false;
        let mut seen_lines = HashSet::new();

        for row in rows {
            if row.collapsed_surface || row.line >= editor.doc.line_count() {
                continue;
            }
            if !seen_lines.insert(row.line) {
                continue;
            }
            if text_runs.len() >= MAX_TEXT_RUNS {
                truncated = true;
                break;
            }

            let line = editor.doc.line(row.line);
            let shown_len = row.shown_len.min(line.len());
            let shown = &line[..shown_len];
            let remaining = MAX_TEXT_BYTES.saturating_sub(text_bytes);
            let (content, clipped) = take_visible_prefix(shown, remaining);
            if content.is_empty() && !shown.is_empty() {
                truncated = true;
                break;
            }

            let mut value = content.to_owned();
            let complete_visible_line = !clipped && shown_len == line.len();
            if complete_visible_line
                && row.line + 1 < editor.doc.line_count()
                && value.len() < MAX_TEXT_BYTES.saturating_sub(text_bytes)
            {
                value.push('\n');
            }
            text_bytes += value.len();
            truncated |= clipped || shown_len < line.len();

            let source_start = editor.doc.line_byte_start(row.line);
            let row_bounds = row_rect(editor, bounds, row, scale);
            text_runs.push(TextRunSnapshot::new(
                NodeKey::SourceLine(row.line),
                value,
                source_start..source_start + shown_len,
                Some(row_bounds),
            ));
        }

        let (tables, table_truncated) = build_tables(&editor.doc, table_cells, scale, |block| {
            editor
                .active_table
                .as_ref()
                .filter(|table| table.block_id == block)
                .map(|table| (table.table.row_count(), table.table.columns))
                .or_else(|| {
                    editor
                        .native_blocks
                        .table_for_block(block)
                        .map(|table| (table.row_count(), table.columns))
                })
        });
        truncated |= table_truncated;

        let items = ordered_items(&text_runs, &tables);

        let selection = if editable {
            let mut selectable = Vec::with_capacity(
                text_runs.len()
                    + tables
                        .iter()
                        .map(|table| table.rows.iter().map(|row| row.cells.len()).sum::<usize>())
                        .sum::<usize>(),
            );
            for run in &text_runs {
                selectable.push((run.key, run.value.as_str(), run.source_range.clone()));
            }
            for table in &tables {
                for row in &table.rows {
                    for cell in &row.cells {
                        selectable.push((
                            cell.text.key,
                            cell.text.value.as_str(),
                            cell.text.source_range.clone(),
                        ));
                    }
                }
            }
            let anchor_byte = editor.doc.byte_of(editor.anchor);
            let focus_byte = editor.doc.byte_of(editor.cursor);
            selection_for(&selectable, anchor_byte, focus_byte)
        } else {
            None
        };

        Self {
            text_runs,
            tables,
            items,
            selection,
            truncated,
        }
    }

    pub(super) fn write_synthetic_children(&self, builder: &mut A11ySubtreeBuilder) {
        let mut ids: HashMap<NodeKey, NodeId> = HashMap::new();
        let mut root_children = Vec::with_capacity(self.items.len());

        for item in &self.items {
            match *item {
                Item::Text(index) => {
                    let run = &self.text_runs[index];
                    let id = builder.synthetic_node_id(run.key);
                    ids.insert(run.key, id);
                    builder.push_child(id, run.node());
                    root_children.push(id);
                }
                Item::Table(index) => {
                    let table = &self.tables[index];
                    let table_id = builder.synthetic_node_id(table.key);
                    ids.insert(table.key, table_id);

                    let mut row_ids = Vec::with_capacity(table.rows.len());
                    let mut row_nodes = Vec::with_capacity(table.rows.len());
                    let mut cell_nodes = Vec::new();
                    let mut text_nodes = Vec::new();
                    for row in &table.rows {
                        let row_id = builder.synthetic_node_id(row.key);
                        ids.insert(row.key, row_id);
                        row_ids.push(row_id);

                        let mut cell_ids = Vec::with_capacity(row.cells.len());
                        for cell in &row.cells {
                            let cell_id = builder.synthetic_node_id(cell.key);
                            let text_id = builder.synthetic_node_id(cell.text.key);
                            ids.insert(cell.key, cell_id);
                            ids.insert(cell.text.key, text_id);
                            cell_ids.push(cell_id);

                            let mut text = cell.text.node();
                            text.set_bounds(cell.text.bounds.unwrap_or(cell.bounds));
                            text_nodes.push((text_id, text));

                            cell_nodes.push((cell_id, table_cell_node(cell, text_id)));
                        }

                        row_nodes.push((row_id, table_row_node(row, cell_ids)));
                    }

                    builder.push_child(table_id, table_node(table, row_ids));
                    for (id, node) in row_nodes {
                        builder.push_child(id, node);
                    }
                    for (id, node) in cell_nodes {
                        builder.push_child(id, node);
                    }
                    for (id, node) in text_nodes {
                        builder.push_child(id, node);
                    }
                    root_children.push(table_id);
                }
            }
        }

        apply_text_selection(builder.parent_node(), &ids, self.selection);
        if self.truncated {
            builder.parent_node().set_description(tr!(
                "仅提供屏幕上可见的内容，部分文本未包含在内",
                "Only on-screen content is exposed; some text was omitted."
            ));
        }

        // `push_child` registers every synthetic node as a child of the editor
        // while it is being materialized. Replace that flat list with the real
        // document order, including each table subtree.
        builder.parent_node().set_children(root_children);
    }
}

fn table_node(table: &TableSnapshot, row_ids: Vec<NodeId>) -> Node {
    let mut node = Node::new(Role::Table);
    node.set_row_count(table.row_count);
    node.set_column_count(table.column_count);
    if let Some(bounds) = table.bounds {
        node.set_bounds(bounds);
    }
    node.set_children(row_ids);
    node
}

fn table_row_node(row: &TableRowSnapshot, cell_ids: Vec<NodeId>) -> Node {
    let mut node = Node::new(Role::Row);
    node.set_row_index(row.row + 1);
    if let Some(bounds) = row.bounds {
        node.set_bounds(bounds);
    }
    node.set_children(cell_ids);
    node
}

fn table_cell_node(cell: &TableCellSnapshot, text_id: NodeId) -> Node {
    let role = if cell.row == 0 {
        Role::ColumnHeader
    } else {
        Role::Cell
    };
    let mut node = Node::new(role);
    node.set_label(trf!(
        "第 {row} 行，第 {column} 列",
        "Row {row}, column {column}",
        row = cell.row + 1,
        column = cell.column + 1
    ));
    node.set_row_index(cell.row + 1);
    node.set_column_index(cell.column + 1);
    node.set_bounds(cell.bounds);
    node.set_children([text_id]);
    node
}

fn build_tables(
    doc: &LineDoc,
    cells: &[TableCellHit],
    scale_factor: f32,
    dimensions: impl Fn(usize) -> Option<(usize, usize)>,
) -> (Vec<TableSnapshot>, bool) {
    let mut grouped: BTreeMap<usize, Vec<&TableCellHit>> = BTreeMap::new();
    for cell in cells {
        grouped.entry(cell.block_id).or_default().push(cell);
    }

    let mut table_count = 0usize;
    let mut table_bytes = 0usize;
    let mut truncated = false;
    let mut tables = Vec::with_capacity(grouped.len());

    for (block, mut block_cells) in grouped {
        if table_count >= MAX_TABLE_CELLS {
            truncated = true;
            break;
        }
        block_cells.sort_by_key(|cell| (cell.row, cell.column));

        let mut rows: BTreeMap<usize, Vec<TableCellSnapshot>> = BTreeMap::new();
        let mut seen = HashSet::new();
        let mut source_line = usize::MAX;
        for cell in block_cells {
            if !seen.insert((cell.row, cell.column)) {
                continue;
            }
            if table_count >= MAX_TABLE_CELLS {
                truncated = true;
                break;
            }
            let remaining = MAX_TABLE_BYTES.saturating_sub(table_bytes);
            let (value, clipped) = limited_text_between(doc, cell.cell_range.clone(), remaining);
            if value.is_empty() && cell.cell_range.start < cell.cell_range.end {
                truncated = true;
                break;
            }
            table_bytes += value.len();
            truncated |= clipped;

            let start = doc.pos_of_byte(cell.cell_range.start);
            source_line = source_line.min(start.line);
            let text_value = value.clone();
            let text = TextRunSnapshot::new(
                NodeKey::TableCellText {
                    block,
                    row: cell.row,
                    column: cell.column,
                },
                value,
                cell.cell_range.start
                    ..cell
                        .cell_range
                        .start
                        .saturating_add(text_value.len())
                        .min(cell.cell_range.end),
                Some(access_rect(cell.bounds, scale_factor)),
            );
            let cell_snapshot = TableCellSnapshot {
                key: NodeKey::TableCell {
                    block,
                    row: cell.row,
                    column: cell.column,
                },
                text,
                row: cell.row,
                column: cell.column,
                bounds: access_rect(cell.bounds, scale_factor),
            };
            rows.entry(cell.row).or_default().push(cell_snapshot);
            table_count += 1;
        }

        if rows.is_empty() {
            continue;
        }
        let visible_columns = rows
            .values()
            .flat_map(|cells| cells.iter().map(|cell| cell.column + 1))
            .max()
            .unwrap_or(1);
        let visible_rows = rows.keys().next_back().copied().unwrap_or(0) + 1;
        let (whole_rows, whole_columns) = dimensions(block).unwrap_or_default();
        let column_count = visible_columns.max(whole_columns);
        let row_count = visible_rows.max(whole_rows);
        let mut table_rows = Vec::with_capacity(rows.len());
        let mut table_bounds = None;
        for (row, cells) in rows {
            let row_bounds = cells.iter().fold(None, |bounds, cell| {
                Some(match bounds {
                    Some(bounds) => union_rect(bounds, cell.bounds),
                    None => cell.bounds,
                })
            });
            table_bounds = match (table_bounds, row_bounds) {
                (Some(bounds), Some(row_bounds)) => Some(union_rect(bounds, row_bounds)),
                (None, Some(row_bounds)) => Some(row_bounds),
                (bounds, None) => bounds,
            };
            table_rows.push(TableRowSnapshot {
                key: NodeKey::TableRow { block, row },
                row,
                cells,
                bounds: row_bounds,
            });
        }
        tables.push(TableSnapshot {
            key: NodeKey::Table(block),
            source_line: source_line.min(doc.line_count().saturating_sub(1)),
            row_count,
            column_count,
            rows: table_rows,
            bounds: table_bounds,
        });
    }

    tables.sort_by_key(|table| {
        let first = table
            .rows
            .first()
            .and_then(|row| row.cells.first())
            .map(|cell| cell.row);
        (table.source_line, first.unwrap_or(0))
    });
    (tables, truncated)
}

fn row_rect(editor: &Editor, bounds: Bounds<Pixels>, row: &ViewRow, scale_factor: f32) -> Rect {
    let (text_left, _) = editor.content_metrics(bounds);
    let left = text_left + row.inset - row.scroll_x(editor.scroll_x);
    let right = left + f32::from(row.width()).max(1.);
    let top = f32::from(bounds.top()) + PAD_Y + row.top;
    let bottom = top + row.height.max(1.);
    Rect {
        x0: f64::from(left * scale_factor),
        y0: f64::from(top * scale_factor),
        x1: f64::from(right * scale_factor),
        y1: f64::from(bottom * scale_factor),
    }
}

fn access_rect(bounds: Bounds<Pixels>, scale_factor: f32) -> Rect {
    Rect {
        x0: f64::from(f32::from(bounds.left()) * scale_factor),
        y0: f64::from(f32::from(bounds.top()) * scale_factor),
        x1: f64::from(f32::from(bounds.right()) * scale_factor),
        y1: f64::from(f32::from(bounds.bottom()) * scale_factor),
    }
}

fn union_rect(a: Rect, b: Rect) -> Rect {
    Rect {
        x0: a.x0.min(b.x0),
        y0: a.y0.min(b.y0),
        x1: a.x1.max(b.x1),
        y1: a.y1.max(b.y1),
    }
}

fn character_lengths(value: &str) -> Vec<u8> {
    value
        .chars()
        .map(|character| character.len_utf8() as u8)
        .collect()
}

fn take_visible_prefix(value: &str, max_bytes: usize) -> (&str, bool) {
    if value.len() <= max_bytes {
        return (value, false);
    }
    let mut end = max_bytes.min(value.len());
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    (&value[..end], true)
}

fn limited_text_between(doc: &LineDoc, range: Range<usize>, max_bytes: usize) -> (String, bool) {
    let start = doc.pos_of_byte(range.start);
    let end = doc.pos_of_byte(range.end);
    if start == end || max_bytes == 0 {
        return (String::new(), range.start < range.end && max_bytes == 0);
    }
    if start.line == end.line {
        let text = &doc.line(start.line)[start.col..end.col];
        let (prefix, clipped) = take_visible_prefix(text, max_bytes);
        return (prefix.to_owned(), clipped);
    }

    let mut out = String::new();
    let mut truncated = false;
    for line in start.line..=end.line {
        let text = doc.line(line);
        let slice = if line == start.line {
            &text[start.col..]
        } else if line == end.line {
            &text[..end.col]
        } else {
            text
        };
        let separator = usize::from(line < end.line);
        if out.len() + slice.len() + separator <= max_bytes {
            out.push_str(slice);
            if separator == 1 {
                out.push('\n');
            }
        } else {
            let remaining = max_bytes.saturating_sub(out.len());
            let (prefix, _) = take_visible_prefix(slice, remaining);
            out.push_str(prefix);
            truncated = true;
            break;
        }
    }
    let length = range.end.saturating_sub(range.start);
    let incomplete = out.len() < length;
    (out, truncated || incomplete)
}

/// Publish AccessKit text selection only when both endpoints refer to nodes
/// already present in this bounded subtree. A selection that extends outside
/// the virtualized window would otherwise reference a node absent from the
/// update, which AccessKit rejects as an invalid tree.
fn apply_text_selection(
    parent: &mut Node,
    ids: &HashMap<NodeKey, NodeId>,
    selection: Option<SelectionSnapshot>,
) {
    let Some(selection) = selection else {
        return;
    };
    let (Some(anchor), Some(focus)) = (
        ids.get(&selection.anchor.key),
        ids.get(&selection.focus.key),
    ) else {
        return;
    };
    parent.set_text_selection(TextSelection {
        anchor: TextPosition {
            node: *anchor,
            character_index: selection.anchor.character_index,
        },
        focus: TextPosition {
            node: *focus,
            character_index: selection.focus.character_index,
        },
    });
}

fn selection_for(
    selectable: &[(NodeKey, &str, Range<usize>)],
    anchor_byte: usize,
    focus_byte: usize,
) -> Option<SelectionSnapshot> {
    Some(SelectionSnapshot {
        anchor: selection_point(selectable, anchor_byte)?,
        focus: selection_point(selectable, focus_byte)?,
    })
}

fn selection_point(
    selectable: &[(NodeKey, &str, Range<usize>)],
    byte: usize,
) -> Option<SelectionPoint> {
    let (key, value, source_range) = selectable
        .iter()
        .find(|(_, _, source_range)| source_range.start <= byte && byte <= source_range.end)?;
    let local = byte.saturating_sub(source_range.start);
    if local > value.len() || !value.is_char_boundary(local) {
        return None;
    }
    Some(SelectionPoint {
        key: *key,
        character_index: value[..local].chars().count(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, px, size};

    fn text_key() -> NodeKey {
        NodeKey::SourceLine(1)
    }

    #[test]
    fn character_lengths_cover_every_utf8_byte_in_character_order() {
        let value = "a中e\u{301}🦀";
        let lengths = character_lengths(value);
        assert_eq!(lengths, vec![1, 3, 1, 2, 4]);
        assert_eq!(
            lengths.iter().map(|len| *len as usize).sum::<usize>(),
            value.len()
        );
    }

    #[test]
    fn visible_prefixes_stop_on_character_boundaries() {
        let (text, clipped) = take_visible_prefix("中a", 2);
        assert_eq!(text, "");
        assert!(clipped);
        let (text, clipped) = take_visible_prefix("中a", 3);
        assert_eq!(text, "中");
        assert!(clipped);
        let (text, clipped) = take_visible_prefix("中a", 4);
        assert_eq!(text, "中a");
        assert!(!clipped);
    }

    #[test]
    fn selection_preserves_reverse_direction_and_rejects_offscreen_ends() {
        let selectable = [
            (NodeKey::SourceLine(0), "abc", 0..3),
            (NodeKey::SourceLine(1), "中x", 4..7),
        ];
        let selection = selection_for(&selectable, 4, 2).unwrap();
        assert_eq!(
            selection.anchor,
            SelectionPoint {
                key: NodeKey::SourceLine(1),
                character_index: 0,
            }
        );
        assert_eq!(
            selection.focus,
            SelectionPoint {
                key: NodeKey::SourceLine(0),
                character_index: 2,
            }
        );
        assert!(selection_for(&selectable, 4, 99).is_none());

        // A caret at the visible end of a line points at its appended line
        // break, matching AccessKit's text-run contract.
        let line_end = [(NodeKey::SourceLine(0), "中a\n", 0..4)];
        let selection = selection_for(&line_end, 4, 0).unwrap();
        assert_eq!(selection.anchor.character_index, 2);
        assert_eq!(selection.focus.character_index, 0);
    }

    #[test]
    fn accesskit_selection_references_only_virtual_rows_in_the_update() {
        let first = TextRunSnapshot::new(NodeKey::SourceLine(4), "alpha\n".into(), 20..26, None);
        let second = TextRunSnapshot::new(NodeKey::SourceLine(5), "beta".into(), 26..30, None);
        let ids = HashMap::from([(first.key, NodeId(11)), (second.key, NodeId(12))]);
        let selection = SelectionSnapshot {
            anchor: SelectionPoint {
                key: second.key,
                character_index: 2,
            },
            focus: SelectionPoint {
                key: first.key,
                character_index: 3,
            },
        };

        let mut parent = Node::new(Role::MultilineTextInput);
        apply_text_selection(&mut parent, &ids, Some(selection));
        let text_selection = parent
            .text_selection()
            .expect("selection spans two visible virtual rows");
        assert_eq!(
            text_selection.anchor,
            TextPosition {
                node: NodeId(12),
                character_index: 2,
            }
        );
        assert_eq!(
            text_selection.focus,
            TextPosition {
                node: NodeId(11),
                character_index: 3,
            }
        );
        for (run, position) in [
            (&first, text_selection.focus),
            (&second, text_selection.anchor),
        ] {
            let node = run.node();
            assert_eq!(node.role(), Role::TextRun);
            assert_eq!(node.value(), Some(run.value.as_str()));
            assert!(
                position.character_index <= node.character_lengths().len(),
                "AccessKit UTF-8 character index must stay inside the visible run"
            );
        }

        // If either endpoint belongs to an unmaterialized row, omit the
        // selection instead of publishing a dangling AccessKit NodeId.
        let partial = HashMap::from([(first.key, NodeId(11))]);
        let mut parent = Node::new(Role::MultilineTextInput);
        apply_text_selection(&mut parent, &partial, Some(selection));
        assert!(parent.text_selection().is_none());
    }

    #[test]
    fn synthetic_items_follow_visible_document_order() {
        let run = |line, value: &str| {
            TextRunSnapshot::new(
                NodeKey::SourceLine(line),
                value.into(),
                0..value.len(),
                None,
            )
        };
        let table = TableSnapshot {
            key: NodeKey::Table(9),
            source_line: 2,
            row_count: 1,
            column_count: 1,
            rows: Vec::new(),
            bounds: None,
        };
        let items = ordered_items(&[run(3, "later"), run(1, "earlier")], &[table]);
        assert_eq!(items, vec![Item::Text(1), Item::Table(0), Item::Text(0)]);
    }

    #[test]
    fn text_runs_expose_safe_utf8_metadata_and_bounds() {
        let bounds = Rect {
            x0: 0.,
            y0: 10.,
            x1: 120.,
            y1: 28.,
        };
        let run = TextRunSnapshot::new(text_key(), "中a\n".into(), 5..8, Some(bounds));
        let node = run.node();
        assert_eq!(node.role(), Role::TextRun);
        assert_eq!(node.value(), Some("中a\n"));
        assert_eq!(node.character_lengths(), &[3, 1, 1]);
        assert_eq!(node.bounds(), Some(bounds));
    }

    #[test]
    fn grid_nodes_use_table_row_and_cell_roles() {
        let bounds = Rect {
            x0: 0.,
            y0: 0.,
            x1: 80.,
            y1: 20.,
        };
        let text = TextRunSnapshot::new(
            NodeKey::TableCellText {
                block: 7,
                row: 2,
                column: 1,
            },
            "value".into(),
            Range { start: 0, end: 5 },
            Some(bounds),
        );
        let cell = TableCellSnapshot {
            key: NodeKey::TableCell {
                block: 7,
                row: 2,
                column: 1,
            },
            text,
            row: 2,
            column: 1,
            bounds,
        };
        let row = TableRowSnapshot {
            key: NodeKey::TableRow { block: 7, row: 2 },
            row: 2,
            cells: vec![cell.clone()],
            bounds: Some(bounds),
        };
        let table = TableSnapshot {
            key: NodeKey::Table(7),
            source_line: 3,
            row_count: 4,
            column_count: 3,
            rows: vec![row],
            bounds: Some(bounds),
        };

        let cell_node = table_cell_node(&table.rows[0].cells[0], NodeId(99));
        assert_eq!(cell_node.role(), Role::Cell);
        assert_eq!(cell_node.row_index(), Some(3));
        assert_eq!(cell_node.column_index(), Some(2));
        assert_eq!(cell_node.children(), &[NodeId(99)]);

        let row_node = table_row_node(&table.rows[0], vec![NodeId(98)]);
        assert_eq!(row_node.role(), Role::Row);
        assert_eq!(row_node.row_index(), Some(3));
        assert_eq!(row_node.children(), &[NodeId(98)]);

        let table_node = table_node(&table, vec![NodeId(97)]);
        assert_eq!(table_node.role(), Role::Table);
        assert_eq!(table_node.row_count(), Some(4));
        assert_eq!(table_node.column_count(), Some(3));
        assert_eq!(table_node.children(), &[NodeId(97)]);

        let mut header = cell.clone();
        header.row = 0;
        header.key = NodeKey::TableCell {
            block: 7,
            row: 0,
            column: 1,
        };
        assert_eq!(
            table_cell_node(&header, NodeId(96)).role(),
            Role::ColumnHeader
        );
    }

    #[test]
    fn parent_roles_expose_editable_and_read_only_semantics() {
        assert_eq!(role(true), Role::MultilineTextInput);
        assert_eq!(role(false), Role::Document);

        let mut editable = Node::new(role(true));
        write_parent_info(Mode::Source, true, &mut editable);
        assert_eq!(editable.label(), Some("轻墨 Markdown 源码编辑器"));
        assert!(!editable.is_read_only());

        let mut reading = Node::new(role(false));
        write_parent_info(Mode::Reading, false, &mut reading);
        assert_eq!(reading.label(), Some("轻墨 Markdown 阅读视图"));
        assert!(reading.is_read_only());
    }

    #[test]
    fn table_builder_orders_visible_cells_and_limits_text() {
        let doc = LineDoc::new("| B | A |\n| - | - |\n| D | C |");
        let b = doc.text().find('B').unwrap();
        let a = doc.text().find('A').unwrap();
        let d = doc.text().find('D').unwrap();
        let c = doc.text().find('C').unwrap();
        let bounds = |y| Bounds::new(point(px(0.), px(y)), size(px(40.), px(20.)));
        let hit = |row, column, byte| TableCellHit {
            block_id: 4,
            row,
            column,
            cell_range: byte..byte + 1,
            bounds: bounds(row as f32 * 20.),
            text_origin: point(px(0.), px(0.)),
            shaped: Default::default(),
            inline_math: None,
            wrap: None,
            alignment: crate::editor::native_blocks::CellAlignment::Left,
            text_width: px(100.),
            text_line_height: 20.,
            projection: None,
            shown_len: 1,
        };
        let cells = vec![hit(1, 1, c), hit(0, 1, a), hit(1, 0, d), hit(0, 0, b)];
        let (tables, truncated) = build_tables(&doc, &cells, 2., |_| Some((7, 3)));
        assert!(!truncated);
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].row_count, 7);
        assert_eq!(tables[0].column_count, 3);
        assert_eq!(
            tables[0]
                .rows
                .iter()
                .flat_map(|row| row.cells.iter().map(|cell| cell.text.value.as_str()))
                .collect::<Vec<_>>(),
            ["B", "A", "D", "C"]
        );
        assert_eq!(tables[0].bounds.unwrap().x1, 80.);
    }
}
