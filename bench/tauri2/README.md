# Tauri 2 性能对照

这个目录是独立试验。macOS 上使用 Tauri 2.12.5 / WKWebView，源码用 CodeMirror 6，富编辑用 MarkText 的独立 Muya 0.2.0 包。`live` 是同一 CodeMirror 编辑器增加视口内排版：标题、强调、代码和引用可见，表格仍是源码。Muya 的 `rich` 实际挂载可编辑 DOM 并渲染表格。运行时直接读本地文件和嵌入的前端资源。

在轻墨项目根目录构建并运行：

```sh
python3 scripts/make-trial-notes.py target/trial-notes
sh scripts/bundle-macos.sh
(cd bench/tauri2 && npm ci --no-audit --no-fund && npm run build -- --logLevel error)
cargo build --locked --release --manifest-path bench/tauri2/src-tauri/Cargo.toml --target-dir target/tauri2
python3 bench/tauri2/run.py --json target/tauri2/results.json
```

运行器串行启动进程，成功的用例默认重复 3 次。Tauri 时钟从 Rust 进程入口到 JavaScript 验证编辑区并完成一次同步布局；GPUI 探针从进程入口到同步生成第一个文档场景。这两个口径绕过了锁屏时暂停的帧回调，都没有等待物理屏幕呈现。未采集真实键入或滚动的时间，也未清空系统文件缓存。

可以加 `--stack tauri`、`--mode source`、`--mode live` 或指定不同样本。`--exercise` 加测程序化插入、撤销与滚动布局，并记录 Markdown 往返是否一致。Muya 在这个对照只验证挂载、实际表格和序列化。复跑脚本示例：

```sh
python3 bench/tauri2/run.py --mode all --exercise --runs 1 target/trial-notes/normal-1MiB.md
python3 bench/tauri2/memory.py tauri live target/trial-notes/normal-1MiB.md
```

保留 Tauri 窗口人工试用：

```sh
target/tauri2/release/inkling-tauri-benchmark rich examples/trial.md --keep-open
target/tauri2/release/inkling-tauri-benchmark live examples/trial.md --keep-open
```

结果见[系统评估](../../docs/editor-performance-evaluation.md)和[第一轮 Tauri 2 实测对照](../../docs/tauri2-spike.md)。

## 同功能长表格对照

`grid` 对照在独立窗口加载第一张表，以固定行高限制可见范围。GPUI 用 `uniform_list`，Tauri 用 DOM 行窗口，切源码时分别接回原先的源码编辑器。两边支持点击单元格修改、提交、撤销、查看源码和另存。它不是完整的 Markdown 编辑器模式。

```sh
python3 scripts/make-trial-notes.py target/trial-notes
cargo build --locked --release
(cd bench/tauri2 && npm run build -- --logLevel error)
cargo build --locked --release --manifest-path bench/tauri2/src-tauri/Cargo.toml --target-dir target/tauri2
python3 bench/tauri2/run.py --mode grid --exercise --runs 5 --timeout 15 \
  --json target/tauri2/grid-results.json \
  target/trial-notes/table-200KiB.md target/trial-notes/table-1MiB.md target/trial-notes/table-5MiB.md
```

`--exercise` 在临时目录生成副本，独立比较脚本确认只改了目标单元格。人工试用原生网格可用 `target/release/inkling --table-bench target/trial-notes/table-1MiB.md --keep-open`；Tauri 改用 `target/tauri2/release/inkling-tauri-benchmark grid ... --keep-open`。手动另存时加 `--output` 指定一个还不存在的新路径。详见[长表格复测与选型结论](../../docs/virtual-table-comparison.md)。
