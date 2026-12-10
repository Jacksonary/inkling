# 轻墨完整原生版：CI 交付与验收

完整原生版的打包验收由 GitHub Actions 标准托管 runner 自动完成；桌面交互则在与目标平台和图形会话一致的 GUI 环境中验证。Tauri 和 CodeMirror 仅用于 `bench/` 中的既有对照实验。

## 工作流

仓库中的 [`native-build`](../.github/workflows/native-build.yml) 响应 `push`、`pull_request` 和 `workflow_dispatch`。矩阵如下：

| 目标 | runner | 架构 | artifact | 归档 |
| --- | --- | --- | --- | --- |
| Apple Silicon macOS | `macos-15` | arm64 | `inkling-macos-arm64` | `target/macos/*.zip`，含 ad-hoc 签名的 `Inkling.app` |
| Linux x86_64 | `ubuntu-22.04` | x64 | `inkling-linux-x86_64` | `target/linux/*.tar.gz`，含 `bin/inkling` 和桌面安装文件 |
| Windows x64 | `windows-2022` | x64 | `inkling-windows-x64` | `target/windows/*.zip`，含未签名 `Inkling.exe` |

三端使用 Rust 1.100.0。Linux 任务安装 fontconfig、FreeType、Wayland、xkbcommon、X11、EGL、Vulkan、Xvfb 和 Mesa 软件渲染依赖；Windows 使用镜像自带的 MSVC 和 Windows SDK；macOS arm64 在 Apple Silicon runner 上原生构建。三个任务都继承同一个 `github.sha` 和 workflow build ID，并使用 `actions/setup-python@v5` 固定 Python 3.12。脚本最低兼容版本仍是 Python 3.9；macOS QA 会直接以系统 `/usr/bin/python3` 3.9 执行 Notice 与 build-info CLI 回归。Windows 打包要求 PowerShell 7（`pwsh`）。

除上述发布矩阵外，工作流还有两层不依赖可见桌面的质量门禁：

- macOS `debug-offscreen-macos` 任务先运行 Python QA 单测和包含 GPUI 调试选择器的 `cargo test --locked --bin inkling`，再运行 `python3 scripts/check-full-integration.py --quick --perf`。后者从生产源码生成一次性 crate，覆盖 121 行与 50,001 行 Native 表、任务框、编辑器模式/选择/撤销、10 MiB Source、1 MiB Native Rich 和性能指标；它不构建发布二进制、不运行 CLI 导出，也不要求桌面窗口。
- Linux 打包任务在 release 测试前运行 `cargo fmt --all --check`，随后运行 full Clippy 门禁。`-D warnings` 让 Rust 编译器警告成为硬失败，也会提升 Clippy 警告。`clippy::correctness`、`clippy::suspicious`、`clippy::style`、`clippy::complexity`、`clippy::perf` 全部被显式 deny，没有任何 Clippy 组仅作为提示。编辑器测试中基线的 `clippy::single_range_in_vec_init` 已修复，因此 suspicious 不再需要按名称设置例外。门禁直接使用命令退出码，没有 `continue-on-error`、`|| true` 或隐藏失败的 shell 包装。该门禁只跑一次以复用已有 Linux 依赖并避免重复三份大型编译图；macOS/Windows 专属代码仍由各平台原生 release 测试和打包覆盖，但本门禁不声称涵盖其目标专属 lint。

## 打包门禁

1. 每个任务先运行：

   ```sh
   cargo test --release --locked
   ```

   Linux 任务还会在它之前执行格式和 Clippy 检查；这两个命令失败时不会进入打包。

2. 测试后只构建一次 release 二进制：

   ```sh
   cargo build --release --locked --bin inkling
   ```

3. 打包脚本复用它，不再另起一次构建：

   ```sh
   # macOS
   sh scripts/bundle-macos.sh --skip-build

   # Linux
   sh scripts/bundle-linux.sh --skip-build

   # Windows（PowerShell 7）
   pwsh -NoProfile -File scripts/bundle-windows.ps1 -SkipBuild
   ```

   每个包生成 `BUILD-INFO.txt`、`DISTRIBUTION.txt`、已提交 `third_party/` 的 `THIRD_PARTY_NOTICES.txt`、单一 SPDX 2.3 `sbom.spdx.json`、`PACKAGE_METADATA.json`，以及原样复制的仓库根 `LICENSE` 与 `NOTICE`，并附带分离的 `<archive>.sha256`。有 `.git` 时源码集来自 tracked manifest；无 Git 快照必须使用显式 `source-manifest.txt`，缺失或损坏立即失败，不扫描任意文件。生成 manifest 时排除 packager 输出、resolved `CARGO_TARGET_DIR`、`target/` 和 benchmark dist/gen。构建信息记录源码集/排除项、源码树 SHA-256、revision、source state、构建主机、Rust/Python 版本、SPDX SHA-256/包数和 `evidence_scope`；Notice 与 SBOM 从同一 `Cargo.lock` + `cargo metadata --locked` 图生成，覆盖所有目标条件下的普通依赖和构建依赖（不含 dev-only 包）、锁 checksum、Zorite Markdown/Mermaid/RaTeX 和图标清单，并记录缺失许可正文数量。平台专属构建工具会列入清单，但不表示每个发行二进制都包含它们。根项目在 `Cargo.toml` 中声明 `Apache-2.0`，`LICENSE` 与 `NOTICE` 随仓库提供，根包和文档均记录该许可证。

4. `scripts/check-ci-package.py` 在临时目录解开当前平台的归档，检查根目录、文件布局和平台载体的元数据，然后只调用解包后的程序。

   - macOS：检查 `Info.plist`、版本、bundle id、thin arm64 构建和 ad-hoc 签名。
   - Linux：检查 x86_64 ELF、可执行权限、`ldd` 无缺失库、桌面项 `zh`/`zh_CN` 兜底；在隔离的 `HOME`/`XDG_DATA_HOME` 中运行 `install.sh`，检查启动器、图标、安装后的桌面项，并用 `LANGUAGE`/`LC_ALL` 验证中英文 CLI 文案。再写入与系统语言相反的 `language.v1`，验证两个导出用法 argv 只输出系统文案，同时逐字节比较 `.desktop` 与状态目录，确认未被 CLI 改写。
   - Windows：检查 x64 PE 头、子系统和说明文件；在 Windows 主机上通过 PowerShell 7（`pwsh`）调用原生 `FileVersionInfo` 读取并校验 `ProductName` / `FileDescription` / `OriginalFilename`，非 Windows 主机只做可移植 PE 头与归档/布局检查。
   - 三端：复算源码树哈希，校验归档内 Notice 字节与 `PACKAGE_METADATA.json` 摘要，并与仓库已提交的 `third_party/` 锚点逐字节比较；`disclosure_manifest_sha256` 必须匹配仓库 `third_party/DISCLOSURE_MANIFEST.json`。同时逐字节比较 `LICENSE`/`NOTICE` 与仓库根文件，要求仓库 `LICENSE` 是所声明许可证的官方原文（打包脚本负责生成 Notice 并执行 `--check`，checker 不重新生成或运行 Cargo），读取 `DISTRIBUTION.txt`，再要求编译 profile 为优化 release。随后从自带夹具执行 `--export-html` 和 `--export-pdf`。HTML 检查 doctype、标题、夹具标记和 `<strong>`；PDF 检查 `%PDF`、页对象、Unicode 文本映射和嵌入字体。源目录必须保持逐字节不变。
   - 三端：校验归档内 SPDX 2.3 SBOM 字节与 `PACKAGE_METADATA.json` 摘要，并与仓库已提交的 `third_party/sbom.spdx.json` 逐字节比较；校验 package/relationship identifier、根包 `licenseConcluded`/`copyrightText`、Notice 包数、BUILD-INFO 中的 SBOM SHA-256/包数。checker 不重新生成 SBOM，也不独立核对 `Cargo.lock` checksum，只校验归档内摘要与仓库锚点；缺失、替换或篡改都会失败。
5. 全部检查成功后，脚本才写归档 SHA-256 sidecar 和证据 JSON；证据记录 `evidence_scope=ci|local`、acceptance、源码 revision/tree hash、解包二进制 SHA-256、归档 SHA-256、主机、Python/Rust 版本和运行边界。本地 clean Git 只写 `local-clean`；本地 evidence 永远不设 acceptance。只有 CI、clean Git、expected revision 匹配且状态为 exact 时才是 acceptance 证据。`actions/upload-artifact@v4` 把归档、摘要和证据一起上传，保留 7 天。下载入口是 **Actions → native-build → 对应运行 → Artifacts**。

这些导出只证明解包产物在无窗口路径中可运行并生成符合检查条件的文件。它们不覆盖桌面输入、输入法、读屏或打印对话框。

## 桌面自检

Linux 每次运行都会在 Xvfb、Mesa lavapipe 和软件 OpenGL 下执行解包程序的 `--smoke-test`，因此默认 Linux 任务包含真实 X11 窗口启动和脚本化 GUI 自检。

托管 macOS 和 Windows runner 不保证可交互桌面或 GPU，所以这两端的桌面自检只在手动 **Run workflow** 勾选 `desktop_smoke` 时运行。它使用同一份解包程序，超时或没有可用图形会话会明确失败，但不阻止原本的 headless 打包门禁。

Linux Xvfb 或可选桌面 smoke 的成功只证明该 VM 中的窗口和自检路径可用，不能替代中文 IME、读屏、系统打印或人工窗口验收。macOS 的离屏编辑器 harness 同样不替代真实窗口。

性能 harness 输出源文表面与 Native Rich 的 p95 和中位载入/切模式指标。产品目标为小型及 100 KiB Rich 33 ms、1 MiB Native Rich 50 ms、10 MiB Source 80 ms。5 MiB Native Rich 额外为段首空行结构编辑输出 cold isolated、warm 两组各 48 个“编辑 + draw”样本（首样本单列，另报告 49 次成功样本）；每个样本还必须证明 committed parser root 未变、未新增解析并走局部重基；两组 p50 硬上限均为 30 ms、p95 硬上限均为 75 ms、max 硬上限均为 120 ms；`p95 != max` 仅作分布诊断，不参与硬失败。该局部重基只接受隔离顶层普通段落紧前方的空行插入/删除；标题、列表、表格和围栏代码根节点明确走精确解析回退。UI 线程完整解析增量必须为 0，后续折叠、大纲或 Rich 共享至多 1 次后台语义解析。其余共享 runner 常驻 CI 目标仍只把目标缺口记为 `GAP`，避免普通调度抖动导致无关构建失败。需要受控主机上的严格比较时使用 `--strict-parity`。同一次运行内的数字可用于定位回归，不应直接外推为其他机器或真人输入延迟。

## 产物与发布边界

- macOS：`Inkling-<version>-macos-arm64.zip`，内含 ad-hoc 签名的 `Inkling.app`；未使用 Developer ID 签名，无 hardened runtime，也未 notarize。包内分发说明和 README 都明确写出该状态。
- Windows：`Inkling-<version>-windows-x64.zip`，内含未签名 `Inkling.exe` 和说明；没有安装器。
- Linux：`Inkling-<version>-linux-x86_64.tar.gz`，内含 `bin/inkling`、FreeDesktop 桌面项、`install.sh` 和运行时说明；二进制链接系统 glibc、字体和图形运行库，不是 AppImage、`.deb`、Flatpak 或自包含运行时。

工作流权限为 `contents: read`，只生成 Actions artifacts，不创建 tag、GitHub Release、包仓库记录或部署。artifact 随工作流保留期过期。

仓库在 `Cargo.toml` 中声明 `Apache-2.0`。每个包如实输出 `project_license=Apache-2.0`，并随包提供第三方依赖/资产清单。

## 交互验收

详细项目见[完成清单](completion-checklist.md)。记录时至少保留：

| 层级 | 能证明 | 不能替代 |
| --- | --- | --- |
| CI 打包与解包导出 | 编译、锁定测试、原生打包、平台元数据、无窗口 HTML/PDF 导出 | 用户输入、候选窗、读屏、打印对话框 |
| Linux Xvfb 或可选桌面 smoke | 该 VM 中存在可用图形会话，解包程序能启动窗口并完成自检 | 完整平台交互体验和人工验收 |
| 匹配的 GUI 环境 | 中文 IME、屏幕阅读器、打印路径和实际窗口行为 | 其他操作系统或图形后端的结论 |

IME、读屏和打印不是打包 blocker；缺少这些记录时，只能声明打包与 headless 导出覆盖，不能声明完整交互覆盖或完整 MarkText 对标。

功能回归使用包含 UTF-8 BOM、中文、表格、脚注、图片、公式、图表、Markdown 引用和未知标记的文件，检查打开、修改、撤销、三视图切换、保存和重开后的内容与位置。文件工作区应重测创建、移动、搜索、外部写入和草稿恢复。1、5、10 MiB 文件与 5 万行长表可运行性能探针，但必须区分打开、可见布局、悬挂、内存和同步绘制等测量量。

本地回归命令：

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- \
  -D warnings \
  -D clippy::correctness \
  -D clippy::suspicious \
  -D clippy::style \
  -D clippy::complexity \
  -D clippy::perf
cargo test --release --locked
python3 scripts/check-full-integration.py --quick --perf
python3 scripts/check-full-integration.py --all
cargo run --release --locked -- --smoke-test
```

`check-full-integration.py` 的报告写在 `target/parity/qa-findings.md`。`--smoke-test` 需要可用 GUI 会话；CI 的 `--export-html` 和 `--export-pdf` 是 headless 路径。

## 历史证据

以下为 **2026-11-25** 文档更新前的本地 Apple Silicon macOS 记录，仅作历史基线，不是 GitHub Actions 证据，也不覆盖 Windows、Linux、其他图形会话或真实交互：

- 179 项 Rust release 测试通过，1 项慢速探针默认忽略。
- 42 项严格集成检查通过。
- 完整示例曾从当前本地 release 二进制导出 6 页 A4 PDF；独立工具确认中文可提取且有嵌入图像。
- 80 KiB 长段落的脚本编辑与绘制 p95 为 0.34 毫秒，旧路径复测为 125.73 毫秒；1 MiB 原地编辑及 10 MiB 源码探针保持源文逐字节一致。计时包含脚本修改和同步绘制，不代表真人键入延迟。

这些数字记录的是当时本地工作区，不构成今天的发布声明。

## 模块边界

| 模块 | 职责 | 必须守住的边界 |
| --- | --- | --- |
| 编辑器 | 统一源码位置、查找与替换、样式、IME、选择、撤销、视口绘制 | 模式切换不改写 Markdown；长文键入不复制或布局全文；危险或不支持的内容明确回退。 |
| 表格 | 解析 GFM 表格，对单元格、行列、对齐与移动生成局部修改，按可见行绘制 | 转义竖线和非表格的围栏内容保真；点击或键盘提交使用文档修订检查，保留整文撤销语义。 |
| 工作区 | 文件操作、搜索、状态恢复、外部更改、图片存储 | 修改须处于所选目录，移动后保留现有链接并说明影响；删除可恢复；原件外部修改时保留草稿。 |
| 渲染与导出 | CommonMark/GFM、公式、图表、本地资源、HTML/PDF/打印 | 离线运行，无浏览器内核；HTML 不执行原文脚本；PDF 检查中文、分页和真实导出。 |
| 应用 | 命令与菜单、模式、办公流、主题、专注、快捷键和提示 | 按钮要接上实际功能；昂贵操作后台执行；保有源文、版本与文件路径关联。 |
