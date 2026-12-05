---
title: "参考与锚点 / Reference and Anchors"
lang: zh-CN
fixture: full-native
tags: [reference, anchors, bom]
---

<a id="reference-top"></a>

# 参考与锚点 / Reference and Anchors

本文件以 UTF-8 BOM 开头，正文仍是可直接编辑的 Markdown。文件里的链接只指向这份夹具内的本地文件或锚点。

- [回到主笔记 / Back to the tour](../home.zh-en.md#demo-top)
- [嵌套笔记的移动检查 / Nested move check](nested/search-and-move.md#move-and-search-check)
- [本页往返检查 / Round-trip checklist](#roundtrip-checklist)

## 原文往返 / Source round trip

编辑一小段后撤销，再切换源码和阅读视图。未编辑的 YAML、表格转义和脚注定义应保持原样。Rich-view fallback is acceptable where a construct is not safely supported; changing untouched bytes is not.

> ### 引用中的小节 / Section inside a quote
>
> - [x] 段落可以编辑 / Paragraph is editable
>   - [ ] 子项仍可撤销 / Child edit is undoable
> - [ ] 回到源码检查空格 / Check spaces in source
>
> `inline code` 和 $a^2 + b^2 = c^2$ 都保留在句子中。

### 转义表格样本 / Escaped table sample

| 字符 / Character | Markdown 源文 / Source | 说明 / Note |
| --- | --- | --- |
| pipe | left \| right | 一个被转义的竖线 / One escaped pipe |
| code pipe | `one \| two` | 代码片段中的转义 / Escape in a code span |
| backslash | `D:\\fixture\\notes` | Windows 风格示例 / Windows-style example |

### 本地资源 / Local assets

![PNG 本地标记 / PNG local mark](../assets/inkling-mark.png)

![SVG 本地标记 / SVG local mark](../assets/inkling-mark.svg)

<a id="roundtrip-checklist"></a>

## 往返检查 / Round-trip checklist

- [x] 锁定的 UTF-8 BOM 可被读取。
- [x] 本地链接能解析到主笔记和嵌套笔记。
- [x] PNG 与 SVG 在同级 `assets/` 中。
- [ ] 由上层真实 UI 验证光标、撤销和保存位置。

```text
reference-anchor-marker
no network required
```

[阅读主页的表格与 Mermaid](../home.zh-en.md#overview) · [返回本页顶部](#reference-top)

[^bom]: BOM 是文件编码格式的样本，不应被正文写作意外删掉。It is an encoding fixture, not visible prose.
