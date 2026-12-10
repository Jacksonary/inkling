# 轻墨：完整产品范围与 Tauri 2 / GPUI 选型

> **现状（2026-12）**：Zorite 富编辑后端与 vendored crate 已移除；当前仅保留 zorite-markdown 语法依赖，Rich 由 Native 实现。以下内容为当时的评估记录。

2026-11-25 · 讨论稿 · 取代[第一轮调研](research-and-proposal.md)中的范围和选型建议。

> **后续选型：** [不用 WebView 的桌面选型](no-webview-desktop-research.md)补查了 Qt 6、Avalonia、Flutter 等路线，并建议优先验证原生实现。本文的 MarkText 功能范围和验收目标继续适用。

**产品目标：** Apple Silicon macOS、Windows x64、Linux x86_64 上的本地 Markdown 编辑器。日常写作、找笔记、原地编辑和导出能覆盖 MarkText 的主要用法；占用和大文件流畅度是独立的验收条件。实现分阶段，完整产品包含富编辑。用 MarkText v0.23.0 作为测试基线；其网站也包含开发版功能，例如多根目录、拖拽移动，以下按轻墨自身需要安排。

**选型建议：** Tauri 2 + CodeMirror 6 是目前交付风险更低的路线；GPUI + GPUI Kit + 原生 Markdown 块编辑器值得做同负载原型。GPUI 在去掉 WebView 的固定开销和控制绘制上有潜力；大文件的打开、编辑和滚动仍取决于文档模型、解析、布局、视口渲染和缓存。等代表性原型通过三端硬门槛，再决定是否押注 GPUI。

## 1. 完整产品承诺

| 能力 | 正式版范围 | 实施阶段 |
| --- | --- | --- |
| 原地编辑、源码、阅读 | 默认单栏原地编辑；直接选改格式化文字，点击并操作任务、表格、图片等内容。三视图共享一份 Markdown，视图切换保留选区、滚动位置和撤销语义。 | A 验证源码与代表性富编辑；B 做全 |
| 富编辑操作 | 标题、引用、嵌套列表、代码块、格式快捷键、粘贴；可点击勾选任务；表格行列增删、对齐、移动与键盘逐格编辑；图片粘贴、拖入、本地相对路径、预览、尺寸和替代文本；支持混合选区与撤销重做。 | B |
| 标准和扩展 | CommonMark + 常用 GFM，代码高亮、引用链接、脚注、YAML front matter、目录和标题锚点；KaTeX 数学公式、Mermaid；安全的可选 HTML 渲染和常见标注兼容逐项测。未知内容保留源文。 | A 核心语法；B 编辑；C 扩展 |
| 文件与检索 | 打开单文件或普通本地目录、文件树、标签页、最近打开、按文件名快开、目录全文搜索、大纲与折叠、文内查找替换、会话恢复；支持新建、重命名、移动和删除，并明确相对链接受影响时的行为。 | A 本地读写；B 标签、大纲和文件导航；C 目录检索和文件操作 |
| 数据可靠性 | 自动保存和手动保存、草稿恢复、外部更改及冲突提示、另存副本；保留 UTF-8 BOM、换行和未编辑内容，对不支持的编码明确提示。 | A 原型可靠保存；B 恢复及冲突；C 跨平台验收 |
| 写作与发布 | 深浅主题、字体与宽度、专注和打字机模式、命令面板与快捷键；底部状态栏显示光标、选区、字数与文件格式，专注模式隐藏；HTML / PDF / 打印，校验图片、表格、中文字体、分页、标题和代码跨页。保存成功保持安静，用户操作失败时用一次性原生提示说明。 | B 基本交互；C 专注、主题及发布 |
| 明确的后续范围 | PicGo 等第三方上传、PlantUML / Vega 等更多图形、便携模式、深度自定义主题和多目录根。优先用本地图片与离线 Mermaid；需访问外部服务时有清楚的开关。 | 正式版之后，按需求排 |

阶段 A 是技术验证；阶段 B 是编辑内测；阶段 C 达到正式版功能。正式版启动时保留简单界面，工具集中在快捷键、命令面板和就地操作中。功能基线参考 MarkText [编辑](https://marktext.me/docs/editing)、[文件](https://marktext.me/docs/basics)、[语法](https://marktext.me/docs/markdown-syntax)、[图片](https://marktext.me/docs/images)、[导出](https://marktext.me/docs/export)。

## 2. 两条路线实际差在哪里

| 维度 | Tauri 2 + CodeMirror 6 | GPUI + GPUI Kit |
| --- | --- | --- |
| 定位与渲染 | 桌面壳及发布工具。Rust 管系统能力，界面在 WKWebView / WebView2 / WebKitGTK 里运行；三端浏览器内核行为需要单独测。 | Rust 原生 UI 框架，GPU 绘制，无需 WebView。macOS 使用 Metal；Windows 使用 Win32、DirectWrite 和 DirectX；Linux 使用 Wayland / X11 及 wgpu。Linux 的具体图形后端、驱动及回退按锁定版本、GPU 和桌面环境验证。 |
| 文档和编辑 | CodeMirror 6 已有文档结构、编辑事务、撤销、选区和视口渲染；能用标记和替换控件做 Markdown UI，表格、图片和跨块输入仍需在产品层实现。CodeMirror 文档提示超长行可扩大视口开销。 | 裸 GPUI 有文字排版、输入法接口和绘制能力；GPUI Kit 提供源码编辑基础和 Markdown 展示。可再接独立的 `gpui-kit-markdown-editor` 做原地编辑，需验证其保真、映射和虚拟化。 |
| 公式、图表、打印 | 浏览器生态可以接入 KaTeX、Mermaid、HTML 和打印 CSS；跨平台 PDF、分页和主题仍须做实际导出测试。Wry 的 `print()` 文档只承诺调起打印窗口。 | 可以用原生绘制或通过后台渲染 SVG、采用独立的导出后端。若为编辑或预览常驻 WebView，会重新引入该链路的开销；若只在导出时加载，则需单测导出依赖、内存和耗时。 |
| 中文与无障碍 | DOM、系统 WebView 与 CodeMirror 提供基础。语法隐藏、可编辑控件、候选窗、读屏和键盘焦点仍要实测。 | GPUI 有 `EntityInputHandler`、平台 IME 和 AccessKit；自绘控件需暴露角色、文本、选区和动作。块编辑器文档明确读屏未验证、表格单元格等语义未暴露。 |
| 发包和维护 | 有现成 bundler、签名文档、文件对话框和 updater 等。Linux WebKitGTK 和 Windows WebView2 版本与安装方式仍是发布条件。 | 可接 [cargo-packager](https://github.com/crabnebula-dev/cargo-packager) 等工具；GPUI 上游 README 标注仍在 1.0 之前并有破坏性变更。要锁版本，验证平台依赖、文件关联、安装、签名/公证和升级链路。 |
| 性能假设 | 不随应用捆绑浏览器，包体可较小；运行中 WebView 仍消耗资源。能否流畅主要取决于文档和渲染，不能以换壳推断。 | 有机会降低进程和空闲成本，把渲染安排在更窄的路径；自绘不保证更快。大量布局、图形资源、全文模型重建仍可解释卡顿。 |

参考：[Tauri 进程模型](https://v2.tauri.app/concept/process-model/)、[发行文档](https://v2.tauri.app/distribute/)、[CodeMirror 指南](https://codemirror.net/docs/guide/)、[CodeMirror 装饰与嵌入控件](https://codemirror.net/examples/decoration/)、[Wry `print`](https://docs.rs/wry/latest/wry/struct.WebView.html#method.print)、[GPUI 上游](https://github.com/zed-industries/zed/tree/main/crates/gpui)、[GPUI 输入示例](https://github.com/zed-industries/zed/blob/main/crates/gpui/examples/input.rs)、[GPUI 无障碍指南](https://github.com/zed-industries/zed/blob/main/crates/gpui/src/_accessibility.rs)、[GPUI Linux 平台源码](https://github.com/zed-industries/zed/tree/main/crates/gpui_linux)、[wgpu 图形后端源码](https://github.com/zed-industries/zed/blob/main/crates/gpui_wgpu/src/wgpu_context.rs)、[GPUI Kit](https://github.com/longbridge/gpui-kit)。[Zed 的三端打包 CI](https://github.com/zed-industries/zed/blob/main/.github/workflows/run_bundling.yml)覆盖目标硬件架构。它在长文本上的表现还来自 [Rope / SumTree 数据结构](https://zed.dev/blog/zed-decoded-rope-sumtree)和编辑器逻辑。上述事实是有利证据，轻墨仍需验证自己的编辑器和发行包。

### 可复用的编辑器，及它们的边界

- **GPUI 原生块编辑器。** [v0.4.0](https://github.com/wabzqem/gpui-kit-markdown-editor/releases/tag/v0.4.0) 是可验证的 Apache-2.0 候选，依赖 GPUI Kit 0.11。Kit 上游默认依赖固定的 `gpui-pre` 快照，原型要锁住整个依赖组合。编辑器支持原地表格、任务、嵌套列表、跨块选择、撤销、输入法和视口外顶层块裁剪。其[已知限制](https://github.com/wabzqem/gpui-kit-markdown-editor/blob/v0.4.0/README.md#known-limitations)包括：没有源码位置映射，保存可改变空段和列表松紧，长嵌套列表与长表格仍全量布局，变更事件没有范围摘要。该版本[公开 CI](https://github.com/wabzqem/gpui-kit-markdown-editor/blob/v0.4.0/.github/workflows/ci.yml)使用 Ubuntu 和虚拟显示，不能从这里得出 Windows、macOS 的中文输入结论。
- **Zorite 提供了更接近轻墨的原生参考。** [zorite-editor](https://github.com/packetThrower/zorite-editor)（所查版本 0.11.7，MIT）基于同一编辑状态提供 Markdown 显示和源码切换，可插入图片、表格和由应用提供的公式/图表控件；有[三端 CI](https://github.com/packetThrower/zorite-editor/blob/main/.github/workflows/ci.yml)。它用整篇 `String` 存内容，加载会规范化部分数学围栏，接入前须验证性能和原文保真。其宿主 [Zorite v0.15.0](https://github.com/packetThrower/zorite/releases/expanded_assets/v0.15.0) 提供实际下载参照：Apple Silicon `.dmg` 19.9 MB、Windows x64 安装器 16 MB、Linux x64 `.deb` 27.9 MB，包内功能各异，只比较下载体积。[历史问题 #60](https://github.com/packetThrower/zorite/issues/60) 还记录了约 200 KB 表格解析耗时约 9 秒的旧测试，说明原生 UI 也要验证复杂负载。这使 Zorite 成为 GPUI 原型优先评估的现有编辑器，GPUI Kit 块编辑器用于对照富编辑能力。
- **Zed 编辑器。** [GPUI 框架](https://github.com/zed-industries/zed/blob/main/crates/gpui/Cargo.toml)是 Apache-2.0；[Zed 的 `editor` crate](https://github.com/zed-industries/zed/blob/main/crates/editor/Cargo.toml)和 [Zed 的 `rope` crate](https://github.com/zed-industries/zed/blob/main/crates/rope/Cargo.toml)是 GPL-3.0-or-later。可以参考它的设计；直接使用相关代码要先确定轻墨的分发许可，也要评估工作区依赖。不能把 GPL 的应用编辑器当成 GPUI 自带组件。
- **MarkText Muya。** [架构](https://marktext.me/docs/dev/architecture)说明 Muya 不依赖 Electron API，发布版 [Muya 包](https://github.com/marktext/marktext/blob/v0.23.0/packages/muya/package.json)是 MIT。若要快速定位资源消耗，可以做一次 Tauri + Muya 对照；它的块模型、序列化、布局和 Web 兼容成本会跟着迁移，不能仅凭换壳把它定为正式内核。Tauri 主选 CodeMirror 6 做同一份文本上的交互；若原地表格与跨块操作难以稳定，再评估 AST/块视图适配的实现成本。

## 3. MarkText 卡顿证据与轻墨的设计要求

MarkText 的 [#5860](https://github.com/marktext/marktext/issues/5860) 报告 Windows 11、v0.23.0 下切换约 260 KB 文档的标签耗时 6–7 秒；[维护者](https://github.com/marktext/marktext/issues/5860#issuecomment-6358105253)在 macOS 开发构建发现多余布局，优化前后四个样本分别为 425–451 ms 和 289–328 ms，未复现 Windows 的秒级耗时。[#5115](https://github.com/marktext/marktext/issues/5115) 另有 Linux 旧版打开大文件慢的报告。公开资料能定位实验场景；用户实际遇到的瓶颈仍需拿文件或同型样本重测。MarkText [性能文档](https://marktext.me/docs/dev/performance)也建议分别测主进程和渲染进程。

两条路线共同约束：

1. **以原始 Markdown 为准。** 源码编辑器与富编辑共用修订版本。结构化命令尽量应用局部修改，并映射回文本范围；没有编辑的区域应保持原文。保真验收包含手工间距、列表格式、引用定义、YAML、换行、空行和不认识的语法。模式切换须保住光标和撤销。先用复杂表格往返验证最难的路径。
2. **先打开并可编辑正文。** 后台增量解析和布局，视口优先；长表格、代码、公式、图表和图片分别维护限额、延迟加载与缓存。需要全文上下文的引用、脚注等单独维护解析状态，不能把任意字节片段直接当完整 Markdown 渲染。文件监控、搜索和自动保存不阻塞输入。
3. **视口以外不做无界工作。** 标签页有缓存上限，图片有解码预算；取消过时的渲染和检索。压力很大时先暂停屏幕外的富渲染，给出可见说明并让用户按需加载；始终可切源码。完善大文件的定位、查找、编辑和保存，不能只追求首屏看起来快。

## 4. 用同一把尺做选型

使用 MarkText v0.23.0、Tauri 2 原型和锁定版本的 GPUI 原型做对照。三端均用 release 构建、同机同文档、固定字体与窗口、记录硬件/系统/WebView 或 GPU 后端。分别跑源码组和等功能富编辑组。富编辑最小切片包括标题和行内格式、跨块选区、可逐格编辑的表格、任务框、本地图片、公式或 Mermaid 的按需渲染、切换源码和输入法。在没有等功能的组别里，只能比较共同子集。若做 Muya 换壳实验，单独列数据。

| 样本 | 首轮目标（待原型校准） |
| --- | --- |
| 100–256 KB 日常笔记 | 标准工作流。测冷启动、首个可编辑画面、普通键入与光标反馈、滚动、重开、多标签切换。普通键入到绘制 p95 ≤ 33 ms。 |
| 1 MB 结构化文档 | 默认完整富编辑，无需切源码才流畅；开到可编辑 p95 ≤ 1.5 s，普通键入 p95 ≤ 50 ms。另测中英混排、嵌套列表、大表格、多围栏代码、公式与本地图。 |
| 5 MB 文档 | 首屏可编辑 p95 ≤ 3 s；远处块延迟布局，富编辑继续可用。长表格滚动和编辑单独测；压力大的重型组件按需加载。 |
| 10 MB 与压力样本 | 能打开、查找、编辑、保存和阅读。对超长单行、巨大表格、图片或 Base64 密集内容，允许明确的大文件模式和按块启用富渲染，不能卡死或悄悄丢内容。 |

记录冷启动、热打开、首次可编辑、键入/滚动帧时间、标签切换、空闲及峰值内存、连续开关 20 次的留存。空闲与峰值比较整应用进程（含 WebView 相关进程），同一平台固定内存口径；另记空闲 CPU、GPU 内存及打包依赖。首轮可沿用 100 KB 笔记稳定后约 150 MB 的整应用空闲预算，发布前按实测调整；macOS、Windows 默认安装包暂以 15 MB 为预算，Linux `.deb`、AppImage 和 Windows 离线 WebView2 版单列。冷启动建议至少 20 次，输入至少 200 个样本。

拼音候选窗与上屏、emoji 与 CJK 光标、表格单元格导航及撤销，用 macOS 拼音、Windows 微软拼音、Linux IBus / Fcitx5 真机检查，Linux 覆盖 Wayland 和 X11。另做语义与读屏检查、相对图片、外部修改、恢复以及三端安装运行验证。

**改选 GPUI 的门槛：** 三端同时通过真实输入、源码保真和编辑映射，有可行的 PDF/图表和发布路径；在相同功能下，至少一个关键瓶颈有清晰且可复现的优势。首轮可用「1 MB / 5 MB 组的打开或输入 p95，或整应用峰值内存改善约 25%，同时没有明显退化项」作为选型参考，再按真实数据调整。如果 Tauri 达标而 GPUI 在保真、IME 或发行上还有大块自研，先走 Tauri。若 Tauri 的关键负载过不了阈值，且 GPUI 同功能通过，优先选 GPUI。若两边都不过，先优化文档和布局路径，再做框架决定。

先把文件、保存、监听、恢复、性能样本做成与展示框架无关的 Rust/测试边界，同时实现两个小编辑切片。最终只保留验证胜出的生产前端。当前未构建原型，所有性能数值都是可验证的目标，三端最低系统版本待打包和运行实测确定。
