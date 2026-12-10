# GPUI 技术试验记录

> **现状（2026-12）**：Zorite 富编辑后端与 vendored crate 已移除；当前仅保留 zorite-markdown 语法依赖，Rich 由 Native 实现。以下内容为当时的评估记录。

2026-11-25 · 轻墨 0.1.0 · Apple Silicon 首轮

> 后续：[Tauri 2 与 GPUI 同批样本实测](tauri2-spike.md)使用同步布局作为首屏代理，修正了锁屏时系统帧回调暂停的问题。下表是原首轮数据。

用 Zorite 独立的 MIT 编辑器验证轻墨能否以普通 Markdown 文件为文档。GPUI (`gpui-pre` 0.3.12)、平台包、`zorite-editor` 0.11.7、`gpui-bidi` 0.1.1、`zorite-markdown` 0.10.1 与 Zorite v0.15.0 的版本组合对齐。GPUI 0.3.14 与当前编辑器的文本依赖发生编译冲突；Rust 1.100.0 支持此平台快照用到的标准库接口。macOS 启用运行时 Metal shader，验证机只使用 Xcode Command Line Tools。

## 首轮测量

M1 Pro / macOS 27.2.1，优化构建。临时签名 `.app` 约 **8.9 MiB**，ZIP 约 **3.7 MiB**。只包含单文档编辑切片。正式版带图片、公式、图表、导出时，要重新测包体与内存。

打开时间从进程入口计至载入文档后再次进入原生窗口帧回调，包含启动、文件读取与首次布局。这是首屏的近似值；操作系统缓存未清理，没有人工测键入延迟。

| 文档 | 原地编辑 | 源码 |
| --- | --- | --- |
| 100 KiB 结构化笔记 | 976 ms，3 次中位数 | 421 ms，单次 |
| 200 KiB 单个长表 | 1,552 ms，3 次中位数 | 未测 |
| 1 MiB 结构化笔记 | 超过 12 s，单次超时 | 593 ms，单次 |
| 5 MiB 结构化笔记 | 超过 12 s，单次超时 | 1,678 ms，单次 |
| 10 MiB 结构化笔记 | 超过 12 s，单次超时 | 2,831 ms，单次 |

另一次启动里，100 KiB 富编辑的进程峰值 RSS 为 131 MiB，1 MiB 源码为 315 MiB，10 MiB 源码为 1,945 MiB。这个口径来自 macOS `/usr/bin/time -l`，只反映该进程的峰值，不含独立 GPU 内存、也不等于空闲占用。

正常启动时，试验版对 256 KiB 及以上文本使用源码模式，仍可编辑和保存。普通打开到 2 MiB 或 10 万行为止；专门的 `--probe` / `--probe-source` 可复测更大文档。这个临时门槛没有替代正式版的 1 MiB 富编辑和 10 MiB 可靠读写目标。`zorite-editor` 的 `shape_document` 在首次布局时要整篇文本的高度信息，默认表格列宽计算也会扫描各区域。源码与富编辑的实测差距支持优先检查这条路径；具体开销还需要采样定位。

重跑同一负载可用（当前探针测的是同步布局）：

```sh
python3 scripts/make-trial-notes.py target/trial-notes
sh scripts/bundle-macos.sh
target/macos/Inkling.app/Contents/MacOS/Inkling --probe target/trial-notes/normal-100KiB.md
target/macos/Inkling.app/Contents/MacOS/Inkling --probe-source target/trial-notes/normal-1MiB.md
```

## 功能边界与下一步

- 文件单测覆盖 UTF-8 BOM / CRLF、未改 Markdown、外部冲突及另存不覆盖。实际 GPUI 窗口自检覆盖源码往返、局部修改保存和公式围栏保护；它使用程序化编辑，不能代替真实 IME、鼠标、读屏或滚动测试。
- 载入会规范化部分公式围栏的现有问题已复现。试验版检测发生的变化并保住原文件；若采用该编辑器作为生产依赖，需要一条无损载入路径。
- 继续试水时，优先拿真实中文笔记校准，并对上游富编辑的首屏布局与表格宽度采样。用三端真实安装包验证输入、滚动与内存，再决定是否在 Zorite 的编辑器上继续投入。仅 macOS 已实测。
