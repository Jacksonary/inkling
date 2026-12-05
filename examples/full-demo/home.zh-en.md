---
title: "轻墨完整足迹 / Full Trail"
lang: zh-CN
created: 2026-11-25
fixture: full-native
tags:
  - markdown
  - bilingual
  - acceptance
summary: "用于 GPUI 真实界面的离线、有界 Markdown 夹具。"
---
 <a id="demo-top"></a>

# 轻墨完整足迹 / Full Trail

> 这是一份可打开、可编辑、可移动的普通 Markdown 笔记。  
> This is an ordinary Markdown note for opening, editing, and moving around a local folder.

**快速导航 / Quick navigation**

- [主笔记顶部 / This page top](#demo-top)
- [参考笔记与锚点 / Reference and anchors](notes/reference-and-anchors.md)
- [嵌套搜索与移动 / Nested search and move](notes/nested/search-and-move.md#move-and-search-check)
- [跳至验收检查 / Jump to checks](#fixture-checklist)

<a id="overview"></a>

## 概览 / Overview

中文、English、数字 42 和标点应能自然混排。行内公式写成 $E = mc^2$，另一个是 $\frac{a+b}{c}$；行内代码写成 `cargo run --release --locked`。普通强调包括 **粗体**、*斜体*、~删除线~，以及脚注引用[^format]。

这段正文刻意包含多行，但保持一个 Markdown 段落。The quick brown fox jumps over the lazy dog. 轻墨应当保存这里原有的空格、换行和未编辑文字。切换源码、原地编辑和阅读视图时，正文内容不应被重新排版成另一份文档。

### 嵌套引用、列表与任务 / Nested quote, list, and tasks

> #### 引用里的标题 / Heading inside a quote
>
> 第一层引用保留原文。Quote level one keeps the source text.
>
> > 第二层引用包含一个任务列表。The nested quote contains a task list.
> >
> > - [x] 打开已有 Markdown / Open an existing file
> >   - [ ] 在嵌套子项里编辑中文 / Edit Chinese in a nested child
> >     1. 保留缩进层级 / Keep the indentation level
> >     2. 再切换一次视图 / Switch views again
> > - [ ] 保存后重新打开 / Reopen after saving
>
> 引用结束后仍应位于第一层。The outer quote continues here.

不在引用里的任务：

- [x] 目录可见 / Folder is visible
- [x] 笔记可以搜索 / Notes can be searched
- [ ] 移动嵌套笔记并检查相对链接 / Move the nested note and check relative links
  - [ ] 移动前记录光标或搜索命中 / Record the caret or search hit first
  - [ ] 移动后仍能打开本地插图 / Local images still open after the move
    - [x] PNG 和 SVG 都留在仓库内 / Both PNG and SVG remain in the repository

### 表格与转义 / Tables and escaping

| 场景 / Case | 原始输入 / Raw source | 预期 / Expectation |
| --- | --- | --- |
| 单元格中的竖线 / Pipe in a cell | 左 \| 右 | 仍保持三列 / Still three columns |
| 第二个竖线 / Another pipe | `alpha \| beta` | 只测试转义，不依赖特殊扩展 / Escape only |
| 反斜线 / Backslashes | `C:\\notes\\demo` | 反斜线不被当成列分隔符 / Not a column break |
| 中英混排 / Mixed text | 轻墨 | 不丢字符 / No lost characters |

紧凑表格之外再给一个带对齐标记的表格：

| 左侧 Left | 居中 Center | 右侧 Right |
| :--- | :---: | ---: |
| 10 | 20 | 30 |
| 甲 | 乙 | 丙 |

### 公式 / Math

行内公式可以和中文放在同一句里：当 $x = 1$ 且 $y = 2$ 时，$x+y=3$。第二个行内样本是 $\sqrt{a^2+b^2}$。

双美元块公式单独占行：

$$
\int_0^1 x^2\,dx = \frac{1}{3}
$$

再给一个有中文说明的块：

$$
\mathrm{total} = \sum_{i=1}^{n} w_i
$$

这些公式当前只保证作为 Markdown 原文存在。实际原生排版能力由应用验收决定；若富视图无法安全承载，回退源码是合理结果。

### Mermaid 流程图 / Flowchart

下面的围栏同时包含中文标签和英文节点名：

```mermaid
flowchart LR
  A["打开 full-demo"] --> B{"需要移动笔记?"}
  B -- "否 / No" --> C["原地编辑与搜索"]
  B -- "是 / Yes" --> D["移动 nested 笔记"]
  D --> E["检查相对 PNG / SVG"]
  C --> F["保存并重新打开"]
  E --> F
```

### Mermaid 时序图 / Sequence

```mermaid
sequenceDiagram
  participant U as 用户 / User
  participant W as 工作区 / Workspace
  participant E as 编辑器 / Editor
  U->>W: 打开 examples/full-demo
  W->>W: 索引 Markdown 和资源
  W-->>E: 提供原文与相对路径
  E->>E: 保留光标、撤销和源文
  E-->>U: 可搜索、可移动、可另存
```

### 代码围栏 / Code fences

Rust:

```rust
fn keep_source(path: &str, text: &str) -> String {
    format!("{path}: {text}")
}
```

Python：

```python
def local_asset(base, name):
    return f"{base}/{name}"

print(local_asset("assets", "inkling-mark.svg"))
```

Shell：

```bash
cargo run --release --locked -- examples/full-demo/home.zh-en.md
```

Markdown 源码里的转义表格列（外层使用四个反引号）：

````markdown
| 输入 Input | 说明 Note |
| --- | --- |
| left \| right | escaped pipe |
| `C:\\notes` | backslashes |
````

JSON：

```json
{
  "fixture": "full-native",
  "bilingual": true,
  "offline": true
}
```

### 本地插图 / Local illustrations

两张图都用相对路径，不访问网络。

![轻墨本地位图 / local PNG](assets/inkling-mark.png)

![轻墨本地矢量图 / local SVG](assets/inkling-mark.svg)

### 搜索词与移动边界 / Search token and move boundary

搜索词 / Search token: `FULL-DEMO-HOME-ANCHOR-17`

- 主页搜索应能找到 `FULL-DEMO-HOME-ANCHOR-17`。
- 嵌套页搜索应能找到 `SEARCH-MARKER-NESTED-INKLING-42`。
- 移动嵌套页后，`../../assets/inkling-mark.svg` 应仍然指向本夹具目录里的文件。
- 不要为了测试而改写 YAML、脚注定义或未编辑的代码围栏。

<a id="fixture-checklist"></a>

## 验收检查 / Fixture checklist

- [x] 中文和 English 可在同一段里编辑。
- [x] 引用里存在标题、嵌套引用和任务列表。
- [x] 表格包含转义竖线与反斜线。
- [x] 行内公式和双美元块公式都出现在源文里。
- [x] Mermaid 同时包含 flowchart 和 sequence。
- [x] 图片使用仓库内相对路径。
- [x] YAML、脚注和安全本地锚点存在。
- [ ] 真实 UI 的保存、撤销、搜索、移动和视图往返由上层验收记录确认。

<a id="safe-anchor"></a>

### 安全锚点终点 / Safe anchor destination

这里只使用 ASCII 的 `id` 和本地 `#fragment`，没有脚本、`javascript:` 地址或远程资源。[返回概览](#overview) · [回到顶部](#demo-top)。

## 脚注 / Footnotes

[^format]: 这是格式与视图往返样本。This is the source-format round-trip sample.

[^asset]: PNG 与 SVG 均由本夹具目录提供，不依赖外部下载。Both assets are stored in this fixture directory.

