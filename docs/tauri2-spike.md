# Tauri 2 与 GPUI：同一批 Markdown 的本机对照

> **现状（2026-12）**：Zorite 富编辑后端与 vendored crate 已移除；当前仅保留 zorite-markdown 语法依赖，Rich 由 Native 实现。以下内容为当时的评估记录。

2026-11-25 · Apple M1 Pro / macOS 27.2.1

> 后续：[编辑方案系统评估](editor-performance-evaluation.md)增加 CodeMirror 视口轻渲染、持续编辑、滚动、RSS 和源文测试；Muya 100 KiB 样本的新版对照测到约 9.54 秒。

**1 MiB 结构化样本在两条路线的源码模式都约 0.5 秒；两个现成富编辑器都超过 12 秒。** Tauri + Muya 在更小的结构化样本上也未达标。此结果对应本次测试的编辑器与版本，不能把差异单独归因于 Tauri 或 GPUI。

## 环境与口径

- Tauri 2.12.5 + Wry 0.57.3 / WKWebView；源码为 CodeMirror 6，富编辑为 npm 发布的 `@muyajs/core` 0.2.0。Tauri 同一个二进制从本地文件读入相同内容，分别加载源码或富编辑模块。Muya 实际构造可编辑文档并渲染表格；没有加载完整 MarkText 的界面和插件。
- GPUI `gpui-pre` 0.3.12 + `zorite-editor` 0.11.7，复用轻墨原型。同机 release 构建，950 × 680 窗口、780 px 正文、中文混排样本。每次启动新进程，串行，操作系统缓存未清空。成功用例做三次取中位数；表中超时表示该轮在 12 秒结束进程，不是测得实际完成用了 12 秒。
- macOS 锁屏会暂停窗口帧回调，第一轮因此无效。有效复测从进程入口开始，GPUI 到同步生成首个文档场景，Tauri 到浏览器完成同步布局并验证编辑区；均未等待屏幕真正显示。原 [GPUI 试验](gpui-spike.md)走两次帧回调，所以绝对毫秒数和此轮不同。

## 打开时间

| 样本 | GPUI 源码 | Tauri + CodeMirror 源码 | GPUI + Zorite 富编辑 | Tauri + Muya 富编辑 |
| --- | ---: | ---: | ---: | ---: |
| 100 KiB 结构化笔记 | 0.28 s | 0.44 s | 0.74 s | >12 s |
| 200 KiB 单张长表 | 0.46 s | 0.50 s | 1.25 s | >12 s |
| 1 MiB 结构化笔记 | 0.53 s | 0.50 s | >12 s | >12 s |
| 1 MiB 纯正文 | 0.71 s | 0.43 s | 5.61 s | >12 s |
| 5 MiB 结构化笔记 | 1.39 s | 0.48 s | 未测 | 未测 |
| 10 MiB 结构化笔记 | 2.77 s | 0.51 s | 未测 | 未测 |

1 MiB 结构化样本有 52,343 行、3,079 张小表；独立的 200 KiB 表格样本有约两千行。1 MiB 纯正文为 6,362 行，无表格。测试数据来自同一[样本脚本](../scripts/make-trial-notes.py)。Tauri 在小样本文档 `examples/trial.md` 中成功构造了含表格的可编辑界面，用时约 0.57 s（一次）。

超时的 Muya 用例均已读完本地文档、加载编辑器模块，挂载（`init` + `setContent`）没有返回。GPUI 的 1 MiB 结构化样本已经进入 `Window::draw`，同步布局没有返回。Tauri 源码的 1 MiB 结构化样本三次中位数，读文件含 IPC 约 10 ms，构造 CodeMirror 约 17 ms。

## 对轻墨的影响

大文件源码打开是 Tauri + CodeMirror 在这组数据里的明确强项，可作为轻墨的速度基线。主需求里的大文件富编辑仍需要新实现。富编辑应保留同一份 Markdown 原文，首屏只计算可见内容和少量缓冲区；长表格也需要单独约束测宽与行布局。若尝试 CodeMirror 上的视口内富编辑或重做 GPUI 视口布局，用同一批样本复测首屏、滚动、输入、撤销和保真。

这里没有比较整应用内存、输入法、滚动帧时间或 Windows/Linux 与 macOS 的差异。Tauri 使用独立的 WebKit 进程，比较内存时应纳入相关进程。源码与复跑命令见[独立对照目录](../bench/tauri2/README.md)。
