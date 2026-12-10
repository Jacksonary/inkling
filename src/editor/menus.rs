//! Formatting, table and image context menus.
//!
//! Menu geometry and actions live here; the editor owns the menu state so the
//! paint and hit-test paths can inspect it without cross-module locking.

use super::*;

#[derive(Clone, Copy)]
pub(super) struct TableContextMenu {
    pub(super) position: Point<Pixels>,
    pub(super) revision: u64,
    pub(super) offset: usize,
    pub(super) column_offset: usize,
    pub(super) can_delete_row: bool,
    pub(super) can_delete_column: bool,
    pub(super) native_target: Option<table_chrome::Target>,
    pub(super) native_style: Option<(table_chrome::Target, table_chrome::TableStyle)>,
    pub(super) view: TableMenuView,
}

pub(super) struct TableMenuRow {
    id: &'static str,
    label: gpui::SharedString,
    action: TableMenuAction,
    enabled: bool,
    collapse_submenu_on_hover: bool,
}

#[derive(Clone)]
pub(super) enum TableMenuAction {
    Operation(crate::tables::TableOp),
    OpenCellEditor,
    CopyMarkdown,
    DeleteTable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FormatMenuView {
    Main,
    TurnInto,
    InlineFormat,
}

#[derive(Clone, Copy)]
pub(super) enum FormatMenuAction {
    Inline(InlineFormat),
    Link,
}

#[derive(Clone, Copy)]
pub(super) struct FormatContextMenu {
    pub(super) position: Point<Pixels>,
    pub(super) revision: u64,
    pub(super) selection: (Pos, Pos),
    pub(super) view: FormatMenuView,
}

pub(super) struct ImageContextMenu {
    pub(super) position: Point<Pixels>,
    pub(super) range: Range<usize>,
    pub(super) source: SharedString,
    pub(super) revision: u64,
}

impl Editor {
    pub(super) fn on_table_context_click(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::tables::find_table;

        if self.native_table_resize.take().is_some() {
            cx.notify();
        }
        if self.native_image_resize.take().is_some() {
            cx.notify();
        }
        if self.code_language_menu.take().is_some() {
            cx.notify();
        }
        if self.table_context_menu.take().is_some() {
            cx.notify();
        }
        if self.format_context_menu.take().is_some() {
            cx.notify();
        }
        if self.image_context_menu.take().is_some() {
            cx.notify();
        }
        if !self.editing_source_surface() || !self.markdown_features_enabled() {
            return;
        }
        if self.mode == Mode::Rich
            && let Some(hit) = self.native_image_at(event.position)
        {
            self.focus_handle.focus(window, cx);
            self.end_mouse_selection();
            let mut range = hit.range;
            if hit.block && self.doc.text().as_bytes().get(range.end) == Some(&b'\n') {
                range.end += 1;
            }
            let image_start = self.doc.pos_of_byte(range.start);
            self.update_selection(image_start, image_start, window, cx);
            self.image_context_menu = Some(ImageContextMenu {
                position: event.position,
                range,
                source: hit.source,
                revision: self.source_revision(),
            });
            cx.stop_propagation();
            cx.notify();
            return;
        }
        let hit = self.table_cell_hit_at(event.position);
        let offset = if let Some(hit) = &hit {
            hit.cell_range.start
        } else if self.mode == Mode::Source
            && self
                .last_text_bounds
                .is_some_and(|bounds| bounds.contains(&event.position))
        {
            let pos = self.pos_for_point(event.position);
            if !self.doc.line(pos.line).contains('|') {
                self.open_format_context_menu(event, window, cx);
                return;
            }
            let Some(bounds) = self.last_text_bounds else {
                self.open_format_context_menu(event, window, cx);
                return;
            };
            let y = f32::from(event.position.y - bounds.top()) - PAD_Y + self.scroll_y;
            if !(0. ..self.native_content_height()).contains(&y) {
                self.open_format_context_menu(event, window, cx);
                return;
            }
            self.doc.byte_of(pos)
        } else {
            self.open_format_context_menu(event, window, cx);
            return;
        };
        let Ok(table) = find_table(&self.doc.text(), offset) else {
            self.open_format_context_menu(event, window, cx);
            return;
        };
        // Missing cells in a short data row share one source boundary. Use the
        // matching header cell for column actions and keep the clicked row for
        // row actions and the cell editor.
        let column = hit.as_ref().map(|hit| hit.column);
        self.focus_handle.focus(window, cx);
        self.end_mouse_selection();
        if let Some(hit) = &hit {
            if !self.activate_table_cell(hit, event.position, window, cx) {
                return;
            }
        } else {
            let pos = self.doc.pos_of_byte(offset);
            self.update_selection(pos, pos, window, cx);
        }
        let native_target = hit.as_ref().and_then(|hit| {
            self.last_painted_tables
                .iter()
                .find(|table| {
                    table.target.block == hit.block_id && table.target.revision == self.revision
                })
                .map(|table| table.target)
        });
        let native_style = native_target.and_then(|target| {
            self.table_chrome_block(target)?;
            let visual = self
                .native_blocks
                .visual_for_line(&self.blocks, target.header)?;
            Some((target, visual.table_metadata.style))
        });
        self.table_menu_scroll.set_offset(point(px(0.), px(0.)));
        self.submenu_scroll.set_offset(point(px(0.), px(0.)));
        self.table_context_menu = Some(self.table_context_menu_state(
            event.position,
            offset,
            column,
            &table,
            native_target,
            native_style,
        ));
        cx.stop_propagation();
        cx.notify();
    }

    /// Resolve the state shared by the Native click path and menu tests. Text
    /// source, clicked column and table bounds decide row/column availability;
    /// only a validated painted target enables Native-only operations.
    pub(super) fn table_context_menu_state(
        &self,
        position: Point<Pixels>,
        offset: usize,
        column: Option<usize>,
        table: &crate::tables::TableLayout,
        native_target: Option<table_chrome::Target>,
        native_style: Option<(table_chrome::Target, table_chrome::TableStyle)>,
    ) -> TableContextMenu {
        let column_offset = column
            .and_then(|column| table.source_row_for_data_row(0)?.cells.get(column))
            .map_or(offset, |cell| cell.range.start);
        TableContextMenu {
            position,
            revision: self.revision,
            offset,
            column_offset,
            can_delete_row: table
                .body_rows()
                .any(|row| row.range.contains(&offset) || row.range.end == offset),
            can_delete_column: table.columns > 1,
            native_target,
            native_style,
            view: TableMenuView::Main,
        }
    }

    pub(super) fn open_format_context_menu(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.markdown_features_enabled()
            || self.composition.is_some()
            || self
                .last_text_bounds
                .is_none_or(|bounds| !bounds.contains(&event.position))
        {
            return;
        }
        let pos = self.pos_for_point(event.position);
        let byte = self.doc.byte_of(pos);
        let selection = self.selection();
        let selected_start = self.doc.byte_of(selection.start);
        let selected_end = self.doc.byte_of(selection.end);
        self.focus_handle.focus(window, cx);
        self.end_mouse_selection();
        if self.native_previews_enabled() && self.active_table.is_some() {
            self.finish_active_table();
        }
        if self.has_selection()
            && ((selected_start..selected_end).contains(&byte)
                || (self.native_previews_enabled() && byte == selected_end))
        {
            window.notify_text_selection_changed(&self.focus_handle);
        } else {
            self.update_selection(pos, pos, window, cx);
        }
        self.format_context_menu = Some(FormatContextMenu {
            position: event.position,
            revision: self.revision,
            selection: (self.anchor, self.cursor),
            view: FormatMenuView::Main,
        });
        self.format_menu_scroll.set_offset(point(px(0.), px(0.)));
        self.submenu_scroll.set_offset(point(px(0.), px(0.)));
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn render_image_context_menu(
        &self,
        palette: DocumentPalette,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let menu = self.image_context_menu.as_ref()?;
        let style = markdown_style(palette);
        Some(
            gpui::deferred(
                gpui::anchored()
                    .position(menu.position)
                    .snap_to_window()
                    .child(
                        div()
                            .id("native-image-context-menu")
                            .occlude()
                            .min_w(px(140.))
                            .py_1()
                            .bg(style.popover_bg)
                            .border_1()
                            .border_color(style.popover_border)
                            .rounded(px(6.))
                            .shadow_md()
                            .cursor(CursorStyle::Arrow)
                            .text_size(px(13.))
                            .text_color(style.popover_fg)
                            .on_mouse_down_out(cx.listener(|editor, _: &MouseDownEvent, _, cx| {
                                editor.image_context_menu = None;
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .id("native-image-menu-properties")
                                    .role(Role::Button)
                                    .px_3()
                                    .py_1()
                                    .hover(move |row| row.bg(style.popover_hover))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|editor, _, _, cx| {
                                            cx.stop_propagation();
                                            let Some(menu) = editor.image_context_menu.take()
                                            else {
                                                return;
                                            };
                                            if menu.revision == editor.source_revision() {
                                                cx.emit(EditorEvent::RequestEditImage);
                                            }
                                            cx.notify();
                                        }),
                                    )
                                    .child(tr!("图片属性…", "Image Properties…")),
                            )
                            .child(
                                div()
                                    .id("native-image-menu-delete")
                                    .role(Role::Button)
                                    .debug_selector(|| "image-menu-delete".to_owned())
                                    .px_3()
                                    .py_1()
                                    .hover(move |row| row.bg(style.popover_hover))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|editor, _, window, cx| {
                                            cx.stop_propagation();
                                            if let Some(menu) = editor.image_context_menu.take()
                                                && menu.revision == editor.source_revision()
                                            {
                                                editor.replace_bytes(menu.range, "", window, cx);
                                                cx.emit(EditorEvent::ImageDeleted(menu.source));
                                            }
                                            cx.notify();
                                        }),
                                    )
                                    .child(tr!("删除图片", "Delete Image")),
                            ),
                    ),
            )
            .into_any_element(),
        )
    }

    pub(super) fn table_menu_source_bounds(
        &self,
        menu: TableContextMenu,
    ) -> Option<(usize, usize)> {
        let target = menu.native_target?;
        if !self.native_previews_enabled()
            || self.composition.is_some()
            || target.revision != self.revision
            || self.folds.row_of(target.header).is_none()
        {
            return None;
        }
        let line = self.doc.pos_of_byte(menu.offset).line;
        let block = self.blocks.block(target.block).filter(|block| {
            block.kind == blocks::BlockKind::Table
                && block.lines.start == target.header
                && block.lines.contains(&line)
        })?;
        let first_line = if self.html_image_preview_enabled.get() {
            table_chrome::marker_line(&self.blocks, block)
                .filter(|line| table_chrome::Marker::read(self.doc.line(*line)).is_some())
                .unwrap_or(block.lines.start)
        } else {
            block.lines.start
        };
        let mut start = self.doc.line_byte_start(first_line);
        if start == 0 && self.doc.line(0).starts_with('\u{feff}') {
            start += '\u{feff}'.len_utf8();
        }
        Some((start, block.source_range.end))
    }

    pub(super) fn apply_native_table_operation(
        &mut self,
        menu: TableContextMenu,
        operation: crate::tables::TableOp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(target) = menu.native_target else {
            return false;
        };
        if !self.native_previews_enabled()
            || self.composition.is_some()
            || target.revision != self.revision
            || self.folds.row_of(target.header).is_none()
        {
            return false;
        }
        let Some(block) = self.blocks.block(target.block).filter(|block| {
            block.kind == blocks::BlockKind::Table && block.lines.start == target.header
        }) else {
            return false;
        };
        let table_start = self.doc.line_byte_start(block.lines.start);
        let table_end = self.doc.line_byte_start(block.lines.end);
        if !(table_start..=table_end).contains(&menu.offset) {
            return false;
        }
        let ending = self.doc.pos_of_byte(table_end);
        let text = self
            .doc
            .text_between(Pos::new(block.lines.start, 0), ending);
        let offset = if matches!(operation, crate::tables::TableOp::InsertColumnLeft) {
            menu.column_offset
        } else {
            menu.offset
        };
        let Some(offset) = offset.checked_sub(table_start) else {
            return false;
        };
        let Ok((local, replacement)) = crate::tables::apply(&text, offset, operation) else {
            return false;
        };
        self.replace_bytes(
            table_start + local.start..table_start + local.end,
            &replacement,
            window,
            cx,
        );
        true
    }

    pub(super) fn apply_table_menu_action(
        &mut self,
        menu: TableContextMenu,
        action: TableMenuAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::tables::TableOp;

        if menu.revision != self.revision {
            return;
        }
        match action {
            TableMenuAction::Operation(operation) => {
                if matches!(
                    operation,
                    TableOp::InsertRowAbove | TableOp::DuplicateRow | TableOp::InsertColumnLeft
                ) && menu.native_target.is_some()
                {
                    self.apply_native_table_operation(menu, operation.clone(), window, cx);
                    return;
                }
                let offset = if matches!(
                    operation,
                    TableOp::InsertColumn
                        | TableOp::InsertColumnLeft
                        | TableOp::DeleteColumn
                        | TableOp::AlignLeft
                        | TableOp::AlignCenter
                        | TableOp::AlignRight
                ) {
                    menu.column_offset
                } else {
                    menu.offset
                };
                cx.emit(EditorEvent::ApplyTableOperation { operation, offset });
            }
            TableMenuAction::OpenCellEditor => cx.emit(EditorEvent::OpenTableCellEditor),
            TableMenuAction::CopyMarkdown => {
                let Some((start, end)) = self.table_menu_source_bounds(menu) else {
                    return;
                };
                let text = self.doc.text();
                let Some(copied) = text.get(start..end) else {
                    return;
                };
                let copied = copied
                    .strip_suffix("\r\n")
                    .or_else(|| copied.strip_suffix('\n'))
                    .unwrap_or(copied);
                cx.write_to_clipboard(ClipboardItem::new_string(copied.to_owned()));
            }
            TableMenuAction::DeleteTable => {
                let Some((start, end)) = self.table_menu_source_bounds(menu) else {
                    return;
                };
                self.replace_bytes(start..end, "", window, cx);
            }
        }
    }

    pub(super) fn render_table_menu_action(
        &self,
        row: TableMenuRow,
        palette: DocumentPalette,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let TableMenuRow {
            id,
            label,
            action,
            enabled,
            collapse_submenu_on_hover,
        } = row;
        let style = markdown_style(palette);
        div()
            .id(id)
            .debug_selector(move || id.to_owned())
            .role(Role::Button)
            .flex()
            .flex_none()
            .items_center()
            .h(px(CONTEXT_MENU_ROW_HEIGHT))
            .px(px(CONTEXT_MENU_ROW_PADDING_X))
            .text_color(if enabled {
                style.popover_fg
            } else {
                palette.menu_disabled_text()
            })
            .when(!enabled, |row| {
                row.aria_description(tr!("不可用", "Unavailable"))
            })
            .when(collapse_submenu_on_hover, |row| {
                row.on_hover(cx.listener(|editor, hovered: &bool, _, cx| {
                    if *hovered
                        && editor
                            .table_context_menu
                            .is_some_and(|menu| menu.view != TableMenuView::Main)
                    {
                        if let Some(menu) = &mut editor.table_context_menu {
                            menu.view = TableMenuView::Main;
                        }
                        editor.submenu_scroll.set_offset(point(px(0.), px(0.)));
                        cx.notify();
                    }
                }))
            })
            .when(enabled, |row| {
                row.hover(move |row| row.bg(style.popover_hover))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |editor, _, window, cx| {
                            cx.stop_propagation();
                            let Some(menu) = editor.table_context_menu.take() else {
                                return;
                            };
                            editor.apply_table_menu_action(menu, action.clone(), window, cx);
                            cx.notify();
                        }),
                    )
            })
            .child(label)
    }

    pub(super) fn render_table_menu_group(
        &self,
        id: &'static str,
        label: impl Into<gpui::SharedString>,
        view: TableMenuView,
        palette: DocumentPalette,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let style = markdown_style(palette);
        div()
            .id(id)
            .debug_selector(move || id.to_owned())
            .role(Role::Button)
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .h(px(CONTEXT_MENU_ROW_HEIGHT))
            .px(px(CONTEXT_MENU_ROW_PADDING_X))
            .hover(move |row| row.bg(style.popover_hover))
            .when(
                self.table_context_menu
                    .is_some_and(|menu| menu.view == view),
                |row| row.bg(style.popover_hover),
            )
            .child(label.into())
            .child("›")
            .on_hover(cx.listener(move |editor, hovered: &bool, _, cx| {
                if *hovered
                    && let Some(menu) = &mut editor.table_context_menu
                    && menu.view != view
                {
                    menu.view = view;
                    editor.submenu_scroll.set_offset(point(px(0.), px(0.)));
                    cx.notify();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |editor, _, _, cx| {
                    cx.stop_propagation();
                    let Some(menu) = &mut editor.table_context_menu else {
                        return;
                    };
                    menu.view = view;
                    editor.submenu_scroll.set_offset(point(px(0.), px(0.)));
                    cx.notify();
                }),
            )
    }

    pub(super) fn render_table_context_menu(
        &self,
        palette: DocumentPalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        use crate::tables::TableOp;

        let Some(menu) = self.table_context_menu else {
            return Vec::new();
        };
        let whole_table_target_valid = self.table_menu_source_bounds(menu).is_some();
        let style = markdown_style(palette);
        let Some(bounds) = self.last_text_bounds else {
            return Vec::new();
        };
        let viewport = window.viewport_size();
        let width = context_menu_width(bounds.size.width, 180., viewport.width);
        let height_limit = context_menu_height_limit(viewport.height);
        let natural_height = context_menu_panel_height(
            7 + usize::from(whole_table_target_valid),
            0,
            2 + usize::from(whole_table_target_valid),
        );
        let visible_height = height_limit.min(px(natural_height));
        let origin =
            snapped_context_menu_origin(menu.position, gpui::size(width, visible_height), viewport);
        let common = [
            (
                "table-context-insert-row-below",
                tr!("在下方插入行", "Insert Row Below"),
                TableMenuAction::Operation(TableOp::InsertRow),
                true,
            ),
            (
                "table-context-insert-column-right",
                tr!("在右侧插入列", "Insert Column Right"),
                TableMenuAction::Operation(TableOp::InsertColumn),
                true,
            ),
            (
                "table-context-delete-row",
                tr!("删除行", "Delete Row"),
                TableMenuAction::Operation(TableOp::DeleteRow),
                menu.can_delete_row,
            ),
            (
                "table-context-delete-column",
                tr!("删除列", "Delete Column"),
                TableMenuAction::Operation(TableOp::DeleteColumn),
                menu.can_delete_column,
            ),
        ];
        let parent_panel = div()
            .id("table-context-menu")
            .debug_selector(|| "table-context-menu".to_owned())
            .occlude()
            .w(width)
            .max_h(height_limit)
            .overflow_y_scroll()
            .track_scroll(&self.table_menu_scroll)
            .py(px(CONTEXT_MENU_PADDING))
            .bg(style.popover_bg)
            .border_1()
            .border_color(style.popover_border)
            .rounded(px(6.))
            .shadow_md()
            .cursor(CursorStyle::Arrow)
            .text_size(px(13.))
            .children(common.into_iter().map(|(id, label, action, enabled)| {
                self.render_table_menu_action(
                    TableMenuRow {
                        id,
                        label: label.into(),
                        action,
                        enabled,
                        collapse_submenu_on_hover: true,
                    },
                    palette,
                    cx,
                )
            }))
            .child(context_menu_divider(style.popover_divider))
            .child(self.render_table_menu_group(
                "table-context-row-group",
                tr!("行", "Rows"),
                TableMenuView::Rows,
                palette,
                cx,
            ))
            .child(self.render_table_menu_group(
                "table-context-column-group",
                tr!("列", "Columns"),
                TableMenuView::Columns,
                palette,
                cx,
            ))
            .child(context_menu_divider(style.popover_divider))
            .child(self.render_table_menu_group(
                "table-context-options-group",
                tr!("表格选项", "Table Options"),
                TableMenuView::Options,
                palette,
                cx,
            ))
            .when(whole_table_target_valid, |menu_root| {
                menu_root
                    .child(context_menu_divider(style.popover_divider))
                    .child(
                        div()
                            .id("table-context-delete-table")
                            .debug_selector(|| "table-context-delete-table".to_owned())
                            .role(Role::Button)
                            .flex()
                            .flex_none()
                            .items_center()
                            .h(px(CONTEXT_MENU_ROW_HEIGHT))
                            .px(px(CONTEXT_MENU_ROW_PADDING_X))
                            .text_color(style.popover_danger)
                            .hover(move |row| row.bg(style.popover_hover))
                            .on_hover(cx.listener(|editor, hovered: &bool, _, cx| {
                                if *hovered
                                    && editor
                                        .table_context_menu
                                        .is_some_and(|menu| menu.view != TableMenuView::Main)
                                {
                                    if let Some(menu) = &mut editor.table_context_menu {
                                        menu.view = TableMenuView::Main;
                                    }
                                    editor.submenu_scroll.set_offset(point(px(0.), px(0.)));
                                    cx.notify();
                                }
                            }))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |editor, _, window, cx| {
                                    cx.stop_propagation();
                                    let Some(menu) = editor.table_context_menu.take() else {
                                        return;
                                    };
                                    editor.apply_table_menu_action(
                                        menu,
                                        TableMenuAction::DeleteTable,
                                        window,
                                        cx,
                                    );
                                    cx.notify();
                                }),
                            )
                            .child(tr!("删除表格", "Delete Table")),
                    )
            });

        let child_width = context_menu_width(bounds.size.width, 180., viewport.width);
        let child_height = table_submenu_height(
            menu.view,
            whole_table_target_valid,
            menu.native_style.is_some(),
        );
        let child_height = height_limit.min(px(child_height));
        let row_top = table_menu_child_row_top(menu.view);
        let child_origin = side_flyout_position(
            origin,
            width,
            row_top,
            self.table_menu_scroll.offset().y,
            child_width,
            child_height,
            viewport,
        );
        let child_panel = (menu.view != TableMenuView::Main)
            .then(|| self.render_table_submenu(menu, viewport, palette, cx))
            .flatten();
        let parent_bounds = Bounds::new(origin, size(width, visible_height));
        let child_bounds = child_panel
            .is_some()
            .then(|| Bounds::new(child_origin, size(child_width, child_height)));
        let union = flyout_union(parent_bounds, child_bounds);
        let union_origin = union.origin;
        // The wrapper is a capture surface only. Each painted panel occludes
        // independently, while clicks in the blank corners of their union can
        // dismiss and still reach the editor underneath.
        let wrapper = gpui::deferred(
            gpui::anchored().position(union_origin).child(
                div()
                    .relative()
                    .w(union.size.width)
                    .h(union.size.height)
                    .capture_any_mouse_down(cx.listener(
                        move |editor, event: &MouseDownEvent, _, cx| {
                            if !flyout_panels_contain(event.position, parent_bounds, child_bounds)
                                && editor.table_context_menu.take().is_some()
                            {
                                cx.notify();
                            }
                        },
                    ))
                    .on_mouse_down_out(cx.listener(|editor, _: &MouseDownEvent, _, cx| {
                        if editor.table_context_menu.take().is_some() {
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .absolute()
                            .left(origin.x - union_origin.x)
                            .top(origin.y - union_origin.y)
                            .child(parent_panel),
                    )
                    .children(child_panel.map(|panel| {
                        div()
                            .absolute()
                            .left(child_origin.x - union_origin.x)
                            .top(child_origin.y - union_origin.y)
                            .child(panel)
                    })),
            ),
        )
        .into_any_element();
        vec![wrapper]
    }

    pub(super) fn render_table_submenu(
        &self,
        menu: TableContextMenu,
        viewport: gpui::Size<Pixels>,
        palette: DocumentPalette,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        use crate::tables::TableOp;

        let bounds = self.last_text_bounds?;
        let style = markdown_style(palette);
        let width = context_menu_width(bounds.size.width, 180., viewport.width);
        let height = context_menu_height_limit(viewport.height);
        let whole_table_target_valid = self.table_menu_source_bounds(menu).is_some();
        let rows = [
            (
                "table-context-insert-row-above",
                tr!("在上方插入行", "Insert Row Above"),
                TableMenuAction::Operation(TableOp::InsertRowAbove),
                true,
            ),
            (
                "table-context-duplicate-row",
                tr!("复制行", "Duplicate Row"),
                TableMenuAction::Operation(TableOp::DuplicateRow),
                true,
            ),
        ];
        let columns = [(
            "table-context-insert-column-left",
            tr!("在左侧插入列", "Insert Column Left"),
            TableMenuAction::Operation(TableOp::InsertColumnLeft),
            true,
        )];
        let options = [
            (
                "table-context-align-left",
                tr!("左对齐", "Align Left"),
                TableMenuAction::Operation(TableOp::AlignLeft),
            ),
            (
                "table-context-align-center",
                tr!("居中", "Align Center"),
                TableMenuAction::Operation(TableOp::AlignCenter),
            ),
            (
                "table-context-align-right",
                tr!("右对齐", "Align Right"),
                TableMenuAction::Operation(TableOp::AlignRight),
            ),
            (
                "table-context-copy-markdown",
                tr!("复制为 Markdown", "Copy as Markdown"),
                TableMenuAction::CopyMarkdown,
            ),
            (
                "table-context-open-cell-editor",
                tr!("打开单元格编辑器", "Open Cell Editor"),
                TableMenuAction::OpenCellEditor,
            ),
        ];
        Some(
            div()
                .id("table-context-submenu")
                .debug_selector(|| "table-context-submenu".to_owned())
                .occlude()
                .w(width)
                .max_h(height)
                .overflow_y_scroll()
                .track_scroll(&self.submenu_scroll)
                .py(px(CONTEXT_MENU_PADDING))
                .bg(style.popover_bg)
                .border_1()
                .border_color(style.popover_border)
                .rounded(px(6.))
                .shadow_md()
                .cursor(CursorStyle::Arrow)
                .text_size(px(13.))
                .when(menu.view == TableMenuView::Rows, |rows_menu| {
                    rows_menu
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .h(px(CONTEXT_MENU_SECTION_HEIGHT))
                                .px(px(CONTEXT_MENU_ROW_PADDING_X))
                                .text_size(px(11.))
                                .text_color(palette.marker)
                                .child(tr!("行操作", "Row Actions")),
                        )
                        .children(rows.into_iter().map(|(id, label, action, enabled)| {
                            self.render_table_menu_action(
                                TableMenuRow {
                                    id,
                                    label: label.into(),
                                    action,
                                    enabled,
                                    collapse_submenu_on_hover: false,
                                },
                                palette,
                                cx,
                            )
                        }))
                })
                .when(menu.view == TableMenuView::Columns, |columns_menu| {
                    columns_menu
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .h(px(CONTEXT_MENU_SECTION_HEIGHT))
                                .px(px(CONTEXT_MENU_ROW_PADDING_X))
                                .text_size(px(11.))
                                .text_color(palette.marker)
                                .child(tr!("列操作", "Column Actions")),
                        )
                        .children(columns.into_iter().map(|(id, label, action, enabled)| {
                            self.render_table_menu_action(
                                TableMenuRow {
                                    id,
                                    label: label.into(),
                                    action,
                                    enabled,
                                    collapse_submenu_on_hover: false,
                                },
                                palette,
                                cx,
                            )
                        }))
                })
                .when(menu.view == TableMenuView::Options, |options_menu| {
                    options_menu
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .h(px(CONTEXT_MENU_SECTION_HEIGHT))
                                .px(px(CONTEXT_MENU_ROW_PADDING_X))
                                .text_size(px(11.))
                                .text_color(palette.marker)
                                .child(tr!("表格选项", "Table Options")),
                        )
                        .children(options.into_iter().filter_map(|(id, label, action)| {
                            if matches!(action, TableMenuAction::CopyMarkdown)
                                && !whole_table_target_valid
                            {
                                return None;
                            }
                            Some(self.render_table_menu_action(
                                TableMenuRow {
                                    id,
                                    label: label.into(),
                                    action,
                                    enabled: true,
                                    collapse_submenu_on_hover: false,
                                },
                                palette,
                                cx,
                            ))
                        }))
                        .children(
                            menu.native_style
                                .into_iter()
                                .flat_map(|(target, current)| {
                                    use table_chrome::TableStyle;
                                    [
                                        (TableStyle::Grid, tr!("网格样式", "Grid Style")),
                                        (TableStyle::Striped, tr!("斑马纹样式", "Striped Style")),
                                        (TableStyle::Header, tr!("表头样式", "Header Style")),
                                        (TableStyle::Minimal, tr!("简洁样式", "Minimal Style")),
                                    ]
                                    .into_iter()
                                    .enumerate()
                                    .map(
                                        move |(index, (kind, label))| {
                                            (target, current, index, kind, label)
                                        },
                                    )
                                })
                                .map(|(target, current, index, kind, label)| {
                                    div()
                                        .id(("native-table-style", index))
                                        .debug_selector(move || {
                                            format!("native-table-style-{index}")
                                        })
                                        .role(Role::Button)
                                        .flex()
                                        .flex_none()
                                        .items_center()
                                        .justify_between()
                                        .h(px(CONTEXT_MENU_ROW_HEIGHT))
                                        .px(px(CONTEXT_MENU_ROW_PADDING_X))
                                        .text_color(style.popover_fg)
                                        .hover(move |row| row.bg(style.popover_hover))
                                        .child(label)
                                        .children((kind == current).then(|| div().child("✓")))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |editor, _, window, cx| {
                                                cx.stop_propagation();
                                                if editor.table_context_menu.take().is_some() {
                                                    editor.apply_table_chrome(
                                                        target,
                                                        table_chrome::Change::Style(kind),
                                                        window,
                                                        cx,
                                                    );
                                                    cx.notify();
                                                }
                                            }),
                                        )
                                }),
                        )
                })
                .into_any_element(),
        )
    }

    pub(super) fn turn_into_target(&self, menu: &FormatContextMenu) -> Option<turn_into::Target> {
        if !self.native_previews_enabled()
            || self.composition.is_some()
            || self.blocks_dirty
            || menu.revision != self.revision
            || menu.selection != (self.anchor, self.cursor)
        {
            return None;
        }
        let start = menu.selection.0.min(menu.selection.1);
        let end = menu.selection.0.max(menu.selection.1);
        let end_line = if end.col == 0 && end.line > start.line {
            end.line - 1
        } else {
            end.line
        };
        let lines = start.line..end_line + 1;
        if lines.len() > 1 {
            turn_into::multi_line_target(&self.doc, &self.blocks, lines)
        } else {
            turn_into::target(&self.doc, &self.blocks, start.line)
        }
    }

    pub(super) fn apply_turn_into(
        &mut self,
        kind: turn_into::Kind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.composition.is_some() {
            return;
        }
        let Some(menu) = self.format_context_menu.take() else {
            return;
        };
        cx.notify();
        let Some(target) = self.turn_into_target(&menu) else {
            return;
        };
        let start = menu.selection.0.min(menu.selection.1);
        let end = menu.selection.0.max(menu.selection.1);
        let end_line = if end.col == 0 && end.line > start.line {
            end.line - 1
        } else {
            end.line
        };
        let lines = start.line..end_line + 1;
        let edit = if lines.len() > 1 {
            turn_into::edit_lines(&self.doc, &self.blocks, lines, kind)
        } else {
            target.edit(&self.doc, &self.blocks, kind)
        };
        let Some(edit) = edit else {
            return;
        };
        if self.apply_source_transaction(
            edit.range,
            &edit.text,
            Some(edit.caret..edit.caret),
            EditKind::Other,
            false,
            window,
            cx,
        ) {
            self.after_source_edit(window, cx);
        }
    }

    pub(super) fn render_turn_into_flyout(
        &self,
        current: turn_into::Kind,
        viewport: gpui::Size<Pixels>,
        palette: DocumentPalette,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        // A host may open the menu programmatically before the first frame has
        // recorded text bounds. Skip the flyout rather than unwinding.
        let bounds = self.last_text_bounds?;
        let style = markdown_style(palette);
        let labels = editor_labels();
        let width = context_menu_width(bounds.size.width, 168., viewport.width);
        // Per-line conversion cannot provide Code/Math/Callout wrappers. Do not
        // offer menu items that would silently no-op for a multi-line
        // selection.
        let multi_line = self
            .format_context_menu
            .as_ref()
            .is_some_and(|menu| selection_line_range(menu.selection.0, menu.selection.1).len() > 1);
        Some(
            div()
                .id("native-turn-into-menu")
                .debug_selector(|| "native-turn-into-menu".to_owned())
                .occlude()
                .w(width)
                .max_h(context_menu_height_limit(viewport.height))
                .overflow_y_scroll()
                .track_scroll(&self.submenu_scroll)
                .py(px(CONTEXT_MENU_PADDING))
                .bg(style.popover_bg)
                .border_1()
                .border_color(style.popover_border)
                .rounded(px(6.))
                .shadow_md()
                .cursor(CursorStyle::Arrow)
                .text_size(px(13.))
                .text_color(style.popover_fg)
                .children(
                    turn_into::Kind::MENU
                        .into_iter()
                        .filter(|kind| !multi_line || turn_into::per_line_safe(*kind))
                        .enumerate()
                        .map(|(i, kind)| {
                            div()
                                .id(("native-turn-kind", i))
                                .debug_selector(move || format!("native-turn-kind-{i}"))
                                .role(Role::Button)
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_between()
                                .h(px(CONTEXT_MENU_ROW_HEIGHT))
                                .px(px(CONTEXT_MENU_ROW_PADDING_X))
                                .hover(move |row| row.bg(style.popover_hover))
                                .child(kind.label(&labels))
                                .children((kind == current).then(|| div().child("✓")))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |editor, _, window, cx| {
                                        cx.stop_propagation();
                                        editor.apply_turn_into(kind, window, cx);
                                    }),
                                )
                        }),
                )
                .into_any_element(),
        )
    }

    pub(super) fn render_format_menu_action(
        &self,
        id: &'static str,
        label: impl Into<gpui::SharedString>,
        action: FormatMenuAction,
        palette: DocumentPalette,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let style = markdown_style(palette);
        div()
            .id(id)
            .debug_selector(move || id.to_owned())
            .role(Role::Button)
            .flex()
            .flex_none()
            .items_center()
            .h(px(CONTEXT_MENU_ROW_HEIGHT))
            .px(px(CONTEXT_MENU_ROW_PADDING_X))
            .hover(move |row| row.bg(style.popover_hover))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |editor, _, window, cx| {
                    cx.stop_propagation();
                    let Some(menu) = editor.format_context_menu.take() else {
                        return;
                    };
                    if menu.revision == editor.revision
                        && menu.selection == (editor.anchor, editor.cursor)
                        && editor.composition.is_none()
                    {
                        match action {
                            FormatMenuAction::Inline(format) => {
                                editor.format_action(format, window, cx);
                            }
                            FormatMenuAction::Link => cx.emit(EditorEvent::InsertLink),
                        }
                    }
                    cx.notify();
                }),
            )
            .child(label.into())
    }

    pub(super) fn render_inline_format_flyout(
        &self,
        viewport: gpui::Size<Pixels>,
        palette: DocumentPalette,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let style = markdown_style(palette);
        let width = self.last_text_bounds.map_or(px(180.), |bounds| {
            context_menu_width(bounds.size.width, 190., viewport.width)
        });
        let rows = [
            (
                "native-format-bold",
                tr!("粗体", "Bold"),
                FormatMenuAction::Inline(InlineFormat::Bold),
            ),
            (
                "native-format-italic",
                tr!("斜体", "Italic"),
                FormatMenuAction::Inline(InlineFormat::Italic),
            ),
            (
                "native-format-strike",
                tr!("删除线", "Strikethrough"),
                FormatMenuAction::Inline(InlineFormat::Strike),
            ),
            (
                "native-format-code",
                tr!("行内代码", "Inline Code"),
                FormatMenuAction::Inline(InlineFormat::Code),
            ),
            (
                "native-format-link",
                tr!("链接", "Link"),
                FormatMenuAction::Link,
            ),
        ];
        div()
            .id("native-inline-format-menu")
            .debug_selector(|| "native-inline-format-menu".to_owned())
            .occlude()
            .w(width)
            .max_h(context_menu_height_limit(viewport.height))
            .overflow_y_scroll()
            .track_scroll(&self.submenu_scroll)
            .py(px(CONTEXT_MENU_PADDING))
            .bg(style.popover_bg)
            .border_1()
            .border_color(style.popover_border)
            .rounded(px(6.))
            .shadow_md()
            .cursor(CursorStyle::Arrow)
            .text_size(px(13.))
            .text_color(style.popover_fg)
            .children(rows.into_iter().map(|(id, label, action)| {
                self.render_format_menu_action(id, label, action, palette, cx)
            }))
            .when(self.text_color_selection().is_some(), |menu| {
                menu.child(context_menu_divider(style.popover_divider))
                    .child(self.render_text_colors(palette, cx))
            })
            .into_any_element()
    }

    pub(super) fn render_format_context_menu(
        &self,
        palette: DocumentPalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        let Some(menu) = self.format_context_menu.as_ref() else {
            return Vec::new();
        };
        let target = self.turn_into_target(menu);
        let has_selection = self.has_selection();
        let style = markdown_style(palette);
        let viewport = window.viewport_size();
        let width = self.last_text_bounds.map_or(px(180.), |bounds| {
            context_menu_width(bounds.size.width, 190., viewport.width)
        });
        let height_limit = context_menu_height_limit(viewport.height);
        type Invoke = fn(&mut Editor, &mut Window, &mut Context<Editor>);
        let clipboard_actions = if self.native_previews_enabled() {
            let actions: [(_, _, Invoke, _); 3] = [
                (
                    "native-menu-cut",
                    tr!("剪切", "Cut"),
                    |e, w, cx| e.cut(&Cut, w, cx),
                    has_selection,
                ),
                (
                    "native-menu-copy",
                    tr!("复制", "Copy"),
                    |e, w, cx| e.copy(&Copy, w, cx),
                    has_selection,
                ),
                (
                    "native-menu-paste",
                    tr!("粘贴", "Paste"),
                    |e, w, cx| e.paste(&Paste, w, cx),
                    true,
                ),
            ];
            actions
                .into_iter()
                .filter(|(_, _, _, enabled)| *enabled)
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let layout =
            FormatMenuLayout::new(clipboard_actions.len(), target.is_some(), has_selection);
        let visible_height = height_limit.min(px(layout.natural_height()));
        let origin =
            snapped_context_menu_origin(menu.position, gpui::size(width, visible_height), viewport);
        let parent_panel = div()
            .id("native-format-context-menu")
            .debug_selector(|| "native-format-context-menu".to_owned())
            .occlude()
            .w(width)
            .max_h(height_limit)
            .overflow_y_scroll()
            .track_scroll(&self.format_menu_scroll)
            .py(px(CONTEXT_MENU_PADDING))
            .bg(style.popover_bg)
            .border_1()
            .border_color(style.popover_border)
            .rounded(px(6.))
            .shadow_md()
            .cursor(CursorStyle::Arrow)
            .text_size(px(13.))
            .text_color(style.popover_fg)
            .when(self.native_previews_enabled(), |menu_root| {
                menu_root
                    .children(clipboard_actions.iter().map(|(id, label, action, _)| {
                        let id = *id;
                        let label = *label;
                        let action = *action;
                        div()
                            .id(id)
                            .debug_selector(move || id.to_owned())
                            .role(Role::Button)
                            .flex()
                            .items_center()
                            .h(px(CONTEXT_MENU_ROW_HEIGHT))
                            .px(px(CONTEXT_MENU_ROW_PADDING_X))
                            .hover(move |row| row.bg(style.popover_hover))
                            .on_hover(cx.listener(|editor, hovered: &bool, _, cx| {
                                if *hovered
                                    && editor
                                        .format_context_menu
                                        .as_ref()
                                        .is_some_and(|menu| menu.view != FormatMenuView::Main)
                                {
                                    if let Some(menu) = &mut editor.format_context_menu {
                                        menu.view = FormatMenuView::Main;
                                    }
                                    editor.submenu_scroll.set_offset(point(px(0.), px(0.)));
                                    cx.notify();
                                }
                            }))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |editor, _, window, cx| {
                                    cx.stop_propagation();
                                    let Some(menu) = editor.format_context_menu.take() else {
                                        return;
                                    };
                                    if menu.revision == editor.revision
                                        && menu.selection == (editor.anchor, editor.cursor)
                                    {
                                        action(editor, window, cx);
                                    }
                                    cx.notify();
                                }),
                            )
                            .child(label)
                    }))
                    .child(context_menu_divider(style.popover_divider))
            })
            .when(target.is_some(), |menu_root| {
                menu_root.child(
                    div()
                        .id("native-turn-into")
                        .debug_selector(|| "native-turn-into".to_owned())
                        .role(Role::Button)
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .h(px(CONTEXT_MENU_ROW_HEIGHT))
                        .px(px(CONTEXT_MENU_ROW_PADDING_X))
                        .hover(move |row| row.bg(style.popover_hover))
                        .when(
                            self.format_context_menu
                                .as_ref()
                                .is_some_and(|menu| menu.view == FormatMenuView::TurnInto),
                            |row| row.bg(style.popover_hover),
                        )
                        .child(tr!("转换为", "Turn into"))
                        .child("›")
                        .on_hover(cx.listener(|editor, hovered: &bool, _, cx| {
                            if *hovered
                                && let Some(menu) = &mut editor.format_context_menu
                                && menu.view != FormatMenuView::TurnInto
                                && menu.revision == editor.revision
                                && menu.selection == (editor.anchor, editor.cursor)
                            {
                                menu.view = FormatMenuView::TurnInto;
                                editor.submenu_scroll.set_offset(point(px(0.), px(0.)));
                                cx.notify();
                            }
                        }))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|editor, _, _, cx| {
                                cx.stop_propagation();
                                editor.open_format_submenu(FormatMenuView::TurnInto, cx);
                            }),
                        ),
                )
            })
            .when(has_selection, |menu_root| {
                menu_root.child(
                    div()
                        .id("native-inline-format")
                        .debug_selector(|| "native-inline-format".to_owned())
                        .role(Role::Button)
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .h(px(CONTEXT_MENU_ROW_HEIGHT))
                        .px(px(CONTEXT_MENU_ROW_PADDING_X))
                        .hover(move |row| row.bg(style.popover_hover))
                        .when(
                            self.format_context_menu
                                .as_ref()
                                .is_some_and(|menu| menu.view == FormatMenuView::InlineFormat),
                            |row| row.bg(style.popover_hover),
                        )
                        .child(tr!("行内格式", "Inline formatting"))
                        .child("›")
                        .on_hover(cx.listener(|editor, hovered: &bool, _, cx| {
                            if *hovered
                                && let Some(menu) = &mut editor.format_context_menu
                                && menu.view != FormatMenuView::InlineFormat
                                && menu.revision == editor.revision
                                && menu.selection == (editor.anchor, editor.cursor)
                            {
                                menu.view = FormatMenuView::InlineFormat;
                                editor.submenu_scroll.set_offset(point(px(0.), px(0.)));
                                cx.notify();
                            }
                        }))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|editor, _, _, cx| {
                                cx.stop_propagation();
                                editor.open_format_submenu(FormatMenuView::InlineFormat, cx);
                            }),
                        ),
                )
            })
            .child(context_menu_divider(style.popover_divider))
            .child(
                div()
                    .id("native-insert-image")
                    .debug_selector(|| "native-insert-image".to_owned())
                    .role(Role::Button)
                    .flex()
                    .items_center()
                    .h(px(CONTEXT_MENU_ROW_HEIGHT))
                    .px(px(CONTEXT_MENU_ROW_PADDING_X))
                    .hover(move |row| row.bg(style.popover_hover))
                    .on_hover(cx.listener(|editor, hovered: &bool, _, cx| {
                        if *hovered
                            && editor
                                .format_context_menu
                                .as_ref()
                                .is_some_and(|menu| menu.view != FormatMenuView::Main)
                        {
                            if let Some(menu) = &mut editor.format_context_menu {
                                menu.view = FormatMenuView::Main;
                            }
                            editor.submenu_scroll.set_offset(point(px(0.), px(0.)));
                            cx.notify();
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|editor, _, _, cx| {
                            cx.stop_propagation();
                            let Some(menu) = editor.format_context_menu.take() else {
                                return;
                            };
                            if menu.revision == editor.revision
                                && menu.selection == (editor.anchor, editor.cursor)
                            {
                                cx.emit(EditorEvent::RequestInsertImage);
                            }
                            cx.notify();
                        }),
                    )
                    .child(tr!("插入图片…", "Insert Image…")),
            );

        let row_top = layout.child_row_top(menu.view);
        let child_width = self.last_text_bounds.map_or(px(180.), |bounds| {
            context_menu_width(bounds.size.width, 190., viewport.width)
        });
        let turn_into_rows =
            if self.format_context_menu.as_ref().is_some_and(|menu| {
                selection_line_range(menu.selection.0, menu.selection.1).len() > 1
            }) {
                turn_into::Kind::MENU
                    .into_iter()
                    .filter(|kind| turn_into::per_line_safe(*kind))
                    .count()
            } else {
                turn_into::Kind::MENU.len()
            };
        let child_height = height_limit.min(px(format_submenu_height(
            menu.view,
            menu.view == FormatMenuView::InlineFormat && self.text_color_selection().is_some(),
            turn_into_rows,
        )));
        let child_origin = side_flyout_position(
            origin,
            width,
            row_top,
            self.format_menu_scroll.offset().y,
            child_width,
            child_height,
            viewport,
        );
        let child_panel = match menu.view {
            FormatMenuView::TurnInto => target.and_then(|target| {
                self.render_turn_into_flyout(target.kind, viewport, palette, cx)
            }),
            FormatMenuView::InlineFormat => {
                has_selection.then(|| self.render_inline_format_flyout(viewport, palette, cx))
            }
            FormatMenuView::Main => None,
        };
        let parent_bounds = Bounds::new(origin, size(width, visible_height));
        let child_bounds = child_panel
            .is_some()
            .then(|| Bounds::new(child_origin, size(child_width, child_height)));
        let union = flyout_union(parent_bounds, child_bounds);
        let union_origin = union.origin;
        // Keep both painted panels occluding, but use capture only to dismiss
        // clicks in the blank corners between them so the editor below works.
        let wrapper = gpui::deferred(
            gpui::anchored().position(union_origin).child(
                div()
                    .relative()
                    .w(union.size.width)
                    .h(union.size.height)
                    .capture_any_mouse_down(cx.listener(
                        move |editor, event: &MouseDownEvent, _, cx| {
                            if !flyout_panels_contain(event.position, parent_bounds, child_bounds)
                                && editor.format_context_menu.take().is_some()
                            {
                                cx.notify();
                            }
                        },
                    ))
                    .on_mouse_down_out(cx.listener(|editor, _: &MouseDownEvent, _, cx| {
                        if editor.format_context_menu.take().is_some() {
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .absolute()
                            .left(origin.x - union_origin.x)
                            .top(origin.y - union_origin.y)
                            .child(parent_panel),
                    )
                    .children(child_panel.map(|panel| {
                        div()
                            .absolute()
                            .left(child_origin.x - union_origin.x)
                            .top(child_origin.y - union_origin.y)
                            .child(panel)
                    })),
            ),
        )
        .into_any_element();
        vec![wrapper]
    }

    pub(super) fn open_format_submenu(&mut self, view: FormatMenuView, cx: &mut Context<Self>) {
        if let Some(menu) = &mut self.format_context_menu
            && menu.revision == self.revision
            && menu.selection == (self.anchor, self.cursor)
        {
            menu.view = view;
            self.submenu_scroll.set_offset(point(px(0.), px(0.)));
            cx.notify();
        }
    }
}
