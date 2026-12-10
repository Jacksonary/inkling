//! Command metadata shared by the command palette.

/// Where the current document exposes a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CommandGroup {
    Application,
    File,
    Edit,
    Format,
    Insert,
    View,
    Workspace,
    Theme,
}

impl CommandGroup {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Application => tr!("应用", "Application"),
            Self::File => tr!("文件", "File"),
            Self::Edit => tr!("编辑", "Edit"),
            Self::Format => tr!("格式", "Format"),
            Self::Insert => tr!("插入", "Insert"),
            Self::View => tr!("视图", "View"),
            Self::Workspace => tr!("工作区", "Workspace"),
            Self::Theme => tr!("外观", "Appearance"),
        }
    }
}

/// The application state needed to decide whether a command is meaningful.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CommandContext {
    pub(super) markdown: bool,
    pub(super) in_table: bool,
    pub(super) in_workspace: bool,
    multiple_tabs: bool,
}

impl CommandContext {
    pub(super) const fn new(markdown: bool, in_table: bool, in_workspace: bool) -> Self {
        Self {
            markdown,
            in_table,
            in_workspace,
            multiple_tabs: false,
        }
    }

    pub(super) fn with_multiple_tabs(mut self, multiple_tabs: bool) -> Self {
        self.multiple_tabs = multiple_tabs;
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Availability {
    Always,
    Markdown,
    Table,
    Workspace,
    MultipleTabs,
}

impl Availability {
    fn accepts(self, context: CommandContext) -> bool {
        match self {
            Self::Always => true,
            Self::Markdown => context.markdown,
            Self::Table => context.markdown && context.in_table,
            Self::Workspace => context.in_workspace,
            Self::MultipleTabs => context.multiple_tabs,
        }
    }
}

/// A key binding stores the GPUI binding strings rather than a second,
/// hand-maintained display string. This keeps the palette label and the action
/// handler tied to the same keys.
#[derive(Clone, Copy, Debug)]
struct Shortcut {
    mac: Option<&'static str>,
    other: Option<&'static str>,
    mac_alternate: Option<&'static str>,
    other_alternate: Option<&'static str>,
}

impl Shortcut {
    const fn new(mac: &'static str, other: &'static str) -> Self {
        Self {
            mac: Some(mac),
            other: Some(other),
            mac_alternate: None,
            other_alternate: None,
        }
    }

    const fn with_alternate(
        mac: &'static str,
        other: &'static str,
        mac_alternate: &'static str,
        other_alternate: &'static str,
    ) -> Self {
        Self {
            mac: Some(mac),
            other: Some(other),
            mac_alternate: Some(mac_alternate),
            other_alternate: Some(other_alternate),
        }
    }

    const fn none() -> Self {
        Self {
            mac: None,
            other: None,
            mac_alternate: None,
            other_alternate: None,
        }
    }

    fn binding(self) -> Option<&'static str> {
        if cfg!(target_os = "macos") {
            self.mac
        } else {
            self.other
        }
    }

    fn alternate_binding(self) -> Option<&'static str> {
        if cfg!(target_os = "macos") {
            self.mac_alternate
        } else {
            self.other_alternate
        }
    }

    fn display(self) -> String {
        let Some(binding) = self.binding() else {
            return String::new();
        };
        let mac = cfg!(target_os = "macos");
        let mut displays = vec![display_binding(binding, mac)];
        if let Some(alternate) = self.alternate_binding() {
            displays.push(display_binding(alternate, mac));
        }
        displays.join(" / ")
    }
}

fn display_binding(binding: &str, mac: bool) -> String {
    let mut rest = binding;
    let mut command = false;
    let mut control = false;
    let mut shift = false;
    let mut alt = false;

    while let Some(next) = rest.strip_prefix("cmd-") {
        command = true;
        rest = next;
    }
    while let Some(next) = rest.strip_prefix("ctrl-") {
        control = true;
        rest = next;
    }
    while let Some(next) = rest.strip_prefix("shift-") {
        shift = true;
        rest = next;
    }
    while let Some(next) = rest.strip_prefix("alt-") {
        alt = true;
        rest = next;
    }

    let mut display = String::new();
    if mac {
        if control {
            display.push('⌃');
        }
        if alt {
            display.push('⌥');
        }
        if shift {
            display.push('⇧');
        }
        if command {
            display.push('⌘');
        }
        display.push_str(&display_key(rest, true));
    } else {
        let mut modifiers = Vec::with_capacity(4);
        if control {
            modifiers.push("Ctrl");
        }
        if alt {
            modifiers.push("Alt");
        }
        if shift {
            modifiers.push("Shift");
        }
        if command {
            modifiers.push("Ctrl");
        }
        if !modifiers.is_empty() {
            display.push_str(&modifiers.join("+"));
            display.push('+');
        }
        display.push_str(&display_key(rest, false));
    }
    display
}

fn display_key(key: &str, mac: bool) -> String {
    match key {
        "enter" if mac => "↩".to_owned(),
        "enter" => "Enter".to_owned(),
        "pageup" => "PageUp".to_owned(),
        "pagedown" => "PageDown".to_owned(),
        "backspace" => "Backspace".to_owned(),
        "delete" => "Delete".to_owned(),
        "escape" => "Esc".to_owned(),
        "tab" => "Tab".to_owned(),
        "minus" => "−".to_owned(),
        "-" if mac => "−".to_owned(),
        "]" | "[" | "," | "." | "=" => key.to_owned(),
        _ if key.len() == 1 && key.as_bytes()[0].is_ascii_alphabetic() => key.to_ascii_uppercase(),
        _ => key.to_owned(),
    }
}

/// Convert a GPUI binding (`ctrl-shift-b`, `cmd-alt-enter`) into the ARIA
/// `keyshortcuts` syntax (`Control+Shift+B`, `Meta+Alt+Enter`).
fn aria_binding(binding: &str) -> String {
    let mut rest = binding;
    let mut control = false;
    let mut alt = false;
    let mut shift = false;
    let mut meta = false;

    loop {
        if let Some(next) = rest.strip_prefix("ctrl-") {
            control = true;
            rest = next;
        } else if let Some(next) = rest.strip_prefix("cmd-") {
            meta = true;
            rest = next;
        } else if let Some(next) = rest.strip_prefix("alt-") {
            alt = true;
            rest = next;
        } else if let Some(next) = rest.strip_prefix("shift-") {
            shift = true;
            rest = next;
        } else {
            break;
        }
    }

    let key = match rest {
        "enter" => "Enter".to_owned(),
        "space" => "Space".to_owned(),
        "escape" => "Escape".to_owned(),
        "tab" => "Tab".to_owned(),
        "backspace" => "Backspace".to_owned(),
        "delete" => "Delete".to_owned(),
        "pageup" => "PageUp".to_owned(),
        "pagedown" => "PageDown".to_owned(),
        "minus" | "-" => "-".to_owned(),
        _ if rest.len() == 1 && rest.as_bytes()[0].is_ascii_alphabetic() => {
            rest.to_ascii_uppercase()
        }
        _ => rest.to_owned(),
    };
    format!("{}{key}", modifier_prefix(control, alt, shift, meta))
}

fn modifier_prefix(control: bool, alt: bool, shift: bool, meta: bool) -> String {
    let mut prefix = String::new();
    if control {
        prefix.push_str("Control+");
    }
    if alt {
        prefix.push_str("Alt+");
    }
    if meta {
        prefix.push_str("Meta+");
    }
    if shift {
        prefix.push_str("Shift+");
    }
    prefix
}

struct CommandSpec {
    command: Command,
    label: fn() -> &'static str,
    group: CommandGroup,
    shortcut: Shortcut,
    availability: Availability,
}

macro_rules! define_commands {
    ($(
        $command:ident {
            label: $label:expr,
            group: $group:ident,
            shortcut: $shortcut:expr,
            availability: $availability:ident $(,)?
        }
    ),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(super) enum Command {
            $($command),+
        }

        impl Command {
            pub(super) const ALL: &'static [Self] = &[$(Self::$command),+];

            const SPECS: &'static [CommandSpec] = &[
                $(CommandSpec {
                    command: Self::$command,
                    label: $label,
                    group: CommandGroup::$group,
                    shortcut: $shortcut,
                    availability: Availability::$availability,
                }),+
            ];
        }
    };
}

define_commands! {
    NewNote {
        label: || tr!("新建笔记", "New Note"),
        group: File,
        shortcut: Shortcut::new("cmd-n", "ctrl-n"),
        availability: Always,
    },
    NewFileInWorkspace {
        label: || tr!("在工作区新建文件…", "New File in Workspace…"),
        group: File,
        shortcut: Shortcut::none(),
        availability: Workspace,
    },
    NewFolder {
        label: || tr!("在工作区新建文件夹…", "New Folder in Workspace…"),
        group: File,
        shortcut: Shortcut::none(),
        availability: Workspace,
    },
    OpenFile {
        label: || tr!("打开文件…", "Open File…"),
        group: File,
        shortcut: Shortcut::new("cmd-o", "ctrl-o"),
        availability: Always,
    },
    OpenFolder {
        label: || tr!("打开文件夹…", "Open Folder…"),
        group: File,
        shortcut: Shortcut::new("cmd-shift-o", "ctrl-shift-o"),
        availability: Always,
    },
    Save {
        label: || tr!("保存", "Save"),
        group: File,
        shortcut: Shortcut::new("cmd-s", "ctrl-s"),
        availability: Always,
    },
    SaveAs {
        label: || tr!("另存为…", "Save As…"),
        group: File,
        shortcut: Shortcut::new("cmd-shift-s", "ctrl-shift-s"),
        availability: Always,
    },
    CloseTab {
        label: || tr!("关闭标签页", "Close Tab"),
        group: File,
        shortcut: Shortcut::new("cmd-w", "ctrl-w"),
        availability: Always,
    },
    QuitApp {
        label: || tr!("退出轻墨", "Quit Inkling"),
        group: Application,
        shortcut: Shortcut::new("cmd-q", "ctrl-q"),
        availability: Always,
    },
    NextTab {
        label: || tr!("下一个标签页", "Next Tab"),
        group: File,
        shortcut: Shortcut::with_alternate("ctrl-tab", "ctrl-tab", "cmd-shift-]", "ctrl-pagedown"),
        availability: MultipleTabs,
    },
    PreviousTab {
        label: || tr!("上一个标签页", "Previous Tab"),
        group: File,
        shortcut: Shortcut::with_alternate("ctrl-shift-tab", "ctrl-shift-tab", "cmd-shift-[", "ctrl-pageup"),
        availability: MultipleTabs,
    },
    OpenPalette {
        label: || tr!("命令面板", "Command Palette"),
        group: Edit,
        shortcut: Shortcut::new("cmd-shift-p", "ctrl-shift-p"),
        availability: Always,
    },
    QuickOpen {
        label: || tr!("快速打开文件…", "Quick Open…"),
        group: Edit,
        shortcut: Shortcut::new("cmd-p", "ctrl-p"),
        availability: Always,
    },
    OpenRecent {
        label: || tr!("最近文件…", "Recent Files…"),
        group: Edit,
        shortcut: Shortcut::new("cmd-alt-o", "ctrl-alt-o"),
        availability: Always,
    },
    FollowLink {
        label: || tr!("打开光标处的链接", "Open Link at Cursor"),
        group: Edit,
        shortcut: Shortcut::new("cmd-alt-enter", "ctrl-alt-enter"),
        availability: Markdown,
    },
    Undo {
        label: || tr!("撤销", "Undo"),
        group: Edit,
        shortcut: Shortcut::new("cmd-z", "ctrl-z"),
        availability: Always,
    },
    Redo {
        label: || tr!("重做", "Redo"),
        group: Edit,
        shortcut: Shortcut::new("cmd-shift-z", "ctrl-shift-z"),
        availability: Always,
    },
    Find {
        label: || tr!("在文档中查找", "Find"),
        group: Edit,
        shortcut: Shortcut::new("cmd-f", "ctrl-f"),
        availability: Always,
    },
    SearchFiles {
        label: || tr!("在文件中搜索…", "Search in Files…"),
        group: Edit,
        shortcut: Shortcut::new("cmd-shift-g", "ctrl-shift-g"),
        availability: Always,
    },
    Replace {
        label: || tr!("查找和替换…", "Find and Replace…"),
        group: Edit,
        shortcut: Shortcut::new("cmd-alt-f", "ctrl-alt-f"),
        availability: Always,
    },
    ExportHtml {
        label: || tr!("导出 HTML…", "Export as HTML…"),
        group: File,
        shortcut: Shortcut::new("cmd-shift-e", "ctrl-shift-e"),
        availability: Markdown,
    },
    ExportPdf {
        label: || tr!("导出 PDF…", "Export as PDF…"),
        group: File,
        shortcut: Shortcut::none(),
        availability: Markdown,
    },
    Print {
        label: || tr!("打印…", "Print…"),
        group: File,
        shortcut: Shortcut::new("cmd-alt-p", "ctrl-alt-p"),
        availability: Markdown,
    },
    Bold {
        label: || tr!("粗体", "Bold"),
        group: Format,
        shortcut: Shortcut::new("cmd-b", "ctrl-b"),
        availability: Markdown,
    },
    Italic {
        label: || tr!("斜体", "Italic"),
        group: Format,
        shortcut: Shortcut::new("cmd-i", "ctrl-i"),
        availability: Markdown,
    },
    Strikethrough {
        label: || tr!("删除线", "Strikethrough"),
        group: Format,
        shortcut: Shortcut::none(),
        availability: Markdown,
    },
    InlineCode {
        label: || tr!("行内代码", "Inline Code"),
        group: Format,
        shortcut: Shortcut::new("cmd-e", "ctrl-e"),
        availability: Markdown,
    },
    Link {
        label: || tr!("链接", "Link"),
        group: Format,
        shortcut: Shortcut::new("cmd-k", "ctrl-k"),
        availability: Markdown,
    },
    Heading1 {
        label: || tr!("一级标题", "Heading 1"),
        group: Format,
        shortcut: Shortcut::none(),
        availability: Markdown,
    },
    Heading2 {
        label: || tr!("二级标题", "Heading 2"),
        group: Format,
        shortcut: Shortcut::none(),
        availability: Markdown,
    },
    Heading3 {
        label: || tr!("三级标题", "Heading 3"),
        group: Format,
        shortcut: Shortcut::none(),
        availability: Markdown,
    },
    Quote {
        label: || tr!("引用", "Blockquote"),
        group: Format,
        shortcut: Shortcut::none(),
        availability: Markdown,
    },
    BulletList {
        label: || tr!("无序列表", "Bulleted List"),
        group: Format,
        shortcut: Shortcut::none(),
        availability: Markdown,
    },
    NumberedList {
        label: || tr!("有序列表", "Numbered List"),
        group: Format,
        shortcut: Shortcut::none(),
        availability: Markdown,
    },
    TaskList {
        label: || tr!("任务列表", "Task List"),
        group: Format,
        shortcut: Shortcut::none(),
        availability: Markdown,
    },
    InsertTable {
        label: || tr!("插入表格", "Insert Table"),
        group: Insert,
        shortcut: Shortcut::new("cmd-alt-t", "ctrl-alt-t"),
        availability: Markdown,
    },
    EditTable {
        label: || tr!("编辑当前表格…", "Edit Table…"),
        group: Insert,
        shortcut: Shortcut::none(),
        availability: Table,
    },
    TableInsertRow {
        label: || tr!("在表格下方插入行", "Insert Row Below in Table"),
        group: Insert,
        shortcut: Shortcut::none(),
        availability: Table,
    },
    TableDeleteRow {
        label: || tr!("删除当前表格行", "Delete Current Table Row"),
        group: Insert,
        shortcut: Shortcut::none(),
        availability: Table,
    },
    TableInsertColumn {
        label: || tr!("在表格右侧插入列", "Insert Column Right in Table"),
        group: Insert,
        shortcut: Shortcut::none(),
        availability: Table,
    },
    TableDeleteColumn {
        label: || tr!("删除当前表格列", "Delete Current Table Column"),
        group: Insert,
        shortcut: Shortcut::none(),
        availability: Table,
    },
    TableAlignLeft {
        label: || tr!("当前表格列左对齐", "Align Current Table Column Left"),
        group: Insert,
        shortcut: Shortcut::none(),
        availability: Table,
    },
    TableAlignCenter {
        label: || tr!("当前表格列居中", "Align Current Table Column Center"),
        group: Insert,
        shortcut: Shortcut::none(),
        availability: Table,
    },
    TableAlignRight {
        label: || tr!("当前表格列右对齐", "Align Current Table Column Right"),
        group: Insert,
        shortcut: Shortcut::none(),
        availability: Table,
    },
    InsertImage {
        label: || tr!("插入图片…", "Insert Image…"),
        group: Insert,
        shortcut: Shortcut::new("cmd-shift-i", "ctrl-shift-i"),
        availability: Markdown,
    },
    PasteImage {
        label: || tr!("粘贴剪贴板图片", "Paste Image"),
        group: Insert,
        shortcut: Shortcut::new("cmd-shift-v", "ctrl-shift-v"),
        availability: Markdown,
    },
    EditImage {
        label: || tr!("图片属性…", "Image Properties…"),
        group: Insert,
        shortcut: Shortcut::new("cmd-alt-a", "ctrl-alt-a"),
        availability: Markdown,
    },
    ToggleHeadingFold {
        label: || tr!("折叠/展开当前标题", "Toggle Heading Fold"),
        group: Format,
        shortcut: Shortcut::new("cmd-alt-[", "ctrl-alt-["),
        availability: Markdown,
    },
    FoldAllHeadings {
        label: || tr!("折叠全部标题", "Fold All Headings"),
        group: Format,
        shortcut: Shortcut::none(),
        availability: Markdown,
    },
    UnfoldAllHeadings {
        label: || tr!("展开全部标题", "Unfold All Headings"),
        group: Format,
        shortcut: Shortcut::none(),
        availability: Markdown,
    },
    RenameCurrent {
        label: || tr!("重命名当前文件…", "Rename Current File…"),
        group: Workspace,
        shortcut: Shortcut::none(),
        availability: Workspace,
    },
    MoveCurrent {
        label: || tr!("移动当前文件…", "Move Current File…"),
        group: Workspace,
        shortcut: Shortcut::none(),
        availability: Workspace,
    },
    TrashCurrent {
        label: || crate::workspace::recycle_action_label(),
        group: Workspace,
        shortcut: Shortcut::none(),
        availability: Workspace,
    },
    ThemeSystem {
        label: || tr!("外观：跟随系统", "Appearance: System"),
        group: Theme,
        shortcut: Shortcut::none(),
        availability: Always,
    },
    ThemeLight {
        label: || tr!("外观：浅色", "Appearance: Light"),
        group: Theme,
        shortcut: Shortcut::none(),
        availability: Always,
    },
    ThemeDark {
        label: || tr!("外观：深色", "Appearance: Dark"),
        group: Theme,
        shortcut: Shortcut::none(),
        availability: Always,
    },
    ToggleFocus {
        label: || tr!("专注模式", "Focus Mode"),
        group: View,
        shortcut: Shortcut::new("cmd-shift-f", "ctrl-shift-f"),
        availability: Always,
    },
    ToggleTypewriter {
        label: || tr!("打字机模式", "Typewriter Mode"),
        group: View,
        shortcut: Shortcut::new("cmd-ctrl-t", "ctrl-shift-t"),
        availability: Always,
    },
    ToggleOutline {
        label: || tr!("切换文档大纲", "Toggle Document Outline"),
        group: View,
        shortcut: Shortcut::new("cmd-alt-l", "ctrl-alt-l"),
        availability: Markdown,
    },
    ToggleSource {
        label: || tr!("切换源码模式", "Toggle Source Mode"),
        group: View,
        shortcut: Shortcut::new("cmd-shift-m", "ctrl-shift-m"),
        availability: Markdown,
    },
    ToggleBookmark {
        label: || tr!("切换当前行书签", "Toggle Bookmark on Current Line"),
        group: Workspace,
        shortcut: Shortcut::new("cmd-alt-b", "ctrl-alt-b"),
        availability: Always,
    },
    NextBookmark {
        label: || tr!("下一个书签", "Next Bookmark"),
        group: Workspace,
        shortcut: Shortcut::new("cmd-]", "ctrl-]"),
        availability: Always,
    },
    PreviousBookmark {
        label: || tr!("上一个书签", "Previous Bookmark"),
        group: Workspace,
        shortcut: Shortcut::new("cmd-[", "ctrl-["),
        availability: Always,
    },
    ToggleSidebar {
        label: || tr!("切换侧边栏", "Toggle Sidebar"),
        group: View,
        shortcut: Shortcut::new("cmd-shift-b", "ctrl-shift-b"),
        availability: Always,
    },
    RefreshWorkspace {
        label: || tr!("刷新工作区", "Refresh Workspace"),
        group: Workspace,
        shortcut: Shortcut::new("cmd-shift-r", "ctrl-shift-r"),
        availability: Workspace,
    },
    SourceMode {
        label: || tr!("源码", "Source"),
        group: View,
        shortcut: Shortcut::new("cmd-2", "ctrl-2"),
        availability: Always,
    },
    RichMode {
        label: || tr!("实时预览", "Live Preview"),
        group: View,
        shortcut: Shortcut::new("cmd-1", "ctrl-1"),
        availability: Markdown,
    },
    ReadingMode {
        label: || tr!("阅读", "Reading"),
        group: View,
        shortcut: Shortcut::new("cmd-3", "ctrl-3"),
        availability: Markdown,
    },
    Preferences {
        label: || tr!("设置…", "Settings…"),
        group: Application,
        shortcut: Shortcut::new("cmd-,", "ctrl-,"),
        availability: Always,
    },
    FontCycle {
        label: || tr!("切换正文字体", "Cycle Body Font"),
        group: Theme,
        shortcut: Shortcut::none(),
        availability: Always,
    },
    FontLarger {
        label: || tr!("放大正文字号", "Increase Font Size"),
        group: Theme,
        shortcut: Shortcut::new("cmd-=", "ctrl-="),
        availability: Always,
    },
    FontSmaller {
        label: || tr!("缩小正文字号", "Decrease Font Size"),
        group: Theme,
        shortcut: Shortcut::new("cmd--", "ctrl--"),
        availability: Always,
    },
    WidthWider {
        label: || tr!("增加正文宽度", "Increase Content Width"),
        group: Theme,
        shortcut: Shortcut::none(),
        availability: Always,
    },
    WidthNarrower {
        label: || tr!("减小正文宽度", "Decrease Content Width"),
        group: Theme,
        shortcut: Shortcut::none(),
        availability: Always,
    },
}

impl Command {
    /// Resolve a menu action back to its palette metadata entry. The self-drawn
    /// Windows/Linux menu uses this for shortcut labels and accessibility
    /// metadata so it does not need a second command table.
    pub(super) fn for_action(action: &dyn gpui::Action) -> Option<Self> {
        macro_rules! map_actions {
            ($($command:ident => $action:ident),+ $(,)?) => {
                $(
                    if action.partial_eq(&crate::actions::$action) {
                        return Some(Self::$command);
                    }
                )+
            };
        }
        map_actions! {
            NewNote => NewNote,
            OpenFile => OpenNote,
            OpenFolder => OpenFolder,
            QuickOpen => QuickOpen,
            OpenRecent => OpenRecent,
            Save => SaveNote,
            SaveAs => SaveCopy,
            CloseTab => CloseNote,
            QuitApp => QuitApp,
            ExportHtml => ExportHtml,
            ExportPdf => ExportPdf,
            Print => PrintDocument,
            Undo => UndoDocument,
            Redo => RedoDocument,
            OpenPalette => OpenCommandPalette,
            Find => FindInDocument,
            Replace => ReplaceInDocument,
            SearchFiles => FocusSearch,
            Bold => FormatBold,
            Italic => FormatItalic,
            Strikethrough => FormatStrike,
            InlineCode => FormatCode,
            Link => FormatLink,
            Heading1 => Heading1,
            Heading2 => Heading2,
            Heading3 => Heading3,
            Quote => Quote,
            BulletList => BulletList,
            NumberedList => NumberedList,
            TaskList => TaskList,
            InsertTable => InsertTable,
            InsertImage => InsertImage,
            RichMode => RichMode,
            SourceMode => SourceMode,
            ReadingMode => ReadingMode,
            ToggleOutline => ToggleOutline,
            ToggleFocus => ToggleFocusMode,
            ToggleTypewriter => ToggleTypewriterMode,
            ToggleSidebar => ToggleSidebar,
            Preferences => OpenPreferences,
        }
        None
    }

    fn spec(self) -> &'static CommandSpec {
        Self::SPECS
            .iter()
            .find(|spec| spec.command == self)
            .expect("every command has one metadata record")
    }

    pub(super) fn label(self) -> &'static str {
        (self.spec().label)()
    }

    pub(super) fn shortcut(self) -> String {
        self.spec().shortcut.display()
    }

    /// ARIA `keyshortcuts` form. Unlike the display label this is normalized
    /// (`Control+Shift+B`) and alternates are space-separated.
    pub(super) fn aria_shortcut(self) -> String {
        let shortcut = self.spec().shortcut;
        let mut bindings = Vec::new();
        if let Some(binding) = shortcut.binding() {
            bindings.push(aria_binding(binding));
        }
        if let Some(binding) = shortcut.alternate_binding() {
            bindings.push(aria_binding(binding));
        }
        bindings.join(" ")
    }

    pub(super) fn key_binding(
        self,
        action: impl gpui::Action,
        context: Option<&str>,
    ) -> gpui::KeyBinding {
        gpui::KeyBinding::new(
            self.spec()
                .shortcut
                .binding()
                .expect("command has a shortcut"),
            action,
            context,
        )
    }

    pub(super) fn alternate_key_binding(
        self,
        action: impl gpui::Action,
        context: Option<&str>,
    ) -> Option<gpui::KeyBinding> {
        self.spec()
            .shortcut
            .alternate_binding()
            .map(|binding| gpui::KeyBinding::new(binding, action, context))
    }

    pub(super) fn group(self) -> CommandGroup {
        self.spec().group
    }

    pub(super) fn is_enabled(self, context: CommandContext) -> bool {
        self.spec().availability.accepts(context)
    }

    pub(super) fn matches(self, query: &str) -> bool {
        let query = query.trim().to_lowercase();
        query.is_empty()
            || self.label().to_lowercase().contains(&query)
            || self.group().label().to_lowercase().contains(&query)
            || self.shortcut().to_lowercase().contains(&query)
    }
}

pub(super) fn filtered_for_context(query: &str, context: CommandContext) -> Vec<Command> {
    Command::ALL
        .iter()
        .copied()
        .filter(|command| command.is_enabled(context) && command.matches(query))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_command_has_one_metadata_record() {
        assert_eq!(Command::ALL.len(), Command::SPECS.len());
        for command in Command::ALL {
            let records = Command::SPECS
                .iter()
                .filter(|spec| spec.command == *command)
                .count();
            assert_eq!(records, 1, "{command:?}");
        }
    }

    #[test]
    fn every_menu_action_has_command_metadata() {
        use super::super::menus::{NativeMenuState, app_menus};
        use gpui::MenuItem;

        fn walk(items: &[MenuItem], missing: &mut Vec<&'static str>, allowlist: &[&'static str]) {
            for item in items {
                match item {
                    MenuItem::Action { action, .. } => {
                        if Command::for_action(action.as_ref()).is_none()
                            && !allowlist.contains(&action.name())
                        {
                            missing.push(action.name());
                        }
                    }
                    MenuItem::Submenu(menu) => walk(&menu.items, missing, allowlist),
                    _ => {}
                }
            }
        }

        let mut missing = Vec::new();
        // Menu-only actions that intentionally have no palette metadata would
        // be listed here. The current menu is fully covered.
        for menu in app_menus(NativeMenuState::default()) {
            walk(&menu.items, &mut missing, &[]);
        }
        assert!(missing.is_empty(), "unmapped menu actions: {missing:?}");
    }

    #[test]
    fn menu_actions_map_to_the_same_command_metadata() {
        assert_eq!(
            Command::for_action(&crate::actions::ToggleSidebar),
            Some(Command::ToggleSidebar)
        );
        assert_eq!(
            Command::for_action(&crate::actions::SaveNote),
            Some(Command::Save)
        );
        assert_eq!(
            Command::for_action(&crate::actions::OpenNote),
            Some(Command::OpenFile)
        );
        assert_eq!(
            Command::for_action(&crate::actions::UndoDocument),
            Some(Command::Undo)
        );
        assert_eq!(
            Command::for_action(&super::super::OpenPreferences),
            Some(Command::Preferences)
        );
    }

    #[test]
    fn aria_shortcuts_use_canonical_keyshortcut_tokens() {
        assert_eq!(
            Command::Bold.aria_shortcut(),
            if cfg!(target_os = "macos") {
                "Meta+B"
            } else {
                "Control+B"
            }
        );
        assert_eq!(
            Command::ToggleSidebar.aria_shortcut(),
            if cfg!(target_os = "macos") {
                "Meta+Shift+B"
            } else {
                "Control+Shift+B"
            }
        );
        assert_eq!(
            Command::NextTab.aria_shortcut(),
            if cfg!(target_os = "macos") {
                "Control+Tab Meta+Shift+]"
            } else {
                "Control+Tab Control+PageDown"
            }
        );
        assert_eq!(Command::Strikethrough.aria_shortcut(), "");
    }

    #[test]
    fn command_labels_follow_the_ui_language() {
        crate::i18n::with_lang(crate::i18n::Lang::ZhHans, || {
            assert_eq!(Command::NewNote.label(), "新建笔记");
            assert_eq!(Command::ToggleSidebar.label(), "切换侧边栏");
            assert_eq!(Command::ToggleOutline.label(), "切换文档大纲");
            assert_eq!(Command::SearchFiles.label(), "在文件中搜索…");
        });
        crate::i18n::with_lang(crate::i18n::Lang::En, || {
            assert_eq!(Command::NewNote.label(), "New Note");
            assert_eq!(Command::ToggleSidebar.label(), "Toggle Sidebar");
            assert_eq!(Command::TableInsertRow.label(), "Insert Row Below in Table");
            assert_eq!(CommandGroup::File.label(), "File");
            assert_eq!(Command::QuitApp.label(), "Quit Inkling");
        });
    }

    #[test]
    fn alternate_shortcuts_are_listed_and_bookmark_avoids_duplicate_key() {
        assert!(Command::NextTab.shortcut().contains(" / "));
        assert!(Command::PreviousTab.shortcut().contains(" / "));
        let bookmark = Command::ToggleBookmark.shortcut();
        assert!(bookmark.contains(if cfg!(target_os = "macos") {
            "⌥"
        } else {
            "Alt"
        }));
        assert!(!bookmark.ends_with('D'));
    }

    #[test]
    fn newly_discoverable_actions_are_in_the_palette() {
        let markdown = CommandContext::new(true, false, false);
        assert!(filtered_for_context("文档大纲", markdown).contains(&Command::ToggleOutline));
        assert!(filtered_for_context("在文件中搜索", markdown).contains(&Command::SearchFiles));
        assert!(filtered_for_context("退出", markdown).contains(&Command::QuitApp));
        assert!(filtered_for_context("源码", markdown).contains(&Command::ToggleSource));
    }

    #[test]
    fn removed_trash_restore_has_no_palette_entry() {
        let context = CommandContext::new(true, true, true);
        assert!(filtered_for_context("恢复旧版", context).is_empty());
    }

    #[test]
    fn plain_text_hides_markdown_from_the_palette() {
        let plain = CommandContext::new(false, false, false);
        assert!(!filtered_for_context("粗体", plain).contains(&Command::Bold));
        assert!(!filtered_for_context("导出 HTML", plain).contains(&Command::ExportHtml));
        assert!(filtered_for_context("源码", plain).contains(&Command::SourceMode));

        let markdown = CommandContext::new(true, false, false);
        assert!(filtered_for_context("粗体", markdown).contains(&Command::Bold));
    }

    #[test]
    fn table_operations_only_appear_with_a_table_context() {
        let outside = CommandContext::new(true, false, true);
        let inside = CommandContext::new(true, true, true);

        for command in [
            Command::EditTable,
            Command::TableInsertRow,
            Command::TableDeleteRow,
            Command::TableInsertColumn,
            Command::TableDeleteColumn,
            Command::TableAlignLeft,
            Command::TableAlignCenter,
            Command::TableAlignRight,
        ] {
            assert!(!command.is_enabled(outside), "{command:?}");
            assert!(command.is_enabled(inside), "{command:?}");
        }

        let outside_palette = filtered_for_context("表格", outside);
        assert!(outside_palette.contains(&Command::InsertTable));
        assert!(!outside_palette.contains(&Command::EditTable));
        assert!(!outside_palette.contains(&Command::TableInsertRow));

        let inside_palette = filtered_for_context("表格", inside);
        assert!(inside_palette.contains(&Command::EditTable));
        assert!(inside_palette.contains(&Command::TableInsertRow));
    }

    #[test]
    fn command_shortcuts_are_unique_per_platform() {
        use std::collections::HashSet;

        let mac = Command::ALL
            .iter()
            .filter_map(|command| command.spec().shortcut.mac)
            .collect::<Vec<_>>();
        assert_eq!(
            mac.iter().copied().collect::<HashSet<_>>().len(),
            mac.len(),
            "mac shortcuts must not be assigned to two commands"
        );

        let other = Command::ALL
            .iter()
            .filter_map(|command| command.spec().shortcut.other)
            .collect::<Vec<_>>();
        assert_eq!(
            other.iter().copied().collect::<HashSet<_>>().len(),
            other.len(),
            "non-mac shortcuts must not be assigned to two commands"
        );
    }

    #[test]
    fn shortcut_metadata_follows_the_installed_bindings() {
        if cfg!(target_os = "macos") {
            assert_eq!(Command::FollowLink.shortcut(), "⌥⌘↩");
            assert_eq!(Command::InsertTable.shortcut(), "⌥⌘T");
            assert_eq!(Command::ToggleSidebar.shortcut(), "⇧⌘B");
            assert_eq!(Command::FontSmaller.shortcut(), "⌘−");
        } else {
            assert_eq!(Command::FollowLink.shortcut(), "Ctrl+Alt+Enter");
            assert_eq!(Command::InsertTable.shortcut(), "Ctrl+Alt+T");
            assert_eq!(Command::ToggleSidebar.shortcut(), "Ctrl+Shift+B");
            assert_eq!(Command::FontSmaller.shortcut(), "Ctrl+-");
        }
        assert_eq!(
            Command::Preferences.shortcut(),
            if cfg!(target_os = "macos") {
                "⌘,"
            } else {
                "Ctrl+,"
            }
        );
        assert_eq!(
            Command::ToggleFocus.shortcut(),
            if cfg!(target_os = "macos") {
                "⇧⌘F"
            } else {
                "Ctrl+Shift+F"
            }
        );
    }
}
