//! Native menu snapshot and registration.
//!
//! This module owns the immutable state used to build the native menu and the
//! menu tree itself. Command dispatch remains with the application because it
//! routes into the active document, workspace, and overlays.

use crate::actions::{
    BulletList, CloseNote, ExportHtml, ExportPdf, FindInDocument, FocusSearch, FormatBold,
    FormatCode, FormatItalic, FormatLink, FormatStrike, Heading1, Heading2, Heading3, InsertImage,
    InsertTable, NewNote, NumberedList, OpenCommandPalette, OpenFolder, OpenNote, OpenPreferences,
    OpenRecent, PrintDocument, QuickOpen, QuitApp, Quote, ReadingMode, RedoDocument,
    ReplaceInDocument, RichMode, SaveCopy, SaveNote, SourceMode, TaskList, ToggleFocusMode,
    ToggleOutline, ToggleSidebar, ToggleTypewriterMode, UndoDocument,
};
use crate::editor::Mode;
use gpui::{App, Menu, MenuItem};

/// The application state needed to construct and enable the native menu.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct NativeMenuState {
    pub(super) has_document: bool,
    pub(super) markdown_document: bool,
    pub(super) mode: Option<Mode>,
    pub(super) focus_mode: bool,
    pub(super) typewriter_mode: bool,
    pub(super) sidebar_visible: bool,
    pub(super) outline_open: bool,
    /// The table panel owns keyboard input; document-level edit actions would
    /// bypass its cell editor and corrupt the panel baseline.
    pub(super) table_editor_open: bool,
}

pub(super) fn app_menus(state: NativeMenuState) -> Vec<Menu> {
    let markdown_editable = state.markdown_document && state.mode != Some(Mode::Reading);
    // These actions target the whole document. While the table panel is open
    // its cell editor must be the only writer, so the menu entries are
    // disabled as an app-side fallback to the cell's own action handlers.
    let document_editable = markdown_editable && !state.table_editor_open;
    vec![
        Menu::new(tr!("轻墨", "Inkling")).items([
            MenuItem::action(tr!("设置…", "Settings…"), OpenPreferences),
            MenuItem::separator(),
            MenuItem::action(tr!("退出轻墨", "Quit Inkling"), QuitApp),
        ]),
        Menu::new(tr!("文件", "File")).items([
            MenuItem::action(tr!("新建笔记", "New Note"), NewNote),
            MenuItem::action(tr!("打开文件…", "Open File…"), OpenNote),
            MenuItem::action(tr!("打开文件夹…", "Open Folder…"), OpenFolder),
            MenuItem::action(tr!("快速打开文件…", "Quick Open…"), QuickOpen),
            MenuItem::action(tr!("最近文件…", "Recent Files…"), OpenRecent),
            MenuItem::separator(),
            MenuItem::action(tr!("关闭标签页", "Close Tab"), CloseNote)
                .disabled(!state.has_document),
            MenuItem::action(tr!("保存", "Save"), SaveNote).disabled(!state.has_document),
            MenuItem::action(tr!("另存为…", "Save As…"), SaveCopy).disabled(!state.has_document),
            MenuItem::separator(),
            MenuItem::submenu(Menu::new(tr!("导出", "Export")).items([
                MenuItem::action("HTML…", ExportHtml).disabled(!state.markdown_document),
                MenuItem::action("PDF…", ExportPdf).disabled(!state.markdown_document),
            ]))
            .disabled(!state.markdown_document),
            MenuItem::action(tr!("打印…", "Print…"), PrintDocument)
                .disabled(!state.markdown_document),
        ]),
        Menu::new(tr!("编辑", "Edit")).items([
            MenuItem::action(tr!("撤销", "Undo"), UndoDocument).disabled(
                !state.has_document || state.mode == Some(Mode::Reading) || state.table_editor_open,
            ),
            MenuItem::action(tr!("重做", "Redo"), RedoDocument).disabled(
                !state.has_document || state.mode == Some(Mode::Reading) || state.table_editor_open,
            ),
            MenuItem::separator(),
            MenuItem::action(tr!("查找…", "Find…"), FindInDocument).disabled(!state.has_document),
            MenuItem::action(tr!("查找和替换…", "Find and Replace…"), ReplaceInDocument).disabled(
                !state.has_document || state.mode == Some(Mode::Reading) || state.table_editor_open,
            ),
            MenuItem::action(tr!("在文件中搜索…", "Search in Files…"), FocusSearch),
            MenuItem::separator(),
            MenuItem::action(tr!("命令面板…", "Command Palette…"), OpenCommandPalette),
        ]),
        Menu::new(tr!("格式", "Format")).items([
            MenuItem::action(tr!("粗体", "Bold"), FormatBold).disabled(!document_editable),
            MenuItem::action(tr!("斜体", "Italic"), FormatItalic).disabled(!document_editable),
            MenuItem::action(tr!("删除线", "Strikethrough"), FormatStrike)
                .disabled(!document_editable),
            MenuItem::action(tr!("行内代码", "Inline Code"), FormatCode)
                .disabled(!document_editable),
            MenuItem::action(tr!("链接", "Link"), FormatLink).disabled(!document_editable),
            MenuItem::separator(),
            MenuItem::submenu(
                Menu::new(tr!("标题", "Heading")).items([
                    MenuItem::action(tr!("一级标题", "Heading 1"), Heading1)
                        .disabled(!document_editable),
                    MenuItem::action(tr!("二级标题", "Heading 2"), Heading2)
                        .disabled(!document_editable),
                    MenuItem::action(tr!("三级标题", "Heading 3"), Heading3)
                        .disabled(!document_editable),
                ]),
            )
            .disabled(!document_editable),
            MenuItem::submenu(
                Menu::new(tr!("列表", "List")).items([
                    MenuItem::action(tr!("无序列表", "Bulleted List"), BulletList)
                        .disabled(!document_editable),
                    MenuItem::action(tr!("有序列表", "Numbered List"), NumberedList)
                        .disabled(!document_editable),
                    MenuItem::action(tr!("任务列表", "Task List"), TaskList)
                        .disabled(!document_editable),
                ]),
            )
            .disabled(!document_editable),
            MenuItem::action(tr!("引用", "Blockquote"), Quote).disabled(!document_editable),
        ]),
        Menu::new(tr!("插入", "Insert")).items([
            MenuItem::action(tr!("插入图片…", "Insert Image…"), InsertImage)
                .disabled(!document_editable),
            MenuItem::action(tr!("插入表格", "Insert Table"), InsertTable)
                .disabled(!document_editable),
        ]),
        Menu::new(tr!("视图", "View")).items([
            MenuItem::action(tr!("实时预览", "Live Preview"), RichMode)
                .disabled(!state.markdown_document)
                .checked(state.mode == Some(Mode::Rich)),
            MenuItem::action(tr!("源码", "Source"), SourceMode)
                .disabled(!state.has_document)
                .checked(state.mode == Some(Mode::Source)),
            MenuItem::action(tr!("阅读", "Reading"), ReadingMode)
                .disabled(!state.markdown_document)
                .checked(state.mode == Some(Mode::Reading)),
            MenuItem::separator(),
            MenuItem::action(tr!("文档大纲", "Document Outline"), ToggleOutline)
                .disabled(!state.markdown_document)
                .checked(state.outline_open),
            MenuItem::separator(),
            MenuItem::action(tr!("专注模式", "Focus Mode"), ToggleFocusMode)
                .checked(state.focus_mode),
            MenuItem::action(tr!("打字机模式", "Typewriter Mode"), ToggleTypewriterMode)
                .checked(state.typewriter_mode),
            MenuItem::action(tr!("切换侧边栏", "Toggle Sidebar"), ToggleSidebar)
                .checked(state.sidebar_visible),
        ]),
    ]
}

pub fn set_menus(cx: &App) {
    cx.set_menus(app_menus(NativeMenuState::default()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_menus_keep_primary_actions_without_duplicate_sections() {
        let menus = app_menus(NativeMenuState::default());
        let names: Vec<&str> = menus.iter().map(|menu| menu.name.as_ref()).collect();
        assert_eq!(names, ["轻墨", "文件", "编辑", "格式", "插入", "视图"]);
        let menu = |name: &str| {
            menus
                .iter()
                .find(|menu| menu.name.as_ref() == name)
                .expect("native menu")
        };
        let has_action = |menu: &gpui::Menu, action: &dyn gpui::Action| {
            menu.items.iter().any(|item| match item {
                gpui::MenuItem::Action {
                    action: candidate, ..
                } => candidate.partial_eq(action),
                _ => false,
            })
        };

        let settings_entries = menus
            .iter()
            .flat_map(|menu| menu.items.iter())
            .filter(|item| match item {
                gpui::MenuItem::Action { action, .. } => action.partial_eq(&OpenPreferences),
                _ => false,
            })
            .count();
        assert_eq!(settings_entries, 1, "settings must have one native entry");
        assert!(has_action(menu("轻墨"), &OpenPreferences));
        assert!(has_action(menu("文件"), &OpenFolder));
        assert!(has_action(menu("编辑"), &OpenCommandPalette));
        assert!(has_action(menu("编辑"), &FocusSearch));
        assert!(has_action(menu("视图"), &ToggleFocusMode));
        assert!(has_action(menu("视图"), &ToggleTypewriterMode));
        assert!(has_action(menu("视图"), &ToggleOutline));

        let insert = menu("插入");
        let insert_actions = insert
            .items
            .iter()
            .filter_map(|item| match item {
                gpui::MenuItem::Action { action, .. } => Some(action.as_ref()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(insert_actions.len(), 2);
        assert!(insert_actions[0].partial_eq(&InsertImage));
        assert!(insert_actions[1].partial_eq(&InsertTable));
    }

    #[test]
    fn native_menus_disable_unavailable_actions_and_check_current_mode() {
        let action_state = |menus: &[gpui::Menu], menu_name: &str, action: &dyn gpui::Action| {
            let menu = menus
                .iter()
                .find(|menu| menu.name.as_ref() == menu_name)
                .unwrap();
            menu.items
                .iter()
                .find_map(|item| match item {
                    gpui::MenuItem::Action {
                        action: candidate,
                        checked,
                        disabled,
                        ..
                    } if candidate.partial_eq(action) => Some((*disabled, *checked)),
                    _ => None,
                })
                .expect("menu action")
        };
        let empty = app_menus(NativeMenuState::default());
        assert!(action_state(&empty, "编辑", &FindInDocument).0);
        assert!(action_state(&empty, "视图", &SourceMode).0);

        let rich = app_menus(NativeMenuState {
            has_document: true,
            markdown_document: true,
            mode: Some(Mode::Rich),
            sidebar_visible: true,
            ..Default::default()
        });
        assert_eq!(action_state(&rich, "视图", &RichMode), (false, true));
        assert_eq!(action_state(&rich, "视图", &SourceMode), (false, false));
        assert!(!action_state(&rich, "格式", &FormatBold).0);

        let reading = app_menus(NativeMenuState {
            has_document: true,
            markdown_document: true,
            mode: Some(Mode::Reading),
            ..Default::default()
        });
        assert_eq!(action_state(&reading, "视图", &ReadingMode), (false, true));
        assert!(action_state(&reading, "编辑", &ReplaceInDocument).0);
        assert!(action_state(&reading, "格式", &FormatBold).0);

        let plain_text = app_menus(NativeMenuState {
            has_document: true,
            mode: Some(Mode::Source),
            ..Default::default()
        });
        assert_eq!(
            action_state(&plain_text, "视图", &SourceMode),
            (false, true)
        );
        assert!(action_state(&plain_text, "视图", &RichMode).0);
        assert!(action_state(&plain_text, "插入", &InsertImage).0);
    }

    #[test]
    fn native_menus_disable_document_edits_while_the_table_panel_is_open() {
        fn find_action_state(items: &[gpui::MenuItem], action: &dyn gpui::Action) -> Option<bool> {
            for item in items {
                match item {
                    gpui::MenuItem::Action {
                        action: candidate,
                        disabled,
                        ..
                    } if candidate.partial_eq(action) => return Some(*disabled),
                    gpui::MenuItem::Submenu(menu) => {
                        if let Some(disabled) = find_action_state(&menu.items, action) {
                            return Some(disabled);
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        let action_state = |menus: &[gpui::Menu], menu_name: &str, action: &dyn gpui::Action| {
            let menu = menus
                .iter()
                .find(|menu| menu.name.as_ref() == menu_name)
                .unwrap();
            find_action_state(&menu.items, action).expect("menu action")
        };
        let table_open = app_menus(NativeMenuState {
            has_document: true,
            markdown_document: true,
            mode: Some(Mode::Rich),
            table_editor_open: true,
            ..Default::default()
        });
        for (name, action) in [
            ("Bold", &FormatBold as &dyn gpui::Action),
            ("Italic", &FormatItalic as &dyn gpui::Action),
            ("Strike", &FormatStrike as &dyn gpui::Action),
            ("Code", &FormatCode as &dyn gpui::Action),
            ("Link", &FormatLink as &dyn gpui::Action),
            ("Heading1", &Heading1 as &dyn gpui::Action),
            ("Quote", &Quote as &dyn gpui::Action),
            ("BulletList", &BulletList as &dyn gpui::Action),
        ] {
            assert!(
                action_state(&table_open, "格式", action),
                "{name} must be disabled while the table panel is open"
            );
        }
        assert!(action_state(&table_open, "编辑", &UndoDocument));
        assert!(action_state(&table_open, "编辑", &RedoDocument));
        assert!(
            action_state(&table_open, "编辑", &ReplaceInDocument),
            "Replace must be disabled while the table panel is open"
        );
        assert!(action_state(&table_open, "插入", &InsertTable));
        assert!(
            action_state(&table_open, "插入", &InsertImage),
            "image commands must be disabled while the table panel owns input"
        );
    }
}
