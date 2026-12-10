# 轻墨：不用 WebView 的桌面选型

> **现状（2026-12）**：Zorite 富编辑后端与 vendored crate 已移除；当前仅保留 zorite-markdown 语法依赖，Rich 由 Native 实现。以下内容为当时的评估记录。

2026-11-25 · 调研与技术预研建议

此文更新[产品范围与技术选型](product-scope-and-desktop-architecture.md)中的框架优先级。产品范围继续以 MarkText 的主要体验为准：完整原地编辑、源码和阅读、文件与搜索、本地图片、常用扩展及导出；支持 macOS arm64、Windows x64、Linux x86_64。证据来自公开发布、源码、文档和问题报告，尚未替轻墨做真机性能实测。

> 后续：[GPUI 试验记录](gpui-spike.md)已有轻墨原型在 Apple Silicon 上的包体、打开速度和峰值内存。下文保留公开资料调研结果。

**建议把「不带 WebView」作为主方案验证。** 首先验证 GPUI + Zorite 编辑器；如果三端输入、读屏或发行出现 Qt 现成能力能解决的具体障碍，再做 Qt 6 Widgets 对照。Tauri + CodeMirror 保留为性能参照和退路。先把文档、保存恢复、测试资料和导出接口独立出来，最终只维护一套生产界面。

## 1. 不用 WebView，可以做到哪里

原地编辑、源码、阅读、搜索和文件管理可以全部用原生/自绘界面。HTML 导出可以生成 HTML 文件，导出时无须浏览器；PDF、公式、Mermaid 也各有离线实现。要提前定的是 MarkText 的**操作与文档兼容性**：轻墨要有等价的主要能力；像复杂 HTML/CSS、LaTeX 扩展和任意 Mermaid 图类型的像素级兼容，需要另立范围和样本验证。

| 能力 | 无 WebView 实现 | 预研要验证的边界 |
| --- | --- | --- |
| CommonMark/GFM、HTML 导出 | 用带源码范围的 Markdown 解析结果驱动阅读和导出，生成带主题的 HTML 文件。安全的常用 HTML 标签可按白名单做原生展示；其余保留原文并标明 | 引用、脚注、混合格式、表格换行、路径和资源；HTML 输出与编辑内容一致，已有 Markdown 不被重排 |
| 数学公式 | 先验证 Zorite 已采用的 [RaTeX / ratex-gpui](https://github.com/packetThrower/ratex-gpui)，并将 [MiTeX](https://github.com/mitex-rs/mitex) + [Typst](https://github.com/typst/typst) 作为对照。行内公式保有基线；编辑时可见原文，离屏和未更改公式复用缓存 | 用实际 KaTeX 笔记测分式、矩阵、对齐、宏、中文文字和错误回退；不假定语法完全一致。KaTeX [可生成 HTML/MathML](https://katex.org/docs/api.html)并不自动解决原生布局 |
| Mermaid | 用 [Merman](https://docs.rs/crate/merman/0.11.0) 或 [mmdr](https://docs.rs/crate/mermaid-rs-renderer/0.3.1) 从 Markdown 代码块生成 SVG，后台按需渲染，原文始终可改 | 先以流程、时序、类、状态、ER 和甘特作为对照样本，逐类验证，明确报告不支持的语法。Merman 文档注明字体测量、HTML 标签和手绘路径可与浏览器输出不同。官方 [Mermaid CLI](https://github.com/mermaid-js/mermaid-cli) 依赖 Puppeteer，选它就仍有浏览器依赖 |
| PDF、打印 | 由同一文档模型生成分页输出。Qt 先试 [QPrinter](https://doc.qt.io/qt-6/qprinter.html)；两端也可共用 [Typst PDF](https://typst.app/docs/reference/pdf/) 后端。Zorite 已用 `oxidize-pdf` 发行另一种纯 Rust 方案 | 中文字体嵌入、可选文本、页眉页脚、长表分页、代码换行及目录链接；同时测包体与首次输出成本。PDF 渲染用进程按需启动时单独计成本 |

优先方案的验收定义：编辑、阅读、图表、公式和 PDF 都能离线工作，应用不启动 WebView，也不捆绑浏览器内核。若用户明确要求浏览器级兼容，才考虑可选的独立渲染进程；它不会常驻，但属于「日常写作无 WebView」，应明确报出额外依赖和成本。

[Zorite v0.15.0 的依赖声明](https://github.com/packetThrower/zorite/blob/v0.15.0/Cargo.toml#L54-L99)已经把 RaTeX、Rust Mermaid 渲染和纯 Rust PDF 装进同一个应用，说明三类能力在原生链路可以同时交付。它的应用使用 SQLite 存笔记，宿主是 GPL-3.0-or-later，独立编辑器为 MIT；轻墨仍要自己验证普通 `.md` 的原文保真、外部修改和保存行为。

## 2. 框架生态与实际取舍

| 候选 | 能复用什么 | 实际限制和排位 |
| --- | --- | --- |
| **GPUI / Rust** | Zed 验证三端交付。[Zorite](https://github.com/packetThrower/zorite) 是原生 Markdown 产品；[zorite-editor](https://github.com/packetThrower/zorite-editor) 是 MIT，支持源码和实时渲染共用编辑状态、表格和媒体控件。[GPUI Kit 块编辑器](https://github.com/wabzqem/gpui-kit-markdown-editor/tree/v0.4.0)是另一条富编辑候选。 | **原生首选原型。** Zorite 的文档是 `String`，部分数学围栏载入时会被规范化；Kit 块编辑器没有源码位置映射，长表及长嵌套列表仍完整布局。GPUI 仍在 1.0 前，对 GPU、输入法和读屏需要按依赖版本做实测。Zed 编辑器本身是 GPL，不能混同框架许可。 |
| **Qt 6 / C++** | [QPlainTextEdit](https://doc.qt.io/qt-6/qplaintextedit.html) 是 Widgets 的源码控件；[QTextDocument / QTextEdit](https://doc.qt.io/qt-6/qtextedit.html) 提供富文本、表格、图片、选区与输入事件；有原生打印。Qt Quick/QML 也能做原生富编辑，[KDE Marknote](https://apps.kde.org/marknote/)的自有块视图是直接参照。 | **成熟原生备选。** 直接 `setMarkdown()` → `toMarkdown()` 会改变原文。先用 Widgets 验证输入、源码和表格映射；若需自定义块布局，再比较 Quick 的实现。两者都要避免每次编辑重建整篇富文本。许可按模块和分发方式查 [Qt 文档](https://doc.qt.io/qt-6/licensing.html)。[当前平台表](https://doc.qt.io/qt-6/supported-platforms.html)的 macOS 下限为 14.4；若需要 macOS 13，需要另选可维护版本并实测。 |
| **Avalonia / .NET** | MIT 的 [AvaloniaEdit](https://github.com/AvaloniaUI/AvaloniaEdit) 是源码编辑器；[Markdown.Avalonia](https://github.com/whistyun/Markdown.Avalonia) 能原生展示。Avalonia 自家的 [RichTextEditor](https://avaloniaui.net/blog/rich-text-editor)与 [Markdown Viewer](https://docs.avaloniaui.net/controls/data-display/text-display/markdown)已有 FlowDocument 路线。 | **第三候选。** 官方富文本组件要查[商业 Pro 授权](https://avaloniaui.net/accelerate)，也需要另做 Markdown 源码保真。Linux 默认 X11 / XWayland，[12.1 起的原生 Wayland](https://docs.avaloniaui.net/docs/platform-specific-guides/linux/)仍是可选早期后端。自包含发布还要计入 .NET 与 Skia，下载大小和运行占用分别测。 |
| **Flutter / Dart** | [Flutter 桌面](https://docs.flutter.dev/platform-integration/desktop)有三端构建；[AppFlowy Editor](https://github.com/AppFlowy-IO/appflowy-editor)与 Flutter Quill 证明可做富文本和块编辑，[AppFlowy](https://github.com/AppFlowy-IO/AppFlowy)是实际发行产品。 | **有能力，当前优先级较低。** AppFlowy Editor 支持从 Markdown 导入，但主例使用 JSON 文档；Quill 基于 Delta。要让 `.md` 保真、三视图和撤销一致，仍需适配。Flutter 引擎、插件和字体算实际成本；[编辑器](https://github.com/AppFlowy-IO/appflowy-editor/blob/main/LICENSE)可选 MPL-2.0 / AGPLv3，宿主 AppFlowy 用 AGPLv3。 |
| **Iced / Rust** | [iced-markdown-editor 0.5.0](https://docs.rs/crate/iced-markdown-editor/0.5.0)（MIT / Apache-2.0）有原地表格、任务、图片、源码切换和撤销，[CI](https://github.com/iocast/iced-markdown-editor/blob/main/.github/workflows/ci.yml)跑三端。 | **可做快速排查。** 其富编辑[保存重新生成全文](https://github.com/iocast/markdown-editor-core/blob/main/src/editor/mod.rs#L622)，[布局阶段遍历整篇](https://github.com/iocast/markdown-editor-core/blob/main/src/layout/mod.rs#L516)，[Iced 无障碍跟踪](https://github.com/iced-rs/iced/issues/552)仍开着。在解决保真、布局和读屏之前，不进入主原型。 |
| **egui / Rust** | [MDOxide](https://github.com/wenyinos/mdoxide/tree/v0.8.0)明确对标 MarkText，无 WebView 和 JavaScript，支持本地 Mermaid、RaTeX 及 PDF。 | **直接参考产品。** 该版本有 Windows/Linux 包，但未发布 macOS 包。需核实富编辑的跨块选区、撤销和复杂导出质量，不按功能列表直接视为三端成熟。 |
| **Floem、wxWidgets / Scintilla** | [Lapce](https://github.com/lapce/lapce)验证 Floem + Rope 可做小体积原生源码编辑；[Scintilla](https://www.scintilla.org/ScintillaDoc.html)有编辑、折叠、词法和长行相关能力。 | 若轻墨是源码优先，它们更有竞争力。以 MarkText 级原地表格、图片和混合选区为目标，仍需较多富编辑和渲染工作，暂不上原型。 |
| **Compose Desktop、Slint、每端单独写 UI** | Compose 有 [JVM 桌面发布工具](https://kotlinlang.org/docs/multiplatform/compose-native-distribution.html)和已交付的 Toolbox。每端原生实现可使用平台自身控件。 | Compose [官方表](https://kotlinlang.org/docs/multiplatform/compose-desktop-accessibility.html)目前列 Linux 无桌面无障碍支持，社区富编辑器也有[表格待补](https://github.com/MohamedRejeb/Compose-Rich-Editor/issues/132)。Slint 未找到足以降低完整文档编辑风险的现成控件。每端单写会增加三套选区、富编辑交互和回归测试。 |

## 3. 口碑与性能证据怎么读

对这类产品，有用的口碑证据是「谁实际发布了类似编辑器」「问题能否复现」「维护者是如何处理的」。GitHub 星数、单次开发机演示与无统一硬件的自报跑分，不用于性能排名。下列公开问题是原型测试线索；每条报告只代表当时版本和环境。

| 实例 | 可核对的正面信号 | 公开反馈与适用限度 |
| --- | --- | --- |
| GPUI / Zorite | [v0.15.0 下载](https://github.com/packetThrower/zorite/releases/expanded_assets/v0.15.0)：macOS arm64 `.dmg` 19.9 MB，Windows x64 安装器 16 MB，Linux x64 `.deb` 27.9 MB。可复用的编辑器有[三端 CI](https://github.com/packetThrower/zorite-editor/blob/main/.github/workflows/ci.yml)。 | [#60](https://github.com/packetThrower/zorite/issues/60) 的历史同版本比较，200 KB 普通文本解析约 18 ms，200 KB GFM 表格约 9 秒；该问题后来关闭。内容形状比文件大小更能解释某些卡顿。发布包不能说明当前空闲内存或表格速度。 |
| GPUI / Velotype | [v0.7.8 发布包](https://github.com/manyougz/velotype/releases/expanded_assets/v0.7.8)：macOS arm64 ZIP 约 9 MB，Windows x64 ZIP 约 9 MB，Linux x64 tar.gz 约 13 MB，支持同栏编辑普通 Markdown。 | 日常编辑无 WebView；[PDF 依赖本地 Chromium](https://github.com/manyougz/velotype/blob/v0.7.8/src/export/pdf.rs#L67-L112)，不属于完全无浏览器的产品。Windows 有[中文跨行选区](https://github.com/manyougz/velotype/issues/143)反馈，另有已关闭的 [Rime 候选删除](https://github.com/manyougz/velotype/issues/82)报告。 |
| Qt / Marknote、QOwnNotes | [Marknote 的构建](https://invent.kde.org/office/marknote/-/blob/master/src/CMakeLists.txt)基于 Qt Quick、KDE 与 Markdown 解析器；正式功能有表格、图片、任务和源码。Debian 的 [Marknote `.deb`](https://packages.debian.org/sid/amd64/marknote)约 1.8 MB，依赖另计。QOwnNotes 用 [QTextBrowser](https://github.com/pbek/QOwnNotes/blob/develop/src/mainwindow.ui)阅读，有普通文件和全文检索。 | Marknote 有[大文件崩溃](https://bugs.kde.org/show_bug.cgi?id=516925)、[表格变形](https://bugs.kde.org/show_bug.cgi?id=487527)、[读入后改写原文](https://bugs.kde.org/show_bug.cgi?id=516824)的报告。Windows、macOS 是预览包。QOwnNotes 的 [网络目录输入卡顿](https://github.com/pbek/QOwnNotes/issues/3587)在移除键入时的重复反链扫描后由用户确认改进，说明后台索引同样影响手感。 |
| AvaloniaEdit | .NET 中可直接复用的文本控件，项目公开维护，且能为界面接入 Markdown 展示。 | [Linux 12 MB 加载挂住](https://github.com/AvaloniaUI/AvaloniaEdit/issues/547)、[超长单行](https://github.com/AvaloniaUI/AvaloniaEdit/issues/456)及[滚动后的中文输入](https://github.com/AvaloniaUI/AvaloniaEdit/issues/352)都有公开报告，最后一条已关闭。 |
| Flutter / AppFlowy | [v0.15.1 下载](https://github.com/AppFlowy-IO/AppFlowy/releases/expanded_assets/0.15.1)覆盖三端并验证原生块编辑能发行。 | Apple Silicon 安装包约 114 MB、Windows x64 约 92 MB、Linux `.deb` 约 143 MB。应用还含数据库、同步等能力，不能当成 Flutter 自身的最低体积；编辑组件也有[长列表性能反馈](https://github.com/AppFlowy-IO/appflowy-editor/issues/537)。 |
| egui / MDOxide | [v0.8.0 发布包](https://github.com/wenyinos/mdoxide/releases/expanded_assets/v0.8.0)的 Windows x64 安装器 19.4 MB、Linux x64 `.deb` 16.8 MB。 | 没有同版 Mac 包，也没有与 MarkText 同功能、同设备的内存或长文件延迟对照。可用于验证原生路线的小体积分发机会。 |
| Floem / Lapce | [v0.4.6](https://github.com/lapce/lapce/releases/expanded_assets/v0.4.6) 的 Windows 安装包约 19 MB、Debian x64 包约 15 MB。 | 支持长源码的架构不代表无边界，[大型文件重复搜索卡住](https://github.com/lapce/lapce/issues/2582)就是应加入压力集的真实例子。 |

另一个需要排除的误判：**应用写着 Qt，里面仍可能带浏览器。** [ghostwriter](https://invent.kde.org/office/ghostwriter/-/blob/master/src/CMakeLists.txt)和 [VNote](https://github.com/vnotex/vnote/blob/master/src/CMakeLists.txt)的构建都包含 Qt WebEngine。它们可以用来参考交互，不能作为完全无浏览器运行时的案例。Qt 的纯原生候选只使用文本、图形和打印模块。

**Apple Silicon 实测补记：** 用户在本机试用 Zorite v0.15.0，主观反馈比 MiaoYan 更顺。该版 GitHub ZIP 标为 19.7 MB，本机 `.app` 解压后约 66 MiB，arm64 主可执行文件约 65 MiB；其 Mach-O 约有 28 MiB 的指令区和 36 MiB 的常量区（两个 `__const` 合计），独立资源目录不到 0.3 MiB。未对齐两应用的文档和测试条件，也未测运行内存。轻墨的性能报告需分别列下载大小、解压或安装体积、实际运行内存和编辑延迟；优化安装体积时按可执行文件的依赖、功能和嵌入数据归因。

## 4. 用最小切片决定走哪条路

1. **共同资料与接口。** 准备 MarkText v0.23.0 基线、规范夹具和真实形状近似的 100 KB、256 KB、1 MB、5 MB、10 MB 文件。另测单行、长表格、嵌套列表、大代码块、连续公式、本地大图。源码保真以字节和局部编辑对比为准；三视图切换要保持选区、锚点和撤销语义。文件 I/O、恢复、搜索和导出语义与 UI 解耦，各原型可用自己的文本缓冲区。
2. **最多两个原生原型。** GPUI 优先验证 Zorite 的同源编辑，测试时锁依赖并定位规范化与整篇 `String` 的代价；Qt 用 `QPlainTextEdit` 验证源码体验，富编辑同时验表格单元格映射及滚动布局。两边都跑中文拼音、原地改表格、图片、模式往返、保存恢复，再共用一个离线 PDF/公式/Mermaid 样本。先隔离源码编辑，再比较等功能富编辑。Tauri 与 MarkText 只需作为同功能比较基线。
3. **选择门槛。** 三端安装，含 Linux Wayland/X11；中英混排、候选框定位与提交、缩放、键盘/读屏；没有未经编辑的原文丢失。1 MB 正常富编辑、5 MB 优先可见内容保持可编辑、10 MB 可可靠查找编辑保存。沿用[原型性能预算](product-scope-and-desktop-architecture.md#4-用同一把尺做选型)，记录整应用空闲/峰值内存、CPU/GPU、键入到绘制 p95、启动、打开、滚动、切标签和重复打开关闭后的内存。日志和 SVG/PDF 后台任务要单独计时；Linux 独立依赖与其他平台下载体积分别报。
4. **决定。** 如果 GPUI 的原地编辑、保真、IME 和发行都达标，并对整应用内存或复杂文档性能有可复现的优势，选 GPUI。如果它卡在上游能力而 Qt 能达到同样功能和性能，选 Qt。只有原生候选的关键硬门槛未过，或要支持原生渲染器无法覆盖的浏览器级兼容，才启用 Tauri/独立渲染方案。无需为了证明无 WebView 而牺牲大文件或基本操作。
