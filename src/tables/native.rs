//! Native GPUI table surface. The pure source model lives in `super`.
//!
//! The product and release tests compile this module together with the source
//! model so the app-facing patch, commit, and movement API stays type checked.

use std::ops::Range;

use gpui::{
    App, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent,
    UniformListScrollHandle, Window, div, prelude::*, px, uniform_list,
};
use zorite_editor::{EditorEvent as ZoriteEvent, EditorState};

use crate::editor::theme::DocumentPalette;

use super::{
    TableLayout, TableMove, TableOp, TableRow, apply, find_table, move_shortcut, move_target,
    normalize_cell_input,
};

const ROW_H: f32 = 34.;

// A table-scoped Escape. The focused cell is a Zorite `EditorState`, which
// binds `escape` to its own `Dismiss` action. GPUI dispatches keybindings as
// actions before element key-down handlers, so that action would swallow the
// event before this surface's `capture_key_down` ever ran. We bind this action
// at higher precedence for a focused cell and handle dismissal from here.
gpui::actions!(inkling_tables, [DismissTable]);

// ---------------------------------------------------------------------------
// Native GPUI table surface
// ---------------------------------------------------------------------------

/// An exact patch in document byte coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TablePatch {
    pub range: Range<usize>,
    pub replacement: String,
    /// Exact document bytes at `range` before this edit. Insertions use an
    /// empty string. The host can compare this supplementally with its current
    /// document before applying the replacement.
    pub expected: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableEvent {
    /// Apply this patch to the host editor as one undoable edit.
    Patch(TablePatch),
    /// Escape was pressed. The host should close the table surface and restore
    /// focus to its document editor.
    Dismiss,
}

/// A separate native table surface. It owns a copy of one table, never the
/// document. The host must apply emitted patches and close/reload the surface if
/// the document changes elsewhere.
pub struct TableView {
    source: String,
    base_offset: usize,
    layout: TableLayout,
    selected: (usize, usize),
    cell_editor: Entity<EditorState>,
    focus_handle: FocusHandle,
    list: UniformListScrollHandle,
    status: String,
    _cell_events: gpui::Subscription,
}

impl TableView {
    /// Build a table entity from a whole document and any offset inside the
    /// table. This is the preferred app integration entry point because it
    /// performs source validation before creating the entity.
    ///
    /// `cell_hint` lets the inline Native Rich table carry the exact logical
    /// cell across the panel boundary; it is validated against the parsed
    /// layout and ignored when absent or stale.
    pub fn create_entity(
        window: &mut Window,
        cx: &mut App,
        document: &str,
        offset: usize,
        cell_hint: Option<(usize, usize, usize)>,
    ) -> Result<Entity<Self>, String> {
        let layout = find_table(document, offset)?;
        // `cell_hint` is `(header_byte, data_row, column)` from the inline
        // Native Rich surface. Trust it only for this exact parsed table and
        // only when the logical cell is inside the layout; otherwise fall back
        // to the source-offset heuristic used by every other caller.
        let selected = cell_hint
            .filter(|&(header, row, column)| {
                header == layout.range.start
                    && row < layout.data_row_count()
                    && column < layout.columns
            })
            .map_or_else(
                || layout.data_cell_at_offset(document, offset),
                |(_, row, column)| (row, column),
            );
        let table_source = document[layout.range.clone()].to_owned();
        let base = layout.range.start;
        let mut local_layout = find_table(&table_source, 0)?;
        local_layout.range = 0..table_source.len();
        Ok(cx.new(|cx| Self::from_parsed(window, cx, table_source, base, local_layout, selected)))
    }

    fn from_parsed(
        window: &mut Window,
        cx: &mut Context<Self>,
        source: String,
        base_offset: usize,
        layout: TableLayout,
        selected: (usize, usize),
    ) -> Self {
        let cell_editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .with_placeholder(tr!("输入单元格内容", "Enter cell content"))
        });
        let cell_events = cx.subscribe(&cell_editor, |this, _editor, event, cx| {
            if matches!(event, ZoriteEvent::Changed) {
                let text = this.cell_editor.read(cx).text().to_owned();
                if text.contains(['\r', '\n']) {
                    let clean = single_line(&text);
                    this.cell_editor.update(cx, |editor, cx| {
                        editor.replace_range(0..text.len(), &clean, cx);
                    });
                }
            }
        });
        let mut this = Self {
            source,
            base_offset,
            layout,
            selected,
            cell_editor,
            focus_handle: cx.focus_handle(),
            list: UniformListScrollHandle::new(),
            status: tr!(
                "Tab / Shift+Tab 切换单元格 · Alt+↑/↓ 移动行 · Alt+←/→ 移动列 · Esc 退出表格",
                "Tab / Shift+Tab cells · Alt+↑/↓ rows · Alt+←/→ columns · Esc exit"
            )
            .into(),
            _cell_events: cell_events,
        };
        this.load_selected_cell(window, cx);
        this
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn base_offset(&self) -> usize {
        self.base_offset
    }

    /// Test hook: the live cell editor entity, so integration probes can drive
    /// real IME composition through the same `EntityInputHandler` the window
    /// uses.
    #[cfg(test)]
    pub fn cell_editor_for_test(&self) -> Entity<EditorState> {
        self.cell_editor.clone()
    }

    /// Programmatic entry point for toolbar/menu integrations. This commits the
    /// active cell first, then applies the operation and emits one exact patch.
    pub fn perform(&mut self, op: TableOp, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.commit_active(cx);
        let result = self.apply_and_emit(op, cx);
        let ok = result.is_ok();
        if let Err(error) = result {
            self.status = error;
        }
        self.cell_editor
            .update(cx, |editor, cx| editor.focus(window, cx));
        cx.notify();
        ok
    }

    /// Prepare the pending cell edit and return its exact host patch without
    /// emitting it. The table's local source and layout are advanced now so a
    /// host that consumes this patch during teardown cannot lose the cell.
    ///
    /// The host consumes this method and then emits the returned patch through
    /// the usual queued GPUI event subscription.
    pub fn take_commit_patch(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<Option<TablePatch>, String> {
        self.pending_cell_patch(cx)
    }

    fn selected_source_row(&self) -> Option<&TableRow> {
        self.layout.source_row_for_data_row(self.selected.0)
    }

    fn selected_cell_offset(&self) -> usize {
        self.selected_source_row().map_or(0, |row| {
            row.cells.get(self.selected.1).map_or_else(
                || row.range.start + self.source[row.range.clone()].trim_ascii_end().len(),
                |cell| cell.range.start,
            )
        })
    }

    fn load_selected_cell(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self
            .selected_source_row()
            .and_then(|row| row.cells.get(self.selected.1))
            .map(|cell| self.source[cell.range.clone()].to_owned())
            .unwrap_or_default();
        self.cell_editor.update(cx, |editor, cx| {
            let end = text.len();
            editor.set_text(text, cx);
            editor.set_cursor(end, cx);
            editor.focus(window, cx);
        });
        self.scroll_to_selected();
    }

    fn scroll_to_selected(&self) {
        self.list
            .scroll_to_item_strict(self.selected.0, gpui::ScrollStrategy::Nearest);
    }

    fn select_cell(
        &mut self,
        row: usize,
        column: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if row >= self.layout.data_row_count() || column >= self.layout.columns {
            return;
        }
        let previous = self.selected;
        self.commit_active(cx);
        self.selected = (row, column);
        if previous != self.selected || self.cell_editor.read(cx).text().is_empty() {
            self.load_selected_cell(window, cx);
        } else {
            self.cell_editor
                .update(cx, |editor, cx| editor.focus(window, cx));
            self.scroll_to_selected();
        }
        cx.notify();
    }

    fn pending_cell_patch(&mut self, cx: &mut Context<Self>) -> Result<Option<TablePatch>, String> {
        let (row, column) = self.selected;
        let Some(source_row) = self.selected_source_row() else {
            return Ok(None);
        };
        let old = source_row
            .cells
            .get(column)
            .map_or("", |cell| &self.source[cell.range.clone()]);
        let raw = self.cell_editor.read(cx).text().to_owned();
        let normalized = normalize_cell_input(&raw);
        if normalized == old {
            return Ok(None);
        }
        self.take_patch(TableOp::SetCell {
            row,
            column,
            text: normalized,
        })
    }

    fn commit_active(&mut self, cx: &mut Context<Self>) {
        match self.take_commit_patch(cx) {
            Ok(Some(patch)) => cx.emit(TableEvent::Patch(patch)),
            Ok(None) => {}
            Err(error) => self.status = error,
        }
    }

    fn take_patch(&mut self, op: TableOp) -> Result<Option<TablePatch>, String> {
        let offset = self.selected_cell_offset();
        let (local_range, replacement) = apply(&self.source, offset, op)?;
        if local_range.is_empty() && replacement.is_empty() {
            return Ok(None);
        }
        let patch = table_patch(
            &self.source,
            self.base_offset,
            local_range.clone(),
            replacement,
        );
        let new_source = format!(
            "{}{}{}",
            &self.source[..local_range.start],
            patch.replacement,
            &self.source[local_range.end..]
        );
        let layout = find_table(&new_source, 0)?;
        self.source = new_source;
        self.layout = layout;
        Ok(Some(patch))
    }

    fn apply_and_emit(&mut self, op: TableOp, cx: &mut Context<Self>) -> Result<(), String> {
        let patch = self.take_patch(op)?;
        if let Some(patch) = patch {
            cx.emit(TableEvent::Patch(patch));
        }
        cx.notify();
        Ok(())
    }

    fn navigate(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_active(cx);
        let rows = self.layout.data_row_count().max(1);
        let columns = self.layout.columns.max(1);
        let flat = self.selected.0 as isize * columns as isize + self.selected.1 as isize + delta;
        let max = (rows * columns).saturating_sub(1) as isize;
        let flat = flat.clamp(0, max);
        self.selected = (flat as usize / columns, flat as usize % columns);
        self.load_selected_cell(window, cx);
        cx.notify();
    }

    fn move_selection_vertical(&mut self, down: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_active(cx);
        let rows = self.layout.data_row_count();
        if rows == 0 {
            return;
        }
        self.selected.0 = if down {
            (self.selected.0 + 1).min(rows - 1)
        } else {
            self.selected.0.saturating_sub(1)
        };
        self.load_selected_cell(window, cx);
        cx.notify();
    }

    fn move_active(&mut self, movement: TableMove, window: &mut Window, cx: &mut Context<Self>) {
        let old = self.selected;
        let rows = self.layout.data_row_count();
        let columns = self.layout.columns;
        let Some(target) = move_target(old, movement, rows, columns) else {
            return;
        };
        if !self.perform(movement.operation(), window, cx) {
            return;
        }
        self.selected = target;
        self.load_selected_cell(window, cx);
        cx.notify();
    }

    fn capture_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let shifted = event.keystroke.modifiers.shift;
        let control = event.keystroke.modifiers.control;
        let alt = event.keystroke.modifiers.alt;
        let platform = event.keystroke.modifiers.platform;
        let secondary = control || alt || platform;
        if let Some(movement) = move_shortcut(key, shifted, alt, control, platform) {
            cx.stop_propagation();
            self.move_active(movement, window, cx);
        } else if key == "tab" && !secondary {
            cx.stop_propagation();
            self.navigate(if shifted { -1 } else { 1 }, window, cx);
        } else if (key == "enter" || key == "return") && !secondary {
            cx.stop_propagation();
            self.move_selection_vertical(!shifted, window, cx);
        } else if key == "escape" {
            cx.stop_propagation();
            self.dismiss(cx);
        }
    }

    /// Route the table's Escape action. This is the live path for a real
    /// keyboard while a cell editor has focus; [`Self::capture_key`] remains a
    /// fallback for callers that dispatch a raw key event.
    fn dismiss_from_action(
        &mut self,
        _: &DismissTable,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.dismiss(cx);
    }

    /// Shared dismissal. A live IME composition consumes the first Escape to
    /// discard the preedit, exactly like Zorite's own `Dismiss` handler; the
    /// next Escape commits the cell and asks the host to close the surface.
    fn dismiss(&mut self, cx: &mut Context<Self>) {
        if self.cell_editor.read(cx).is_composing() {
            self.cell_editor
                .update(cx, |editor, cx| editor.cancel_composition(cx));
            return;
        }
        self.commit_active(cx);
        cx.emit(TableEvent::Dismiss);
    }

    fn structural_after(
        &mut self,
        op: TableOp,
        selection_after: SelectionAfter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let old = self.selected;
        if !self.perform(op, window, cx) {
            return;
        }
        let rows = self.layout.data_row_count();
        let columns = self.layout.columns;
        self.selected = match selection_after {
            SelectionAfter::NextRow => (old.0.saturating_add(1).min(rows.saturating_sub(1)), old.1),
            SelectionAfter::NextColumn => (
                old.0,
                old.1.saturating_add(1).min(columns.saturating_sub(1)),
            ),
            SelectionAfter::DeleteRow => (old.0.min(rows.saturating_sub(1)), old.1),
            SelectionAfter::DeleteColumn => (old.0, old.1.min(columns.saturating_sub(1))),
        };
        self.load_selected_cell(window, cx);
        cx.notify();
    }

    fn render_row(
        &self,
        display_row: usize,
        palette: DocumentPalette,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let header = display_row == 0;
        let background = if header {
            palette.table_header_bg
        } else if display_row % 2 == 0 {
            palette.table_stripe_bg
        } else {
            palette.table_row_bg
        };
        let row = self.layout.source_row_for_data_row(display_row);
        let cells = row.map(|row| row.cells.clone()).unwrap_or_default();
        let mut row_div = div()
            .id(gpui::SharedString::from(format!("table-row-{display_row}")))
            .role(gpui::Role::Row)
            .aria_row_index(display_row + 1)
            .aria_row_count(self.layout.data_row_count())
            .flex()
            .items_center()
            .h(px(ROW_H))
            .w_full()
            .bg(background)
            .border_b_1()
            .border_color(palette.table_border);
        for column in 0..self.layout.columns {
            let active = self.selected == (display_row, column);
            let value = cells
                .get(column)
                .map(|cell| self.source[cell.range.clone()].to_owned())
                .unwrap_or_default();
            let (role, row_index, column_index) =
                table_cell_accessibility(header, display_row, column);
            let mut cell = div()
                .id(gpui::SharedString::from(format!(
                    "table-cell-{display_row}-{column}"
                )))
                .role(role)
                .aria_row_index(row_index)
                .aria_column_index(column_index)
                .aria_column_count(self.layout.columns)
                .aria_selected(active)
                .aria_label(gpui::SharedString::from(trf!(
                    "第 {row} 行，第 {column} 列：{value}",
                    "Row {row}, column {column}: {value}",
                    row = display_row + 1,
                    column = column + 1,
                    value = if value.is_empty() {
                        tr!("空", "Empty").to_string()
                    } else {
                        value.clone()
                    },
                )))
                .flex_1()
                .min_w_0()
                .h_full()
                .px_2()
                .border_r_1()
                .border_color(palette.table_border)
                .overflow_hidden();
            if active {
                cell = cell.bg(palette.selection).child(self.cell_editor.clone());
            } else {
                cell = cell
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.select_cell(display_row, column, window, cx)
                    }))
                    .child(div().truncate().child(gpui::SharedString::from(value)));
            }
            row_div = row_div.child(cell);
        }
        row_div
    }
}

fn table_cell_accessibility(header: bool, row: usize, column: usize) -> (gpui::Role, usize, usize) {
    let role = if header {
        gpui::Role::ColumnHeader
    } else {
        gpui::Role::GridCell
    };
    (role, row + 1, column + 1)
}

#[derive(Clone, Copy)]
enum SelectionAfter {
    NextRow,
    NextColumn,
    DeleteRow,
    DeleteColumn,
}

fn single_line(text: &str) -> String {
    text.chars()
        .map(|ch| if ch == '\r' || ch == '\n' { ' ' } else { ch })
        .collect()
}

fn table_patch(
    source: &str,
    base_offset: usize,
    local_range: Range<usize>,
    replacement: String,
) -> TablePatch {
    TablePatch {
        range: (base_offset + local_range.start)..(base_offset + local_range.end),
        replacement,
        expected: source[local_range].to_owned(),
    }
}

impl Focusable for TableView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<TableEvent> for TableView {}

impl Render for TableView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.layout.data_row_count();
        let palette = DocumentPalette::for_window(window);
        let toolbar = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .px_4()
            .py_2()
            .bg(palette.table_header_bg)
            .border_b_1()
            .border_color(palette.table_border)
            .child(div().flex_1().child(tr!("Markdown 表格", "Markdown Table")))
            .child(table_button(
                palette,
                "table-add-row",
                tr!("插入行", "Insert Row"),
                tr!("增加表格行", "Insert a table row"),
                cx.listener(|this, _, window, cx| {
                    this.structural_after(TableOp::InsertRow, SelectionAfter::NextRow, window, cx)
                }),
            ))
            .child(table_button(
                palette,
                "table-delete-row",
                tr!("删除行", "Delete Row"),
                tr!("删除当前表格行", "Delete the current table row"),
                cx.listener(|this, _, window, cx| {
                    this.structural_after(TableOp::DeleteRow, SelectionAfter::DeleteRow, window, cx)
                }),
            ))
            .child(table_button(
                palette,
                "table-add-column",
                tr!("插入列", "Insert Column"),
                tr!("增加表格列", "Insert a table column"),
                cx.listener(|this, _, window, cx| {
                    this.structural_after(
                        TableOp::InsertColumn,
                        SelectionAfter::NextColumn,
                        window,
                        cx,
                    )
                }),
            ))
            .child(table_button(
                palette,
                "table-delete-column",
                tr!("删除列", "Delete Column"),
                tr!("删除当前表格列", "Delete the current table column"),
                cx.listener(|this, _, window, cx| {
                    this.structural_after(
                        TableOp::DeleteColumn,
                        SelectionAfter::DeleteColumn,
                        window,
                        cx,
                    )
                }),
            ))
            .child(div().w(px(1.)).h(px(16.)).bg(palette.table_border))
            .child(table_button(
                palette,
                "table-row-up",
                tr!("行↑", "Row ↑"),
                tr!("上移当前表格行", "Move the current table row up"),
                cx.listener(|this, _, window, cx| this.move_active(TableMove::RowUp, window, cx)),
            ))
            .child(table_button(
                palette,
                "table-row-down",
                tr!("行↓", "Row ↓"),
                tr!("下移当前表格行", "Move the current table row down"),
                cx.listener(|this, _, window, cx| this.move_active(TableMove::RowDown, window, cx)),
            ))
            .child(table_button(
                palette,
                "table-column-left",
                tr!("列←", "Col ←"),
                tr!("左移当前表格列", "Move the current table column left"),
                cx.listener(|this, _, window, cx| {
                    this.move_active(TableMove::ColumnLeft, window, cx)
                }),
            ))
            .child(table_button(
                palette,
                "table-column-right",
                tr!("列→", "Col →"),
                tr!("右移当前表格列", "Move the current table column right"),
                cx.listener(|this, _, window, cx| {
                    this.move_active(TableMove::ColumnRight, window, cx)
                }),
            ))
            .child(table_button(
                palette,
                "table-align-left",
                tr!("左对齐", "Left"),
                tr!("当前列左对齐", "Align the current column left"),
                cx.listener(|this, _, window, cx| {
                    this.perform(TableOp::AlignLeft, window, cx);
                }),
            ))
            .child(table_button(
                palette,
                "table-align-center",
                tr!("居中", "Center"),
                tr!("当前列居中对齐", "Center the current column"),
                cx.listener(|this, _, window, cx| {
                    this.perform(TableOp::AlignCenter, window, cx);
                }),
            ))
            .child(table_button(
                palette,
                "table-align-right",
                tr!("右对齐", "Right"),
                tr!("当前列右对齐", "Align the current column right"),
                cx.listener(|this, _, window, cx| {
                    this.perform(TableOp::AlignRight, window, cx);
                }),
            ));

        div()
            .id("table-view")
            .size_full()
            .flex()
            .flex_col()
            .key_context("TableView")
            .track_focus(&self.focus_handle)
            .capture_key_down(cx.listener(Self::capture_key))
            .on_action(cx.listener(Self::dismiss_from_action))
            .role(gpui::Role::Grid)
            .aria_label(tr!("Markdown 表格编辑器", "Markdown table editor"))
            .aria_row_count(count)
            .aria_column_count(self.layout.columns)
            .bg(palette.background)
            .text_size(px(16.))
            .text_color(palette.body)
            .child(toolbar)
            .child(
                div()
                    .id("table-grid")
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(
                        uniform_list(
                            "table-rows",
                            count,
                            cx.processor(move |this, range: Range<usize>, _window, cx| {
                                range
                                    .map(|row| this.render_row(row, palette, cx))
                                    .collect::<Vec<_>>()
                            }),
                        )
                        .size_full()
                        .track_scroll(&self.list),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .h(px(28.))
                    .px_4()
                    .pt_1()
                    .text_size(px(12.))
                    .text_color(palette.secondary)
                    .child(self.status.clone()),
            )
    }
}

fn table_button(
    palette: DocumentPalette,
    id: &'static str,
    text: &'static str,
    label: &'static str,
    f: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(label)
        .cursor_pointer()
        .px_2()
        .py_1()
        .rounded_sm()
        .bg(palette.table_header_bg)
        .text_color(palette.body)
        .hover(|style| style.bg(palette.selection))
        .child(text)
        .on_click(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_patch_expected_is_the_pre_edit_document_slice() {
        let source = "| A | old |\n| --- | --- |\n";
        let patch = table_patch(source, 100, 6..9, "new".into());
        assert_eq!(patch.expected, "old");
        assert_eq!(patch.range, 106..109);
        assert_eq!(patch.replacement, "new");
    }

    #[test]
    fn table_accessibility_distinguishes_headers_and_uses_one_based_indices() {
        assert_eq!(
            table_cell_accessibility(true, 0, 0),
            (gpui::Role::ColumnHeader, 1, 1)
        );
        assert_eq!(
            table_cell_accessibility(false, 2, 3),
            (gpui::Role::GridCell, 3, 4)
        );
    }

    #[test]
    fn insertion_patch_has_an_empty_expected_snapshot() {
        let source = "| A |\n| --- |\n";
        let patch = table_patch(source, 40, 5..5, "| x |\n".into());
        assert_eq!(patch.expected, "");
        assert_eq!(patch.range, 45..45);
    }
}
