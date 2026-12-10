//! File sidebar state and rendering.
//!
//! The model is intentionally independent from GPUI. A rescan replaces the
//! workspace entries, but the user's folder folds live here and are keyed by
//! stable absolute paths. Revealing the active file is a one-shot transition:
//! once the current path has been revealed, later renders and rescans do not
//! reopen a folder the user has deliberately collapsed.

use super::sidebar_menu::SidebarTarget;
use super::{
    Command, MACOS_TITLEBAR_HEIGHT, header, ui_accent, ui_border, ui_font_family, ui_ink, ui_muted,
    ui_panel, ui_panel_hover, ui_selection, ui_tertiary,
};
use crate::workspace::Entry;
use gpui::{
    AnyElement, Context, FocusHandle, FontWeight, IntoElement, KeyDownEvent, MouseButton, Role,
    ScrollHandle, ScrollStrategy, SharedString, TextRun, Window, canvas, deferred, div, font,
    point, prelude::*, px, rgb, size, uniform_list,
};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashSet},
    ops::Range,
    path::{Component, Path, PathBuf},
    rc::Rc,
};

const MIN_WIDTH: f32 = 164.;
const MAX_WIDTH: f32 = 236.;
const TREE_ROW_HEIGHT: f32 = 30.;
const TREE_ROW_TEXT_SIZE: f32 = 13.5;
const TREE_ICON_SIZE: f32 = 15.;
const TREE_DISCLOSURE_SIZE: f32 = 14.;
const TREE_INDENT_BASE: f32 = 6.;
const TREE_INDENT_STEP: f32 = 12.;
const TREE_ITEM_GAP: f32 = 3.;
const TREE_BORDER_WIDTH: f32 = 1.;
const TREE_WORKSPACE_PADDING: f32 = 4.;
const TREE_ROW_END_PADDING: f32 = 8.;
const SIDEBAR_UTILITIES_HEIGHT: f32 = 38.;

/// Retain the original automatic sidebar width as the default and drag minimum.
pub(super) fn width_for_viewport(viewport_width: f32) -> f32 {
    if !viewport_width.is_finite() {
        return MAX_WIDTH;
    }
    let proportional = viewport_width * 0.27;
    proportional.clamp(MIN_WIDTH, MAX_WIDTH)
}

fn resized_width(viewport: f32, preferred: Option<f32>) -> f32 {
    let min = width_for_viewport(viewport);
    if !viewport.is_finite() {
        return min;
    }
    let max = (viewport * 0.58).min(viewport - 240.).max(min);
    preferred.unwrap_or(min).clamp(min, max)
}

struct SidebarResize;

impl gpui::Render for SidebarResize {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SidebarRowKind {
    Root,
    Directory,
    File,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SidebarRow {
    pub path: PathBuf,
    pub relative: PathBuf,
    pub label: String,
    pub depth: usize,
    pub kind: SidebarRowKind,
    pub has_children: bool,
    pub expanded: bool,
}

#[derive(Clone, Debug)]
struct BrowseSnapshot {
    workspace_expanded: bool,
    expanded_dirs: HashSet<PathBuf>,
    selected_path: Option<PathBuf>,
    revealed_for: Option<PathBuf>,
}

#[derive(Debug)]
pub(super) struct SidebarState {
    workspace_root: Option<PathBuf>,
    workspace_expanded: bool,
    workspace_picker_open: bool,
    workspace_picker_previous_focus: Option<FocusHandle>,
    search_open: bool,
    search_snapshot: Option<BrowseSnapshot>,
    expanded_dirs: HashSet<PathBuf>,
    selected_path: Option<PathBuf>,
    revealed_for: Option<PathBuf>,
    rows: RefCell<Option<Rc<[SidebarRow]>>>,
}

impl Default for SidebarState {
    fn default() -> Self {
        Self {
            workspace_root: None,
            workspace_expanded: true,
            workspace_picker_open: false,
            workspace_picker_previous_focus: None,
            search_open: false,
            search_snapshot: None,
            expanded_dirs: HashSet::new(),
            selected_path: None,
            revealed_for: None,
            rows: RefCell::new(None),
        }
    }
}

impl SidebarState {
    pub(super) fn workspace_expanded(&self) -> bool {
        self.workspace_expanded
    }

    pub(super) fn search_open(&self) -> bool {
        self.search_open
    }

    pub(super) fn workspace_picker_open(&self) -> bool {
        self.workspace_picker_open
    }

    fn open_workspace_picker(&mut self, previous_focus: Option<FocusHandle>) {
        self.workspace_picker_open = true;
        self.workspace_picker_previous_focus = previous_focus;
    }

    fn dismiss_workspace_picker(&mut self) -> Option<FocusHandle> {
        self.workspace_picker_open = false;
        self.workspace_picker_previous_focus.take()
    }

    pub(super) fn selected_path(&self) -> Option<&Path> {
        self.selected_path.as_deref()
    }

    #[cfg(test)]
    pub(super) fn is_dir_expanded(&self, path: &Path) -> bool {
        self.expanded_dirs.contains(path)
    }

    pub(super) fn select(&mut self, path: Option<PathBuf>) {
        self.selected_path = path;
    }

    pub(super) fn set_workspace(&mut self, root: Option<PathBuf>) {
        if self.workspace_root == root {
            return;
        }
        self.workspace_root = root;
        self.workspace_expanded = true;
        self.expanded_dirs.clear();
        self.selected_path = None;
        self.revealed_for = None;
        self.invalidate_rows();
        // A snapshot belongs to the browser state of the previous workspace.
        self.search_snapshot = None;
    }

    pub(super) fn toggle_workspace(&mut self) {
        self.workspace_expanded = !self.workspace_expanded;
        self.invalidate_rows();
    }

    pub(super) fn open_search(&mut self) {
        if self.search_open {
            return;
        }
        self.search_snapshot = Some(BrowseSnapshot {
            workspace_expanded: self.workspace_expanded,
            expanded_dirs: self.expanded_dirs.clone(),
            selected_path: self.selected_path.clone(),
            revealed_for: self.revealed_for.clone(),
        });
        self.search_open = true;
    }

    pub(super) fn close_search(&mut self) {
        self.search_open = false;
        if let Some(snapshot) = self.search_snapshot.take() {
            // Result navigation may reveal a file in the hidden tree. Restore
            // the exact folds and selection the user had before Search opened.
            self.workspace_expanded = snapshot.workspace_expanded;
            self.expanded_dirs = snapshot.expanded_dirs;
            self.selected_path = snapshot.selected_path;
            self.revealed_for = snapshot.revealed_for;
            self.invalidate_rows();
        }
    }

    pub(super) fn toggle_dir(&mut self, path: &Path) {
        if !self.expanded_dirs.remove(path) {
            self.expanded_dirs.insert(path.to_path_buf());
        }
        self.invalidate_rows();
    }

    /// Expand exactly the directory chain for a newly active file.
    ///
    /// `revealed_for` makes this idempotent for the same document. In
    /// particular, a refresh or an unrelated redraw cannot undo a fold the user
    /// performs after the file has been revealed.
    pub(super) fn reveal_active(&mut self, root: Option<&Path>, active: Option<&Path>) -> bool {
        let Some(active) = active else {
            self.revealed_for = None;
            return false;
        };
        if self.revealed_for.as_deref() == Some(active) {
            return false;
        }
        self.revealed_for = Some(active.to_path_buf());
        self.selected_path = Some(active.to_path_buf());
        root.is_some_and(|root| self.reveal_path(root, active))
    }

    pub(super) fn rebase_paths(&mut self, source: &Path, destination: &Path) {
        let rebase = |path: PathBuf| {
            crate::workspace::reroot_path(&path, source, destination).unwrap_or(path)
        };
        self.expanded_dirs = self.expanded_dirs.drain().map(rebase).collect();
        self.selected_path = self.selected_path.take().map(rebase);
        self.revealed_for = self.revealed_for.take().map(rebase);
        self.invalidate_rows();
    }

    pub(super) fn reveal_path(&mut self, root: &Path, active: &Path) -> bool {
        let Ok(relative) = active.strip_prefix(root) else {
            return false;
        };
        self.selected_path = Some(active.to_path_buf());
        let mut folds_changed = !self.workspace_expanded;
        self.workspace_expanded = true;
        let mut ancestor = root.to_path_buf();
        for component in relative.components() {
            if !matches!(component, Component::Normal(_)) {
                return false;
            }
            ancestor.push(component.as_os_str());
            // Components before the final file component are directories.
            if ancestor == active {
                break;
            }
            folds_changed |= self.expanded_dirs.insert(ancestor.clone());
        }
        if folds_changed {
            self.invalidate_rows();
        }
        // A valid in-workspace path was newly revealed, even when no fold had
        // to change. The `revealed_for` guard above keeps repeat calls false.
        true
    }

    pub(super) fn invalidate_rows(&mut self) {
        self.rows.get_mut().take();
    }

    fn cached_rows(&self, root: Option<&Path>, entries: &[Entry]) -> Rc<[SidebarRow]> {
        if let Some(rows) = self.rows.borrow().as_ref() {
            return rows.clone();
        }
        let rows: Rc<[SidebarRow]> = self.build_rows(root, entries).into();
        self.rows.replace(Some(rows.clone()));
        rows
    }

    fn build_rows(&self, root: Option<&Path>, entries: &[Entry]) -> Vec<SidebarRow> {
        let Some(root) = root else {
            return Vec::new();
        };
        let root_label = root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| root.display().to_string());
        let root_row = SidebarRow {
            path: root.to_path_buf(),
            relative: PathBuf::new(),
            label: root_label,
            depth: 0,
            kind: SidebarRowKind::Root,
            has_children: !entries.is_empty(),
            expanded: self.workspace_expanded && !entries.is_empty(),
        };
        if !root_row.expanded {
            return vec![root_row];
        }
        let mut children: BTreeMap<&Path, Vec<&Entry>> = BTreeMap::new();
        for entry in entries {
            let parent = entry.relative.parent().unwrap_or_else(|| Path::new(""));
            children.entry(parent).or_default().push(entry);
        }
        for siblings in children.values_mut() {
            siblings.sort_by_cached_key(|entry| {
                (
                    !entry.is_dir,
                    entry_label(entry).to_lowercase(),
                    &entry.relative,
                )
            });
        }

        let mut rows = vec![root_row];
        append_rows(Path::new(""), 1, &children, &self.expanded_dirs, &mut rows);
        rows
    }

    fn row_index(&self, rows: &[SidebarRow]) -> Option<usize> {
        self.selected_path
            .as_deref()
            .and_then(|selected| rows.iter().position(|row| row.path == selected))
    }
}

impl super::Inkling {
    fn sidebar_scroll_handle(&self) -> ScrollHandle {
        self.sidebar_scroll.0.borrow().base_handle.clone()
    }

    pub(super) fn toggle_workspace_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sidebar.workspace_picker_open() {
            self.dismiss_workspace_picker(window, cx);
            return;
        }
        if self.reject_uncommitted_deferred_overlay(window, cx) {
            return;
        }
        self.sidebar.open_workspace_picker(window.focused(cx));
        self.workspace_picker_items =
            workspace_picker_items(&self.recent_workspaces, self.folder.as_deref());
        self.workspace_picker_focus_handles = (0..=self.workspace_picker_items.len())
            .map(|_| cx.focus_handle().tab_stop(true))
            .collect();
        let initial_focus = self.workspace_picker_focus_handles.first().cloned();
        window.defer(cx, move |window, cx| {
            if let Some(focus) = initial_focus {
                window.focus(&focus, cx);
            }
        });
        cx.notify();
    }

    fn choose_workspace_picker_item(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.folder.as_deref() == Some(path.as_path()) {
            self.dismiss_workspace_picker(window, cx);
            return;
        }
        self.dismiss_workspace_picker(window, cx);
        self.open_folder(path, window, cx);
    }

    fn choose_workspace_picker_open_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_workspace_picker(window, cx);
        self.pick_open_folder(window, cx);
    }

    fn activate_focused_workspace_picker_item(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self
            .workspace_picker_focus_handles
            .iter()
            .position(|handle| handle.is_focused(window))
        else {
            return;
        };
        if let Some(item) = self.workspace_picker_items.get(index) {
            self.choose_workspace_picker_item(item.path.clone(), window, cx);
        } else if index == self.workspace_picker_items.len() {
            self.choose_workspace_picker_open_folder(window, cx);
        }
    }

    fn move_workspace_picker_focus(
        &mut self,
        backwards: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = self.workspace_picker_focus_handles.len();
        if count == 0 {
            return;
        }
        let current = self
            .workspace_picker_focus_handles
            .iter()
            .position(|handle| handle.is_focused(window));
        let next = match (backwards, current) {
            (false, Some(current)) => (current + 1) % count,
            (true, Some(0)) => count - 1,
            (true, Some(current)) => current - 1,
            (false, None) => 0,
            (true, None) => count - 1,
        };
        window.focus(&self.workspace_picker_focus_handles[next], cx);
        if next < self.workspace_picker_items.len() {
            self.workspace_picker_scroll.scroll_to_item(next);
        }
    }

    /// Tab/Shift-Tab must cycle inside the modal workspace picker. The picker
    /// occludes the window, so letting the root traversal reach the background
    /// would focus controls hidden behind it and let Enter activate them.
    pub(super) fn trap_workspace_picker_focus(
        &mut self,
        backwards: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.workspace_picker_focus_handles.is_empty() {
            return false;
        }
        self.move_workspace_picker_focus(backwards, window, cx);
        true
    }

    pub(super) fn dismiss_workspace_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sidebar.workspace_picker_open() {
            let focus = self.sidebar.dismiss_workspace_picker();
            if let Some(focus) = focus {
                window.focus(&focus, cx);
            }
            self.workspace_picker_focus_handles.clear();
            self.workspace_picker_items.clear();
            cx.notify();
        }
    }

    pub(super) fn render_workspace_picker_overlay(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.sidebar.workspace_picker_open() {
            return None;
        }

        let workspaces = self.workspace_picker_items.clone();

        let viewport = window.viewport_size();
        let sidebar_width = self.sidebar_width(window);
        let (left, width) = workspace_picker_horizontal_bounds(sidebar_width);
        let top = (if cfg!(target_os = "macos") {
            MACOS_TITLEBAR_HEIGHT
        } else {
            super::header::editor_header_height()
        }) + super::header::second_row_height()
            + 3.;
        let max_height = (viewport.height.as_f32() - top - 8.).max(1.);
        let rows = workspaces
            .into_iter()
            .enumerate()
            .map(|(index, item)| {
                let WorkspacePickerItem {
                    path,
                    label,
                    parent,
                    is_current,
                } = item;
                let tooltip_path = path.clone();
                div()
                    .id(SharedString::from(format!("workspace-picker-item-{index}")))
                    .debug_selector(move || format!("workspace-picker-item-{index}"))
                    .role(Role::MenuItem)
                    .aria_label(SharedString::from(if is_current {
                        trf!(
                            "当前工作区 {path}",
                            "Current workspace: {path}",
                            path = path.display()
                        )
                    } else {
                        trf!(
                            "切换到工作区 {path}",
                            "Switch to workspace: {path}",
                            path = path.display()
                        )
                    }))
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(9.))
                    .h(px(42.))
                    .px_2()
                    .rounded(px(5.))
                    .cursor_pointer()
                    .text_color(rgb(ui_ink()))
                    .hover(|style| style.bg(rgb(ui_panel_hover())))
                    .focusable()
                    .tab_stop(true)
                    .track_focus(&self.workspace_picker_focus_handles[index])
                    .focus_visible(|style| style.bg(rgb(ui_panel_hover())))
                    .tooltip(move |_, cx| {
                        header::file_path_tooltip(tooltip_path.display().to_string().into(), cx)
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.choose_workspace_picker_item(path.clone(), window, cx);
                    }))
                    .child(workspace_picker_check(is_current))
                    .child(if let Some(parent) = parent {
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .justify_center()
                            .child(
                                div()
                                    .w_full()
                                    .truncate()
                                    .text_size(px(12.5))
                                    .font_weight(if is_current {
                                        FontWeight::MEDIUM
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .child(label),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .truncate()
                                    .text_size(px(10.5))
                                    .text_color(rgb(ui_muted()))
                                    .child(parent),
                            )
                            .into_any_element()
                    } else {
                        div()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .truncate()
                            .text_size(px(12.5))
                            .font_weight(if is_current {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .child(label)
                            .into_any_element()
                    })
                    .into_any_element()
            })
            .collect::<Vec<_>>();
        let has_workspaces = !rows.is_empty();
        let available_list_height = (max_height - 50.).max(1.);

        Some(
            deferred(
                header::window_overlay("workspace-picker-overlay")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            this.dismiss_workspace_picker(window, cx);
                            cx.stop_propagation();
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|this, _, window, cx| {
                            this.dismiss_workspace_picker(window, cx);
                            cx.stop_propagation();
                        }),
                    )
                    .child(
                        div()
                            .id("workspace-picker-menu")
                            .debug_selector(|| "workspace-picker-menu".to_owned())
                            .role(Role::Menu)
                            .aria_label(tr!("最近打开的工作区", "Recent Workspaces"))
                            .track_focus(&self.sidebar_menu_focus)
                            .tab_group()
                            .absolute()
                            .left(px(left))
                            .top(px(top))
                            .w(px(width))
                            .max_h(px(max_height))
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .p_1()
                            .rounded(px(7.))
                            .border_1()
                            .border_color(rgb(ui_border()))
                            .bg(rgb(ui_panel()))
                            .shadow_lg()
                            .text_size(px(12.5))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                            .on_action(cx.listener(|this, _: &super::CloseOverlay, window, cx| {
                                this.dismiss_workspace_picker(window, cx);
                            }))
                            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                                match event.keystroke.key.as_str() {
                                    "up" => this.move_workspace_picker_focus(true, window, cx),
                                    "down" => this.move_workspace_picker_focus(false, window, cx),
                                    "enter" | "space" => {
                                        this.activate_focused_workspace_picker_item(window, cx)
                                    }
                                    _ => return,
                                }
                                window.prevent_default();
                                cx.stop_propagation();
                            }))
                            .child(
                                div()
                                    .id("workspace-picker-list")
                                    .debug_selector(|| "workspace-picker-list".to_owned())
                                    .flex()
                                    .flex_col()
                                    .flex_none()
                                    .max_h(px(available_list_height))
                                    .overflow_y_scroll()
                                    .track_scroll(&self.workspace_picker_scroll)
                                    .children(rows)
                                    .when(!has_workspaces, |list| {
                                        list.child(
                                            div()
                                                .h(px(42.))
                                                .flex()
                                                .items_center()
                                                .px_2()
                                                .text_size(px(11.5))
                                                .text_color(rgb(ui_muted()))
                                                .child(tr!(
                                                    "没有最近打开的工作区",
                                                    "No recent workspaces"
                                                )),
                                        )
                                    }),
                            )
                            .child(div().h(px(1.)).flex_none().my_1().bg(rgb(ui_border())))
                            .child(
                                div()
                                    .id("workspace-picker-open-folder")
                                    .role(Role::MenuItem)
                                    .aria_label(tr!("打开文件夹", "Open Folder"))
                                    .flex()
                                    .flex_none()
                                    .items_center()
                                    .h(px(36.))
                                    .px_2()
                                    .rounded(px(5.))
                                    .cursor_pointer()
                                    .text_color(rgb(ui_ink()))
                                    .hover(|style| style.bg(rgb(ui_panel_hover())))
                                    .focusable()
                                    .tab_stop(true)
                                    .track_focus(self.workspace_picker_focus_handles.last().expect(
                                        "workspace picker keeps an open-folder focus handle",
                                    ))
                                    .focus_visible(|style| style.bg(rgb(ui_panel_hover())))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.choose_workspace_picker_open_folder(window, cx);
                                    }))
                                    .on_key_down(cx.listener(
                                        |this, event: &KeyDownEvent, window, cx| {
                                            if matches!(
                                                event.keystroke.key.as_str(),
                                                "enter" | "space"
                                            ) {
                                                this.choose_workspace_picker_open_folder(
                                                    window, cx,
                                                );
                                                window.prevent_default();
                                                cx.stop_propagation();
                                            }
                                        },
                                    ))
                                    .child(tr!("打开文件夹…", "Open Folder…")),
                            ),
                    ),
            )
            .with_priority(10)
            .into_any_element(),
        )
    }
}

fn workspace_picker_horizontal_bounds(sidebar_width: f32) -> (f32, f32) {
    const EDGE_INSET: f32 = 8.;
    let width = (sidebar_width - EDGE_INSET * 2.).max(1.);
    (EDGE_INSET, width)
}

fn workspace_display_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| path.display().to_string())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct WorkspacePickerItem {
    pub(super) path: PathBuf,
    pub(super) label: String,
    pub(super) parent: Option<String>,
    pub(super) is_current: bool,
}

fn workspace_picker_items(recent: &[PathBuf], current: Option<&Path>) -> Vec<WorkspacePickerItem> {
    let mut paths = recent.to_vec();
    if let Some(current) = current
        && !paths.iter().any(|path| path == current)
    {
        paths.insert(0, current.to_path_buf());
    }
    let mut seen = HashSet::new();
    paths.retain(|path| seen.insert(path.clone()));
    paths.truncate(10);

    let mut name_counts = BTreeMap::<String, usize>::new();
    for path in &paths {
        *name_counts.entry(workspace_display_name(path)).or_default() += 1;
    }
    paths
        .into_iter()
        .map(|path| {
            let label = workspace_display_name(&path);
            let parent = (name_counts.get(&label).copied().unwrap_or_default() > 1).then(|| {
                path.parent()
                    .map(|parent| parent.display().to_string())
                    .unwrap_or_default()
            });
            WorkspacePickerItem {
                is_current: current == Some(path.as_path()),
                path,
                label,
                parent,
            }
        })
        .collect()
}

fn workspace_picker_check(checked: bool) -> impl IntoElement {
    let color = rgb(if checked { ui_accent() } else { ui_muted() });
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            if checked {
                crate::editor::icon::paint_check(window, bounds, 1.5, color.into());
            }
        },
    )
    .w(px(14.))
    .h(px(14.))
}

/// The workspace root row is a fixed header outside the scrolling viewport.
/// Scrollable item indices therefore start with its first descendant.
fn scroll_index_for_row(row_index: usize) -> Option<usize> {
    row_index.checked_sub(1)
}

fn entry_label(entry: &Entry) -> String {
    entry
        .path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| entry.relative.to_string_lossy().into_owned())
}

fn append_rows(
    parent_relative: &Path,
    depth: usize,
    children: &BTreeMap<&Path, Vec<&Entry>>,
    expanded_dirs: &HashSet<PathBuf>,
    rows: &mut Vec<SidebarRow>,
) {
    let Some(entries) = children.get(parent_relative) else {
        return;
    };
    for entry in entries {
        let label = entry_label(entry);
        let has_children = entry.is_dir && children.contains_key(entry.relative.as_path());
        let expanded = has_children && expanded_dirs.contains(entry.path.as_path());
        rows.push(SidebarRow {
            path: entry.path.clone(),
            relative: entry.relative.clone(),
            label,
            depth,
            kind: if entry.is_dir {
                SidebarRowKind::Directory
            } else {
                SidebarRowKind::File
            },
            has_children,
            expanded,
        });
        if entry.is_dir && expanded {
            append_rows(&entry.relative, depth + 1, children, expanded_dirs, rows);
        }
    }
}

pub(super) fn sidebar_glyph(kind: SidebarRowKind) -> AnyElement {
    let color = rgb(ui_tertiary());
    match kind {
        SidebarRowKind::Root | SidebarRowKind::Directory => canvas(
            |_, _, _| (),
            move |bounds, (), window, _| {
                use crate::editor::icon::{CORNER_14, STROKE_14, paint_round_polyline};
                let color = color.into();
                paint_round_polyline(
                    window,
                    bounds,
                    &[
                        (1.7, 12.25),
                        (1.7, 4.15),
                        (5.15, 4.15),
                        (6.35, 5.75),
                        (13.3, 5.75),
                        (13.3, 12.25),
                    ],
                    STROKE_14,
                    CORNER_14,
                    true,
                    color,
                );
            },
        )
        .w(px(TREE_ICON_SIZE))
        .h(px(TREE_ICON_SIZE))
        .into_any_element(),
        SidebarRowKind::File => canvas(
            |_, _, _| (),
            move |bounds, (), window, _| {
                use crate::editor::icon::{CORNER_14, STROKE_14, paint_round_polyline};
                let color = color.into();
                paint_round_polyline(
                    window,
                    bounds,
                    &[
                        (3.4, 1.9),
                        (9.35, 1.9),
                        (11.4, 3.95),
                        (11.4, 12.1),
                        (3.4, 12.1),
                    ],
                    STROKE_14,
                    CORNER_14,
                    true,
                    color,
                );
                paint_round_polyline(
                    window,
                    bounds,
                    &[(9.35, 1.9), (9.35, 3.95), (11.4, 3.95)],
                    STROKE_14,
                    CORNER_14,
                    false,
                    color,
                );
                paint_round_polyline(
                    window,
                    bounds,
                    &[(5.2, 7.2), (9.4, 7.2)],
                    STROKE_14,
                    0.,
                    false,
                    color,
                );
                paint_round_polyline(
                    window,
                    bounds,
                    &[(5.2, 9.3), (9.4, 9.3)],
                    STROKE_14,
                    0.,
                    false,
                    color,
                );
            },
        )
        .w(px(TREE_ICON_SIZE))
        .h(px(TREE_ICON_SIZE))
        .into_any_element(),
    }
}

fn disclosure_triangle(expanded: bool) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            crate::editor::icon::paint_filled_disclosure(
                window,
                bounds,
                expanded,
                rgb(ui_tertiary()).into(),
            );
        },
    )
    .w(px(TREE_DISCLOSURE_SIZE))
    .h(px(TREE_DISCLOSURE_SIZE))
}

fn search_glyph() -> AnyElement {
    let color = rgb(ui_tertiary());
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            use crate::editor::icon::{STROKE_14, paint_circle_stroke, paint_round_polyline};
            let color = color.into();
            paint_circle_stroke(window, bounds, (6.1, 6.1), 3.5, STROKE_14, color);
            paint_round_polyline(
                window,
                bounds,
                &[(8.55, 8.55), (12.3, 12.3)],
                STROKE_14,
                0.,
                false,
                color,
            );
        },
    )
    .w(px(15.))
    .h(px(15.))
    .into_any_element()
}

fn settings_glyph() -> impl IntoElement {
    let color = rgb(ui_tertiary());
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            use crate::editor::icon::{STROKE_16, paint_circle_stroke, paint_round_polyline};

            let outline: [(f32, f32); 24] = std::array::from_fn(|index| {
                let (offset, radius) =
                    [(-0.37, 4.9), (-0.2, 6.4), (0.2, 6.4), (0.37, 4.9)][index % 4];
                let angle = (index / 4) as f32 * std::f32::consts::FRAC_PI_3
                    - std::f32::consts::FRAC_PI_2
                    + offset;
                let (sin, cos) = angle.sin_cos();
                (8. + radius * cos, 8. + radius * sin)
            });
            let color = color.into();
            paint_round_polyline(window, bounds, &outline, STROKE_16, 0.4, true, color);
            paint_circle_stroke(window, bounds, (8., 8.), 2.25, STROKE_16, color);
        },
    )
    .w(px(16.))
    .h(px(16.))
}

impl super::Inkling {
    pub(super) fn sidebar_width(&self, window: &Window) -> f32 {
        resized_width(window.viewport_size().width.as_f32(), self.sidebar_width)
    }

    pub(super) fn reveal_sidebar_active(&mut self) {
        let active = self
            .active_tab()
            .and_then(|tab| tab.path())
            .map(Path::to_path_buf);
        self.sidebar
            .reveal_active(self.folder.as_deref(), active.as_deref());
    }

    pub(super) fn reveal_sidebar_path(
        &mut self,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.sidebar.search_open() {
            self.close_sidebar_search(window, cx);
        }
        if let Some(root) = self.folder.as_deref()
            && self.sidebar.reveal_path(root, path)
        {
            let rows = self.sidebar_rows();
            if let Some(item) = self.sidebar.row_index(&rows).and_then(scroll_index_for_row) {
                self.sidebar_scroll
                    .scroll_to_item(item, ScrollStrategy::Nearest);
            }
            self.focus_sidebar_tree(window, cx);
        }
    }

    pub(super) fn open_sidebar_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Window overlays occlude the sidebar, so their focused inputs would
        // keep receiving keys while the search field stays invisible. Hand
        // every occluding surface back before moving focus into the sidebar.
        if !self.dismiss_deferred_overlays(window, cx) {
            return;
        }
        if self.quick.visible {
            self.close_quick_open(window, cx);
        }
        if self.palette_visible {
            self.close_command_palette(window, cx);
        }
        if self.preferences_visible {
            self.close_preferences(window, cx);
        }
        if self.find.open {
            self.close_find(window, cx);
        }
        if self.focus_mode {
            self.toggle_focus_mode(window, cx);
        }
        self.sidebar_visible = true;
        if !self.sidebar.search_open() {
            self.sidebar_browse_scroll = Some(self.sidebar_scroll_handle().offset());
        }
        self.sidebar.open_search();
        let input = self.sidebar_search_input.clone();
        input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    pub(super) fn close_sidebar_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Closing the view must not discard an in-flight Replace All report:
        // files already written cannot be undone. Use the same cancel path as
        // Esc and keep the view open until the summary is published.
        if self.sidebar_search.replace().running() {
            self.sidebar_search.replace_mut().request_cancel();
            cx.notify();
            return;
        }
        self.sidebar.close_search();
        self.sidebar_search.invalidate();
        self.sidebar_search.replace_mut().reset();
        self.sidebar_search
            .set_filters(String::new(), String::new());
        self.sidebar_search_input
            .update(cx, |input, cx| input.clear(cx));
        self.sidebar_include_input
            .update(cx, |input, cx| input.clear(cx));
        self.sidebar_exclude_input
            .update(cx, |input, cx| input.clear(cx));
        self.sidebar_replace_input
            .update(cx, |input, cx| input.clear(cx));
        // The result view has its own scroll handle. Restore the browse offset
        // explicitly as well as the model snapshot, then resume tree focus.
        if let Some(offset) = self.sidebar_browse_scroll.take() {
            self.sidebar_scroll_handle().set_offset(offset);
        }
        if self.sidebar_visible && !self.focus_mode {
            window.focus(&self.sidebar_focus, cx);
        } else {
            self.focus_active_editor(window, cx);
        }
        cx.notify();
    }

    pub(super) fn reset_sidebar_search_after_workspace_scan(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_open = self.sidebar.search_open();
        self.sidebar_search.invalidate();
        // A workspace switch cannot wait for the batch, but resetting its state
        // would erase the only report of already-written files. Cancel it and
        // let the completion callback publish the summary.
        if self.sidebar_search.replace().running() {
            self.sidebar_search.replace_mut().request_cancel();
        } else {
            self.sidebar_search.replace_mut().reset();
        }
        if !was_open {
            return;
        }
        // Opening another workspace starts with a fresh browser. Refreshing
        // the same workspace keeps the query and re-runs it against the new
        // entry list, while stale workers remain unable to publish results.
        let query = self.sidebar_search_input.read(cx).content.trim().to_owned();
        if query.is_empty() {
            self.sidebar_search.clear();
        } else {
            self.sidebar_search_query_changed(window, cx);
        }
        cx.notify();
    }

    fn focus_sidebar_tree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.sidebar_focus, cx);
        cx.notify();
    }

    fn sidebar_rows(&self) -> Rc<[SidebarRow]> {
        self.sidebar
            .cached_rows(self.folder.as_deref(), &self.entries)
    }

    fn handle_sidebar_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.modifiers.platform || event.keystroke.modifiers.control {
            return;
        }
        let rows = self.sidebar_rows();
        if rows.is_empty() {
            return;
        }
        let current = self.sidebar.row_index(&rows);
        let key = event.keystroke.key.as_str();
        if (key == "f10" && event.keystroke.modifiers.shift)
            || matches!(key, "contextmenu" | "menu")
        {
            let index = current
                .or_else(|| rows.iter().position(|row| row.kind == SidebarRowKind::Root))
                .unwrap_or(0);
            let Some(row) = rows.get(index) else {
                return;
            };
            let handle = self.sidebar_scroll_handle();
            let bounds = scroll_index_for_row(index)
                .and_then(|item| handle.bounds_for_item(item))
                .unwrap_or_else(|| {
                    let viewport = handle.bounds();
                    gpui::Bounds::new(
                        point(
                            viewport.left(),
                            (viewport.top() - px(TREE_ROW_HEIGHT * 0.5)).max(px(4.)),
                        ),
                        size(px(TREE_ROW_HEIGHT), px(TREE_ROW_HEIGHT)),
                    )
                });
            self.open_sidebar_menu(
                super::sidebar_menu::SidebarTarget::Tree(row.path.clone(), row.kind),
                point(bounds.left() + px(18.), bounds.center().y),
                window,
                cx,
            );
            cx.stop_propagation();
            return;
        }
        match key {
            "up" | "down" => {
                let next = if key == "up" {
                    current.unwrap_or(rows.len()).saturating_sub(1)
                } else {
                    current.map_or(0, |index| (index + 1).min(rows.len() - 1))
                };
                let path = rows[next].path.clone();
                self.sidebar.select(Some(path));
                if let Some(item) = scroll_index_for_row(next) {
                    self.sidebar_scroll
                        .scroll_to_item(item, ScrollStrategy::Nearest);
                }
                cx.stop_propagation();
                cx.notify();
            }
            "left" | "right" => {
                let Some(index) = current
                    .or_else(|| rows.iter().position(|row| row.kind == SidebarRowKind::Root))
                else {
                    return;
                };
                let row = &rows[index];
                let is_dir = row.kind != SidebarRowKind::File;
                if is_dir && row.has_children {
                    let should_expand = key == "right";
                    if row.kind == SidebarRowKind::Root {
                        if self.sidebar.workspace_expanded() != should_expand {
                            self.sidebar.toggle_workspace();
                        }
                    } else if row.expanded != should_expand {
                        self.sidebar.toggle_dir(&row.path);
                    }
                } else if !is_dir
                    && key == "left"
                    && let Some(parent) = row.path.parent()
                    && self
                        .folder
                        .as_deref()
                        .is_some_and(|root| parent.starts_with(root))
                {
                    self.sidebar.select(Some(parent.to_path_buf()));
                }
                cx.stop_propagation();
                cx.notify();
            }
            "enter" | "space" => {
                let Some(index) = current
                    .or_else(|| rows.iter().position(|row| row.kind == SidebarRowKind::Root))
                else {
                    return;
                };
                let row = rows[index].clone();
                match row.kind {
                    SidebarRowKind::Root if row.has_children => self.sidebar.toggle_workspace(),
                    SidebarRowKind::Directory if row.has_children => {
                        self.sidebar.toggle_dir(&row.path)
                    }
                    SidebarRowKind::Root | SidebarRowKind::Directory => {}
                    SidebarRowKind::File => {
                        self.open_tree_selection(row.path, window, cx);
                    }
                }
                cx.stop_propagation();
                cx.notify();
            }
            "escape" => {
                if self.unsupported_active() {
                    self.dismiss_unsupported(window, cx);
                } else {
                    self.sidebar.select(None);
                    self.focus_active_editor(window, cx);
                }
                cx.stop_propagation();
                cx.notify();
            }
            _ => {}
        }
    }

    fn render_sidebar_utilities(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("sidebar-utilities")
            .debug_selector(|| "sidebar-utilities".to_owned())
            .flex()
            .flex_none()
            .items_center()
            .h(px(SIDEBAR_UTILITIES_HEIGHT))
            .px_2()
            .border_t_1()
            .border_color(rgb(ui_border()))
            .child(
                div()
                    .id("sidebar-settings")
                    .debug_selector(|| "sidebar-settings".to_owned())
                    .role(Role::Button)
                    .aria_label(if self.updater.has_update() {
                        tr!("设置，有可用更新", "Settings, update available")
                    } else {
                        tr!("设置", "Settings")
                    })
                    .focusable()
                    .tab_stop(true)
                    .relative()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .w(px(28.))
                    .h(px(28.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(rgb(ui_panel()))
                    .cursor_pointer()
                    .hover(|button| button.bg(rgb(ui_panel_hover())))
                    .focus_visible(|button| {
                        button
                            .bg(rgb(ui_panel_hover()))
                            .border_color(rgb(ui_muted()))
                    })
                    .tooltip(|_, cx| {
                        header::file_path_tooltip(
                            trf!(
                                "设置（{shortcut}）",
                                "Settings ({shortcut})",
                                shortcut = Command::Preferences.shortcut()
                            )
                            .into(),
                            cx,
                        )
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_preferences(window, cx);
                    }))
                    .child(settings_glyph())
                    .children(self.render_update_badge()),
            )
    }

    fn render_tree_row(
        &self,
        index: usize,
        row: &SidebarRow,
        row_count: usize,
        active_path: Option<&Path>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let width = self.sidebar_width(window);
        let text_system = window.text_system();
        let allow_name_tooltips = self.sidebar_menu.is_none()
            && self.sidebar_name_prompt.is_none()
            && self.recycle_prompt.is_none();
        let normal_font = font(ui_font_family());
        let mut medium_font = normal_font.clone();
        medium_font.weight = FontWeight::MEDIUM;
        let path = row.path.clone();
        let is_dir = row.kind != SidebarRowKind::File;
        let has_children = row.has_children;
        let expanded = row.expanded;
        let active = (row.kind != SidebarRowKind::Directory) && active_path == Some(path.as_path());
        let selected = self.sidebar.selected_path() == Some(path.as_path());
        let relative = row.relative.to_string_lossy().replace('\\', "/");
        let role_label = match row.kind {
            SidebarRowKind::Root => trf!("工作区 {name}", "Workspace {name}", name = row.label),
            SidebarRowKind::Directory if has_children && expanded => {
                trf!(
                    "文件夹 {path}，已展开",
                    "Folder {path}, expanded",
                    path = relative
                )
            }
            SidebarRowKind::Directory if has_children => {
                trf!(
                    "文件夹 {path}，已折叠",
                    "Folder {path}, collapsed",
                    path = relative
                )
            }
            SidebarRowKind::Directory => {
                trf!("文件夹 {path}", "Folder {path}", path = relative)
            }
            SidebarRowKind::File if active => {
                trf!(
                    "文件 {path}，当前文件",
                    "File {path}, current file",
                    path = relative
                )
            }
            SidebarRowKind::File => trf!("文件 {path}", "File {path}", path = relative),
        };
        let toggle_path = path.clone();
        let open_path = path.clone();
        let row_kind = row.kind;
        let indent = TREE_INDENT_BASE + (row.depth as f32 * TREE_INDENT_STEP).min(width * 0.36);
        let label_width = px((width
            - TREE_BORDER_WIDTH
            - TREE_WORKSPACE_PADDING * 2.
            - TREE_ROW_END_PADDING
            - indent
            - TREE_DISCLOSURE_SIZE
            - TREE_ICON_SIZE
            - TREE_ITEM_GAP * 2.)
            .max(1.));
        let label: SharedString = row.label.clone().into();
        let tooltip_label = allow_name_tooltips
            .then(|| {
                // Match the row's font and width so resizing the sidebar updates
                // which names need a tooltip, including CJK and mixed-width names.
                let run = TextRun {
                    len: label.len(),
                    font: if active || row_kind == SidebarRowKind::Root {
                        medium_font.clone()
                    } else {
                        normal_font.clone()
                    },
                    color: rgb(ui_ink()).into(),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                text_system
                    .layout_line(label.as_ref(), px(TREE_ROW_TEXT_SIZE), &[run], None)
                    .width
                    > label_width
            })
            .filter(|truncated| *truncated)
            .map(|_| label.clone());
        let tree_row = div()
            .id(SharedString::from(format!("sidebar-row-{index}")))
            .debug_selector(|| format!("sidebar-row-{index}"))
            .role(Role::TreeItem)
            .aria_label(SharedString::from(role_label))
            .aria_level(row.depth + 1)
            .aria_position_in_set(index + 1)
            .aria_size_of_set(row_count)
            .aria_selected(selected || active)
            .when(is_dir && has_children, |item| item.aria_expanded(expanded))
            .flex()
            .flex_none()
            .items_center()
            .gap(px(TREE_ITEM_GAP))
            .h(px(TREE_ROW_HEIGHT))
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .pl(px(indent))
            .pr(px(TREE_ROW_END_PADDING))
            .rounded(px(6.))
            .cursor_pointer()
            .text_size(px(TREE_ROW_TEXT_SIZE))
            .text_color(rgb(if active {
                ui_accent()
            } else if selected {
                ui_ink()
            } else {
                ui_muted()
            }))
            .when(row.kind == SidebarRowKind::Root, |item| {
                item.text_color(rgb(ui_ink()))
                    .font_weight(FontWeight::MEDIUM)
            })
            .when(active, |item| {
                item.bg(rgb(ui_selection())).font_weight(FontWeight::MEDIUM)
            })
            .when(selected && !active, |item| item.bg(rgb(ui_panel_hover())))
            .hover(|style| style.bg(rgb(ui_panel_hover())))
            .when_some(tooltip_label, |item, label| {
                item.tooltip(move |_, cx| header::file_path_tooltip(label.clone(), cx))
            })
            .child(
                div()
                    .flex_none()
                    .w(px(TREE_DISCLOSURE_SIZE))
                    .when(has_children, |slot| {
                        slot.child(disclosure_triangle(expanded))
                    }),
            )
            .child(sidebar_glyph(if row.kind == SidebarRowKind::Root {
                SidebarRowKind::Directory
            } else {
                row.kind
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .max_w(label_width)
                    .truncate()
                    .child(label),
            );
        tree_row
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                    this.open_sidebar_menu(
                        SidebarTarget::Tree(path.clone(), row_kind),
                        event.position,
                        window,
                        cx,
                    );
                    cx.stop_propagation();
                }),
            )
            .on_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    if !event.standard_click() {
                        return;
                    }
                    this.sidebar.select(Some(open_path.clone()));
                    match row_kind {
                        SidebarRowKind::Root if has_children => this.sidebar.toggle_workspace(),
                        SidebarRowKind::Directory if has_children => {
                            this.sidebar.toggle_dir(&toggle_path)
                        }
                        SidebarRowKind::Root | SidebarRowKind::Directory => {}
                        SidebarRowKind::File => {
                            let disposition = if event.is_keyboard() || event.click_count() >= 2 {
                                super::TabDisposition::Keep
                            } else {
                                super::TabDisposition::Preview
                            };
                            this.open_tree_selection_with_disposition(
                                open_path.clone(),
                                disposition,
                                window,
                                cx,
                            );
                        }
                    }
                    cx.notify();
                }),
            )
            .into_any_element()
    }

    pub(super) fn render_sidebar(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let width = self.sidebar_width(window);
        let search_open = self.sidebar.search_open();
        let tree_empty_state = self.sidebar.workspace_expanded() && self.entries.is_empty();
        let rows = (!search_open).then(|| self.sidebar_rows());
        let active_path = self.sidebar_current_path();
        let root_row = rows.as_ref().and_then(|rows| {
            rows.first().map(|row| {
                self.render_tree_row(0, row, rows.len(), active_path.as_deref(), window, cx)
            })
        });
        let descendants = rows.map(|rows| {
            let count = rows.len();
            uniform_list(
                "sidebar-file-tree-list",
                count.saturating_sub(1),
                cx.processor(move |this, range: Range<usize>, window, cx| {
                    range
                        .map(|offset| {
                            let index = offset + 1;
                            this.render_tree_row(
                                index,
                                &rows[index],
                                count,
                                active_path.as_deref(),
                                window,
                                cx,
                            )
                        })
                        .collect::<Vec<_>>()
                }),
            )
            .size_full()
            .track_scroll(&self.sidebar_scroll)
        });

        let bookmarks = self
            .active_tab()
            .map(|tab| tab.bookmarks.iter().copied().collect::<Vec<_>>())
            .unwrap_or_default()
            .into_iter()
            .take(120)
            .map(|line| {
                div()
                    .id(SharedString::from(format!("sidebar-bookmark-{line}")))
                    .role(Role::Button)
                    .aria_label(SharedString::from(trf!(
                        "跳到第 {line} 行书签",
                        "Go to bookmark on line {line}",
                        line = line
                    )))
                    .flex()
                    .items_center()
                    .h(px(25.))
                    .px_2()
                    .rounded(px(3.))
                    .cursor_pointer()
                    .text_size(px(11.))
                    .text_color(rgb(ui_muted()))
                    .hover(|style| style.bg(rgb(ui_panel_hover())))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.jump_active_to_line(line, window, cx);
                    }))
                    .child(trf!(
                        "书签 · 第 {line} 行",
                        "Bookmark · Line {line}",
                        line = line
                    ))
                    .into_any_element()
            })
            .collect::<Vec<_>>();

        let empty_workspace = self.folder.is_none();
        let scrollbar = crate::editor::scrollbar::vertical_scrollbar(
            "inkling-sidebar-scrollbar",
            cx.entity(),
            crate::editor::theme::DocumentPalette::for_window(window),
            |this, _| {
                let handle = this.sidebar_scroll.0.borrow();
                let offset = -f32::from(handle.base_handle.offset().y);
                let max_offset = handle.last_item_size.map_or(0., |size| {
                    f32::from(size.contents.height - size.item.height)
                });
                (offset.max(0.), max_offset.max(0.))
            },
            |this, offset, _window, _cx| {
                this.sidebar_scroll_handle()
                    .set_offset(point(px(0.), -px(offset)));
            },
            |_, _, _| {},
        );

        div()
            .id("sidebar")
            .track_focus(&self.sidebar_container_focus)
            .flex()
            .flex_col()
            .flex_none()
            .relative()
            .w(px(width))
            .h_full()
            .border_r(px(TREE_BORDER_WIDTH))
            .border_color(rgb(ui_border()))
            .bg(rgb(ui_panel()))
            .role(Role::Navigation)
            .aria_label(tr!("侧边栏", "Sidebar"))
            .overflow_hidden()
            .when(cfg!(target_os = "macos"), |sidebar| {
                sidebar.child(
                    div()
                        .id("sidebar-titlebar")
                        .flex()
                        .flex_none()
                        .items_center()
                        .h(px(MACOS_TITLEBAR_HEIGHT))
                        .bg(rgb(ui_panel()))
                        .child(
                            div()
                                .id("sidebar-titlebar-drag-leading")
                                .flex_none()
                                .h_full()
                                .w(px(super::MACOS_TITLEBAR_SIDE_INSET)),
                        )
                        .child(header::titlebar_drag_area(
                            div().id("sidebar-titlebar-drag-trailing").flex_1().h_full(),
                        )),
                )
            })
            .when(!cfg!(target_os = "macos"), |sidebar| {
                sidebar.child(
                    div()
                        .id("sidebar-titlebar-spacer")
                        .flex_none()
                        .h(px(super::header::editor_header_height()))
                        .bg(rgb(ui_panel())),
                )
            })
            .child(
                div()
                    .id("sidebar-files-header")
                    .flex()
                    .flex_none()
                    .items_center()
                    .h(px(super::header::second_row_height()))
                    .px(px(8.))
                    .gap_1()
                    .border_b_1()
                    .border_color(rgb(ui_border()))
                    .when(search_open, |header| {
                        header.child(self.render_sidebar_search_header(cx))
                    })
                    .when(!search_open, |header| {
                        header
                            .child(self.render_sidebar_window_toggle(cx))
                            .child(
                                div()
                                    .id("workspace-picker-trigger")
                                    .track_focus(&self.workspace_picker_trigger_focus)
                                    .role(Role::Button)
                                    .aria_label(tr!("切换工作区", "Switch Workspace"))
                                    .aria_expanded(self.sidebar.workspace_picker_open())
                                    .flex()
                                    .flex_1()
                                    .min_w_0()
                                    .items_center()
                                    .gap(px(3.))
                                    .h(px(28.))
                                    .px_1()
                                    .rounded(px(6.))
                                    .focusable()
                                    .tab_stop(true)
                                    .cursor_pointer()
                                    .hover(|style| style.bg(rgb(ui_panel_hover())))
                                    .focus_visible(|style| style.bg(rgb(ui_panel_hover())))
                                    .tooltip(|_, cx| {
                                        cx.new(|_| header::HeaderTooltip {
                                            label: tr!(
                                                "切换工作区",
                                                "Switch Workspace"
                                            )
                                            .into(),
                                        })
                                        .into()
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_workspace_picker(window, cx);
                                    }))
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(ui_ink()))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .child(tr!("工作区", "Workspace")),
                                    )
                                    .child(
                                        canvas(
                                            |_, _, _| (),
                                            move |bounds, (), window, _| {
                                                crate::editor::icon::paint_filled_disclosure(
                                                    window,
                                                    bounds,
                                                    true,
                                                    rgb(ui_tertiary()).into(),
                                                );
                                            },
                                        )
                                        .flex_none()
                                        .w(px(12.))
                                        .h(px(12.)),
                                    ),
                            )
                            .child(
                                div()
                                    .id("sidebar-search-toggle")
                                    .track_focus(&self.sidebar_search_toggle_focus)
                                    .role(Role::Button)
                                    .aria_label(tr!(
                                        "搜索文件名与正文",
                                        "Search file names and text"
                                    ))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .w(px(28.))
                                    .h(px(28.))
                                    .rounded(px(8.))
                                    .focusable()
                                    .tab_stop(true)
                                    .cursor_pointer()
                                    .hover(|style| style.bg(rgb(ui_panel_hover())))
                                    .focus_visible(|style| style.bg(rgb(ui_panel_hover())))
                                    .tooltip(|_, cx| {
                                        cx.new(|_| header::HeaderTooltip {
                                            label: tr!(
                                                "搜索文件名与正文",
                                                "Search file names and text"
                                            )
                                            .into(),
                                        })
                                        .into()
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_sidebar_search(window, cx);
                                    }))
                                    .child(search_glyph()),
                            )
                    }),
            )
            .when(search_open, |sidebar| {
                sidebar.child(self.render_sidebar_search(window, cx))
            })
            .when(!search_open, |sidebar| {
                sidebar.child(
                    div()
                        .id("sidebar-browser-view")
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h_0()
                        .child(
                            div()
                                .id("sidebar-workspace")
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_h_0()
                                .px(px(TREE_WORKSPACE_PADDING))
                                .pt_1()
                                .child(if empty_workspace {
                                    div()
                                        .flex()
                                        .flex_col()
                                        .flex_1()
                                        .items_center()
                                        .justify_center()
                                        .gap_2()
                                        .child(
                                            super::small_button(
                                                "sidebar-empty-new-note",
                                                tr!("新建笔记", "New Note"),
                                                cx.listener(|this, _, window, cx| {
                                                    this.new_note(window, cx)
                                                }),
                                            )
                                            .debug_selector(|| {
                                                "sidebar-empty-new-note".to_owned()
                                            }),
                                        )
                                        .child(
                                            super::small_button(
                                                "sidebar-open-folder",
                                                tr!("打开文件夹…", "Open Folder…"),
                                                cx.listener(|this, _, window, cx| {
                                                    this.pick_open_folder(window, cx)
                                                }),
                                            )
                                            .debug_selector(|| "sidebar-open-folder".to_owned()),
                                        )
                                        .into_any_element()
                                } else {
                                    div()
                                        .id("sidebar-file-tree")
                                        .role(Role::Tree)
                                        .aria_label(tr!("工作区文件树", "Workspace file tree"))
                                        .flex()
                                        .flex_col()
                                        .flex_1()
                                        .min_h_0()
                                        .overflow_hidden()
                                        .track_focus(&self.sidebar_focus)
                                        .focusable()
                                        .tab_stop(true)
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, window, cx| {
                                                this.focus_sidebar_tree(window, cx)
                                            }),
                                        )
                                        .on_key_down(cx.listener(|this, event, window, cx| {
                                            this.handle_sidebar_key(event, window, cx)
                                        }))
                                        // Keep the root header still; only descendants scroll.
                                        .children(root_row)
                                        .child(
                                            div()
                                                .id("sidebar-file-tree-scroll")
                                                .debug_selector(|| {
                                                    "sidebar-file-tree-scroll".to_owned()
                                                })
                                                .relative()
                                                .flex()
                                                .flex_1()
                                                .min_h_0()
                                                .when(tree_empty_state, |scroll| {
                                                    scroll.child(
                                                        div()
                                                            .flex()
                                                            .flex_col()
                                                            .items_start()
                                                            .gap_1()
                                                            .pl(px(31.))
                                                            .pr_2()
                                                            .py_2()
                                                            .child(
                                                                div()
                                                                    .id("sidebar-file-tree-empty")
                                                                    .debug_selector(|| {
                                                                        "sidebar-file-tree-empty"
                                                                            .to_owned()
                                                                    })
                                                                    .role(Role::Status)
                                                                    .aria_label(tr!(
                                                                        "工作区里没有可显示的文件",
                                                                        "No files to show in this workspace"
                                                                    ))
                                                                    .text_size(px(11.))
                                                                    .text_color(rgb(ui_muted()))
                                                                    .child(tr!(
                                                                        "工作区里没有可显示的文件",
                                                                        "No files to show in this workspace"
                                                                    )),
                                                            )
                                                            .child(super::small_button(
                                                                "sidebar-empty-new-file",
                                                                tr!("新建文件…", "New File…"),
                                                                cx.listener(|this, _, window, cx| {
                                                                    this.new_file_in_workspace(
                                                                        window, cx,
                                                                    )
                                                                }),
                                                            )
                                                            .debug_selector(|| {
                                                                "sidebar-empty-new-file".to_owned()
                                                            }))
                                                            .child(super::small_button(
                                                                "sidebar-empty-open-folder",
                                                                tr!("打开文件夹…", "Open Folder…"),
                                                                cx.listener(|this, _, window, cx| {
                                                                    this.pick_open_folder(
                                                                        window, cx,
                                                                    )
                                                                }),
                                                            )
                                                            .debug_selector(|| {
                                                                "sidebar-empty-open-folder".to_owned()
                                                            })),
                                                    )
                                                })
                                                .when(!tree_empty_state, |scroll| {
                                                    scroll.children(descendants).child(scrollbar)
                                                }),
                                        )
                                        .into_any_element()
                                }),
                        )
                        .when(!bookmarks.is_empty(), |browser| {
                            browser.child(
                                div()
                                    .id("sidebar-bookmarks")
                                    .role(Role::List)
                                    .aria_label(tr!("书签列表", "Bookmarks"))
                                    .flex()
                                    .flex_col()
                                    .flex_none()
                                    .max_h(px(120.))
                                    .overflow_y_scroll()
                                    .border_t_1()
                                    .border_color(rgb(ui_border()))
                                    .px_1()
                                    .py_1()
                                    .children(bookmarks),
                            )
                        }),
                )
            })
            .child(self.render_sidebar_utilities(cx))
            .child({
                let owner = cx.entity();
                div()
                    .id("sidebar-resize-handle")
                    .aria_label(tr!("拖动调整侧边栏宽度", "Drag to resize the sidebar"))
                    .absolute()
                    .top(px(
                        super::header::editor_header_height() + super::header::second_row_height()
                    ))
                    .bottom_0()
                    .right_0()
                    .w(px(5.))
                    .cursor(gpui::CursorStyle::ResizeLeftRight)
                    .hover(|sash| sash.bg(rgb(ui_border())))
                    .on_drag(SidebarResize, |_, _, _, cx| cx.new(|_| SidebarResize))
                    .on_drag_move(cx.listener(
                        |this, event: &gpui::DragMoveEvent<SidebarResize>, window, cx| {
                            let width = resized_width(
                                window.viewport_size().width.as_f32(),
                                Some(event.event.position.x.as_f32()),
                            );
                            if (width - this.sidebar_width(window)).abs() >= 0.5 {
                                this.sidebar_width = Some(width);
                                this.sidebar_resize_pending = true;
                                cx.notify();
                            }
                        },
                    ))
                    .child(canvas(
                        |_, _, _| (),
                        move |_, (), window, _| {
                            let owner = owner.clone();
                            window.on_mouse_event(
                                move |event: &gpui::MouseUpEvent, phase, _, cx| {
                                    if phase == gpui::DispatchPhase::Capture
                                        && event.button == MouseButton::Left
                                    {
                                        owner.update(cx, |this, cx| {
                                            if std::mem::take(&mut this.sidebar_resize_pending) {
                                                this.persist_session(cx);
                                            }
                                        });
                                    }
                                },
                            );
                        },
                    ))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(relative: &str, is_dir: bool) -> Entry {
        let root = Path::new("/tmp/inkling-sidebar-test");
        Entry {
            path: root.join(relative),
            relative: PathBuf::from(relative),
            is_dir,
        }
    }

    fn sample_entries() -> Vec<Entry> {
        vec![
            entry("docs", true),
            entry("docs/guide", true),
            entry("docs/guide/start.md", false),
            entry("notes.md", false),
            entry("zeta", true),
        ]
    }

    #[test]
    #[cfg(debug_assertions)]
    fn sidebar_settings_stays_below_the_scrolling_content_and_opens_preferences() {
        use super::super::Inkling;
        use gpui::{Modifiers, TestAppContext, size};

        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Inkling::new);
        cx.update_window_entity(&view, |app, _, cx| {
            app.sidebar_visible = true;
            app.focus_mode = false;
            let root = PathBuf::from("/tmp/inkling-sidebar-test");
            app.sidebar.set_workspace(Some(root.clone()));
            app.folder = Some(root);
            app.entries = (0..4_500)
                .map(|index| entry(&format!("note-{index:04}.md"), false))
                .collect();
            app.sidebar.invalidate_rows();
            cx.notify();
        });
        cx.simulate_resize(size(px(540.), px(270.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                window.activate_window();
                window.draw(cx).clear(cx);
            });
            cx.run_until_parked();
        };
        draw(cx);

        let utilities = cx.debug_bounds("sidebar-utilities").unwrap();
        let settings = cx.debug_bounds("sidebar-settings").unwrap();
        let scroll = cx.debug_bounds("sidebar-file-tree-scroll").unwrap();
        assert_eq!(utilities.bottom(), px(270.));
        assert!(scroll.bottom() <= utilities.top());
        assert!(utilities.contains(&settings.center()));
        let root_row = cx.debug_bounds("sidebar-row-0").unwrap();
        assert!(cx.debug_bounds("sidebar-row-1").is_some());
        assert!(cx.debug_bounds("sidebar-row-4500").is_none());

        cx.update_window_entity(&view, |app, window, cx| {
            assert!(app.sidebar_scroll.is_scrollable());
            app.reveal_sidebar_path(&entry("note-4499.md", false).path, window, cx);
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds("sidebar-row-4500").is_some());
        assert_eq!(cx.debug_bounds("sidebar-row-0"), Some(root_row));
        assert_eq!(cx.debug_bounds("sidebar-settings"), Some(settings));

        cx.update_window_entity(&view, |app, _, cx| {
            app.sidebar.open_search();
            cx.notify();
        });
        draw(cx);
        let search = cx.debug_bounds("sidebar-search-surface").unwrap();
        assert!(search.bottom() <= utilities.top());
        assert_eq!(cx.debug_bounds("sidebar-settings"), Some(settings));

        cx.simulate_click(settings.center(), Modifiers::none());
        draw(cx);
        assert!(cx.debug_bounds("preferences-panel").is_some());
        cx.update_window_entity(&view, |app, window, _| {
            assert!(app.preferences_visible);
            assert!(app.preferences_focus.is_focused(window));
        });
    }

    #[test]
    fn virtual_file_tree_folds_and_scrolls_with_the_keyboard() {
        use super::super::Inkling;
        use gpui::{TestAppContext, size};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let parent = root.join("docs");
        std::fs::create_dir(&parent).unwrap();
        let target = parent.join("note-4498.md");
        std::fs::write(&target, "# Opened from the keyboard\n").unwrap();

        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Inkling::new);
        cx.update_window_entity(&view, |app, window, cx| {
            app.sidebar_visible = true;
            app.focus_mode = false;
            app.workspace_preferences.restore_startup = crate::workspace::RestoreStartup::None;
            app.sidebar.set_workspace(Some(root.clone()));
            app.folder = Some(root.clone());
            app.entries = std::iter::once(entry("docs", true))
                .chain((0..4_500).map(|index| entry(&format!("docs/note-{index:04}.md"), false)))
                .map(|mut entry| {
                    entry.path = root.join(&entry.relative);
                    entry
                })
                .collect();
            app.sidebar.invalidate_rows();
            app.focus_sidebar_tree(window, cx);
        });
        cx.simulate_resize(size(px(540.), px(270.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                window.activate_window();
                window.draw(cx).clear(cx);
            });
            cx.run_until_parked();
        };
        draw(cx);
        cx.simulate_keystrokes("down down right down");
        draw(cx);
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.sidebar_rows().len(), 4_502);
            assert_eq!(
                app.sidebar.selected_path(),
                Some(parent.join("note-0000.md").as_path())
            );
            let scroll = app.sidebar_scroll.0.borrow();
            let geometry = scroll.last_item_size.unwrap();
            assert_eq!(geometry.contents.height, px(4_501. * TREE_ROW_HEIGHT));
            assert!(geometry.item.height < px(270.));
        });
        cx.update_window_entity(&view, |app, window, cx| {
            app.reveal_sidebar_path(&parent.join("note-4499.md"), window, cx);
        });
        draw(cx);
        view.read_with(&cx.cx, |app, _| {
            assert!(app.sidebar_scroll_handle().offset().y < -px(4_000. * TREE_ROW_HEIGHT));
        });
        cx.simulate_keystrokes("up");
        draw(cx);
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.sidebar.selected_path(), Some(target.as_path()));
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        cx.update_window_entity(&view, |app, window, cx| {
            assert_eq!(
                app.active_tab().and_then(|tab| tab.path()),
                Some(target.as_path())
            );
            app.focus_sidebar_tree(window, cx);
        });
        cx.simulate_keystrokes("left left");
        draw(cx);
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.sidebar.selected_path(), Some(parent.as_path()));
            assert_eq!(app.sidebar_rows().len(), 2);
            assert!(!app.sidebar_scroll.is_scrollable());
        });
    }

    #[test]
    fn workspace_picker_adds_current_workspace_and_caps_unique_recents() {
        let recent = (0..12)
            .map(|index| PathBuf::from(format!("/workspaces/project-{index}")))
            .collect::<Vec<_>>();
        let current = Path::new("/workspaces/current");
        let items = workspace_picker_items(&recent, Some(current));

        assert_eq!(items.len(), 10);
        assert_eq!(items[0].path, current);
        assert!(items[0].is_current);
        assert!(!items.iter().any(|item| item.path == recent[9]));
    }

    #[test]
    fn workspace_picker_disambiguates_duplicate_directory_names() {
        let recent = vec![
            PathBuf::from("/notes/team-a/Journal"),
            PathBuf::from("/archives/Journal"),
            PathBuf::from("/notes/Unique"),
        ];
        let items = workspace_picker_items(&recent, Some(Path::new("/archives/Journal")));

        assert_eq!(items[0].parent.as_deref(), Some("/notes/team-a"));
        assert_eq!(items[1].parent.as_deref(), Some("/archives"));
        assert!(items[1].is_current);
        assert_eq!(items[2].parent, None);
    }

    #[test]
    fn workspace_picker_can_be_dismissed_without_saved_focus() {
        let mut state = SidebarState::default();
        state.open_workspace_picker(None);
        assert!(state.workspace_picker_open());
        assert!(state.dismiss_workspace_picker().is_none());
        assert!(!state.workspace_picker_open());
    }

    #[test]
    fn workspace_picker_stays_inside_the_narrowest_sidebar() {
        for sidebar_width in [MIN_WIDTH, 188., 205., MAX_WIDTH] {
            let (left, width) = workspace_picker_horizontal_bounds(sidebar_width);
            assert!(left >= 0.);
            assert_eq!(left + width, sidebar_width - 8.);
            assert!(width > 0.);
        }
    }

    #[test]
    fn rows_are_hierarchical_and_folders_come_first() {
        let mut state = SidebarState::default();
        let root = Path::new("/tmp/inkling-sidebar-test");
        let collapsed = state.build_rows(Some(root), &sample_entries());
        assert!(!collapsed.iter().any(|row| row.label == "start.md"));
        state.toggle_dir(&root.join("docs"));
        state.toggle_dir(&root.join("docs/guide"));
        let rows = state.build_rows(Some(root), &sample_entries());
        let labels = rows
            .iter()
            .map(|row| (row.label.as_str(), row.depth, row.kind))
            .collect::<Vec<_>>();
        assert_eq!(rows[0].kind, SidebarRowKind::Root);
        assert!(rows[0].has_children);
        assert_eq!(
            labels,
            vec![
                ("inkling-sidebar-test", 0, SidebarRowKind::Root),
                ("docs", 1, SidebarRowKind::Directory),
                ("guide", 2, SidebarRowKind::Directory),
                ("start.md", 3, SidebarRowKind::File),
                ("zeta", 1, SidebarRowKind::Directory),
                ("notes.md", 1, SidebarRowKind::File),
            ]
        );
    }

    #[test]
    fn empty_directories_are_leaf_rows_without_disclosure() {
        let root = Path::new("/tmp/inkling-sidebar-test");
        let mut state = SidebarState::default();
        state.toggle_dir(&root.join("zeta"));

        let rows = state.build_rows(Some(root), &sample_entries());
        let docs = rows.iter().find(|row| row.label == "docs").unwrap();
        let zeta = rows.iter().find(|row| row.label == "zeta").unwrap();
        assert!(docs.has_children);
        assert!(!zeta.has_children);
        assert!(!zeta.expanded);

        let empty_root = state.build_rows(Some(root), &[]);
        assert!(!empty_root[0].has_children);
        assert!(!empty_root[0].expanded);
    }

    #[test]
    fn cached_tree_reuses_rows_until_entries_or_folds_change() {
        let root = Path::new("/tmp/inkling-sidebar-test");
        let mut state = SidebarState::default();
        let mut entries = sample_entries();
        let initial = state.cached_rows(Some(root), &entries);
        state.select(Some(root.join("docs")));
        assert!(Rc::ptr_eq(
            &initial,
            &state.cached_rows(Some(root), &entries)
        ));

        state.toggle_dir(&root.join("docs"));
        let expanded = state.cached_rows(Some(root), &entries);
        assert!(!Rc::ptr_eq(&initial, &expanded));
        assert!(expanded.iter().any(|row| row.label == "guide"));

        entries.push(entry("another.md", false));
        state.invalidate_rows();
        let refreshed = state.cached_rows(Some(root), &entries);
        assert!(refreshed.iter().any(|row| row.label == "another.md"));
        assert!(refreshed.iter().any(|row| row.label == "guide"));
    }

    #[test]
    fn revealing_active_file_does_not_reopen_a_manual_fold() {
        let root = Path::new("/tmp/inkling-sidebar-test");
        let active = root.join("docs/guide/start.md");
        let other = root.join("zeta/another.md");
        let mut state = SidebarState::default();
        state.set_workspace(Some(root.to_path_buf()));
        state.reveal_active(Some(root), Some(&active));
        state.toggle_dir(&root.join("docs"));

        // A redraw or rescan calls reveal again with the same document. It must
        // leave the manual fold alone.
        assert!(!state.reveal_active(Some(root), Some(&active)));
        assert!(!state.expanded_dirs.contains(&root.join("docs")));

        // Switching to a file elsewhere reveals its chain and preserves the
        // unrelated manual fold.
        assert!(state.reveal_active(Some(root), Some(&other)));
        assert!(!state.expanded_dirs.contains(&root.join("docs")));
        assert!(state.expanded_dirs.contains(&root.join("zeta")));
    }

    #[test]
    fn rescan_keeps_folds_but_a_new_workspace_starts_clean() {
        let root = Path::new("/tmp/inkling-sidebar-test");
        let mut state = SidebarState::default();
        state.set_workspace(Some(root.to_path_buf()));
        state.toggle_dir(&root.join("docs"));
        state.toggle_workspace();

        state.set_workspace(Some(root.to_path_buf()));
        assert!(state.expanded_dirs.contains(&root.join("docs")));
        assert!(!state.workspace_expanded);

        state.set_workspace(Some(PathBuf::from("/tmp/other-workspace")));
        assert!(state.expanded_dirs.is_empty());
        assert!(state.workspace_expanded);
    }

    #[test]
    fn fixed_root_row_is_excluded_from_scroll_item_offsets() {
        let state = SidebarState::default();
        let root = Path::new("/tmp/inkling-sidebar-test");
        let rows = state.build_rows(Some(root), &sample_entries());
        assert_eq!(rows[0].kind, SidebarRowKind::Root);
        assert_eq!(scroll_index_for_row(0), None);
        assert_eq!(scroll_index_for_row(1), Some(0));
        assert_eq!(scroll_index_for_row(rows.len() - 1), Some(rows.len() - 2));
    }

    #[test]
    fn search_restores_browse_folds_and_selection() {
        let root = Path::new("/tmp/inkling-sidebar-test");
        let mut state = SidebarState::default();
        state.set_workspace(Some(root.to_path_buf()));
        state.toggle_dir(&root.join("docs"));
        state.toggle_workspace();
        state.select(Some(root.join("notes.md")));
        state.open_search();
        state.toggle_dir(&root.join("docs"));
        state.toggle_dir(&root.join("zeta"));
        state.toggle_workspace();
        state.select(Some(root.join("docs")));
        state.close_search();
        assert!(state.expanded_dirs.contains(&root.join("docs")));
        assert!(!state.expanded_dirs.contains(&root.join("zeta")));
        assert!(!state.workspace_expanded());
        assert_eq!(state.selected_path(), Some(root.join("notes.md").as_path()));
    }

    #[test]
    fn width_is_bounded_on_narrow_and_wide_windows() {
        assert_eq!(width_for_viewport(300.), MIN_WIDTH);
        assert_eq!(width_for_viewport(1080.), MAX_WIDTH);
        assert!(width_for_viewport(670.) < width_for_viewport(820.));
        assert_eq!(width_for_viewport(f32::NAN), MAX_WIDTH);
    }
}
