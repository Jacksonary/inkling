//! Image preview and image property editor rendering.

use super::*;

impl Inkling {
    pub(super) fn render_image_preview(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(preview) = self.current_image_preview(cx) else {
            return div().into_any_element();
        };
        let source = preview.current().source.to_owned();
        let target = preview.target.is_some();
        let has_previous = preview.previous_index().is_some();
        let has_next = preview.next_index().is_some();
        let count = (preview.len() > 1).then(|| {
            trf!(
                "第 {index} / {total} 张",
                "Image {index} of {total}",
                index = preview.index + 1,
                total = preview.len()
            )
        });
        let image = preview.media.as_ref().map(|media| {
            (
                image_preview::fitted_image_size(window.viewport_size(), media.width, media.height),
                media.image.clone(),
            )
        });
        let has_image = image.is_some();
        div()
            .id("image-preview-overlay")
            .role(Role::Dialog)
            .aria_label(tr!("图片预览", "Image Preview"))
            .track_focus(&self.image_preview_focus)
            .focusable()
            .tab_stop(true)
            .key_context("ImagePreview")
            .on_action(cx.listener(|this, _: &CloseOverlay, window, cx| {
                this.close_image_preview(window, cx)
            }))
            .on_action(cx.listener(|this, _: &PreviousImage, window, cx| {
                this.step_image_preview(-1, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &NextImage, window, cx| {
                    this.step_image_preview(1, window, cx)
                }),
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .occlude()
            .flex()
            .flex_col()
            .bg(rgb(ui_bg()))
            .child(
                div()
                    .id("image-preview-toolbar")
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_2()
                    .h(px(image_preview::TOOLBAR_HEIGHT))
                    .px_3()
                    .when(cfg!(target_os = "macos"), |bar| {
                        bar.pl(px(MACOS_TITLEBAR_SIDE_INSET))
                    })
                    .border_b_1()
                    .border_color(rgb(ui_border()))
                    .child(
                        div()
                            .id("image-preview-title")
                            .debug_selector(|| "image-preview-title".to_owned())
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(12.))
                                    .child(source),
                            )
                            .when_some(count, |area, count| {
                                area.child(
                                    div()
                                        .flex_none()
                                        .text_size(px(11.))
                                        .text_color(rgb(ui_muted()))
                                        .child(count),
                                )
                            }),
                    )
                    .when(target, |bar| {
                        bar.child(
                            small_button(
                                "image-preview-properties",
                                tr!("图片属性", "Image Properties"),
                                cx.listener(|this, _, window, cx| {
                                    this.edit_preview_image_properties(window, cx)
                                }),
                            )
                            .track_focus(&self.image_preview_properties_focus)
                            .debug_selector(|| "image-preview-properties".to_owned()),
                        )
                    })
                    .child(
                        self.close_button(
                            "image-preview-close",
                            tr!("关闭图片预览", "Close Image Preview").into(),
                            Some(&self.image_preview_close_focus),
                            cx,
                            Self::close_image_preview,
                        )
                        .debug_selector(|| "image-preview-close".to_owned()),
                    ),
            )
            .child(
                div()
                    .id("image-preview-content")
                    .debug_selector(|| "image-preview-content".to_owned())
                    .relative()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .p(px(image_preview::CONTENT_PADDING))
                    .justify_center()
                    .items_center()
                    .on_click(
                        cx.listener(|this, _, window, cx| this.close_image_preview(window, cx)),
                    )
                    .when_some(image, |stage, (image_size, image)| {
                        stage.child(
                            img(ImageSource::Render(image))
                                .debug_selector(|| "image-preview-image".to_owned())
                                .w(image_size.width)
                                .h(image_size.height)
                                .flex_none()
                                .object_fit(ObjectFit::Contain),
                        )
                    })
                    .when(!has_image, |stage| {
                        stage.child(
                            div()
                                .debug_selector(|| "image-preview-status".to_owned())
                                .max_w(px(260.))
                                .py_7()
                                .px_3()
                                .text_center()
                                .text_size(px(12.))
                                .text_color(rgb(ui_muted()))
                                .child(if preview.load_error {
                                    tr!("图片加载失败，请确认图片文件仍然存在。", "The image failed to load. Check that the image file still exists.")
                                } else {
                                    tr!("正在加载图片…", "Loading image…")
                                }),
                        )
                    })
                    .when(has_previous, |stage| {
                        stage.child(image_preview::nav_button(
                            true,
                            cx.listener(|this, _, window, cx| {
                                this.step_image_preview(-1, window, cx);
                                cx.stop_propagation();
                            }),
                        ))
                    })
                    .when(has_next, |stage| {
                        stage.child(image_preview::nav_button(
                            false,
                            cx.listener(|this, _, window, cx| {
                                this.step_image_preview(1, window, cx);
                                cx.stop_propagation();
                            }),
                        ))
                    }),
            )
            .into_any_element()
    }

    pub(super) fn render_image_editor(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(image) = self.image_editor.as_ref() else {
            return div().into_any_element();
        };
        let header_height = header::editor_header_height();
        let pane = self.document_pane_bounds.get();
        let (panel_left, panel_top, panel_width, panel_height) = match pane {
            Some(pane) => {
                let top = pane.top() - px(header_height);
                (
                    pane.left(),
                    if top < px(0.) { px(0.) } else { top },
                    pane.size.width,
                    pane.size.height,
                )
            }
            None => (
                px(0.),
                px(0.),
                window.viewport_size().width,
                window.viewport_size().height - px(header_height),
            ),
        };
        div()
            .id("image-editor-overlay")
            .role(Role::Dialog)
            .aria_label(tr!("图片属性", "Image Properties"))
            .absolute()
            .top(px(header_height))
            .left_0()
            .right_0()
            .bottom_0()
            .bg(ui_scrim())
            .occlude()
            .child(
                div()
                    .absolute()
                    .left(panel_left)
                    .top(panel_top)
                    .w(panel_width)
                    .h(panel_height)
                    .flex()
                    .justify_center()
                    .items_center()
                    .p_4()
                    .child(
                        image.placement.wrap(
                            div()
                                .id("image-editor-panel")
                                .debug_selector(|| "image-editor-panel".to_owned())
                                .w_full()
                                .max_w(px(560.))
                                .max_h(relative(1.))
                                .min_w_0()
                                .overflow_hidden()
                                .rounded_lg()
                                .border_1()
                                .border_color(rgb(ui_border()))
                                .bg(rgb(ui_bg()))
                                .shadow_lg()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .debug_selector(|| "image-editor-header".to_owned())
                                        .flex()
                                        .flex_none()
                                        .items_center()
                                        .px_3()
                                        .child(
                                            div()
                                                .id("image-editor-title")
                                                .debug_selector(|| "image-editor-title".to_owned())
                                                .flex_1()
                                                .py_2()
                                                .text_size(px(14.))
                                                .child(tr!("图片属性", "Image Properties")),
                                        )
                                        .child(
                                            small_button(
                                                "image-close",
                                                tr!("取消", "Cancel"),
                                                cx.listener(|this, _, window, cx| {
                                                    this.close_image_editor(window, cx)
                                                }),
                                            )
                                            .track_focus(&self.image_cancel_focus),
                                        ),
                                )
                                .child(self.render_image_editor_body(image, cx))
                                .child(
                                    div()
                                        .debug_selector(|| "image-editor-footer".to_owned())
                                        .flex()
                                        .flex_none()
                                        .flex_wrap()
                                        .justify_end()
                                        .gap_2()
                                        .px_3()
                                        .py_2()
                                        .child(
                                            small_button(
                                                "image-reset-width",
                                                tr!("恢复原始宽度", "Restore Original Width"),
                                                cx.listener(|this, _, window, cx| {
                                                    this.image_width_input.update(
                                                        cx,
                                                        |input, cx| {
                                                            input.clear(cx);
                                                            input.focus(window, cx);
                                                        },
                                                    );
                                                }),
                                            )
                                            .track_focus(&self.image_reset_focus),
                                        )
                                        .child(
                                            small_button(
                                                "image-apply",
                                                tr!("完成", "Done"),
                                                cx.listener(|this, _, window, cx| {
                                                    this.apply_image_properties(window, cx)
                                                }),
                                            )
                                            .track_focus(&self.image_apply_focus),
                                        ),
                                ),
                            px(0.),
                        ),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn render_image_editor_body(
        &self,
        image: &ImageEditorState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let presets = [
            ("image-width-25", "25%", 0.25),
            ("image-width-50", "50%", 0.5),
            ("image-width-75", "75%", 0.75),
            ("image-width-100", "100%", 1.),
        ];
        div()
            .id("image-editor-scroll")
            .debug_selector(|| "image-editor-scroll".to_owned())
            .flex()
            .flex_col()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                div()
                    .flex_none()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .px_3()
                    .pb_2()
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(rgb(ui_muted()))
                            .truncate()
                            .child(image.target.destination.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(rgb(ui_muted()))
                            .child(tr!("替代文本", "Alt text")),
                    )
                    .child(self.image_alt_input.clone())
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(rgb(ui_muted()))
                            .child(tr!("显示宽度（px，16–4096；留空则恢复原始宽度）", "Display width (px, 16–4096; leave empty to restore the original width)")),
                    )
                    .child(self.image_width_input.clone())
                    .when(image.invalid_width, |form| {
                        form.child(
                            div()
                                .id("image-width-error")
                                .role(Role::Status)
                                .text_size(px(11.))
                                .text_color(rgb(ui_shell().danger))
                                .child(tr!("请输入 16–4096 之间的整数，或留空。", "Enter an integer from 16 to 4096, or leave it empty.")),
                        )
                    })
                    .child(
                        div()
                            .debug_selector(|| "image-width-presets".to_owned())
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(rgb(ui_muted()))
                                    .child(tr!("常用宽度", "Presets")),
                            )
                            .children(presets.into_iter().enumerate().map(
                                |(index, (id, label, fraction))| {
                                    self.image_width_preset(
                                        id,
                                        label,
                                        fraction,
                                        &self.image_preset_focuses[index],
                                        cx,
                                    )
                                    .into_any_element()
                                },
                            )),
                    ),
            )
    }

    pub(super) fn image_width_preset(
        &self,
        id: &'static str,
        label: &'static str,
        fraction: f32,
        focus: &FocusHandle,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let width = (self.writing.content_width * fraction)
            .round()
            .clamp(16., 4096.) as u32;
        small_button(
            id,
            label,
            cx.listener(move |this, _, window, cx| {
                this.image_width_input.update(cx, |input, cx| {
                    input.set_content(&width.to_string(), cx);
                    input.focus(window, cx);
                });
            }),
        )
        .track_focus(focus)
    }
}
