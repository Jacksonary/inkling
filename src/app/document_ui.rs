//! Document surface and unsupported-document rendering.

use super::*;

impl Inkling {
    pub(super) fn render_unsupported_document(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let Some(unsupported) = &self.unsupported else {
            return div().into_any_element();
        };
        let location = display_path(&unsupported.relative);
        let title = trf!(
            "暂不支持打开此文件（{format}）",
            "This file type is not supported yet ({format})",
            format = unsupported.format
        );
        let aria = format!("{title}，{location}");
        let external_path = unsupported.path.clone();

        div()
            .id("unsupported-file-page")
            .role(Role::Group)
            .aria_label(SharedString::from(aria.clone()))
            .track_focus(&self.unsupported_focus)
            .focusable()
            .tab_stop(true)
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .w_full()
            .items_center()
            .justify_center()
            .px(px(24.))
            .bg(rgb(ui_bg()))
            .font_family(self.writing.font.family())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    window.focus(&this.unsupported_focus, cx);
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    this.dismiss_unsupported(window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(
                div()
                    .id("unsupported-file-card")
                    .role(Role::Group)
                    .aria_label(SharedString::from(aria))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .w_full()
                    .max_w(px(540.))
                    .px(px(24.))
                    .py(px(22.))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(rgb(ui_border()))
                    .bg(rgb(ui_panel()))
                    .child(
                        div()
                            .text_size(px(20.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(ui_ink()))
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(rgb(ui_muted()))
                            .truncate()
                            .child(location),
                    )
                    .child(div().flex().child(small_button(
                        "open-unsupported-file-externally",
                        tr!("用系统默认应用打开", "Open in Default App"),
                        move |_, _, cx| cx.open_with_system(&external_path),
                    ))),
            )
            .into_any_element()
    }

    pub(super) fn render_document(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        if self.unsupported.is_some() {
            return self.render_unsupported_document(cx);
        }
        if let Some(table) = &self.table_view {
            return div()
                .id("table-editor-host")
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .w_full()
                .bg(rgb(ui_bg()))
                .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                    this.handle_file_drop(paths.clone(), window, cx)
                }))
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .h(px(34.))
                        .px_3()
                        .border_b_1()
                        .border_color(rgb(ui_border()))
                        .bg(rgb(ui_panel()))
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(12.))
                                .child(tr!("表格编辑器", "Table Editor")),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(10.5))
                                .text_color(rgb(ui_muted()))
                                .truncate()
                                .child(tr!(
                                    "Tab / Shift+Tab 切换单元格 · Enter 上/下一行 · Esc 返回",
                                    "Tab / Shift+Tab cells · Enter row · Esc back"
                                )),
                        )
                        .child(
                            small_button(
                                "table-editor-close",
                                tr!("返回文档", "Back to Document"),
                                cx.listener(|this, _, window, cx| {
                                    this.close_table_editor(window, cx)
                                }),
                            )
                            .debug_selector(|| "table-editor-close".to_owned())
                            .flex_none(),
                        ),
                )
                .child(div().flex_1().min_h_0().child(table.clone()))
                .into_any_element();
        }
        let Some(tab) = self.active_tab() else {
            return div()
                .id("document-empty-surface")
                .debug_selector(|| "document-empty-surface".to_owned())
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .items_center()
                .justify_center()
                .gap_3()
                .px_4()
                .bg(rgb(ui_bg()))
                .child(
                    div()
                        .text_size(px(16.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(ui_muted()))
                        .child(tr!("没有打开的文档", "No document open")),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .justify_center()
                        .gap_2()
                        .child(
                            small_button(
                                "document-empty-new-note",
                                tr!("新建笔记", "New Note"),
                                cx.listener(|this, _, window, cx| this.new_note(window, cx)),
                            )
                            .debug_selector(|| "document-empty-new-note".to_owned()),
                        )
                        .child(
                            small_button(
                                "document-empty-open-file",
                                tr!("打开文件…", "Open File…"),
                                cx.listener(|this, _, window, cx| this.pick_open_file(window, cx)),
                            )
                            .debug_selector(|| "document-empty-open-file".to_owned()),
                        )
                        .child(
                            small_button(
                                "document-empty-open-folder",
                                tr!("打开文件夹…", "Open Folder…"),
                                cx.listener(|this, _, window, cx| {
                                    this.pick_open_folder(window, cx)
                                }),
                            )
                            .debug_selector(|| "document-empty-open-folder".to_owned()),
                        ),
                )
                .into_any_element();
        };
        if tab.mode(cx) == Mode::Reading
            && let Some(reader) = self
                .reader
                .as_ref()
                .filter(|host| host.tab_id == tab.id && tab.matches_semantic(host.revision, cx))
                .map(|host| host.entity.clone())
        {
            return div()
                .id("reader-host")
                .flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .bg(rgb(ui_bg()))
                .font_family(self.writing.font.family())
                .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                    this.handle_file_drop(paths.clone(), window, cx)
                }))
                .child(div().w_full().h_full().child(reader))
                .into_any_element();
        }
        if tab.mode(cx) == Mode::Reading {
            return div()
                .id("reader-pending")
                .debug_selector(|| "reader-pending".to_owned())
                .role(Role::Status)
                .flex()
                .flex_1()
                .items_center()
                .justify_center()
                .text_color(rgb(ui_muted()))
                .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                    this.handle_file_drop(paths.clone(), window, cx)
                }))
                .child(tr!("正在准备阅读视图…", "Preparing Reading view…"))
                .into_any_element();
        }
        let editor = tab.editor.clone();
        let tab_id = tab.id;
        let revision = editor.read(cx).source_revision();
        let marker = self
            .image_drop_marker
            .filter(|(id, source_revision, _)| *id == tab_id && *source_revision == revision)
            .map(|(_, _, marker)| marker);
        div()
            .id("document-host")
            .flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .justify_center()
            .bg(rgb(ui_bg()))
            .font_family(self.writing.font.family())
            .child(
                div()
                    .w_full()
                    .h_full()
                    .relative()
                    .on_drag_move::<ExternalPaths>(cx.listener(
                        move |this, event: &gpui::DragMoveEvent<ExternalPaths>, _, cx| {
                            let position = event.event.position;
                            let paths = event.drag(cx).paths();
                            let image_only =
                                !paths.is_empty() && paths.iter().all(|path| is_image_path(path));
                            let marker =
                                if image_only && !this.busy && event.bounds.contains(&position) {
                                    this.active_tab()
                                        .filter(|tab| {
                                            tab.id == tab_id && tab.document_kind().is_markdown()
                                        })
                                        .map(|tab| tab.editor.clone())
                                        .and_then(|editor| {
                                            editor.update(cx, |editor, cx| {
                                                editor.image_drop_target_at(position, cx).map(
                                                    |(_, bounds)| {
                                                        (tab_id, editor.source_revision(), bounds)
                                                    },
                                                )
                                            })
                                        })
                                } else {
                                    None
                                };
                            this.update_image_drop_marker(marker, cx);
                        },
                    ))
                    .on_file_drop_exit(cx.listener(|this, _, _, cx| {
                        this.update_image_drop_marker(None, cx);
                    }))
                    .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                        this.handle_file_drop(paths.clone(), window, cx)
                    }))
                    .child(editor)
                    .children(marker.map(|marker| {
                        canvas(
                            |_, _, _| (),
                            move |bounds, (), window, cx| {
                                if cx.has_active_drag() {
                                    window.with_content_mask(
                                        Some(ContentMask { bounds }),
                                        |window| {
                                            window.paint_quad(fill(marker, rgb(ui_accent())));
                                        },
                                    );
                                }
                            },
                        )
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                    })),
            )
            .into_any_element()
    }
}
