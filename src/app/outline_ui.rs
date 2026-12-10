//! Outline popover rendering and controls.

use super::*;

impl Inkling {
    pub(super) fn render_outline_heading_row(
        &self,
        index: usize,
        visible_count: usize,
        headings: Arc<Vec<Heading>>,
        row: outline::OutlineRow,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let heading_index = row.heading_index;
        let heading = headings[heading_index].clone();
        let line = heading.line;
        let tab_id = self.active_tab().map(|tab| tab.id);
        let indent = 2. + row.depth as f32 * 12.;
        let key = row.key;
        let has_children = row.has_children;
        let expanded = row.expanded;
        let branch_label = if expanded {
            tr!("折叠此标题", "Collapse this heading")
        } else {
            tr!("展开此标题", "Expand this heading")
        };
        let row_label = heading_label(heading.level, &heading.text);

        let toggle_key = key.clone();
        let arrow = if has_children {
            div()
                .id(SharedString::from(format!("outline-heading-fold-{key}")))
                .role(Role::Button)
                .aria_label(SharedString::from(format!(
                    "{branch_label}：{}",
                    heading.text
                )))
                .aria_expanded(expanded)
                .focusable()
                .tab_stop(true)
                .flex_none()
                .w(px(20.))
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(5.))
                .cursor_pointer()
                .text_size(px(11.5))
                .text_color(rgb(ui_muted()))
                .hover(|style| style.bg(rgb(ui_selection())))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let Some(index) = this.active else {
                        return;
                    };
                    outline::toggle_branch(&mut this.tabs[index].outline_collapsed, &toggle_key);
                    cx.notify();
                }))
                .child(outline_chevron(expanded))
                .into_any_element()
        } else {
            // Leaf rows keep the branch column so their labels align without
            // presenting a control that has nothing to toggle.
            div().flex_none().w(px(20.)).h_full().into_any_element()
        };

        div()
            .id(SharedString::from(format!("outline-heading-row-{key}")))
            .role(Role::TreeItem)
            .aria_label(SharedString::from(row_label))
            .aria_level(heading.level)
            .aria_position_in_set(index + 1)
            .aria_size_of_set(visible_count)
            .when(has_children, |item| item.aria_expanded(expanded))
            .flex()
            .h(px(32.))
            .items_center()
            .pl(px(indent))
            .pr_1()
            .rounded(px(6.))
            .hover(|style| style.bg(rgb(ui_panel_hover())))
            .child(arrow)
            .child(
                div()
                    .id(SharedString::from(format!("outline-heading-open-{key}")))
                    .role(Role::Button)
                    .aria_label(SharedString::from(heading_line_label(
                        heading.level,
                        &heading.text,
                        line,
                    )))
                    .aria_level(heading.level)
                    .when(has_children, |button| button.aria_expanded(expanded))
                    .focusable()
                    .tab_stop(true)
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .h_full()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let Some(index) = this
                            .active
                            .filter(|&index| Some(this.tabs[index].id) == tab_id)
                        else {
                            return;
                        };
                        this.request_open_semantics(index, window, cx);
                        if this.tabs[index].current_outline_revision(cx).is_none() {
                            return;
                        }
                        let current = &this.tabs[index].outline;
                        if let Some(line) =
                            outline::resolve_navigation_line(&headings, heading_index, current)
                        {
                            this.jump_active_to_line(line, window, cx);
                            this.outline_popover.after_jump();
                        }
                        cx.notify();
                    }))
                    .child(
                        div()
                            .text_size(px(14.))
                            .text_color(rgb(ui_ink()))
                            .truncate()
                            .child(heading.text),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn outline_pin_icon(pinned: bool) -> impl IntoElement {
        let color = rgb(if pinned { ui_accent() } else { ui_muted() });
        canvas(
            |_, _, _| (),
            move |bounds, (), window, _| {
                use crate::editor::icon::{STROKE_16, paint_round_polyline};
                let angle: f32 = if pinned { 0. } else { 38. };
                let (sin, cos) = angle.to_radians().sin_cos();
                let orient = |(x, y): (f32, f32)| {
                    let (x, y) = (x - 8., y - 8.);
                    (8. + x * cos - y * sin, 8. + x * sin + y * cos)
                };
                // Give the cap and shoulder distinct widths and leave a long
                // needle so the silhouette reads as a pushpin at toolbar size.
                let body = [
                    (5.1, 2.5),
                    (10.9, 2.5),
                    (10.9, 4.1),
                    (9.5, 5.1),
                    (9.5, 6.9),
                    (11.6, 8.3),
                    (11.6, 9.6),
                    (4.4, 9.6),
                    (4.4, 8.3),
                    (6.5, 6.9),
                    (6.5, 5.1),
                    (5.1, 4.1),
                ]
                .map(orient);
                paint_round_polyline(window, bounds, &body, STROKE_16, 0.8, true, color.into());
                let needle = [(8., 9.6), (8., 14.2)].map(orient);
                paint_round_polyline(window, bounds, &needle, STROKE_16, 0., false, color.into());
            },
        )
        .w(px(16.))
        .h(px(16.))
    }

    pub(super) fn toggle_outline_control(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.update_active_outline(window, cx);
        self.outline_popover.toggle_from_button();
        cx.notify();
    }

    pub(super) fn render_outline_control(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        if self.active_tab().is_none()
            || self.table_view.is_some()
            || self.unsupported.is_some()
            || self.active_tab().is_some_and(|tab| tab.is_plain_text())
        {
            self.outline_popover.anchor_bounds().set(None);
            return div().into_any_element();
        }

        let (headings, collapsed) = self
            .active_tab()
            .map(|tab| (tab.outline.clone(), tab.outline_collapsed.clone()))
            .unwrap_or_default();
        if headings.is_empty() {
            self.outline_popover.anchor_bounds().set(None);
            return div().into_any_element();
        }

        let open = self.outline_popover.is_open();
        let pinned = self.outline_popover.is_pinned();
        let sidebar_width = if self.sidebar_visible && !self.focus_mode {
            self.sidebar_width(window)
        } else {
            0.
        };
        let editor_width = window.viewport_size().width.as_f32() - sidebar_width;
        let panel_width = (editor_width - 28.).clamp(150., 286.);
        // Keep the trigger inside the editor gutter when the text column is narrow.
        let (anchor_left, trigger_size) = if editor_width < 500. {
            (3., 20.)
        } else {
            (7., 27.)
        };
        let outline_inset = 7.;
        let heading_count = headings.len();
        let rows = if open {
            let headings = Arc::new(headings);
            let visible_rows = outline::visible_rows(&headings, &collapsed);
            let visible_count = visible_rows.len();
            visible_rows
                .into_iter()
                .enumerate()
                .map(|(index, row)| {
                    self.render_outline_heading_row(index, visible_count, headings.clone(), row, cx)
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };

        let toggle = div()
            .id("outline-popover-toggle")
            .role(Role::Button)
            .focusable()
            .aria_label(if open {
                tr!("关闭文档大纲", "Close Document Outline")
            } else {
                tr!("打开文档大纲", "Open Document Outline")
            })
            .aria_expanded(open)
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .w(px(trigger_size))
            .h(px(trigger_size))
            .rounded(px(7.))
            .border_1()
            .border_color(rgb(ui_border()))
            .bg(rgb(if open { ui_selection() } else { ui_panel() }))
            .text_color(rgb(if open { ui_ink() } else { ui_muted() }))
            .cursor_pointer()
            .track_focus(&self.outline_focus)
            .tab_stop(true)
            .hover(|style| style.bg(rgb(ui_panel_hover())))
            .focus_visible(|style| style.border_color(rgb(ui_accent())))
            .tooltip(move |_, cx| {
                cx.new(|_| header::HeaderTooltip {
                    label: tr!("文档大纲", "Document Outline").into(),
                })
                .into()
            })
            .on_click(cx.listener(|this, _, window, cx| this.toggle_outline_control(window, cx)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(3.))
                            .child(div().w(px(2.)).h(px(2.)).rounded_full().bg(rgb(if open {
                                ui_ink()
                            } else {
                                ui_muted()
                            })))
                            .child(div().w(px(10.)).h(px(1.2)).rounded_full().bg(rgb(if open {
                                ui_ink()
                            } else {
                                ui_muted()
                            }))),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(3.))
                            .child(div().w(px(2.)).h(px(2.)).rounded_full().bg(rgb(if open {
                                ui_ink()
                            } else {
                                ui_muted()
                            })))
                            .child(div().w(px(7.)).h(px(1.2)).rounded_full().bg(rgb(if open {
                                ui_ink()
                            } else {
                                ui_muted()
                            }))),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(3.))
                            .child(div().w(px(2.)).h(px(2.)).rounded_full().bg(rgb(if open {
                                ui_ink()
                            } else {
                                ui_muted()
                            })))
                            .child(div().w(px(10.)).h(px(1.2)).rounded_full().bg(rgb(if open {
                                ui_ink()
                            } else {
                                ui_muted()
                            }))),
                    ),
            );

        let scrollbar = crate::editor::scrollbar::vertical_scrollbar(
            "inkling-outline-scrollbar",
            cx.entity(),
            crate::editor::theme::DocumentPalette::for_window(window),
            |this, _| {
                let offset = -f32::from(this.outline_scroll.offset().y);
                let max_offset = f32::from(this.outline_scroll.max_offset().y);
                (offset, max_offset)
            },
            |this, offset, _, _| {
                this.outline_scroll.set_offset(point(px(0.), -px(offset)));
            },
            |this, dragging, window_cx| {
                this.outline_popover.set_scrollbar_dragging(dragging);
                window_cx.notify();
            },
        );

        let panel = div()
            .id("outline-popover")
            .role(Role::Group)
            .aria_label(tr!("文档大纲", "Document Outline"))
            .w(px(panel_width))
            .flex_initial()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .rounded(px(7.))
            .border_1()
            .border_color(rgb(ui_border()))
            .bg(rgb(ui_panel()))
            .shadow_lg()
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .h(px(38.))
                    .px_2()
                    .border_b_1()
                    .border_color(rgb(ui_border()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(ui_ink()))
                            .child(if heading_count == 1 {
                                trf!("文档大纲 · 1 个标题", "Outline · 1 heading")
                            } else {
                                trf!(
                                    "文档大纲 · {count} 个标题",
                                    "Outline · {count} headings",
                                    count = heading_count
                                )
                            }),
                    )
                    .child(
                        div()
                            .id("outline-popover-pin")
                            .role(Role::Button)
                            .aria_label(if pinned {
                                tr!("取消固定大纲", "Unpin Outline")
                            } else {
                                tr!("固定大纲", "Pin Outline")
                            })
                            .aria_toggled(if pinned {
                                Toggled::True
                            } else {
                                Toggled::False
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .w(px(24.))
                            .h(px(24.))
                            .rounded(px(6.))
                            .cursor_pointer()
                            .when(pinned, |button| button.bg(rgb(ui_selection())))
                            .hover(|style| style.bg(rgb(ui_panel_hover())))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.outline_popover.toggle_pin();
                                cx.notify();
                            }))
                            .child(Self::outline_pin_icon(pinned)),
                    ),
            )
            .child(
                div()
                    .id("outline-popover-list-frame")
                    .relative()
                    .flex()
                    .flex_initial()
                    .flex_col()
                    .min_h_0()
                    .child(
                        div()
                            .id("outline-popover-list")
                            .role(Role::Tree)
                            .aria_label(tr!("文档标题列表", "Document headings"))
                            .flex()
                            .flex_initial()
                            .flex_col()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(&self.outline_scroll)
                            .p_1()
                            .pr(px(12.))
                            .children(rows),
                    )
                    .child(scrollbar),
            );

        let hover_bounds = self.outline_popover.anchor_bounds();
        let hover_entity = cx.entity();
        let hover_probe = canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                hover_bounds.set(Some(bounds));
                observe_outline_hover(hover_entity.clone(), bounds, window);
            },
        )
        .absolute()
        .top(px(0.))
        .left(px(0.))
        .size_full();

        // This wrapper fills the document pane between matching top and bottom
        // insets, but has no interaction handlers or hitbox. Only the
        // content-sized anchor below it claims the pointer.
        div()
            .id("outline-popover-frame")
            .absolute()
            .top(px(outline_inset))
            .bottom(px(outline_inset))
            .left(px(anchor_left))
            .w(px(panel_width))
            .flex()
            .flex_col()
            .items_start()
            .child(
                div()
                    .id("outline-popover-anchor")
                    .flex()
                    .flex_col()
                    .items_start()
                    .min_h_0()
                    .max_h(relative(1.))
                    // Pointer hover uses the canvas bounds rather than this
                    // anchor's hitbox. Scrollable descendants can occlude a
                    // parent hover hitbox; the BlockMouse hitbox remains for
                    // clicks and document shielding.
                    .occlude()
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        let was_open = this.outline_popover.is_open();
                        this.outline_popover.after_outside_click();
                        if was_open && !this.outline_popover.is_open() {
                            cx.notify();
                        }
                    }))
                    .child(hover_probe)
                    .child(toggle)
                    .when(open, |anchor| {
                        anchor
                            .child(
                                div()
                                    .id("outline-popover-hover-bridge")
                                    .flex_none()
                                    .w(px(panel_width))
                                    .h(px(2.)),
                            )
                            .child(panel)
                    }),
            )
            .into_any_element()
    }
}
