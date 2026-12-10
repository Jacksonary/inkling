//! Find/replace bar rendering.

use super::*;

impl Inkling {
    pub(super) fn render_find_bar(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        if !self.find.open {
            return div().into_any_element();
        }
        let replacing = self.find.replace_open
            && self.table_view.is_none()
            && self
                .active_tab()
                .is_some_and(|tab| tab.mode(cx) != Mode::Reading);
        // The visible status is never rate-limited. Only the polite live-region
        // text may lag behind rapid query changes.
        let status = self
            .find
            .status
            .clone()
            .unwrap_or_else(|| tr!("输入查找文字", "Enter search text").into());
        let live_status = find_live_announcement(&self.find);
        let field = |id: &'static str, input: Entity<SearchInput>| {
            div()
                .debug_selector(|| id.to_owned())
                .flex_1()
                .flex_basis(px(120.))
                .min_w_0()
                .child(input)
        };
        let close_label = SharedString::from(if replacing {
            tr!("关闭查找和替换", "Close Find and Replace")
        } else {
            tr!("关闭查找", "Close Find")
        });
        div()
            .id("document-find-bar")
            .debug_selector(|| "document-find-bar".to_owned())
            .role(Role::Toolbar)
            .aria_label(tr!("文档查找和替换", "Find and replace in document"))
            .flex()
            .flex_wrap()
            .flex_none()
            .min_w_0()
            .items_center()
            .gap_1()
            .px_3()
            .py_1()
            .border_b_1()
            .border_color(rgb(ui_border()))
            .bg(rgb(ui_panel()))
            .text_size(px(12.))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .flex_1()
                    .flex_basis(px(if replacing { 310. } else { 145. }))
                    .max_w(px(if replacing { 424. } else { 210. }))
                    .min_w_0()
                    .child(field("document-find-field", self.find_input.clone()))
                    .when(replacing, |group| {
                        group.child(field("document-replace-field", self.replace_input.clone()))
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .flex_1()
                    .flex_basis(px(if replacing { 250. } else { 160. }))
                    .min_w_0()
                    .child(
                        find_toggle(
                            "find-case-toggle",
                            FIND_CASE_GLYPH,
                            find_case_toggle_label().into(),
                            self.find.options.case_sensitive,
                            cx.listener(|this, _, window, cx| {
                                this.toggle_find_case_sensitive(window, cx)
                            }),
                        )
                        .flex_none(),
                    )
                    .child(
                        find_toggle(
                            "find-word-toggle",
                            FIND_WHOLE_WORD_GLYPH,
                            find_whole_word_toggle_label().into(),
                            self.find.options.whole_word,
                            cx.listener(|this, _, window, cx| {
                                this.toggle_find_whole_word(window, cx)
                            }),
                        )
                        .flex_none(),
                    )
                    .child(
                        small_button(
                            "find-previous",
                            tr!("上一个", "Previous"),
                            cx.listener(|this, _, window, cx| this.find_previous(window, cx)),
                        )
                        .debug_selector(|| "find-previous".to_owned())
                        .flex_none(),
                    )
                    .child(
                        small_button(
                            "find-next",
                            tr!("下一个", "Next"),
                            cx.listener(|this, _, window, cx| this.find_next(window, cx)),
                        )
                        .debug_selector(|| "find-next".to_owned())
                        .flex_none(),
                    )
                    .when(replacing, |group| {
                        group
                            .child(
                                small_button(
                                    "replace-one",
                                    tr!("替换", "Replace"),
                                    cx.listener(|this, _, window, cx| {
                                        this.replace_current(window, cx)
                                    }),
                                )
                                .debug_selector(|| "replace-one".to_owned())
                                .flex_none(),
                            )
                            .child(
                                small_button(
                                    "replace-all",
                                    tr!("全部替换", "Replace All"),
                                    cx.listener(|this, _, window, cx| this.replace_all(window, cx)),
                                )
                                .debug_selector(|| "replace-all".to_owned())
                                .flex_none(),
                            )
                    })
                    .child(
                        self.close_button("find-close", close_label, None, cx, Self::close_find)
                            .debug_selector(|| "find-close".to_owned()),
                    )
                    .child(
                        div()
                            .id("document-find-status")
                            .role(Role::Status)
                            .aria_label(status.clone())
                            .debug_selector(|| "document-find-status".to_owned())
                            .flex_1()
                            .flex_basis(px(84.))
                            .min_w_0()
                            .text_color(rgb(ui_muted()))
                            .truncate()
                            .child(status.clone()),
                    ),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .child(A11yLiveRegion::new("document-find-live", live_status)),
            )
            .into_any_element()
    }
}
