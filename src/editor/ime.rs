//! GPUI text-input integration: IME preedit, marked text and selection.
//!
//! The editor keeps the marked byte range separate from the document so a
//! composition can be cancelled without losing the text it replaced.

use super::*;

impl EntityInputHandler for Editor {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let start = self.doc.pos_of_utf16(range_utf16.start);
        let end = self.doc.pos_of_utf16(range_utf16.end);
        actual_range.replace(self.doc.utf16_of(start)..self.doc.utf16_of(end));
        Some(self.doc.text_between(start, end))
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let selection = self.selection();
        Some(UTF16Selection {
            range: self.doc.utf16_of(selection.start)..self.doc.utf16_of(selection.end),
            reversed: self.selection_is_reversed(),
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked.as_ref().map(|marked| {
            let start = self.doc.pos_of_byte(marked.start);
            let end = self.doc.pos_of_byte(marked.end);
            self.doc.utf16_of(start)..self.doc.utf16_of(end)
        })
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.marked.is_none() && self.composition.is_some() {
            // The preedit was already emptied. Unmarking that composition
            // means the input method cancelled it, so restore the text it
            // replaced instead of deleting the selection for good.
            self.cancel_composition(window, cx);
            return;
        }
        let committed = self.composition.take().is_some();
        self.ime_index_restore = None;
        self.marked = None;
        // An input method can commit preedit text without going through
        // `replace_text_in_range`; that commit is still a Rich edit.
        self.pin_source_if_overlong(window, cx);
        window.notify_text_input_changed(&self.focus_handle);
        if committed {
            // The text stays as ordinary committed text, so persistence must
            // observe it even though no characters were replaced.
            cx.emit(Changed);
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
        if !self.editing_source_surface() {
            return;
        }
        let line_normalized = self.normalized_input(new_text);
        let new_text = line_normalized.as_ref();
        if new_text.is_empty() {
            if self.composition.is_some() {
                // A cancel may arrive as replaceText("") over the preedit.
                self.cancel_composition(window, cx);
                return;
            }
            if self.ignore_empty_input_after_cancel {
                // Cleanup tail from the cancelled composition: the restored
                // selection must survive.
                return;
            }
        } else {
            self.ignore_empty_input_after_cancel = false;
        }
        self.reveal_hidden_selection_for_edit(cx);
        let (mut start, mut end) = if let Some(range) = range_utf16 {
            (
                self.doc.pos_of_utf16(range.start),
                self.doc.pos_of_utf16(range.end),
            )
        } else if let Some(marked) = self.marked.clone() {
            (
                self.doc.pos_of_byte(marked.start),
                self.doc.pos_of_byte(marked.end),
            )
        } else {
            let selection = self.selection();
            (selection.start, selection.end)
        };
        let mut normalized = None;
        let mut table_content = None;
        if self.active_table.is_some() {
            let Some(input) = self.prepare_active_table_input(start, end, new_text) else {
                return;
            };
            start = input.start;
            end = input.end;
            table_content = Some(input.content);
            normalized = Some(input.replacement);
        }
        let append = (!new_text.is_empty())
            .then(|| self.trailing_prefix_for_input(start, end))
            .flatten();
        if let Some(prefix) = append {
            normalized = Some(format!("{prefix}{new_text}"));
        } else if self.in_trailing_paragraph && new_text.is_empty() && start == end {
            return;
        }
        let new_text = normalized.as_deref().unwrap_or(new_text);
        if start == end && new_text.is_empty() && self.active_table.is_some() {
            return;
        }

        let composition = self.composition;
        if let Some(composition) = composition
            && !self.update_composition_record(composition, start, end, new_text)
        {
            return;
        }
        let selection_before = (self.anchor, self.cursor);
        let removed = self.doc.text_between(start, end);
        self.replace_document_text(start, end, new_text, true);
        let caret = self.doc.advance(
            start,
            table_content.map_or(new_text.len(), |content| content.end),
        );
        if let Some(composition) = composition {
            if let Some(record) = self.undo.get_mut(composition.undo_index) {
                record.selection_after = (caret, caret);
                if record.inserted.is_empty()
                    && record.removed.is_empty()
                    && composition.undo_index + 1 == self.undo.len()
                {
                    self.undo.pop();
                }
            }
        } else if !(removed.is_empty() && new_text.is_empty()) {
            self.record_edit(
                EditRecord {
                    pos: start,
                    removed,
                    inserted: new_text.to_owned(),
                    selection_before,
                    selection_after: (caret, caret),
                    kind: if append.is_some() {
                        EditKind::AppendParagraph
                    } else if new_text.chars().count() == 1 {
                        EditKind::Typing
                    } else {
                        EditKind::Other
                    },
                },
                true,
            );
        }
        self.composition = None;
        self.ime_index_restore = None;
        self.marked = None;
        self.anchor = caret;
        self.cursor = caret;
        self.desired_col = None;
        self.desired_visual_x = None;
        self.revision += 1;
        self.refresh_caret_blink(window, cx);
        self.after_source_edit(window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editing_source_surface() {
            return;
        }
        let line_normalized = self.normalized_input(new_text);
        let new_text = line_normalized.as_ref();
        if new_text.is_empty() {
            if self.composition.is_some() {
                // A cancel may arrive as setMarkedText("") over the preedit.
                self.cancel_composition(window, cx);
            }
            // Empty marked text never edits ordinary document text.
            return;
        }
        self.reveal_hidden_selection_for_edit(cx);
        self.ignore_empty_input_after_cancel = false;
        let (mut start, mut end) = if let Some(range) = range_utf16 {
            (
                self.doc.pos_of_utf16(range.start),
                self.doc.pos_of_utf16(range.end),
            )
        } else if let Some(marked) = self.marked.clone() {
            (
                self.doc.pos_of_byte(marked.start),
                self.doc.pos_of_byte(marked.end),
            )
        } else {
            let selection = self.selection();
            (selection.start, selection.end)
        };
        let mut normalized = None;
        let mut table_content = None;
        if self.active_table.is_some() {
            let Some(input) = self.prepare_active_table_input(start, end, new_text) else {
                return;
            };
            if input.start == input.end && input.replacement.is_empty() {
                return;
            }
            start = input.start;
            end = input.end;
            table_content = Some(input.content);
            normalized = Some(input.replacement);
        }
        let append = self.trailing_prefix_for_input(start, end);
        if let Some(prefix) = append {
            normalized = Some(format!("{prefix}{new_text}"));
        }
        let new_text = normalized.as_deref().unwrap_or(new_text);
        let content = table_content.unwrap_or(append.map_or(0, str::len)..new_text.len());

        let base_utf16 = self.doc.utf16_of(start) + content.start;
        let selection_before = (self.anchor, self.cursor);
        if self.composition.is_none() {
            self.ime_index_restore = if !self.blocks_dirty
                && self.active_table.is_none()
                && self.fence_draft.is_none()
                && start.line == end.line
                && self.block_index_edit == Some((self.doc.edit_serial, true))
            {
                self.block_index_origin
                    .get_mut()
                    .as_ref()
                    .map(|origin| ImeIndexRestore {
                        root: origin.root.clone(),
                        edit_serial: self.doc.edit_serial,
                        line: start.line,
                    })
            } else {
                None
            };
            let removed = self.doc.text_between(start, end);
            self.record_edit(
                EditRecord {
                    pos: start,
                    removed,
                    inserted: new_text.to_owned(),
                    selection_before,
                    selection_after: (start, start),
                    kind: if append.is_some() {
                        EditKind::AppendParagraph
                    } else if content.end != new_text.len() {
                        EditKind::MaterializeTableCell
                    } else {
                        EditKind::Typing
                    },
                },
                false,
            );
            let undo_index = self.undo.len().saturating_sub(1);
            self.composition = Some(Composition { undo_index });
        } else if let Some(composition) = self.composition
            && !self.update_composition_record(composition, start, end, new_text)
        {
            return;
        }

        self.replace_document_text(start, end, new_text, true);
        let start_byte = self.doc.byte_of(start);
        self.marked = if content.is_empty() {
            None
        } else {
            Some(start_byte + content.start..start_byte + content.end)
        };
        let caret = if let Some(selected) = new_selected_range_utf16 {
            let units = new_text[content.clone()].encode_utf16().count();
            let local_start = selected.start.min(units);
            let local_end = selected.end.min(units);
            (
                self.doc.pos_of_utf16(base_utf16 + local_start),
                self.doc.pos_of_utf16(base_utf16 + local_end),
            )
        } else {
            let caret = self.doc.advance(start, content.end);
            (caret, caret)
        };
        if let Some(composition) = self.composition
            && let Some(record) = self.undo.get_mut(composition.undo_index)
        {
            record.selection_after = caret;
        }
        self.anchor = caret.0;
        self.cursor = caret.1;
        if content.end != new_text.len() {
            self.sync_table_selection_to_cursor();
        }
        self.revision += 1;
        self.refresh_caret_blink(window, cx);
        window.notify_text_input_changed(&self.focus_handle);
        window.notify_text_selection_changed(&self.focus_handle);
        self.ensure_cursor_visible();
        // Preedit bytes are transient and excluded from persistence; the host
        // must not be told that a committed source edit occurred.
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let bounds = self.last_text_bounds.unwrap_or(element_bounds);
        let start = self.doc.pos_of_utf16(range_utf16.start);
        let end = self.doc.pos_of_utf16(range_utf16.end);
        if self.trailing_prefix_for_input(start, end).is_some() {
            let x = px(self.content_metrics(bounds).0);
            let y = bounds.top() + px(PAD_Y + self.trailing_paragraph_top() - self.scroll_y);
            return Some(Bounds::new(point(x, y), size(px(0.), px(self.row_height))));
        }
        if let Some(table) = self.active_table.as_ref()
            && let Some(cell) = self.last_table_cells.iter().find(|cell| {
                cell.block_id == table.block_id
                    && cell.row == table.selected_row
                    && cell.column == table.selected_column
            })
        {
            let start_byte = self.doc.byte_of(start);
            let end_byte = self.doc.byte_of(end);
            let clamp_local = |byte: usize| {
                byte.clamp(cell.cell_range.start, cell.cell_range.end) - cell.cell_range.start
            };
            let x1 = cell.text_origin.x.max(bounds.left() + px(PAD_X))
                + cell.shaped.x_for_index(clamp_local(start_byte));
            let x2 = cell.text_origin.x.max(bounds.left() + px(PAD_X))
                + cell.shaped.x_for_index(clamp_local(end_byte));
            return Some(Bounds::from_corners(
                point(x1, cell.bounds.top()),
                point(x2.max(x1), cell.bounds.bottom()),
            ));
        }
        let (text_left, _) = self.content_metrics(bounds);
        let Some(row) = self.last_rows.iter().find(|row| row.line == start.line) else {
            let x = if start < self.cursor {
                bounds.left()
            } else {
                bounds.right()
            };
            return Some(Bounds::new(
                point(x, bounds.top()),
                size(px(0.), px(self.row_height)),
            ));
        };
        let origin_x = px(text_left + row.inset - row.scroll_x(self.scroll_x));
        let start_point = row.position_for_source_index(start.col);
        let y = bounds.top() + px(PAD_Y + row.text_top) + start_point.y;
        let end_x = if end.line == start.line {
            let end_point = row.position_for_source_index(end.col);
            if end_point.y == start_point.y {
                end_point.x
            } else if let Some(wrap) = &row.wrap {
                let visual_row = wrap.row_for_index(row.display_index(start.col));
                row.visual_x_for_index(
                    wrap,
                    visual_row,
                    wrap.end_index(visual_row, row.shaped.len()),
                )
            } else {
                start_point.x
            }
        } else {
            start_point.x
        };
        let height = if start == end {
            row.caret_height
        } else {
            row.text_height
        };
        Some(Bounds::from_corners(
            point(origin_x + start_point.x, y),
            point(origin_x + end_x.max(start_point.x), y + px(height)),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        self.last_text_bounds?;
        Some(self.point_to_utf16(point))
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ignore_empty_input_after_cancel = false;
        let mut start = self.doc.pos_of_utf16(range_utf16.start);
        let mut end = self.doc.pos_of_utf16(range_utf16.end);
        if self.trailing_prefix_for_input(start, end).is_none() {
            self.in_trailing_paragraph = false;
        }
        if let Some(cell) = self.active_table_cell_range() {
            let a = self.doc.byte_of(start).clamp(cell.start, cell.end);
            let b = self.doc.byte_of(end).clamp(a, cell.end);
            start = self.doc.pos_of_byte(a);
            end = self.doc.pos_of_byte(b);
        }
        self.anchor = start;
        self.cursor = end;
        self.refresh_caret_blink(window, cx);
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.doc.total_utf16())
    }

    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        self.editing_source_surface()
    }
}
