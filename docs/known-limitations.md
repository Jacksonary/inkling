# 已知限制

本页记录当前版本有意接受或尚未完成的限制。发布状态与证据边界见 [README](../README.md) 和 [完成清单](completion-checklist.md)。

## 构建与分发

- 公开 macOS 包默认是 **ad-hoc 签名**，没有 Developer ID、hardened runtime 或 notarization；Gatekeeper 可能阻止首次启动。
- Windows 包默认**未签名**，SmartScreen 可能拦截；只有便携 ZIP，没有安装器和文件关联。
- Linux 只有 tar.gz，没有 `.deb` / AppImage / Flatpak，也没有包级签名。
- ad-hoc 签名的 macOS 包现在可以使用应用内「Install and Restart」：应用会校验 minisign manifest 与 SHA-256、固定 bundle identifier/版本，并要求候选包通过 `codesign --verify --strict`。仍建议手动替换应用，首次启动也可能需要 Gatekeeper 手动放行。Developer ID 签名并公证的包继续走严格的 Developer ID 与 designated requirement 校验；完全未签名的包不能应用内安装，需要手动替换。
- 仓库当前是 `0.0.1-alpha` 系列，接口、文件格式和发布方式仍可能变化。

## 编辑器

- 含超过 16 KiB 单行的文档在打开或进入 Rich 时会强制切到 Source，避免 Native Rich 截断。Rich 编辑中（粘贴、输入、IME 提交、表格单元格或程序化替换）一旦产生超过 16 KiB 的单行，编辑器会**立即**切回 Source，并保留既有文本、撤销历史和选区/视口；`source_force_reason` 只是一次性提示标记，不会延迟切换。
- 查找/替换仍是字面子串匹配；默认区分大小写，查找栏提供 `Aa`（区分大小写）和 `ab|`（全词匹配）开关，查找、上一个/下一个、替换与全部替换共用同一组选项。正则查找尚未实现。
- 大小写不敏感只做逐字符 lowercase 折叠，`ß`/`SS`、`İ`/`istanbul` 这类大小写扩展不会匹配；全词边界只把 Unicode 字母、数字和下划线视为词字符，combining mark 不算，例如 `cafe` 后紧跟组合重音时 `cafe` 仍按全词匹配。
- Reading 模式只能查找和跳转，不能替换。
- 多行选区下的移动行等结构命令仍只作用于光标所在单行。
- 超长单行的布局和滚动性能仍是已知压力点。
- Reading 视图未测量的行高按字体/列宽/媒体尺寸估算：展开或收起 `<details>`、媒体解码完成只重估受影响的行，字体或列宽变化才全量重算。宽 inline 公式/媒体按独占 flex 行估算；多个较窄的 inline 媒体按累计宽度在超出列宽时切换到新的 flex 行；带 ↩ 回链的脚注按更窄的正文宽度估算，因此长文档中估算值与首次绘制高度可能有小幅差异；实际高度由虚拟列表测量后替换。
- Native Rich 与 Reader 共享 `rendering/text_metrics` 和 `rendering/media_geometry` 的宽度、行高和媒体尺寸估算，但仍是两个独立的行模型和绘制路径；上面的估算/实测校正只描述 Reader 的虚拟列表，Native Rich 有各自的布局代码。
- 没有多光标/列选择、分屏视图、多窗口或多根工作区。
- 移动/重命名笔记时的链接重写只覆盖被移动笔记和**同一目录**下引用受管 `<stem>.assets` 的 sibling 笔记；跨目录引用不会被更新。4 空格缩进代码块和 HTML 注释中形似链接的文本仍可能被改写。
- 移动/重命名的链接重写会先写临时文件、复核目标字节后再 rename。复核与最终 rename 是两个系统调用，之间仍有一个极窄窗口；外部程序若恰好在此刻写入，其内容可能被覆盖。保存路径的同类竞态见 [README](../README.md)。
- 移动/重命名后，如果回滚或 sibling 链接恢复失败，文件可能停留在新位置。应用会重新定位已打开的标签页并显示告警，但不保证磁盘上的链接完全一致。
- 切换标签、打开/关闭文档以及编辑器真正失焦时，应用层会取消（回滚）当前 IME preedit，避免旧标签永久停留在 composing 状态、继续拦截自动保存和工作区切换。但 `gpui-pre` 0.3.12 在 `Some → Some` 替换 input handler 时不会向旧编辑器发送 `FocusLost`，也从不会调用旧编辑器的 `unmark_text` 去清除原生输入上下文；极端情况下平台层仍可能保留或转发不属于当前标签的 preedit。应用层修复不能替代上游/平台层修复，原生 IME 行为仍需人工验收。

## 剪贴板

- 剪贴板粘贴支持纯文本、图片，以及包含图片的文件路径；不能保留 HTML/RTF 富文本格式。gpui 0.3.12 的 `ClipboardEntry` 只有 `String`、`Image`、`ExternalPaths` 三种，平台层没有把 HTML/RTF 条目暴露给应用：macOS 只从 `public.utf8-plain-text` 构造 `ClipboardString`，其 metadata 只用于 gpui 自己的内部标记（外部应用写入的富文本内容通常为 `None`）；Windows 只读取 `CF_UNICODETEXT`、图片和 `CF_HDROP`，metadata 是文本 hash 而不是 HTML；Wayland/X11 只协商纯文本和图片 MIME，X11 的 `text/html` atom 也未启用。因此从浏览器或富文本应用粘贴时会降级为纯文本，标题、列表、链接、加粗等格式会丢失。
- 因为平台层拿不到 HTML/RTF，暂不提供 HTML→Markdown 转换或「粘贴为 Markdown」命令，也不要把“粘贴富文本会转换为 Markdown”视为已支持能力。
- 粘贴文件路径时只导入扩展名受支持的图片文件；不包含受支持图片的路径列表会被忽略，不会作为文本插入。

## 工作区与文件监听

- 侧边栏跨文件搜索支持按逗号分隔的 include/exclude glob（工作区相对路径，`/` 分隔，exclude 优先）、`Aa` 区分大小写和 `ab|` 全词匹配；字面 Replace All 采用“计划 → 确认 → 逐文件写入”的两阶段流程。正则搜索/替换仍未实现。
- Replace All 没有全局撤销，也不会进入编辑器撤销历史。计划不完整（结果/时间/文件数量上限、超长 query、扫描截断或取消）时拒绝写入；单个文件的匹配集合也有硬上限，超限会让计划不完整并拒绝执行。执行阶段会跳过未保存、正在保存、外部已修改、表格面板打开、只读、符号链接、非普通文件、混合换行、无效 UTF-8/NUL、超过 32 MiB 以及在计划后发生变化的文件。已完成文件的写入不回滚，最终以汇总显示成功、跳过和失败路径。
- 工作区文件树通过系统文件系统通知自动刷新；NFS、SMB 等网络文件系统可能不上报事件，此时外部增删改只能通过手动 Refresh 更新。
- watcher 不跟随符号链接：符号链接目录及其指向的目标树不会被监听，也不会触发自动刷新。
- `target/`、`node_modules/` 等目录在工作区树中仍然可见。大量外部事件会经过 500 ms 去抖和 2 s 最小重扫间隔（单次扫描超过 300 ms 时回退到 5 s）。debouncer 的 batch 模式还可能在约 2× 去抖窗口（约 1 s）后才派发事件，因此自动刷新不是即时的。
- 隐藏项和任意 `<stem>.assets` 目录不触发自动刷新。扫描只隐藏存在对应 Markdown 笔记的受管 `.assets` 目录；没有对应笔记的孤儿 `.assets` 目录会显示在树中，但其变化需要手动 Refresh 或其它事件才会刷新。
- 单个路径的监听错误（例如递归注册时遇到不可读子目录）只写入诊断日志并刷新一次文件树，watcher 继续运行，不会因此停止。
- 后端级 watcher 错误会停止当前 watcher、立即刷新一次文件树，并按 30 s / 60 s / 120 s 最多自动重试 3 次；每次重试成功后还会刷新一次以覆盖中断期间的变化。重试预算用尽或系统 watch 数量达到上限后不再自动重启，需要手动 Refresh、切换/重新打开工作区（inotify 下可提高 `max_user_watches`）。手动 Refresh 或切换工作区会重置重试计数；watcher 稳定运行 5 分钟后也会重置。启动时的监听失败不会自动重试。
- 已打开文档的内容变更仍由现有的 3 秒外部变更轮询负责。

## 表格

- 单元格的插入点和选区几何按字符比例估算；长文本、CJK 和 emoji 下可能与实际字形有偏移。
- Reading 视图的表格中，仅含一张 inline 图片、没有可见文本的单元格会按「一行文本 + 图片」计算行高，比实际内容多约一行；行高在绘制/测量后会更新，因此影响限于首次布局的轻微跳动。
- 单元格内的 collapsed selection 格式化语义与文档正文不同：空选区时按格式化键是空操作，不会插入 marker 对。
- 单元格的 IME 候选框 bounds 以整个 cell 为锚点，按点查询字符位置也只返回首/末位置。
- 表格面板打开时，菜单和命令面板会禁用/隐藏文档级格式化、撤销、插入表格、查找和替换以及图片插入/粘贴/编辑命令，并忽略这些 action 的根级 dispatch；包括非键盘路径在内，这些命令不会到达面板背后的文档。已打开的查找栏会切换为只读查找，Replace / Replace All 被拒绝并提示。

## 窗口与面板

- 设置和图片属性是主窗口内的模态面板，不是独立 OS 窗口：它们固定在窗口内居中显示，不能拖动，也不能拖出主窗口，没有系统标题栏、缩放或窗口管理器级的分屏行为。
- 图片预览是主窗口内的全屏预览，不是独立窗口；其顶部栏不提供拖动主窗口的功能。关闭按钮或 Esc 可返回编辑器。
- 会话恢复保存窗口的 Windowed/Maximized 状态和逻辑像素位置，并保存显示器 UUID；启动时优先按 UUID 选择显示器并通过 `WindowOptions.display_id` 恢复，找不到才按保存 bounds 的中心/最大交集/primary 选择，再 clamp 到该显示器的可用区域。不恢复 fullscreen。显示器被移除或排列变化后，窗口可能被移入剩余显示器。只有保存的显示器 UUID 仍存在且命中时才回写 clamp 后的几何；否则本次启动临时使用回退显示器几何，会话中保留原显示器 UUID 与原始窗口尺寸，避免拔掉外接屏后永久覆盖原布局。
- v1–v3 旧版会话不会被解析或迁移；启动时备份为 `session.recover.preserved-v<version>-*`，并以空会话启动，同时通过告警显示备份路径。
- 最大化时平台报告的 frame 不一定是可恢复的普通窗口尺寸；Inkling 改为保存最大化前的 windowed bounds，取消最大化时回到该尺寸。
- macOS 的窗口 bounds 可能以当前屏幕的坐标空间报告；恢复时会按选中 display 的可见区域解释并回写。Wayland compositor 可能忽略应用请求的位置；此时仍会恢复大小和最大化状态，位置由 compositor 决定。
- 启动恢复尚未完成时关闭窗口会跳过本次 flush，旧 session 文件保持不变；本次恢复过程中的最终窗口/标签状态不会落盘。
- 系统级退出（SIGTERM、macOS Dock Quit/注销等）可能不经过关窗回调，最坏丢失最近约 2 秒的周期快照（窗口隐藏时暂停写入，可能更久）；正常关窗或 Cmd+Q 会同步 flush。
- 最终 flush 失败目前只写入诊断日志，窗口仍会关闭，用户不会看到额外提示。

## 显示与导出

- PDF 导出要求系统存在可覆盖正文 CJK 字符的字体；缺失时会给出可操作错误，而不是静默输出替换字符。极端情况下：
  - 只有半角韩文（U+FFA0–FFDC）的文档仍可能静默显示 `?`。
  - 公式或内联图片被窄列/表格单元格压缩到 ≤0.1pt、布局回退为源码或 alt 文本时，这些文本现在会被计入必填集合；但回退文本自身超出已安装字体覆盖范围时仍可能显示 `?`。
- PDF 暂不提供大纲/书签、页码、页眉页脚、复杂文本 shaping、bidi 或 CJK 禁则。
- Reader 与 HTML/PDF 导出共用解析结果与 `rendering/footnotes.rs` 的脚注编号，但各自布局，存在以下**有意**差异：
  - 脚注引用在 Reader、HTML 和 PDF 中都使用同一套文档序编号：先按出现顺序给引用编号，再给未被引用的定义编号；三处显示的上标和定义编号一致。
  - 软换行在 Reader 的 rich text 中保留为换行（`\n`），HTML 导出为 `<br>`；PDF 普通段落中有意按空格排版（硬换行及与公式相邻处除外）。
  - Reader 会把非空图片 alt（alt 为空时改用 title）作为可见 caption 绘制。HTML 对“整段只有一张图片”的段落输出 `<figure>` + `<figcaption>`，与 Reader 的块级 caption 对齐；与正文同段的行内图片保持内联，只在属性中保留 alt/title。PDF 只把整段图片作为块级图片，图片缺失或过小时回退绘制 alt 文本。
  - 表格列宽：Reader 按内容与已提交宽度计算并支持横向滚动；HTML 在存在完整 committed 宽度时输出 `<colgroup>`，同样放在可横向滚动的容器中，否则交给浏览器自动布局；PDF 有意按可用页宽重新分配列宽以填满页面，不保留横向滚动。
  - PDF 链接：合法的页内锚点和 `http`/`https`/`mailto` 链接会通过 `/Annots` 输出可点击的 URI 或 GoTo 注释；相对/本地链接和其他 scheme 仅作为普通文本绘制。旧评审中“PDF 丢弃链接”的结论不成立。
- 远程图片只在 HTTPS 且解析到公网地址时自动加载；没有按文档授权或关闭的开关。

## 平台与无障碍

- 真实 IME 候选窗、VoiceOver/NVDA/Orca 读屏、系统打印对话框和三端交互仍需要人工验收；CI 的离屏测试不能替代。
- 无障碍树在编辑链接源码时可能同时暴露 TextRun 与可点击 Link；引用式图片 `![alt][ref]` 折叠后没有 Image 语义。
- Source/Rich 的编辑器无障碍 `value` 暴露屏幕上可见的源 Markdown（包括 `#`、`*`、`-`、`>` 等标记；Source 下还包括表格 `|` 标记），表格 cell 也按源文暴露。这是 `SetTextSelection`、`ReplaceSelectedText` 和 `SetValue` 的字符偏移精确映射回源字节所必需的，不应改成渲染后的文本。Rich 中被折叠显示为 surface 的表格、图片、公式和元数据只暴露 surface，其源码不进入父节点 `value`；此时 `value` 不覆盖完整文档，因此不 advertise `SetValue`，父节点描述会说明部分内容未包含，表格和图片另以 Table/Image 独立节点提供。Rich 仍缺少 Heading、ListItem、Emphasis 等渲染语义。
- 编辑器自身的 Reading 模式（`Mode::Reading`）是只读表面，但仍显示源 Markdown：其 `value` 同样暴露 `#`、`*`、`-`、`>` 等标记，无障碍描述会注明它不提供渲染后的排版，也不提供文本编辑 Action。真正渲染后的 Markdown Reading 由 Reader 呈现：读屏文本去掉了 Markdown 标记和链接源码，行级 role 为 Heading/Paragraph/ListItem/Code 等，任务为 CheckBox。表格没有独立的 Table 容器：连续的表格行以 Row 发布，表头单元格为 ColumnHeader、数据单元格为 Cell，行描述播报「表格第 N 行，共 M 行」。脚注定义行末尾的 ↩ 回链是 `Role::Link`，可按 Tab 聚焦并用 Enter/Space 激活返回引用位置；从正文引用跳入脚注时焦点会落到该回链上。真实 VoiceOver/NVDA/Orca 对渲染文本和 role 的播报仍需人工验收。
- 当编辑表面仍保留 CRLF 行尾（例如粘贴/IME 写入尚未归一化时），无障碍字符索引把 CRLF 计为一个字符；位于 `\r` 与 `\n` 之间的光标（例如 End 落在 CR 之后）在 `SetTextSelection` 反查时会归到该换行符起点，因此可能比编辑器光标左移一个字节。换行符起点与整个 CRLF 之后的位置仍分别映射到正确的源字节。
- 此前“编辑器没有编辑 Action”的说法已不成立：Source/Rich 的父节点 advertise `SetTextSelection`、`ReplaceSelectedText`，`value` 覆盖完整文档时还包括 `SetValue`；可见行 TextRun 也 advertise `SetTextSelection`。Reading 不提供这些文本编辑 Action。
- gpui 0.3.12 没有 `aria_disabled`：自绘菜单栏（Windows/Linux）中的禁用项不会被聚焦、不会执行，并以弱化颜色和「不可用」描述呈现，但屏幕阅读器拿不到标准的 disabled 状态（R13-AX-3；需等 gpui 暴露 AccessKit `disabled` 语义）。
- 自绘菜单栏的弹层作为菜单栏节点的普通子元素绘制，不再使用 `deferred`，结构上满足 gpui 的 focused-ancestor 检查，`aria_active_descendant` 可以指向聚焦行；但测试平台不会激活系统 a11y 适配器，`debug_a11y_tree_json()` 在 CI 中为空，NVDA/Narrator/Orca 的真实行焦点播报仍需人工验收。
- **真实 AccessKit 树在 CI 的覆盖为 0**：gpui 测试平台不激活系统 a11y 适配器，`window.debug_a11y_tree_json()` 在 CI 中始终为空。相关测试现在会显式输出 `skipped: real AccessKit tree unavailable...`，因此 status bar 的 `Role::Status` 角色/标签、Tab 不落到 Status、菜单栏 `active descendant` 这三类“真实树”断言在 CI 中都不会执行；它们仍依赖人工 VoiceOver/NVDA/Orca 验收。CI 的 Debug 套件本身不带 `--nocapture`；只有后续 a11y 记录步骤对 7 个命名测试（4 个 required 纯 Node 测试加 3 个真实树测试）逐个使用 `--exact --nocapture`，并把输出交给 `scripts/check-a11y-coverage.py`；同一步骤还以 `--nocapture rendering::font::` 记录字体测试的显式 skip（`FONT_COVERAGE status=SKIPPED` warning，不阻塞）；checker 对实际 `FAILED` 的字体测试和 0 匹配 transcript（`status=NO_TESTS`）始终 exit 1，且不会把 `#[ignore]` 或缺失的字体测试算作已运行。Linux 的 `watcher-e2e` 与 `native-release` `safety-gates` leg 安装了 `fonts-noto-cjk` 和 `fontconfig`，因此声明字体可用，会以 `--fail-on-font-skip --font-platform linux` 运行同一 transcript，任何 skip/缺失都阻塞打包。该检查分两类：四个纯 Node 的 required 生产属性测试必须实际 `ok`，缺失、改名、被 `#[ignore]` 或失败都会让门禁 exit 1；三个真实树测试只作为信息记录，适配器不可用时报告 `real_tree_percent=0.0` 和 warning，真实树测试的 skip、失败或改名都不会让门禁失败（因此 0/3 是预期结果，而不是门禁通过的真实树覆盖）。纯 Node 构造与共享构造函数单测只覆盖节点构造和树遍历逻辑，只能证明生产 element builder 发布的数据正确，不证明 `Render` 把同一份 `App` state 传入该 builder（builder 抽取由 app owner 跟进，R9-CI4）；它也不等于真实平台树，不能替代读屏验收。
- 状态栏的 polite live region 只播报低频值（字数、字符数、编码、换行），并在最后一次变化后等待约 200 ms 再发布；连续输入或拖动选区不会为每个事件排队一条完整摘要。光标位置和选区不进入 atomic 播报，只作为独立的 `Label` 节点，在用户聚焦状态栏时按需朗读。无文档时根节点提供本地化的「无文档」标签和静态描述。
- 标签条为每个标签和关闭按钮保留独立 Tab 停靠点（未采用 roving tabindex），因此 Tab 会依次经过标签与关闭按钮。标签角色、选中态和标签文本由离线语义断言覆盖，但真实屏幕阅读器的标签播报仍需人工验收。
- Windows/Linux 的菜单栏由应用在窗口内自绘（macOS 仍使用原生菜单），可用鼠标或 F10 打开；窄窗口会把「应用 / 格式 / 插入」收进「更多 »」溢出菜单，File、Edit、View 保持可见。菜单栏与弹层绘制在正文之上、普通 overlay（命令面板、设置、图片预览等）之下；overlay 打开时菜单栏会被覆盖且 F10/鼠标菜单输入被禁用。Linux 客户端装饰下的窗口拖动依赖菜单栏尾部空白区域。
- Linux 的 Wayland、真实 GPU 和发行版字体差异需要按目标环境单独验证。
- 没有整体 UI 缩放；只有正文字号和宽度可调。

## 工程与生态

- 没有插件机制、同步、协作、标签/反链/关系图或主题生态。
- 没有遥测或崩溃上报；诊断信息只写入本地日志。
- third-party notices 生成器只校验 canonical license 文本的 hash；`SOURCES.json` 中 derived text 的 hash 由 QA 测试校验，不在生成路径强制。
- 依赖 `gpui-pre` 快照和 `zorite-markdown` 语法库；前者是 pre-1.0 固定版本，升级需要重新验证。
