---
title: "嵌套搜索与移动 / Nested Search and Move"
lang: zh-CN
fixture: full-native
move-test: true
tags:
  - nested
  - search
  - move
---

<a id="move-and-search-check"></a>

# 嵌套搜索与移动 / Nested Search and Move

唯一定位串 / Unique search token:

`SEARCH-MARKER-NESTED-INKLING-42`

> 这段中文和 English 位于 `notes/nested/`，用来验证目录索引、搜索结果、移动和相对链接。  
> This note lives under `notes/nested/` so folder search and move cases use a real path.

## 移动前 / Before moving

- [x] 打开完整夹具目录 / Open the full fixture folder
- [x] 搜索 `SEARCH-MARKER-NESTED-INKLING-42`
- [ ] 从搜索结果跳到本页 / Jump here from search results
- [ ] 记录当前光标和滚动位置 / Record caret and scroll position
- [ ] 把本文件移到另一层目录 / Move this file to another directory
  - [ ] 相对图片链接仍可解析 / Relative image links still resolve
  - [ ] 回到主页的链接仍可解析 / Links back to the home note still resolve
    - [x] 文件名在移动后保持可搜索 / Filename remains searchable

### 相对路径 / Relative paths

当前文件到主页：

```text
../../home.zh-en.md#demo-top
```

当前文件到参考笔记：

```text
../reference-and-anchors.md#roundtrip-checklist
```

当前文件到 SVG：

```text
../../assets/inkling-mark.svg
```

![嵌套目录中的本地 SVG / Local SVG from the nested note](../../assets/inkling-mark.svg)

| 目标 / Target | 相对路径 / Relative path |
| --- | --- |
| 主笔记 / Home | `../../home.zh-en.md` |
| 参考笔记 / Reference | `../reference-and-anchors.md` |
| PNG 资产 / PNG asset | `../../assets/inkling-mark.png` |

## 搜索与移动结果 / Search and move result

搜索结果应保留文件名、标题和一段可辨认的中英摘要。移动后不要自动改写正文里的搜索词 `SEARCH-MARKER-NESTED-INKLING-42`；若应用选择重写路径，只应改动链接目标并说明影响。

> ### 移动后的检查 / Checks after moving
>
> > - [ ] 链接仍指回现有文件 / Links still point to existing files
> > - [ ] 搜索词没有丢失 / The search token is intact
> > - [ ] 脚注定义仍成对出现 / Footnote definitions still pair with references

<a id="nested-anchor"></a>

## 本地锚点和脚注 / Local anchors and footnotes

- [回到本页移动清单](#move-and-search-check)
- [回到参考笔记的检查项](../reference-and-anchors.md#roundtrip-checklist)
- [回到主笔记顶部](../../home.zh-en.md#demo-top)

这里的脚注引用应当和页面下方的定义成对出现[^move]。另一个脚注说明离线资源[^offline]。

[^move]: 移动测试关注工作区路径、搜索结果、光标和链接，不依赖网络。The move test checks paths, search, caret, and links offline.

[^offline]: PNG 与 SVG 都位于 `examples/full-demo/assets/`。Both illustrations stay inside the demo folder.
