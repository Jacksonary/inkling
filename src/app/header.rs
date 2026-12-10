//! Compact editor title band: a relative, muted path with the document's
//! view controls. File lifecycle actions live in the native menus and key
//! bindings; their old text toolbar is intentionally not part of this band.

use std::path::{Component, Path};

use gpui::{
    App, ClickEvent, Context, Div, FontWeight, IntoElement, MouseButton, Render, Rgba, Role,
    SharedString, Stateful, TextAlign, Toggled, Window, WindowControlArea, canvas, div, point,
    prelude::*, px, rgb, rgba,
};

use super::{
    Inkling, MACOS_TITLEBAR_SIDE_INSET, Tab, ui_accent, ui_bg, ui_border, ui_font_family, ui_ink,
    ui_mode_selected_bg, ui_mode_selected_text, ui_muted, ui_panel, ui_panel_hover, ui_selection,
    ui_tertiary,
};
use crate::editor::Mode;

const ACTION_SIZE: f32 = 24.;
const ACTION_GAP: f32 = 2.;
const ACTION_INSET: f32 = 8.;
const MACOS_HEADER_HEIGHT: f32 = super::MACOS_TITLEBAR_HEIGHT;
const OTHER_HEADER_HEIGHT: f32 = 32.;
const SECOND_ROW_HEIGHT: f32 = 34.;

pub(super) fn editor_header_height() -> f32 {
    if cfg!(target_os = "macos") {
        MACOS_HEADER_HEIGHT
    } else {
        OTHER_HEADER_HEIGHT
    }
}

pub(super) fn second_row_height() -> f32 {
    SECOND_ROW_HEIGHT
}

#[derive(Clone, Copy)]
enum HeaderIcon {
    Edit,
    Source,
    Reading,
    Focus,
    Sidebar,
}

#[derive(Clone, Copy)]
enum SelectionKind {
    Mode,
    Toggle,
}

#[derive(Clone)]
pub(super) struct HeaderTooltip {
    pub(super) label: SharedString,
}

pub(super) fn file_path_tooltip(label: SharedString, cx: &mut App) -> gpui::AnyView {
    cx.new(|_| HeaderTooltip { label }).into()
}

impl Render for HeaderTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .max_w(px(280.))
            .px_2()
            .py_1()
            .rounded(px(4.))
            .border_1()
            .border_color(rgb(ui_border()))
            .bg(rgb(ui_panel()))
            .text_color(rgb(ui_ink()))
            .text_size(px(11.))
            .child(self.label.clone())
    }
}

impl Inkling {
    pub(super) fn render_editor_header(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active_mode = self.active_tab().map(|tab| tab.mode(cx));
        let plain_text = self
            .active_tab()
            .is_some_and(|tab: &Tab| tab.is_plain_text());
        let has_tab = active_mode.is_some();
        let breadcrumb = self.editor_breadcrumb();
        let show_dirty = self.focus_mode && self.active_tab().is_some_and(|tab: &Tab| tab.dirty);
        let sidebar_shown = self.sidebar_visible && !self.focus_mode;
        let editor_at_window_left = !sidebar_shown;
        let side_inset = if cfg!(target_os = "macos") && editor_at_window_left {
            MACOS_TITLEBAR_SIDE_INSET
        } else {
            0.
        };
        let editor_width = f32::from(window.viewport_size().width)
            - if sidebar_shown {
                self.sidebar_width(window)
            } else {
                0.
            };
        // Keep the path at the same visual center as the right-side view
        // controls while reserving the native traffic-light hit targets when
        // the editor begins at the window edge.
        let view_controls_width = if !has_tab {
            0.
        } else if self.focus_mode {
            ACTION_SIZE
        } else {
            let action_count = if plain_text { 2. } else { 4. };
            action_count * ACTION_SIZE + (action_count - 1.) * ACTION_GAP
        };
        let left_inset = side_inset;
        let fixed_leading = left_inset;
        let centered_leading = ACTION_INSET + view_controls_width;
        let max_leading_balance = (centered_leading - fixed_leading).max(0.);
        let available_for_balance =
            editor_width - fixed_leading - view_controls_width - 2. * ACTION_INSET - 160.;
        let leading_balance = available_for_balance.clamp(0., max_leading_balance);

        div()
            .id("editor-header")
            .role(Role::Toolbar)
            .aria_label(tr!(
                "编辑器标题栏与视图工具栏",
                "Editor title bar and view toolbar"
            ))
            .flex()
            .flex_none()
            .items_center()
            .h(px(editor_header_height()))
            .pl(px(left_inset))
            .pr(px(ACTION_INSET))
            .overflow_hidden()
            .bg(rgb(ui_bg()))
            .font_family(ui_font_family())
            .child(titlebar_drag_area(
                div()
                    .id("editor-header-drag-leading")
                    .flex_none()
                    .h_full()
                    .w(px(leading_balance)),
            ))
            .child(
                titlebar_drag_area(
                    div()
                        .id("editor-header-breadcrumb")
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .items_center()
                        .justify_center()
                        .px_3(),
                )
                .child(
                    div()
                        .flex()
                        .min_w_0()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .min_w_0()
                                .text_align(TextAlign::Center)
                                .text_size(px(11.5))
                                .font_weight(FontWeight::NORMAL)
                                .text_color(rgb(ui_muted()))
                                .text_ellipsis_start()
                                .child(breadcrumb),
                        )
                        .when(show_dirty, |path| {
                            path.child(
                                div()
                                    .flex_none()
                                    .w(px(5.))
                                    .h(px(5.))
                                    .rounded_full()
                                    .bg(rgb(ui_accent())),
                            )
                        }),
                ),
            )
            .child(
                div()
                    .id("editor-view-controls")
                    .role(Role::Group)
                    .aria_label(tr!("写作模式与视图", "Writing modes and views"))
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(ACTION_GAP))
                    .w(px(view_controls_width))
                    .h_full()
                    .when(has_tab && !self.focus_mode, |group| {
                        let source = header_action(
                            "header-source",
                            tr!("源码", "Source"),
                            source_tooltip(),
                            active_mode == Some(Mode::Source),
                            SelectionKind::Mode,
                            HeaderIcon::Source,
                            cx.listener(|this, _, window, cx| {
                                this.set_mode(Mode::Source, window, cx)
                            }),
                        )
                        .into_any_element();
                        if plain_text {
                            // Plain text reuses Source and has no Markdown rich or
                            // reading surface to offer.
                            group.child(source)
                        } else {
                            group
                                .child(header_action(
                                    "header-edit",
                                    tr!("实时预览", "Live Preview"),
                                    rich_tooltip(),
                                    active_mode == Some(Mode::Rich),
                                    SelectionKind::Mode,
                                    HeaderIcon::Edit,
                                    cx.listener(|this, _, window, cx| {
                                        this.set_mode(Mode::Rich, window, cx)
                                    }),
                                ))
                                .child(source)
                                .child(header_action(
                                    "header-reading",
                                    tr!("阅读", "Reading"),
                                    reading_tooltip(),
                                    active_mode == Some(Mode::Reading),
                                    SelectionKind::Mode,
                                    HeaderIcon::Reading,
                                    cx.listener(|this, _, window, cx| {
                                        this.set_mode(Mode::Reading, window, cx)
                                    }),
                                ))
                        }
                    })
                    .when(has_tab, |group| {
                        group.child(header_action(
                            "header-focus",
                            tr!("专注模式", "Focus Mode"),
                            focus_tooltip(),
                            self.focus_mode,
                            SelectionKind::Toggle,
                            HeaderIcon::Focus,
                            cx.listener(|this, _, w, cx| this.toggle_focus_mode(w, cx)),
                        ))
                    }),
            )
    }

    /// The sidebar toggle shares row two in both sidebar states. The shell keeps
    /// it outside the tab strip's horizontal scroll container so its window-left
    /// position does not move as tabs scroll.
    pub(super) fn render_sidebar_window_toggle(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let shown = self.sidebar_visible && !self.focus_mode;
        let label = if shown {
            tr!("隐藏侧边栏", "Hide Sidebar")
        } else {
            tr!("显示侧边栏", "Show Sidebar")
        };
        div()
            .id("window-sidebar-toggle")
            .track_focus(&self.sidebar_toggle_focus)
            .role(Role::Button)
            .focusable()
            .tab_stop(true)
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .w(px(ACTION_SIZE))
            .h(px(ACTION_SIZE))
            .rounded(px(6.))
            .border_1()
            .border_color(rgb(ui_panel()))
            .cursor_pointer()
            .aria_label(label)
            .aria_toggled(if shown { Toggled::True } else { Toggled::False })
            .hover(|button| button.bg(rgb(ui_panel_hover())))
            .focus_visible(|button| {
                button
                    .bg(rgb(ui_panel_hover()))
                    .border_color(rgb(ui_muted()))
            })
            .tooltip(move |_, cx| {
                cx.new(|_| HeaderTooltip {
                    label: sidebar_tooltip(shown).into(),
                })
                .into()
            })
            .child(header_icon(HeaderIcon::Sidebar, rgb(ui_tertiary())))
            .on_click(cx.listener(|this, _, w, cx| this.show_sidebar_toggle(w, cx)))
    }

    fn editor_breadcrumb(&self) -> SharedString {
        if let Some(unsupported) = &self.unsupported {
            let name = unsupported.file_name();
            return relative_breadcrumb(
                self.folder.as_deref(),
                Some(&unsupported.path),
                Some(&name),
            )
            .into();
        }
        let tab = self.active_tab();
        let file = tab.and_then(Tab::path);
        let item = tab.map(Tab::title);
        relative_breadcrumb(self.folder.as_deref(), file, item.as_deref()).into()
    }
}

pub(super) fn titlebar_drag_area(area: Stateful<Div>) -> Stateful<Div> {
    area.window_control_area(WindowControlArea::Drag).when(
        cfg!(any(target_os = "macos", target_os = "linux")),
        |area| {
            area.capture_any_mouse_down(|event, window, cx| {
                if event.button != MouseButton::Left || window.is_fullscreen() {
                    return;
                }
                #[cfg(target_os = "linux")]
                if matches!(window.window_decorations(), gpui::Decorations::Server) {
                    return;
                }
                // A titlebar press is a window operation. Handle it before
                // overlays consider it an outside click.
                cx.stop_propagation();
                #[cfg(all(test, target_os = "macos"))]
                if cx.has_global::<TestTitlebarDrags>() {
                    cx.global_mut::<TestTitlebarDrags>().0 += 1;
                    return;
                }
                if event.click_count == 2 {
                    window.zoom_window();
                } else {
                    window.start_window_move();
                }
            })
        },
    )
}

/// An occluding backdrop for a window overlay that leaves the shell titlebar
/// visible. The overlay owns a drag hitbox because it blocks the one below it.
/// Put the dialog or menu above this backdrop so its controls take priority.
pub(super) fn window_overlay(id: &'static str) -> Stateful<Div> {
    window_overlay_backdrop(id).absolute().inset_0()
}

pub(super) fn window_overlay_backdrop(id: &'static str) -> Stateful<Div> {
    let left = if cfg!(target_os = "macos") {
        MACOS_TITLEBAR_SIDE_INSET
    } else {
        0.
    };
    div().id(id).occlude().child(titlebar_drag_area(
        div()
            .id("overlay-titlebar-drag-area")
            .absolute()
            .top_0()
            .left(px(left))
            .right_0()
            .h(px(editor_header_height())),
    ))
}

// The GPUI test platform leaves native window drag and zoom unimplemented.
#[cfg(all(test, target_os = "macos"))]
#[derive(Default)]
pub(super) struct TestTitlebarDrags(pub usize);

#[cfg(all(test, target_os = "macos"))]
impl gpui::Global for TestTitlebarDrags {}

fn rich_tooltip() -> &'static str {
    if cfg!(target_os = "macos") {
        tr!("实时预览 · ⌘1", "Live Preview · ⌘1")
    } else {
        tr!("实时预览 · Ctrl+1", "Live Preview · Ctrl+1")
    }
}

fn source_tooltip() -> &'static str {
    if cfg!(target_os = "macos") {
        tr!("源码 · ⌘2", "Source · ⌘2")
    } else {
        tr!("源码 · Ctrl+2", "Source · Ctrl+2")
    }
}

fn reading_tooltip() -> &'static str {
    if cfg!(target_os = "macos") {
        tr!("阅读 · ⌘3", "Reading · ⌘3")
    } else {
        tr!("阅读 · Ctrl+3", "Reading · Ctrl+3")
    }
}

fn focus_tooltip() -> &'static str {
    if cfg!(target_os = "macos") {
        tr!("专注模式 · ⌥⇧⌘D", "Focus Mode · ⌥⇧⌘D")
    } else {
        tr!(
            "专注模式 · Ctrl+Alt+Shift+D",
            "Focus Mode · Ctrl+Alt+Shift+D"
        )
    }
}

fn sidebar_tooltip(shown: bool) -> &'static str {
    if cfg!(target_os = "macos") {
        if shown {
            tr!("隐藏侧边栏 · ⇧⌘B", "Hide Sidebar · ⇧⌘B")
        } else {
            tr!("显示侧边栏 · ⇧⌘B", "Show Sidebar · ⇧⌘B")
        }
    } else {
        if shown {
            tr!("隐藏侧边栏 · Ctrl+Shift+B", "Hide Sidebar · Ctrl+Shift+B")
        } else {
            tr!("显示侧边栏 · Ctrl+Shift+B", "Show Sidebar · Ctrl+Shift+B")
        }
    }
}

/// Give a saved file enough path context to distinguish it from other tabs.
/// Tabs without a usable path fall back to their current title.
fn relative_breadcrumb(
    workspace: Option<&Path>,
    file: Option<&Path>,
    item: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    if let Some(file) = file {
        if let Some((root, relative)) = workspace.and_then(|root| {
            file.strip_prefix(root)
                .ok()
                .map(|relative| (root, relative))
        }) {
            parts.push(path_label(root, tr!("工作区", "Workspace")));
            parts.extend(normalized_components(relative));
        } else {
            if let Some(parent) = file.parent().and_then(Path::file_name) {
                parts.push(parent.to_string_lossy().into_owned());
            }
            if let Some(name) = file.file_name() {
                parts.push(name.to_string_lossy().into_owned());
            }
        }
    }
    if parts.is_empty() {
        item.unwrap_or_default().to_owned()
    } else {
        parts.join(" › ")
    }
}

fn path_label(path: &Path, fallback: &str) -> String {
    path.file_name()
        .filter(|name| !name.is_empty())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| fallback.to_owned())
}

fn normalized_components(path: &Path) -> impl Iterator<Item = String> + '_ {
    path.components().filter_map(|component| match component {
        Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
        Component::ParentDir => Some("..".to_owned()),
        Component::Prefix(prefix) => Some(prefix.as_os_str().to_string_lossy().into_owned()),
        Component::CurDir | Component::RootDir => None,
    })
}

fn header_action(
    id: &'static str,
    label: &'static str,
    tooltip: &'static str,
    selected: bool,
    selection: SelectionKind,
    icon: HeaderIcon,
    click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let selected_color = match selection {
        SelectionKind::Mode => ui_mode_selected_text(),
        SelectionKind::Toggle => ui_accent(),
    };
    let selected_background = match selection {
        SelectionKind::Mode => ui_mode_selected_bg(),
        SelectionKind::Toggle => ui_selection(),
    };
    let color = if selected {
        rgb(selected_color)
    } else {
        rgb(ui_tertiary())
    };
    div()
        .id(id)
        .role(Role::Button)
        .focusable()
        .tab_stop(true)
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .w(px(ACTION_SIZE))
        .h(px(ACTION_SIZE))
        .rounded(px(6.))
        .border_1()
        .border_color(rgba(0))
        .cursor_pointer()
        .aria_label(label)
        .aria_selected(selected)
        .when(matches!(selection, SelectionKind::Toggle), |button| {
            button.aria_toggled(if selected {
                Toggled::True
            } else {
                Toggled::False
            })
        })
        .when(selected, |button| button.bg(rgb(selected_background)))
        .focus_visible(|style| style.border_color(rgb(ui_accent())))
        .hover(|style| style.bg(rgb(ui_panel_hover())))
        .tooltip(move |_, cx| {
            cx.new(|_| HeaderTooltip {
                label: tooltip.into(),
            })
            .into()
        })
        .child(header_icon(icon, color))
        .on_click(click)
}

fn header_icon(icon: HeaderIcon, color: Rgba) -> impl IntoElement {
    let size = px(16.);
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            use crate::editor::icon::{CORNER_16, STROKE_16, paint_disc, paint_round_polyline};
            let color = color.into();
            match icon {
                HeaderIcon::Edit => {
                    paint_round_polyline(
                        window,
                        bounds,
                        &[
                            (3.4, 12.6),
                            (4.1, 9.5),
                            (10.8, 2.8),
                            (13.2, 5.2),
                            (6.5, 11.9),
                        ],
                        STROKE_16,
                        CORNER_16,
                        true,
                        color,
                    );
                    paint_round_polyline(
                        window,
                        bounds,
                        &[(9.7, 3.9), (12.1, 6.3)],
                        STROKE_16,
                        0.,
                        false,
                        color,
                    );
                    paint_round_polyline(
                        window,
                        bounds,
                        &[(4.1, 9.5), (6.5, 11.9)],
                        STROKE_16,
                        0.,
                        false,
                        color,
                    );
                }
                HeaderIcon::Source => {
                    paint_round_polyline(
                        window,
                        bounds,
                        &[(6.2, 4.3), (3.2, 8.), (6.2, 11.7)],
                        STROKE_16,
                        CORNER_16,
                        false,
                        color,
                    );
                    paint_round_polyline(
                        window,
                        bounds,
                        &[(9.8, 4.3), (12.8, 8.), (9.8, 11.7)],
                        STROKE_16,
                        CORNER_16,
                        false,
                        color,
                    );
                    paint_round_polyline(
                        window,
                        bounds,
                        &[(9.2, 3.4), (6.8, 12.6)],
                        STROKE_16,
                        0.,
                        false,
                        color,
                    );
                }
                HeaderIcon::Reading => {
                    paint_round_polyline(
                        window,
                        bounds,
                        &[(2.6, 3.9), (7.8, 2.9), (7.8, 12.8), (2.6, 13.7)],
                        STROKE_16,
                        CORNER_16,
                        true,
                        color,
                    );
                    paint_round_polyline(
                        window,
                        bounds,
                        &[(13.4, 3.9), (8.2, 2.9), (8.2, 12.8), (13.4, 13.7)],
                        STROKE_16,
                        CORNER_16,
                        true,
                        color,
                    );
                }
                HeaderIcon::Focus => {
                    for corner in [
                        [(2.5, 6.1), (2.5, 2.5), (6.1, 2.5)],
                        [(9.9, 2.5), (13.5, 2.5), (13.5, 6.1)],
                        [(13.5, 9.9), (13.5, 13.5), (9.9, 13.5)],
                        [(6.1, 13.5), (2.5, 13.5), (2.5, 9.9)],
                    ] {
                        paint_round_polyline(
                            window, bounds, &corner, STROKE_16, CORNER_16, false, color,
                        );
                    }
                    paint_disc(window, bounds.origin + point(px(8.), px(8.)), 1.2, color);
                }
                HeaderIcon::Sidebar => {
                    paint_round_polyline(
                        window,
                        bounds,
                        &[(2.55, 2.8), (13.45, 2.8), (13.45, 13.2), (2.55, 13.2)],
                        STROKE_16,
                        CORNER_16,
                        true,
                        color,
                    );
                    paint_round_polyline(
                        window,
                        bounds,
                        &[(6.3, 3.3), (6.3, 12.7)],
                        STROKE_16,
                        0.,
                        false,
                        color,
                    );
                }
            }
        },
    )
    .w(size)
    .h(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_path_starts_with_root_label_and_uses_relative_directories() {
        let workspace = Path::new("/notes/work");
        let file = Path::new("/notes/work/01/section/note.md");

        assert_eq!(
            relative_breadcrumb(Some(workspace), Some(file), Some("note.md")),
            "work › 01 › section › note.md"
        );
    }

    #[test]
    fn standalone_file_uses_its_parent_folder() {
        let file = Path::new("/tmp/another-place/note.md");

        assert_eq!(
            relative_breadcrumb(None, Some(file), Some("note.md")),
            "another-place › note.md"
        );
    }

    #[test]
    fn unnamed_tabs_show_their_title_with_or_without_workspace() {
        let workspace = Path::new("/notes/work");

        assert_eq!(
            relative_breadcrumb(Some(workspace), None, Some("未命名")),
            "未命名"
        );
        assert_eq!(relative_breadcrumb(None, None, Some("未命名")), "未命名");
        assert_eq!(relative_breadcrumb(None, None, None), "");
    }

    #[test]
    fn standalone_file_at_filesystem_root_uses_its_filename() {
        let file = Path::new("/note.md");

        assert_eq!(
            relative_breadcrumb(None, Some(file), Some("note.md")),
            "note.md"
        );
    }

    #[test]
    fn file_at_workspace_root_keeps_root_and_filename() {
        let workspace = Path::new("/notes/work");
        let file = Path::new("/notes/work/note.md");

        assert_eq!(
            relative_breadcrumb(Some(workspace), Some(file), Some("note.md")),
            "work › note.md"
        );
    }
}
