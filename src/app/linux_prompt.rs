use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, IntoElement, PromptButton, PromptResponse,
    Render, Role, SharedString, Window, div, prelude::*, px, rgb,
};

use super::{
    header, ui_border, ui_font_family, ui_ink, ui_muted, ui_panel, ui_panel_hover, ui_scrim,
};

const MAX_WIDTH: f32 = 460.;
const INSET: f32 = 16.;

/// X11 and Wayland have no native implementation of `Window::prompt` in GPUI.
/// Give that fallback a bounded panel and a scrolling body, including when
/// workspace switch lists many unsaved documents.
pub(super) fn install(cx: &mut App) {
    cx.set_prompt_builder(|_, title, detail, answers, handle, window, cx| {
        let view = cx.new(|cx| LinuxPrompt {
            title: title.into(),
            detail: detail.map(SharedString::from),
            answers: answers.to_vec(),
            buttons: answers.iter().map(|_| cx.focus_handle()).collect(),
            focus: cx.focus_handle(),
        });
        handle.with_view(view, window, cx)
    });
}

struct LinuxPrompt {
    title: SharedString,
    detail: Option<SharedString>,
    answers: Vec<PromptButton>,
    buttons: Vec<FocusHandle>,
    focus: FocusHandle,
}

impl LinuxPrompt {
    fn cancel_index(&self) -> Option<usize> {
        self.answers.iter().position(PromptButton::is_cancel)
    }

    fn default_index(&self) -> usize {
        self.answers
            .iter()
            .position(|answer| matches!(answer, PromptButton::Ok(_)))
            .or_else(|| self.cancel_index())
            .unwrap_or(0)
    }
}

impl EventEmitter<PromptResponse> for LinuxPrompt {}

impl Focusable for LinuxPrompt {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.buttons
            .get(self.default_index())
            .unwrap_or(&self.focus)
            .clone()
    }
}

impl Render for LinuxPrompt {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let width = (viewport.width.as_f32() - 2. * INSET).clamp(1., MAX_WIDTH);
        let max_height = (viewport.height.as_f32() - 2. * INSET).max(1.);
        header::window_overlay_backdrop("linux-prompt-overlay")
            .role(Role::Dialog)
            .aria_label(self.title.clone())
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(ui_scrim())
            .font_family(ui_font_family())
            .text_color(rgb(ui_ink()))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                let count = this.answers.len();
                if count == 0 {
                    return;
                }
                let current = this
                    .buttons
                    .iter()
                    .position(|focus| focus.is_focused(window))
                    .unwrap_or_else(|| this.default_index());
                match event.keystroke.key.as_str() {
                    "escape" => {
                        cx.emit(PromptResponse(
                            this.cancel_index().unwrap_or_else(|| this.default_index()),
                        ));
                    }
                    "enter" | "space" => cx.emit(PromptResponse(current)),
                    "tab" => {
                        let offset = if event.keystroke.modifiers.shift {
                            count - 1
                        } else {
                            1
                        };
                        window.focus(&this.buttons[(current + offset) % count], cx);
                    }
                    _ => return,
                }
                window.prevent_default();
                cx.stop_propagation();
            }))
            .child(
                div()
                    .id("linux-prompt-panel")
                    .debug_selector(|| "linux-prompt-panel".to_owned())
                    .w(px(width))
                    .max_h(px(max_height))
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .occlude()
                    .rounded_lg()
                    .border_1()
                    .border_color(rgb(ui_border()))
                    .bg(rgb(ui_panel()))
                    .shadow_lg()
                    .child(
                        div()
                            .id("linux-prompt-body")
                            .debug_selector(|| "linux-prompt-body".to_owned())
                            .min_h_0()
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .px_4()
                            .pt_4()
                            .pb_3()
                            .child(
                                div()
                                    .flex_none()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_size(px(16.))
                                    .child(self.title.clone()),
                            )
                            .when_some(self.detail.clone(), |body, detail| {
                                body.child(
                                    div()
                                        .debug_selector(|| "linux-prompt-detail".to_owned())
                                        .flex_none()
                                        .text_size(px(13.))
                                        .text_color(rgb(ui_muted()))
                                        .child(detail),
                                )
                            }),
                    )
                    .child(
                        div()
                            .id("linux-prompt-actions")
                            .debug_selector(|| "linux-prompt-actions".to_owned())
                            .flex()
                            .flex_none()
                            .flex_wrap()
                            .justify_end()
                            .gap_2()
                            .px_4()
                            .py_3()
                            .border_t_1()
                            .border_color(rgb(ui_border()))
                            .children(self.answers.iter().enumerate().map(|(index, answer)| {
                                div()
                                    .id(index)
                                    .debug_selector(move || format!("linux-prompt-action-{index}"))
                                    .role(Role::Button)
                                    .aria_label(answer.label().clone())
                                    .track_focus(&self.buttons[index])
                                    .focusable()
                                    .cursor_pointer()
                                    .max_w_full()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(rgb(ui_border()))
                                    .px_3()
                                    .py_1()
                                    .text_size(px(13.))
                                    .focus_visible(|style| {
                                        style.border_color(rgb(super::ui_accent()))
                                    })
                                    .hover(|style| style.bg(rgb(ui_panel_hover())))
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.emit(PromptResponse(index));
                                        cx.stop_propagation();
                                    }))
                                    .child(answer.label().clone())
                            })),
                    ),
            )
    }
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;
    use gpui::{
        Modifiers, PromptLevel, ScrollDelta, ScrollEvent, ScrollSource, TestAppContext, TouchPhase,
        VisualTestContext, point, size,
    };

    struct Underlay;

    impl Render for Underlay {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    fn draw(cx: &mut VisualTestContext) {
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }

    #[test]
    fn long_linux_prompt_scrolls_without_moving_actions_and_stays_in_the_viewport() {
        let mut test_app = TestAppContext::single();
        let (_, mut cx) = test_app.add_window_view(|_, _| Underlay);
        cx.simulate_resize(size(px(440.), px(340.)));
        let detail = (1..=45)
            .map(|number| format!("• 有未保存更改的文档 {number}.md\n"))
            .collect::<String>();
        let mut response = cx.update(|window, cx| {
            install(cx);
            window.prompt(
                PromptLevel::Warning,
                tr!(
                    "切换工作区前处理未保存的更改",
                    "Handle unsaved changes before switching workspaces"
                ),
                Some(&detail),
                &[
                    tr!("取消", "Cancel"),
                    tr!("全部不保存", "Don't Save All"),
                    tr!("全部保存", "Save All"),
                ],
                cx,
            )
        });
        draw(&mut cx);

        for (width, height) in [(440., 340.), (300., 215.)] {
            cx.simulate_resize(size(px(width), px(height)));
            draw(&mut cx);
            let panel = cx.debug_bounds("linux-prompt-panel").unwrap();
            let body = cx.debug_bounds("linux-prompt-body").unwrap();
            let actions = cx.debug_bounds("linux-prompt-actions").unwrap();
            let last_action = cx.debug_bounds("linux-prompt-action-2").unwrap();
            let before_scroll = cx.debug_bounds("linux-prompt-detail").unwrap();
            assert_eq!(panel.center(), point(px(width / 2.), px(height / 2.)));
            assert!(
                panel.left() >= px(INSET) && panel.top() >= px(INSET),
                "{panel:?}"
            );
            assert!(
                panel.right() <= px(width - INSET) && panel.bottom() <= px(height - INSET),
                "{panel:?}"
            );
            assert!(body.bottom() <= actions.top());
            assert!(last_action.top() >= actions.top() && last_action.bottom() <= panel.bottom());
            assert!(before_scroll.size.height > body.size.height);

            cx.simulate_event(ScrollEvent {
                position: body.center(),
                delta: ScrollDelta::Pixels(point(px(0.), -px(750.))),
                modifiers: Modifiers::default(),
                touch_phase: TouchPhase::Moved,
                source: ScrollSource::Pointer,
            });
            draw(&mut cx);
            let after_scroll = cx.debug_bounds("linux-prompt-detail").unwrap();
            if width == 440. {
                assert!(after_scroll.top() < before_scroll.top());
            }
            assert_eq!(cx.debug_bounds("linux-prompt-actions"), Some(actions));
        }

        let last_action = cx.debug_bounds("linux-prompt-action-2").unwrap();
        cx.simulate_click(last_action.center(), Modifiers::default());
        draw(&mut cx);
        assert_eq!(response.try_recv().unwrap(), Some(2));
        assert!(cx.debug_bounds("linux-prompt-panel").is_none());
    }

    #[test]
    fn linux_prompt_keyboard_cycles_and_escape_uses_the_cancel_action() {
        let mut test_app = TestAppContext::single();
        let (_, mut cx) = test_app.add_window_view(|_, _| Underlay);
        let answers = [
            PromptButton::ok(tr!("保留当前编辑", "Keep Editing")),
            PromptButton::cancel(tr!("取消", "Cancel")),
            PromptButton::new(tr!("另存为…", "Save As…")),
        ];
        let mut response = cx.update(|window, cx| {
            install(cx);
            window.prompt(
                PromptLevel::Warning,
                tr!("外部修改", "External Change"),
                None,
                &answers,
                cx,
            )
        });
        draw(&mut cx);
        cx.simulate_keystrokes("shift-tab enter");
        draw(&mut cx);
        assert_eq!(response.try_recv().unwrap(), Some(2));

        let mut response = cx.update(|window, cx| {
            window.prompt(
                PromptLevel::Warning,
                tr!("外部修改", "External Change"),
                None,
                &answers,
                cx,
            )
        });
        draw(&mut cx);
        cx.simulate_keystrokes("escape");
        draw(&mut cx);
        assert_eq!(response.try_recv().unwrap(), Some(1));
    }
}
