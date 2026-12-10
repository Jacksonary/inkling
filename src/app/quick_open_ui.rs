//! Quick Open overlay rendering.

use super::*;

impl Inkling {
    pub(super) fn render_quick_open(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        if !self.quick.visible {
            return div().into_any_element();
        }
        let title = match self.quick.mode {
            QuickMode::Files => tr!("快速打开", "Quick Open"),
            QuickMode::Recent => tr!("最近文件", "Recent Files"),
        };
        let query = self.quick_input.read(cx).content.clone();
        let progress = quick_progress(&self.quick, &query);
        let rows = self
            .quick
            .rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let selected = index == self.quick.selection;
                div()
                    .id(SharedString::from(format!("quick-row-{index}")))
                    .debug_selector(move || format!("quick-row-{index}"))
                    .role(Role::Button)
                    .aria_selected(selected)
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_3()
                    .h(px(38.))
                    .px_2()
                    .rounded(px(4.))
                    .cursor_pointer()
                    .bg(rgb(if selected { ui_selection() } else { ui_bg() }))
                    .hover(|style| style.bg(rgb(ui_panel_hover())))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.quick.selection = index;
                        this.run_quick_selection(window, cx);
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(rgb(ui_ink()))
                            .child(row.label.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .max_w(relative(0.4))
                            .truncate()
                            .text_size(px(10.5))
                            .text_color(rgb(ui_muted()))
                            .child(row.detail.clone()),
                    )
                    .into_any_element()
            })
            .collect::<Vec<_>>();
        let empty = rows.is_empty();
        let announcement = self
            .quick
            .live_message
            .clone()
            .unwrap_or_else(|| quick_live_announcement(&self.quick, &query));
        let top = 58.;
        // Use the shared window overlay so the backdrop owns a titlebar drag
        // hitbox: the occluding layer blocks the shell beneath it, but window
        // dragging must remain available wherever the overlay paints.
        search_overlay(header::window_overlay("quick-open-overlay"), top)
            .child(
                search_overlay_panel("quick-open-panel", window, top, 660., 520.)
                    .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                        this.close_quick_open(window, cx);
                    }))
                    .role(Role::Group)
                    .track_focus(&self.quick_focus)
                    .focusable()
                    .child(div().flex_none().child(self.quick_input.clone()))
                    .child(
                        div()
                            .px_1()
                            .py_0p5()
                            .flex()
                            .flex_none()
                            .items_center()
                            .text_size(px(10.5))
                            .text_color(rgb(ui_muted()))
                            .child(div().flex_1().child(trf!(
                                "{title} · ↑↓ 选择 · Enter 打开 · Esc 关闭",
                                "{title} · ↑↓ Select · Enter Open · Esc Close",
                                title = title
                            )))
                            .when_some(progress.filter(|_| !empty), |bar, label| bar.child(label)),
                    )
                    .child(
                        div()
                            .id("quick-results")
                            .role(Role::List)
                            .flex()
                            .flex_col()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(&self.quick.scroll)
                            .children(rows),
                    )
                    .when(empty, |panel| {
                        panel.child(div().px_3().py_7().text_color(rgb(ui_muted())).child(
                            if let Some(label) = progress {
                                label
                            } else if self.quick.mode == QuickMode::Files
                                && query.trim_start().starts_with('#')
                            {
                                tr!(
                                    "当前文档中没有匹配的标题",
                                    "No matching headings in this document"
                                )
                            } else {
                                tr!(
                                    "没有匹配的 Markdown 或纯文本文件",
                                    "No matching Markdown or plain text files"
                                )
                            },
                        ))
                    }),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .child(A11yLiveRegion::new("quick-open-live", announcement)),
            )
            .into_any_element()
    }
}
