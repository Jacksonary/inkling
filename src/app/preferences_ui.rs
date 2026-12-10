//! Preferences overlay rendering and controls.

use super::*;

impl Inkling {
    #[cfg(test)]
    pub(super) fn startup_restore_label(&self) -> &'static str {
        match self.workspace_preferences.restore_startup {
            RestoreStartup::WorkspaceAndTabs => tr!("工作区与标签页", "Workspace and tabs"),
            RestoreStartup::Workspace => tr!("仅工作区", "Workspace only"),
            RestoreStartup::None => tr!("不恢复", "Don't restore"),
        }
    }

    #[cfg(test)]
    pub(super) fn cycle_startup_restore(&mut self) {
        self.workspace_preferences.restore_startup =
            match self.workspace_preferences.restore_startup {
                RestoreStartup::WorkspaceAndTabs => RestoreStartup::Workspace,
                RestoreStartup::Workspace => RestoreStartup::None,
                RestoreStartup::None => RestoreStartup::WorkspaceAndTabs,
            };
    }

    pub(super) fn render_preferences_overlay(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        if !self.preferences_visible {
            return div().into_any_element();
        }
        self.preferences_tab_order.borrow_mut().clear();
        let shortcuts = self.preferences_shortcuts_visible;
        let title = if shortcuts {
            tr!("键盘快捷键", "Keyboard Shortcuts")
        } else {
            tr!("设置", "Settings")
        };
        let close_label = SharedString::from(if shortcuts {
            tr!("关闭快捷键", "Close Shortcuts")
        } else {
            tr!("关闭设置", "Close Settings")
        });
        let close_focus = self.preference_focus_handle(cx, format!("{:?}", "preferences-close"));
        header::window_overlay("preferences-overlay")
            .role(Role::Dialog)
            .aria_label(title)
            .track_focus(&self.preferences_focus)
            .focusable()
            .key_context("Preferences")
            .on_action(
                cx.listener(|_this, _: &ConsumeDocumentShortcut, _window, cx| {
                    cx.stop_propagation()
                }),
            )
            .on_action(
                cx.listener(|this, _: &CloseOverlay, window, cx| {
                    this.close_preferences(window, cx)
                }),
            )
            .flex()
            .items_center()
            .justify_center()
            // Keep the centered panel clear of the backdrop's titlebar drag
            // strip on platforms whose header is taller than the default
            // 30px gutter (Windows/Linux use a 32px title band).
            .p(px(30f32.max(header::editor_header_height())))
            .bg(ui_scrim())
            .child(
                self.preferences_placement.wrap(
                    div()
                        .id("preferences-panel")
                        .debug_selector(|| "preferences-panel".to_owned())
                        .w_full()
                        .max_w(px(520.))
                        .max_h(relative(1.))
                        .when(shortcuts, |panel| panel.h(px(460.)))
                        .overflow_hidden()
                        .rounded(px(12.))
                        .border_1()
                        .border_color(rgb(ui_border()))
                        .bg(rgb(ui_bg()))
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .text_size(px(13.))
                        .line_height(px(18.))
                        .child(
                            div()
                                .debug_selector(|| "preferences-header".to_owned())
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap_2()
                                .px_4()
                                .border_b_1()
                                .border_color(rgb(ui_border()))
                                .when(shortcuts, |header| {
                                    header.child(
                                        self.preference_control(cx, "preferences-back")
                                            .debug_selector(|| "preferences-back".to_owned())
                                            .px_2()
                                            .aria_label(tr!("返回设置", "Back to Settings"))
                                            .child(tr!("‹ 返回", "‹ Back"))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.show_preference_shortcuts(false, window, cx)
                                            })),
                                    )
                                })
                                .child(
                                    div()
                                        .id("preferences-title")
                                        .debug_selector(|| "preferences-title".to_owned())
                                        .flex_1()
                                        .min_w_0()
                                        .py_3()
                                        .text_size(px(15.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        // The overlay root uses `track_focus`, which
                                        // moves focus to the dialog root on any mouse
                                        // down that does not prevent the default. The
                                        // title is a non-interactive part of the
                                        // dialog chrome, so keep the current control
                                        // focused and preserve Tab continuity.
                                        .on_mouse_down(MouseButton::Left, |_, window, _| {
                                            window.prevent_default()
                                        })
                                        .child(title),
                                )
                                .child(
                                    self.close_button(
                                        "preferences-close",
                                        close_label,
                                        Some(&close_focus.handle),
                                        cx,
                                        Self::close_preferences,
                                    )
                                    .debug_selector(|| "preferences-close".to_owned()),
                                ),
                        )
                        .child(if shortcuts {
                            self.render_preference_shortcuts(window, cx)
                        } else {
                            self.render_preferences_contents(window, cx)
                        }),
                    px(header::editor_header_height()),
                ),
            )
            .into_any_element()
    }

    pub(super) fn show_preference_shortcuts(
        &mut self,
        visible: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.preferences_shortcuts_visible = visible;
        if visible {
            self.preferences_shortcuts_scroll
                .set_offset(Point::default());
        }
        window.focus(&self.preferences_focus, cx);
        cx.notify();
    }

    pub(super) fn render_preferences_contents(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let scrollbar = crate::editor::scrollbar::vertical_scrollbar(
            "preferences-scrollbar",
            cx.entity(),
            crate::editor::theme::DocumentPalette::for_window(window),
            |this, _| {
                let offset = -f32::from(this.preferences_scroll.offset().y);
                let max_offset = f32::from(this.preferences_scroll.max_offset().y);
                (offset.max(0.), max_offset.max(0.))
            },
            |this, offset, _window, _cx| {
                this.preferences_scroll
                    .set_offset(point(px(0.), -px(offset)));
            },
            |_, _, _| {},
        );
        let contents = div()
            .id("preferences-contents")
            .debug_selector(|| "preferences-contents".to_owned())
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.preferences_scroll)
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .child(Self::preference_group(
                tr!("通用", "General"),
                div()
                    .child(self.render_preference_choices(
                        tr!("界面语言", "Interface language"),
                        &[
                            (
                                language::LanguagePreference::System.label(),
                                self.language_preference == language::LanguagePreference::System,
                                "language-system",
                            ),
                            (
                                language::LanguagePreference::ZhHans.label(),
                                self.language_preference == language::LanguagePreference::ZhHans,
                                "language-zh-hans",
                            ),
                            (
                                language::LanguagePreference::En.label(),
                                self.language_preference == language::LanguagePreference::En,
                                "language-en",
                            ),
                        ],
                        cx,
                    ))
                    .child(
                        div()
                            .px_3()
                            .pb_2()
                            .text_size(px(12.))
                            .text_color(rgb(ui_muted()))
                            .child(language_help_text()),
                    ),
            ))
            .child(Self::preference_group(
                tr!("外观", "Appearance"),
                div()
                    .child(self.render_preference_choices(
                        tr!("主题", "Theme"),
                        &[
                            (
                                tr!("跟随系统", "System"),
                                self.theme == ThemePreference::System,
                                "theme-system",
                            ),
                            (tr!("浅色", "Light"), self.theme == ThemePreference::Light, "theme-light"),
                            (tr!("深色", "Dark"), self.theme == ThemePreference::Dark, "theme-dark"),
                        ],
                        cx,
                    ))
                    .child(Self::preference_divider())
                    .child(self.render_preference_choices(
                        tr!("对比度", "Contrast"),
                        &[
                            (
                                ContrastPreference::Normal.label(),
                                self.contrast == ContrastPreference::Normal,
                                "contrast-normal",
                            ),
                            (
                                ContrastPreference::High.label(),
                                self.contrast == ContrastPreference::High,
                                "contrast-high",
                            ),
                        ],
                        cx,
                    ))
                    .child(Self::preference_divider())
                    .child(self.render_preference_choices(
                        tr!("动态效果", "Motion"),
                        &[
                            (
                                MotionPreference::Full.label(),
                                self.motion == MotionPreference::Full,
                                "motion-full",
                            ),
                            (
                                MotionPreference::Reduced.label(),
                                self.motion == MotionPreference::Reduced,
                                "motion-reduced",
                            ),
                        ],
                        cx,
                    ))
                    .child(Self::preference_divider())
                    .child(self.render_preference_choices(
                        tr!("正文字体", "Body Font"),
                        &[
                            (
                                tr!("系统", "System"),
                                self.writing.font == preferences::FontPreference::System,
                                "font-system",
                            ),
                            (
                                tr!("衬线", "Serif"),
                                self.writing.font == preferences::FontPreference::Serif,
                                "font-serif",
                            ),
                            (
                                tr!("等宽", "Monospace"),
                                self.writing.font == preferences::FontPreference::Mono,
                                "font-mono",
                            ),
                        ],
                        cx,
                    ))
                    .child(Self::preference_divider())
                    .child(self.render_preference_stepper(
                        tr!("正文字号", "Font Size"),
                        SharedString::from(format!("{:.0} px", self.writing.font_size)),
                        1.,
                        ["pref-font-smaller", "pref-font-larger"],
                        Self::change_typography_size,
                        cx,
                    ))
                    .child(Self::preference_divider())
                    .child(self.render_preference_stepper(
                        tr!("正文宽度", "Content Width"),
                        SharedString::from(format!("{:.0} px", self.writing.content_width)),
                        80.,
                        ["pref-width-narrower", "pref-width-wider"],
                        Self::change_typography_width,
                        cx,
                    )),
            ))
            .child(Self::preference_group(
                tr!("启动", "Startup"),
                div()
                    .child(self.render_preference_choices(
                        tr!("恢复上次会话", "Restore previous session"),
                        &[
                            (
                                tr!("不恢复", "Don't restore"),
                                self.workspace_preferences.restore_startup == RestoreStartup::None,
                                "restore-none",
                            ),
                            (
                                tr!("仅工作区", "Workspace only"),
                                self.workspace_preferences.restore_startup
                                    == RestoreStartup::Workspace,
                                "restore-workspace",
                            ),
                            (
                                tr!("工作区与标签页", "Workspace and tabs"),
                                self.workspace_preferences.restore_startup
                                    == RestoreStartup::WorkspaceAndTabs,
                                "restore-all",
                            ),
                        ],
                        cx,
                    ))
                    .child(
                        div()
                            .debug_selector(|| "preferences-restore-help".to_owned())
                            .px_3()
                            .pb_2()
                            .text_size(px(12.))
                            .text_color(rgb(ui_muted()))
                            .child(match self.workspace_preferences.restore_startup {
                                RestoreStartup::None => tr!("从空白窗口启动。未保存的内容仍会恢复。", "Start with an empty window. Unsaved content is still restored."),
                                RestoreStartup::Workspace => {
                                    tr!("打开上次的工作区。未保存的内容仍会恢复。", "Open the last workspace. Unsaved content is still restored.")
                                }
                                RestoreStartup::WorkspaceAndTabs => {
                                    tr!("恢复工作区、标签页，以及专注模式与打字机模式。未保存的内容仍会恢复。", "Restore the workspace, tabs, focus mode, and typewriter mode. Unsaved content is still restored.")
                                }
                            }),
                    ),
            ))
            .child(Self::preference_group(
                tr!("快捷键", "Shortcuts"),
                Self::preference_row(
                    tr!("命令面板", "Command Palette"),
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(Self::preference_keycap(Command::OpenPalette.shortcut()))
                        .child(
                            self.preference_control(cx, "preferences-shortcuts-open")
                                .debug_selector(|| "preferences-shortcuts-open".to_owned())
                                .px_2()
                                .border_color(rgb(ui_border()))
                                .aria_label(tr!("查看快捷键", "View Shortcuts"))
                                .child(tr!("查看快捷键", "View Shortcuts"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.show_preference_shortcuts(true, window, cx)
                                })),
                        ),
                ),
            ))
            .children(self.render_update_preferences(cx))
            .child(self.render_about_preferences(cx));
        div()
            .id("preferences-scroll-area")
            .debug_selector(|| "preferences-scroll-area".to_owned())
            .relative()
            .flex()
            .flex_1()
            .min_h_0()
            .child(contents)
            .child(scrollbar)
            .into_any_element()
    }

    pub(super) fn preference_group(
        title: &'static str,
        rows: impl IntoElement,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(title)
            .role(Role::Group)
            .aria_label(title)
            .flex_none()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .pl_1()
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(ui_muted()))
                    .child(title),
            )
            .child(
                div()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(rgb(ui_border()))
                    .child(rows),
            )
    }

    pub(super) fn preference_divider() -> gpui::Div {
        div().mx_3().h(px(1.)).bg(rgb(ui_border()))
    }

    pub(super) fn preference_row(
        label: impl Into<SharedString>,
        control: impl IntoElement,
    ) -> gpui::Div {
        div()
            .flex()
            .flex_none()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(6.))
            .min_h(px(38.))
            .px_3()
            .py_1()
            .child(div().min_w_0().child(label.into()))
            .child(div().ml_auto().min_w_0().child(control))
    }

    pub(super) fn close_button(
        &self,
        id: impl Into<ElementId>,
        label: SharedString,
        focus_handle: Option<&FocusHandle>,
        cx: &mut Context<Self>,
        close: fn(&mut Self, &mut Window, &mut Context<Self>),
    ) -> gpui::Stateful<gpui::Div> {
        let tooltip = label.clone();
        let button = div()
            .id(id)
            .role(Role::Button)
            .aria_label(label)
            .focusable()
            .tab_stop(true)
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .w(px(26.))
            .h(px(26.))
            .rounded(px(5.))
            .border_1()
            .border_color(rgba(0))
            .cursor_pointer()
            .hover(|button| button.bg(rgb(ui_panel_hover())))
            .focus_visible(|button| {
                button
                    .bg(rgb(ui_panel_hover()))
                    .border_color(rgb(ui_accent()))
            });
        let button = if let Some(focus_handle) = focus_handle {
            button.track_focus(focus_handle)
        } else {
            button
        };
        button
            .tooltip(move |_, cx| {
                cx.new(|_| header::HeaderTooltip {
                    label: tooltip.clone(),
                })
                .into()
            })
            .on_click(cx.listener(move |this, _, window, cx| close(this, window, cx)))
            .child(close_icon())
    }

    pub(super) fn preference_focus_handle(
        &self,
        cx: &mut Context<Self>,
        key: String,
    ) -> PreferenceFocus {
        let focus = self
            .preferences_focus_handles
            .borrow_mut()
            .entry(key)
            .or_insert_with(|| PreferenceFocus {
                handle: cx.focus_handle(),
                bounds: Rc::default(),
            })
            .clone();
        focus.bounds.set(None);
        self.preferences_tab_order.borrow_mut().push(focus.clone());
        focus
    }

    pub(super) fn preference_control(
        &self,
        cx: &mut Context<Self>,
        id: impl Into<ElementId> + std::fmt::Debug,
    ) -> gpui::Stateful<gpui::Div> {
        let key = format!("{id:?}");
        let element_id = id.into();
        let focus = self.preference_focus_handle(cx, key);
        div()
            .id(element_id)
            .role(Role::Button)
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .min_h(px(26.))
            .rounded(px(5.))
            .border_1()
            .border_color(rgba(0))
            .cursor_pointer()
            .focusable()
            .tab_stop(true)
            .track_focus(&focus.handle)
            .text_size(px(12.))
            .text_color(rgb(ui_muted()))
            .hover(|button| button.bg(rgb(ui_panel_hover())))
            .focus_visible(|button| button.border_color(rgb(ui_accent())))
            .child(
                canvas(
                    move |bounds, _, _| focus.bounds.set(Some(bounds)),
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
    }

    pub(super) fn preference_keycap(keys: String) -> gpui::Div {
        div()
            .flex_none()
            .rounded(px(4.))
            .border_1()
            .border_color(rgb(ui_border()))
            .bg(rgb(ui_panel()))
            .px_1p5()
            .text_size(px(12.))
            .text_color(rgb(ui_muted()))
            .child(keys)
    }

    pub(super) fn render_preference_shortcuts(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let mut groups = Vec::<(_, Vec<_>)>::new();
        for &command in Command::ALL {
            let keys = command.shortcut();
            if keys.is_empty() {
                continue;
            }
            let group = command.group();
            let entry = (command.label(), keys);
            if let Some((_, commands)) = groups.iter_mut().find(|(item, _)| *item == group) {
                commands.push(entry);
            } else {
                groups.push((group, vec![entry]));
            }
        }
        let scrollbar = crate::editor::scrollbar::vertical_scrollbar(
            "preferences-shortcuts-scrollbar",
            cx.entity(),
            crate::editor::theme::DocumentPalette::for_window(window),
            |this, _| {
                let offset = -f32::from(this.preferences_shortcuts_scroll.offset().y);
                let max_offset = f32::from(this.preferences_shortcuts_scroll.max_offset().y);
                (offset.max(0.), max_offset.max(0.))
            },
            |this, offset, _window, _cx| {
                this.preferences_shortcuts_scroll
                    .set_offset(point(px(0.), -px(offset)));
            },
            |_, _, _| {},
        );
        let contents = div()
            .id("preferences-shortcuts-contents")
            .debug_selector(|| "preferences-shortcuts-contents".to_owned())
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.preferences_shortcuts_scroll)
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .children(groups.into_iter().map(|(group, commands)| {
                Self::preference_group(
                    group.label(),
                    div().children(commands.into_iter().enumerate().map(
                        |(index, (label, keys))| {
                            div()
                                .when(index > 0, |group| group.child(Self::preference_divider()))
                                .child(Self::preference_row(label, Self::preference_keycap(keys)))
                        },
                    )),
                )
            }));
        div()
            .id("preferences-shortcuts-scroll-area")
            .debug_selector(|| "preferences-shortcuts-scroll-area".to_owned())
            .relative()
            .flex()
            .flex_1()
            .min_h_0()
            .child(contents)
            .child(scrollbar)
            .into_any_element()
    }

    pub(super) fn render_preference_choices(
        &self,
        label: &'static str,
        options: &[(&'static str, bool, &'static str)],
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let option_count = options.len();
        Self::preference_row(
            label,
            div()
                .id(label)
                .role(Role::RadioGroup)
                .aria_label(label)
                .flex()
                .flex_wrap()
                .justify_end()
                .gap(px(2.))
                .rounded(px(7.))
                .border_1()
                .border_color(rgb(ui_border()))
                .bg(rgb(ui_panel()))
                .p(px(2.))
                .children(options.iter().copied().enumerate().map(
                    |(index, (option, selected, value))| {
                        self.preference_control(cx, SharedString::from(format!("pref-{value}")))
                            .debug_selector(move || format!("pref-{value}"))
                            .px_2()
                            .role(Role::RadioButton)
                            .aria_label(option)
                            .aria_toggled(if selected {
                                Toggled::True
                            } else {
                                Toggled::False
                            })
                            .aria_position_in_set(index + 1)
                            .aria_size_of_set(option_count)
                            .when(selected, |button| {
                                button
                                    .bg(rgb(ui_mode_selected_bg()))
                                    .text_color(rgb(ui_accent()))
                                    .font_weight(FontWeight::MEDIUM)
                            })
                            .child(option)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.choose_preference(value, window, cx)
                            }))
                    },
                )),
        )
    }

    pub(super) fn render_preference_stepper(
        &self,
        label: &'static str,
        value: SharedString,
        step: f32,
        button_ids: [&'static str; 2],
        change: fn(&mut Self, f32, &mut Window, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let buttons = [
            (-step, "−", tr!("减小", "Decrease")),
            (step, "+", tr!("增大", "Increase")),
        ];
        Self::preference_row(
            label,
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(rgb(ui_muted()))
                        .child(value),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(2.))
                        .rounded(px(7.))
                        .border_1()
                        .border_color(rgb(ui_border()))
                        .bg(rgb(ui_panel()))
                        .p(px(2.))
                        .children(button_ids.into_iter().zip(buttons).map(
                            |(id, (delta, symbol, action))| {
                                self.preference_control(cx, id)
                                    .w(px(28.))
                                    .aria_label(SharedString::from(trf!(
                                        "{action}{label}",
                                        "{action} {label}",
                                        action = action,
                                        label = label,
                                    )))
                                    .child(symbol)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        change(this, delta, window, cx)
                                    }))
                            },
                        )),
                ),
        )
    }

    pub(super) fn choose_preference(
        &mut self,
        value: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match value {
            "update-automatic-on" | "update-automatic-off" => {
                self.choose_update_preference(value, window, cx);
            }
            "language-system" => {
                self.set_language_preference(language::LanguagePreference::System, window, cx)
            }
            "language-zh-hans" => {
                self.set_language_preference(language::LanguagePreference::ZhHans, window, cx)
            }
            "language-en" => {
                self.set_language_preference(language::LanguagePreference::En, window, cx)
            }
            "theme-system" => self.set_theme(ThemePreference::System, window, cx),
            "theme-light" => self.set_theme(ThemePreference::Light, window, cx),
            "theme-dark" => self.set_theme(ThemePreference::Dark, window, cx),
            "contrast-normal" => self.set_contrast(ContrastPreference::Normal, window, cx),
            "contrast-high" => self.set_contrast(ContrastPreference::High, window, cx),
            "motion-full" => self.set_motion(MotionPreference::Full, window, cx),
            "motion-reduced" => self.set_motion(MotionPreference::Reduced, window, cx),
            "font-system" => {
                self.writing.font = preferences::FontPreference::System;
                self.apply_writing_preferences(window, cx);
            }
            "font-serif" => {
                self.writing.font = preferences::FontPreference::Serif;
                self.apply_writing_preferences(window, cx);
            }
            "font-mono" => {
                self.writing.font = preferences::FontPreference::Mono;
                self.apply_writing_preferences(window, cx);
            }
            "restore-none" => {
                self.workspace_preferences.restore_startup = RestoreStartup::None;
                self.persist_workspace_preferences_with_feedback(window, cx);
                cx.notify();
            }
            "restore-workspace" => {
                self.workspace_preferences.restore_startup = RestoreStartup::Workspace;
                self.persist_workspace_preferences_with_feedback(window, cx);
                self.persist_session(cx);
                cx.notify();
            }
            "restore-all" => {
                self.workspace_preferences.restore_startup = RestoreStartup::WorkspaceAndTabs;
                self.persist_workspace_preferences_with_feedback(window, cx);
                self.persist_session(cx);
                cx.notify();
            }
            _ => {}
        }
    }
}
