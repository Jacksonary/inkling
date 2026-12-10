//! AccessKit projection for the custom native editor surface.
//!
//! The document remains authoritative in `Editor::doc`. This module only
//! materializes the source rows, table cells, and the link/image/task
//! semantics that the latest prepaint actually exposed. Synthetic nodes are
//! therefore bounded by the viewport, inclusive of conservative byte and node
//! caps for pathological inputs. Text editing actions are translated back into
//! the editor's shared transaction and selection methods.

use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
    ops::Range,
    rc::Rc,
};

use gpui::{
    A11ySubtreeBuilder, Bounds, Context, Entity, Pixels, Role, Window,
    accesskit::{Action, ActionData, Node, NodeId, Rect, TextPosition, TextSelection, Toggled},
    point, px, size,
};

use super::{
    Changed, EditKind, Editor, LineDoc, LinkKind, MarkdownTarget, Mode, PAD_Y, TableCellHit,
    ViewRow, markdown_targets, native_blocks,
};

/// A viewport that renders more than this many source runs is reduced to the
/// first runs in painting order. The cap is deliberately far above a normal
/// desktop viewport while keeping platform accessibility trees bounded.
const MAX_TEXT_RUNS: usize = 512;
const MAX_TEXT_BYTES: usize = 64 * 1024;
const MAX_TABLE_CELLS: usize = 512;
const MAX_TABLE_BYTES: usize = 64 * 1024;
/// Semantic link, image and task nodes are bounded independently of the raw
/// text budget so a pathological line cannot flood the platform tree.
const MAX_SEMANTIC_NODES: usize = 256;
/// Selection text is echoed through `state_description`; keep it short because
/// some platforms re-announce that property on every selection change.
const MAX_SELECTION_DESCRIPTION_BYTES: usize = 512;
/// Smallest edge of a semantic node's bounds. A collapsed preview can paint a
/// placeholder that is only a few pixels wide before media decodes; the node
/// must still cover a usable pointer/assistive-technology target.
const MIN_SEMANTIC_HIT: f32 = 24.;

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

fn editor_description(mode: Mode) -> &'static str {
    match mode {
        Mode::Source => tr!(
            "可编辑的 Markdown 源码；编辑表面暴露源 Markdown 标记（如 #、*、-、>），仅提供屏幕上可见的行。",
            "Editable Markdown source. The editing surface exposes raw Markdown markers (such as #, *, -, >); only on-screen lines are exposed."
        ),
        Mode::Rich => tr!(
            "可编辑的 Markdown 编辑表面；读屏值使用源 Markdown（含 #、*、-、> 等标记），仅提供屏幕上可见的行。",
            "Editable Markdown editing surface. The screen-reader value uses raw Markdown (including #, *, -, > markers); only on-screen lines are exposed."
        ),
        Mode::Reading => tr!(
            "只读 Markdown 阅读视图；此编辑表面显示源 Markdown（含 #、*、-、> 等标记），不是渲染后的排版，仅提供屏幕上可见的行；渲染后的阅读内容由 Reader 视图呈现。",
            "Read-only Markdown reading view. This editor surface shows raw Markdown (including #, *, -, > markers), not rendered layout; only on-screen lines are exposed. Rendered reading content is provided by the separate Reader view."
        ),
    }
}

pub(super) fn write_parent_info(mode: Mode, editable: bool, node: &mut Node) {
    node.set_label(editor_name(mode));
    node.set_description(editor_description(mode));
    if !editable {
        node.set_read_only();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum NodeKey {
    SourceLine(usize),
    Link {
        line: usize,
        start: usize,
    },
    Image {
        line: usize,
        start: usize,
    },
    Task {
        line: usize,
    },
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

    /// Materialize the node with the editing action advertised by the
    /// surrounding editor. Keeping this next to [`Self::node`] ensures the
    /// synthetic tree and the tests exercise the same action wiring.
    fn accessibility_node(&self, editable: bool) -> Node {
        let mut node = self.node();
        if editable {
            node.add_action(Action::SetTextSelection);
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

/// A human-readable link/image projection of one Markdown occurrence. The raw
/// `[label](target)` / `![alt](target)` source remains in the text run, but this
/// node gives screen readers a role, a label and an activatable destination
/// instead of Markdown punctuation.
#[derive(Clone, Debug, PartialEq)]
struct LinkSnapshot {
    key: NodeKey,
    line: usize,
    label: String,
    target: MarkdownTarget,
    bounds: Option<Rect>,
}

#[derive(Clone, Debug, PartialEq)]
struct ImageSnapshot {
    key: NodeKey,
    line: usize,
    label: String,
    target: MarkdownTarget,
    bounds: Option<Rect>,
}

#[derive(Clone, Debug, PartialEq)]
struct TaskSnapshot {
    key: NodeKey,
    line: usize,
    checked: bool,
    label: String,
    bounds: Option<Rect>,
}

#[derive(Clone, Debug, PartialEq)]
enum SemanticSnapshot {
    Link(LinkSnapshot),
    Image(ImageSnapshot),
    Task(TaskSnapshot),
}

impl SemanticSnapshot {
    fn key(&self) -> NodeKey {
        match self {
            Self::Link(link) => link.key,
            Self::Image(image) => image.key,
            Self::Task(task) => task.key,
        }
    }

    fn source_line(&self) -> usize {
        match self {
            Self::Link(link) => link.line,
            Self::Image(image) => image.line,
            Self::Task(task) => task.line,
        }
    }

    fn node(&self, editable: bool) -> Node {
        match self {
            Self::Link(link) => link_node(link),
            Self::Image(image) => image_node(image),
            Self::Task(task) => task_node(task, editable),
        }
    }
}

fn link_node(link: &LinkSnapshot) -> Node {
    let mut node = Node::new(Role::Link);
    node.set_label(link.label.clone());
    node.set_description(link.target.target.clone());
    node.set_url(link.target.target.clone());
    if let Some(bounds) = link.bounds {
        node.set_bounds(bounds);
    }
    node.add_action(Action::Click);
    node
}

fn image_node(image: &ImageSnapshot) -> Node {
    let mut node = Node::new(Role::Image);
    node.set_label(image.label.clone());
    node.set_description(image.target.target.clone());
    if let Some(bounds) = image.bounds {
        node.set_bounds(bounds);
    }
    node.add_action(Action::Click);
    node
}

fn task_node(task: &TaskSnapshot, editable: bool) -> Node {
    let mut node = Node::new(Role::CheckBox);
    node.set_label(task.label.clone());
    node.set_toggled(Toggled::from(task.checked));
    if let Some(bounds) = task.bounds {
        node.set_bounds(bounds);
    }
    // Reading is read-only: the click handler refuses the toggle, so do not
    // advertise an action that cannot run.
    if editable {
        node.add_action(Action::Click);
    }
    node
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
    Text(usize),
    Table(usize),
    Semantic(usize),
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
    semantics: Vec<SemanticSnapshot>,
    items: Vec<Item>,
    selection: Option<SelectionSnapshot>,
    /// Visible source text published as the editor node's AccessKit `value`.
    value: String,
    /// Exact selection text, published as a short state description. This is
    /// separate from `value` so the input keeps a stable document value.
    selected_text: Option<String>,
    /// Whether `value` is the complete document rather than a viewport slice.
    /// `SetValue` is only advertised in that case: blindly replacing the whole
    /// document from a virtualized value would delete hidden rows.
    value_covers_document: bool,
    editable: bool,
    /// Whether visible source text was omitted from `value` or the text runs
    /// (viewport clipping, byte caps, or the text-run cap). This is the only
    /// condition that may claim omitted text and disable `SetValue`.
    text_truncated: bool,
    /// Whether the semantic link/image/task cap omitted nodes while their raw
    /// source text may still be fully present. This must not be reported as
    /// omitted text and must not disable `SetValue`.
    nodes_truncated: bool,
    /// Whether at least one visible row paints a collapsed table/image/math/
    /// metadata surface instead of its source text. Such rows contribute no
    /// text run, so `value` is incomplete even though no text was clipped. This
    /// is distinct from `text_truncated` (byte/row caps) and `nodes_truncated`
    /// (semantic node caps) and must be disclosed on its own; tables and images
    /// are still reachable through their separate synthetic nodes.
    collapsed_surface_omitted: bool,
    /// Synthetic node ids recorded while the tree is materialized. Paint needs
    /// the same ids to register AccessKit action listeners, and deriving them
    /// from `NodeKey` here avoids duplicating GPUI's hashing scheme.
    resolved_ids: RefCell<HashMap<NodeKey, NodeId>>,
}

fn ordered_items(
    text_runs: &[TextRunSnapshot],
    tables: &[TableSnapshot],
    semantics: &[SemanticSnapshot],
) -> Vec<Item> {
    let mut items = Vec::with_capacity(text_runs.len() + tables.len() + semantics.len());
    items.extend((0..text_runs.len()).map(Item::Text));
    items.extend((0..tables.len()).map(Item::Table));
    items.extend((0..semantics.len()).map(Item::Semantic));
    items.sort_by_key(|item| match *item {
        Item::Text(index) => match text_runs[index].key {
            NodeKey::SourceLine(line) => (line, 0usize),
            _ => (usize::MAX, 0usize),
        },
        Item::Table(index) => (tables[index].source_line, 1usize),
        Item::Semantic(index) => (semantics[index].source_line(), 2usize),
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
        let mut semantics = Vec::new();
        let mut text_truncated = false;
        let mut nodes_truncated = false;
        let mut collapsed_surface_omitted = false;
        let mut seen_lines = HashSet::new();

        for row in rows {
            if row.line >= editor.doc.line_count() {
                continue;
            }
            if !seen_lines.insert(row.line) {
                continue;
            }
            // Links, images and task checkboxes are projected from the same
            // visible source line even when the line paints a collapsed media
            // or table surface instead of a text run.
            collect_semantics(
                editor,
                bounds,
                row,
                scale,
                &mut semantics,
                &mut nodes_truncated,
            );
            if row.collapsed_surface {
                // The surface replaces its source line in `value`; keep this
                // separate from text clipping so the description can say what
                // kind of content is missing.
                collapsed_surface_omitted = true;
                continue;
            }
            if text_runs.len() >= MAX_TEXT_RUNS {
                text_truncated = true;
                break;
            }

            let line = editor.doc.line(row.line);
            let shown_len = row.shown_len.min(line.len());
            let shown = &line[..shown_len];
            let remaining = MAX_TEXT_BYTES.saturating_sub(text_bytes);
            let (content, clipped) = take_visible_prefix(shown, remaining);
            if content.is_empty() && !shown.is_empty() {
                text_truncated = true;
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
            text_truncated |= clipped || shown_len < line.len();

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
                .native_blocks
                .table_for_block(block)
                .map(|table| (table.row_count(), table.columns))
        });
        text_truncated |= table_truncated;

        let items = ordered_items(&text_runs, &tables, &semantics);
        let value = visible_text_value(&text_runs);
        // `text_truncated` also covers byte-capped runs whose text value is
        // only a prefix, so it must gate whole-document replacement as well.
        // The semantic-node cap alone does not: the raw source text is still
        // complete, and dropping `SetValue` for it would be a false negative.
        let value_covers_document =
            !text_truncated && text_runs_cover_document(&text_runs, editor.doc.total_bytes());
        let selected_text = editable
            .then(|| {
                let range = editor.active_source_range();
                (!range.is_empty())
                    .then(|| limited_text_between(&editor.doc, range, MAX_TEXT_BYTES).0)
            })
            .flatten();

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
            semantics,
            items,
            selection,
            value,
            selected_text,
            value_covers_document,
            editable,
            text_truncated,
            nodes_truncated,
            collapsed_surface_omitted,
            resolved_ids: RefCell::new(HashMap::new()),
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
                    builder.push_child(id, run.accessibility_node(self.editable));
                    root_children.push(id);
                }
                Item::Semantic(index) => {
                    let semantic = &self.semantics[index];
                    let id = builder.synthetic_node_id(semantic.key());
                    ids.insert(semantic.key(), id);
                    builder.push_child(id, semantic.node(self.editable));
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

                            let mut text = cell.text.accessibility_node(self.editable);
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

        self.write_parent_text(builder.parent_node());
        apply_text_selection(builder.parent_node(), &ids, self.selection);
        // Append the omission notice to the mode description written by
        // `write_parent_info` instead of replacing it. Otherwise a truncated
        // editor would stop disclosing that its value uses raw Markdown.
        let base_description = builder.parent_node().description().map(str::to_owned);
        if let Some(description) = self.composed_description(base_description.as_deref()) {
            builder.parent_node().set_description(description);
        }

        // `push_child` registers every synthetic node as a child of the editor
        // while it is being materialized. Replace that flat list with the real
        // document order, including each table subtree.
        builder.parent_node().set_children(root_children);
        *self.resolved_ids.borrow_mut() = ids;
    }

    /// Publish the editor node's text value and editing capabilities. Only the
    /// on-screen portion is exposed, matching the bounded synthetic children.
    fn write_parent_text(&self, parent: &mut Node) {
        parent.set_value(self.value.clone());
        if let Some(selected) = self.selected_text.as_deref()
            && !selected.is_empty()
        {
            let (description, _) = take_visible_prefix(selected, MAX_SELECTION_DESCRIPTION_BYTES);
            parent.set_state_description(description.to_owned());
        }
        if self.editable {
            parent.add_action(Action::SetTextSelection);
            parent.add_action(Action::ReplaceSelectedText);
            if self.value_covers_document {
                parent.add_action(Action::SetValue);
            }
        }
    }

    /// Describe only what was actually left out. Hitting the semantic-node cap
    /// omits link/image/task nodes but not their raw source text, so it must
    /// not claim that text is missing. Collapsed surfaces are reported on their
    /// own because the omitted Markdown is intentionally replaced by a surface,
    /// not dropped by a viewport or byte cap.
    fn truncation_description(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.text_truncated {
            parts.push(tr!(
                "仅提供屏幕上可见的内容，部分文本未包含在内",
                "Only on-screen content is exposed; some text was omitted."
            ));
        }
        if self.collapsed_surface_omitted {
            parts.push(tr!(
                "被折叠显示的表格、图片、公式或元数据源码未包含在文本值中，表格和图片另以独立节点提供",
                "Source for collapsed table, image, math, or metadata displays is not included in the text value; tables and images are provided as separate nodes."
            ));
        }
        if self.nodes_truncated {
            parts.push(tr!(
                "仅提供屏幕上可见的内容，部分链接、图片或任务未包含在内",
                "Only on-screen content is exposed; some links, images, or tasks were omitted."
            ));
        }
        if parts.is_empty() {
            None
        } else {
            let separator = match crate::i18n::lang() {
                crate::i18n::Lang::ZhHans => "；",
                crate::i18n::Lang::En => " ",
            };
            Some(parts.join(separator))
        }
    }

    /// Compose the omission notice with the caller's base description (the mode
    /// description from [`write_parent_info`]). Returning `None` means the base
    /// description must be left untouched.
    fn composed_description(&self, base: Option<&str>) -> Option<String> {
        let notice = self.truncation_description()?;
        Some(match base.filter(|base| !base.is_empty()) {
            Some(base) => format!("{base} {notice}"),
            None => notice,
        })
    }
}

/// Concatenate the visible runs exactly as they paint. A clipped run may not
/// end in a newline even though it is followed by another visible row, so add
/// the separator the row would have contributed before virtualization clipped
/// it.
fn visible_text_value(runs: &[TextRunSnapshot]) -> String {
    let mut value = String::new();
    for (index, run) in runs.iter().enumerate() {
        value.push_str(&run.value);
        if index + 1 < runs.len() && !run.value.ends_with('\n') {
            value.push('\n');
        }
    }
    value
}

/// Whether the visible runs are the entire document with no gaps. Line source
/// ranges exclude their trailing newline, so allow exactly one separator byte
/// between adjacent runs. A collapsed surface or an offscreen line leaves a
/// larger gap and disables whole-document replacement.
fn text_runs_cover_document(runs: &[TextRunSnapshot], total_bytes: usize) -> bool {
    let mut expected = 0usize;
    for run in runs {
        if run.source_range.start != expected {
            return false;
        }
        expected = run.source_range.end + usize::from(run.source_range.end < total_bytes);
    }
    expected == total_bytes
}

/// Link/image targets that the native Rich surface actually treats as
/// interactive. Reuse the pointer/navigation classifier so screen readers never
/// announce a link from a fenced block, inline code, a multi-line literal, or a
/// surface that has previews disabled. Targets must also fit inside the
/// visible prefix of the row.
fn a11y_targets_on_line(editor: &Editor, line: usize, shown_len: usize) -> Vec<MarkdownTarget> {
    editor
        .native_targets_on_line(line)
        .into_iter()
        .filter(|target| target.range.end <= shown_len)
        .collect()
}

/// Project `![[path|width]]` image embeds as image targets. `markdown_targets`
/// labels them as wiki links because they share the `[[...]]` syntax, but the
/// native surface renders them as a standalone image block.
fn wiki_image_targets(line: &str, shown_len: usize) -> Vec<MarkdownTarget> {
    markdown_targets(line)
        .into_iter()
        .filter(|target| target.range.end <= shown_len)
        .filter_map(|target| {
            let raw = line.get(target.range.clone())?;
            let rest = raw.strip_prefix("![[")?;
            let destination = rest
                .split('|')
                .next()
                .unwrap_or("")
                .split("]]")
                .next()
                .unwrap_or("")
                .trim();
            if destination.is_empty() {
                return None;
            }
            Some(MarkdownTarget {
                target: destination.to_owned(),
                kind: LinkKind::Image,
                range: target.range,
            })
        })
        .collect()
}

/// Keep the first occurrence of each `(range, kind)` pair. The native target
/// classifier and the prose-link projection can describe the same link.
fn dedup_targets(targets: &mut Vec<MarkdownTarget>) {
    let mut seen: Vec<(Range<usize>, LinkKind)> = Vec::with_capacity(targets.len());
    targets.retain(|target| {
        let key = (target.range.clone(), target.kind);
        if seen.contains(&key) {
            false
        } else {
            seen.push(key);
            true
        }
    });
}

fn collect_semantics(
    editor: &Editor,
    bounds: Bounds<Pixels>,
    row: &ViewRow,
    scale_factor: f32,
    semantics: &mut Vec<SemanticSnapshot>,
    nodes_truncated: &mut bool,
) {
    let line_number = row.line;
    let line = editor.doc.line(line_number);

    if let Some(checkbox) = row.task_checkbox.as_ref() {
        if semantics.len() >= MAX_SEMANTIC_NODES {
            *nodes_truncated = true;
        } else {
            semantics.push(SemanticSnapshot::Task(TaskSnapshot {
                key: NodeKey::Task { line: line_number },
                line: line_number,
                checked: checkbox.checked,
                label: task_label(line, checkbox.body_start),
                bounds: Some(access_rect(checkbox.bounds, scale_factor)),
            }));
        }
    }

    // A collapsed media surface reports `shown_len == 0`, but its source line
    // still describes the image the surface renders, so scan the full line.
    let shown_len = if row.collapsed_surface {
        line.len()
    } else {
        row.shown_len.min(line.len())
    };
    let mut targets = a11y_targets_on_line(editor, line_number, shown_len);
    if row.collapsed_surface {
        // The pointer surface paints a collapsed block as a single object and
        // never builds link controls from its source line. Keep only the image
        // that the surface itself renders; metadata, display math and table
        // cells must not project fake links here.
        let visual = editor
            .native_blocks
            .visual_for_line(&editor.blocks, line_number)
            .map(|visual| visual.kind);
        if visual == Some(native_blocks::VisualKind::Image) {
            targets.retain(|target| target.kind == LinkKind::Image);
            // `![[path]]` is an image block, not a wiki link, so the inline
            // parser never surfaces it as a link target.
            targets.extend(wiki_image_targets(line, shown_len));
        } else {
            targets.clear();
        }
    } else {
        // Reuse the wiki/tag/bare-URL links the render pass already computed
        // for the pointer surface.
        targets.extend(
            row.prose_links
                .iter()
                .filter(|target| target.range.end <= shown_len)
                .cloned(),
        );
    }
    dedup_targets(&mut targets);
    // A collapsed image paints its preview instead of the source line, so use
    // that painted rectangle for every image target on the surface.
    let preview_image = preview_image_bounds(editor, bounds, row, scale_factor);
    for target in targets {
        if semantics.len() >= MAX_SEMANTIC_NODES {
            *nodes_truncated = true;
            break;
        }
        let key = match target.kind {
            LinkKind::Image => NodeKey::Image {
                line: line_number,
                start: target.range.start,
            },
            LinkKind::Link | LinkKind::WikiLink => NodeKey::Link {
                line: line_number,
                start: target.range.start,
            },
        };
        let label = semantic_label(line, &target);
        let semantic_rect = preview_image
            .filter(|_| target.kind == LinkKind::Image)
            .unwrap_or_else(|| target_bounds(editor, bounds, row, &target, scale_factor));
        semantics.push(match target.kind {
            LinkKind::Image => SemanticSnapshot::Image(ImageSnapshot {
                key,
                line: line_number,
                label,
                target,
                bounds: Some(semantic_rect),
            }),
            LinkKind::Link | LinkKind::WikiLink => SemanticSnapshot::Link(LinkSnapshot {
                key,
                line: line_number,
                label,
                target,
                bounds: Some(semantic_rect),
            }),
        });
    }
}

/// Strip the Markdown delimiters from a target so assistive technology never
/// has to announce `[`, `](` and `)` as part of the control's name.
fn semantic_label(line: &str, target: &MarkdownTarget) -> String {
    let raw = line.get(target.range.clone()).unwrap_or("");
    let inner = if let Some(rest) = raw.strip_prefix("![[") {
        rest.split('|').next().unwrap_or("")
    } else if let Some(rest) = raw.strip_prefix("![") {
        rest
    } else if let Some(rest) = raw.strip_prefix("[[") {
        rest
    } else if let Some(rest) = raw.strip_prefix('[') {
        rest
    } else {
        raw
    };
    let label = inner.split(']').next().unwrap_or("").trim();
    if label.is_empty() {
        return match target.kind {
            LinkKind::Image => tr!("图片", "Image").to_owned(),
            LinkKind::Link | LinkKind::WikiLink => target.target.clone(),
        };
    }
    take_visible_prefix(label, 256).0.to_owned()
}

fn task_label(line: &str, body_start: usize) -> String {
    let body = line.get(body_start..).unwrap_or("").trim();
    if body.is_empty() {
        tr!("任务", "Task").to_owned()
    } else {
        take_visible_prefix(body, 256).0.to_owned()
    }
}

fn target_bounds(
    editor: &Editor,
    bounds: Bounds<Pixels>,
    row: &ViewRow,
    target: &MarkdownTarget,
    scale_factor: f32,
) -> Rect {
    let (text_left, _) = editor.content_metrics(bounds);
    let origin = point(
        px(text_left + row.inset - row.scroll_x(editor.scroll_x)),
        bounds.top() + px(PAD_Y + row.text_top),
    );
    row.glyph_bounds(origin, target.range.clone())
        .filter(|rect| rect.size.width > px(0.) && rect.size.height > px(0.))
        .map(|rect| access_rect(rect, scale_factor))
        .reduce(union_rect)
        .unwrap_or_else(|| row_rect(editor, bounds, row, scale_factor))
}

/// Bounds of a collapsed image's painted preview, matching the rectangle the
/// prepaint pass draws for the same block. A collapsed surface has
/// `shown_len == 0`, so glyph bounds are empty and the old fallback was a
/// ~1px-wide row rectangle that neither a pointer nor a screen-reader highlight
/// could target.
fn preview_image_bounds(
    editor: &Editor,
    bounds: Bounds<Pixels>,
    row: &ViewRow,
    scale_factor: f32,
) -> Option<Rect> {
    if !row.collapsed_surface {
        return None;
    }
    let block = editor
        .native_blocks
        .visual_for_line(&editor.blocks, row.line)?;
    if block.kind != native_blocks::VisualKind::Image {
        return None;
    }
    let (text_left, text_width) = editor.content_metrics(bounds);
    // The paint path adds the row inset (quote, continuation, task or callout)
    // before laying out a collapsed surface, and narrows the writing column by
    // the same amount.
    let text_left = text_left + row.inset;
    let text_width = (text_width - row.inset).max(1.);
    let surface_top = f32::from(bounds.top()) + PAD_Y + row.top;
    let body_height = block
        .preview_body_height(editor.typography.size, text_width)
        .min(row.height);
    let displayed = block.displayed_media_size(editor.typography.size, text_width);
    Some(image_semantic_bounds(
        text_left,
        surface_top,
        text_width,
        body_height,
        displayed,
        scale_factor,
    ))
}

/// Project the painted image rectangle into AccessKit coordinates. The image
/// is left-aligned in the writing column and vertically centered in the
/// preview surface, exactly like the paint path. When the decoded media is
/// smaller than [`MIN_SEMANTIC_HIT`] (including the not-yet-decoded
/// placeholder), the node is widened to the minimum usable target while
/// staying inside the preview surface.
fn image_semantic_bounds(
    text_left: f32,
    surface_top: f32,
    text_width: f32,
    body_height: f32,
    displayed: Option<(f32, f32)>,
    scale_factor: f32,
) -> Rect {
    let (drawn_width, drawn_height) = displayed.unwrap_or((1., 1.));
    let width = drawn_width
        .max(MIN_SEMANTIC_HIT)
        .min(text_width.max(drawn_width));
    let height = drawn_height
        .max(MIN_SEMANTIC_HIT)
        .min(body_height.max(drawn_height));
    let top = surface_top + (body_height - height) * 0.5;
    access_rect(
        Bounds::new(point(px(text_left), px(top)), size(px(width), px(height))),
        scale_factor,
    )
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
    // AccessKit's `row_index` is zero-based (unlike ARIA's one-based
    // `aria-rowindex`); the snapshot stores zero-based grid positions.
    node.set_row_index(row.row);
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
    // Spoken labels stay one-based for humans; the structural indexes are
    // zero-based, matching AccessKit's contract.
    node.set_label(trf!(
        "第 {row} 行，第 {column} 列",
        "Row {row}, column {column}",
        row = cell.row + 1,
        column = cell.column + 1
    ));
    node.set_row_index(cell.row);
    node.set_column_index(cell.column);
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

/// Per-character UTF-8 byte lengths for an AccessKit value.
///
/// AccessKit (like platform text APIs) treats a `\r\n` pair as one character,
/// so the carriage return and line feed are published as a single two-byte
/// character instead of two separate ones. CRLF line endings are common in
/// documents written on Windows; publishing them as two characters would shift
/// every selection index at the end of such a line by one.
fn character_lengths(value: &str) -> Vec<u8> {
    let bytes = value.as_bytes();
    let mut lengths = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'\r' && bytes.get(index + 1) == Some(&b'\n') {
            lengths.push(2);
            index += 2;
        } else {
            let length = value[index..].chars().next().map_or(1, char::len_utf8);
            lengths.push(length as u8);
            index += length;
        }
    }
    lengths
}

/// Translate a byte offset inside `value` to an AccessKit character index,
/// counting a CRLF pair as one character.
///
/// A caret between the `\r` and the `\n` falls inside that single character.
/// AccessKit cannot address half of it, so report the line break's own index;
/// the spec requires an end-of-line caret to sit on the line break rather than
/// after it.
fn accesskit_character_index(value: &str, local: usize) -> usize {
    let bytes = value.as_bytes();
    let mut index = 0usize;
    let mut count = 0usize;
    while index < local && index < bytes.len() {
        if bytes[index] == b'\r' && bytes.get(index + 1) == Some(&b'\n') {
            if index + 1 == local {
                return count;
            }
            index += 2;
        } else {
            index += value[index..].chars().next().map_or(1, char::len_utf8);
        }
        count += 1;
    }
    count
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
        character_index: accesskit_character_index(value, local),
    })
}

/// One addressable text run for translating AccessKit character offsets back
/// into exact source bytes. AccessKit counts characters (with a CRLF pair as
/// one), not bytes.
#[derive(Clone, Debug)]
struct TextNodeTarget {
    id: NodeId,
    source_start: usize,
    value: String,
}

impl TextNodeTarget {
    fn source_byte(&self, character_index: usize) -> Option<usize> {
        let lengths = character_lengths(&self.value);
        if character_index > lengths.len() {
            return None;
        }
        let local = lengths[..character_index]
            .iter()
            .map(|length| *length as usize)
            .sum::<usize>();
        Some(self.source_start.saturating_add(local))
    }
}

#[derive(Clone, Debug)]
struct TextNodeMap {
    nodes: Vec<TextNodeTarget>,
}

impl TextNodeMap {
    fn source_byte(&self, position: &TextPosition) -> Option<usize> {
        self.nodes
            .iter()
            .find(|node| node.id == position.node)?
            .source_byte(position.character_index)
    }
}

impl A11ySnapshot {
    fn text_node_map(&self) -> TextNodeMap {
        let ids = self.resolved_ids.borrow();
        let mut nodes = Vec::with_capacity(
            self.text_runs.len()
                + self
                    .tables
                    .iter()
                    .map(|table| table.rows.iter().map(|row| row.cells.len()).sum::<usize>())
                    .sum::<usize>(),
        );
        for run in &self.text_runs {
            if let Some(id) = ids.get(&run.key) {
                nodes.push(TextNodeTarget {
                    id: *id,
                    source_start: run.source_range.start,
                    value: run.value.clone(),
                });
            }
        }
        for table in &self.tables {
            for row in &table.rows {
                for cell in &row.cells {
                    if let Some(id) = ids.get(&cell.text.key) {
                        nodes.push(TextNodeTarget {
                            id: *id,
                            source_start: cell.text.source_range.start,
                            value: cell.text.value.clone(),
                        });
                    }
                }
            }
        }
        TextNodeMap { nodes }
    }
}

/// Register AccessKit action listeners for the editor node and every synthetic
/// node that declared an action during [`A11ySnapshot::write_synthetic_children`].
///
/// `SourceElement::paint` must call this once per frame after prepaint has
/// materialized the synthetic tree. Listeners are re-registered each frame by
/// GPUI, so holding on to them across frames is neither necessary nor safe.
pub(super) fn register_actions(
    view: &Entity<Editor>,
    parent_id: NodeId,
    snapshot: &A11ySnapshot,
    window: &mut Window,
) {
    if snapshot.editable {
        let targets = Rc::new(snapshot.text_node_map());
        register_text_selection_action(view, parent_id, targets.clone(), window);
        for node in targets.nodes.iter() {
            register_text_selection_action(view, node.id, targets.clone(), window);
        }
        register_replace_action(view, parent_id, window);
        if snapshot.value_covers_document {
            register_set_value_action(view, parent_id, window);
        }
        for node in targets.nodes.iter() {
            register_replace_action(view, node.id, window);
        }
    }

    for semantic in &snapshot.semantics {
        let id = snapshot.resolved_ids.borrow().get(&semantic.key()).copied();
        let Some(id) = id else {
            continue;
        };
        match semantic {
            SemanticSnapshot::Task(task) => {
                // The node only advertises Click when editable; keep the
                // listener registration in step with the advertised action.
                if snapshot.editable {
                    register_task_action(view, id, task.line, window);
                }
            }
            SemanticSnapshot::Link(link) => {
                register_target_action(view, id, link.line, link.target.clone(), window);
            }
            SemanticSnapshot::Image(image) => {
                register_target_action(view, id, image.line, image.target.clone(), window);
            }
        }
    }
}

fn register_text_selection_action(
    view: &Entity<Editor>,
    id: NodeId,
    targets: Rc<TextNodeMap>,
    window: &mut Window,
) {
    let view = view.clone();
    window.on_a11y_action(id, Action::SetTextSelection, move |data, window, cx| {
        view.update(cx, |editor, cx| {
            apply_text_selection_action(editor, data, &targets, window, cx);
        });
    });
}

fn apply_text_selection_action(
    editor: &mut Editor,
    data: Option<&ActionData>,
    targets: &TextNodeMap,
    window: &mut Window,
    cx: &mut Context<Editor>,
) -> bool {
    let Some(ActionData::SetTextSelection(selection)) = data else {
        return false;
    };
    let (Some(anchor), Some(focus)) = (
        targets.source_byte(&selection.anchor),
        targets.source_byte(&selection.focus),
    ) else {
        return false;
    };
    set_editor_selection(editor, anchor, focus, window, cx)
}

fn register_replace_action(view: &Entity<Editor>, id: NodeId, window: &mut Window) {
    let view = view.clone();
    window.on_a11y_action(id, Action::ReplaceSelectedText, move |data, window, cx| {
        view.update(cx, |editor, cx| {
            apply_replace_action(editor, data, window, cx);
        });
    });
}

fn apply_replace_action(
    editor: &mut Editor,
    data: Option<&ActionData>,
    window: &mut Window,
    cx: &mut Context<Editor>,
) -> bool {
    let Some(ActionData::Value(text)) = data else {
        return false;
    };
    replace_editor_selection(editor, text, window, cx)
}

fn register_set_value_action(view: &Entity<Editor>, id: NodeId, window: &mut Window) {
    let view = view.clone();
    window.on_a11y_action(id, Action::SetValue, move |data, window, cx| {
        view.update(cx, |editor, cx| {
            apply_set_value_action(editor, data, window, cx);
        });
    });
}

fn apply_set_value_action(
    editor: &mut Editor,
    data: Option<&ActionData>,
    window: &mut Window,
    cx: &mut Context<Editor>,
) -> bool {
    let Some(ActionData::Value(text)) = data else {
        return false;
    };
    set_editor_value(editor, text, window, cx)
}

fn register_task_action(view: &Entity<Editor>, id: NodeId, line: usize, window: &mut Window) {
    let view = view.clone();
    window.on_a11y_action(id, Action::Click, move |_, window, cx| {
        view.update(cx, |editor, cx| {
            if accepts_text_actions(editor) {
                editor.toggle_task_checkbox(line, window, cx);
            }
        });
    });
}

fn register_target_action(
    view: &Entity<Editor>,
    id: NodeId,
    line: usize,
    target: MarkdownTarget,
    window: &mut Window,
) {
    let view = view.clone();
    window.on_a11y_action(id, Action::Click, move |_, _window, cx| {
        view.update(cx, |editor, cx| {
            editor.emit_native_target(line, &target, cx);
        });
    });
}

fn accepts_text_actions(editor: &Editor) -> bool {
    editor.mode != Mode::Reading
}

/// Map an AccessKit text selection onto the editor's exact source selection.
/// Cancelling any live IME composition first keeps the preedit undo record and
/// the restored selection consistent before the new selection is applied.
fn set_editor_selection(
    editor: &mut Editor,
    anchor: usize,
    focus: usize,
    window: &mut Window,
    cx: &mut Context<Editor>,
) -> bool {
    if !accepts_text_actions(editor) {
        return false;
    }
    editor.cancel_active_composition(window, cx);
    let total = editor.doc.total_bytes();
    let anchor = anchor.min(total);
    let focus = focus.min(total);
    // AccessKit's anchor is where the selection started and focus is its active
    // end. Preserve that direction: normalizing to a forward range would flip a
    // reversed selection on the next frame. Forward selections keep using the
    // shared range entry point; only the reversed case needs the directional
    // selection setter. Both paths finish the inline table editor first.
    if anchor <= focus {
        editor.select_source_range(anchor..focus, window, cx);
    } else {
        let anchor = editor.doc.pos_of_byte(anchor);
        let focus = editor.doc.pos_of_byte(focus);
        editor.finish_active_table();
        editor.set_selection(anchor, focus, window, cx);
    }
    true
}

/// Replace the current selection through the shared transaction stack so undo,
/// redo observe the same single edit as normal typing.
fn replace_editor_selection(
    editor: &mut Editor,
    text: &str,
    window: &mut Window,
    cx: &mut Context<Editor>,
) -> bool {
    if !accepts_text_actions(editor) {
        return false;
    }
    editor.cancel_active_composition(window, cx);
    let range = editor.active_source_range();
    let document = editor.doc.text();
    // Assistive technology can select a cell without activating the inline
    // table editor: `set_editor_selection` finishes any active table. Detect
    // table overlap from the block index instead, so a selection that only
    // touches table edges still cannot rewrite table source.
    editor.ensure_block_index();
    let intersects_table = editor.blocks.blocks().iter().any(|block| {
        block.kind == crate::editor::blocks::BlockKind::Table
            // Use a closed interval for every selection: a block range may not
            // include its final newline, and text inserted exactly before or
            // after the table can still join the header or the last row.
            && block.source_range.start <= range.end
            && range.start <= block.source_range.end
    });
    // Normalize line endings at the shared write entry. `LineDoc` is LF-only,
    // so CRLF and lone CR from assistive technology must never reach it; they
    // would become part of the line text and skew saved bytes, find results,
    // columns and undo history. Table cell normalization below then turns any
    // resulting line break into a space, as it always has.
    let normalized_input = normalized_newlines(text);
    let text = normalized_input.as_ref();
    let table_normalized;
    let text = if intersects_table {
        // A selection that merely touches a table must prove it is wholly
        // inside one content cell; otherwise structure could change.
        let Ok(table) = crate::tables::find_table(&document, range.start) else {
            return false;
        };
        let mut containing_cells = 0;
        for row in table.rows.iter().filter(|row| {
            matches!(
                row.kind,
                crate::tables::RowKind::Header | crate::tables::RowKind::Body
            )
        }) {
            for cell in &row.cells {
                if cell.raw.start <= range.start && range.end <= cell.raw.end {
                    containing_cells += 1;
                }
            }
        }
        if containing_cells != 1 {
            // Crossing cells, rows, the delimiter row, multiple tables, or the
            // table edge would let one replacement restructure the table.
            return false;
        }
        // Normalize only one content cell so an unescaped pipe or line break
        // cannot add a column or split a row.
        table_normalized = crate::tables::normalize_cell_input(text);
        table_normalized.as_str()
    } else {
        text
    };
    let changed =
        editor.apply_source_transaction(range, text, None, EditKind::Other, false, window, cx);
    if changed {
        notify_text_changed(editor, window, cx);
    }
    changed
}

/// Normalize CRLF and lone-CR line endings to LF. `LineDoc` keeps LF
/// internally and re-encodes the original style on save, so line-ending
/// spelling is neither an edit (compared against the current value) nor
/// something that may reach the document (ReplaceSelectedText/SetValue writes).
fn normalized_newlines(text: &str) -> Cow<'_, str> {
    if !text.contains('\r') {
        return Cow::Borrowed(text);
    }
    let mut normalized = String::with_capacity(text.len());
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\r' {
            if characters.peek() == Some(&'\n') {
                characters.next();
            }
            normalized.push('\n');
        } else {
            normalized.push(character);
        }
    }
    Cow::Owned(normalized)
}

/// Replace the whole document value through the same transaction path. Undo
/// restores the prior document and selection, matching the input contract.
fn set_editor_value(
    editor: &mut Editor,
    text: &str,
    window: &mut Window,
    cx: &mut Context<Editor>,
) -> bool {
    // Some assistive technologies commit the current value on focus or submit.
    // Replacing identical text would add a no-op undo record and bump the
    // revision, so treat it as a no-op before touching history. The document
    // stores LF internally and restores CRLF on save, so compare the normalized
    // value and write that same normalized value below.
    if !accepts_text_actions(editor) {
        return false;
    }
    let current = editor.doc.text();
    let normalized = normalized_newlines(text);
    if normalized.as_ref() == current.as_str() {
        return false;
    }
    editor.cancel_active_composition(window, cx);
    let total = editor.doc.total_bytes();
    let changed = editor.apply_source_transaction(
        0..total,
        normalized.as_ref(),
        None,
        EditKind::Other,
        false,
        window,
        cx,
    );
    if changed {
        notify_text_changed(editor, window, cx);
    }
    changed
}

fn notify_text_changed(editor: &Editor, window: &mut Window, cx: &mut Context<Editor>) {
    window.notify_text_input_changed(&editor.focus_handle);
    window.notify_text_selection_changed(&editor.focus_handle);
    cx.emit(Changed);
    cx.notify();
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualContext, VisualTestContext, point, px, size};

    fn text_key() -> NodeKey {
        NodeKey::SourceLine(1)
    }

    /// Select `start..end` in a Rich document and run one ReplaceSelectedText,
    /// returning whether it changed the document plus the resulting text.
    fn replace_in_rich(source: &str, start: usize, end: usize, text: &str) -> (bool, String) {
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Editor::new);
        load_rich(&view, cx, source);
        cx.update_window_entity(&view, |editor, window, cx| {
            assert!(set_editor_selection(editor, start, end, window, cx));
            let changed = replace_editor_selection(editor, text, window, cx);
            (changed, editor.doc.text())
        })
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
        let semantic = SemanticSnapshot::Link(LinkSnapshot {
            key: NodeKey::Link { line: 1, start: 0 },
            line: 1,
            label: "link".into(),
            target: MarkdownTarget {
                target: "https://example.com".into(),
                kind: LinkKind::Link,
                range: 0..1,
            },
            bounds: None,
        });
        let items = ordered_items(&[run(3, "later"), run(1, "earlier")], &[table], &[semantic]);
        assert_eq!(
            items,
            vec![
                Item::Text(1),
                Item::Semantic(0),
                Item::Table(0),
                Item::Text(0)
            ]
        );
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
    fn grid_nodes_publish_zero_based_indexes_and_one_based_labels() {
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
        // AccessKit indexes are zero-based.
        assert_eq!(cell_node.row_index(), Some(2));
        assert_eq!(cell_node.column_index(), Some(1));
        // The spoken label is still one-based for people.
        assert_eq!(cell_node.label(), Some("第 3 行，第 2 列"));
        assert_eq!(cell_node.children(), &[NodeId(99)]);

        let row_node = table_row_node(&table.rows[0], vec![NodeId(98)]);
        assert_eq!(row_node.role(), Role::Row);
        assert_eq!(row_node.row_index(), Some(2));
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
        let header_node = table_cell_node(&header, NodeId(96));
        assert_eq!(header_node.role(), Role::ColumnHeader);
        assert_eq!(header_node.row_index(), Some(0));
        assert_eq!(header_node.column_index(), Some(1));
        assert_eq!(header_node.label(), Some("第 1 行，第 2 列"));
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
    fn descriptions_disclose_source_markdown_for_every_editor_mode() {
        for mode in [Mode::Source, Mode::Rich, Mode::Reading] {
            let description = editor_description(mode);
            assert!(
                description.contains("源 Markdown"),
                "{mode:?} description must mention source Markdown: {description}"
            );
            assert!(
                description.contains("屏幕上可见的行"),
                "{mode:?} description must keep the visible-lines limit: {description}"
            );
            assert!(
                !description.contains("渲染后的内容"),
                "{mode:?} description must not promise rendered content: {description}"
            );
        }

        let reading = editor_description(Mode::Reading);
        assert!(
            reading.contains("只读"),
            "Reading description must state it is read-only: {reading}"
        );
        assert!(
            reading.contains("Reader"),
            "Reading description must point rendered content at the Reader view: {reading}"
        );
        assert!(
            reading.contains("不是渲染后的排版"),
            "Reading description must not describe the editor surface as rendered layout: {reading}"
        );

        let mut node = Node::new(role(false));
        write_parent_info(Mode::Reading, false, &mut node);
        assert_eq!(node.description(), Some(reading));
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

    #[test]
    fn editor_node_publishes_value_selection_text_and_text_actions() {
        let run = TextRunSnapshot::new(NodeKey::SourceLine(0), "alpha\n".into(), 0..6, None);
        let selection = SelectionSnapshot {
            anchor: SelectionPoint {
                key: NodeKey::SourceLine(0),
                character_index: 0,
            },
            focus: SelectionPoint {
                key: NodeKey::SourceLine(0),
                character_index: 5,
            },
        };
        let snapshot = A11ySnapshot {
            text_runs: vec![run],
            tables: Vec::new(),
            semantics: Vec::new(),
            items: vec![Item::Text(0)],
            selection: Some(selection),
            value: "alpha\n".into(),
            selected_text: Some("alpha".into()),
            value_covers_document: true,
            editable: true,
            text_truncated: false,
            nodes_truncated: false,
            collapsed_surface_omitted: false,
            resolved_ids: RefCell::new(HashMap::from([(NodeKey::SourceLine(0), NodeId(11))])),
        };

        let mut node = Node::new(Role::MultilineTextInput);
        snapshot.write_parent_text(&mut node);
        assert_eq!(node.value(), Some("alpha\n"));
        assert_eq!(node.state_description(), Some("alpha"));
        assert!(node.supports_action(Action::SetTextSelection));
        assert!(node.supports_action(Action::ReplaceSelectedText));
        assert!(node.supports_action(Action::SetValue));

        let ids = {
            let borrowed = snapshot.resolved_ids.borrow();
            (*borrowed).clone()
        };
        apply_text_selection(&mut node, &ids, snapshot.selection);
        let published = node.text_selection().expect("selection is exposed");
        assert_eq!(published.anchor.node, NodeId(11));
        assert_eq!(published.focus.character_index, 5);

        let mut read_only = snapshot.clone();
        read_only.editable = false;
        let mut node = Node::new(Role::Document);
        read_only.write_parent_text(&mut node);
        assert!(!node.supports_action(Action::ReplaceSelectedText));
        assert_eq!(node.value(), Some("alpha\n"));
    }

    #[test]
    fn text_node_character_offsets_map_to_exact_source_bytes() {
        let target = TextNodeTarget {
            id: NodeId(7),
            source_start: 10,
            value: "中a\n".into(),
        };
        let map = TextNodeMap {
            nodes: vec![target],
        };
        let position = |character_index| TextPosition {
            node: NodeId(7),
            character_index,
        };
        // AccessKit counts characters; 中 is three UTF-8 bytes in source.
        assert_eq!(map.source_byte(&position(0)), Some(10));
        assert_eq!(map.source_byte(&position(1)), Some(13));
        assert_eq!(map.source_byte(&position(2)), Some(14));
        assert_eq!(map.source_byte(&position(4)), None);
        assert_eq!(
            map.source_byte(&TextPosition {
                node: NodeId(99),
                character_index: 0,
            }),
            None
        );
    }

    #[test]
    fn set_text_selection_action_preserves_forward_and_reverse_direction() {
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Editor::new);
        cx.update_window_entity(&view, |editor, window, cx| {
            window.activate_window();
            editor.load("alpha beta".into(), window, cx);

            assert!(set_editor_selection(editor, 6, 10, window, cx));
            assert_eq!(editor.active_source_range(), 6..10);
            assert_eq!(editor.doc.byte_of(editor.anchor), 6);
            assert_eq!(editor.doc.byte_of(editor.cursor), 10);

            // AccessKit's focus is the active end. A reversed platform
            // selection must not be normalized to a forward range, otherwise
            // the next frame publishes the selection backwards.
            assert!(set_editor_selection(editor, 10, 6, window, cx));
            assert_eq!(editor.active_source_range(), 6..10);
            assert_eq!(editor.doc.byte_of(editor.anchor), 10);
            assert_eq!(editor.doc.byte_of(editor.cursor), 6);
        });
    }

    #[test]
    fn replace_selected_text_action_changes_text_and_undoes() {
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Editor::new);
        cx.update_window_entity(&view, |editor, window, cx| {
            window.activate_window();
            editor.load("alpha beta".into(), window, cx);
            editor.select_source_range(6..10, window, cx);

            assert!(replace_editor_selection(editor, "gamma", window, cx));
            assert_eq!(editor.doc.text(), "alpha gamma");
            assert!(editor.can_undo());

            assert!(editor.undo_command(window, cx));
            assert_eq!(editor.doc.text(), "alpha beta");
        });
    }

    #[test]
    fn replace_selected_text_normalizes_pipes_inside_a_table_cell_selected_by_accesskit() {
        let source = "| A | B |\n| --- | --- |\n| one | two |\n";
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Editor::new);
        load_rich(&view, cx, source);
        cx.update_window_entity(&view, |editor, window, cx| {
            let start = source.find("one").unwrap();
            let end = start + "one".len();
            assert!(set_editor_selection(editor, start, end, window, cx));
            assert!(
                editor.active_table.is_none(),
                "the AccessKit selection path finishes the inline table editor"
            );

            assert!(replace_editor_selection(editor, "a|b", window, cx));
            let text = editor.doc.text();
            assert_eq!(text, "| A | B |\n| --- | --- |\n| a\\|b | two |\n");
            assert_eq!(
                crate::tables::find_table(&text, 0).unwrap().columns,
                2,
                "an unescaped replacement pipe must not add a column"
            );
        });
    }

    #[test]
    fn replace_selected_text_normalizes_crlf_inside_a_table_cell() {
        let source = "| A | B |\n| --- | --- |\n| one | two |\n";
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Editor::new);
        load_rich(&view, cx, source);
        cx.update_window_entity(&view, |editor, window, cx| {
            let start = source.find("one").unwrap();
            let end = start + "one".len();
            assert!(set_editor_selection(editor, start, end, window, cx));

            // Table cell normalization turns line breaks (including CRLF)
            // into spaces; no carriage return may reach the LF-only document.
            assert!(replace_editor_selection(editor, "a\r\nb", window, cx));
            let text = editor.doc.text();
            assert_eq!(text, "| A | B |\n| --- | --- |\n| a b | two |\n");
            assert!(!text.contains('\r'), "LineDoc must stay LF-only: {text:?}");
        });
    }

    #[test]
    fn replace_selected_text_rejects_a_selection_spanning_table_cells() {
        let source = "| A | B |\n| --- | --- |\n| one | two |\n";
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Editor::new);
        load_rich(&view, cx, source);
        cx.update_window_entity(&view, |editor, window, cx| {
            let start = source.find("one").unwrap();
            let end = source.find("two").unwrap() + "two".len();
            assert!(set_editor_selection(editor, start, end, window, cx));

            assert!(
                !replace_editor_selection(editor, "x", window, cx),
                "a replacement crossing table cells must be rejected"
            );
            let text = editor.doc.text();
            assert_eq!(text, source);
            assert_eq!(crate::tables::find_table(&text, start).unwrap().columns, 2);
        });
    }

    #[test]
    fn replace_selected_text_outside_a_table_keeps_plain_text() {
        let source = "alpha beta";
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Editor::new);
        cx.update_window_entity(&view, |editor, window, cx| {
            window.activate_window();
            editor.load(source.into(), window, cx);
            assert!(set_editor_selection(editor, 6, 10, window, cx));

            assert!(replace_editor_selection(editor, "a|b", window, cx));
            assert_eq!(
                editor.doc.text(),
                "alpha a|b",
                "text outside a table is not cell-normalized"
            );
        });
    }

    #[test]
    fn replace_selected_text_rejects_a_whole_document_containing_a_table() {
        let source = "| A | B |\n| --- | --- |\n| one | two |\n";
        let (changed, text) = replace_in_rich(source, 0, source.len(), "x");

        assert!(!changed);
        assert_eq!(text, source);
        assert_eq!(crate::tables::find_table(&text, 0).unwrap().columns, 2);
    }

    #[test]
    fn replace_selected_text_rejects_a_selection_covering_only_a_table() {
        let source = "before\n\n| A | B |\n| --- | --- |\n| one | two |\n\nafter\n";
        let table = crate::tables::find_table(source, source.find("| A").unwrap()).unwrap();
        let (changed, text) = replace_in_rich(source, table.range.start, table.range.end, "x");

        assert!(!changed);
        assert_eq!(text, source);
        assert_eq!(
            crate::tables::find_table(&text, source.find("| A").unwrap())
                .unwrap()
                .columns,
            2
        );
    }

    #[test]
    fn replace_selected_text_rejects_a_selection_covering_multiple_tables() {
        let source = "| A | B |\n| --- | --- |\n| one | two |\n\nmiddle\n\n\
                      | C | D |\n| --- | --- |\n| three | four |\n";
        let first = crate::tables::find_table(source, source.find("| A").unwrap()).unwrap();
        let second = crate::tables::find_table(source, source.find("| C").unwrap()).unwrap();
        let (changed, text) = replace_in_rich(source, first.range.start, second.range.end, "x");

        assert!(!changed);
        assert_eq!(text, source);
        assert_eq!(
            crate::tables::find_table(&text, source.find("| C").unwrap())
                .unwrap()
                .columns,
            2
        );
    }

    #[test]
    fn replace_selected_text_rejects_a_selection_from_a_header_cell_to_a_body_cell() {
        let source = "| A | B |\n| --- | --- |\n| one | two |\n";
        let table = crate::tables::find_table(source, source.find("| A").unwrap()).unwrap();
        let header = table
            .rows
            .iter()
            .find(|row| row.kind == crate::tables::RowKind::Header)
            .unwrap();
        let body = table
            .rows
            .iter()
            .find(|row| row.kind == crate::tables::RowKind::Body)
            .unwrap();
        let (changed, text) = replace_in_rich(
            source,
            header.cells[0].range.start,
            body.cells[0].range.end,
            "x",
        );

        assert!(!changed);
        assert_eq!(text, source);
    }

    #[test]
    fn replace_selected_text_normalizes_multibyte_cell_replacement() {
        let source = "| 名 | B |\n| --- | --- |\n| 中文 | two |\n";
        let start = source.find("中文").unwrap();
        let (changed, text) = replace_in_rich(source, start, start + "中文".len(), "a|b");

        assert!(changed);
        assert_eq!(text, "| 名 | B |\n| --- | --- |\n| a\\|b | two |\n");
        assert_eq!(crate::tables::find_table(&text, 0).unwrap().columns, 2);
    }

    #[test]
    fn replace_selected_text_normalizes_pipe_insertion_at_a_cell_caret() {
        let source = "| A | B |\n| --- | --- |\n| one | two |\n";
        let caret = source.find("one").unwrap() + 1;
        let (changed, text) = replace_in_rich(source, caret, caret, "a|b");

        assert!(changed);
        assert_eq!(text, "| A | B |\n| --- | --- |\n| oa\\|bne | two |\n");
        assert_eq!(crate::tables::find_table(&text, 0).unwrap().columns, 2);
    }

    #[test]
    fn replace_selected_text_rejects_a_caret_at_the_table_start() {
        let source = "before\n\n| A | B |\n| --- | --- |\n| one | two |\n\nafter\n";
        let table = crate::tables::find_table(source, source.find("| A").unwrap()).unwrap();
        let caret = table.range.start;
        let (changed, text) = replace_in_rich(source, caret, caret, "x");

        assert!(!changed);
        assert_eq!(text, source);
    }

    #[test]
    fn replace_selected_text_rejects_a_caret_at_the_table_end() {
        let source = "before\n\n| A | B |\n| --- | --- |\n| one | two |\n\nafter\n";
        let table = crate::tables::find_table(source, source.find("| A").unwrap()).unwrap();
        let caret = table.range.end;
        let (changed, text) = replace_in_rich(source, caret, caret, "x");

        assert!(!changed);
        assert_eq!(text, source);
    }

    #[test]
    fn replace_selected_text_rejects_a_selection_ending_at_the_table_start() {
        let source = "before\n\n| A | B |\n| --- | --- |\n| one | two |\n\nafter\n";
        let table = crate::tables::find_table(source, source.find("| A").unwrap()).unwrap();
        for replacement in ["x", "x\n"] {
            let (changed, text) = replace_in_rich(source, 0, table.range.start, replacement);

            assert!(!changed, "{replacement:?} must not join the table header");
            assert_eq!(text, source);
        }
    }

    #[test]
    fn replace_selected_text_rejects_a_selection_starting_at_the_table_end() {
        let source = "before\n\n| A | B |\n| --- | --- |\n| one | two |\n\nafter\n";
        let table = crate::tables::find_table(source, source.find("| A").unwrap()).unwrap();
        for replacement in ["x", "x\n"] {
            let (changed, text) =
                replace_in_rich(source, table.range.end, source.len(), replacement);

            assert!(!changed, "{replacement:?} must not join the last table row");
            assert_eq!(text, source);
        }
    }

    #[test]
    fn replace_selected_text_rejects_a_caret_on_the_delimiter_row() {
        let source = "| A | B |\n| --- | --- |\n| one | two |\n";
        let caret = source.find("---").unwrap() + 1;
        let (changed, text) = replace_in_rich(source, caret, caret, "a|b");

        assert!(!changed);
        assert_eq!(text, source);
    }

    #[test]
    fn crlf_counts_as_one_accesskit_character_for_lengths_and_source_offsets() {
        assert_eq!(character_lengths("a\r\nb"), vec![1, 2, 1]);
        // A lone carriage return is not a line ending pair.
        assert_eq!(character_lengths("a\rb"), vec![1, 1, 1]);

        let target = TextNodeTarget {
            id: NodeId(7),
            source_start: 100,
            value: "a\r\n".into(),
        };
        let map = TextNodeMap {
            nodes: vec![target],
        };
        let position = |character_index| TextPosition {
            node: NodeId(7),
            character_index,
        };
        assert_eq!(map.source_byte(&position(0)), Some(100));
        // Index 1 is the line-break character: it starts at the CR byte, and
        // the next index is after both bytes of the CRLF pair.
        assert_eq!(map.source_byte(&position(1)), Some(101));
        assert_eq!(map.source_byte(&position(2)), Some(103));
        assert_eq!(map.source_byte(&position(3)), None);

        // A caret at the visible end of a CRLF line is published on the line
        // break (index 1), never half-way through the pair.
        let selectable = [(NodeKey::SourceLine(0), "a\r\n", 0..2)];
        let selection = selection_for(&selectable, 2, 0).unwrap();
        assert_eq!(selection.anchor.character_index, 1);
        assert_eq!(selection.focus.character_index, 0);

        // For "abc\r\n" the line break is character 3; a caret after the CR
        // addresses that character rather than the byte after the pair.
        assert_eq!(accesskit_character_index("abc\r\n", 4), 3);
        assert_eq!(accesskit_character_index("abc\r\n", 5), 4);
        assert_eq!(accesskit_character_index("abc\n", 3), 3);
    }

    #[test]
    fn crlf_end_of_line_offsets_reverse_to_exact_source_bytes() {
        // A CRLF pair is one AccessKit character but two UTF-8 bytes. The
        // character indexes on either side of the pair must keep their exact
        // source offsets, including the position after the full line break.
        let value = "abc\r\n";
        assert_eq!(character_lengths(value), vec![1, 1, 1, 2]);

        let target = TextNodeTarget {
            id: NodeId(7),
            source_start: 100,
            value: value.into(),
        };
        let map = TextNodeMap {
            nodes: vec![target],
        };
        let position = |character_index| TextPosition {
            node: NodeId(7),
            character_index,
        };
        assert_eq!(map.source_byte(&position(0)), Some(100));
        // The line break character starts on the CR byte.
        assert_eq!(map.source_byte(&position(3)), Some(103));
        // After the character comes after the whole CRLF pair, not one byte
        // into it.
        assert_eq!(map.source_byte(&position(4)), Some(105));
        assert_eq!(map.source_byte(&position(5)), None);

        // Source byte -> character index. A caret before the CR and a caret
        // between CR and LF both address the same single line-break character.
        assert_eq!(accesskit_character_index(value, 3), 3);
        assert_eq!(accesskit_character_index(value, 4), 3);
        assert_eq!(accesskit_character_index(value, 5), 4);

        // An end-of-line caret (the editor's End position is after a stored
        // CR) is published on the line break rather than after it.
        let selectable = [(NodeKey::SourceLine(0), value, 100..104)];
        let selection = selection_for(&selectable, 104, 100).unwrap();
        assert_eq!(selection.anchor.character_index, 3);
        assert_eq!(selection.focus.character_index, 0);
    }

    #[test]
    fn crlf_accesskit_action_offsets_do_not_shift_after_the_line_break() {
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Editor::new);
        cx.update_window_entity(&view, |editor, window, cx| {
            window.activate_window();
            editor.load("abc\ndef".into(), window, cx);
            let targets = TextNodeMap {
                nodes: vec![TextNodeTarget {
                    id: NodeId(7),
                    source_start: 0,
                    // The platform value for a CRLF-stored first line.
                    value: "abc\r\n".into(),
                }],
            };
            let position = |character_index| TextPosition {
                node: NodeId(7),
                character_index,
            };

            // Focus after the full CRLF pair: the source offset is the start
            // of the next line (5), not the CR byte (4) or one byte short.
            let selection = ActionData::SetTextSelection(TextSelection {
                anchor: position(0),
                focus: position(4),
            });
            assert!(apply_text_selection_action(
                editor,
                Some(&selection),
                &targets,
                window,
                cx,
            ));
            assert_eq!(editor.active_source_range(), 0..5);
            assert_eq!(editor.doc.byte_of(editor.cursor), 5);

            // Focus on the line-break character itself maps to the CR byte.
            let selection = ActionData::SetTextSelection(TextSelection {
                anchor: position(3),
                focus: position(3),
            });
            assert!(apply_text_selection_action(
                editor,
                Some(&selection),
                &targets,
                window,
                cx,
            ));
            assert_eq!(editor.active_source_range(), 3..3);
            assert_eq!(editor.doc.byte_of(editor.anchor), 3);
            assert_eq!(editor.doc.byte_of(editor.cursor), 3);
        });
    }

    #[test]
    fn link_semantics_skip_fenced_inline_and_multiline_code() {
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Editor::new);
        cx.update_window_entity(&view, |editor, window, cx| {
            window.activate_window();
            let source = "```\n[x](code.md)\n```\n\nsee `[y](inline.md)` and [ok](ok.md)\n\n`[z](multi.md)\nend`\n";
            editor.load(source.to_owned(), window, cx);
            editor.set_mode(Mode::Rich, window, cx);

            let fenced = a11y_targets_on_line(editor, 1, editor.doc.line(1).len());
            assert!(
                fenced.is_empty(),
                "fenced code must not expose link semantics"
            );
            let inline = a11y_targets_on_line(editor, 4, editor.doc.line(4).len());
            assert_eq!(inline.len(), 1, "inline code must not expose link semantics");
            assert_eq!(inline[0].target, "ok.md");
            let multi_line = a11y_targets_on_line(editor, 6, editor.doc.line(6).len());
            assert!(
                multi_line.is_empty(),
                "multi-line inline code must not expose link semantics"
            );
        });
    }

    #[test]
    fn set_value_action_replaces_the_document_through_shared_history() {
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Editor::new);
        cx.update_window_entity(&view, |editor, window, cx| {
            window.activate_window();
            editor.load("old text".into(), window, cx);

            assert!(set_editor_value(editor, "new\ntext", window, cx));
            assert_eq!(editor.doc.text(), "new\ntext");
            assert!(editor.can_undo());

            assert!(editor.undo_command(window, cx));
            assert_eq!(editor.doc.text(), "old text");
        });
    }

    #[test]
    fn identical_set_value_does_not_touch_history_or_revision() {
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Editor::new);
        cx.update_window_entity(&view, |editor, window, cx| {
            window.activate_window();
            editor.load("same text".into(), window, cx);
            let revision = editor.revision;

            assert!(!set_editor_value(editor, "same text", window, cx));
            assert_eq!(editor.doc.text(), "same text");
            assert_eq!(editor.revision, revision);
            assert!(
                !editor.can_undo(),
                "an identical SetValue must not add an undo step"
            );
        });
    }

    #[test]
    fn link_and_image_semantics_hide_markdown_delimiters() {
        let line = "see [label](https://example.com) and ![alt](img.png)";
        let targets = crate::editor::markdown_targets(line);
        assert_eq!(targets.len(), 2);

        let link_target = targets[0].clone();
        assert_eq!(link_target.kind, LinkKind::Link);
        assert_eq!(semantic_label(line, &link_target), "label");
        let link = link_node(&LinkSnapshot {
            key: NodeKey::Link {
                line: 0,
                start: link_target.range.start,
            },
            line: 0,
            label: semantic_label(line, &link_target),
            target: link_target,
            bounds: None,
        });
        assert_eq!(link.role(), Role::Link);
        assert_eq!(link.label(), Some("label"));
        assert_eq!(link.url(), Some("https://example.com"));
        assert!(link.supports_action(Action::Click));

        let image_target = targets[1].clone();
        assert_eq!(image_target.kind, LinkKind::Image);
        assert_eq!(semantic_label(line, &image_target), "alt");
        let image = image_node(&ImageSnapshot {
            key: NodeKey::Image {
                line: 0,
                start: image_target.range.start,
            },
            line: 0,
            label: semantic_label(line, &image_target),
            target: image_target,
            bounds: None,
        });
        assert_eq!(image.role(), Role::Image);
        assert_eq!(image.label(), Some("alt"));
        assert!(image.supports_action(Action::Click));
    }

    #[test]
    fn task_checkbox_semantics_report_label_checked_state_and_click() {
        assert_eq!(task_label(" - [x] ship it", 7), "ship it");
        assert_eq!(task_label(" - [x] ", 7), "任务");

        let task = task_node(
            &TaskSnapshot {
                key: NodeKey::Task { line: 3 },
                line: 3,
                checked: true,
                label: "ship it".into(),
                bounds: None,
            },
            true,
        );
        assert_eq!(task.role(), Role::CheckBox);
        assert_eq!(task.label(), Some("ship it"));
        assert_eq!(task.toggled(), Some(Toggled::True));
        assert!(task.supports_action(Action::Click));

        let unchecked = task_node(
            &TaskSnapshot {
                key: NodeKey::Task { line: 4 },
                line: 4,
                checked: false,
                label: "later".into(),
                bounds: None,
            },
            true,
        );
        assert_eq!(unchecked.toggled(), Some(Toggled::False));

        // Read-only Reading surfaces must not advertise a toggle they refuse.
        let read_only = task_node(
            &TaskSnapshot {
                key: NodeKey::Task { line: 5 },
                line: 5,
                checked: false,
                label: "later".into(),
                bounds: None,
            },
            false,
        );
        assert_eq!(read_only.role(), Role::CheckBox);
        assert!(!read_only.supports_action(Action::Click));
    }

    #[test]
    fn visible_document_value_keeps_row_separators_after_clipping() {
        let runs = vec![
            TextRunSnapshot::new(NodeKey::SourceLine(0), "alpha".into(), 0..5, None),
            TextRunSnapshot::new(NodeKey::SourceLine(1), "beta\n".into(), 6..11, None),
        ];
        assert_eq!(visible_text_value(&runs), "alpha\nbeta\n");
    }

    #[test]
    fn set_value_is_only_advertised_when_the_value_covers_the_document() {
        let complete = vec![
            TextRunSnapshot::new(NodeKey::SourceLine(0), "alpha\n".into(), 0..5, None),
            TextRunSnapshot::new(NodeKey::SourceLine(1), "beta".into(), 6..10, None),
        ];
        assert!(text_runs_cover_document(&complete, 10));

        // A viewport that starts below the first line leaves hidden content
        // above it; replacing the whole document would drop it.
        let partial = vec![TextRunSnapshot::new(
            NodeKey::SourceLine(4),
            "beta".into(),
            20..24,
            None,
        )];
        assert!(!text_runs_cover_document(&partial, 50));
        // A collapsed surface creates a gap between otherwise contiguous rows.
        let gapped = vec![
            TextRunSnapshot::new(NodeKey::SourceLine(0), "alpha\n".into(), 0..6, None),
            TextRunSnapshot::new(NodeKey::SourceLine(2), "beta".into(), 13..17, None),
        ];
        assert!(!text_runs_cover_document(&gapped, 17));

        let snapshot = A11ySnapshot {
            text_runs: partial,
            tables: Vec::new(),
            semantics: Vec::new(),
            items: Vec::new(),
            selection: None,
            value: "beta".into(),
            selected_text: None,
            value_covers_document: false,
            editable: true,
            text_truncated: false,
            nodes_truncated: false,
            collapsed_surface_omitted: false,
            resolved_ids: RefCell::new(HashMap::new()),
        };
        let mut node = Node::new(Role::MultilineTextInput);
        snapshot.write_parent_text(&mut node);
        assert!(node.supports_action(Action::ReplaceSelectedText));
        assert!(!node.supports_action(Action::SetValue));
    }

    /// Build a snapshot from the rows the last paint actually materialized, so
    /// these tests cover the same projection the platform accessibility tree
    /// receives rather than a hand-built row list.
    fn snapshot_from_last_paint(editor: &Editor) -> A11ySnapshot {
        A11ySnapshot::build(
            editor,
            Bounds::new(point(px(0.), px(0.)), size(px(900.), px(700.))),
            &editor.last_rows,
            &[],
            1.,
            true,
        )
    }

    fn load_mode(view: &Entity<Editor>, cx: &mut VisualTestContext, source: &str, mode: Mode) {
        cx.update_window_entity(view, |editor, window, cx| {
            window.activate_window();
            editor.load(source.to_owned(), window, cx);
            editor.set_mode(mode, window, cx);
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
    }

    fn load_rich(view: &Entity<Editor>, cx: &mut VisualTestContext, source: &str) {
        load_mode(view, cx, source, Mode::Rich);
    }

    #[test]
    fn source_and_rich_a11y_values_keep_markdown_source_markers() {
        let source = "## Heading\n\n**bold** text\n\n- item\n\n> quote\n";
        for mode in [Mode::Source, Mode::Rich] {
            let mut app = TestAppContext::single();
            let (view, cx) = app.add_window_view(Editor::new);
            load_mode(&view, cx, source, mode);

            let value = view.read_with(&cx.cx, |editor, _| snapshot_from_last_paint(editor).value);
            for marker in ["## Heading", "**bold**", "- item", "> quote"] {
                assert!(
                    value.contains(marker),
                    "{mode:?} a11y value lost {marker:?}: {value:?}"
                );
            }
        }
    }

    #[test]
    fn complete_visible_document_with_semantic_cap_keeps_set_value_and_text_description() {
        // One visible source line with more links than the semantic-node cap.
        // Every source byte is still exposed, so the cap must not claim that
        // text was omitted or withdraw whole-document replacement.
        let mut source = String::from("intro\n\n");
        for index in 0..=MAX_SEMANTIC_NODES {
            if index > 0 {
                source.push(' ');
            }
            source.push_str(&format!("[link{index}](https://example.com/{index})"));
        }
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Editor::new);
        load_rich(&view, cx, &source);

        view.read_with(&cx.cx, |editor, _| {
            let snapshot = snapshot_from_last_paint(editor);
            assert!(
                !snapshot.text_truncated,
                "the whole visible document is present, so text must not be marked truncated"
            );
            assert!(
                snapshot.nodes_truncated,
                "the link line must exercise MAX_SEMANTIC_NODES"
            );
            assert!(
                snapshot.value_covers_document,
                "semantic nodes are not text; SetValue must stay available"
            );

            let mut parent = Node::new(role(true));
            snapshot.write_parent_text(&mut parent);
            assert!(parent.supports_action(Action::SetValue));

            let description = snapshot
                .truncation_description()
                .expect("the semantic cap is still disclosed");
            assert!(
                !description.contains("部分文本未包含"),
                "semantic nodes must not be reported as missing text: {description}"
            );
            assert!(
                description.contains("链接"),
                "the semantic cap should name the omitted node kind: {description}"
            );
        });
    }

    #[test]
    fn text_truncation_alone_claims_omitted_text_and_gates_set_value() {
        let snapshot = A11ySnapshot {
            text_runs: vec![TextRunSnapshot::new(
                NodeKey::SourceLine(0),
                "alpha".into(),
                0..5,
                None,
            )],
            tables: Vec::new(),
            semantics: Vec::new(),
            items: Vec::new(),
            selection: None,
            value: "alpha".into(),
            selected_text: None,
            value_covers_document: false,
            editable: true,
            text_truncated: true,
            nodes_truncated: false,
            collapsed_surface_omitted: false,
            resolved_ids: RefCell::new(HashMap::new()),
        };
        assert!(
            snapshot
                .truncation_description()
                .is_some_and(|description| description.contains("部分文本未包含")),
            "true text truncation must be reported"
        );

        let mut parent = Node::new(role(true));
        snapshot.write_parent_text(&mut parent);
        assert!(!parent.supports_action(Action::SetValue));
    }

    #[test]
    fn rich_collapsed_surfaces_are_disclosed_without_claiming_text_truncation() {
        // The table and the standalone image paint as collapsed surfaces, so
        // their source bytes never reach the parent `value`.
        let source = concat!(
            "intro paragraph\n\n",
            "| a | b |\n",
            "| - | - |\n",
            "| c | d |\n\n",
            "![alt](img.png)\n",
        );
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Editor::new);
        load_rich(&view, cx, source);

        view.read_with(&cx.cx, |editor, _| {
            let snapshot = snapshot_from_last_paint(editor);
            assert!(
                snapshot.collapsed_surface_omitted,
                "a visible collapsed surface must be recorded as omitted from value"
            );
            assert!(
                !snapshot.text_truncated,
                "collapsing a surface is not viewport or byte-cap text truncation"
            );
            assert!(
                !snapshot.value_covers_document,
                "a collapsed surface leaves a gap, so SetValue must stay unadvertised"
            );
            assert!(
                !snapshot.value.contains("| a |") && !snapshot.value.contains("img.png"),
                "collapsed surface source must not leak into value: {:?}",
                snapshot.value
            );
            assert!(
                snapshot.semantics.iter().any(|semantic| matches!(
                    semantic,
                    SemanticSnapshot::Image(image) if image.target.target == "img.png"
                )),
                "the collapsed image must remain reachable through its own node"
            );

            let description = snapshot
                .truncation_description()
                .expect("collapsed surfaces must be disclosed");
            assert!(
                description.contains("折叠"),
                "the notice must name collapsed surfaces: {description}"
            );
            assert!(
                !description.contains("部分文本未包含"),
                "collapsed surfaces must not be reported as omitted text: {description}"
            );

            let mut parent = Node::new(role(true));
            snapshot.write_parent_text(&mut parent);
            assert!(!parent.supports_action(Action::SetValue));

            let composed = snapshot
                .composed_description(Some(editor_description(Mode::Rich)))
                .expect("collapsed surfaces still produce a composed description");
            assert!(
                composed.contains("源 Markdown") && composed.contains("折叠"),
                "the omission notice must be appended to the mode description: {composed}"
            );
        });
    }

    #[test]
    fn truncation_notice_appends_to_mode_description_instead_of_replacing_it() {
        let mut snapshot = A11ySnapshot {
            text_runs: Vec::new(),
            tables: Vec::new(),
            semantics: Vec::new(),
            items: Vec::new(),
            selection: None,
            value: String::new(),
            selected_text: None,
            value_covers_document: false,
            editable: true,
            text_truncated: true,
            nodes_truncated: false,
            collapsed_surface_omitted: false,
            resolved_ids: RefCell::new(HashMap::new()),
        };
        let base = editor_description(Mode::Rich);
        let notice = snapshot
            .truncation_description()
            .expect("text truncation must be disclosed");
        assert!(notice.contains("部分文本未包含"), "{notice}");

        let composed = snapshot
            .composed_description(Some(base))
            .expect("truncation must compose with the mode description");
        assert!(
            composed.contains(base),
            "the mode description must survive truncation: {composed}"
        );
        assert!(
            composed.contains("部分文本未包含"),
            "the omission notice must survive composition: {composed}"
        );

        // Both conditions can hold at once; keep the notices separate.
        snapshot.collapsed_surface_omitted = true;
        let notice = snapshot.truncation_description().unwrap();
        assert!(
            notice.contains("部分文本未包含") && notice.contains("折叠"),
            "text and collapsed-surface omissions must both be reported: {notice}"
        );

        // Without any omission the base description must be left untouched.
        snapshot.text_truncated = false;
        snapshot.collapsed_surface_omitted = false;
        assert!(snapshot.composed_description(Some(base)).is_none());
    }

    #[test]
    fn rich_parent_and_visible_lines_advertise_editing_actions() {
        // Small enough that every row is painted, so `value` covers the whole
        // document and the parent may advertise `SetValue`.
        let source = "## Heading\n\n**bold** text\n";
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Editor::new);
        load_rich(&view, cx, source);

        view.read_with(&cx.cx, |editor, _| {
            let snapshot = snapshot_from_last_paint(editor);
            assert!(
                snapshot.value_covers_document,
                "the complete small document must allow SetValue"
            );

            let mut parent = Node::new(role(true));
            snapshot.write_parent_text(&mut parent);
            assert!(parent.supports_action(Action::SetTextSelection));
            assert!(parent.supports_action(Action::ReplaceSelectedText));
            assert!(parent.supports_action(Action::SetValue));

            let run = snapshot
                .text_runs
                .iter()
                .find(|run| run.value.contains("## Heading"))
                .expect("heading source line is visible");
            let node = run.accessibility_node(true);
            assert_eq!(node.role(), Role::TextRun);
            assert!(node.supports_action(Action::SetTextSelection));
            assert!(
                !run.accessibility_node(false)
                    .supports_action(Action::SetTextSelection)
            );
        });
    }

    #[test]
    fn rich_snapshot_exposes_wiki_tag_and_bare_url_links() {
        // Keep the prose off the initial caret line so Rich paints it as a
        // projected line rather than revealing its source.
        let source = "first\n\nsee [[Page]] and #tag and https://example.com/a here\n";
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Editor::new);
        load_rich(&view, cx, source);

        let links = view.read_with(&cx.cx, |editor, _| {
            snapshot_from_last_paint(editor)
                .semantics
                .iter()
                .filter_map(|semantic| match semantic {
                    SemanticSnapshot::Link(link) => Some((
                        link.label.clone(),
                        link.target.target.clone(),
                        link.target.kind,
                    )),
                    SemanticSnapshot::Image(_) | SemanticSnapshot::Task(_) => None,
                })
                .collect::<Vec<_>>()
        });

        assert!(
            links
                .iter()
                .any(|(_, target, kind)| *kind == LinkKind::WikiLink && target == "Page"),
            "wiki link missing from snapshot: {links:?}"
        );
        assert!(
            links
                .iter()
                .any(|(label, _, kind)| *kind == LinkKind::WikiLink && label == "#tag"),
            "tag link missing from snapshot: {links:?}"
        );
        assert!(
            links.iter().any(|(_, target, kind)| {
                *kind == LinkKind::Link && target == "https://example.com/a"
            }),
            "bare URL missing from snapshot: {links:?}"
        );
    }

    #[test]
    fn collapsed_blocks_do_not_project_fake_links() {
        // Each block collapses to a single surface, so any Link semantics
        // derived from the surface's source line would be unreachable.
        let source = concat!(
            "---\n",
            "title: [x](fake.md)\n",
            "---\n\n",
            "$$\n",
            "[y](fake2.md)\n",
            "$$\n\n",
            "| [z](fake3.md) | b |\n",
            "| --- | --- |\n",
            "| c | d |\n",
        );
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Editor::new);
        load_rich(&view, cx, source);

        let (collapsed, links) = view.read_with(&cx.cx, |editor, _| {
            let collapsed = editor
                .last_rows
                .iter()
                .filter(|row| row.collapsed_surface)
                .map(|row| row.line)
                .collect::<Vec<_>>();
            let links = snapshot_from_last_paint(editor)
                .semantics
                .iter()
                .filter_map(|semantic| match semantic {
                    SemanticSnapshot::Link(link) => Some((link.line, link.target.target.clone())),
                    SemanticSnapshot::Image(_) | SemanticSnapshot::Task(_) => None,
                })
                .collect::<Vec<_>>();
            (collapsed, links)
        });

        assert!(
            !collapsed.is_empty(),
            "the document must paint at least one collapsed surface"
        );
        assert!(
            links.is_empty(),
            "collapsed surfaces exposed unreachable links: {links:?} (collapsed lines: {collapsed:?})"
        );
    }

    #[test]
    fn collapsed_image_blocks_keep_image_semantics_including_wiki_embeds() {
        let source = "![alt](img.png)\n\n![[assets/logo.svg|320]]\n";
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Editor::new);
        load_rich(&view, cx, source);

        let images = view.read_with(&cx.cx, |editor, _| {
            snapshot_from_last_paint(editor)
                .semantics
                .iter()
                .filter_map(|semantic| match semantic {
                    SemanticSnapshot::Image(image) => {
                        Some((image.line, image.target.target.clone()))
                    }
                    SemanticSnapshot::Link(_) | SemanticSnapshot::Task(_) => None,
                })
                .collect::<Vec<_>>()
        });

        assert!(
            images.iter().any(|(_, target)| target == "img.png"),
            "markdown image missing from snapshot: {images:?}"
        );
        assert!(
            images.iter().any(|(_, target)| target == "assets/logo.svg"),
            "wiki image embed missing from snapshot: {images:?}"
        );
    }

    #[test]
    fn image_semantic_bounds_follow_the_painted_preview_and_minimum_hit_size() {
        // A decoded 320x160 image inside a 300px preview: the node covers the
        // painted bitmap (left-aligned, vertically centered), not one row pixel.
        let painted = image_semantic_bounds(100., 50., 700., 300., Some((320., 160.)), 2.);
        assert_eq!(
            painted,
            Rect {
                x0: 200.,
                y0: 240.,
                x1: 840.,
                y1: 560.,
            }
        );

        // Before media decodes the paint path draws a 1x1 placeholder. The node
        // must still expose a usable target instead of collapsing to ~1px.
        let placeholder = image_semantic_bounds(10., 10., 700., 300., None, 1.);
        assert_eq!(placeholder.x1 - placeholder.x0, f64::from(MIN_SEMANTIC_HIT));
        assert_eq!(placeholder.y1 - placeholder.y0, f64::from(MIN_SEMANTIC_HIT));
    }

    #[test]
    fn collapsed_image_a11y_bounds_cover_the_preview_surface() {
        // Keep the caret off the image block so it paints as a collapsed
        // preview instead of revealing its source line.
        let source = "intro\n\n![alt](img.png)\n";
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Editor::new);
        load_rich(&view, cx, source);

        let (collapsed, bounds) = view.read_with(&cx.cx, |editor, _| {
            let snapshot = snapshot_from_last_paint(editor);
            let image = snapshot
                .semantics
                .iter()
                .find_map(|semantic| match semantic {
                    SemanticSnapshot::Image(image) => Some(image),
                    SemanticSnapshot::Link(_) | SemanticSnapshot::Task(_) => None,
                })
                .expect("the collapsed image is exposed as an Image node");
            let row = editor
                .last_rows
                .iter()
                .find(|row| row.line == image.line)
                .expect("the image row was painted");
            (
                row.collapsed_surface,
                image.bounds.expect("the Image node publishes bounds"),
            )
        });

        assert!(
            collapsed,
            "the image block must paint as a collapsed surface"
        );
        let width = bounds.x1 - bounds.x0;
        let height = bounds.y1 - bounds.y0;
        assert!(
            width >= f64::from(MIN_SEMANTIC_HIT),
            "collapsed image node width {width} must be a usable target"
        );
        assert!(
            height >= f64::from(MIN_SEMANTIC_HIT),
            "collapsed image node height {height} must be a usable target"
        );
    }

    #[test]
    fn rich_static_description_leaves_collapsed_surface_notice_to_runtime_notice() {
        let base = editor_description(Mode::Rich);
        assert!(
            !base.contains("折叠") && !base.contains("未包含在文本值中"),
            "the static description must not repeat the collapsed-surface notice: {base}"
        );
        assert!(
            base.contains("源 Markdown") && base.contains("屏幕上可见的行"),
            "the static description keeps the mode and visible-lines contract: {base}"
        );

        let snapshot = A11ySnapshot {
            text_runs: Vec::new(),
            tables: Vec::new(),
            semantics: Vec::new(),
            items: Vec::new(),
            selection: None,
            value: String::new(),
            selected_text: None,
            value_covers_document: false,
            editable: true,
            text_truncated: false,
            nodes_truncated: false,
            collapsed_surface_omitted: true,
            resolved_ids: RefCell::new(HashMap::new()),
        };
        let composed = snapshot
            .composed_description(Some(base))
            .expect("collapsed surfaces still produce a runtime notice");
        assert_eq!(
            composed.matches("折叠").count(),
            1,
            "the collapsed-surface notice must be announced exactly once: {composed}"
        );
        assert_eq!(
            composed.matches("未包含在文本值中").count(),
            1,
            "the omission notice must not be duplicated: {composed}"
        );
    }

    #[test]
    fn crlf_equivalent_set_value_is_a_no_op() {
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Editor::new);
        cx.update_window_entity(&view, |editor, window, cx| {
            window.activate_window();
            editor.load("alpha\nbeta".into(), window, cx);
            let revision = editor.revision;

            // AccessKit values may be normalized to CRLF by the platform; the
            // document stores LF, so this must not add an undo step or mark the
            // document dirty.
            assert!(!set_editor_value(editor, "alpha\r\nbeta", window, cx));
            assert_eq!(editor.doc.text(), "alpha\nbeta");
            assert_eq!(editor.revision, revision);
            assert!(!editor.can_undo());
        });
    }

    #[test]
    fn set_value_action_writes_normalized_lf_when_content_changes() {
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Editor::new);
        cx.update_window_entity(&view, |editor, window, cx| {
            window.activate_window();
            editor.load("old text".into(), window, cx);

            // Unlike the no-op above, this value genuinely edits the document.
            // The write must use the same normalized LF text that was compared,
            // so no `\r` reaches the LF-only LineDoc.
            assert!(set_editor_value(editor, "new\r\ntext\r", window, cx));
            let text = editor.doc.text();
            assert_eq!(text, "new\ntext\n");
            assert!(!text.contains('\r'), "LineDoc must stay LF-only: {text:?}");
            assert_eq!(editor.doc.line_count(), 3);
            assert_eq!(editor.doc.line(0), "new");
            assert_eq!(editor.doc.line(1), "text");
            assert_eq!(editor.doc.line(2), "");
            let text_byte = text.find("text").unwrap();
            let position = editor.doc.pos_of_byte(text_byte);
            assert_eq!((position.line, position.col), (1, 0));

            assert!(editor.undo_command(window, cx));
            assert_eq!(editor.doc.text(), "old text");
            assert!(editor.redo_command(window, cx));
            assert_eq!(editor.doc.text(), "new\ntext\n");
        });
    }

    #[test]
    fn replace_selected_text_writes_normalized_lf_for_crlf_and_lone_cr() {
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Editor::new);
        cx.update_window_entity(&view, |editor, window, cx| {
            window.activate_window();
            editor.load("alpha beta".into(), window, cx);
            assert!(set_editor_selection(editor, 6, 10, window, cx));

            // ReplaceSelectedText previously passed the raw value through, so
            // CRLF from assistive technology left a `\r` inside a line.
            assert!(replace_editor_selection(editor, "x\r\ny\rz", window, cx));
            let text = editor.doc.text();
            assert_eq!(text, "alpha x\ny\nz");
            assert!(!text.contains('\r'), "LineDoc must stay LF-only: {text:?}");
            // Line splitting, find offsets and caret columns all derive from
            // the same LF document.
            assert_eq!(editor.doc.line_count(), 3);
            assert_eq!(editor.doc.line(0), "alpha x");
            assert_eq!(editor.doc.line(1), "y");
            assert_eq!(editor.doc.line(2), "z");
            let y = text.find('y').unwrap();
            let position = editor.doc.pos_of_byte(y);
            assert_eq!((position.line, position.col), (1, 0));
            assert_eq!(text.find('z'), Some(text.len() - 1));

            // Save re-encodes the document from this LF text; with the default
            // LF format the bytes on disk must not contain a carriage return.
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("normalized.md");
            crate::document::Document::save_as(&path, &text, crate::document::Format::default())
                .unwrap();
            let saved = std::fs::read(&path).unwrap();
            assert_eq!(saved, b"alpha x\ny\nz");
            assert!(!saved.contains(&b'\r'));

            // Undo and redo record the same normalized replacement.
            assert!(editor.undo_command(window, cx));
            assert_eq!(editor.doc.text(), "alpha beta");
            assert!(editor.redo_command(window, cx));
            assert_eq!(editor.doc.text(), "alpha x\ny\nz");
        });
    }

    #[test]
    fn accesskit_action_data_dispatches_to_editor_actions() {
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Editor::new);
        cx.update_window_entity(&view, |editor, window, cx| {
            window.activate_window();
            editor.load("alpha beta".into(), window, cx);
            let targets = TextNodeMap {
                nodes: vec![TextNodeTarget {
                    id: NodeId(7),
                    source_start: 0,
                    value: "alpha beta".into(),
                }],
            };
            let selection = ActionData::SetTextSelection(TextSelection {
                anchor: TextPosition {
                    node: NodeId(7),
                    character_index: 0,
                },
                focus: TextPosition {
                    node: NodeId(7),
                    character_index: 5,
                },
            });
            assert!(apply_text_selection_action(
                editor,
                Some(&selection),
                &targets,
                window,
                cx,
            ));
            assert_eq!(editor.active_source_range(), 0..5);

            let value = ActionData::Value("new\ntext".into());
            assert!(apply_set_value_action(editor, Some(&value), window, cx));
            assert_eq!(editor.doc.text(), "new\ntext");

            // Action data for a different action must be ignored.
            assert!(!apply_set_value_action(
                editor,
                Some(&selection),
                window,
                cx
            ));
        });
    }
}
