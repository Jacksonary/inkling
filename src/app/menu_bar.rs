//! Self-drawn application menu bar for Windows and Linux.
//!
//! macOS keeps the native `NSMenu` built by [`super::menus::app_menus`]. The
//! other desktop targets have no native menu widgets in `gpui-pre 0.3.12`, so
//! this module renders the exact same menu tree inside the window instead of
//! maintaining a second menu definition.
//!
//! The bar only caches interaction state (which menu/submenu is open, the
//! focused row, and the focus to restore). `Menu` is not `Clone`, so the tree
//! is rebuilt from [`NativeMenuState`] for every frame and every handler that
//! needs to inspect it. The menu data itself stays in `menus.rs`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui::{
    AnyElement, App, Bounds, Context, Div, FocusHandle, IntoElement, KeyDownEvent, Menu, MenuItem,
    MouseButton, Pixels, Role, SharedString, Stateful, Toggled, Window, anchored, div, point,
    prelude::*, px, rgb,
};

use super::header::titlebar_drag_area;
use super::{
    Inkling, NativeMenuState, app_menus, commands::Command, ui_border, ui_ink, ui_muted, ui_panel,
    ui_panel_hover, ui_selection,
};

pub(super) const MENU_BAR_HEIGHT: f32 = 28.;
const POPUP_WIDTH: f32 = 236.;
const NARROW_WIDTH: f32 = 560.;
const TOP_LEVEL_IDS: [&str; 6] = [
    "menu-inkling",
    "menu-file",
    "menu-edit",
    "menu-format",
    "menu-insert",
    "menu-view",
];

/// Whether the in-window menu bar should be drawn. The native macOS bar is
/// kept in production; tests opt in explicitly so the component can run on
/// every host.
pub(super) const fn menu_bar_enabled(forced: bool) -> bool {
    forced || !cfg!(target_os = "macos")
}

/// One displayed top-level menu. The id is stable across languages and narrow
/// layouts, unlike the localized menu name.
struct MenuBarEntry {
    id: &'static str,
    menu: Menu,
}

/// Interaction state for the menu bar. The menu tree is intentionally not
/// stored here.
#[derive(Default)]
pub(super) struct MenuBarState {
    /// Index into the displayed top-level entries whose popup is open.
    pub(super) open: Option<usize>,
    /// Stable identity of the open top-level menu. Width changes rebuild the
    /// displayed entries, so the index alone is not a safe identity.
    pub(super) open_id: Option<&'static str>,
    /// Item indices below `open` describing the open submenu chain.
    pub(super) submenu: Vec<usize>,
    /// Focused row in the deepest open popup. While only the bar itself is
    /// focused this is the focused top-level entry.
    pub(super) focused: Option<usize>,
    /// Stable identity of `focused` while it names a top-level entry
    /// (`open.is_none()`). Width changes reorder the displayed entries, so the
    /// index alone cannot survive crossing the narrow threshold.
    pub(super) focused_id: Option<&'static str>,
    /// True when the bar was entered with F10, so arrow navigation owns keys.
    pub(super) keyboard: bool,
    /// True when the open menu was selected by hovering another top-level
    /// entry, so the first click on it keeps it open instead of toggling it
    /// closed.
    hover_open: bool,
    /// Focus to restore when the bar closes.
    pub(super) saved_focus: Option<FocusHandle>,
    /// Focus observed in the last frame while the bar was closed. Clicking the
    /// focusable bar can move focus before the click listener runs, so this
    /// snapshot is the reliable "previous focus".
    last_focus: Option<FocusHandle>,
    /// Bounds of the top-level entries from the last frame.
    anchors: Rc<RefCell<Vec<Bounds<Pixels>>>>,
    /// Bounds of popup rows keyed by their full path from the top level.
    row_bounds: Rc<RefCell<HashMap<Vec<usize>, Bounds<Pixels>>>>,
}

impl MenuBarState {
    pub(super) fn is_active(&self) -> bool {
        self.open.is_some() || self.keyboard
    }

    fn close(&mut self) -> Option<FocusHandle> {
        self.open = None;
        self.open_id = None;
        self.submenu.clear();
        self.focused = None;
        self.focused_id = None;
        self.keyboard = false;
        self.hover_open = false;
        self.row_bounds.borrow_mut().clear();
        self.anchors.borrow_mut().clear();
        self.saved_focus.take()
    }

    fn clear_row_bounds(&self) {
        self.row_bounds.borrow_mut().clear();
    }

    /// Reconcile the open state with the current displayed entries. Returns
    /// false when the open menu no longer exists (for example after crossing
    /// the narrow-window threshold); the caller must then dismiss the bar and
    /// restore focus rather than silently showing a different menu.
    fn normalize(&mut self, entries: &[MenuBarEntry]) -> bool {
        if entries.is_empty() {
            return false;
        }
        if let Some(open_id) = self.open_id {
            let Some(index) = entries.iter().position(|entry| entry.id == open_id) else {
                return false;
            };
            // A width change moves entries between layouts. Do not silently
            // keep an open popup at a stale index; dismiss and restore focus.
            if self.open != Some(index) {
                return false;
            }
        } else if let Some(open) = self.open {
            let Some(entry) = entries.get(open) else {
                return false;
            };
            self.open_id = Some(entry.id);
        }

        if let Some(open) = self.open {
            let mut items = entries[open].menu.items.as_slice();
            let mut valid = true;
            for index in self.submenu.clone() {
                match items.get(index) {
                    Some(MenuItem::Submenu(menu))
                        if !menu.disabled && menu.items.iter().any(row_usable) =>
                    {
                        items = menu.items.as_slice();
                    }
                    _ => {
                        valid = false;
                        break;
                    }
                }
            }
            if !valid {
                self.submenu.clear();
                self.focused = None;
                self.clear_row_bounds();
            }
            if let Some(focused) = self.focused {
                let limit = items_at(entries, open, &self.submenu).map_or(0, |items| items.len());
                if focused >= limit {
                    self.focused = None;
                }
            }
        } else {
            // Keyboard-only focus names a top-level entry. Remap it by stable
            // id: crossing the narrow threshold reorders the bar, so keeping
            // the bare index would highlight a different menu. If the id no
            // longer exists (for example the App menu in a narrow layout),
            // clear the highlight instead of landing on an unrelated entry.
            match self.focused_id {
                Some(id) => {
                    self.focused = entries.iter().position(|entry| entry.id == id);
                    if self.focused.is_none() {
                        self.focused_id = None;
                    }
                }
                None => self.focused = None,
            }
        }
        true
    }

    /// Point the open state at a displayed entry, keeping index and stable id
    /// in sync and dropping coordinates from the previous layout.
    fn set_open(&mut self, entries: &[MenuBarEntry], index: usize, keyboard: bool) {
        self.open = Some(index);
        self.open_id = Some(entries[index].id);
        self.submenu.clear();
        self.focused = first_usable_index(&entries[index].menu.items);
        self.focused_id = None;
        self.keyboard = keyboard;
        self.hover_open = false;
        self.clear_row_bounds();
    }

    /// Highlight one top-level entry while no popup is open, remembering its
    /// stable id so `normalize` can remap the index across layout changes.
    fn focus_top(&mut self, entries: &[MenuBarEntry], index: usize) {
        self.focused = Some(index);
        self.focused_id = entries.get(index).map(|entry| entry.id);
    }

    fn clear_focus(&mut self) {
        self.focused = None;
        self.focused_id = None;
    }
}

/// Build the displayed top-level entries. In a narrow window the lower
/// priority menus move into a `»` overflow menu; the entries themselves are
/// moved, not copied, so there is still exactly one menu definition.
fn displayed_menus(state: NativeMenuState, narrow: bool) -> Vec<MenuBarEntry> {
    let menus = app_menus(state);
    debug_assert_eq!(menus.len(), TOP_LEVEL_IDS.len());
    let mut entries = TOP_LEVEL_IDS
        .into_iter()
        .zip(menus)
        .map(|(id, menu)| MenuBarEntry { id, menu })
        .collect::<Vec<_>>();

    if narrow && entries.len() == TOP_LEVEL_IDS.len() {
        let app = entries.remove(0);
        let format = entries.remove(2);
        let insert = entries.remove(2);
        entries.push(MenuBarEntry {
            id: "menu-overflow",
            menu: Menu::new(tr!("更多 »", "More »")).items([
                MenuItem::submenu(app.menu),
                MenuItem::separator(),
                MenuItem::submenu(format.menu),
                MenuItem::separator(),
                MenuItem::submenu(insert.menu),
            ]),
        });
    }
    entries
}

fn items_at<'a>(
    entries: &'a [MenuBarEntry],
    open: usize,
    submenu: &[usize],
) -> Option<&'a [MenuItem]> {
    let mut items = entries.get(open)?.menu.items.as_slice();
    for index in submenu {
        match items.get(*index) {
            Some(MenuItem::Submenu(menu)) => items = menu.items.as_slice(),
            _ => return None,
        }
    }
    Some(items)
}

fn item_at<'a>(
    entries: &'a [MenuBarEntry],
    prefix: &[usize],
    index: usize,
) -> Option<&'a MenuItem> {
    let (menu, rest) = prefix.split_first()?;
    items_at(entries, *menu, rest)?.get(index)
}

/// Rows that keyboard navigation may land on. A submenu counts as usable only
/// when it has at least one usable child, so overflow entries cannot open an
/// empty popup.
fn row_usable(item: &MenuItem) -> bool {
    match item {
        MenuItem::Separator | MenuItem::SystemMenu(_) => false,
        MenuItem::Action { disabled, .. } => !disabled,
        MenuItem::Submenu(menu) => !menu.disabled && menu.items.iter().any(row_usable),
    }
}

fn first_usable_index(items: &[MenuItem]) -> Option<usize> {
    items.iter().position(row_usable)
}

fn last_usable_index(items: &[MenuItem]) -> Option<usize> {
    items.iter().rposition(row_usable)
}

/// Step in `forward` order, wrapping and skipping separators, system menus and
/// disabled rows.
fn step_usable_index(items: &[MenuItem], from: usize, forward: bool) -> Option<usize> {
    let len = items.len();
    if len == 0 {
        return None;
    }
    let mut index = from.min(len.saturating_sub(1));
    for _ in 0..len {
        index = if forward {
            (index + 1) % len
        } else {
            (index + len - 1) % len
        };
        if row_usable(&items[index]) {
            return Some(index);
        }
    }
    None
}

/// A top-level menu can be opened only when it has at least one usable row.
/// Menus whose rows are all disabled (Format/Insert without a document) are
/// rendered muted and ignore clicks and Down/Enter.
fn top_entry_usable(entry: &MenuBarEntry) -> bool {
    !entry.menu.disabled && first_usable_index(&entry.menu.items).is_some()
}

fn step_entry_index(entries: &[MenuBarEntry], from: usize, forward: bool) -> Option<usize> {
    let len = entries.len();
    if len == 0 {
        return None;
    }
    let mut index = from.min(len.saturating_sub(1));
    for _ in 0..len {
        index = if forward {
            (index + 1) % len
        } else {
            (index + len - 1) % len
        };
        if top_entry_usable(&entries[index]) {
            return Some(index);
        }
    }
    None
}

fn is_radio_command(command: Command) -> bool {
    matches!(
        command,
        Command::RichMode | Command::SourceMode | Command::ReadingMode
    )
}

fn is_check_command(command: Command) -> bool {
    matches!(
        command,
        Command::ToggleOutline
            | Command::ToggleFocus
            | Command::ToggleTypewriter
            | Command::ToggleSidebar
    )
}

/// The accessibility attributes of one popup row. Kept as plain data so the
/// render path and the tests share the same mapping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct MenuRowSemantics {
    pub(super) role: Role,
    pub(super) expanded: Option<bool>,
    pub(super) toggled: Option<Toggled>,
    pub(super) checked: bool,
    pub(super) disabled: bool,
    pub(super) description: Option<SharedString>,
    /// ARIA `keyshortcuts` syntax (`Control+Shift+B`), not the display label.
    pub(super) keyshortcuts: Option<SharedString>,
    /// Human-readable shortcut shown on the right of the row.
    pub(super) display_shortcut: Option<SharedString>,
}

pub(super) fn row_semantics(item: &MenuItem, submenu_open: bool) -> MenuRowSemantics {
    match item {
        MenuItem::Separator => MenuRowSemantics {
            role: Role::Splitter,
            expanded: None,
            toggled: None,
            checked: false,
            disabled: true,
            description: None,
            keyshortcuts: None,
            display_shortcut: None,
        },
        MenuItem::SystemMenu(_menu) => MenuRowSemantics {
            role: Role::MenuItem,
            expanded: None,
            toggled: None,
            checked: false,
            disabled: true,
            description: Some(tr!("不可用", "Unavailable").into()),
            keyshortcuts: None,
            display_shortcut: None,
        },
        MenuItem::Submenu(menu) => {
            let disabled = menu.disabled || !row_usable(item);
            MenuRowSemantics {
                role: Role::MenuItem,
                expanded: Some(submenu_open),
                toggled: None,
                checked: false,
                disabled,
                description: disabled.then(|| SharedString::from(tr!("不可用", "Unavailable"))),
                keyshortcuts: None,
                display_shortcut: None,
            }
        }
        MenuItem::Action {
            action,
            checked,
            disabled,
            ..
        } => {
            let command = Command::for_action(action.as_ref());
            let radio = command.is_some_and(is_radio_command);
            let checkbox = command.is_some_and(is_check_command);
            let toggled = (radio || checkbox).then_some(if *checked {
                Toggled::True
            } else {
                Toggled::False
            });
            MenuRowSemantics {
                role: if radio {
                    Role::MenuItemRadio
                } else if checkbox {
                    Role::MenuItemCheckBox
                } else {
                    Role::MenuItem
                },
                expanded: None,
                // MenuItemRadio reports its checked state through `toggled`
                toggled,
                checked: *checked,
                disabled: *disabled,
                description: disabled.then(|| SharedString::from(tr!("不可用", "Unavailable"))),
                keyshortcuts: command
                    .map(Command::aria_shortcut)
                    .filter(|shortcut| !shortcut.is_empty())
                    .map(SharedString::from),
                display_shortcut: command
                    .map(Command::shortcut)
                    .filter(|shortcut| !shortcut.is_empty())
                    .map(SharedString::from),
            }
        }
    }
}

fn kebab(name: &str) -> String {
    let mut slug = String::new();
    for character in name.chars() {
        if character.is_ascii_uppercase() {
            if !slug.is_empty() && !slug.ends_with('-') {
                slug.push('-');
            }
            slug.push(character.to_ascii_lowercase());
        } else if character.is_ascii_alphanumeric() {
            slug.push(character.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        "item".to_owned()
    } else {
        slug.to_owned()
    }
}

fn path_label(path: &[usize]) -> String {
    path.iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join("-")
}

fn row_debug_selector(item: &MenuItem, prefix: &[usize], index: usize) -> String {
    match item {
        MenuItem::Action { action, .. } => {
            // `Action::name()` includes the defining module; use the mapped
            // command's variant name so selectors stay stable.
            let name = Command::for_action(action.as_ref())
                .map(|command| format!("{command:?}"))
                .unwrap_or_else(|| action.name().to_owned());
            format!("menu-item-{}", kebab(&name))
        }
        // Submenu names are localized, so key their selectors by position in
        // the shared tree instead.
        MenuItem::Submenu(_) => format!("menu-submenu-{}-{index}", path_label(prefix)),
        MenuItem::SystemMenu(_) => format!("menu-system-{}-{index}", path_label(prefix)),
        MenuItem::Separator => format!("menu-separator-{}-{index}", path_label(prefix)),
    }
}

/// Only the deepest open popup may claim the menu bar's active descendant.
/// Shared by the production row renderer and the required a11y gate test.
pub(crate) fn row_claims_active_descendant(
    focused: bool,
    depth: usize,
    open_submenu_depth: usize,
) -> bool {
    focused && depth == open_submenu_depth
}

/// Full per-row decision used by `render_menu_popup` and the required test:
/// focused is "highlighted and enabled"; the active descendant additionally
/// requires the deepest open popup.
pub(crate) fn menu_popup_row_decision(
    highlighted: Option<usize>,
    index: usize,
    disabled: bool,
    depth: usize,
    open_submenu_depth: usize,
) -> (bool, bool) {
    let focused = highlighted == Some(index) && !disabled;
    (
        focused,
        row_claims_active_descendant(focused, depth, open_submenu_depth),
    )
}

/// Inputs derived from the menu-bar interaction state for one popup.
///
/// `render_menu_popup` and the required a11y gate test both call this, so the
/// depth, highlighted row, and open-submenu depth cannot drift between the
/// renderer and the property test.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MenuPopupRenderInputs {
    pub(crate) depth: usize,
    pub(crate) highlighted: Option<usize>,
    pub(crate) open_submenu_depth: usize,
}

/// Derives the per-popup render inputs from the live state and the entry path
/// (the indices from the top-level menu down to this popup).
pub(crate) fn menu_popup_render_inputs(
    state: &MenuBarState,
    entries: &[usize],
) -> MenuPopupRenderInputs {
    let depth = entries.len().saturating_sub(1);
    MenuPopupRenderInputs {
        depth,
        highlighted: state.submenu.get(depth).copied().or(state.focused),
        open_submenu_depth: state.submenu.len(),
    }
}

/// Active-descendant decision for one top-level entry. `keyboard_focus`
/// excludes any open popup so only the F10-highlighted entry (with no menu
/// open) claims the descendant, and a disabled entry never publishes one even
/// if a stale index still points at it.
pub(crate) fn menu_bar_top_claims_active_descendant(
    open: Option<usize>,
    keyboard: bool,
    focused: Option<usize>,
    index: usize,
    usable: bool,
) -> bool {
    usable && open.is_none() && keyboard && focused == Some(index)
}

/// Inputs derived from the menu-bar interaction state for one top-level entry.
/// Render and the required a11y gate test share this, so `open` cannot be
/// hardcoded (for example to `None`) to make the F10 highlight always claim the
/// active descendant while a popup is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MenuBarTopRenderInputs {
    pub(crate) open: bool,
    pub(crate) keyboard_focus: bool,
}

/// Derives the `open` and active-descendant inputs for one top-level entry.
/// `usable` is the same `top_entry_usable` predicate Render uses, so a menu
/// whose rows are all disabled never publishes an active descendant.
pub(crate) fn menu_bar_top_render_inputs(
    state: &MenuBarState,
    index: usize,
    usable: bool,
) -> MenuBarTopRenderInputs {
    MenuBarTopRenderInputs {
        open: state.open == Some(index),
        keyboard_focus: menu_bar_top_claims_active_descendant(
            state.open,
            state.keyboard,
            state.focused,
            index,
            usable,
        ),
    }
}

/// A top-level menu-bar entry element plus the active-descendant decision it
/// publishes. Render mounts [`Self::element`]; the required a11y test builds
/// the same element through [`menu_bar_top_item`] and reads the projection, so
/// the keyboard highlight and the reported descendant cannot drift apart.
pub(crate) struct MenuBarTopItem {
    pub(crate) element: Stateful<Div>,
    #[cfg(test)]
    pub(crate) claims_active_descendant: bool,
    #[cfg(test)]
    pub(crate) aria_active_applied: bool,
}

/// The single production builder for a top-level menu-bar entry. Render adds
/// the pointer/click listeners afterwards; accessibility attributes and the
/// `aria_active_descendant` wiring stay here so tests can project them.
pub(crate) fn menu_bar_top_item(
    id: &'static str,
    label: SharedString,
    usable: bool,
    open: bool,
    keyboard_focus: bool,
) -> MenuBarTopItem {
    let highlighted = usable && (open || keyboard_focus);
    // A disabled top-level entry (all rows disabled) must not publish an
    // active descendant even if a stale focus index still names it.
    let claims_active_descendant = usable && keyboard_focus;
    let element = div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .role(Role::MenuItem)
        .aria_label(label.clone())
        .aria_expanded(open)
        .when(!usable, |item| {
            item.aria_description(tr!("不可用", "Unavailable"))
        })
        .h_full()
        .px(px(10.))
        .flex()
        .items_center()
        .rounded(px(4.))
        .text_size(px(12.))
        .text_color(if usable {
            rgb(ui_ink())
        } else {
            rgb(ui_muted()).opacity(0.55)
        })
        .when(highlighted, |row| row.bg(rgb(ui_panel_hover())))
        .child(label);
    // With no popup open, the F10 left/right highlight is also the AccessKit
    // active descendant. `keyboard_focus` excludes open popups and disabled
    // entries. This is the single application point; the required test asserts
    // `aria_active_descendant` was actually applied.
    let (element, aria_active_applied) =
        apply_top_active_descendant(element, claims_active_descendant);
    #[cfg(not(test))]
    let _ = aria_active_applied;
    MenuBarTopItem {
        element,
        #[cfg(test)]
        claims_active_descendant,
        #[cfg(test)]
        aria_active_applied,
    }
}

/// Apply (or omit) the top-level active-descendant attribute and report
/// whether it was applied, so tests can pin the real wiring.
fn apply_top_active_descendant(element: Stateful<Div>, claims: bool) -> (Stateful<Div>, bool) {
    if claims {
        (element.aria_active_descendant(), true)
    } else {
        (element, false)
    }
}

/// Apply (or omit) the popup-row active-descendant attribute and report
/// whether it was applied.
fn apply_popup_active_descendant(row: Stateful<Div>, claims: bool) -> (Stateful<Div>, bool) {
    if claims {
        (row.aria_active_descendant(), true)
    } else {
        (row, false)
    }
}

/// A popup row element plus the active-descendant decision it publishes.
pub(crate) struct MenuPopupRow {
    pub(crate) element: Stateful<Div>,
    #[cfg(test)]
    pub(crate) active_descendant: bool,
    #[cfg(test)]
    pub(crate) aria_active_applied: bool,
    /// The production inputs, projected so tests can assert that Render passed
    /// the state-derived values rather than literals.
    #[cfg(test)]
    pub(crate) focused: bool,
    #[cfg(test)]
    pub(crate) depth: usize,
    #[cfg(test)]
    pub(crate) open_submenu_depth: usize,
}

/// The single production builder for a non-separator popup row. Render adds
/// hover/click listeners afterwards. The required a11y test projects this real
/// element and checks that only the deepest focused row claims the active
/// descendant.
pub(crate) fn menu_popup_row(
    item: &MenuItem,
    index: usize,
    prefix: &[usize],
    depth: usize,
    focused: bool,
    submenu_open: bool,
    open_submenu_depth: usize,
) -> MenuPopupRow {
    let semantics = row_semantics(item, submenu_open);
    debug_assert!(
        !matches!(item, MenuItem::Separator),
        "separators are rendered by a separate path"
    );
    // Only the deepest popup may claim the active descendant; parent popups
    // keep a visual highlight on the open submenu header.
    let active_descendant = row_claims_active_descendant(focused, depth, open_submenu_depth);
    let aria_shortcut: Option<SharedString> = semantics.keyshortcuts.clone();
    let display_shortcut: Option<SharedString> = semantics.display_shortcut.clone();
    let indicator = if matches!(semantics.role, Role::MenuItemRadio) {
        if semantics.checked { "●" } else { "" }
    } else if semantics.checked {
        "✓"
    } else {
        ""
    };
    let is_submenu = matches!(item, MenuItem::Submenu(_));
    let debug_selector = row_debug_selector(item, prefix, index);
    let name = match item {
        MenuItem::Action { name, .. } => name.clone(),
        MenuItem::Submenu(menu) => menu.name.clone(),
        MenuItem::SystemMenu(menu) => menu.name.clone(),
        MenuItem::Separator => unreachable!("separators are rendered by a separate path"),
    };
    let disabled = semantics.disabled;

    let row_id = SharedString::from(format!("{debug_selector}-{}", path_label(prefix)));
    let mut row = div()
        .id(row_id)
        .debug_selector(move || debug_selector.clone())
        .role(semantics.role)
        .aria_label(name.clone())
        .h(px(26.))
        .px(px(8.))
        .flex()
        .items_center()
        .gap(px(8.))
        .rounded(px(4.))
        .text_size(px(12.))
        .when(focused, |row| row.bg(rgb(ui_selection())))
        .when(disabled, |row| {
            row.text_color(rgb(ui_muted()).opacity(0.55))
        })
        .when(!disabled, |row| {
            row.text_color(rgb(ui_ink()))
                .cursor_pointer()
                .hover(|row| row.bg(rgb(ui_panel_hover())))
        });
    if let Some(expanded) = semantics.expanded {
        row = row.aria_expanded(expanded);
    }
    if let Some(toggled) = semantics.toggled {
        row = row.aria_toggled(toggled);
    }
    if let Some(description) = semantics.description {
        row = row.aria_description(description);
    }
    if let Some(shortcut) = &aria_shortcut {
        row = row.aria_keyshortcuts(shortcut.clone());
    }

    row = row
        .child(
            div()
                .w(px(14.))
                .flex_shrink_0()
                .text_color(rgb(ui_muted()))
                .child(indicator),
        )
        .child(div().flex_1().min_w_0().truncate().child(name.clone()));
    if let Some(shortcut) = display_shortcut {
        row = row.child(
            div()
                .flex_shrink_0()
                .text_size(px(10.5))
                .text_color(rgb(ui_muted()))
                .child(shortcut),
        );
    }
    if is_submenu {
        row = row.child(div().flex_shrink_0().text_color(rgb(ui_muted())).child("›"));
    }
    let (row, aria_active_applied) = apply_popup_active_descendant(row, active_descendant);
    #[cfg(not(test))]
    let _ = aria_active_applied;
    MenuPopupRow {
        element: row,
        #[cfg(test)]
        active_descendant,
        #[cfg(test)]
        aria_active_applied,
        #[cfg(test)]
        focused,
        #[cfg(test)]
        depth,
        #[cfg(test)]
        open_submenu_depth,
    }
}

/// The single production path for one non-separator popup row. Every render
/// input (popup depth, highlighted row, open-submenu depth) is derived from the
/// live [`MenuBarState`] by [`menu_popup_render_inputs`], so `render_menu_popup`
/// cannot pass a different depth or highlight than the one the a11y gate
/// projects. Tests call this same builder with real menu items.
pub(crate) fn menu_popup_row_for_state(
    state: &MenuBarState,
    prefix: &[usize],
    item: &MenuItem,
    index: usize,
) -> MenuPopupRow {
    let inputs = menu_popup_render_inputs(state, prefix);
    let submenu_open = state.submenu.get(inputs.depth) == Some(&index);
    let semantics = row_semantics(item, submenu_open);
    let (focused, _) = menu_popup_row_decision(
        inputs.highlighted,
        index,
        semantics.disabled,
        inputs.depth,
        inputs.open_submenu_depth,
    );
    menu_popup_row(
        item,
        index,
        prefix,
        inputs.depth,
        focused,
        submenu_open,
        inputs.open_submenu_depth,
    )
}

impl Inkling {
    pub(super) fn menu_bar_shown(&self) -> bool {
        #[cfg(test)]
        let forced = self.force_menu_bar;
        #[cfg(not(test))]
        let forced = false;
        menu_bar_enabled(forced)
    }

    fn menu_bar_entries(&self, window: &Window, cx: &App) -> Vec<MenuBarEntry> {
        let narrow = f32::from(window.viewport_size().width) < NARROW_WIDTH;
        displayed_menus(self.current_native_menu_state(cx), narrow)
    }

    /// Modal surfaces that own focus and draw above the in-window menu bar.
    /// The bar must not be entered while one of them is open.
    pub(super) fn menu_bar_overlay_active(&self) -> bool {
        self.palette_visible
            || self.quick.visible
            || self.preferences_visible
            || self.sidebar_menu.is_some()
            || self.sidebar_name_prompt.is_some()
            || self.recycle_prompt.is_some()
            || self.image_editor.is_some()
            || self.image_preview.is_some()
            || self.sidebar.workspace_picker_open()
            || self.tab_overflow.is_some()
            || self.active_alert.is_some()
            || self.prompting
    }

    fn remember_menu_bar_focus(&mut self, window: &Window, cx: &App) {
        if self.menu_bar.saved_focus.is_some() {
            return;
        }
        let focused = window.focused(cx);
        let valid =
            |handle: &FocusHandle| handle != &self.menu_bar_focus && handle != &self.focus_handle;
        let previous = match focused {
            Some(handle) if valid(&handle) => Some(handle),
            _ => self
                .menu_bar
                .last_focus
                .clone()
                .filter(valid)
                .or_else(|| Some(self.focus_handle.clone())),
        };
        self.menu_bar.saved_focus = previous;
    }

    fn focus_menu_bar(&mut self, window: &mut Window, cx: &mut App) {
        self.remember_menu_bar_focus(window, cx);
        window.focus(&self.menu_bar_focus, cx);
    }

    /// Close the bar and restore the saved focus, but only while the bar still
    /// owns focus. When an overlay already took focus, restoring would steal
    /// keystrokes from that overlay; repair its return focus instead.
    fn close_and_restore(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let focus_on_bar = window.focused(cx).as_ref() == Some(&self.menu_bar_focus);
        let replacement = self
            .menu_bar
            .saved_focus
            .clone()
            .filter(|handle| handle != &self.menu_bar_focus && handle != &self.focus_handle)
            .unwrap_or_else(|| self.focus_handle.clone());
        let saved = self.menu_bar.close();
        if focus_on_bar {
            window.focus(saved.as_ref().unwrap_or(&replacement), cx);
        } else {
            self.repair_menu_bar_return_focus(&replacement);
        }
        cx.notify();
    }

    /// Overlays opened from the menu remember the focused menu bar as their
    /// return target. Replace it with the focus that was active before the bar
    /// so closing the overlay cannot land on an inactive menu bar.
    fn repair_menu_bar_return_focus(&mut self, replacement: &FocusHandle) {
        for field in [
            &mut self.palette_return_focus,
            &mut self.quick_return_focus,
            &mut self.preferences_return_focus,
        ] {
            if field.as_ref() == Some(&self.menu_bar_focus) {
                *field = Some(replacement.clone());
            }
        }
    }

    /// Focus already moved elsewhere (for example an overlay took it), so this
    /// path only clears state and never moves focus back.
    pub(super) fn dismiss_menu_bar_from_focus_out(&mut self, cx: &mut Context<Self>) {
        if !self.menu_bar.is_active() {
            return;
        }
        let replacement = self
            .menu_bar
            .saved_focus
            .clone()
            .filter(|handle| handle != &self.menu_bar_focus && handle != &self.focus_handle)
            .unwrap_or_else(|| self.focus_handle.clone());
        self.repair_menu_bar_return_focus(&replacement);
        self.menu_bar.close();
        cx.notify();
    }

    pub(super) fn dismiss_menu_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.menu_bar.is_active() {
            return;
        }
        self.close_and_restore(window, cx);
    }

    /// Escape closes one submenu level at a time, then the whole bar.
    pub(super) fn close_menu_bar_level(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(parent) = self.menu_bar.submenu.pop() {
            self.menu_bar.focused = Some(parent);
            cx.notify();
        } else {
            self.dismiss_menu_bar(window, cx);
        }
    }

    pub(super) fn enter_menu_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu_bar.is_active() || self.menu_bar_overlay_active() {
            return;
        }
        let entries = self.menu_bar_entries(window, cx);
        let Some(index) = (0..entries.len()).find(|index| top_entry_usable(&entries[*index]))
        else {
            return;
        };
        self.focus_menu_bar(window, cx);
        self.menu_bar.keyboard = true;
        self.menu_bar.focus_top(&entries, index);
        cx.notify();
    }

    fn open_top_menu(
        &mut self,
        index: usize,
        keyboard: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.menu_bar_overlay_active() {
            return;
        }
        let entries = self.menu_bar_entries(window, cx);
        let Some(entry) = entries.get(index) else {
            return;
        };
        if !top_entry_usable(entry) {
            return;
        }
        self.focus_menu_bar(window, cx);
        self.menu_bar.set_open(&entries, index, keyboard);
        cx.notify();
    }

    fn toggle_top_menu(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu_bar.open == Some(index) {
            if self.menu_bar.hover_open {
                // The menu was selected by hovering another top-level entry.
                // A native first click keeps it open; the next click toggles.
                self.menu_bar.hover_open = false;
                cx.notify();
            } else {
                self.dismiss_menu_bar(window, cx);
            }
        } else {
            self.open_top_menu(index, false, window, cx);
        }
    }

    fn hover_top_menu(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu_bar.open.is_none()
            || self.menu_bar.open == Some(index)
            || self.menu_bar_overlay_active()
        {
            return;
        }
        let entries = self.menu_bar_entries(window, cx);
        let Some(entry) = entries.get(index) else {
            return;
        };
        if !top_entry_usable(entry) {
            return;
        }
        let keyboard = self.menu_bar.keyboard;
        self.menu_bar.set_open(&entries, index, keyboard);
        self.menu_bar.hover_open = true;
        cx.notify();
    }

    fn hover_menu_row(
        &mut self,
        prefix: &[usize],
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.menu_bar.open.is_none() {
            return;
        }
        let entries = self.menu_bar_entries(window, cx);
        let Some(item) = item_at(&entries, prefix, index) else {
            return;
        };
        if !row_usable(item) {
            return;
        }
        let mut changed = self.menu_bar.focused != Some(index);
        let mut next_submenu = prefix.get(1..).unwrap_or_default().to_vec();
        if let MenuItem::Submenu(menu) = item {
            next_submenu.push(index);
            let first = first_usable_index(&menu.items);
            changed |= self.menu_bar.focused != first;
            self.menu_bar.focused = first;
        } else {
            self.menu_bar.focused = Some(index);
        }
        changed |= self.menu_bar.submenu != next_submenu;
        self.menu_bar.submenu = next_submenu;
        if changed {
            cx.notify();
        }
    }

    fn open_submenu(
        &mut self,
        prefix: &[usize],
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entries = self.menu_bar_entries(window, cx);
        let Some(item) = item_at(&entries, prefix, index) else {
            return;
        };
        let MenuItem::Submenu(menu) = item else {
            return;
        };
        if !row_usable(item) {
            return;
        }
        self.menu_bar.hover_open = false;
        self.menu_bar.focused = first_usable_index(&menu.items);
        self.menu_bar.submenu = prefix.get(1..).unwrap_or_default().to_vec();
        self.menu_bar.submenu.push(index);
        cx.notify();
    }

    fn activate_menu_action(
        &mut self,
        action: Box<dyn gpui::Action>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let saved = self.menu_bar.close();
        window.focus(saved.as_ref().unwrap_or(&self.focus_handle), cx);
        cx.notify();
        // Dispatch after restoring focus so editor-bound actions behave like
        // their native menu counterparts.
        window.dispatch_action(action, cx);
    }

    fn step_top_menu(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let entries = self.menu_bar_entries(window, cx);
        let Some(current) = self.menu_bar.focused else {
            return;
        };
        if let Some(next) = step_entry_index(&entries, current, forward) {
            self.menu_bar.focus_top(&entries, next);
            self.menu_bar.keyboard = true;
            cx.notify();
        }
    }

    /// Returns true when the key belonged to the menu bar and should not
    /// propagate to the editor or key bindings.
    fn handle_menu_bar_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.menu_bar.is_active() {
            return false;
        }
        let modifiers = event.keystroke.modifiers;
        if modifiers.control || modifiers.alt || modifiers.platform {
            return false;
        }
        // Any keyboard interaction takes over from a hover-opened menu.
        self.menu_bar.hover_open = false;
        let key = event.keystroke.key.as_str();
        match key {
            "f10" => {
                if !event.is_held {
                    self.dismiss_menu_bar(window, cx);
                }
                true
            }
            // Escape and Tab are key bindings (CloseOverlay / DismissMenuBar)
            // so they win over the window's context-free Tab traversal.
            "left" => {
                if let Some(parent) = self.menu_bar.submenu.pop() {
                    self.menu_bar.focused = Some(parent);
                    cx.notify();
                } else if let Some(open) = self.menu_bar.open {
                    let entries = self.menu_bar_entries(window, cx);
                    if let Some(next) = step_entry_index(&entries, open, false) {
                        self.menu_bar.set_open(&entries, next, true);
                        cx.notify();
                    }
                } else {
                    self.step_top_menu(false, window, cx);
                }
                true
            }
            "right" => {
                if let Some(open) = self.menu_bar.open {
                    let entries = self.menu_bar_entries(window, cx);
                    let submenu_items = items_at(&entries, open, &self.menu_bar.submenu);
                    let focused = self
                        .menu_bar
                        .focused
                        .and_then(|index| submenu_items.and_then(|items| items.get(index)));
                    if let Some(item @ MenuItem::Submenu(menu)) = focused {
                        if row_usable(item) {
                            if let Some(index) = self.menu_bar.focused {
                                self.menu_bar.submenu.push(index);
                            }
                            self.menu_bar.focused = first_usable_index(&menu.items);
                        }
                    } else if let Some(next) = step_entry_index(&entries, open, true) {
                        self.menu_bar.set_open(&entries, next, true);
                    }
                    cx.notify();
                } else {
                    self.step_top_menu(true, window, cx);
                }
                true
            }
            "down" | "up" => {
                let forward = key == "down";
                if let Some(open) = self.menu_bar.open {
                    let entries = self.menu_bar_entries(window, cx);
                    let items =
                        items_at(&entries, open, &self.menu_bar.submenu).unwrap_or_default();
                    let next = match self.menu_bar.focused {
                        Some(index) => step_usable_index(items, index, forward),
                        None => {
                            if forward {
                                first_usable_index(items)
                            } else {
                                last_usable_index(items)
                            }
                        }
                    };
                    self.menu_bar.focused = next;
                    cx.notify();
                } else {
                    let index = self.menu_bar.focused.unwrap_or(0);
                    self.open_top_menu(index, true, window, cx);
                }
                true
            }
            "home" | "end" => {
                let forward = key == "home";
                if let Some(open) = self.menu_bar.open {
                    let entries = self.menu_bar_entries(window, cx);
                    let items =
                        items_at(&entries, open, &self.menu_bar.submenu).unwrap_or_default();
                    self.menu_bar.focused = if forward {
                        first_usable_index(items)
                    } else {
                        last_usable_index(items)
                    };
                } else {
                    let entries = self.menu_bar_entries(window, cx);
                    let next = if forward {
                        (0..entries.len()).find(|index| top_entry_usable(&entries[*index]))
                    } else {
                        (0..entries.len()).rfind(|index| top_entry_usable(&entries[*index]))
                    };
                    match next {
                        Some(index) => self.menu_bar.focus_top(&entries, index),
                        None => self.menu_bar.clear_focus(),
                    }
                }
                cx.notify();
                true
            }
            "enter" | "space" => {
                if let Some(open) = self.menu_bar.open {
                    let entries = self.menu_bar_entries(window, cx);
                    let items =
                        items_at(&entries, open, &self.menu_bar.submenu).unwrap_or_default();
                    let Some(index) = self.menu_bar.focused else {
                        return true;
                    };
                    match items.get(index) {
                        Some(MenuItem::Action {
                            action,
                            disabled: false,
                            ..
                        }) => {
                            let action = action.boxed_clone();
                            self.activate_menu_action(action, window, cx);
                        }
                        Some(MenuItem::Submenu(menu)) if row_usable(&items[index]) => {
                            self.menu_bar.submenu.push(index);
                            self.menu_bar.focused = first_usable_index(&menu.items);
                            cx.notify();
                        }
                        _ => {}
                    }
                } else {
                    let index = self.menu_bar.focused.unwrap_or(0);
                    self.open_top_menu(index, true, window, cx);
                }
                true
            }
            _ => false,
        }
    }

    /// Reserves the menu bar height in the root column. The bar itself is
    /// painted last and absolutely so its popups are not covered by the main
    /// shell.
    pub(super) fn render_menu_bar_spacer(&self) -> AnyElement {
        if !self.menu_bar_shown() {
            return div().into_any_element();
        }
        div()
            .flex_none()
            .w_full()
            .h(px(MENU_BAR_HEIGHT))
            .into_any_element()
    }

    pub(super) fn render_menu_bar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if !self.menu_bar_shown() {
            return div().into_any_element();
        }
        if !self.menu_bar.is_active()
            && let Some(focused) = window.focused(cx)
            && focused != self.menu_bar_focus
            && focused != self.focus_handle
        {
            self.menu_bar.last_focus = Some(focused);
        }
        let mut entries = self.menu_bar_entries(window, cx);
        let mut valid = self.menu_bar.normalize(&entries);
        // A modal overlay always wins over the menu bar. F10 is gated, but a
        // notification or prompt may still appear while a menu is open.
        if self.menu_bar.is_active() && self.menu_bar_overlay_active() {
            valid = false;
        }
        if !valid {
            self.close_and_restore(window, cx);
            entries = self.menu_bar_entries(window, cx);
            let _ = self.menu_bar.normalize(&entries);
        }

        let anchors = self.menu_bar.anchors.clone();
        let mut items_row = div()
            .on_children_prepainted(move |bounds, _, _| {
                *anchors.borrow_mut() = bounds;
            })
            .id("menu-bar-items")
            .flex()
            .items_center()
            .h_full()
            .gap(px(2.));

        for (index, entry) in entries.iter().enumerate() {
            let id = entry.id;
            let label = entry.menu.name.clone();
            let usable = top_entry_usable(entry);
            let inputs = menu_bar_top_render_inputs(&self.menu_bar, index, usable);
            let top_item = menu_bar_top_item(id, label, usable, inputs.open, inputs.keyboard_focus);
            let item = if usable {
                top_item
                    .element
                    .cursor_pointer()
                    .hover(|row| row.bg(rgb(ui_panel_hover())))
                    // Capture the pre-click focus before the focusable bar can
                    // take it.
                    .capture_any_mouse_down(
                        cx.listener(|this, _, window, cx| this.remember_menu_bar_focus(window, cx)),
                    )
                    .on_mouse_move(cx.listener(move |this, _, window, cx| {
                        this.hover_top_menu(index, window, cx)
                    }))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.toggle_top_menu(index, window, cx)
                    }))
            } else {
                top_item.element
            };
            items_row = items_row.child(item);
        }

        let tail = div().id("menu-bar-tail").flex_1().h_full().min_w_0();
        let tail = if cfg!(target_os = "linux") {
            titlebar_drag_area(tail)
        } else {
            tail
        };

        let overlays = self.render_menu_bar_overlays(&entries, window, cx);
        div()
            .id("menu-bar")
            .debug_selector(|| "menu-bar".to_owned())
            .role(Role::MenuBar)
            .aria_label(tr!("应用菜单", "Application menu"))
            .aria_keyshortcuts("F10")
            .key_context("MenuBar")
            .track_focus(&self.menu_bar_focus)
            .focusable()
            // Painted after the main shell so popups that are ordinary
            // children (and therefore part of the menu bar's a11y subtree)
            // still appear above document content. Ordinary overlays are
            // rendered later and cover the bar.
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .h(px(MENU_BAR_HEIGHT))
            .px(px(6.))
            .flex()
            .items_center()
            .bg(rgb(ui_panel()))
            .border_b_1()
            .border_color(rgb(ui_border()))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if this.handle_menu_bar_key(event, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .child(items_row)
            .child(tail)
            .children(overlays)
            .into_any_element()
    }

    /// Popups are painted as ordinary children of the focused menu-bar node.
    /// The bar is rendered after the main shell (so popups cover document
    /// content) but before ordinary overlays, which are allowed to cover the
    /// bar. Ordinary children also keep the popups inside the menu bar's a11y
    /// subtree, which is required for `aria_active_descendant`.
    fn render_menu_bar_overlays(
        &self,
        entries: &[MenuBarEntry],
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(open) = self.menu_bar.open else {
            return Vec::new();
        };
        let Some(bar_anchor) = self.menu_bar.anchors.borrow().get(open).copied() else {
            return Vec::new();
        };
        let viewport_height = f32::from(window.viewport_size().height);

        let mut elements = Vec::new();
        // The backdrop stops above the bar so the top-level items stay
        // clickable while the popup is open. Menus and modal overlays never
        // coexist (F10 gate + render-time dismissal above).
        elements.push(
            div()
                .id("menu-bar-backdrop")
                .debug_selector(|| "menu-bar-backdrop".to_owned())
                .absolute()
                .top(px(MENU_BAR_HEIGHT))
                .left_0()
                .right_0()
                .h(px((viewport_height - MENU_BAR_HEIGHT).max(0.)))
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.dismiss_menu_bar(window, cx)),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _, window, cx| this.dismiss_menu_bar(window, cx)),
                )
                .into_any_element(),
        );

        let mut prefix = vec![open];
        let Some(mut items) = items_at(entries, open, &[]) else {
            return elements;
        };
        let mut position = point(bar_anchor.left(), bar_anchor.bottom());
        let mut level = 0;
        loop {
            let popup = self.render_menu_popup(entries[open].id, &prefix, items, cx);
            elements.push(
                div()
                    .absolute()
                    .inset_0()
                    .child(
                        anchored()
                            .position(position)
                            .snap_to_window_with_margin(px(6.))
                            .child(popup),
                    )
                    .into_any_element(),
            );

            let Some(next) = self.menu_bar.submenu.get(level).copied() else {
                break;
            };
            let Some(MenuItem::Submenu(menu)) = items.get(next) else {
                break;
            };
            let mut key = prefix.clone();
            key.push(next);
            let Some(bounds) = self.menu_bar.row_bounds.borrow().get(&key).copied() else {
                break;
            };
            position = point(bounds.right(), bounds.top());
            prefix.push(next);
            items = menu.items.as_slice();
            level += 1;
        }
        elements
    }

    fn render_menu_popup(
        &self,
        menu_id: &str,
        prefix: &[usize],
        items: &[MenuItem],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let row_bounds = self.menu_bar.row_bounds.clone();
        let prefix_key = prefix.to_vec();
        let popup_id = if prefix.len() <= 1 {
            format!("menu-popup-{}", menu_id.trim_start_matches("menu-"))
        } else {
            format!(
                "menu-popup-{}-{}",
                menu_id.trim_start_matches("menu-"),
                path_label(&prefix[1..])
            )
        };

        let mut rows = div()
            .on_children_prepainted({
                let row_bounds = row_bounds.clone();
                let prefix = prefix_key.clone();
                move |bounds, _, _| {
                    let mut map = row_bounds.borrow_mut();
                    for (index, bounds) in bounds.into_iter().enumerate() {
                        let mut key = prefix.clone();
                        key.push(index);
                        map.insert(key, bounds);
                    }
                }
            })
            .id(popup_id.clone())
            .debug_selector(move || popup_id.clone())
            .role(Role::Menu)
            .flex()
            .flex_col()
            .w(px(POPUP_WIDTH))
            .py(px(4.))
            .rounded(px(6.))
            .border_1()
            .border_color(rgb(ui_border()))
            .bg(rgb(ui_panel()))
            .shadow_lg()
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    // Clicking a row is not a hover interaction anymore.
                    if this.menu_bar.hover_open {
                        this.menu_bar.hover_open = false;
                        cx.notify();
                    }
                }),
            );

        for (index, item) in items.iter().enumerate() {
            if matches!(item, MenuItem::Separator) {
                let semantics = row_semantics(item, false);
                rows = rows.child(
                    div()
                        .id(SharedString::from(format!(
                            "menu-separator-{}-{index}",
                            path_label(prefix)
                        )))
                        .role(semantics.role)
                        .mx(px(6.))
                        .my(px(4.))
                        .h(px(1.))
                        .bg(rgb(ui_border())),
                );
                continue;
            }

            // All depth/highlight/open-submenu inputs come from the live state
            // through the shared builder, never from literals in this loop.
            let mut row = menu_popup_row_for_state(&self.menu_bar, prefix, item, index).element;

            let hover_prefix = prefix.to_vec();
            row = row.on_mouse_move(cx.listener(move |this, _, window, cx| {
                this.hover_menu_row(&hover_prefix, index, window, cx)
            }));

            match item {
                MenuItem::Action {
                    action,
                    disabled: false,
                    ..
                } => {
                    let action = action.boxed_clone();
                    row = row.on_click(cx.listener(move |this, _, window, cx| {
                        this.activate_menu_action(action.boxed_clone(), window, cx)
                    }));
                }
                MenuItem::Submenu(menu) if !menu.disabled && row_usable(item) => {
                    let click_prefix = prefix.to_vec();
                    row = row.on_click(cx.listener(move |this, _, window, cx| {
                        this.open_submenu(&click_prefix, index, window, cx)
                    }));
                }
                _ => {}
            }

            rows = rows.child(row);
        }
        rows.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::Mode;

    fn entries(rich: bool, sidebar: bool) -> Vec<MenuBarEntry> {
        displayed_menus(
            NativeMenuState {
                has_document: rich,
                markdown_document: rich,
                mode: rich.then_some(Mode::Rich),
                sidebar_visible: sidebar,
                ..Default::default()
            },
            false,
        )
    }

    fn find_action<'a>(items: &'a [MenuItem], action: &dyn gpui::Action) -> Option<&'a MenuItem> {
        for item in items {
            match item {
                MenuItem::Action {
                    action: candidate, ..
                } if candidate.partial_eq(action) => {
                    return Some(item);
                }
                MenuItem::Submenu(menu) => {
                    if let Some(found) = find_action(&menu.items, action) {
                        return Some(found);
                    }
                }
                _ => {}
            }
        }
        None
    }

    #[test]
    fn top_level_menus_keep_the_native_order_and_move_into_overflow_when_narrow() {
        let full = entries(true, true);
        assert_eq!(
            full.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            TOP_LEVEL_IDS
        );
        assert_eq!(full[0].menu.name.as_ref(), tr!("轻墨", "Inkling"));

        let narrow = displayed_menus(NativeMenuState::default(), true);
        assert_eq!(
            narrow.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            ["menu-file", "menu-edit", "menu-view", "menu-overflow"]
        );
        let overflow = &narrow[3].menu.items;
        assert!(matches!(overflow[0], MenuItem::Submenu(_)));
        assert!(matches!(overflow[2], MenuItem::Submenu(_)));
        assert!(matches!(overflow[4], MenuItem::Submenu(_)));
        assert!(matches!(overflow[1], MenuItem::Separator));
    }

    #[test]
    fn navigation_skips_separators_and_disabled_rows() {
        let menus = entries(false, false);
        let view = &menus[5].menu.items;
        // No document: the three modes and the outline are disabled, so the
        // first usable row is Focus Mode.
        let focus = first_usable_index(view).expect("view menu has enabled rows");
        assert!(matches!(&view[focus], MenuItem::Action { .. }));
        let next = step_usable_index(view, focus, true).unwrap();
        assert_ne!(next, focus);
        assert!(row_usable(&view[next]));
        // Down from the last usable row wraps to the first and never lands on a
        // separator or disabled item.
        let last = last_usable_index(view).unwrap();
        let wrapped = step_usable_index(view, last, true).unwrap();
        assert_eq!(wrapped, focus);
    }

    #[test]
    fn row_semantics_expose_menu_roles_and_state() {
        let menus = entries(true, true);
        let view = &menus[5].menu.items;
        let rich = find_action(view, &super::super::RichMode).unwrap();
        let semantics = row_semantics(rich, false);
        assert_eq!(semantics.role, Role::MenuItemRadio);
        // MenuItemRadio reports its checked state through toggled only.
        assert_eq!(semantics.toggled, Some(Toggled::True));

        let sidebar = find_action(view, &super::super::ToggleSidebar).unwrap();
        let semantics = row_semantics(sidebar, false);
        assert_eq!(semantics.role, Role::MenuItemCheckBox);
        assert_eq!(semantics.toggled, Some(Toggled::True));
        assert_eq!(
            semantics.keyshortcuts.as_deref(),
            Some(if cfg!(target_os = "macos") {
                "Meta+Shift+B"
            } else {
                "Control+Shift+B"
            })
        );
        assert!(semantics.display_shortcut.is_some());

        let file = &menus[1].menu.items;
        let save = find_action(file, &super::super::SaveNote).unwrap();
        assert!(!row_semantics(save, false).disabled);
        let empty = displayed_menus(NativeMenuState::default(), false);
        let save = find_action(&empty[1].menu.items, &super::super::SaveNote).unwrap();
        assert!(row_semantics(save, false).disabled);
        assert_eq!(row_semantics(save, false).role, Role::MenuItem);

        let format = &menus[3].menu.items;
        let heading_name = tr!("标题", "Heading");
        let heading = format
            .iter()
            .find(|item| matches!(item, MenuItem::Submenu(menu) if menu.name.as_ref() == heading_name))
            .unwrap();
        let semantics = row_semantics(heading, true);
        assert_eq!(semantics.role, Role::MenuItem);
        assert_eq!(semantics.expanded, Some(true));
    }

    #[test]
    fn separator_semantics_use_the_splitter_role() {
        let semantics = row_semantics(&MenuItem::separator(), false);
        assert_eq!(semantics.role, Role::Splitter);
        assert!(semantics.disabled);
    }

    #[test]
    fn kebab_names_match_action_selectors() {
        assert_eq!(kebab("ToggleSidebar"), "toggle-sidebar");
        assert_eq!(kebab("Heading1"), "heading1");
        assert_eq!(kebab("标题"), "item");
    }

    #[test]
    fn app_menus_top_level_count_matches_the_display_ids() {
        assert_eq!(
            app_menus(NativeMenuState::default()).len(),
            TOP_LEVEL_IDS.len(),
            "displayed_menus zips menus with TOP_LEVEL_IDS; keep them in sync"
        );
    }

    #[test]
    fn top_level_menus_with_only_disabled_rows_cannot_open() {
        let no_document = displayed_menus(NativeMenuState::default(), false);
        assert!(!top_entry_usable(&no_document[3]), "Format");
        assert!(!top_entry_usable(&no_document[4]), "Insert");
        assert!(top_entry_usable(&no_document[0]), "App");
        assert!(top_entry_usable(&no_document[1]), "File");
        assert!(top_entry_usable(&no_document[2]), "Edit");
        assert!(top_entry_usable(&no_document[5]), "View");

        let markdown = entries(true, true);
        assert!(top_entry_usable(&markdown[3]), "Format with a document");
        assert!(top_entry_usable(&markdown[4]), "Insert with a document");

        // A submenu with only disabled children is not usable either, so More
        // cannot open an empty Format/Insert popup.
        let narrow = displayed_menus(NativeMenuState::default(), true);
        let overflow = &narrow[3].menu.items;
        assert!(row_usable(&overflow[0]), "More > Inkling");
        assert!(!row_usable(&overflow[2]), "More > Format");
        assert!(!row_usable(&overflow[4]), "More > Insert");
        let format_semantics = row_semantics(&overflow[2], false);
        assert!(format_semantics.disabled);
        assert!(format_semantics.description.is_some());
    }

    #[test]
    fn width_changes_close_the_menu_when_its_index_moves_or_the_id_disappears() {
        let wide = displayed_menus(NativeMenuState::default(), false);
        let narrow = displayed_menus(NativeMenuState::default(), true);

        // File exists in both layouts but moves from index 1 to 0. Keeping it
        // open at the new index would show a popup without fresh anchors, so
        // the caller must dismiss and restore focus.
        let mut state = MenuBarState::default();
        state.set_open(&wide, 1, true);
        assert!(!state.normalize(&narrow), "index change closes the menu");
        assert_eq!(state.open_id, Some("menu-file"));

        // Format only exists as a top-level entry on wide layouts.
        let mut state = MenuBarState::default();
        state.set_open(&wide, 3, true);
        assert!(!state.normalize(&narrow), "Format must not become More");

        // The overflow menu only exists on narrow layouts.
        let mut state = MenuBarState::default();
        state.set_open(&narrow, 3, true);
        assert!(!state.normalize(&wide), "More must not become Format");
    }

    #[test]
    fn keyboard_focus_remaps_by_stable_id_when_the_narrow_layout_moves_entries() {
        let wide = displayed_menus(NativeMenuState::default(), false);
        let narrow = displayed_menus(NativeMenuState::default(), true);

        // File moves from index 1 to index 0. The bare index would highlight
        // Edit; the stable id keeps the highlight on File.
        let mut state = MenuBarState {
            keyboard: true,
            ..Default::default()
        };
        state.focus_top(&wide, 1);
        assert!(state.normalize(&narrow));
        assert_eq!(state.focused, Some(0));
        assert_eq!(state.focused_id, Some("menu-file"));

        // The App menu disappears in the narrow layout. The stale index must
        // not silently become File, so the highlight is cleared instead.
        state.focus_top(&wide, 0);
        assert!(state.normalize(&narrow));
        assert_eq!(state.focused, None);
        assert_eq!(state.focused_id, None);
    }

    #[test]
    fn disabled_top_level_entries_never_publish_the_active_descendant() {
        let state = MenuBarState {
            keyboard: true,
            focused: Some(3),
            focused_id: Some("menu-format"),
            ..Default::default()
        };
        assert!(menu_bar_top_render_inputs(&state, 3, true).keyboard_focus);
        assert!(!menu_bar_top_render_inputs(&state, 3, false).keyboard_focus);

        let disabled = menu_bar_top_item("menu-format", "Format".into(), false, false, true);
        assert!(
            !disabled.claims_active_descendant,
            "a disabled entry must not publish an active descendant"
        );
    }
}
