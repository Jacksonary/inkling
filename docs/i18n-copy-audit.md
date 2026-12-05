# 轻墨中文文案审计与国际化方案

日期：2026-12-02　｜　状态：中文文案第一轮修复已完成；`src/i18n.rs` 已落地，界面文案已接入中英双语；英文文案待审校与布局回归。

本文件由全量审计结果整理而来，记录已确认的术语、逐条修复清单和国际化改造要点。行号是审计时的快照；修复后可能有少量位移。

## 1. 已确认的产品命名

| 事项 | 定稿 | English（下一阶段） |
| --- | --- | --- |
| 三种视图 | 实时预览 / 源码 / 阅读 | Live Preview / Source / Reading |
| 第三种只读视图 | 阅读 | Reading |
| 崩溃恢复数据 | 恢复副本 | Recovery Copy |
| 版本措辞 | 应用内「此版本」；下载页/README「试用版」 | This build / Trial build |
| 另存动作 | 另存为… | Save As… |
| 标签 / 侧栏 / 宽度 | 标签页 / 侧边栏 / 正文宽度 | Tab / Sidebar / Content Width |
| 品牌 | 中文「轻墨」，英文「Inkling」；文案中不混用 | Inkling |
| 语言切换 | 跟随系统 / 简体中文 / English；首版重启生效 | System / Simplified Chinese / English |

## 2. 审计统计

- 审阅用户可见字符串约 1,150 条（含跨模块重复）。
- 确认问题 276 条：高 23 / 中 172 / 低 81。
- 国际化改造风险点 179 条。
- 修复后 `cargo test --locked -- --test-threads=1`：556 passed，0 failed，2 ignored；`cargo test --release --locked`：541 passed，0 failed，2 ignored。

| 模块 | 审阅 | 问题 | 高 / 中 / 低 |
| --- | ---: | ---: | --- |
| app.rs 工作区/冲突 | 54 | 23 | 1 / 16 / 6 |
| app.rs 启动/文件 | 40 | 18 | 1 / 12 / 5 |
| 侧边栏/搜索 | 66 | 23 | 2 / 13 / 8 |
| 命令/标题栏/菜单 | 145 | 24 | 0 / 12 / 12 |
| app.rs 图片/查找/面板 | 136 | 39 | 4 / 21 / 14 |
| 工作区/文档 | 105 | 30 | 3 / 18 / 9 |
| app.rs 设置/菜单 | 122 | 20 | 2 / 10 / 8 |
| editor 子模块/表格/图片 | 99 | 45 | 6 / 35 / 4 |
| 打包/README | 209 | 19 | 0 / 13 / 6 |
| 阅读/渲染/CLI | 126 | 26 | 3 / 17 / 6 |
| editor.rs | 45 | 9 | 1 / 5 / 3 |

## 3. 术语表（中文定稿 / English 占位）

| 概念 | 统一中文 | English |
| --- | --- | --- |
| 三种视图 | 实时预览 / 源码 / 阅读 | Live Preview / Source / Reading |
| 标签 | 标签页 | Tab |
| 侧栏 | 侧边栏 | Sidebar |
| 工作区 | 工作区 | Workspace |
| 内容对象 | 笔记 / 文件 / 文档（按上下文） | Note / File / Document |
| 恢复数据 | 恢复副本 | Recovery Copy |
| 宽度/字体 | 正文宽度 / 正文字体 / 正文字号 | Content Width / Body Font / Font Size |
| 外观/主题 | 外观（分区）/ 主题（设置项） | Appearance / Theme |
| 命令入口 | 命令面板 / 快速打开 / 最近文件 | Command Palette / Quick Open / Recent Files |
| 查找/搜索 | 查找、替换（文内）/ 搜索（跨文件） | Find / Replace / Search in Files |
| 模式 | 专注模式 / 打字机模式 | Focus Mode / Typewriter Mode |
| 导航 | 大纲 / 书签 | Outline / Bookmark |
| 表格 | 表格编辑器 / 单元格 / 表头 / 行 / 列 | Table Editor / Cell / Header / Row / Column |
| 图片 | 替代文本 / 图片属性 | Alt Text / Image Properties |
| 提示块 | 标注（备注 / 提示 / 重要 / 警告 / 谨慎） | Callout (Note / Tip / Important / Warning / Caution) |
| 另存 | 另存为… | Save As… |
| 平台删除 | 移到废纸篓… / 移到回收站… | Move to Trash… / Move to Recycle Bin… |
| 平台定位 | 在访达中显示 / 在文件资源管理器中显示 / 在文件管理器中显示 | Reveal in Finder / Show in File Explorer / Show in File Manager |
| 标题级别 | 一级标题…六级标题 | Heading 1…Heading 6 |
| 任务列表 | 任务列表 / 任务 | Task List / Task |

### 文案规范

- 中文用全角标点，省略号用 `…`；`「」` 用于界面元素/命令名，`“”` 用于用户输入和文件名。
- 按钮不加句号；错误提示 = 短标题（发生了什么）+ 正文（原因 + 下一步），正文最多两句。
- 不把内部词暴露给用户：补丁、快照、会话、围栏、字节偏移、普通文件、组件、符号链接。
- 菜单/按钮优先用动作短语；命令面板的表格命令保留“表格”关键词，便于搜索。
- macOS 快捷键按 `⌃⌥⇧⌘` 顺序显示；Windows/Linux 用 `Ctrl+Shift+…`。

## 4. 逐文件修复清单

说明：下表按审计条目整理。修复时对同文件的重复出现、同类平台分支、测试专用副本和相邻字符串一并处理，因此实际改动略多于本表；保留原案或未采纳的条目已在状态列标明。

### 修复时额外统一的项

- **Zorite 富编辑器 Labels 全部补齐**：Cut/Copy/Paste/Math copy/Turn into/Text/Heading 1–3/Bulleted list/Numbered list/To-do/Quote/Callout/Code block/Math block/Edit properties/Delete property/Delete image，不再回落到英文默认值。
- **Callout 标签**：Note/Tip/Important/Warning/Caution → 备注/提示/重要/警告/谨慎（编辑器与阅读视图两处）。
- **平台术语三分支**：在访达中显示 / 在文件资源管理器中显示 / 在文件管理器中显示；移到废纸篓 / 移到回收站。
- **表格命令保留“表格”关键词**：在表格下方插入行、在表格右侧插入列、删除当前表格行/列、当前表格列左对齐/居中/右对齐，兼顾命令面板搜索。
- **恢复数据统一“恢复副本”**：标题、错误、README 中的自动草稿/恢复草稿/恢复快照全部收口。
- **标题级别**：大纲无障碍名称改为“一级标题…六级标题”，不再是“2级标题”。
- **包装说明**：Linux/Windows 本地试用包 README 改为中文；Linux 桌面项 `Name[zh_CN]` 统一为“轻墨”。

### README.md

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 20 | low | \| 操作 \| macOS / Windows・Linux \| | \| 操作 \| macOS / Windows / Linux \|（已修复） |
| 27 | medium | 右上角图标可切换原地编辑、源码、阅读和专注模式 | 右上角图标可切换实时预览、源代码、阅读和专注四种模式（已修复） |
| 27 | medium | 可编辑文件、拖入打开、快速打开和正文搜索共用 Markdown（\`.md\`、\`.markdown\`、\`.mdown\`、\`.mkd\`、\`.mkdn\`）与纯文本（\`.txt\`、\`.text\`）允许列表。 | 可编辑文件、拖入打开、快速打开和正文搜索使用同一份支持格式列表：Markdown（\`.md\`、\`.markdown\`、\`.mdown\`、\`.mkd\`、\`.mkdn\`）和纯文本（\`.txt\`、\`.text\`）。（已修复） |
| 27 | medium | 检测到文件已经被外部更改时会拒绝原位写入，并保留当前编辑供另存。 | 检测到文件已被其他程序修改时，会拒绝写回原文件，并保留当前编辑供另存。（已修复） |
| 27 | medium | 自动保存会延迟写回有文件名的笔记，同时写入安全恢复快照；未命名草稿或与原文件冲突的内容会在下次启动时静默恢复为未保存标签，不再显示常驻的恢复选择栏。 | 自动保存会延迟写回已有文件名的笔记，同时生成一份自动恢复副本；未命名草稿或与原文件冲突的内容会在下次启动时自动恢复为未保存的标签页，不再显示常驻的恢复选择栏。（已修复） |
| 29 | medium | 短小的普通笔记可以使用 Zorite 原地排版 | 短小的普通笔记可以使用 Zorite 的所见即所得排版（已修复） |
| 29 | medium | 遇到 Zorite 不能保真打开的内容时会回到源码。 | 遇到 Zorite 无法完整呈现的内容时，会自动回退到源代码模式。（已修复） |
| 45 | medium | 并直接运行解包后的程序完成 HTML、PDF headless export。 | 并直接运行解包后的程序，完成 HTML、PDF 无界面导出。（已修复） |
| 51 | low | 发布形态仍是本机试用包：macOS 只做 ad-hoc 签名且未公证，Windows 未签名且没有安装器，Linux tar 包依赖系统 glibc、字体和 Wayland/X11/图形运行库；运行时需要可用的 GUI 会话。 | 当前发布形态仍为本地试用包：macOS 只做 ad-hoc 签名且未公证，Windows 未签名且没有安装器，Linux tar 包依赖系统 glibc、字体以及 Wayland/X11/图形运行库；运行时需要可用的 GUI 会话。（已修复） |
| 62 | low | [macOS](scripts/bundle-macos.sh)、[Linux](scripts/bundle-linux.sh)和[Windows](scripts/bundle-windows.ps1) 打包脚本只能在对应原生系统运行。 | [macOS](scripts/bundle-macos.sh)、[Linux](scripts/bundle-linux.sh) 和 [Windows](scripts/bundle-windows.ps1) 打包脚本只能在对应的原生系统上运行。（已修复） |

### docs/completion-checklist.md

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 1 | low | 轻墨正式版完成清单 | 轻墨发布前完成清单（已修复） |

### docs/gpui-spike.md

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 1 | low | GPUI 试验记录 | GPUI 技术试验记录（已修复） |

### scripts/bundle-linux.sh

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 175 | medium | Name[zh_CN]=轻墨 | Name[zh_CN]=轻墨（已修复） |
| 238 | low | 启动：%s [FILE.md] | 运行：%s [FILE.md]（已修复） |
| 245 | medium | 轻墨 $version — Linux $host_arch local trial package | 轻墨 $version — Linux $host_arch 本地试用包（已修复） |

### scripts/bundle-macos.sh

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 54 | medium | Apple Silicon arm64 是当前支持目标；检测到 $host_arch。 | 当前仅支持 Apple Silicon（arm64），检测到 $host_arch。（已修复） |
| 69 | medium | 无法从 Cargo.toml 读取 package version。 | 无法从 Cargo.toml 读取版本号。（已修复） |
| 155 | medium | Bundle identifier 只能包含字母、数字、点和连字符，且不能以点开头、结尾或包含连续点：$bundle_id | Bundle ID 只能包含字母、数字、点和短横线，不能以点开头或结尾，也不能包含连续的点：$bundle_id（已修复） |
| 160 | medium | artifact 名称不能包含斜杠或以点开头：$artifact_name | 归档名称不能包含斜杠或以点开头：$artifact_name（已修复） |

### src/app.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 224 | medium | 外观偏好路径不是普通文件 | 外观设置文件异常，无法保存。请检查应用数据目录。（已修复） |
| 230 | low | 外观偏好文件过大 | 外观设置文件过大，无法保存。请检查应用数据目录。（已修复） |
| 238 | medium | 外观偏好路径不是普通文件或文件过大 | 外观设置文件异常，无法保存。请检查应用数据目录。（已修复） |
| 308 | low | 找不到应用数据目录 | 找不到应用的数据目录，无法保存外观设置。（已修复） |
| 319 | medium | 外观偏好版本高于当前应用支持的版本 | 外观设置由更高版本的轻墨保存，本次未写入。（已修复） |
| 675 | medium | 当前文档无法定位原表格：{error} | 找不到对应的表格，可能已被修改或删除。（已修复） |
| 678 | high | 表格起点已从 {base_offset} 移到 {} | 表格位置已发生变化，请重新打开表格编辑器后再试。（已修复） |
| 684 | medium | 表格内容已在表格编辑器之外改变 | 表格内容已在其他位置被修改，请重新打开表格编辑器。（已修复） |
| 687 | medium | 补丁范围越过了当前表格边界 | 修改范围超出当前表格，请重新打开表格编辑器。（已修复） |
| 690 | medium | 补丁的原始字节与文档不再匹配 | 表格内容已变化，无法应用这次修改。（已修复） |
| 695 | medium | 补丁产生的表格无法解析：{error} | 修改后的表格格式有误，无法保存。（已修复） |
| 1257 | low | 宽度 px，留空为原始宽度 | 宽度（px），留空则使用原始宽度（已修复） |
| 1456 | medium | 上次未保存的内容未能恢复：{error}\\n\\n请检查应用数据目录的权限或磁盘状态后重启。 | 上次未保存的内容未能恢复：{error}\\n\\n请检查磁盘空间与应用数据目录权限，然后重启轻墨。（已修复） |
| 1549 | low | 好 | 确定（已修复） |
| 1737 | low | 已保护原文件 | 原文件未被覆盖（已修复） |
| 1738 | medium | 编辑器载入时调整了文本格式。磁盘原件未被覆盖，请使用「另存」。 | 编辑器载入时调整了文本格式。为避免覆盖磁盘上的原文件，请使用「文件 > 另存为…」保存。（已修复） |
| 2077 | medium | 当前编辑仍保留在窗口中，但暂时无法写入恢复草稿：{error}\\n\\n请检查磁盘空间和应用数据目录权限，稍后继续编辑会重试。 | 当前编辑内容仍保留在编辑器中，但暂时无法写入恢复副本：{error}\\n\\n请检查磁盘空间和应用数据目录权限，稍后继续编辑会自动重试。（已修复） |
| 2148 | medium | 旧的恢复草稿暂时无法删除：{error}\\n\\n请检查应用数据目录权限；当前文档内容不受影响。 | 旧的恢复副本暂时无法删除：{error}\\n\\n请检查应用数据目录权限，当前文档内容不受影响。（已修复） |
| 2456 | medium | 保存后再关闭，或明确放弃这次更改。 | 保存后再关闭，或放弃这次更改。（已修复） |
| 2457 | medium | 放弃 | 不保存（已修复） |
| 2533 | medium | 自动草稿写入失败，窗口保持打开。请检查磁盘空间和应用数据目录权限，或先另存副本后再退出。 | 恢复副本写入失败，窗口保持打开。请检查磁盘空间和应用数据目录权限，或先另存为…后再退出。（已修复） |
| 2553 | medium | 仍有内容未能写回文件或自动草稿，窗口保持打开。请先保存或另存副本，再重试退出。 | 仍有内容未能保存到文件或恢复副本，窗口保持打开。请先保存或另存为…，再重试退出。（已修复） |
| 2573 | low | 打开笔记或纯文本 | 打开笔记或文本文件（已修复） |
| 2589 | low | 无法选择文件 | 无法打开文件选择器（已修复） |
| 2705 | medium | {} 不再是可读取的文件夹。 | 目标文件夹已不存在或无法读取：{}（已修复） |
| 2716 | medium | 无法读取 {}：{error}\\n\\n请检查文件夹是否存在以及当前用户是否有读取权限。 | 无法读取 {}：{error}\\n\\n请确认文件夹存在，且你有读取权限。（已修复） |
| 2744 | medium | 请先完成当前输入法候选输入，再重新切换工作区。 | 请先完成输入法正在进行的输入，再切换工作区。（已修复） |
| 2788 | medium | 切换工作区前处理未保存的更改 | 切换工作区（已修复） |
| 2790 | medium | 丢弃未保存更改 | 全部不保存（已修复） |
| 3072 | high | 旧工作区的自动恢复草稿未能安全清理：{error}\\n\\n原工作区和文档仍保持打开。请检查应用数据目录权限后重试。 | 无法清除旧工作区的恢复副本：{error}\\n\\n原工作区和文档仍保持打开。请检查磁盘空间和文件夹权限后重试。（已修复） |
| 3445 | medium | 无法读取 {}：{error}\\n\\n请检查文件是否存在以及当前用户是否有读取权限。 | 无法读取 {}：{error}\\n\\n请确认文件存在，且你有读取权限。（已修复） |
| 3600 | low | 保存位置选择失败：{error}\\n\\n当前内容仍保留在编辑器中，请重试或另存副本。 | 无法打开保存对话框：{error}\\n\\n当前内容仍保留在编辑器中，请重试或另存为…。（已修复） |
| 3788 | medium | 无法自动写回「{}」：{error}\\n\\n当前编辑仍在窗口中。请检查文件权限和磁盘空间，或另存副本。 | 无法自动保存「{}」：{error}\\n\\n修改内容仍保留在编辑器中。请检查文件权限和磁盘空间，或另存为…。（已修复） |
| 3796 | medium | 「{}」的更改尚未写入磁盘：{error}\\n\\n请检查文件权限、磁盘空间或保存位置，也可以另存副本。 | 无法保存「{}」：{error}\\n\\n请检查文件权限、磁盘空间或保存位置，也可以另存为…。（已修复） |
| 4067 | medium | 只打开 http、https、mailto 外部链接 | 仅支持打开 http、https 或 mailto 链接（已修复） |
| 4402 | medium | 模糊打开文件；Markdown 中可输入 # 查找标题 | 搜索文件；在 Markdown 文档中输入 # 可查找标题（已修复） |
| 4403 | low | 最近打开的文件 | 搜索最近打开的文件（已修复） |
| 4539 | low | 同目录文件 | 同目录文件（保留原案） |
| 4637 | medium | 本次修改已生效，但无法保存到磁盘，重启后可能丢失：{error} | 本次修改已生效，但无法写入配置文件，重启后可能丢失：{error}（已修复） |
| 4684 | medium | 启动设置未完整保存 | 启动恢复设置未保存（已修复） |
| 4686 | low | 本次修改已生效，但无法完整保存到磁盘，重启后的行为可能不符合预期：{error} | 本次修改已生效，但无法写入配置文件，重启后的启动方式可能不符合预期：{error}（已修复） |
| 4871 | medium | {} 中找不到锚点 #{anchor} | 在“{}”中找不到标题 #{anchor}。（已修复） |
| 5167 | medium | 图片源码已在别处修改；为避免覆盖新内容，没有写入过期属性。 | 图片的 Markdown 已在别处修改；为避免覆盖新内容，本次属性修改未写入。（已修复） |
| 5233 | medium | 一次只能拖入一个文件夹，或拖入笔记、纯文本与本地图片。 | 无法同时拖入文件夹和文件，请分开拖入。（已修复） |
| 5273 | medium | 请先新建并保存笔记，再把图片放入文档资源目录。 | 请先新建并保存一篇笔记，再拖入图片。（已修复） |
| 5451 | low | 已导入 {count} 张图片，但链接未插入：{error} | 已导入 {count} 张图片，但未能插入图片链接：{error}（已修复） |
| 5459 | low | 导入图片失败 | 无法导入图片（已修复） |
| 5505 | medium | 目标标签已经关闭，图片资源仍保留在原文件中 | 目标标签页已关闭，图片已导入，但无法插入链接（已修复） |
| 5731 | medium | 「{}」已不在磁盘上 | “{}”已被移动或删除（已修复） |
| 5732 | high | 原文件可能被移动或删除。当前标签中的内容已保留，可以使用「另存副本」保存。 | 文件可能已被移动或删除。标签页中的内容已保留，可使用“另存为…”保存。（已修复） |
| 5739 | medium | 无法读取「{}」的磁盘版本 | 无法读取“{}”的最新内容（已修复） |
| 5779 | medium | 请选择如何处理。默认保留当前编辑；另存副本不会覆盖磁盘上的版本；重新载入会丢弃本地未保存的编辑，且无法撤销。 | 请选择如何处理。默认保留当前编辑；“另存为…”不会覆盖磁盘上的文件；“重新加载”会丢弃尚未保存的本地编辑，且无法撤销。（已修复） |
| 5788 | low | 重新载入 | 重新加载（已修复） |
| 5789 | medium | 另存副本 | 另存为…（已修复） |
| 6024 | low | 命令面板搜索 | 搜索命令（已修复） |
| 6325 | medium | 外观已设为{}，但保存偏好失败：{error} | 外观已设为{}，但保存设置失败：{error}（已修复） |
| 6685 | high | 表格补丁已过期 | 表格内容已在别处修改（已修复） |
| 6687 | high | 表格内容已在别处修改；已关闭表格编辑器，未应用过期补丁：{error} | 表格内容已在别处修改，表格编辑器已关闭，本次修改未保存：{error}（已修复） |
| 6707 | medium | 当前光标不在可编辑表格中：{error} | 请将光标放在表格内，再打开表格编辑器。（已修复） |
| 6727 | high | 表格会话已经失效 | 表格编辑器已失效，请重新打开表格（已修复） |
| 6742 | medium | 编辑器没有同步接受表格补丁 | 表格修改未能写入，请重试（已修复） |
| 6788 | medium | 表格当前快照无法解析：{error} | 无法读取当前表格：{error}（已修复） |
| 6859 | medium | {patch_error}；完整表格同步也失败：{sync_error} | 保存表格失败：{patch_error}；同步整张表格也失败：{sync_error}（已修复） |
| 6877 | medium | 表格活动单元格未写入 | 表格修改未保存（已修复） |
| 6970 | low | 输入要查找的文字 | 输入要查找的内容（已修复） |
| 6980 | low | “{query}”没有匹配 | 未找到“{query}”（已修复） |
| 7038 | low | 已替换 1 处，可撤销 | 已替换 {count} 处，可撤销（已修复） |
| 7150 | medium | 请先打开文件夹，再在工作区新建文件。 | 请先打开工作区，再新建文件。（已修复） |
| 7369 | medium | 未保存的恢复副本不能移动原文件；请先另存。 | 未保存的恢复副本不能移动原文件；请先“另存为…”。（已修复） |
| 7477 | medium | 无法回收文件 | 无法移到废纸篓（已修复） |
| 7478 | medium | 未保存的恢复副本没有可回收的原文件。 | 未保存的恢复副本没有对应的原文件，无法移到废纸篓。（已修复） |
| 7679 | low | {title} · ↑↓ 选择 · ↵ 打开 · Esc 关闭 | {title} · ↑↓ 选择 · Enter 打开 · Esc 关闭（已修复） |
| 7681 | low | 正在读取最近文件… | 正在加载最近文件…（已修复） |
| 7697 | low | 正在读取最近打开的文件… | 正在加载最近文件…（已修复） |
| 7699 | medium | 当前文档没有匹配的标题锚点 | 当前文档中没有匹配的标题（已修复） |
| 7855 | medium | 图片加载失败 | 图片加载失败，请确认图片文件仍然存在。（已修复） |
| 7857 | low | 正在载入图片… | 正在加载图片…（已修复） |
| 7957 | low | 清除宽度 | 恢复原始宽度（已修复） |
| 8024 | low | 显示宽度（px，16–4096；留空恢复原始宽度） | 显示宽度（px，16–4096；留空则恢复原始宽度）（已修复） |
| 8034 | low | 请输入 16–4096 的整数，或留空。 | 请输入 16–4096 之间的整数，或留空。（已修复） |
| 8281 | low | 恢复上次会话 | 恢复上次会话（保留原案） |
| 8316 | medium | 恢复工作区、标签页和写作模式。未保存的草稿仍会恢复。 | 恢复工作区、标签页，以及专注模式与打字机模式。未保存的草稿仍会恢复。（已修复） |
| 8335 | low | 查看键盘快捷键 | 查看快捷键（已修复） |
| 8667 | low | 命令 · ↑↓ 选择 · ↵ 执行 · Esc 关闭 · {}/{} | ↑↓ 选择 · ↵ 执行 · Esc 关闭 · {}/{}（已修复） |
| 8759 | low | {title}，未保存 | {title}，有未保存的更改（已修复） |
| 8806 | medium | 关闭标签 | 关闭标签页（已修复） |
| 8841 | high | 折叠大纲 / 展开大纲 | 折叠此标题 / 展开此标题（已修复） |
| 8845 | medium | {}级标题：{} | 二级标题（按 heading.level 生成一至六级）（已修复） |
| 8906 | medium | 第 {line} 行，{}级标题：{} | 二级标题（按 heading.level 生成一至六级）（已修复） |
| 9177 | low | 文档大纲 · {heading_count} | 文档大纲 · {heading_count} 个标题（已修复） |
| 9221 | low | 当前文档标题 | 文档标题列表（已修复） |
| 9304 | medium | 暂不支持此文件格式: {format} | 暂不支持打开此文件（{format}）（已修复） |
| 9396 | medium | 独立表格视图 | 表格编辑器（已修复） |
| 9402 | low | Tab / Shift-Tab 切换单元格 · Enter 切换行 · Esc 返回 | Tab / Shift+Tab 切换单元格 · Enter 上/下一行 · Esc 返回（已修复） |
| 9995 | medium | 目标已存在；不会覆盖 | 目标位置已有同名文件，请更换名称后重试。（已修复） |
| 10119 | medium | 目标笔记在导入期间发生修改；未把链接放到过期位置 | 笔记内容已发生变化，图片链接未插入，请重试。（已修复） |
| 10614 | medium | 关闭标签 | 关闭标签页（已修复） |
| 10630 | low | 在文件中搜索… | 在文件中搜索…（保留原案） |
| 10658 | high | 原地编辑 | 实时预览（已修复） |
| 10664 | medium | 显示/隐藏侧栏 | 显示/隐藏侧边栏（已修复） |

### src/app/commands.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 276 | low | 关闭标签 | 关闭标签页（已修复） |
| 300 | low | 按名称快速打开文件… | 快速打开文件…（已修复） |
| 306 | low | 最近打开的文件… | 最近文件…（已修复） |
| 312 | medium | 跟随光标处的链接 | 打开光标处的链接（已修复） |
| 336 | low | 在文档中查找和替换 | 查找和替换…（已修复） |
| 444 | medium | 表格：插入行 | 在表格下方插入行（已修复，保留“表格”便于搜索） |
| 456 | medium | 表格：插入列 | 在表格右侧插入列（已修复，保留“表格”便于搜索） |
| 498 | medium | 图片替代文本与宽度… | 图片属性…（已修复） |
| 540 | low | 外观：跟随系统 | 外观：跟随系统（保留，与外观分组一致） |
| 570 | low | 切换行书签 | 切换当前行书签（已修复） |
| 588 | medium | 显示/隐藏侧栏 | 切换侧边栏（已修复） |
| 606 | medium | 原地编辑模式 | 实时预览（已修复） |
| 624 | medium | 切换写作字体 | 切换正文字体（已修复） |
| 642 | medium | 加宽写作栏 | 增加正文宽度（已修复） |

### src/app/header.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 198 | low | 源码 | 源码（保留；与工具栏标签一致） |
| 259 | low | 隐藏文件侧栏 | 隐藏侧边栏（已修复） |
| 401 | low | 专注模式 · ⌘⇧F | 专注模式 · ⇧⌘F（已修复） |
| 410 | low | 隐藏文件侧栏 · ⌘⇧B | 隐藏侧边栏 · ⇧⌘B（已修复） |

### src/app/image_delete.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 83 | high | 无法回收图片文件 | 无法移到废纸篓（已修复） |
| 135 | low | 图片链接已恢复，可从系统{}恢复文件。<br><br>{error} | 图片链接已恢复，可从系统的废纸篓中恢复文件。<br><br>{error}（已修复） |
| 302 | medium | 图片路径无效 | 无法确定图片的位置（已修复） |
| 304 | medium | 原图片目录已变更 | 图片原来的文件夹已不存在或已更改（已修复） |
| 308 | medium | 原图片路径已被占用 | 原位置已被其他文件占用（已修复） |

### src/app/navigation.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 119 | medium | 链接没有目标 | 链接缺少目标地址（已修复） |
| 134 | medium | 文档内链接缺少锚点 | 文档内链接没有指定标题（已修复） |
| 141 | high | 当前文档没有锚点 #{fragment} | 当前文档中找不到标题“{fragment}”（已修复） |
| 145 | medium | 请先保存当前笔记，才能解析相对链接 | 请先保存当前笔记，再打开此链接（已修复） |

### src/app/preferences.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 191 | medium | 写入偏好路径不是普通文件 | 设置文件不是普通文件，无法保存（已修复） |
| 197 | low | 写入偏好文件过大 | 设置文件过大，无法保存（已修复） |
| 205 | medium | 写入偏好路径不是普通文件或文件过大 | 设置文件不是普通文件或已过大，无法保存（已修复） |
| 275 | low | 找不到应用数据目录 | 找不到应用数据文件夹（已修复） |
| 286 | medium | 写入偏好版本高于当前应用支持的版本 | 设置文件来自较新版本的轻墨，请升级后再试（已修复） |
| 292 | medium | 写入偏好文件格式无效，未覆盖原文件 | 设置文件无法识别，未覆盖原文件（已修复） |

### src/app/sidebar.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 1092 | low | 设置 ({shortcut}) | 设置（{shortcut}）（已修复） |
| 1450 | medium | 在文件中搜索 | 搜索文件名与正文（已修复） |
| 1496 | low | 打开工作区文件夹 | 打开文件夹（已修复） |
| 1585 | medium | 行书签 | 书签列表（已修复） |

### src/app/sidebar_menu.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 106 | medium | 关闭其他 | 关闭其他标签页（已修复） |
| 107 | low | 在工作区中定位 | 在侧边栏中显示（已修复） |
| 445 | low | 文件操作 | 文件操作 / 标签页操作（已修复） |
| 848 | medium | 无法回收文件 | 无法移到废纸篓（已修复） |
| 898 | medium | 请先保存该项目中打开的文件。 | 请先保存工作区内打开的文件。（已修复） |
| 1085 | medium | 确认 | 移到废纸篓（已修复） |

### src/app/sidebar_search.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 660 | low | 返回文件浏览 | 返回文件列表（已修复） |
| 728 | low | {}，文件名匹配，打开文件 | {}，文件名匹配，按回车打开（已修复） |
| 812 | medium | 名 | 文件名（已修复） |
| 901 | low | 结果达到限制；已检查 {} 个文件 | 已达到结果数量上限，仅显示部分结果；已检查 {count} 个文件（已修复） |

### src/assets.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 30 | medium | 只能导入普通图片文件 | 只能导入图片文件（不支持文件夹或快捷方式）（已修复） |
| 33 | medium | 图片超过 128 MiB | 图片超过 128 MiB，请压缩或缩小后重试（已修复） |
| 38 | medium | 图片缺少可识别的扩展名 | 无法识别图片格式，请使用 PNG、JPEG、WebP 或 GIF（已修复） |
| 105 | high | 文档路径缺少文件名 | 无法确定文档位置，请先保存文档后再插入图片（已修复） |
| 113 | high | 文档所在位置不是文件夹 | 无法确定文档所在文件夹，请检查文档保存位置（已修复） |
| 197 | medium | 图片目录位置被其他文件占用 | 无法创建图片文件夹：同名位置已被其他文件占用（已修复） |
| 222 | high | 图片目录超出文档文件夹 | 图片文件夹必须位于文档所在文件夹内，已取消导入（已修复） |
| 317 | medium | 无法分配唯一的图片文件名 | 无法保存图片，请稍后重试（已修复） |
| 323 | medium | 图片不在文档文件夹中 | 图片必须保存在文档所在的文件夹中（已修复） |
| 325 | medium | 图片相对路径无效 | 图片保存路径无效，请检查文档位置后重试（已修复） |
| 332 | medium | 图片路径不是 UTF-8 | 图片路径包含无法识别的字符，请重命名文件后重试（已修复） |
| 358 | medium | 图片扩展名无效 | 无法识别图片格式，请使用常见的图片格式（已修复） |
| 366 | medium | 不支持该图片格式 | 不支持该图片格式，请使用 PNG、JPEG、WebP 或 GIF（已修复） |

### src/document.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 98 | medium | 文件包含 NUL 字符 | 文件包含无法识别的空字符，可能不是文本文件（已修复） |
| 116 | medium | 试验版不支持单独的 CR 换行 | 此版本暂不支持仅使用 CR 换行的文件（已修复） |
| 123 | high | 试验版不修改混用 LF 和 CRLF 的文件 | 文件混用了两种换行符（LF 与 CRLF），此版本不会修改（已修复） |
| 262 | high | 编辑器载入时调整了公式围栏，请另存副本 | 载入时调整了公式块格式，无法直接保存；请另存为…（已修复） |
| 276 | medium | 原文件为只读，请另存副本 | 原文件为只读，请另存为其他文件（已修复） |
| 298 | low | 没有文件名 | 请选择一个文件名（已修复） |
| 424 | low | 请选择普通文件 | 请选择普通文件，不支持符号链接或特殊文件（已修复） |
| 430 | medium | 试验版最多打开 32 MiB 的文件 | 单个文件最大支持 32 MiB（已修复） |
| 445 | low | 文件读取时超过 32 MiB | 文件超过 32 MiB，无法打开（已修复） |
| 452 | low | 文件在读取期间被替换，请随后重试 | 文件在读取期间被替换，请稍后重试（已修复） |
| 470 | medium | 磁盘上的目标已变化，请另存副本 | 目标已在磁盘上发生变化，请另存为…（已修复） |
| 474 | medium | 磁盘上的文件已变化，请另存副本 | 文件已在磁盘上发生变化，请另存为…（已修复） |
| 521 | medium | 另存请选择一个尚不存在的文件名 | 该文件名已存在，请换一个名称（已修复） |

### src/editor.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 2665 | medium | 打开单元格编辑器 | 打开表格编辑器…（已修复） |
| 2668 | low | 复制行 | 插入副本行（已修复） |
| 2675 | low | 条纹样式 | 斑马纹样式（已修复） |
| 2682 | high | Cut / Copy / Paste / Turn into / Text / Heading 1–3 / Bulleted list / Numbered list / To-do / Quote / Callout / Code block / Math block / Edit properties / Delete property / Delete image | 剪切 / 复制 / 粘贴 / 转换为 / 正文 / 标题 1 / 标题 2 / 标题 3 / 无序列表 / 有序列表 / 待办事项 / 引用 / 标注 / 代码块 / 公式块 / 编辑属性 / 删除属性 / 删除图片（手工修复（补齐 Zorite Labels）） |
| 6640 | medium | 图片（插入图片时写入的默认 alt） | 空 alt：![]()（推荐）；如需占位，用可本地化的默认替代文本，而不是硬编码「图片」（未采纳（涉及渲染逻辑，非单纯文案）） |
| 7854 | low | 粘贴剪贴板图片 | 粘贴图片（已修复） |
| 10445 | medium | 无法解析表格；可切回源码编辑 | 表格无法解析，请切换到源码模式（已修复） |
| 11087 | medium | 正在绘制 {block.label}…（Mermaid / PlantUML / Markmap） | 正在绘制 Mermaid 图表… / 正在绘制 PlantUML 图表… / 正在绘制 Markmap 思维导图…（未采纳（涉及渲染逻辑，非单纯文案）） |
| 11091 | medium | 正在载入图片：{block.label} | 无替代文本时：正在载入图片…；有替代文本时：正在载入图片：{替代文本}（未采纳（涉及渲染逻辑，非单纯文案）） |

### src/editor/accessibility.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 38 | medium | 轻墨 Markdown 源码编辑器 | 轻墨 Markdown 源码编辑器（已修复） |
| 46 | medium | Read-only Markdown document. Only on-screen text is exposed here. | 只读 Markdown 文档，仅提供屏幕上可见的内容（已修复） |
| 382 | medium | Only on-screen text is exposed. Some text was omitted from the accessibility tree. | 仅提供屏幕上可见的内容，部分文本未包含在内（已修复） |
| 416 | high | Row {}, column {} | 第 {} 行，第 {} 列（已修复） |

### src/editor/native_blocks.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 1300 | medium | 图片 | 未命名图片（已修复） |

### src/editor/native_markup.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 110 | medium | Note | 备注（手工修复（5 个 callout）） |

### src/main.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 59 | medium | 拒绝覆盖已有文件：{} | 输出文件已存在，未覆盖：{}（已修复） |
| 66 | medium | 导出失败：{error} | 导出失败：{本地化原因}。请检查输入文件和输出路径后重试。（未采纳（保留 {error}）） |

### src/media_remote.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 32 | medium | HTTPS image request failed: {error} | 网络图片下载失败：{error}（已修复） |
| 40 | low | remote image redirected away from HTTPS | 图片链接被重定向到非 HTTPS 地址（已修复） |
| 50 | medium | remote image exceeds the 32 MiB fetch budget | 图片超过 32 MiB 的加载上限（已修复） |
| 67 | low | remote image response was empty | 服务器返回了空内容（已修复） |
| 81 | high | Reading accepts remote images only over HTTPS | 阅读模式仅支持通过 HTTPS 加载网络图片（已修复） |
| 91 | medium | remote image URL contains invalid characters | 图片链接包含无效字符（已修复） |
| 102 | low | remote image URL has an invalid host | 图片链接的主机名无效（已修复） |

### src/reader.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 1251 | low | {label}。点击切换显示。 | 按回车展开或收起详情。（已修复） |
| 1344 | low | 任务完成状态 | 任务：{text}（已修复） |
| 1925 | low | 来源: {} | 来源：{}（已修复） |
| 2012 | medium | 来源: {}；正在渲染或载入 | 来源：{}；正在加载（已修复） |
| 2050 | high | 来源: {}；无法显示: {error} | 来源：{}；无法显示此内容（已修复） |
| 2081 | medium | 远程来源: {}；阅读视图只访问 HTTPS | 远程来源：{}；阅读视图仅加载 HTTPS 内容（已修复） |
| 2093 | medium | 远程图片只支持 HTTPS；此来源未访问 | 远程图片仅支持 HTTPS，已跳过加载（已修复） |
| 2277 | medium | 只读文档。辅助功能树只包含当前可见或预取的行。 | 只读文档，仅包含当前可见的内容。（已修复） |
| 2415 | low | 表头: {label} | 表头：{label}（已修复） |
| 2446 | low | 脚注 {number}: {} | 脚注 {number}：{}（已修复） |
| 2512 | low | 图片: {} | 图片：{}（已修复） |
| 2513 | medium | 数学公式: {} | 公式：{}（已修复） |
| 2535 | medium | 文档内跳转 | 文档内链接（已修复） |

### src/rendering/font.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 61 | medium | no usable PDF font found; set INKLING_PDF_FONT to a local TTF/TTC/OTF file | 未找到可用的 PDF 字体；请将环境变量 INKLING_PDF_FONT 指向本地 TTF/TTC/OTF 字体文件（已修复） |

### src/rendering/graphics.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 263 | medium | image exceeds the 128 MiB render budget | 图片超过 128 MiB，无法加载（已修复） |

### src/rendering/html.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 23 | medium | 轻墨文档 | 轻墨文档（已修复） |

### src/rendering/markmap.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 51 | medium | Mindmap | 思维导图（已修复） |
| 116 | medium | Markmap source has no headings or list items | Markmap 内容为空：未找到标题或列表项（已修复） |

### src/rendering/mod.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 221 | medium | refusing to overwrite {} | 输出文件已存在，未覆盖：{}（已修复） |
| 341 | medium | system PDF viewer exited with {status} | 无法打开系统 PDF 查看器（退出码 {status}）（已修复） |
| 872 | high | Note / Tip / Important / Warning / Caution | 注意 / 提示 / 重要 / 警告 / 谨慎（手工修复（5 个 callout）） |

### src/rendering/plantuml.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 26 | high | PlantUML source exceeds the 64 KiB render budget | PlantUML 源码超过 64 KiB，无法预览（已修复） |
| 43 | medium | 此 PlantUML 语法无法预览；目前支持基础类图和时序图 | 暂不支持预览，目前仅支持基础类图和时序图（已修复） |
| 53 | medium | PlantUML preprocessor directives are disabled in Reading | 阅读视图不支持 PlantUML 预处理指令（已修复） |

### src/tables.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 135 | high | 光标位置不在字符边界 | 无法定位光标位置，请重新点击表格单元格后再试（已修复） |
| 145 | medium | 光标位于代码块中，不能编辑 Markdown 表格 | 光标在代码块中，无法编辑表格（已修复） |
| 150 | medium | 光标位于代码围栏行，不能编辑 Markdown 表格 | 光标在代码块标记行，无法编辑表格（已修复） |
| 206 | medium | 无法确定表格边界 | 表格格式有误，无法确定表格范围（已修复） |
| 226 | medium | 未找到 Markdown 表格分隔行 | 表格格式不完整：缺少表头下的分隔行（如 \| --- \|）（已修复） |
| 258 | medium | Markdown 表格缺少表头或分隔行 | 表格格式不完整：缺少表头或分隔行（已修复） |
| 687 | medium | 表格行 {row} 不存在 | 目标行已不存在，表格可能已被修改，请重试（已修复） |
| 691 | medium | 表格列 {column} 不存在 | 目标列已不存在，表格可能已被修改，请重试（已修复） |
| 821 | medium | 表格单元格只能包含单行文本 | 单元格不支持换行，请删除换行后重试（已修复） |
| 828 | medium | 单元格中的竖线必须写成 \\\| | 单元格内的竖线需写成 \\\|，否则会被当成列分隔符（已修复） |

### src/tables/native.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 87 | low | 单元格 | 输入单元格内容（已修复） |
| 107 | medium | Tab 切换 · Alt+↑↓ 移行 · Alt+←→ 移列 · Esc 返回 | Tab/Shift+Tab 切换单元格 · Alt+↑/↓ 移动行 · Alt+←/→ 移动列 · Esc 退出表格（已修复） |
| 482 | medium | 加行 | 插入行（已修复） |
| 492 | medium | 删行 | 删除行（已修复） |
| 500 | medium | 加列 | 插入列（已修复） |
| 514 | medium | 删列 | 删除列（已修复） |
| 561 | medium | 左 | 左对齐（已修复） |
| 570 | medium | 中 | 居中（已修复） |
| 579 | medium | 右 | 右对齐（已修复） |

### src/workspace.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 866 | low | 笔记路径缺少文件名 | 请指定笔记文件名（已修复） |
| 1031 | medium | 当前目录已有太多同名副本 | 同名副本过多，请重命名后再试（已修复） |
| 1099 | medium | 只能放入普通文件或文件夹 | 只能回收普通文件或文件夹（已修复） |
| 1112 | medium | 笔记图片目录是符号链接，未执行回收 | 图片目录是符号链接，无法回收（已修复） |
| 1119 | low | 笔记图片目录名称被其他文件占用，未执行回收 | 图片目录名称已被其他文件占用，已跳过回收（已修复） |
| 1205 | medium | 文件操作路径包含无效组件 | 路径中包含无法识别的字符（已修复） |
| 1215 | low | 文件名无效 | 文件名无效，请检查是否包含特殊字符（已修复） |
| 1218 | low | 该文件名由轻墨保留 | 该名称由轻墨保留，请换一个名称（已修复） |
| 1813 | medium | 无法为损坏的恢复文件分配唯一备份名 | 无法备份损坏的恢复副本，请检查应用数据目录权限（已修复） |
| 1822 | medium | 恢复快照的文件数量无效 | 恢复副本的文档数量异常（已修复） |
| 1828 | high | 恢复快照的活动标签无效 | 恢复副本记录的当前标签页无效（已修复） |
| 1845 | medium | 恢复快照超过 64 MiB | 恢复副本超过 64 MiB，无法保存（已修复） |
| 2049 | medium | 偏好设置文件版本与当前应用不兼容 | 启动设置的版本与当前应用不兼容（已修复） |
| 2051 | low | 偏好设置文件格式无效，未覆盖原文件 | 启动设置文件格式无效，已保留原文件（已修复） |

### src/workspace/recycle.rs

| 行 | 级别 | 原文 | 定稿 / 状态 |
| ---: | --- | --- | --- |
| 42 | medium | {message}; 恢复已回收项目失败：{} | 无法移入回收站：{message}；恢复已移入回收站的项目时又出错：{…}（已修复） |
| 48 | medium | 系统未返回已回收项目的位置 | 系统未确认项目已移入回收站（已修复） |
| 79 | medium | 系统无法回收此项目，操作已取消。 | 系统无法回收此项目，已中止本次操作。（已修复） |

## 5. 国际化风险（按改造优先级）

完整 179 条风险点来自审计 JSON；以下是必须优先处理的类别：

| 类别 | 典型位置 | 处理方式 |
| --- | --- | --- |
| `format!` 拼句 | `app.rs` 的 `移到{}失败`、`将「{}」移到{}？`；`sidebar_search.rs` 的 `{} 第 {line} 行：{}` | 改成整句模板 + 命名占位符，例如 `Move {name} to {destination}?` |
| 数量/复数 | `{count} 处匹配`、`{count} 张图片`、`已替换 1 处` | 拆 `_one` / `_other` key，或使用复数辅助函数 |
| 平台 × 语言 | 废纸篓/回收站、访达/资源管理器/文件管理器 | key 做成 `platform × lang` 二维，不能只翻译中文常量 |
| 按钮按位置索引 | prompt 的“取消/不保存/保存”及测试的 `simulate_prompt_answer` | 按语义 key 断言，避免按中文标签模拟；按钮顺序按平台约定固定 |
| 构造时缓存标签 | `CommandSpec` 的 `&'static str`、Zorite `Labels` | 存 key，渲染时 `t()`；或语言切换时刷新缓存 |
| 已有英文串 | `editor/accessibility.rs`、callout、`media_remote.rs`、`rendering/*` | 已在本轮改为中文；抽 key 时按“所有用户可见串”而非“中文串”处理 |
| 布局敏感 | 表格工具栏文字按钮、204px 右键菜单、68px prompt 按钮、54px 命令面板分组列 | 英文版改用图标/短标签，或按最长语言测量宽度 |
| 测试断言中文 | `app.rs`、`header.rs`、`reader.rs` 等 | 测试固定 `ZhHans`，新增 `t_for(Lang::En, key)` 纯函数测试 |

## 6. i18n 实施状态与方案

1. `src/i18n.rs`：`Lang { ZhHans, En }`；`tr!` / `trf!` / `trn!` 内联中英对照；中文源串作为稳定 key。`t` 语义由 `tr!` 直接返回 `&'static str`，参数句用命名占位符。
2. 不集中维护 key 表：轻量、可增量迁移、评审时中英并排；测试覆盖宏选择、命名占位符、复数与语言检测。若未来语言数增加，再迁移到集中 key 表或 Fluent。
3. 系统语言检测：macOS 普通 GUI 的“跟随系统”使用 `NSLocale.preferredLanguages`（系统按 App 覆盖后的有效首选语言）；CLI、导出和诊断读取 global defaults 域的 `AppleLanguages`，缺失时退回 global `AppleLocale` / 系统 locale，避免误用本 App 的覆盖。Windows 使用 `GetUserDefaultUILanguage`；Linux 先按 `LC_ALL` → `LC_MESSAGES` → `LANG` 选定 locale，再在非 `C`/`POSIX` locale 下采用 GNU `LANGUAGE` 优先列表。
4. 持久化：仿 `appearance.v1` 新建 `language.v1`；设置页加“语言”；首版重启生效。原子 rename 是提交点；若之后同步父目录失败，保留新文件和新选择，并报告“已保存但耐久性未确认”。
5. 解析时机：`CommandSpec` 存返回文案的函数指针，渲染时解析；菜单/标签在构建时解析；错误在构造时解析；平台差异用 `platform × lang` 矩阵。
6. 测试：默认固定简体中文；新增英文 key 完整性、占位符一致性、CJK 字面量 lint、英文布局渲染测试。
7. 打包：`en.lproj/InfoPlist.strings` + `zh-Hans.lproj/InfoPlist.strings` 已加入；Linux `.desktop` 英文默认 + `zh_CN` 覆盖；`README.md` 英文默认 + `README.zh-CN.md`；CLI 跟随设备/global 系统语言，不读取 macOS per-app 覆盖。

### 语言设置与系统应用名（方案 B）

- **macOS**：`language.v1` 保存应用内语言；用户切换语言时同时写本应用的 `AppleLanguages`（`zh-Hans` / `en`；跟随系统则删除）。写入前从**同一应用 defaults 域**（bundle id；无 bundle 的普通二进制回退进程名）快照原始 plist 值，区分「键不存在」与 global 继承；`language.v1` 提交前失败时按原始值/原始顺序恢复，提交后（含父目录同步不确定）保留新值。只有取得单实例所有权的普通 GUI 在主进程创建菜单和原生应用前对账；`--export-html/pdf`、`--smoke-test`、`--probe` 和转发给既有实例的启动都只读语言，不碰 defaults。**首次启动没有 `language.v1` 时不碰** macOS「系统设置 → 语言与地区 → App」已有的选择。普通 GUI 的“跟随系统”仍使用按 App 覆盖后的有效首选语言。重启后 bundle 本地化（`CFBundleName` / `CFBundleDisplayName`）与应用内语言一致：菜单栏、Dock、窗口标题、应用内文案一起切换。
- **Linux**：普通 GUI 主进程启动时同步 per-user `.desktop`（`$XDG_DATA_HOME/applications/local.inkling.app.desktop`）中 `[Desktop Entry]` 的 `Name=`，并删除该组的 `Name[...]` 变体；桌面 action 等其他组不改。只处理已存在的普通文件、拒绝 symlink、原子写、失败静默。`.desktop` 增加 `Name[zh]` / `Name[zh_CN]` / `GenericName[zh]` / `Comment[zh]` / `Keywords[zh]` 兜底，覆盖 `zh_TW` / `zh_HK` / `zh_SG`。
- **Windows**：没有 macOS `AppleLanguages` 的 OS 级等价物，也没有随包安装的启动器。窗口标题、Alt-Tab、任务栏悬停跟随 `app_name()`；`Inkling.exe`、开始菜单固定项、Explorer 文件名是文件身份，保持英文。`build.rs` 显式设置 `ProductName` / `FileDescription` / `OriginalFilename` 为 `Inkling`，避免任务管理器/属性页显示小写 `inkling`。

### 品牌规则

- 中文文案只用「轻墨」，英文文案只用「Inkling」，不再把两个名字拼接成一个名称。
- 技术标识（crate/包名、可执行文件、应用数据目录、PDF 元数据）保留 `Inkling`，不视为文案。

### 本轮已落地

- `src/i18n.rs`：`Lang`、`tr!` / `trf!` / `trn!`、系统语言检测（macOS GUI 的 `NSLocale.preferredLanguages` 与 CLI/诊断的 global `AppleLanguages`/`AppleLocale`、Windows `GetUserDefaultUILanguage`、Unix `LC_ALL`/`LC_MESSAGES`/`LANG`）、测试用 `with_lang`。
- `src/app/language.rs`：`language.v1` 持久化；设置 → 通用 → 界面语言，选项为跟随系统 / 简体中文 / English（endonym）；提交前失败会回退单选状态并恢复 macOS 应用域原始值（含缺失与完整顺序），提交后父目录同步失败则保留新选择并提示耐久性不确定；重启后生效。
- 全部产品界面文案已接入中英双语：菜单、命令面板、设置、侧边栏、搜索、编辑器（含 Zorite Labels）、阅读视图、无障碍标签、表格、图片、错误提示、CLI。
- macOS 包已加入 `en.lproj` / `zh-Hans.lproj` 的 `InfoPlist.strings`；Linux/Windows 试用包说明已改为中英双语。
- 测试：调试 553、release 539；新增语言检测、宏选择、命令/编辑器标签、语言设置持久化测试。

**实施顺序**：应用外壳（菜单/命令/设置）→ 对话框与错误 → 编辑器（含 Zorite 全部 Labels）→ 阅读/无障碍 → 业务层错误 → 打包与 README。

## 7. 本轮验证

```text
cargo fmt --all
cargo test --locked -- --test-threads=1
# 534 passed; 0 failed; 2 ignored
```

未做：`src/i18n/` 代码改造、英文文案、英文布局回归、`InfoPlist.strings`/`README.en`。
### 重构后复核（2026-12-04）

- 恢复 Linux per-user `.desktop` 名称同步：仅主 GUI 调用的 `sync_primary_language()` 在 Linux 上重新调用 `linux_language::sync_desktop_name`；普通读取入口 `read_language()` 保持只读，CLI 与诊断不写桌面项。
- 阅读视图媒体失败改为本地化通用提示「无法显示此内容 / This content could not be displayed」，原始库错误只写入 stderr，不再把英文技术文本直接显示在中文界面。
- `media.rs`、`rendering/graphics.rs`、`rendering/markmap.rs`、系统 PDF 查看器错误、`instance.rs` 单实例 IPC 错误的显式文案全部接入 `tr!` / `trf!`；图片解码等库错误统一为本地化提示 + 日志。
- Linux 语言检测支持 GNU `LANGUAGE` 语言列表和 locale 优先级；与 gettext 一致，在 `C`/`POSIX` locale 下忽略 `LANGUAGE`，`C.UTF-8` 仍视为普通 locale。
- 定向测试通过：`i18n::tests` 6、`app::macos_language::tests` 3、`rendering::graphics::tests` 17、`media::tests` 14、`rendering::tests` 129、`instance::tests` 4、`settings_expose_and_persist_the_language_choice` 1。
- 全量调试测试仍有少量 `editor::table_chrome` / `editor::input_tests` 失败，来自并行的编辑器重构；`cargo fmt --check` 当前被 `src/editor.rs` 中一段并行调试 `eprintln!` 阻塞，均不属于 i18n。

### macOS 语言回滚与 CLI/global 选择复核（2026-12-04）

- 应用内切换语言时，先从与 `standardUserDefaults` 写入相同的应用 defaults 域（bundle id；无 bundle 的二进制回退进程名）快照 `AppleLanguages` 原始 plist 值，再写覆盖并保存 `language.v1`。提交前失败按原值恢复；缺失值保持缺失，不复制 global 数组；已提交但父目录同步不确定时保留新值。
- 普通 GUI 的“跟随系统”继续采用 `NSLocale.preferredLanguages` 的有效首选语言，因此首次启动尊重 macOS「语言与地区 → App」的 per-app 选择。CLI、HTML/PDF 导出和诊断改为读取 global defaults 域的 `AppleLanguages`，再退回 global `AppleLocale` 和系统 locale。
- 回归测试使用内存 defaults 域和注入的 `language.v1` 保存结果，覆盖缺失/global 继承、完整有序数组、非数组原始值、OS 写失败、提交前失败、提交后不确定及 OS 值已经匹配等情况；测试不读写宿主的真实 defaults。真实 `NSGlobalDomain`、应用域 plist 和打包 bundle 行为未在单元测试中执行，由平台构建/手工验证补充。
