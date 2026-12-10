//! Command palette overlay rendering.

use super::*;

impl Inkling {
    pub(super) fn render_command_palette(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        if !self.palette_visible {
            return div().into_any_element();
        }
        let query = self.search_input.read(cx).content.clone();
        let commands = self.palette_commands(&query, cx);
        let rows = commands
            .iter()
            .copied()
            .enumerate()
            .map(|(index, command)| {
                let selected = index == self.palette_selection;
                div()
                    .id(SharedString::from(format!("palette-{index}")))
                    .debug_selector(move || format!("palette-{index}"))
                    .role(Role::Button)
                    .aria_selected(selected)
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_3()
                    .h(px(32.))
                    .px_2()
                    .rounded(px(4.))
                    .cursor_pointer()
                    .when(selected, |row| row.bg(rgb(ui_selection())))
                    .hover(|style| style.bg(rgb(ui_panel_hover())))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.dispatch_palette_command(command, window, cx);
                    }))
                    .child(
                        div()
                            .flex_none()
                            .w(px(84.))
                            .truncate()
                            .text_size(px(10.5))
                            .text_color(rgb(ui_muted()))
                            .child(command.group().label()),
                    )
                    .child(div().flex_1().min_w_0().truncate().child(command.label()))
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(10.5))
                            .text_color(rgb(ui_muted()))
                            .child(command.shortcut()),
                    )
                    .into_any_element()
            })
            .collect::<Vec<_>>();
        let empty = rows.is_empty();
        let top = 74.;
        search_overlay(header::window_overlay("command-palette-overlay"), top)
            .child(
                search_overlay_panel("command-palette-panel", window, top, 580., 470.)
                    .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                        this.close_command_palette(window, cx);
                    }))
                    .child(div().flex_none().child(self.search_input.clone()))
                    .child(
                        div()
                            .flex_none()
                            .px_1()
                            .py_0p5()
                            .text_size(px(10.5))
                            .text_color(rgb(ui_muted()))
                            .child(trf!(
                                "↑↓ 选择 · ↵ 执行 · Esc 关闭 · {selected}/{total}",
                                "↑↓ Select · ↵ Run · Esc Close · {selected}/{total}",
                                selected =
                                    self.palette_selection.saturating_add(1).min(commands.len()),
                                total = commands.len(),
                            )),
                    )
                    .child(
                        div()
                            .id("palette-results")
                            .role(Role::List)
                            .flex()
                            .flex_col()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(&self.palette_scroll)
                            .children(rows),
                    )
                    .when(empty, |palette| {
                        palette.child(
                            div()
                                .px_3()
                                .py_6()
                                .text_color(rgb(ui_muted()))
                                .child(tr!("没有匹配的命令", "No matching commands")),
                        )
                    }),
            )
            .into_any_element()
    }
}
