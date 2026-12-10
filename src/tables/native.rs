//! Native GPUI table surface. The pure source model lives in `super`.
//!
//! The product and release tests compile this module together with the source
//! model so the app-facing patch, commit, and movement API stays type checked.

use std::cell::Cell as SlotCell;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    App, Bounds, ClickEvent, ClipboardItem, Context, CursorStyle, ElementInputHandler, Entity,
    EntityInputHandler, EventEmitter, FocusHandle, Focusable, KeyBinding, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Render, SharedString,
    UTF16Selection, UniformListScrollHandle, Window, canvas, div, fill, point, prelude::*, px,
    size, uniform_list,
};

use crate::actions::{
    BulletList, EditImageProperties, FocusNext, FocusPrevious, FormatBold, FormatCode,
    FormatItalic, FormatLink, FormatStrike, Heading1, Heading2, Heading3, InsertImage,
    InsertTable as DocumentInsertTable, NumberedList, PasteImage, Quote, RedoDocument, TaskList,
    UndoDocument,
};
use crate::editor::theme::DocumentPalette;
use crate::editor::{
    Bold, Code, Copy as CopyAction, Cut, DeleteWordLeft, DeleteWordRight, Italic, Paste, Redo,
    SelectAll, SelectDown, SelectEnd, SelectHome, SelectLeft, SelectRight, SelectUp,
    SelectWordLeft, SelectWordRight, Strike, Undo, WordLeft, WordRight,
};

use super::{
    TableLayout, TableMove, TableOp, TableRow, apply, find_table, move_shortcut, move_target,
    normalize_cell_input,
};

const ROW_H: f32 = 34.;

/// How many local undo snapshots a single cell keeps. Table cells are short
/// single-line strings, so a small snapshot stack is enough and keeps memory
/// bounded while the table surface stays open.
const CELL_UNDO_LIMIT: usize = 128;

/// One local cell-editor state for undo/redo. Selection is part of the state so
/// undoing an edit also restores where the caret was, like the document editor.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CellSnapshot {
    text: String,
    anchor: usize,
    cursor: usize,
}

// A table-scoped Escape. The focused cell editor also has an `"Editor"` key
// context, whose document `Dismiss` binding could swallow the event before this
// surface's `capture_key_down` ran. We bind this action at higher precedence for
// a focused cell and handle dismissal from here.
//
// `CellNext`/`CellPrevious` and `MoveTableColumnLeft`/`MoveTableColumnRight`
// exist so the table surface can bind Tab and Alt+Left/Right at a context deeper
// than their global/document fallbacks (FocusNext/FocusPrevious and
// WordLeft/WordRight). A focused cell handles these directly; see
// `ensure_table_key_bindings`.
gpui::actions!(
    inkling_tables,
    [
        DismissTable,
        CellNext,
        CellPrevious,
        MoveTableColumnLeft,
        MoveTableColumnRight,
    ]
);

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CellEditorEvent {
    Changed,
}

/// A minimal single-line native text editor for one table cell. It implements
/// the same GPUI text-input contract as the document editor: committed text,
/// selection, and an IME preedit that can be cancelled without touching the
/// committed cell value.
pub struct CellEditor {
    text: String,
    anchor: usize,
    cursor: usize,
    preedit: Option<(Range<usize>, String)>,
    placeholder: Option<SharedString>,
    focus_handle: FocusHandle,
    /// Local, cell-scoped undo/redo. These never touch the document editor's
    /// history, and the action handlers below stop propagation so a focused
    /// cell cannot fall through to the ancestor `UndoDocument` binding.
    undo_stack: Vec<CellSnapshot>,
    redo_stack: Vec<CellSnapshot>,
    /// Set while the pointer is selecting inside the cell. The selection anchor
    /// stays fixed and the caret follows the pointer until release.
    dragging_selection: bool,
    /// One empty insertText after an explicit cancellation belongs to the IME
    /// clearing its marked text and must not delete the restored selection.
    ignore_empty_input_after_cancel: bool,
    /// The latest laid-out cell bounds, so pointer positions can be mapped to
    /// a character offset. Written from the canvas prepaint callback.
    bounds_slot: Rc<SlotCell<Option<Bounds<Pixels>>>>,
}

impl CellEditor {
    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            text: String::new(),
            anchor: 0,
            cursor: 0,
            preedit: None,
            placeholder: None,
            focus_handle: cx.focus_handle(),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            dragging_selection: false,
            ignore_empty_input_after_cancel: false,
            bounds_slot: Rc::new(SlotCell::new(None)),
        }
    }

    pub fn with_placeholder(mut self, placeholder: impl Into<SharedString>) -> Self {
        self.placeholder = Some(placeholder.into());
        self
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_composing(&self) -> bool {
        self.preedit.is_some()
    }

    pub fn set_text(&mut self, text: String, cx: &mut Context<Self>) {
        self.text = text;
        self.anchor = 0;
        self.cursor = 0;
        self.preedit = None;
        self.dragging_selection = false;
        // A fresh cell value (table cell switch) starts a fresh local history;
        // undo must not resurrect the previously selected cell's text.
        self.undo_stack.clear();
        self.redo_stack.clear();
        cx.emit(CellEditorEvent::Changed);
        cx.notify();
    }

    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle.focus(window, cx);
    }

    pub fn set_cursor(&mut self, byte: usize, cx: &mut Context<Self>) {
        self.anchor = self.clamp_boundary(byte);
        self.cursor = self.anchor;
        cx.notify();
    }

    pub fn replace_range(&mut self, range: Range<usize>, text: &str, cx: &mut Context<Self>) {
        self.push_undo();
        let start = self.clamp_boundary(range.start);
        let end = self.clamp_boundary(range.end).max(start);
        self.text.replace_range(start..end, text);
        self.preedit = None;
        self.anchor = start + text.len();
        self.cursor = self.anchor;
        cx.emit(CellEditorEvent::Changed);
        cx.notify();
    }

    pub fn cancel_composition(&mut self, cx: &mut Context<Self>) {
        let Some((range, original)) = self.preedit.take() else {
            return;
        };
        let start = self.clamp_boundary(range.start);
        let end = self.clamp_boundary(range.end).max(start);
        self.text.replace_range(start..end, &original);
        self.anchor = start + original.len();
        self.cursor = self.anchor;
        // The composition snapshot was pushed when the preedit started; with
        // the composition discarded it is a no-op undo step, so drop it.
        if self
            .undo_stack
            .last()
            .is_some_and(|snapshot| snapshot.text == self.text)
        {
            self.undo_stack.pop();
        }
        self.ignore_empty_input_after_cancel = true;
        cx.emit(CellEditorEvent::Changed);
        cx.notify();
    }

    fn clamp_boundary(&self, byte: usize) -> usize {
        let mut byte = byte.min(self.text.len());
        while byte > 0 && !self.text.is_char_boundary(byte) {
            byte -= 1;
        }
        byte
    }

    fn byte_from_utf16(&self, utf16: usize) -> usize {
        let mut units = 0;
        for (byte, ch) in self.text.char_indices() {
            if units >= utf16 {
                return byte;
            }
            units += ch.len_utf16();
        }
        self.text.len()
    }

    fn utf16_from_byte(&self, byte: usize) -> usize {
        self.text[..self.clamp_boundary(byte)]
            .encode_utf16()
            .count()
    }

    fn selection(&self) -> Range<usize> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }

    fn snapshot(&self) -> CellSnapshot {
        CellSnapshot {
            text: self.text.clone(),
            anchor: self.anchor,
            cursor: self.cursor,
        }
    }

    /// Push the current cell state as one undo step. Called before every
    /// mutating edit; redo history is invalidated by a new edit.
    fn push_undo(&mut self) {
        self.redo_stack.clear();
        self.undo_stack.push(self.snapshot());
        if self.undo_stack.len() > CELL_UNDO_LIMIT {
            self.undo_stack.remove(0);
        }
    }

    fn restore_snapshot(
        &mut self,
        snapshot: CellSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.text = snapshot.text;
        self.preedit = None;
        self.cursor = self.clamp_boundary(snapshot.cursor);
        self.anchor = self.clamp_boundary(snapshot.anchor);
        self.dragging_selection = false;
        window.notify_text_input_changed(&self.focus_handle);
        cx.emit(CellEditorEvent::Changed);
        cx.notify();
    }

    /// Move the caret, optionally extending the selection from the fixed
    /// anchor. Text is untouched, so only text-selection observers are
    /// notified.
    fn move_caret(
        &mut self,
        byte: usize,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.preedit.is_some() {
            self.cancel_composition(cx);
        }
        self.cursor = self.clamp_boundary(byte);
        if !extend {
            self.anchor = self.cursor;
        }
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    /// Finish a mutating edit: clear any preedit, move the caret to `caret`,
    /// and publish the change to the IME and the table view.
    fn finish_edit(&mut self, caret: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.preedit = None;
        self.cursor = self.clamp_boundary(caret);
        self.anchor = self.cursor;
        self.dragging_selection = false;
        window.notify_text_input_changed(&self.focus_handle);
        cx.emit(CellEditorEvent::Changed);
        cx.notify();
    }

    /// Whitespace-delimited word motion, mirroring the document editor.
    fn prev_word(&self, byte: usize) -> usize {
        let mut byte = self.clamp_boundary(byte);
        while let Some((start, ch)) = self.char_before(byte) {
            if !ch.is_whitespace() {
                break;
            }
            byte = start;
        }
        while let Some((start, ch)) = self.char_before(byte) {
            if ch.is_whitespace() {
                break;
            }
            byte = start;
        }
        byte
    }

    fn next_word(&self, byte: usize) -> usize {
        let mut byte = self.clamp_boundary(byte);
        while let Some(ch) = self.text[byte..].chars().next() {
            if ch.is_whitespace() {
                break;
            }
            byte += ch.len_utf8();
        }
        while let Some(ch) = self.text[byte..].chars().next() {
            if !ch.is_whitespace() {
                break;
            }
            byte += ch.len_utf8();
        }
        byte
    }

    fn char_before(&self, byte: usize) -> Option<(usize, char)> {
        let byte = self.clamp_boundary(byte);
        if byte == 0 {
            return None;
        }
        self.text[..byte].char_indices().next_back()
    }

    /// The whitespace-delimited token containing `byte`, used by double-click.
    /// Clicking whitespace selects that whitespace run instead.
    fn word_range_at(&self, byte: usize) -> Range<usize> {
        let byte = self.clamp_boundary(byte);
        let on_whitespace = self.text[byte..]
            .chars()
            .next()
            .is_some_and(char::is_whitespace);
        let is_boundary = |ch: char| ch.is_whitespace() != on_whitespace;
        let mut start = byte;
        while let Some((previous, ch)) = self.char_before(start) {
            if is_boundary(ch) {
                break;
            }
            start = previous;
        }
        let mut end = byte;
        while let Some(ch) = self.text[end..].chars().next() {
            if is_boundary(ch) {
                break;
            }
            end += ch.len_utf8();
        }
        start..end
    }

    /// Map a pointer position to the nearest character boundary. The table cell
    /// has no shaped text layout of its own, so this interpolates by character
    /// count across the laid-out width; it is precise enough for extending a
    /// drag selection inside one cell.
    fn byte_at_point(&self, point: gpui::Point<Pixels>) -> usize {
        let Some(bounds) = self.bounds_slot.get() else {
            return self.cursor;
        };
        let width = bounds.size.width;
        let chars = self.text.chars().count();
        if chars == 0 || width == px(0.) {
            return 0;
        }
        let fraction = ((point.x - bounds.origin.x) / width).clamp(0., 1.);
        let index = (fraction * chars as f32).round() as usize;
        self.text
            .char_indices()
            .nth(index)
            .map_or(self.text.len(), |(byte, _)| byte)
    }

    fn replace_selection(&mut self, range: Range<usize>, text: &str) -> usize {
        let start = self.clamp_boundary(range.start);
        let end = self.clamp_boundary(range.end).max(start);
        self.text.replace_range(start..end, text);
        start + text.len()
    }

    fn prev_boundary(&self, byte: usize) -> usize {
        let mut byte = self.clamp_boundary(byte);
        if byte == 0 {
            return 0;
        }
        byte -= 1;
        while byte > 0 && !self.text.is_char_boundary(byte) {
            byte -= 1;
        }
        byte
    }

    fn next_boundary(&self, byte: usize) -> usize {
        let mut byte = self.clamp_boundary(byte);
        if byte >= self.text.len() {
            return self.text.len();
        }
        byte += 1;
        while byte < self.text.len() && !self.text.is_char_boundary(byte) {
            byte += 1;
        }
        byte.min(self.text.len())
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.preedit.is_some() {
            self.cancel_composition(cx);
        }
        let key = event.keystroke.key.as_str();
        let modified = event.keystroke.modifiers.modified();
        let cursor = self.cursor;
        let selection = self.selection();
        let caret = match key {
            "backspace" if !modified => {
                let (start, end) = if selection.is_empty() {
                    (self.prev_boundary(cursor), cursor)
                } else {
                    (selection.start, selection.end)
                };
                // At the start of the cell there is nothing to delete. Return
                // without `push_undo`, which would otherwise clear redo and
                // leave a no-op undo step; still consume the key so it never
                // edits the document behind the panel.
                if start == end {
                    cx.stop_propagation();
                    return;
                }
                self.push_undo();
                Some(self.replace_selection(start..end, ""))
            }
            "delete" if !modified => {
                let (start, end) = if selection.is_empty() {
                    (cursor, self.next_boundary(cursor))
                } else {
                    (selection.start, selection.end)
                };
                // Symmetric to backspace at the end of the cell: no-op keys
                // must not create an empty undo step.
                if start == end {
                    cx.stop_propagation();
                    return;
                }
                self.push_undo();
                Some(self.replace_selection(start..end, ""))
            }
            "left" if !modified => Some(if selection.is_empty() {
                self.prev_boundary(cursor)
            } else {
                selection.start
            }),
            "right" if !modified => Some(if selection.is_empty() {
                self.next_boundary(cursor)
            } else {
                selection.end
            }),
            "home" => Some(0),
            "end" => Some(self.text.len()),
            "a" if event.keystroke.modifiers.platform || event.keystroke.modifiers.control => {
                self.anchor = 0;
                self.cursor = self.text.len();
                cx.notify();
                cx.stop_propagation();
                return;
            }
            _ => return,
        };
        if let Some(caret) = caret {
            self.preedit = None;
            self.anchor = caret;
            self.cursor = caret;
            window.notify_text_input_changed(&self.focus_handle);
            cx.emit(CellEditorEvent::Changed);
            cx.notify();
            cx.stop_propagation();
        }
    }

    // -----------------------------------------------------------------------
    // Editor-context actions
    //
    // These reuse the document editor's action vocabulary, so the existing
    // `"Editor"` key bindings dispatch here first while a cell has focus.
    // Every handler stops propagation: a focused cell must never let an edit,
    // clip or undo fall through to the document-level handlers (notably
    // `UndoDocument`).
    // -----------------------------------------------------------------------

    fn copy(&mut self, _: &CopyAction, _window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let selection = self.selection();
        // Copy with no selection takes the whole cell value: a single-line
        // cell is the implicit unit, and copying is non-destructive.
        let text = if selection.is_empty() {
            self.text.clone()
        } else {
            self.text[selection].to_owned()
        };
        if !text.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if self.preedit.is_some() {
            self.cancel_composition(cx);
        }
        let selection = self.selection();
        // Unlike copy, cut with no selection is a no-op: deleting a whole cell
        // because the user pressed Cmd/Ctrl+X with no selection is too
        // destructive, and matches the old Zorite cell behavior. The key is
        // still consumed above.
        if selection.is_empty() {
            return;
        }
        let range = selection;
        let text = self.text[range.clone()].to_owned();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.push_undo();
        let caret = self.replace_selection(range, "");
        self.finish_edit(caret, window, cx);
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if self.preedit.is_some() {
            self.cancel_composition(cx);
        }
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        let text = single_line(&text);
        if text.is_empty() {
            return;
        }
        let selection = self.selection();
        let range = if selection.is_empty() {
            self.cursor..self.cursor
        } else {
            selection
        };
        self.push_undo();
        let caret = self.replace_selection(range, &text);
        self.finish_edit(caret, window, cx);
    }

    fn undo(&mut self, _: &Undo, window: &mut Window, cx: &mut Context<Self>) {
        self.undo_cell(window, cx);
    }

    fn redo(&mut self, _: &Redo, window: &mut Window, cx: &mut Context<Self>) {
        self.redo_cell(window, cx);
    }

    /// Shared implementation for the `"Editor"` `Undo`/`Redo` actions and the
    /// document-level `app::UndoDocument`/`app::RedoDocument` actions (menus and
    /// the command palette dispatch the latter directly).
    fn undo_cell(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if self.preedit.is_some() {
            self.cancel_composition(cx);
            window.notify_text_input_changed(&self.focus_handle);
            return;
        }
        let Some(snapshot) = self.undo_stack.pop() else {
            window.play_system_bell();
            return;
        };
        self.redo_stack.push(self.snapshot());
        self.restore_snapshot(snapshot, window, cx);
    }

    fn redo_cell(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if self.preedit.is_some() {
            self.cancel_composition(cx);
            window.notify_text_input_changed(&self.focus_handle);
            return;
        }
        let Some(snapshot) = self.redo_stack.pop() else {
            window.play_system_bell();
            return;
        };
        self.undo_stack.push(self.snapshot());
        self.restore_snapshot(snapshot, window, cx);
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if self.preedit.is_some() {
            self.cancel_composition(cx);
        }
        self.anchor = 0;
        self.cursor = self.text.len();
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let target = self.prev_boundary(self.cursor);
        self.move_caret(target, true, window, cx);
    }

    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let target = self.next_boundary(self.cursor);
        self.move_caret(target, true, window, cx);
    }

    // A cell is one line, so vertical motion collapses to the line ends.
    fn select_up(&mut self, _: &SelectUp, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        self.move_caret(0, true, window, cx);
    }

    fn select_down(&mut self, _: &SelectDown, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let end = self.text.len();
        self.move_caret(end, true, window, cx);
    }

    fn select_home(&mut self, _: &SelectHome, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        self.move_caret(0, true, window, cx);
    }

    fn select_end(&mut self, _: &SelectEnd, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let end = self.text.len();
        self.move_caret(end, true, window, cx);
    }

    fn word_left(&mut self, _: &WordLeft, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let target = self.prev_word(self.cursor);
        self.move_caret(target, false, window, cx);
    }

    fn word_right(&mut self, _: &WordRight, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let target = self.next_word(self.cursor);
        self.move_caret(target, false, window, cx);
    }

    fn select_word_left(
        &mut self,
        _: &SelectWordLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        let target = self.prev_word(self.cursor);
        self.move_caret(target, true, window, cx);
    }

    fn select_word_right(
        &mut self,
        _: &SelectWordRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        let target = self.next_word(self.cursor);
        self.move_caret(target, true, window, cx);
    }

    fn delete_word_left(
        &mut self,
        _: &DeleteWordLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        if self.preedit.is_some() {
            self.cancel_composition(cx);
        }
        let selection = self.selection();
        let range = if selection.is_empty() {
            self.prev_word(self.cursor)..self.cursor
        } else {
            selection
        };
        if range.is_empty() {
            return;
        }
        self.push_undo();
        let caret = self.replace_selection(range, "");
        self.finish_edit(caret, window, cx);
    }

    fn delete_word_right(
        &mut self,
        _: &DeleteWordRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        if self.preedit.is_some() {
            self.cancel_composition(cx);
        }
        let selection = self.selection();
        let range = if selection.is_empty() {
            self.cursor..self.next_word(self.cursor)
        } else {
            selection
        };
        if range.is_empty() {
            return;
        }
        self.push_undo();
        let caret = self.replace_selection(range, "");
        self.finish_edit(caret, window, cx);
    }

    // -----------------------------------------------------------------------
    // Inline formatting actions
    //
    // A focused cell inherits the document `"Editor"` key context, so the
    // common Cmd/Ctrl+B/I/E and Cmd+Shift+X bindings dispatch the same
    // `Bold`/`Italic`/`Code`/`Strike` actions as the document editor. Without a
    // handler here they bubble to the Inkling-root `Format*` actions and edit
    // the note behind the panel. Each one toggles the Markdown markers inside
    // the cell instead, and always stops propagation.
    // -----------------------------------------------------------------------

    fn bold(&mut self, _: &Bold, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle_inline_format("**", "**", window, cx);
    }

    fn italic(&mut self, _: &Italic, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle_inline_format("*", "*", window, cx);
    }

    fn code(&mut self, _: &Code, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle_inline_format("`", "`", window, cx);
    }

    fn strike(&mut self, _: &Strike, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle_inline_format("~~", "~~", window, cx);
    }

    /// Toggle an inline marker pair around the cell selection, mirroring the old
    /// Zorite cell editor. A collapsed selection is a no-op, but still consumes
    /// the action so the document-level `Format*` handler never runs.
    fn toggle_inline_format(
        &mut self,
        open: &str,
        close: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        if self.preedit.is_some() {
            self.cancel_composition(cx);
        }
        let selection = self.selection();
        if selection.is_empty() {
            return;
        }
        let selected = self.text[selection.clone()].to_owned();
        let open_len = open.len();
        let close_len = close.len();
        let (range, replacement, new_anchor, new_cursor) = if selected.len() >= open_len + close_len
            && selected.starts_with(open)
            && selected.ends_with(close)
        {
            // `**foo**` selected -> strip the markers inside the selection.
            let inner = selected[open_len..selected.len() - close_len].to_owned();
            (
                selection.clone(),
                inner,
                selection.start,
                selection.start + selected.len() - open_len - close_len,
            )
        } else if self.text[..selection.start].ends_with(open)
            && self.text[selection.end..].starts_with(close)
        {
            // `foo` selected with the markers just outside -> strip them.
            (
                selection.start - open_len..selection.end + close_len,
                selected,
                selection.start - open_len,
                selection.end - open_len,
            )
        } else {
            // Plain -> wrap and keep the original text selected.
            (
                selection.clone(),
                format!("{open}{selected}{close}"),
                selection.start + open_len,
                selection.end + open_len,
            )
        };
        self.push_undo();
        let start = self.clamp_boundary(range.start);
        let end = self.clamp_boundary(range.end).max(start);
        self.text.replace_range(start..end, &replacement);
        self.preedit = None;
        self.anchor = self.clamp_boundary(new_anchor);
        self.cursor = self.clamp_boundary(new_cursor);
        self.dragging_selection = false;
        window.notify_text_input_changed(&self.focus_handle);
        cx.emit(CellEditorEvent::Changed);
        cx.notify();
    }

    /// Cmd/Ctrl+K is bound to the Inkling-root link action. It has no meaning in
    /// a single-line cell, so consume it rather than inserting a link into the
    /// document behind the panel.
    fn format_link_blocked(
        &mut self,
        _: &FormatLink,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
    }

    /// Cmd/Ctrl+Alt+T is bound both to the `"Editor"` InsertTable action and the
    /// Inkling-root one. A cell cannot contain a nested table, so consume it.
    fn editor_insert_table_blocked(
        &mut self,
        _: &crate::editor::InsertTable,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
    }

    // -----------------------------------------------------------------------
    // Menu / command-palette document actions (M3)
    //
    // Menus dispatch the `app::*` document actions directly with
    // `window.dispatch_action` rather than going through the deeper `"Editor"`
    // key bindings, so the handlers above never see that path and the action
    // would otherwise edit the note behind the panel. Registering the same
    // action names here keeps them cell-local: the `Format*` actions toggle
    // markers inside the cell, undo/redo map to the cell's own history, and
    // document-only commands are consumed as no-ops.
    // -----------------------------------------------------------------------

    fn document_bold(&mut self, _: &FormatBold, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle_inline_format("**", "**", window, cx);
    }

    fn document_italic(&mut self, _: &FormatItalic, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle_inline_format("*", "*", window, cx);
    }

    fn document_strike(&mut self, _: &FormatStrike, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle_inline_format("~~", "~~", window, cx);
    }

    fn document_code(&mut self, _: &FormatCode, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle_inline_format("`", "`", window, cx);
    }

    fn undo_document(&mut self, _: &UndoDocument, window: &mut Window, cx: &mut Context<Self>) {
        self.undo_cell(window, cx);
    }

    fn redo_document(&mut self, _: &RedoDocument, window: &mut Window, cx: &mut Context<Self>) {
        self.redo_cell(window, cx);
    }

    fn document_insert_table_blocked(
        &mut self,
        _: &DocumentInsertTable,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
    }

    // Block-level formatting is document-only too: a cell is a single line of
    // Markdown text, so heading/list/quote commands must not rewrite the note
    // behind the panel.
    fn heading1_blocked(&mut self, _: &Heading1, _window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
    }

    fn heading2_blocked(&mut self, _: &Heading2, _window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
    }

    fn heading3_blocked(&mut self, _: &Heading3, _window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
    }

    fn quote_blocked(&mut self, _: &Quote, _window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
    }

    fn bullet_list_blocked(
        &mut self,
        _: &BulletList,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
    }

    fn numbered_list_blocked(
        &mut self,
        _: &NumberedList,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
    }

    fn task_list_blocked(&mut self, _: &TaskList, _window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
    }

    // Image commands are also document-only while a cell has focus: a table
    // cell cannot contain an image, and inserting/editing one behind the panel
    // would change the note out from under the pending cell edit.
    fn insert_image_blocked(
        &mut self,
        _: &InsertImage,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
    }

    fn paste_image_blocked(
        &mut self,
        _: &PasteImage,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
    }

    fn edit_image_blocked(
        &mut self,
        _: &EditImageProperties,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
    }

    // -----------------------------------------------------------------------
    // Pointer selection inside one cell
    // -----------------------------------------------------------------------

    fn begin_mouse_selection(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.preedit.is_some() {
            self.cancel_composition(cx);
        }
        let byte = self.byte_at_point(event.position);
        // Double-click selects the word under the pointer, triple-click the
        // whole cell. Neither starts a drag selection.
        if event.click_count >= 3 {
            self.anchor = 0;
            self.cursor = self.text.len();
            self.dragging_selection = false;
            window.notify_text_input_changed(&self.focus_handle);
            cx.notify();
            return;
        }
        if event.click_count == 2 {
            let word = self.word_range_at(byte);
            self.anchor = word.start;
            self.cursor = word.end;
            self.dragging_selection = false;
            window.notify_text_input_changed(&self.focus_handle);
            cx.notify();
            return;
        }
        self.cursor = byte;
        // Shift-click extends the existing selection instead of replacing it.
        if !event.modifiers.shift {
            self.anchor = byte;
        }
        self.dragging_selection = true;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.dragging_selection || !event.dragging() {
            return;
        }
        let byte = self.byte_at_point(event.position);
        if byte != self.cursor {
            self.cursor = byte;
            self.preedit = None;
            window.notify_text_input_changed(&self.focus_handle);
            cx.notify();
        }
    }

    fn on_mouse_up(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.dragging_selection {
            return;
        }
        self.dragging_selection = false;
        self.cursor = self.byte_at_point(event.position);
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }
}

impl Focusable for CellEditor {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<CellEditorEvent> for CellEditor {}

impl EntityInputHandler for CellEditor {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let start = self.byte_from_utf16(range_utf16.start);
        let end = self.byte_from_utf16(range_utf16.end).max(start);
        actual_range.replace(self.utf16_from_byte(start)..self.utf16_from_byte(end));
        Some(self.text[start..end].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let selection = self.selection();
        Some(UTF16Selection {
            range: self.utf16_from_byte(selection.start)..self.utf16_from_byte(selection.end),
            reversed: self.anchor > self.cursor,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.preedit
            .as_ref()
            .map(|(range, _)| self.utf16_from_byte(range.start)..self.utf16_from_byte(range.end))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let committed = self.preedit.take().is_some();
        window.notify_text_input_changed(&self.focus_handle);
        if committed {
            cx.emit(CellEditorEvent::Changed);
        }
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // An empty insertText while a preedit is live is an IME cancellation;
        // committing it as a deletion would also discard the pre-composition
        // selection text.
        if new_text.is_empty() && self.ignore_empty_input_after_cancel {
            self.ignore_empty_input_after_cancel = false;
            return;
        }
        self.ignore_empty_input_after_cancel = false;
        if new_text.is_empty() && self.preedit.is_some() {
            self.cancel_composition(cx);
            window.notify_text_input_changed(&self.focus_handle);
            return;
        }
        // A commit that follows an IME preedit already has a snapshot from the
        // composition start; only standalone input records a new undo step.
        let record = self.preedit.is_none();
        let range = range_utf16.map_or_else(
            || self.preedit.as_ref().map(|(range, _)| range.clone()),
            |range| Some(self.byte_from_utf16(range.start)..self.byte_from_utf16(range.end)),
        );
        let range = range.unwrap_or_else(|| self.selection());
        if record {
            self.push_undo();
        }
        let caret = self.replace_selection(range, new_text);
        self.preedit = None;
        self.anchor = caret;
        self.cursor = caret;
        window.notify_text_input_changed(&self.focus_handle);
        cx.emit(CellEditorEvent::Changed);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // AppKit clears marked text by sending an empty replacement. While a
        // composition is live that is a cancellation, not an empty preedit;
        // otherwise the first Escape would only cancel and a second would be
        // needed to close the panel.
        if new_text.is_empty() {
            if self.ignore_empty_input_after_cancel {
                self.ignore_empty_input_after_cancel = false;
                return;
            }
            if self.preedit.is_some() {
                self.cancel_composition(cx);
                window.notify_text_input_changed(&self.focus_handle);
            }
            return;
        }
        // Only the first preedit of a composition captures the pre-composition
        // text and records one undo step. Later updates reuse the existing
        // range and snapshot, so cancelling restores the text from before the
        // composition instead of the previous preedit.
        let (range, original, record) = if let Some((range, original)) = self.preedit.as_ref() {
            (range.clone(), original.clone(), false)
        } else {
            let range = range_utf16.map_or_else(
                || self.selection(),
                |range| self.byte_from_utf16(range.start)..self.byte_from_utf16(range.end),
            );
            let original = self.text[range.clone()].to_owned();
            (range, original, true)
        };
        let start = self.clamp_boundary(range.start);
        if record {
            self.push_undo();
        }
        let caret = self.replace_selection(start..range.end.max(start), new_text);
        let end = start + new_text.len();
        self.preedit = Some((start..end, original));
        let (anchor, cursor) = new_selected_range.map_or((caret, caret), |selected| {
            let a = start + self.utf16_prefix_len(new_text, selected.start);
            let b = start + self.utf16_prefix_len(new_text, selected.end);
            (a, b)
        });
        self.anchor = anchor;
        self.cursor = cursor;
        window.notify_text_input_changed(&self.focus_handle);
        cx.emit(CellEditorEvent::Changed);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(element_bounds)
    }

    fn character_index_for_point(
        &mut self,
        point: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(if point.x > px(0.) && !self.text.is_empty() {
            self.text.encode_utf16().count()
        } else {
            0
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        self.anchor = self.byte_from_utf16(range_utf16.start);
        self.cursor = self.byte_from_utf16(range_utf16.end);
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.text.encode_utf16().count())
    }
}

impl CellEditor {
    fn utf16_prefix_len(&self, text: &str, utf16: usize) -> usize {
        let mut units = 0;
        for (byte, ch) in text.char_indices() {
            if units >= utf16 {
                return byte;
            }
            units += ch.len_utf16();
        }
        text.len()
    }
}

impl Render for CellEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let display = if self.text.is_empty() {
            self.placeholder.clone().unwrap_or_default()
        } else {
            SharedString::from(self.text.clone())
        };
        // Selection/caret geometry is interpolated by character count across the
        // laid-out cell width, matching `byte_at_point`. The cell has no shaped
        // text layout of its own, so this is an approximation for wide glyphs,
        // but it makes the insertion point and selection visible again.
        let total_chars = self.text.chars().count();
        let selection = self.selection();
        let selection_start = self.text[..self.clamp_boundary(selection.start)]
            .chars()
            .count();
        let selection_end = self.text[..self.clamp_boundary(selection.end)]
            .chars()
            .count();
        let caret_index = self.text[..self.clamp_boundary(self.cursor)]
            .chars()
            .count();
        let palette = DocumentPalette::for_window(window);
        let selection_color = gpui::Hsla {
            a: 0.32,
            ..palette.accent
        };
        let caret_color = palette.caret;
        let focus = self.focus_handle.clone();
        let caret_focus = self.focus_handle.clone();
        let entity = cx.entity();
        let bounds_slot = self.bounds_slot.clone();
        div()
            .id("inkling-table-cell-editor")
            .key_context("Editor")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .cursor(CursorStyle::IBeam)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.focus_handle.focus(window, cx);
                    window.request_virtual_keyboard();
                    this.begin_mouse_selection(event, window, cx);
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_key_down(cx.listener(Self::on_key_down))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::undo))
            .on_action(cx.listener(Self::redo))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_up))
            .on_action(cx.listener(Self::select_down))
            .on_action(cx.listener(Self::select_home))
            .on_action(cx.listener(Self::select_end))
            .on_action(cx.listener(Self::word_left))
            .on_action(cx.listener(Self::word_right))
            .on_action(cx.listener(Self::select_word_left))
            .on_action(cx.listener(Self::select_word_right))
            .on_action(cx.listener(Self::delete_word_left))
            .on_action(cx.listener(Self::delete_word_right))
            // Inline formatting must stay inside the cell. These actions share
            // the document `"Editor"` bindings with the `"Inkling"` Format*
            // handlers, so consuming them here keeps the note untouched.
            .on_action(cx.listener(Self::bold))
            .on_action(cx.listener(Self::italic))
            .on_action(cx.listener(Self::code))
            .on_action(cx.listener(Self::strike))
            .on_action(cx.listener(Self::format_link_blocked))
            .on_action(cx.listener(Self::editor_insert_table_blocked))
            // Menus dispatch these `app::*` document actions directly; consume
            // them inside the focused cell.
            .on_action(cx.listener(Self::document_bold))
            .on_action(cx.listener(Self::document_italic))
            .on_action(cx.listener(Self::document_strike))
            .on_action(cx.listener(Self::document_code))
            .on_action(cx.listener(Self::undo_document))
            .on_action(cx.listener(Self::redo_document))
            .on_action(cx.listener(Self::document_insert_table_blocked))
            .on_action(cx.listener(Self::heading1_blocked))
            .on_action(cx.listener(Self::heading2_blocked))
            .on_action(cx.listener(Self::heading3_blocked))
            .on_action(cx.listener(Self::quote_blocked))
            .on_action(cx.listener(Self::bullet_list_blocked))
            .on_action(cx.listener(Self::numbered_list_blocked))
            .on_action(cx.listener(Self::task_list_blocked))
            .on_action(cx.listener(Self::insert_image_blocked))
            .on_action(cx.listener(Self::paste_image_blocked))
            .on_action(cx.listener(Self::edit_image_blocked))
            .child(
                canvas(
                    |bounds, _, _| bounds,
                    move |bounds, _, window, _| {
                        if selection_start >= selection_end {
                            return;
                        }
                        let width = bounds.size.width / px(1.);
                        let height = bounds.size.height / px(1.);
                        let total = total_chars.max(1) as f32;
                        let x0 = bounds.origin.x + px(width * (selection_start as f32 / total));
                        let x1 = bounds.origin.x + px(width * (selection_end as f32 / total));
                        let y = bounds.origin.y + px(height * 0.14);
                        window.paint_quad(fill(
                            Bounds::new(point(x0, y), size(x1 - x0, px(height * 0.72))),
                            selection_color,
                        ));
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            .child(div().truncate().child(display))
            .child(
                canvas(
                    |bounds, _, _| bounds,
                    move |bounds, _, window, _| {
                        if !caret_focus.is_focused(window) {
                            return;
                        }
                        let width = bounds.size.width / px(1.);
                        let height = bounds.size.height / px(1.);
                        let total = total_chars.max(1) as f32;
                        let x = bounds.origin.x + px(width * (caret_index as f32 / total));
                        let y = bounds.origin.y + px(height * 0.12);
                        window.paint_quad(fill(
                            Bounds::new(point(x, y), size(px(1.), px(height * 0.76))),
                            caret_color,
                        ));
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            .child(
                canvas(
                    move |bounds, _window, _cx| {
                        bounds_slot.set(Some(bounds));
                        bounds
                    },
                    move |bounds, _, window, cx| {
                        window.handle_input(
                            &focus,
                            ElementInputHandler::new(bounds, entity.clone()),
                            cx,
                        );
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
    }
}

/// A separate native table surface. It owns a copy of one table, never the
/// document. The host must apply emitted patches and close/reload the surface if
/// the document changes elsewhere.
pub struct TableView {
    source: String,
    base_offset: usize,
    layout: TableLayout,
    selected: (usize, usize),
    cell_editor: Entity<CellEditor>,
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
        ensure_table_key_bindings(&mut *cx);
        let cell_editor = cx.new(|cx| {
            CellEditor::new(window, cx)
                .with_placeholder(tr!("输入单元格内容", "Enter cell content"))
        });
        let cell_events = cx.subscribe(&cell_editor, |this, _editor, event, cx| {
            if matches!(event, CellEditorEvent::Changed) {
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
    pub fn cell_editor_for_test(&self) -> Entity<CellEditor> {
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
        if ok {
            // The commit above moved the cell value into the table source (and
            // the host's document patch history). Drop the cell-local history
            // and reload the committed baseline; otherwise a later Cmd+Z in the
            // cell would resurrect the pre-commit text and the next commit
            // would push it back to the document as a fresh SetCell patch.
            self.load_selected_cell(window, cx);
        } else {
            self.cell_editor
                .update(cx, |editor, cx| editor.focus(window, cx));
        }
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
        // Never commit an unselected IME preedit as cell text. Cancelling
        // restores the committed cell text before the patch is built.
        if self.cell_editor.read(cx).is_composing() {
            self.cell_editor
                .update(cx, |editor, cx| editor.cancel_composition(cx));
        }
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

    /// Tab / Shift+Tab cell navigation. Bound at `"TableView > Editor"` so it
    /// outranks the document `Indent`/`Outdent` and the global `FocusNext`/
    /// `FocusPrevious` bindings; key bindings dispatch before key listeners, so
    /// `capture_key` alone could never see Tab.
    fn cell_next(&mut self, _: &CellNext, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        self.navigate(1, window, cx);
    }

    fn cell_previous(&mut self, _: &CellPrevious, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        self.navigate(-1, window, cx);
    }

    /// Alt+Left/Right column movement. The `"Editor"` context binds the same
    /// keys to `WordLeft`/`WordRight`, so the deeper table binding routes them
    /// here instead; Ctrl+Left/Right keeps word motion inside the cell.
    fn move_column_left(
        &mut self,
        _: &MoveTableColumnLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.move_active(TableMove::ColumnLeft, window, cx);
    }

    fn move_column_right(
        &mut self,
        _: &MoveTableColumnRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.move_active(TableMove::ColumnRight, window, cx);
    }

    /// Fallback for the app-level Tab binding. If a user rebinds or shadows
    /// [`CellNext`], Tab must still move between cells instead of jumping focus
    /// to the next widget and leaving the panel.
    fn focus_next(&mut self, _: &FocusNext, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        self.navigate(1, window, cx);
    }

    fn focus_previous(&mut self, _: &FocusPrevious, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        self.navigate(-1, window, cx);
    }

    /// Shared dismissal. A live IME composition consumes the first Escape to
    /// discard the preedit; the next Escape commits the cell and asks the host
    /// to close the surface.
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
        } else if display_row.is_multiple_of(2) {
            palette.table_stripe_bg
        } else {
            palette.table_row_bg
        };
        let row = self.layout.source_row_for_data_row(display_row);
        let cells = row.map(|row| row.cells.clone()).unwrap_or_default();
        let mut row_div = div()
            .id(gpui::SharedString::from(format!("table-row-{display_row}")))
            .role(gpui::Role::Row)
            .aria_row_index(display_row)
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
                .aria_label(table_cell_label(display_row, column, &value))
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

/// Key bindings that only apply while a cell inside the table panel has focus.
///
/// Key bindings are dispatched before `capture_key_down`, so the table cannot
/// rely on its key listener for keys that already have a document/global
/// binding. These deeper `"TableView > Editor"` predicates outrank the
/// `"Editor"` Tab/Alt+Arrow bindings and the context-less FocusNext/FocusPrevious
/// bindings, and the matching actions are handled by `TableView`.
fn table_key_bindings() -> [KeyBinding; 5] {
    [
        KeyBinding::new("tab", CellNext, Some("TableView > Editor")),
        KeyBinding::new("shift-tab", CellPrevious, Some("TableView > Editor")),
        KeyBinding::new("alt-left", MoveTableColumnLeft, Some("TableView > Editor")),
        KeyBinding::new(
            "alt-right",
            MoveTableColumnRight,
            Some("TableView > Editor"),
        ),
        KeyBinding::new("escape", DismissTable, Some("TableView > Editor")),
    ]
}

/// Register [`table_key_bindings`] once per app. The table surface can be
/// opened repeatedly, so avoid appending a fresh duplicate set every time.
fn ensure_table_key_bindings(cx: &mut App) {
    let keymap = cx.key_bindings();
    let already_registered = keymap.borrow().bindings().any(|binding| {
        binding.action().as_any().type_id() == std::any::TypeId::of::<MoveTableColumnLeft>()
    });
    if !already_registered {
        cx.bind_keys(table_key_bindings());
    }
}

/// AccessKit's `row_index`/`column_index` are zero-based; the header row is 0
/// and the first data row is 1. Only the human-readable label is one-based.
fn table_cell_accessibility(header: bool, row: usize, column: usize) -> (gpui::Role, usize, usize) {
    let role = if header {
        gpui::Role::ColumnHeader
    } else {
        gpui::Role::GridCell
    };
    (role, row, column)
}

/// Screen readers announce one-based positions even though the accessibility
/// node indices are zero-based.
fn table_cell_label(row: usize, column: usize, value: &str) -> SharedString {
    SharedString::from(trf!(
        "第 {row} 行，第 {column} 列：{value}",
        "Row {row}, column {column}: {value}",
        row = row + 1,
        column = column + 1,
        value = if value.is_empty() {
            tr!("空", "Empty").to_string()
        } else {
            value.to_owned()
        },
    ))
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
            .on_action(cx.listener(Self::cell_next))
            .on_action(cx.listener(Self::cell_previous))
            .on_action(cx.listener(Self::move_column_left))
            .on_action(cx.listener(Self::move_column_right))
            .on_action(cx.listener(Self::focus_next))
            .on_action(cx.listener(Self::focus_previous))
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
    use gpui::{
        Context, Entity, IntoElement, Modifiers, Render, TestAppContext, VisualContext,
        VisualTestContext, Window, div, point, px,
    };
    use std::cell::RefCell;

    fn draw(cx: &mut VisualTestContext) {
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }

    fn open_cell<'a>(
        text: &str,
        cursor: usize,
        app: &'a mut TestAppContext,
    ) -> (Entity<CellEditor>, &'a mut VisualTestContext) {
        let (view, cx) = app.add_window_view(CellEditor::new);
        cx.update_window_entity(&view, |editor, window, cx| {
            window.activate_window();
            editor.set_text(text.to_owned(), cx);
            editor.set_cursor(cursor, cx);
            editor.focus(window, cx);
        });
        cx.run_until_parked();
        draw(cx);
        (view, cx)
    }

    #[test]
    fn cell_editor_copy_cut_undo_and_redo_are_cell_local() {
        let mut app = TestAppContext::single();
        app.update(crate::editor::bind_keys);
        let (view, cx) = open_cell("hello world", "hello world".len(), &mut app);

        cx.simulate_keystrokes("shift-left shift-left");
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.selection(), 9..11);
        });

        cx.simulate_keystrokes("cmd-c");
        assert_eq!(
            cx.read_from_clipboard().unwrap().text().unwrap(),
            "ld",
            "copy must write the selected cell text"
        );

        cx.simulate_keystrokes("cmd-x");
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.text(), "hello wor");
            assert_eq!(editor.selection(), 9..9);
            assert_eq!(editor.undo_stack.len(), 1);
        });

        // cmd-z must undo the cell edit locally, restoring text and selection.
        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.text(), "hello world");
            assert_eq!(editor.selection(), 9..11);
        });

        cx.simulate_keystrokes("cmd-shift-z");
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.text(), "hello wor");
        });
    }

    #[test]
    fn cell_editor_paste_replaces_selection_and_flattens_newlines() {
        let mut app = TestAppContext::single();
        app.update(crate::editor::bind_keys);
        let (view, cx) = open_cell("ab", 0, &mut app);
        cx.update_window_entity(&view, |editor, window, cx| {
            EntityInputHandler::set_selected_text_range(editor, 0..1, window, cx);
        });
        draw(cx);

        cx.write_to_clipboard(ClipboardItem::new_string("X\nY".to_owned()));
        cx.simulate_keystrokes("cmd-v");
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.text(), "X Yb");
            assert_eq!(editor.selection(), 3..3);
        });

        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.text(), "ab");
            assert_eq!(editor.selection(), 0..1);
        });
    }

    #[test]
    fn cell_editor_word_motion_selects_and_deletes_by_word() {
        let mut app = TestAppContext::single();
        app.update(crate::editor::bind_keys);
        let (view, cx) = open_cell("alpha beta", "alpha beta".len(), &mut app);

        // alt-left: base word motion to the start of "beta".
        cx.simulate_keystrokes("alt-left");
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.selection(), 6..6);
        });

        // alt-shift-left: extend the selection to the start of the text.
        cx.simulate_keystrokes("alt-shift-left");
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.selection(), 0..6);
            assert_eq!(editor.anchor, 6);
        });

        // alt-delete removes the selected word; undo restores it locally.
        cx.simulate_keystrokes("alt-delete");
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.text(), "beta");
        });
        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.text(), "alpha beta");
            assert_eq!(editor.selection(), 0..6);
        });
    }

    #[test]
    fn cell_editor_drag_extends_the_selection() {
        let mut app = TestAppContext::single();
        app.update(crate::editor::bind_keys);
        let (view, cx) = open_cell("abcdef", 6, &mut app);
        let bounds = view.read_with(&cx.cx, |editor, _| {
            editor
                .bounds_slot
                .get()
                .expect("the cell must have been laid out by draw")
        });
        let width = bounds.size.width / px(1.);
        let height = bounds.size.height / px(1.);
        let y = bounds.origin.y + px(height * 0.5);
        let start = point(bounds.origin.x + px(width * 0.2), y);
        let end = point(bounds.origin.x + px(width * 0.8), y);

        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.text(), "abcdef");
            assert_eq!(editor.selection(), 1..5);
        });
    }

    /// A stand-in document host: it owns an `"Inkling"`-scoped `UndoDocument`
    /// handler, exactly like the app root, and embeds a focused cell. Undoing
    /// in the cell must not reach this handler.
    struct UndoProbe {
        editor: Entity<CellEditor>,
        document_undos: Rc<SlotCell<usize>>,
    }

    impl Render for UndoProbe {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .key_context("Inkling")
                .size_full()
                .on_action(
                    cx.listener(|this, _: &crate::actions::UndoDocument, _window, _cx| {
                        this.document_undos.set(this.document_undos.get() + 1);
                    }),
                )
                .child(self.editor.clone())
        }
    }

    #[test]
    fn cell_editor_undo_does_not_reach_the_document_undo_action() {
        let mut app = TestAppContext::single();
        app.update(|app| {
            crate::editor::bind_keys(app);
            app.bind_keys([gpui::KeyBinding::new(
                "cmd-z",
                crate::actions::UndoDocument,
                Some("Inkling"),
            )]);
        });
        let document_undos = Rc::new(SlotCell::new(0));
        let counter = document_undos.clone();
        let (view, cx) = app.add_window_view(move |window, cx| {
            let editor = cx.new(|cx| CellEditor::new(window, cx));
            UndoProbe {
                editor,
                document_undos: counter,
            }
        });
        cx.update_window_entity(&view, |probe, window, cx| {
            window.activate_window();
            let editor = probe.editor.clone();
            editor.update(cx, |editor, cx| {
                editor.set_text("cell".to_owned(), cx);
                editor.set_cursor(4, cx);
                editor.focus(window, cx);
            });
        });
        cx.run_until_parked();
        draw(cx);

        // First make a local edit so there is something to undo.
        cx.simulate_keystrokes("backspace");
        draw(cx);
        view.read_with(&cx.cx, |probe, app| {
            assert_eq!(probe.editor.read(app).text(), "cel");
        });

        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        view.read_with(&cx.cx, |probe, app| {
            assert_eq!(probe.editor.read(app).text(), "cell");
        });
        assert_eq!(
            document_undos.get(),
            0,
            "cmd-z in a cell must never dispatch UndoDocument"
        );
    }

    #[test]
    fn table_patch_expected_is_the_pre_edit_document_slice() {
        let source = "| A | old |\n| --- | --- |\n";
        let patch = table_patch(source, 100, 6..9, "new".into());
        assert_eq!(patch.expected, "old");
        assert_eq!(patch.range, 106..109);
        assert_eq!(patch.replacement, "new");
    }

    #[test]
    fn table_accessibility_uses_zero_based_indices_and_one_based_labels() {
        // AccessKit row/column indices are zero-based: the header is row 0 and
        // the first data row is row 1.
        assert_eq!(
            table_cell_accessibility(true, 0, 0),
            (gpui::Role::ColumnHeader, 0, 0)
        );
        assert_eq!(
            table_cell_accessibility(false, 2, 3),
            (gpui::Role::GridCell, 2, 3)
        );

        // The spoken label stays one-based for people.
        crate::i18n::with_lang(crate::i18n::Lang::ZhHans, || {
            assert_eq!(
                table_cell_label(0, 0, "A").to_string(),
                "第 1 行，第 1 列：A"
            );
            assert_eq!(
                table_cell_label(2, 3, "x").to_string(),
                "第 3 行，第 4 列：x"
            );
            assert_eq!(
                table_cell_label(1, 1, "").to_string(),
                "第 2 行，第 2 列：空"
            );
        });
    }

    #[test]
    fn insertion_patch_has_an_empty_expected_snapshot() {
        let source = "| A |\n| --- |\n";
        let patch = table_patch(source, 40, 5..5, "| x |\n".into());
        assert_eq!(patch.expected, "");
        assert_eq!(patch.range, 45..45);
    }

    // -----------------------------------------------------------------------
    // Formatting actions must not reach the document (H2)
    // -----------------------------------------------------------------------

    /// Mirrors the Inkling root's Format*/InsertTable handlers so a leak past
    /// the cell editor is observable.
    struct FormatProbe {
        editor: Entity<CellEditor>,
        document_bold: Rc<SlotCell<usize>>,
        document_link: Rc<SlotCell<usize>>,
        document_table: Rc<SlotCell<usize>>,
    }

    impl Render for FormatProbe {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .key_context("Inkling")
                .size_full()
                .on_action(cx.listener(|this, _: &crate::actions::FormatBold, _, _| {
                    this.document_bold.set(this.document_bold.get() + 1);
                }))
                .on_action(cx.listener(|this, _: &FormatLink, _, _| {
                    this.document_link.set(this.document_link.get() + 1);
                }))
                .on_action(cx.listener(|this, _: &crate::actions::InsertTable, _, _| {
                    this.document_table.set(this.document_table.get() + 1);
                }))
                .child(self.editor.clone())
        }
    }

    #[test]
    fn cell_editor_format_shortcuts_stay_local_and_never_reach_the_document() {
        let mut app = TestAppContext::single();
        app.update(crate::app::bind_keys);
        let document_bold = Rc::new(SlotCell::new(0));
        let document_link = Rc::new(SlotCell::new(0));
        let document_table = Rc::new(SlotCell::new(0));
        let bold_counter = document_bold.clone();
        let link_counter = document_link.clone();
        let table_counter = document_table.clone();
        let (view, cx) = app.add_window_view(move |window, cx| {
            let editor = cx.new(|cx| CellEditor::new(window, cx));
            FormatProbe {
                editor,
                document_bold: bold_counter,
                document_link: link_counter,
                document_table: table_counter,
            }
        });
        let cell = view.read_with(&cx.cx, |probe, _| probe.editor.clone());
        cx.update_window_entity(&view, |probe, window, cx| {
            window.activate_window();
            probe.editor.update(cx, |editor, cx| {
                editor.set_text("hi".to_owned(), cx);
                editor.focus(window, cx);
            });
        });
        cx.run_until_parked();

        let reselect = |cx: &mut VisualTestContext| {
            cx.update_window_entity(&cell, |editor, window, cx| {
                editor.set_text("hi".to_owned(), cx);
                EntityInputHandler::set_selected_text_range(editor, 0..2, window, cx);
            });
            draw(cx);
        };

        for (keystroke, expected) in [
            ("cmd-b", "**hi**"),
            ("cmd-i", "*hi*"),
            ("cmd-e", "`hi`"),
            ("cmd-shift-x", "~~hi~~"),
        ] {
            reselect(cx);
            cx.simulate_keystrokes(keystroke);
            draw(cx);
            cell.read_with(&cx.cx, |editor, _| {
                assert_eq!(editor.text(), expected, "{keystroke} wraps inside the cell");
            });
        }

        // Cmd/Ctrl+K and Cmd/Ctrl+Alt+T share a key with an Inkling-root
        // fallback; both must be consumed by the cell.
        reselect(cx);
        cx.simulate_keystrokes("cmd-k");
        draw(cx);
        cell.read_with(&cx.cx, |editor, _| assert_eq!(editor.text(), "hi"));
        reselect(cx);
        cx.simulate_keystrokes("cmd-alt-t");
        draw(cx);
        cell.read_with(&cx.cx, |editor, _| assert_eq!(editor.text(), "hi"));

        assert_eq!(document_bold.get(), 0, "FormatBold must not run");
        assert_eq!(document_link.get(), 0, "FormatLink must not run");
        assert_eq!(document_table.get(), 0, "InsertTable must not run");
    }

    // -----------------------------------------------------------------------
    // Menu / command-palette document actions must stay in the cell (M3)
    // -----------------------------------------------------------------------

    /// Records every document-level action a menu item or palette command
    /// would dispatch. A focused cell must consume all of them before they
    /// bubble up to this root probe.
    struct DocumentActionProbe {
        editor: Entity<CellEditor>,
        reached: Rc<RefCell<Vec<&'static str>>>,
    }

    impl Render for DocumentActionProbe {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .key_context("Inkling")
                .size_full()
                .on_action(cx.listener(|this, _: &FormatBold, _, _| {
                    this.reached.borrow_mut().push("FormatBold");
                }))
                .on_action(cx.listener(|this, _: &FormatItalic, _, _| {
                    this.reached.borrow_mut().push("FormatItalic");
                }))
                .on_action(cx.listener(|this, _: &FormatStrike, _, _| {
                    this.reached.borrow_mut().push("FormatStrike");
                }))
                .on_action(cx.listener(|this, _: &FormatCode, _, _| {
                    this.reached.borrow_mut().push("FormatCode");
                }))
                .on_action(cx.listener(|this, _: &UndoDocument, _, _| {
                    this.reached.borrow_mut().push("UndoDocument");
                }))
                .on_action(cx.listener(|this, _: &RedoDocument, _, _| {
                    this.reached.borrow_mut().push("RedoDocument");
                }))
                .on_action(cx.listener(|this, _: &DocumentInsertTable, _, _| {
                    this.reached.borrow_mut().push("InsertTable");
                }))
                .on_action(cx.listener(|this, _: &Heading1, _, _| {
                    this.reached.borrow_mut().push("Heading1");
                }))
                .on_action(cx.listener(|this, _: &Heading2, _, _| {
                    this.reached.borrow_mut().push("Heading2");
                }))
                .on_action(cx.listener(|this, _: &Heading3, _, _| {
                    this.reached.borrow_mut().push("Heading3");
                }))
                .on_action(cx.listener(|this, _: &Quote, _, _| {
                    this.reached.borrow_mut().push("Quote");
                }))
                .on_action(cx.listener(|this, _: &BulletList, _, _| {
                    this.reached.borrow_mut().push("BulletList");
                }))
                .on_action(cx.listener(|this, _: &NumberedList, _, _| {
                    this.reached.borrow_mut().push("NumberedList");
                }))
                .on_action(cx.listener(|this, _: &TaskList, _, _| {
                    this.reached.borrow_mut().push("TaskList");
                }))
                .on_action(cx.listener(|this, _: &InsertImage, _, _| {
                    this.reached.borrow_mut().push("InsertImage");
                }))
                .on_action(cx.listener(|this, _: &PasteImage, _, _| {
                    this.reached.borrow_mut().push("PasteImage");
                }))
                .on_action(cx.listener(|this, _: &EditImageProperties, _, _| {
                    this.reached.borrow_mut().push("EditImageProperties");
                }))
                .child(self.editor.clone())
        }
    }

    #[test]
    fn menu_and_palette_document_actions_stay_local_in_a_cell() {
        let mut app = TestAppContext::single();
        app.update(crate::editor::bind_keys);
        let reached = Rc::new(RefCell::new(Vec::new()));
        let reached_by_probe = reached.clone();
        let (view, cx) = app.add_window_view(move |window, cx| {
            let editor = cx.new(|cx| CellEditor::new(window, cx));
            DocumentActionProbe {
                editor,
                reached: reached_by_probe,
            }
        });
        let cell = view.read_with(&cx.cx, |probe, _| probe.editor.clone());
        cx.update_window_entity(&view, |probe, window, cx| {
            window.activate_window();
            probe.editor.update(cx, |editor, cx| {
                editor.set_text("hi".to_owned(), cx);
                editor.focus(window, cx);
            });
        });
        cx.run_until_parked();
        draw(cx);

        let select_cell = |cx: &mut VisualTestContext| {
            cx.update_window_entity(&cell, |editor, window, cx| {
                editor.set_text("hi".to_owned(), cx);
                EntityInputHandler::set_selected_text_range(editor, 0..2, window, cx);
                editor.focus(window, cx);
            });
            draw(cx);
        };

        // Menus dispatch these actions straight at the focused node instead of
        // going through the `"Editor"` key bindings, so this is the real
        // menu/palette path.
        select_cell(cx);
        cx.dispatch_action(FormatBold);
        draw(cx);
        cell.read_with(&cx.cx, |editor, _| assert_eq!(editor.text(), "**hi**"));

        select_cell(cx);
        cx.dispatch_action(FormatItalic);
        draw(cx);
        cell.read_with(&cx.cx, |editor, _| assert_eq!(editor.text(), "*hi*"));

        select_cell(cx);
        cx.dispatch_action(FormatStrike);
        draw(cx);
        cell.read_with(&cx.cx, |editor, _| assert_eq!(editor.text(), "~~hi~~"));

        select_cell(cx);
        cx.dispatch_action(FormatCode);
        draw(cx);
        cell.read_with(&cx.cx, |editor, _| assert_eq!(editor.text(), "`hi`"));

        // Insert Table must be consumed: a cell cannot nest a table.
        select_cell(cx);
        cx.dispatch_action(DocumentInsertTable);
        draw(cx);
        cell.read_with(&cx.cx, |editor, _| assert_eq!(editor.text(), "hi"));

        // Heading/list/quote are block-level document commands and equally
        // meaningless inside a single-line cell.
        select_cell(cx);
        cx.dispatch_action(Heading1);
        cx.dispatch_action(Heading2);
        cx.dispatch_action(Heading3);
        cx.dispatch_action(Quote);
        cx.dispatch_action(BulletList);
        cx.dispatch_action(NumberedList);
        cx.dispatch_action(TaskList);
        draw(cx);
        cell.read_with(&cx.cx, |editor, _| assert_eq!(editor.text(), "hi"));

        // Edit > Undo/Redo map to the cell's local history, not the document.
        cx.update_window_entity(&cell, |editor, window, cx| {
            editor.set_text("hi".to_owned(), cx);
            editor.set_cursor(2, cx);
            editor.focus(window, cx);
        });
        draw(cx);
        cx.simulate_keystrokes("backspace");
        draw(cx);
        cell.read_with(&cx.cx, |editor, _| assert_eq!(editor.text(), "h"));
        cx.dispatch_action(UndoDocument);
        draw(cx);
        cell.read_with(&cx.cx, |editor, _| assert_eq!(editor.text(), "hi"));
        cx.dispatch_action(RedoDocument);
        draw(cx);
        cell.read_with(&cx.cx, |editor, _| assert_eq!(editor.text(), "h"));

        // Image document commands have no meaning inside a cell either.
        cx.update_window_entity(&cell, |editor, window, cx| {
            editor.set_text("hi".to_owned(), cx);
            editor.set_cursor(2, cx);
            editor.focus(window, cx);
        });
        draw(cx);
        cx.dispatch_action(InsertImage);
        cx.dispatch_action(PasteImage);
        cx.dispatch_action(EditImageProperties);
        draw(cx);
        cell.read_with(&cx.cx, |editor, _| assert_eq!(editor.text(), "hi"));

        assert!(
            reached.borrow().is_empty(),
            "document actions leaked past the cell: {:?}",
            reached.borrow()
        );
    }

    // -----------------------------------------------------------------------
    // Cell-local undo/copy/cut edge cases (L13)
    // -----------------------------------------------------------------------

    #[test]
    fn cell_editor_boundary_deletes_do_not_create_undo_steps() {
        let mut app = TestAppContext::single();
        app.update(crate::editor::bind_keys);
        let (view, cx) = open_cell("hi", 0, &mut app);

        // Delete the first character, then undo it: redo now holds one entry.
        cx.simulate_keystrokes("delete");
        draw(cx);
        view.read_with(&cx.cx, |editor, _| assert_eq!(editor.text(), "i"));
        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.text(), "hi");
            assert_eq!(editor.undo_stack.len(), 0);
            assert_eq!(editor.redo_stack.len(), 1);
        });

        // Backspace at the start of the cell is a no-op: it must not push an
        // empty undo step or discard redo.
        cx.simulate_keystrokes("backspace");
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.text(), "hi");
            assert_eq!(editor.undo_stack.len(), 0);
            assert_eq!(editor.redo_stack.len(), 1);
        });

        // Delete at the end is symmetric.
        cx.update_window_entity(&view, |editor, window, cx| {
            editor.set_cursor(2, cx);
            editor.focus(window, cx);
        });
        draw(cx);
        cx.simulate_keystrokes("delete");
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.text(), "hi");
            assert_eq!(editor.undo_stack.len(), 0);
            assert_eq!(editor.redo_stack.len(), 1);
        });

        // The preserved redo entry still replays the original delete.
        cx.simulate_keystrokes("cmd-shift-z");
        draw(cx);
        view.read_with(&cx.cx, |editor, _| assert_eq!(editor.text(), "i"));
    }

    #[test]
    fn cell_editor_copy_without_selection_copies_the_cell_but_cut_is_a_noop() {
        let mut app = TestAppContext::single();
        app.update(crate::editor::bind_keys);
        let (view, cx) = open_cell("cell", 4, &mut app);
        cx.write_to_clipboard(ClipboardItem::new_string("sentinel".to_owned()));
        draw(cx);

        // Cut with a collapsed selection must not delete the whole cell.
        cx.simulate_keystrokes("cmd-x");
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.text(), "cell");
            assert_eq!(editor.undo_stack.len(), 0);
        });
        assert_eq!(
            cx.read_from_clipboard().unwrap().text().unwrap(),
            "sentinel",
            "cut with no selection must not touch the clipboard"
        );

        // Copy with a collapsed selection keeps whole-cell copy semantics; it
        // is non-destructive, so it is deliberately not a no-op.
        cx.simulate_keystrokes("cmd-c");
        assert_eq!(
            cx.read_from_clipboard().unwrap().text().unwrap(),
            "cell",
            "copy with no selection copies the whole cell"
        );
    }

    // -----------------------------------------------------------------------
    // Caret/selection state and multi-click selection (M3)
    // -----------------------------------------------------------------------

    #[test]
    fn cell_editor_double_click_selects_word_and_triple_click_selects_cell() {
        let mut app = TestAppContext::single();
        app.update(crate::editor::bind_keys);
        let (view, cx) = open_cell("alpha beta", "alpha beta".len(), &mut app);
        let bounds = view.read_with(&cx.cx, |editor, _| {
            editor
                .bounds_slot
                .get()
                .expect("the cell must have been laid out by draw")
        });
        let width = bounds.size.width / px(1.);
        let height = bounds.size.height / px(1.);
        let position = point(
            bounds.origin.x + px(width * 0.75),
            bounds.origin.y + px(height * 0.5),
        );

        cx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position,
            modifiers: Modifiers::default(),
            click_count: 2,
            first_mouse: false,
        });
        cx.simulate_event(MouseUpEvent {
            button: MouseButton::Left,
            position,
            modifiers: Modifiers::default(),
            click_count: 2,
        });
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.selection(), 6..10, "double-click selects the word");
            assert!(!editor.dragging_selection);
        });

        cx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position,
            modifiers: Modifiers::default(),
            click_count: 3,
            first_mouse: false,
        });
        cx.simulate_event(MouseUpEvent {
            button: MouseButton::Left,
            position,
            modifiers: Modifiers::default(),
            click_count: 3,
        });
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(
                editor.selection(),
                0.."alpha beta".len(),
                "triple-click selects the whole cell"
            );
        });
    }

    // -----------------------------------------------------------------------
    // IME multi-step composition (M3b)
    // -----------------------------------------------------------------------

    #[test]
    fn ime_multi_step_preedit_cancels_to_text_before_composition() {
        let mut app = TestAppContext::single();
        app.update(crate::editor::bind_keys);
        let (view, cx) = open_cell("", 0, &mut app);

        cx.update_window_entity(&view, |editor, window, cx| {
            EntityInputHandler::replace_and_mark_text_in_range(
                editor,
                None,
                "p",
                Some(1..1),
                window,
                cx,
            );
        });
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.text(), "p");
            assert_eq!(editor.preedit, Some((0..1, String::new())));
            assert!(editor.is_composing());
        });

        // AppKit sends the current marked range on the second update. The
        // original snapshot must NOT be replaced with the previous preedit.
        cx.update_window_entity(&view, |editor, window, cx| {
            EntityInputHandler::replace_and_mark_text_in_range(
                editor,
                Some(0..1),
                "pin",
                Some(3..3),
                window,
                cx,
            );
        });
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.text(), "pin");
            assert_eq!(
                editor.preedit,
                Some((0..3, String::new())),
                "original must stay the text from before the composition"
            );
        });

        cx.update_window_entity(&view, |editor, _window, cx| editor.cancel_composition(cx));
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.text(), "");
            assert!(!editor.is_composing());
            assert!(
                editor.undo_stack.is_empty(),
                "a cancelled composition leaves no undo step"
            );
        });
    }

    #[test]
    fn ime_empty_marked_text_cancels_the_active_composition() {
        let mut app = TestAppContext::single();
        app.update(crate::editor::bind_keys);
        let (view, cx) = open_cell("", 0, &mut app);
        cx.update_window_entity(&view, |editor, window, cx| {
            EntityInputHandler::replace_and_mark_text_in_range(
                editor,
                None,
                "p",
                Some(1..1),
                window,
                cx,
            );
        });
        assert!(view.read_with(&cx.cx, |editor, _| editor.is_composing()));

        cx.update_window_entity(&view, |editor, window, cx| {
            EntityInputHandler::replace_and_mark_text_in_range(
                editor,
                Some(0..1),
                "",
                Some(0..0),
                window,
                cx,
            );
        });
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert!(!editor.is_composing());
            assert_eq!(editor.text(), "");
        });
    }

    // -----------------------------------------------------------------------
    // Table surface probe for focus/undo/keymap regressions
    // -----------------------------------------------------------------------

    struct TableProbe {
        table: Entity<TableView>,
        focus_nexts: Rc<SlotCell<usize>>,
        focus_previouss: Rc<SlotCell<usize>>,
    }

    type TableProbeParts<'a> = (
        Entity<TableProbe>,
        &'a mut VisualTestContext,
        Rc<SlotCell<usize>>,
        Rc<SlotCell<usize>>,
    );

    impl Render for TableProbe {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .key_context("Inkling")
                .size_full()
                .on_action(cx.listener(|this, _: &FocusNext, _, _| {
                    this.focus_nexts.set(this.focus_nexts.get() + 1);
                }))
                .on_action(cx.listener(|this, _: &FocusPrevious, _, _| {
                    this.focus_previouss.set(this.focus_previouss.get() + 1);
                }))
                .child(self.table.clone())
        }
    }

    fn open_table_probe<'a>(
        document: &str,
        selected: (usize, usize),
        app: &'a mut TestAppContext,
    ) -> TableProbeParts<'a> {
        let at = document.find('|').expect("document contains a table");
        let layout = find_table(document, at).expect("table parses");
        let source = document[layout.range.clone()].to_owned();
        let base = layout.range.start;
        let mut local = find_table(&source, 0).expect("local table parses");
        local.range = 0..source.len();
        let focus_nexts = Rc::new(SlotCell::new(0));
        let focus_previouss = Rc::new(SlotCell::new(0));
        let nexts = focus_nexts.clone();
        let previouss = focus_previouss.clone();
        let (view, cx) = app.add_window_view(move |window, cx| {
            window.activate_window();
            let table =
                cx.new(|cx| TableView::from_parsed(window, cx, source, base, local, selected));
            TableProbe {
                table,
                focus_nexts: nexts,
                focus_previouss: previouss,
            }
        });
        cx.run_until_parked();
        draw(cx);
        (view, cx, focus_nexts, focus_previouss)
    }

    // M3c: committing via `perform()` must reset the cell-local history.
    #[test]
    fn table_perform_alignment_clears_cell_undo_history() {
        let mut app = TestAppContext::single();
        app.update(crate::editor::bind_keys);
        let document = "| A | B |\n| --- | --- |\n| one | two |\n";
        let (view, cx, _, _) = open_table_probe(document, (1, 0), &mut app);
        let table = view.read_with(&cx.cx, |probe, _| probe.table.clone());
        let cell = table.read_with(&cx.cx, |table, _| table.cell_editor_for_test());

        // Drive the same EntityInputHandler path a keystroke uses, without
        // depending on the window input-handler plumbing in this probe.
        cx.update_window_entity(&cell, |editor, window, cx| {
            EntityInputHandler::replace_text_in_range(editor, None, "X", window, cx);
        });
        draw(cx);
        cell.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.text(), "oneX");
            assert!(
                !editor.undo_stack.is_empty(),
                "typing recorded an undo step"
            );
        });

        cx.update_window_entity(&view, |probe, window, cx| {
            probe.table.update(cx, |table, cx| {
                assert!(table.perform(TableOp::AlignCenter, window, cx));
            });
        });
        draw(cx);
        cell.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.text(), "oneX", "the committed baseline is reloaded");
            assert!(
                editor.undo_stack.is_empty(),
                "the commit must drop the cell-local history"
            );
        });

        // Cell-local Cmd+Z can no longer resurrect the pre-commit text.
        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        cell.read_with(&cx.cx, |editor, _| assert_eq!(editor.text(), "oneX"));

        // Switching cells must not push the stale text back to the document.
        cx.simulate_keystrokes("tab");
        draw(cx);
        cx.simulate_keystrokes("shift-tab");
        draw(cx);
        cell.read_with(&cx.cx, |editor, _| assert_eq!(editor.text(), "oneX"));
        table.read_with(&cx.cx, |table, _| {
            assert!(
                table.source().contains("| oneX | two |"),
                "the aligned table keeps the committed cell: {}",
                table.source()
            );
        });
    }

    // L15: Alt+Left/Right must move a column, not run WordLeft/Right.
    #[test]
    fn table_alt_arrows_move_columns_before_word_motion() {
        let mut app = TestAppContext::single();
        app.update(crate::editor::bind_keys);
        let document = "| A | B |\n| --- | --- |\n| one | two |\n";
        let (view, cx, _, _) = open_table_probe(document, (1, 0), &mut app);

        cx.simulate_keystrokes("alt-right");
        draw(cx);
        let (selected, source, cell_text) = view.read_with(&cx.cx, |probe, app| {
            let table = probe.table.read(app);
            let cell_text = table.cell_editor.read(app).text().to_owned();
            (table.selected, table.source().to_owned(), cell_text)
        });
        assert_eq!(
            selected,
            (1, 1),
            "Alt+Right moves the column, not the caret"
        );
        assert!(
            source.starts_with("| B | A |"),
            "columns must be swapped: {source}"
        );
        assert_eq!(cell_text, "one", "no word motion happened inside the cell");
    }

    // L16: Tab/Shift+Tab must navigate cells before the global FocusNext.
    #[test]
    fn table_tab_navigates_cells_before_global_focus_next() {
        let mut app = TestAppContext::single();
        app.update(|app| {
            crate::editor::bind_keys(app);
            // Mirror the production context-less global bindings, which tie
            // with the deepest `"Editor"` predicate. The later table binding
            // must still win, and the TableView handler is the safety net.
            app.bind_keys([
                KeyBinding::new("tab", FocusNext, None),
                KeyBinding::new("shift-tab", FocusPrevious, None),
            ]);
        });
        let document = "| A | B |\n| --- | --- |\n| one | two |\n";
        let (view, cx, focus_nexts, focus_previouss) = open_table_probe(document, (1, 0), &mut app);
        let table = view.read_with(&cx.cx, |probe, _| probe.table.clone());

        cx.simulate_keystrokes("tab");
        draw(cx);
        assert_eq!(
            table.read_with(&cx.cx, |table, _| table.selected),
            (1, 1),
            "Tab moves to the next cell"
        );
        assert_eq!(focus_nexts.get(), 0, "global FocusNext must not run");

        cx.simulate_keystrokes("shift-tab");
        draw(cx);
        assert_eq!(
            table.read_with(&cx.cx, |table, _| table.selected),
            (1, 0),
            "Shift+Tab moves back"
        );
        assert_eq!(
            focus_previouss.get(),
            0,
            "global FocusPrevious must not run"
        );
    }

    // M3b at the surface level: the first Escape cancels the full composition
    // and restores the pre-composition cell text.
    #[test]
    fn table_escape_cancels_multi_step_composition_before_commit() {
        let mut app = TestAppContext::single();
        let document = "| A | B |\n| --- | --- |\n| one | two |\n";
        let (view, cx, _, _) = open_table_probe(document, (1, 0), &mut app);
        let table = view.read_with(&cx.cx, |probe, _| probe.table.clone());
        let cell = table.read_with(&cx.cx, |table, _| table.cell_editor_for_test());

        cx.update_window_entity(&cell, |editor, window, cx| {
            EntityInputHandler::replace_and_mark_text_in_range(
                editor,
                None,
                "p",
                Some(1..1),
                window,
                cx,
            );
            EntityInputHandler::replace_and_mark_text_in_range(
                editor,
                Some(0..1),
                "pin",
                Some(3..3),
                window,
                cx,
            );
        });
        draw(cx);
        cell.read_with(&cx.cx, |editor, _| assert!(editor.is_composing()));

        cx.simulate_keystrokes("escape");
        draw(cx);
        cell.read_with(&cx.cx, |editor, _| {
            assert!(
                !editor.is_composing(),
                "the first Escape cancels composition"
            );
            assert_eq!(
                editor.text(),
                "one",
                "cancelling restores the text from before the composition"
            );
        });
    }
}
