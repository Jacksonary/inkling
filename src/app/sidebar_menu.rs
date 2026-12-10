//! Context actions for workspace entries and document tabs.
use super::{
    Inkling, SearchEvent, SearchInput, header, sidebar::SidebarRowKind, ui_accent, ui_border,
    ui_ink, ui_muted, ui_panel, ui_panel_hover,
};
use crate::{editor::Mode, workspace};
use gpui::{
    AnyElement, ClipboardItem, Context, Entity, FocusHandle, IntoElement, KeyDownEvent,
    MouseButton, Pixels, Point, Role, SharedString, Window, deferred, div, prelude::*, px,
    relative, rgb,
};
use std::{
    io,
    ops::Range,
    path::{Path, PathBuf},
};

type DirtyLinkEdits = Vec<(u64, Vec<(Range<usize>, String)>)>;

#[derive(Clone)]
pub(super) enum SidebarTarget {
    Tree(PathBuf, SidebarRowKind),
    Opened(u64),
}

pub(super) struct SidebarMenu {
    target: SidebarTarget,
    position: Point<Pixels>,
    previous_focus: Option<FocusHandle>,
    pub(super) focus_handles: Vec<Option<FocusHandle>>,
}

#[derive(Clone)]
enum NameOperation {
    Create { parent: PathBuf, directory: bool },
    Rename(PathBuf, bool),
}

impl NameOperation {
    fn title(&self) -> &'static str {
        match self {
            Self::Create {
                directory: true, ..
            } => tr!("新建文件夹", "New Folder"),
            Self::Create { .. } => tr!("新建文件", "New File"),
            Self::Rename(..) => tr!("重命名", "Rename"),
        }
    }
}

pub(super) struct SidebarNamePrompt {
    root: PathBuf,
    operation: NameOperation,
    input: Entity<SearchInput>,
    error: Option<String>,
    cancel_focus: FocusHandle,
    submit_focus: FocusHandle,
    _input_subscription: gpui::Subscription,
}

impl SidebarNamePrompt {
    /// Focus order for the modal name dialog: input, Cancel, Submit.
    pub(super) fn tab_order(&self, cx: &gpui::App) -> [FocusHandle; 3] {
        [
            self.input.read(cx).focus_handle.clone(),
            self.cancel_focus.clone(),
            self.submit_focus.clone(),
        ]
    }

    #[cfg(test)]
    pub(super) fn input(&self) -> Entity<SearchInput> {
        self.input.clone()
    }
}

pub(super) struct RecyclePrompt {
    root: PathBuf,
    path: PathBuf,
    previous_focus: Option<FocusHandle>,
    cancel_focus: FocusHandle,
    confirm_focus: FocusHandle,
    recycling: bool,
}

#[derive(Clone)]
pub(super) struct TreeClipboard {
    root: PathBuf,
    path: PathBuf,
    cut: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    NewFile,
    NewFolder,
    Copy,
    Cut,
    Paste,
    Rename,
    Trash,
    CopyPath,
    RevealSystem,
    RemoveRoot,
    Close,
    CloseOthers,
    CloseToRight,
    RevealTree,
}

impl Action {
    fn label(self) -> &'static str {
        match self {
            Self::NewFile => tr!("新建文件…", "New File…"),
            Self::NewFolder => tr!("新建文件夹…", "New Folder…"),
            Self::Copy => tr!("复制", "Copy"),
            Self::Cut => tr!("剪切", "Cut"),
            Self::Paste => tr!("粘贴", "Paste"),
            Self::Rename => tr!("重命名…", "Rename…"),
            Self::Trash => workspace::recycle_action_label(),
            Self::CopyPath => tr!("复制路径", "Copy Path"),
            Self::RevealSystem => {
                if cfg!(target_os = "macos") {
                    tr!("在访达中显示", "Reveal in Finder")
                } else if cfg!(target_os = "windows") {
                    tr!("在文件资源管理器中显示", "Show in File Explorer")
                } else {
                    tr!("在文件管理器中显示", "Show in File Manager")
                }
            }
            Self::RemoveRoot => tr!("从侧边栏移除文件夹", "Remove Folder from Sidebar"),
            Self::Close => tr!("关闭标签页", "Close Tab"),
            Self::CloseOthers => tr!("关闭其他标签页", "Close Other Tabs"),
            Self::CloseToRight => tr!("关闭右侧标签页", "Close Tabs to the Right"),
            Self::RevealTree => tr!("在侧边栏中显示", "Reveal in Sidebar"),
        }
    }
}

type MenuRow = Option<(Action, bool)>;
const MENU_WIDTH: f32 = 260.;
const ROW_HEIGHT: f32 = 27.;
const RULE_HEIGHT: f32 = 9.;

fn leaf_name(
    parent: &Path,
    name: &str,
    extension: Option<&std::ffi::OsStr>,
) -> io::Result<PathBuf> {
    let name = name.trim();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!(
                "请输入有效的文件或文件夹名称。",
                "Enter a valid file or folder name."
            ),
        ));
    }
    let mut path = parent.join(name);
    if path.extension().is_none()
        && let Some(extension) = extension
    {
        path.set_extension(extension);
    }
    Ok(path)
}

impl Inkling {
    pub(super) fn open_sidebar_menu(
        &mut self,
        target: SidebarTarget,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.prompting || self.sidebar_name_prompt.is_some() {
            return;
        }
        // A tab overflow list and this menu are mutually exclusive popups.
        self.dismiss_tab_overflow(window, cx);
        if let SidebarTarget::Tree(path, _) = &target {
            self.sidebar.select(Some(path.clone()));
        }
        let focus_handles = self
            .menu_rows(&target)
            .into_iter()
            .map(|row| match row {
                Some(_) => Some(cx.focus_handle().tab_stop(true)),
                _ => None,
            })
            .collect();
        let previous_focus = self
            .sidebar_menu
            .take()
            .and_then(|menu| menu.previous_focus)
            .or_else(|| window.focused(cx));
        self.outline_popover.after_outside_click();
        self.sidebar_menu = Some(SidebarMenu {
            target,
            position,
            previous_focus,
            focus_handles,
        });
        window.focus(&self.sidebar_menu_focus, cx);
        cx.notify();
    }

    /// Focus moved to another surface without going through this menu. Clear
    /// the menu only; restoring `previous_focus` would steal focus from the
    /// surface that just claimed it.
    pub(super) fn dismiss_sidebar_menu_from_focus_out(&mut self, cx: &mut Context<Self>) {
        if self.sidebar_menu.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn dismiss_sidebar_menu(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<SidebarTarget> {
        let menu = self.sidebar_menu.take()?;
        if let Some(focus) = menu.previous_focus {
            window.focus(&focus, cx);
        }
        cx.notify();
        Some(menu.target)
    }

    fn move_sidebar_menu_focus(
        &mut self,
        backwards: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(menu) = self.sidebar_menu.as_ref() else {
            return;
        };
        let rows = self.menu_rows(&menu.target);
        let handles = &menu.focus_handles;
        let enabled = rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| row.as_ref().filter(|(_, enabled)| *enabled).map(|_| index))
            .collect::<Vec<_>>();
        if enabled.is_empty() {
            return;
        }
        let current = enabled.iter().position(|index| {
            handles
                .get(*index)
                .and_then(Option::as_ref)
                .is_some_and(|handle| handle.is_focused(window))
        });
        let next = match (backwards, current) {
            (false, Some(current)) => (current + 1) % enabled.len(),
            (true, Some(0)) => enabled.len() - 1,
            (true, Some(current)) => current - 1,
            (false, None) => 0,
            (true, None) => enabled.len() - 1,
        };
        if let Some(handle) = handles.get(enabled[next]).and_then(Option::as_ref) {
            window.focus(handle, cx);
        }
    }

    fn activate_focused_sidebar_menu_item(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.sidebar_menu.as_ref() else {
            return;
        };
        let target = menu.target.clone();
        let rows = self.menu_rows(&target);
        let index = menu
            .focus_handles
            .iter()
            .position(|handle| {
                handle
                    .as_ref()
                    .is_some_and(|handle| handle.is_focused(window))
            })
            .or_else(|| {
                rows.iter()
                    .position(|row| row.as_ref().is_some_and(|(_, enabled)| *enabled))
            });
        let Some(action) = index
            .and_then(|index| rows.get(index))
            .and_then(Option::as_ref)
            .filter(|(_, enabled)| *enabled)
            .map(|(action, _)| *action)
        else {
            return;
        };
        if let Some(target) = self.dismiss_sidebar_menu(window, cx) {
            self.run_sidebar_action(target, action, window, cx);
        }
    }

    fn menu_rows(&self, target: &SidebarTarget) -> Vec<MenuRow> {
        use Action::*;
        let item = |action| Some((action, true));
        let enabled = |action, flag| Some((action, flag));
        let can_paste = self
            .sidebar_clipboard
            .as_ref()
            .is_some_and(|cb| self.folder.as_deref() == Some(&cb.root));
        match target {
            SidebarTarget::Tree(_, SidebarRowKind::Root) => vec![
                item(NewFile),
                item(NewFolder),
                enabled(Paste, can_paste),
                None,
                item(CopyPath),
                item(RevealSystem),
                None,
                item(RemoveRoot),
            ],
            SidebarTarget::Tree(..) => vec![
                item(NewFile),
                item(NewFolder),
                None,
                item(Copy),
                item(Cut),
                enabled(Paste, can_paste),
                None,
                item(Rename),
                item(Trash),
                None,
                item(CopyPath),
                item(RevealSystem),
            ],
            SidebarTarget::Opened(id) => {
                let tab = self.tabs.iter().find(|tab| tab.id == *id);
                let index = self.tabs.iter().position(|tab| tab.id == *id);
                let has_path = tab.and_then(|tab| tab.path()).is_some();
                let in_tree = tab
                    .and_then(|tab| tab.path())
                    .is_some_and(|path| self.entries.iter().any(|entry| entry.path == path));
                let can_close = tab.is_some();
                vec![
                    enabled(Close, can_close),
                    enabled(CloseOthers, can_close && self.tabs.len() > 1),
                    enabled(
                        CloseToRight,
                        can_close && index.is_some_and(|index| index + 1 < self.tabs.len()),
                    ),
                    None,
                    enabled(CopyPath, has_path),
                    enabled(RevealSystem, has_path),
                    None,
                    enabled(RevealTree, in_tree),
                ]
            }
        }
    }

    pub(super) fn render_sidebar_name_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let prompt = self.sidebar_name_prompt.as_ref()?;
        Some(
            deferred(
                div()
                    .id("sidebar-name-dialog-layout")
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p_4()
                    .child(
                        div()
                            .id("sidebar-name-dialog")
                            .w_full()
                            .max_w(px(460.))
                            .min_w_0()
                            .max_h(relative(1.))
                            .min_h_0()
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .rounded(px(12.))
                            .border_1()
                            .border_color(rgb(ui_border()))
                            .bg(rgb(ui_panel()))
                            .shadow_lg()
                            .p_5()
                            .text_color(rgb(ui_ink()))
                            .text_size(px(14.))
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(px(17.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(prompt.operation.title()),
                            )
                            .child(div().flex_none().child(prompt.input.clone()))
                            .when_some(prompt.error.clone(), |dialog, error| {
                                dialog.child(
                                    div()
                                        .id("sidebar-name-error")
                                        .min_h_0()
                                        .overflow_y_scroll()
                                        .text_color(rgb(super::ui_shell().danger))
                                        .child(error),
                                )
                            })
                            .child(
                                div()
                                    .flex()
                                    .flex_none()
                                    .justify_end()
                                    .gap_2()
                                    .child(
                                        div()
                                            .id("sidebar-name-cancel")
                                            .role(Role::Button)
                                            .focusable()
                                            .tab_stop(true)
                                            .track_focus(&prompt.cancel_focus)
                                            .px_3()
                                            .py_1()
                                            .rounded(px(5.))
                                            .cursor_pointer()
                                            .hover(|s| s.bg(rgb(ui_panel_hover())))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.dismiss_sidebar_name(window, cx)
                                            }))
                                            .child(tr!("取消", "Cancel")),
                                    )
                                    .child(
                                        div()
                                            .id("sidebar-name-submit")
                                            .debug_selector(|| "sidebar-name-submit".to_owned())
                                            .role(Role::Button)
                                            .focusable()
                                            .tab_stop(true)
                                            .track_focus(&prompt.submit_focus)
                                            .px_3()
                                            .py_1()
                                            .rounded(px(5.))
                                            .cursor_pointer()
                                            .text_color(rgb(ui_accent()))
                                            .hover(|s| s.bg(rgb(ui_panel_hover())))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.submit_sidebar_name(window, cx)
                                            }))
                                            .child(tr!("确定", "OK")),
                                    ),
                            ),
                    ),
            )
            .with_priority(12)
            .into_any_element(),
        )
    }

    pub(super) fn render_sidebar_overlays(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.sidebar_name_prompt.is_some() {
            // The backdrop still covers the whole window; the dialog's layout
            // is anchored separately to the document pane.
            return Some(
                deferred(header::window_overlay("sidebar-name-overlap").bg(super::ui_scrim()))
                    .with_priority(11)
                    .into_any_element(),
            );
        }
        let menu = self.sidebar_menu.as_ref()?;
        let rows = self.menu_rows(&menu.target);
        let focus_handles = &menu.focus_handles;
        let needed = 10.
            + rows
                .iter()
                .map(|row| {
                    if row.is_some() {
                        ROW_HEIGHT
                    } else {
                        RULE_HEIGHT
                    }
                })
                .sum::<f32>();
        let viewport = window.viewport_size();
        let bottom_limit = viewport.height.as_f32() - 4.;
        let (top, height) = match &menu.target {
            SidebarTarget::Opened(_) => {
                // Tabs are in the fixed row immediately after the window header.
                // Keep the whole row visible even when right-clicking its title.
                let top = header::editor_header_height() + header::second_row_height() + 4.;
                (top, needed.min((bottom_limit - top).max(1.)))
            }
            SidebarTarget::Tree(..) => {
                let height = needed.min((bottom_limit - 4.).max(1.));
                let top = menu
                    .position
                    .y
                    .as_f32()
                    .clamp(4., (bottom_limit - height).max(4.));
                (top, height)
            }
        };
        let width = MENU_WIDTH.min((viewport.width.as_f32() - 8.).max(1.));
        let left = menu
            .position
            .x
            .as_f32()
            .clamp(4., (viewport.width.as_f32() - width - 4.).max(4.));
        let items = rows
            .into_iter()
            .enumerate()
            .map(|(i, row)| match row {
                Some((action, enabled)) => {
                    let label = action.label();
                    let focus_handle = focus_handles.get(i).and_then(Option::as_ref).cloned();
                    div()
                        .id(SharedString::from(format!("sidebar-context-item-{i}")))
                        .debug_selector(move || format!("sidebar-context-item-{i}"))
                        .role(Role::MenuItem)
                        .aria_label(label)
                        .h(px(ROW_HEIGHT))
                        .flex_none()
                        .flex()
                        .items_center()
                        .rounded(px(4.))
                        .px_2()
                        .text_color(if enabled {
                            rgb(ui_ink())
                        } else {
                            rgb(ui_muted()).opacity(0.55)
                        })
                        .when_some(enabled.then_some(focus_handle).flatten(), |row, handle| {
                            row.track_focus(&handle)
                                .focusable()
                                .tab_stop(true)
                                .focus_visible(|s| s.bg(rgb(ui_panel_hover())))
                        })
                        .when(enabled, |row| {
                            row.cursor_pointer()
                                .hover(|s| s.bg(rgb(ui_panel_hover())))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if let Some(target) = this.dismiss_sidebar_menu(window, cx) {
                                        this.run_sidebar_action(target, action, window, cx);
                                    }
                                }))
                        })
                        .child(label)
                        .into_any_element()
                }
                None => div()
                    .h(px(RULE_HEIGHT))
                    .flex_none()
                    .flex()
                    .items_center()
                    .px_2()
                    .child(div().w_full().h(px(1.)).bg(rgb(ui_border())))
                    .into_any_element(),
            })
            .collect::<Vec<_>>();
        Some(
            deferred(
                header::window_overlay("sidebar-context-overlay")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            this.dismiss_sidebar_menu(window, cx);
                            cx.stop_propagation();
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|this, _, window, cx| {
                            this.dismiss_sidebar_menu(window, cx);
                            cx.stop_propagation();
                        }),
                    )
                    .child(
                        div()
                            .id("sidebar-context-menu")
                            .debug_selector(|| "sidebar-context-menu".to_owned())
                            .role(Role::Menu)
                            .aria_label(match &menu.target {
                                SidebarTarget::Tree(..) => tr!("文件操作", "File Actions"),
                                SidebarTarget::Opened(..) => tr!("标签页操作", "Tab Actions"),
                            })
                            .track_focus(&self.sidebar_menu_focus)
                            .tab_group()
                            .absolute()
                            .left(px(left))
                            .top(px(top))
                            .w(px(width))
                            .max_h(px(height))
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
                            // The app keymap resolves Escape before raw key handlers.
                            .on_action(cx.listener(|this, _: &super::CloseOverlay, window, cx| {
                                this.dismiss_sidebar_menu(window, cx);
                            }))
                            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                                match event.keystroke.key.as_str() {
                                    "up" => this.move_sidebar_menu_focus(true, window, cx),
                                    "down" => this.move_sidebar_menu_focus(false, window, cx),
                                    "enter" | "space" => {
                                        this.activate_focused_sidebar_menu_item(window, cx)
                                    }
                                    _ => return,
                                }
                                window.prevent_default();
                                cx.stop_propagation();
                            }))
                            .children(items),
                    ),
            )
            .with_priority(11)
            .into_any_element(),
        )
    }

    fn run_sidebar_action(
        &mut self,
        target: SidebarTarget,
        action: Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (path, kind) = match target {
            SidebarTarget::Tree(path, kind) => (path, kind),
            SidebarTarget::Opened(id) => {
                let Some(index) = self.tab_index(id) else {
                    return;
                };
                let path = self.tabs[index].path().map(Path::to_path_buf);
                match action {
                    Action::Close => {
                        self.reset_unsupported();
                        self.close_tab(id, window, cx);
                    }
                    Action::CloseOthers => {
                        self.reset_unsupported();
                        self.close_other_tabs(id, window, cx);
                    }
                    Action::CloseToRight => {
                        self.reset_unsupported();
                        self.close_tabs_to_right(id, window, cx);
                    }
                    Action::CopyPath => {
                        if let Some(path) = path {
                            cx.write_to_clipboard(ClipboardItem::new_string(
                                path.to_string_lossy().into_owned(),
                            ));
                        }
                    }
                    Action::RevealSystem => {
                        if let Some(path) = path {
                            cx.reveal_path(&path);
                        }
                    }
                    Action::RevealTree => {
                        if let Some(path) = path
                            && self.entries.iter().any(|entry| entry.path == path)
                        {
                            if !self.sidebar_visible {
                                self.show_sidebar_toggle(window, cx);
                            }
                            self.reveal_sidebar_path(&path, window, cx);
                        }
                    }
                    _ => {}
                }
                return;
            }
        };
        match action {
            Action::CopyPath => {
                cx.write_to_clipboard(ClipboardItem::new_string(
                    path.to_string_lossy().into_owned(),
                ));
                return;
            }
            Action::RevealSystem => {
                cx.reveal_path(&path);
                return;
            }
            _ => {}
        }
        let root = self.folder.clone().filter(|root| path.starts_with(root));
        let Some(root) = root else { return };
        let directory = kind != SidebarRowKind::File;
        let parent = if directory {
            path.clone()
        } else {
            path.parent().unwrap_or(&root).to_path_buf()
        };
        match action {
            Action::NewFile | Action::NewFolder => self.prompt_sidebar_name(
                root,
                NameOperation::Create {
                    parent,
                    directory: action == Action::NewFolder,
                },
                window,
                cx,
            ),
            Action::Rename if path != root => {
                self.prompt_sidebar_name(root, NameOperation::Rename(path, directory), window, cx)
            }
            Action::Copy | Action::Cut if path != root => {
                self.sidebar_clipboard = Some(TreeClipboard {
                    root,
                    path,
                    cut: action == Action::Cut,
                })
            }
            Action::Paste => self.paste_sidebar_entry(root, parent, window, cx),
            Action::Trash if path != root => self.trash_sidebar_entry(root, path, window, cx),
            Action::RemoveRoot if path == root => {
                self.folder_scan_generation += 1;
                self.stop_workspace_watch();
                self.busy = false;
                self.folder = None;
                self.entries = Default::default();
                self.sidebar.set_workspace(None);
                self.sidebar_clipboard = None;
                self.sidebar_browse_scroll = None;
                self.reset_sidebar_search_after_workspace_scan(window, cx);
                self.persist_session(cx);
                self.update_title(window);
                cx.notify();
            }
            _ => {}
        }
    }

    fn prompt_sidebar_name(
        &mut self,
        root: PathBuf,
        operation: NameOperation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let initial = match &operation {
            NameOperation::Rename(path, _) => path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            _ => String::new(),
        };
        let input = cx.new(|cx| {
            let mut input = SearchInput::new_with(
                "sidebar-name-input",
                tr!("输入名称…", "Enter a name…"),
                tr!("文件或文件夹名称", "File or folder name"),
                window,
                cx,
            )
            .with_field_size(px(36.), px(14.));
            input.set_content(&initial, cx);
            let end = match &operation {
                NameOperation::Rename(path, false) => path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .map_or(initial.len(), str::len),
                _ => initial.len(),
            };
            input.selected_range = 0..end;
            input
        });
        let subscription =
            cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
                SearchEvent::Submitted => this.submit_sidebar_name(window, cx),
                SearchEvent::Cancelled => this.dismiss_sidebar_name(window, cx),
                SearchEvent::Changed => {
                    if let Some(prompt) = &mut this.sidebar_name_prompt
                        && prompt.error.take().is_some()
                    {
                        cx.notify();
                    }
                }
                _ => {}
            });
        self.sidebar_name_prompt = Some(SidebarNamePrompt {
            root,
            operation,
            input,
            error: None,
            cancel_focus: cx.focus_handle(),
            submit_focus: cx.focus_handle(),
            _input_subscription: subscription,
        });
        cx.notify();
    }

    pub(super) fn dismiss_sidebar_name(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_name_prompt = None;
        window.focus(&self.sidebar_focus, cx);
        cx.notify();
    }

    pub(super) fn submit_sidebar_name(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prompt) = &self.sidebar_name_prompt else {
            return;
        };
        if prompt.input.read(cx).is_composing() {
            let input = prompt.input.clone();
            input.update(cx, |input, cx| {
                input.cancel_composition(window, cx);
            });
            return;
        }
        let root = prompt.root.clone();
        let operation = prompt.operation.clone();
        let name = prompt.input.read(cx).content.clone();
        let destination = match &operation {
            NameOperation::Create { parent, directory } => leaf_name(
                parent,
                &name,
                (!directory).then_some(std::ffi::OsStr::new("md")),
            ),
            NameOperation::Rename(path, directory) => leaf_name(
                path.parent().unwrap_or(&root),
                &name,
                if *directory { None } else { path.extension() },
            ),
        };
        let destination = match destination {
            Ok(path) => path,
            Err(error) => {
                if let Some(prompt) = &mut self.sidebar_name_prompt {
                    prompt.error = Some(error.to_string());
                }
                cx.notify();
                return;
            }
        };
        self.dismiss_sidebar_name(window, cx);
        if self.folder.as_deref() != Some(&root) {
            return;
        }
        match operation {
            NameOperation::Rename(path, _) if path != destination => {
                self.move_sidebar_entry(&root, &path, &destination, window, cx)
            }
            NameOperation::Rename(..) => {}
            NameOperation::Create { directory, .. } => {
                let Ok(relative) = destination.strip_prefix(&root).map(Path::to_path_buf) else {
                    return;
                };
                let create_root = root.clone();
                let task = cx.background_spawn(async move {
                    if directory {
                        workspace::create_folder(&create_root, &relative)
                    } else {
                        workspace::create_note(&create_root, &relative)
                    }
                });
                cx.spawn_in(window, async move |this, cx| {
                    let result = task.await;
                    let _ = cx.update(|window, cx| {
                        this.update(cx, |this, cx| match result {
                            Ok(path) if this.folder.as_deref() == Some(&root) => {
                                if directory {
                                    this.refresh_folder_revealing(path, window, cx);
                                } else {
                                    this.sidebar.reveal_path(&root, &path);
                                    this.open_tree_selection(path, window, cx);
                                    this.refresh_folder(window, cx);
                                }
                            }
                            Ok(_) => {}
                            Err(error) => this.show_alert(
                                tr!("新建失败", "Couldn't create the item"),
                                error.to_string(),
                                window,
                                cx,
                            ),
                        })
                    });
                })
                .detach();
            }
        }
    }

    fn paste_sidebar_entry(
        &mut self,
        root: PathBuf,
        parent: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(copy) = self
            .sidebar_clipboard
            .clone()
            .filter(|copy| copy.root == root)
        else {
            return;
        };
        if copy.cut {
            let Some(name) = copy.path.file_name() else {
                return;
            };
            let destination = parent.join(name);
            if destination != copy.path {
                self.move_sidebar_entry(&root, &copy.path, &destination, window, cx);
            }
            return;
        }
        let (Ok(from), Ok(to)) = (
            copy.path.strip_prefix(&root).map(Path::to_path_buf),
            parent.strip_prefix(&root).map(Path::to_path_buf),
        ) else {
            return;
        };
        let copy_root = root.clone();
        let task =
            cx.background_spawn(async move { workspace::copy_entry(&copy_root, &from, &to) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| match result {
                    Ok(path) if this.folder.as_deref() == Some(&root) => {
                        this.sidebar.reveal_path(&root, &path);
                        this.refresh_folder(window, cx);
                    }
                    Ok(_) => {}
                    Err(error) => this.show_alert(
                        tr!("粘贴失败", "Couldn't paste"),
                        error.to_string(),
                        window,
                        cx,
                    ),
                })
            });
        })
        .detach();
    }

    pub(super) fn move_sidebar_entry(
        &mut self,
        root: &Path,
        source: &Path,
        destination: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Ok(from), Ok(to)) = (source.strip_prefix(root), destination.strip_prefix(root)) else {
            return;
        };
        // Keep disk writes and path changes serialized with editor events.
        if self.finish_table_editor(window, cx) == super::TableFinish::Rejected {
            return;
        }
        // Predict the managed-asset migration before the move so open tabs can
        // mirror the same link rewrite that the workspace applies on disk. A
        // note move can also rewrite sibling notes in the same folder, so a
        // saving sibling must block it too: the rewrite would race that save.
        let asset_move = super::planned_note_asset_move(source, destination);
        let rewrites_siblings = asset_move.is_some();
        if self.tabs.iter().any(|tab| {
            tab.saving
                && tab.path().is_some_and(|path| {
                    path.starts_with(source)
                        || (rewrites_siblings && path.parent() == source.parent())
                })
        }) {
            self.show_alert(
                tr!("文件仍在保存", "Still saving"),
                tr!(
                    "请等保存完成后再移动或重命名。",
                    "Wait for the save to finish before moving or renaming."
                ),
                window,
                cx,
            );
            return;
        }
        // Refuse while a background image import still targets an affected tab.
        // This mirrors workspace switching, which waits for imports before
        // changing paths: a move mid-import can recreate the old `.assets`
        // directory or leave inserted links pointing at the old folder name.
        let image_importing = self.image_imports_inflight > 0
            || self.tabs.iter().any(|tab| {
                tab.path()
                    .is_some_and(|path| workspace::reroot_path(path, source, destination).is_some())
                    && self.pending_image_imports.contains_key(&tab.id)
            });
        if image_importing {
            self.show_alert(
                tr!("图片正在导入", "Images still importing"),
                tr!(
                    "请等图片导入完成后再移动或重命名。",
                    "Wait for the image import to finish before moving or renaming."
                ),
                window,
                cx,
            );
            return;
        }
        // A dirty buffer keeps its own text, so its compare-and-swap baseline
        // must stay trustworthy across the move. Refuse when a conflict is
        // already known, or when the disk no longer matches the baseline the
        // polling pass saw (TOCTOU between poll and move). Otherwise the move
        // could silently adopt external bytes and let a later save overwrite
        // the external edit.
        let mut dirty_disk_baselines: Vec<(u64, String)> = Vec::new();
        let mut dirty_conflict = false;
        for tab in &self.tabs {
            if !tab.dirty {
                continue;
            }
            let Some(previous_path) = tab.path() else {
                continue;
            };
            if workspace::reroot_path(previous_path, source, destination).is_none() {
                continue;
            }
            if tab.external_changed || tab.write_blocked {
                dirty_conflict = true;
                break;
            }
            let Some(document) = tab.document.as_ref() else {
                continue;
            };
            // Capture the baseline text before the exact raw-byte comparison so
            // a write between the two reads can only make the comparison fail,
            // never let stale text become the adopted baseline.
            let Ok((_, disk_text)) = document.reload() else {
                dirty_conflict = true;
                break;
            };
            // Exact raw-byte comparison avoids re-encoding differences (for
            // example mixed line endings) that would reject an untouched file.
            if !matches!(
                document.external_change(),
                Ok(crate::document::ExternalChange::Unchanged)
            ) {
                dirty_conflict = true;
                break;
            }
            dirty_disk_baselines.push((tab.id, disk_text));
        }
        if dirty_conflict {
            self.show_alert(
                tr!("文件已在磁盘上更改", "The file changed on disk"),
                tr!(
                    "请先处理外部修改，再移动或重命名。",
                    "Resolve the external change before moving or renaming."
                ),
                window,
                cx,
            );
            return;
        }
        match workspace::rename_entry_with_assets(root, from, to) {
            Ok(notice) => {
                if let Some(clipboard) = &mut self.sidebar_clipboard
                    && let Some(path) = workspace::reroot_path(&clipboard.path, source, destination)
                {
                    if clipboard.cut {
                        self.sidebar_clipboard = None;
                    } else {
                        clipboard.path = path;
                    }
                }
                let mut refresh_active_outline = false;
                let mut dirty_link_edits: DirtyLinkEdits = Vec::new();
                let mut needs_source_force_notice = false;
                for (index, tab) in self.tabs.iter_mut().enumerate() {
                    let Some(previous_path) = tab.path().map(Path::to_path_buf) else {
                        continue;
                    };
                    let Some(path) = workspace::reroot_path(&previous_path, source, destination)
                    else {
                        continue;
                    };
                    // Every affected tab adopts the moved file's new bytes and
                    // disk stamp so a later save compares against the current
                    // file. Reload through the existing document so flags such
                    // as `can_replace` survive.
                    let reload = if crate::document::DocumentKind::from_path(&path).is_none() {
                        None
                    } else {
                        match tab.document.as_ref() {
                            Some(document) => {
                                let mut document = document.clone();
                                document.path = path.clone();
                                document.reload().ok()
                            }
                            None => None,
                        }
                    };
                    if let Some(document) = &mut tab.document {
                        document.path = path.clone();
                    }
                    if let Some(kind) = crate::document::DocumentKind::from_path(&path) {
                        if tab.document_kind != kind {
                            tab.semantics.invalidate();
                            tab.outline.clear();
                            tab.outline_revision = None;
                            tab.outline_pending = None;
                        }
                        tab.document_kind = kind;
                    }
                    tab.external_reload_generation += 1;
                    tab.path_hint = Some(path.clone());
                    tab.editor.update(cx, |editor, cx| {
                        editor.set_document_path(Some(path.clone()), window, cx)
                    });
                    // A dirty buffer never takes the disk text, so mirror the
                    // move's old->new asset folder link rewrite in memory. The
                    // next save then writes the new links, not the old.
                    let mut rewrote_dirty_buffer = false;
                    if tab.dirty
                        && previous_path.as_path() == source
                        && let Some(asset_move) = asset_move
                            .as_ref()
                            .filter(|asset_move| asset_move.rewrites_links())
                    {
                        let editor = tab.editor.clone();
                        let current = editor.read(cx).text(cx);
                        let rewritten = crate::assets::rewrite_asset_links(
                            &current,
                            &asset_move.old_name,
                            &asset_move.new_name,
                        );
                        if rewritten != current {
                            let edits = asset_link_edit_ranges(&current, &rewritten);
                            if !edits.is_empty() {
                                dirty_link_edits.push((tab.id, edits));
                                rewrote_dirty_buffer = true;
                            }
                        }
                    }
                    let dirty_baseline = dirty_disk_baselines
                        .iter()
                        .find(|(id, _)| *id == tab.id)
                        .map(|(_, text)| text.as_str());
                    // The workspace skipped this note's link rewrite because its
                    // bytes changed during the move. Never adopt the reloaded
                    // bytes as a migrated baseline: the external content must
                    // stay flagged until the user resolves it.
                    let rewrite_conflicted =
                        notice.rewrite_conflict.is_some() && previous_path.as_path() == source;
                    if let Some((document, text)) = reload {
                        let editor = tab.editor.clone();
                        // A dirty buffer may adopt the new bytes as its
                        // compare-and-swap baseline when the reloaded disk text
                        // is unchanged from its old baseline, or when it is
                        // exactly the expected migration of that baseline. The
                        // first case covers a move whose link rewrite never
                        // committed (for example a recovery failure): the disk
                        // still holds the baseline text, so there is no real
                        // external edit to flag. On a mismatch, keep the old
                        // baseline and surface the conflict so a later save
                        // cannot overwrite an external edit. Compute this before
                        // `text` is moved into `load_for_mode` for a clean tab.
                        let baseline_is_migrated = match dirty_baseline {
                            Some(old_disk_text) => {
                                text.as_str() == old_disk_text
                                    || (!rewrite_conflicted
                                        && text.as_str()
                                            == expected_migrated_disk_text(
                                                old_disk_text,
                                                asset_move.as_ref(),
                                            ))
                            }
                            None => !rewrite_conflicted,
                        };
                        // Only a clean buffer may take the disk text wholesale.
                        let reloaded_text = !tab.dirty && editor.read(cx).text(cx) != text;
                        if reloaded_text {
                            let mode = editor.read(cx).mode();
                            let viewport =
                                editor.update(cx, |editor, cx| editor.viewport_anchor(cx));
                            editor.update(cx, |editor, cx| {
                                editor.load_for_mode(text, mode, window, cx);
                                editor.restore_viewport_anchor(viewport, cx);
                            });
                            // Reading mode never shows a Rich fallback. Only
                            // consume the one-shot reason when the editor really
                            // ended up in Source; otherwise a later Rich switch
                            // would report the same fallback late.
                            if editor.read(cx).mode() == Mode::Source {
                                needs_source_force_notice |= editor
                                    .update(cx, |editor, _| editor.take_source_force_reason())
                                    .is_some();
                            }
                        }
                        if baseline_is_migrated {
                            tab.document = Some(document);
                            tab.external_changed = false;
                            tab.external_prompt_disk_revision = None;
                            tab.write_blocked = false;
                        } else {
                            // `tab.document` still holds the pre-move
                            // `bytes_on_disk` baseline (its path was already
                            // rebased above), so the next save fails the
                            // compare-and-swap and enters the conflict flow.
                            tab.external_changed = true;
                            tab.external_prompt_disk_revision = None;
                        }
                        if reloaded_text || rewrote_dirty_buffer {
                            tab.semantics.invalidate();
                            tab.outline_revision = None;
                            tab.outline_pending = None;
                            tab.outline.clear();
                        }
                        if !tab.dirty {
                            tab.committed_disk_revision = tab.revision;
                        }
                    } else {
                        // No reload means the new path is not a supported
                        // document or the read failed. A dirty buffer keeps its
                        // old baseline; flag the conflict instead of quietly
                        // accepting moved bytes. A skipped rewrite is always a
                        // conflict, even for a clean tab.
                        if rewrite_conflicted || (tab.dirty && dirty_baseline.is_some()) {
                            tab.external_changed = true;
                            tab.external_prompt_disk_revision = None;
                        }
                        if rewrote_dirty_buffer {
                            tab.semantics.invalidate();
                            tab.outline_revision = None;
                            tab.outline_pending = None;
                            tab.outline.clear();
                        }
                    }
                    refresh_active_outline |= self.active == Some(index);
                }
                // Sibling notes stay at the same path, so the reroot loop above
                // never sees them. The workspace rewrote some of their links on
                // disk and skipped others because they changed concurrently.
                // Flag every open sibling tab so activation or polling reloads a
                // clean buffer or prompts over a dirty one instead of leaving a
                // stale buffer or an immediate autosave conflict.
                let mut active_sibling = None;
                for path in notice
                    .rewritten_siblings
                    .iter()
                    .chain(notice.conflicted_siblings.iter())
                {
                    let Some(index) = self
                        .tabs
                        .iter()
                        .position(|tab| tab.path() == Some(path.as_path()))
                    else {
                        continue;
                    };
                    let tab = &mut self.tabs[index];
                    tab.external_reload_generation = tab.external_reload_generation.wrapping_add(1);
                    tab.external_changed = true;
                    tab.external_prompt_disk_revision = None;
                    if self.active == Some(index) {
                        // Polling skips tabs already flagged `external_changed`,
                        // so an active sibling would stay stale (and its
                        // autosave silently stay off) until the user switched
                        // away and back. Reload or prompt now instead.
                        active_sibling = Some(tab.id);
                    }
                    refresh_active_outline |= self.active == Some(index);
                }
                if let Some(id) = active_sibling {
                    self.present_external_change(id, window, cx);
                }
                for (id, edits) in dirty_link_edits {
                    if let Some(index) = self.tab_index(id) {
                        let editor = self.tabs[index].editor.clone();
                        editor.update(cx, |editor, cx| {
                            // Apply bottom-up so earlier byte ranges stay valid.
                            // Each link/line is its own edit instead of
                            // replacing the whole document and resetting the
                            // caret to the document end.
                            for (range, replacement) in edits.into_iter().rev() {
                                editor.replace_bytes(range, &replacement, window, cx);
                            }
                        });
                    }
                }
                if needs_source_force_notice {
                    self.show_source_force_notice(window, cx);
                }
                self.sidebar.rebase_paths(source, destination);
                self.sidebar.reveal_path(root, destination);
                if self
                    .unsupported
                    .as_ref()
                    .is_some_and(|file| file.path.starts_with(source))
                {
                    self.dismiss_unsupported(window, cx);
                }
                if let Some(index) = self.active
                    && self.tabs[index].mode(cx) == Mode::Reading
                {
                    self.ensure_reader(index, window, cx);
                } else if let Some(index) = self.active.filter(|_| refresh_active_outline) {
                    self.request_open_semantics(index, window, cx);
                    self.refresh_quick_outline(index, cx);
                }
                self.update_title(window);
                if self.tabs.iter().any(|tab| tab.dirty) {
                    self.schedule_recovery_snapshot(window, cx);
                }
                // `rename_entry_with_assets` migrated the sibling folder, so
                // do not claim the images stayed behind. Only a note move that
                // had no managed assets still needs the old warning.
                if !notice.is_dir && asset_move.is_none() {
                    self.warn_after_note_move(source, destination, window, cx);
                }
                if let Some(conflict) = &notice.rewrite_conflict {
                    self.show_alert(
                        tr!("链接未重写", "Links were not rewritten"),
                        trf!(
                            "“{path}”在移动过程中被其他程序修改。文件已移动到新位置，外部内容已保留，但图片链接未更新；请检查该笔记的链接。",
                            "“{path}” was changed by another application during the move. The file moved and the external content was kept, but its image links were not updated; check the links in that note.",
                            path = conflict.path.display(),
                        ),
                        window,
                        cx,
                    );
                }
                if !notice.conflicted_siblings.is_empty() {
                    let paths = notice
                        .conflicted_siblings
                        .iter()
                        .map(|path| path.display().to_string())
                        .collect::<Vec<_>>()
                        .join("\n");
                    self.show_alert(
                        tr!(
                            "部分笔记链接未重写",
                            "Some sibling links were not rewritten"
                        ),
                        trf!(
                            "以下笔记在移动过程中被其他程序修改。已保留其内容，但指向图片文件夹的链接未更新：\n{paths}",
                            "These notes were changed by another application during the move. Their content was kept, but links to the image folder were not updated:\n{paths}",
                            paths = paths,
                        ),
                        window,
                        cx,
                    );
                }
                if let Some(warning) = &notice.durability_warning {
                    self.show_alert(
                        tr!(
                            "移动已完成，但未确认持久化",
                            "Move completed but durability is unconfirmed"
                        ),
                        warning.clone(),
                        window,
                        cx,
                    );
                }
                if let Some(warning) = &notice.recovery_warning {
                    self.show_alert(
                        tr!("移动只完成了一部分", "Move completed with warnings"),
                        warning.clone(),
                        window,
                        cx,
                    );
                }
                self.refresh_folder(window, cx);
            }
            Err(error) => self.show_alert(
                tr!("无法移动或重命名", "Couldn't move or rename"),
                error.to_string(),
                window,
                cx,
            ),
        }
    }

    pub(super) fn trash_sidebar_entry(
        &mut self,
        root: PathBuf,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.prompting || self.sidebar_name_prompt.is_some() {
            return;
        }
        if path == root || !path.starts_with(&root) {
            self.show_alert(
                trf!(
                    "无法移到{destination}",
                    "Couldn't move to {destination}",
                    destination = workspace::recycle_destination()
                ),
                tr!(
                    "只能处理当前工作区内的项目。",
                    "You can only move items inside the current workspace."
                ),
                window,
                cx,
            );
            return;
        }
        let cancel_focus = cx.focus_handle();
        self.recycle_prompt = Some(RecyclePrompt {
            root,
            path,
            previous_focus: window.focused(cx),
            cancel_focus: cancel_focus.clone(),
            confirm_focus: cx.focus_handle(),
            recycling: false,
        });
        self.prompting = true;
        window.focus(&cancel_focus, cx);
        cx.notify();
    }

    pub(super) fn dismiss_recycle_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prompt) = self.recycle_prompt.take() else {
            return;
        };
        if let Some(focus) = prompt.previous_focus {
            window.focus(&focus, cx);
        }
        self.prompting = false;
        self.schedule_alert_pump(window, cx);
        self.drain_pending_external_presents(window, cx);
        cx.notify();
    }

    fn confirm_recycle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prompt) = self
            .recycle_prompt
            .as_ref()
            .filter(|prompt| !prompt.recycling)
        else {
            return;
        };
        let (root, path) = (prompt.root.clone(), prompt.path.clone());
        if self.folder.as_deref() != Some(&root)
            || self.finish_table_editor(window, cx) == super::TableFinish::Rejected
        {
            self.dismiss_recycle_dialog(window, cx);
            return;
        }
        if self.tabs.iter().any(|tab| {
            (tab.dirty || tab.saving) && tab.path().is_some_and(|open| open.starts_with(&path))
        }) {
            self.dismiss_recycle_dialog(window, cx);
            self.show_alert(
                tr!("存在未保存的文件", "Unsaved files"),
                tr!(
                    "请先保存工作区内打开的文件。",
                    "Save the open files in this workspace first."
                ),
                window,
                cx,
            );
            return;
        }
        let Ok(relative) = path.strip_prefix(&root).map(Path::to_path_buf) else {
            self.dismiss_recycle_dialog(window, cx);
            return;
        };
        if let Some(prompt) = &mut self.recycle_prompt {
            prompt.recycling = true;
            window.focus(&prompt.confirm_focus, cx);
        }
        cx.notify();
        let recycle_root = root.clone();
        let task =
            cx.background_spawn(async move { workspace::recycle_entry(&recycle_root, &relative) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    this.dismiss_recycle_dialog(window, cx);
                    match result {
                        Ok(()) => {
                            if this
                                .sidebar_clipboard
                                .as_ref()
                                .is_some_and(|clip| clip.path.starts_with(&path))
                            {
                                this.sidebar_clipboard = None;
                            }
                            let ids = this
                                .tabs
                                .iter()
                                .filter_map(|tab| {
                                    (!tab.dirty
                                        && !tab.saving
                                        && tab.path().is_some_and(|open| open.starts_with(&path)))
                                    .then_some(tab.id)
                                })
                                .collect::<Vec<_>>();
                            for id in ids {
                                this.remove_tab(id, window, cx);
                            }
                            if this.folder.as_deref() == Some(&root) {
                                this.sidebar.select(None);
                                this.refresh_folder(window, cx);
                            }
                        }
                        Err(error) => {
                            this.show_alert(
                                trf!(
                                    "移到{destination}失败",
                                    "Couldn't move to {destination}",
                                    destination = workspace::recycle_destination()
                                ),
                                error.to_string(),
                                window,
                                cx,
                            );
                        }
                    }
                })
            });
        })
        .detach();
    }

    pub(super) fn render_recycle_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let prompt = self.recycle_prompt.as_ref()?;
        let title = trf!(
            "将「{name}」移到{destination}？",
            "Move “{name}” to {destination}?",
            name = prompt
                .path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy(),
            destination = workspace::recycle_destination(),
        );
        let button = |id, label, focus: &FocusHandle| {
            div()
                .id(id)
                .role(Role::Button)
                .track_focus(focus)
                .h(px(32.))
                .min_w(px(68.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(6.))
                .border_1()
                .border_color(rgb(ui_border()))
                .focus_visible(|s| s.border_color(rgb(ui_accent())))
                .when(!prompt.recycling, |s| s.cursor_pointer())
                .child(label)
        };
        Some(
            deferred(
                header::window_overlay("recycle-dialog-overlay")
                    .bg(super::ui_scrim())
                    .flex()
                    .items_center()
                    .justify_center()
                    .p_4()
                    .on_action(cx.listener(|this, _: &super::CloseOverlay, window, cx| {
                        if this
                            .recycle_prompt
                            .as_ref()
                            .is_some_and(|prompt| !prompt.recycling)
                        {
                            this.dismiss_recycle_dialog(window, cx);
                        }
                    }))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        if let Some(prompt) = this
                            .recycle_prompt
                            .as_ref()
                            .filter(|prompt| !prompt.recycling)
                        {
                            let confirm = prompt.confirm_focus.is_focused(window);
                            match event.keystroke.key.as_str() {
                                "escape" => this.dismiss_recycle_dialog(window, cx),
                                "enter" | "space" if confirm => this.confirm_recycle(window, cx),
                                "enter" | "space" => this.dismiss_recycle_dialog(window, cx),
                                "tab" => window.focus(
                                    if confirm {
                                        &prompt.cancel_focus
                                    } else {
                                        &prompt.confirm_focus
                                    },
                                    cx,
                                ),
                                _ => {}
                            }
                        }
                        window.prevent_default();
                        cx.stop_propagation();
                    }))
                    .child(
                        div()
                            .id("recycle-dialog")
                            .role(Role::Group)
                            .aria_label(title.clone())
                            .w_full()
                            .max_w(px(420.))
                            .min_w_0()
                            .max_h(relative(1.))
                            .min_h_0()
                            .overflow_hidden()
                            .occlude()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .rounded(px(12.))
                            .border_1()
                            .border_color(rgb(ui_border()))
                            .bg(rgb(ui_panel()))
                            .shadow_lg()
                            .p_5()
                            .text_color(rgb(ui_ink()))
                            .text_size(px(14.))
                            .child(
                                div()
                                    .id("recycle-dialog-message")
                                    .min_h_0()
                                    .overflow_y_scroll()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_size(px(17.))
                                    .child(title),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_none()
                                    .justify_end()
                                    .gap_2()
                                    .child(
                                        button(
                                            "recycle-cancel",
                                            tr!("取消", "Cancel"),
                                            &prompt.cancel_focus,
                                        )
                                        .hover(|s| s.bg(rgb(ui_panel_hover())))
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                if this
                                                    .recycle_prompt
                                                    .as_ref()
                                                    .is_some_and(|prompt| !prompt.recycling)
                                                {
                                                    this.dismiss_recycle_dialog(window, cx);
                                                }
                                            }),
                                        ),
                                    )
                                    .child(
                                        button(
                                            "recycle-confirm",
                                            workspace::recycle_confirm_label(),
                                            &prompt.confirm_focus,
                                        )
                                        .border_color(rgb(super::ui_shell().danger))
                                        .text_color(rgb(super::ui_shell().danger))
                                        .hover(|style| style.bg(rgb(ui_panel_hover())))
                                        .focus_visible(|style| {
                                            style.border_color(rgb(super::ui_shell().danger))
                                        })
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.confirm_recycle(window, cx)
                                            }),
                                        ),
                                    ),
                            ),
                    ),
            )
            .with_priority(20)
            .into_any_element(),
        )
    }

    fn close_other_tabs(&mut self, keep_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.prompting || self.finish_table_editor(window, cx) == super::TableFinish::Rejected {
            return;
        }
        let ids = self
            .tabs
            .iter()
            .filter(|tab| tab.id != keep_id)
            .map(|tab| tab.id)
            .collect::<Vec<_>>();
        // Saved tabs can close immediately; remaining tabs go through the
        // same save/discard flow as an individual close, one at a time.
        self.close_tab_queue = ids.into();
        self.advance_close_tab_queue(window, cx);
    }

    fn close_tabs_to_right(&mut self, keep_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.prompting || self.finish_table_editor(window, cx) == super::TableFinish::Rejected {
            return;
        }
        let Some(index) = self.tab_index(keep_id) else {
            return;
        };
        let ids = self.tabs[index + 1..]
            .iter()
            .map(|tab| tab.id)
            .collect::<Vec<_>>();
        if ids.is_empty() {
            return;
        }
        // Reuse the per-tab close queue so unsaved tabs keep the same
        // save/discard prompts as a single close.
        self.close_tab_queue = ids.into();
        self.advance_close_tab_queue(window, cx);
    }
}

/// The disk text a moved note should contain after the workspace applies the
/// same managed-asset link rewrite. A dirty tab may adopt this as its new
/// compare-and-swap baseline only when it matches what was actually reloaded.
fn expected_migrated_disk_text(
    old_disk_text: &str,
    asset_move: Option<&super::PlannedNoteAssetMove>,
) -> String {
    match asset_move.filter(|asset_move| asset_move.rewrites_links()) {
        Some(asset_move) => crate::assets::rewrite_asset_links(
            old_disk_text,
            &asset_move.old_name,
            &asset_move.new_name,
        ),
        None => old_disk_text.to_owned(),
    }
}

/// Splits a whole-buffer link rewrite into per-line edit ranges.
///
/// `rewrite_asset_links` never adds or removes line breaks, so the original
/// and rewritten text have aligned lines. Replacing only the changed span of
/// each affected line keeps unrelated text (and its undo entries) untouched
/// instead of resetting the caret to the document end with one full-range
/// `replace_bytes`.
fn asset_link_edit_ranges(original: &str, rewritten: &str) -> Vec<(Range<usize>, String)> {
    if original == rewritten {
        return Vec::new();
    }
    let mut edits = Vec::new();
    let mut offset = 0usize;
    let mut old_lines = original.split_inclusive('\n');
    let mut new_lines = rewritten.split_inclusive('\n');
    loop {
        match (old_lines.next(), new_lines.next()) {
            (Some(old_line), Some(new_line)) => {
                if old_line != new_line {
                    let prefix = common_prefix_bytes(old_line, new_line);
                    let suffix = common_suffix_bytes(&old_line[prefix..], &new_line[prefix..]);
                    let old_end = old_line.len() - suffix;
                    let new_end = new_line.len() - suffix;
                    edits.push((
                        offset + prefix..offset + old_end,
                        new_line[prefix..new_end].to_owned(),
                    ));
                }
                offset += old_line.len();
            }
            (None, None) => break,
            // Line counts should always match; fall back to one bounded edit
            // rather than producing inconsistent ranges.
            _ => return vec![(0..original.len(), rewritten.to_owned())],
        }
    }
    edits
}

fn common_prefix_bytes(left: &str, right: &str) -> usize {
    let mut bytes = 0;
    for (left_char, right_char) in left.chars().zip(right.chars()) {
        if left_char != right_char {
            break;
        }
        bytes += left_char.len_utf8();
    }
    bytes
}

fn common_suffix_bytes(left: &str, right: &str) -> usize {
    let mut bytes = 0;
    for (left_char, right_char) in left.chars().rev().zip(right.chars().rev()) {
        if left_char != right_char {
            break;
        }
        bytes += left_char.len_utf8();
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::{asset_link_edit_ranges, expected_migrated_disk_text};
    use crate::app::PlannedNoteAssetMove;

    fn apply_edits(original: &str, edits: &[(std::ops::Range<usize>, String)]) -> String {
        let mut output = String::new();
        let mut cursor = 0;
        for (range, replacement) in edits {
            output.push_str(&original[cursor..range.start]);
            output.push_str(replacement);
            cursor = range.end;
        }
        output.push_str(&original[cursor..]);
        output
    }

    #[test]
    fn identical_text_produces_no_edits() {
        assert!(asset_link_edit_ranges("same\n", "same\n").is_empty());
    }

    #[test]
    fn dirty_baseline_migration_matches_the_workspace_rewrite() {
        let renamed = PlannedNoteAssetMove {
            old_name: "Old-Note.assets".into(),
            new_name: "New-Note.assets".into(),
        };
        assert_eq!(
            expected_migrated_disk_text("![x](Old-Note.assets/x.png)\n", Some(&renamed)),
            "![x](New-Note.assets/x.png)\n"
        );
        // Moving the note to another folder keeps the asset folder name and
        // therefore leaves the disk text untouched.
        let folder_only = PlannedNoteAssetMove {
            old_name: "Note.assets".into(),
            new_name: "Note.assets".into(),
        };
        assert_eq!(
            expected_migrated_disk_text("![x](Note.assets/x.png)\n", Some(&folder_only)),
            "![x](Note.assets/x.png)\n"
        );
        assert_eq!(
            expected_migrated_disk_text("plain\n", None),
            "plain\n".to_owned()
        );
    }

    #[test]
    fn each_changed_line_is_a_separate_edit() {
        let original = "![a](Old-Note.assets/a.png)\n\n![b](Old-Note.assets/b.png)\ntrailing\n";
        let rewritten = "![a](New-Note.assets/a.png)\n\n![b](New-Note.assets/b.png)\ntrailing\n";
        let edits = asset_link_edit_ranges(original, rewritten);
        assert_eq!(edits.len(), 2, "{edits:?}");
        assert_eq!(apply_edits(original, &edits), rewritten);
        // Each edit is the minimal differing span of one line, not the whole
        // document and not the unchanged `.assets` suffix.
        for (range, replacement) in &edits {
            assert!(!original[range.clone()].contains('\n'));
            assert_eq!(replacement, "New");
        }
    }

    #[test]
    fn edits_respect_multibyte_boundaries() {
        let original = "笔记：![图](Old-Note.assets/图.png)\n尾行\n";
        let rewritten = "笔记：![图](New-Note.assets/图.png)\n尾行\n";
        let edits = asset_link_edit_ranges(original, rewritten);
        assert_eq!(edits.len(), 1);
        assert_eq!(apply_edits(original, &edits), rewritten);
    }
}
