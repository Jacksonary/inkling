//! Tab strip and tab overflow menu rendering.

use super::*;

impl Inkling {
    pub(super) fn render_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.active;
        let show_overflow = self.tabs.len() > TAB_OVERFLOW_THRESHOLD;
        div()
            .id("tabs-row")
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .h(px(header::second_row_height()))
            .pl(px(8.))
            .pr(px(8.))
            .border_b_1()
            .border_color(rgb(ui_border()))
            .bg(rgb(ui_panel()))
            .when(!self.sidebar_visible, |row| {
                row.child(self.render_sidebar_window_toggle(cx))
            })
            .child(
                div()
                    .id("tabs")
                    .role(Role::TabList)
                    .aria_label(tr!("打开的文档", "Open Documents"))
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(px(2.))
                    .h_full()
                    .overflow_x_scroll()
                    .track_scroll(&self.tabs_scroll)
                    .children(self.tabs.iter().enumerate().map(|(index, tab)| {
                        let id = tab.id;
                        let focus = tab.focus.clone();
                        let close_focus = tab.close_focus.clone();
                        let title = tab.title();
                        // Omit the tooltip builder while the menu is open so GPUI
                        // clears any visible tooltip and cancels a pending one.
                        let tooltip_path = tab.path().filter(|_| self.sidebar_menu.is_none());
                        let close_label = SharedString::from(trf!(
                            "关闭标签页：{title}",
                            "Close tab: {title}",
                            title = title.clone()
                        ));
                        let close_tooltip = close_label.clone();
                        let path_tooltip = tooltip_path.map(|path| {
                            let relative = self
                                .folder
                                .as_deref()
                                .and_then(|root| path.strip_prefix(root).ok())
                                .unwrap_or(path);
                            SharedString::from(relative.to_string_lossy().into_owned())
                        });
                        let dirty = tab.dirty;
                        let is_preview = tab.is_preview();
                        let is_active = active == Some(index);
                        let a11y = tab.accessibility(is_active);
                        div()
                            .id(SharedString::from(format!("tab-{id}")))
                            .debug_selector(move || format!("tab-{id}"))
                            .role(a11y.role)
                            .aria_selected(a11y.selected)
                            .track_focus(&focus)
                            .focusable()
                            .tab_stop(true)
                            .flex()
                            .flex_none()
                            .items_center()
                            .h(px(28.))
                            .px_2()
                            .gap_2()
                            .rounded(px(4.))
                            .bg(rgb(if is_active {
                                ui_mode_selected_bg()
                            } else {
                                ui_panel()
                            }))
                            .text_size(px(12.))
                            .text_color(rgb(if is_active { ui_ink() } else { ui_muted() }))
                            .when(is_active, |tab| tab.font_weight(FontWeight::MEDIUM))
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(ui_panel_hover())))
                            .focus_visible(|style| {
                                style.bg(rgb(if is_active {
                                    ui_mode_selected_bg()
                                } else {
                                    ui_panel_hover()
                                }))
                            })
                            .aria_label(a11y.label)
                            .when_some(path_tooltip, |tab, label| {
                                tab.tooltip(move |_, cx| {
                                    header::file_path_tooltip(label.clone(), cx)
                                })
                            })
                            .on_key_down(cx.listener(
                                move |this, event: &KeyDownEvent, window, cx| {
                                    this.handle_tab_strip_key(id, event, window, cx)
                                },
                            ))
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                    this.open_sidebar_menu(
                                        sidebar_menu::SidebarTarget::Opened(id),
                                        event.position,
                                        window,
                                        cx,
                                    );
                                    cx.stop_propagation();
                                }),
                            )
                            .on_mouse_down(
                                MouseButton::Middle,
                                cx.listener(move |this, _, window, cx| {
                                    this.close_tab_from_strip(id, window, cx);
                                    cx.stop_propagation();
                                }),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(index) = this.tab_index(id) {
                                    this.activate_tab(index, window, cx);
                                }
                            }))
                            .when(is_preview, |tab| {
                                tab.child(
                                    div()
                                        .debug_selector(move || format!("tab-preview-marker-{id}"))
                                        .flex_none()
                                        .w(px(6.))
                                        .h(px(6.))
                                        .rounded_full()
                                        .border_1()
                                        .border_color(rgb(ui_muted()))
                                        .into_any_element(),
                                )
                            })
                            .child(div().flex_1().truncate().child(title.clone()))
                            .child(if dirty {
                                div()
                                    .w(px(6.))
                                    .h(px(6.))
                                    .rounded_full()
                                    .bg(rgb(ui_accent()))
                                    .into_any_element()
                            } else {
                                div().into_any_element()
                            })
                            .child(
                                div()
                                    .id(SharedString::from(format!("tab-close-{id}")))
                                    .debug_selector(move || format!("tab-close-{id}"))
                                    .role(Role::Button)
                                    .w(px(24.))
                                    .h(px(24.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(4.))
                                    .aria_label(close_label)
                                    .cursor_pointer()
                                    .track_focus(&close_focus)
                                    .focusable()
                                    .tab_stop(true)
                                    .focus_visible(|style| style.bg(rgb(ui_panel_hover())))
                                    .hover(|style| style.bg(rgb(ui_panel_hover())))
                                    .tooltip(move |_, cx| {
                                        cx.new(|_| header::HeaderTooltip {
                                            label: close_tooltip.clone(),
                                        })
                                        .into()
                                    })
                                    .on_key_down(cx.listener(
                                        move |this, event: &KeyDownEvent, window, cx| {
                                            if event.keystroke.modifiers.modified() {
                                                return;
                                            }
                                            if !matches!(
                                                event.keystroke.key.as_str(),
                                                "enter" | "space" | "delete" | "backspace"
                                            ) {
                                                return;
                                            }
                                            this.close_tab_from_strip(id, window, cx);
                                            window.prevent_default();
                                            cx.stop_propagation();
                                        },
                                    ))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        // Preserve the old behaviour of
                                        // dismissing the transient unsupported
                                        // page, but do not switch `active`:
                                        // that would drag the current note away
                                        // when a background tab is closed.
                                        this.close_tab_from_strip(id, window, cx);
                                    }))
                                    .child(close_icon()),
                            )
                    })),
            )
            .when(show_overflow, |row| {
                row.child(
                    div()
                        .id("tab-overflow")
                        .debug_selector(|| "tab-overflow".to_owned())
                        .role(Role::Button)
                        .aria_label(tr!("所有标签页", "All Tabs"))
                        .aria_expanded(self.tab_overflow.is_some())
                        .flex_none()
                        .w(px(24.))
                        .h(px(24.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(4.))
                        .cursor_pointer()
                        .text_color(rgb(ui_muted()))
                        .focusable()
                        .tab_stop(true)
                        .focus_visible(|style| style.bg(rgb(ui_panel_hover())))
                        .hover(|style| style.bg(rgb(ui_panel_hover())))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_tab_overflow(window, cx);
                        }))
                        .child("»"),
                )
            })
    }

    /// Simple overflow list for the tab strip. It deliberately avoids layout
    /// measurement: once the tab count crosses `TAB_OVERFLOW_THRESHOLD` the
    /// button is always present, and the strip keeps its horizontal scrolling.
    pub(super) fn render_tab_overflow_overlay(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let menu = self.tab_overflow.as_ref()?;
        if self.tabs.is_empty() {
            return None;
        }
        let viewport = window.viewport_size();
        let width = 260.;
        let top = header::editor_header_height() + header::second_row_height() + 4.;
        let max_height = (viewport.height.as_f32() - top - 8.).max(1.);
        let rows = self
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| {
                let id = tab.id;
                let title = tab.title();
                let dirty = tab.dirty;
                let is_preview = tab.is_preview();
                let is_active = self.active == Some(index);
                let a11y = tab.accessibility(is_active);
                let focus = menu.focus_handles.get(index).cloned();
                let close_label = SharedString::from(trf!(
                    "关闭标签页：{title}",
                    "Close tab: {title}",
                    title = title.clone()
                ));
                div()
                    .id(SharedString::from(format!("tab-overflow-item-{index}")))
                    .debug_selector(move || format!("tab-overflow-item-{index}"))
                    .role(Role::MenuItem)
                    .aria_selected(a11y.selected)
                    .aria_label(a11y.label)
                    .flex()
                    .flex_none()
                    .items_center()
                    .h(px(28.))
                    .px_2()
                    .gap_2()
                    .rounded(px(4.))
                    .cursor_pointer()
                    .text_size(px(12.5))
                    .text_color(rgb(ui_ink()))
                    .hover(|style| style.bg(rgb(ui_panel_hover())))
                    .when_some(focus, |row, handle| {
                        row.track_focus(&handle)
                            .focusable()
                            .tab_stop(true)
                            .focus_visible(|style| style.bg(rgb(ui_panel_hover())))
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.dismiss_tab_overflow(window, cx);
                        if let Some(index) = this.tab_index(id) {
                            this.activate_tab(index, window, cx);
                        }
                    }))
                    .when(is_preview, |row| {
                        row.child(
                            div()
                                .debug_selector(move || {
                                    format!("tab-overflow-preview-marker-{index}")
                                })
                                .flex_none()
                                .w(px(6.))
                                .h(px(6.))
                                .rounded_full()
                                .border_1()
                                .border_color(rgb(ui_muted()))
                                .into_any_element(),
                        )
                    })
                    .child(div().flex_1().truncate().child(title.clone()))
                    .child(if dirty {
                        div()
                            .w(px(6.))
                            .h(px(6.))
                            .rounded_full()
                            .bg(rgb(ui_accent()))
                            .into_any_element()
                    } else {
                        div().into_any_element()
                    })
                    .child(
                        div()
                            .id(SharedString::from(format!("tab-overflow-close-{index}")))
                            .debug_selector(move || format!("tab-overflow-close-{index}"))
                            .role(Role::Button)
                            .aria_label(close_label)
                            .w(px(22.))
                            .h(px(22.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.))
                            .cursor_pointer()
                            .focusable()
                            .tab_stop(true)
                            .focus_visible(|style| style.bg(rgb(ui_panel_hover())))
                            .hover(|style| style.bg(rgb(ui_panel_hover())))
                            .on_key_down(cx.listener(
                                move |this, event: &KeyDownEvent, window, cx| {
                                    if event.keystroke.modifiers.modified() {
                                        return;
                                    }
                                    if !matches!(
                                        event.keystroke.key.as_str(),
                                        "enter" | "space" | "delete" | "backspace"
                                    ) {
                                        return;
                                    }
                                    this.dismiss_tab_overflow(window, cx);
                                    this.close_tab_from_strip(id, window, cx);
                                    window.prevent_default();
                                    cx.stop_propagation();
                                },
                            ))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.dismiss_tab_overflow(window, cx);
                                this.close_tab_from_strip(id, window, cx);
                            }))
                            .child(close_icon()),
                    )
            })
            .collect::<Vec<_>>();
        Some(
            gpui::deferred(
                header::window_overlay("tab-overflow-overlay")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            this.dismiss_tab_overflow(window, cx);
                            cx.stop_propagation();
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|this, _, window, cx| {
                            this.dismiss_tab_overflow(window, cx);
                            cx.stop_propagation();
                        }),
                    )
                    .child(
                        div()
                            .id("tab-overflow-menu")
                            .debug_selector(|| "tab-overflow-menu".to_owned())
                            .role(Role::Menu)
                            .aria_label(tr!("所有标签页", "All Tabs"))
                            .track_focus(&self.tab_overflow_focus)
                            .tab_group()
                            .track_scroll(&menu.scroll)
                            .absolute()
                            .right(px(8.))
                            .top(px(top))
                            .w(px(width))
                            .max_h(px(max_height))
                            .flex()
                            .flex_col()
                            .overflow_y_scroll()
                            .occlude()
                            .p_1()
                            .rounded(px(7.))
                            .border_1()
                            .border_color(rgb(ui_border()))
                            .bg(rgb(ui_panel()))
                            .shadow_lg()
                            .text_size(px(13.))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                            .on_action(cx.listener(|this, _: &CloseOverlay, window, cx| {
                                this.dismiss_tab_overflow(window, cx);
                            }))
                            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                                if event.keystroke.modifiers.modified() {
                                    return;
                                }
                                match event.keystroke.key.as_str() {
                                    "up" => this.move_tab_overflow_focus(true, window, cx),
                                    "down" => this.move_tab_overflow_focus(false, window, cx),
                                    "enter" | "space" => {
                                        this.activate_focused_tab_overflow(window, cx)
                                    }
                                    "delete" | "backspace" => {
                                        this.close_focused_tab_overflow(window, cx)
                                    }
                                    _ => return,
                                }
                                window.prevent_default();
                                cx.stop_propagation();
                            }))
                            .children(rows),
                    ),
            )
            .with_priority(11)
            .into_any_element(),
        )
    }
}
