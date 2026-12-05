# Inkling full-native fixture / 完整原生验收夹具

这是一组固定、离线、可移动的普通 Markdown 文件，用来打开真实 UI、检查原文保真和验证工作区操作。它是测试输入，不是“已完成富渲染”的声明。

## 打开

从仓库根目录打开整个文件夹：

```sh
cargo run --release --locked -- examples/full-demo
```

或只打开主笔记：

```sh
cargo run --release --locked -- examples/full-demo/home.zh-en.md
```

## 包含

- 中文、英文、YAML front matter、脚注和只指向本地目标的锚点。
- 参考笔记带 UTF-8 BOM；其他文件使用普通 UTF-8 和 LF 换行。
- 嵌套标题、引用、列表、任务状态和带转义竖线的 GFM 表格。
- 行内公式、双美元块公式、两段 Mermaid 源码和多种代码围栏。
- 相对路径 PNG/SVG 本地插图；两者都由本目录内的小型矢量/位图资源提供。
- 第二篇笔记和 `notes/nested/` 下的搜索、移动样本。

三篇笔记都远低于原地编辑的 256 KiB / 1,500 行保守上限；具体文件大小和行数由静态检查报告。遇到当前编辑组件不能安全承载的语法而回退源码，属于预期行为。

## 静态检查

```sh
python3 scripts/check-full-native.py
```

检查只读取文件和不依赖网络的 Markdown 结构；它不启动 GPUI 窗口，也不声称公式、Mermaid、图片或脚注已经完成真实渲染测试。
