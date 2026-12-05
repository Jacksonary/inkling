[English](README.md) | **简体中文**

# 轻墨

面向 Apple Silicon macOS、Windows x64 和 Linux x86_64 的本地 Markdown 编辑器。桌面应用使用 Rust 和 GPUI，笔记仍是普通 `.md` 文件，也可以直接编辑常见的 `.txt` 和 `.text` 纯文本。以 MarkText 的常用写作流程为参考，详见[产品范围](docs/product-scope-and-desktop-architecture.md)、[原生版 CI 与验收](docs/full-native-implementation.md)和[完成清单](docs/completion-checklist.md)。

**仓库地址**：[GitHub](https://github.com/Jacksonary/inkling) | [Gitee](https://gitee.com/weiguoliu/inkling)

## 下载安装

在 [GitHub Releases](https://github.com/Jacksonary/inkling/releases) 或 [Gitee Releases](https://gitee.com/weiguoliu/inkling/releases) 选择对应平台的可用版本。

| 平台 | 安装包 | 安装方式 |
| --- | --- | --- |
| macOS（Apple Silicon） | ZIP | 解压 Inkling.app 并移动到「应用程序」。 |
| Windows（x64） | ZIP | 解压后运行 inkling.exe。 |
| Linux（x86_64） | tar.gz | 解压后按包内说明安装。 |

## 试用

```sh
cargo run --release --locked -- examples/full-demo/home.zh-en.md
```

参数可以是 Markdown 文件、`.txt` / `.text` 纯文本、笔记文件夹，也可以省略。建议先用自己笔记的副本体验。Mac 可以生成本机试用的 `.app` 和 ZIP：

```sh
sh scripts/bundle-macos.sh
open target/macos/Inkling.app
```

| 操作 | macOS / Windows / Linux |
| --- | --- |
| 新建、打开文件、保存 | `⌘N` / `Ctrl+N`、`⌘O` / `Ctrl+O`、`⌘S` / `Ctrl+S` |
| 另存 | `⇧⌘S` / `Ctrl+Shift+S` |
| 切换实时预览与源码 | `⇧⌘M` / `Ctrl+Shift+M`，也可点击界面按钮 |
| 命令面板 | `⇧⌘P` / `Ctrl+Shift+P`，也可从「编辑」菜单打开 |

顶部显示当前文件的相对路径，无路径的新笔记显示当前名称。右上角图标可切换实时预览、源码、阅读和专注四种模式；第二行最左侧的按钮负责展开和收起侧边栏。新建、打开、保存通过「文件」菜单或快捷键操作。侧边栏的已打开文件和工作区根目录各自固定，可分别折叠。点击放大镜切换到独立搜索页：输入时搜索文件名和 Markdown、纯文本正文，结果按文件分组，可点击具体命中行。标题大纲从正文旁按需展开。工作区文件树会列出普通文件；选择暂不支持的格式时，编辑区显示文件名和格式。可编辑文件、拖入打开、快速打开和正文搜索使用同一份支持格式列表：Markdown（`.md`、`.markdown`、`.mdown`、`.mkd`、`.mkdn`）和纯文本（`.txt`、`.text`）。可以按文件名快速打开文件，在文内查找替换，也可以从大纲或本地链接跳到相应位置。纯文本固定复用源码编辑，不会解释 Markdown：标题大纲、实时预览、阅读预览、链接激活、格式快捷键和表格/图片插入都保持关闭；另存为、重命名和移动默认保留 `.txt` / `.text` 扩展名。编辑已有的 UTF-8 文件时，轻墨保留 BOM 和统一的 LF 或 CRLF。混用 LF 和 CRLF 的文件也能打开和编辑，保存时会另存为统一使用 LF 的副本。检测到文件已被其他程序修改时，会拒绝写回原文件，并保留当前编辑，供另存为使用。轻墨会在替换文件前再次检查，但其他程序仍可能在最后一步写入，因此请避免同时用两个应用编辑同一文件。自动保存会延迟写回已有文件名的笔记，同时生成一份恢复副本；未命名内容或与原文件冲突的内容会在下次启动时自动恢复为未保存的标签页，不再显示常驻的恢复提示。恢复副本损坏时，应用会以唯一文件名备份，并提示备份位置。恢复副本暂时无法读取时，应用保留原文件，重启后可再试；已有文件仍可正常保存。

移动或重命名 Markdown 笔记时，图片会留在原处；只有笔记旁受管的 `<stem>.assets` 文件夹受影响时才会提示。移动笔记后，请自行检查指向共享图片的相对链接。

保存成功或切换模式后不保留常驻提示，也不会在底部显示状态栏或字数统计；导出、打印、打开链接、图片处理和文件操作失败时会用一次性原生提示说明原因。实时预览、源码和阅读共享 Markdown 源文。实时预览使用自带的 GPUI 编辑器，按可见区域布局。阅读模式可以勾选 Markdown 任务，点击网页链接会交给系统浏览器。表格可用原生面板逐格编辑。阅读模式可以离线预览本地图片、公式、Mermaid、Markmap 和基础 PlantUML 类图及时序图。编辑与勾选任务共用撤销历史。

阅读模式和实时预览会自动加载文档引用的 HTTPS 图片，图片地址及每次重定向都必须使用 HTTPS，且只能解析到公网地址。Markdown 文档可离线导出为 HTML 或 PDF，也可离线打印。远程图片会在原位置标明已省略。打印使用系统 PDF 查看器。Tauri 和 CodeMirror 只在 `bench/` 的性能对照中使用。

阅读和导出会排版少量受支持的 HTML 标签。要让一篇笔记里的原始 HTML 全部按文字显示，在文件顶部的 YAML 元数据中加入 `render_html: false`。普通 Markdown 格式仍可用。

轻墨为每个应用数据目录保留一个窗口。再次启动会切回已有窗口，通过系统或命令行打开的文件会在该窗口中新增标签页。若一次同时打开文件夹和文件，轻墨会先切换工作区，再打开这些文件。不同数据目录可以分别运行，请避免在两个窗口里同时编辑同一文件。

## 语言

默认跟随系统语言，可在 **设置 → 通用 → 界面语言** 中切换，重启轻墨后生效。重启后窗口标题和应用内文案会一起切换；macOS 的菜单栏、Dock 名称和 Linux 的用户启动器名称也会同步，Windows 的可执行文件名固定为 `Inkling.exe`，窗口标题跟随所选语言。`--export-html`、`--export-pdf`、`--smoke-test` 和 `--probe` 跟随设备/global 系统语言，不读取 macOS 的 App 单独语言覆盖，也不改写桌面语言设置。

## GitHub Actions

[`native-build`](.github/workflows/native-build.yml) 在 `push`、`pull_request` 和手动 **Run workflow** 时运行：

| 目标 | runner | artifact | 归档 |
| --- | --- | --- | --- |
| Apple Silicon macOS | `macos-15` arm64 | `inkling-macos-arm64` | `Inkling-<version>-macos-arm64.zip` |
| Linux x86_64 | `ubuntu-22.04` x64 | `inkling-linux-x86_64` | `Inkling-<version>-linux-x86_64.tar.gz` |
| Windows x64 | `windows-2022` x64 | `inkling-windows-x64` | `Inkling-<version>-windows-x64.zip` |

每个任务先执行 `cargo test --release --locked`，再显式构建一次 `cargo build --release --locked --bin inkling`。macOS 在打包前用 `--exports-only --no-build` 对同一个二进制完成完整 CLI 导出验收，所有打包脚本都用 `--skip-build` / `-SkipBuild` 复用该文件，并需要 Python 3.9 或更新版本生成发布元数据。macOS QA 任务通过专用 CLI 回归实际使用系统 Python 3.9。每个归档包含 `BUILD-INFO.txt`、`DISTRIBUTION.txt`、已提交的 `third_party/` Notice 与单一 `sbom.spdx.json`，以及 `PACKAGE_METADATA.json` 和分离的 `<archive>.sha256`。构建记录包含确定性源码树 SHA-256、`github.sha`、工作流构建 ID、目标、Rust/Python 版本、构建主机、SPDX 哈希/包数和签名状态。Notice 与 SPDX 2.3 JSON 由 `Cargo.lock`、`cargo metadata --locked`、vendored 源码、Mermaid/KaTeX 归属和项目资产生成，并通过 `DISCLOSURE_MANIFEST.json` 绑定源码 manifest；仓库未声明项目许可时如实写 `NOASSERTION`。`PACKAGE_METADATA.json` 将披露文件摘要绑定到编译 release marker、源码 manifest 和归档 sidecar。

`scripts/check-ci-package.py` 在临时目录解开归档，拒绝缺失或多余文件，复算源码树哈希，重新生成并逐字节比较 Notice 与 SPDX SBOM，校验 SPDX identifier、relationship、Notice 包数和依赖 checksum，检查平台元数据，并要求 `INKLING_COMPILED_PROFILE_V1` 为优化级别非零的 release。随后它只调用解包程序完成 HTML、PDF 无界面导出。全部通过后写入 `<archive>.sha256` 和 `.evidence.json`，记录源码 revision/树哈希、精确二进制 SHA-256、归档 SHA-256、SPDX 哈希/包数、运行主机和明确的运行边界。错误源码、缺失或篡改 Notice/SBOM、归档摘要、Debug 或未优化 release 都会失败。

有 Git 时源码 identity 使用 tracked manifest；无 `.git` 快照必须带显式 `source-manifest.txt`，缺失或格式错误会直接失败，不再扫描任意文件组成源码集。生成 manifest 时排除 packager 输出、resolved `CARGO_TARGET_DIR`、`target/`、`bench/tauri2/dist/` 和 `bench/tauri2/src-tauri/gen/`。本地证据写 `evidence_scope=local`、`acceptance=false`；本地 clean Git 只写 `source_state=local-clean`，绝不写 exact。只有固定 CI 的 clean Git checkout、匹配的 `github.sha` 和 `evidence_scope=ci` 才可 acceptance 与 exact。没有 `git rev-parse` 与 clean tracked-file 校验时写 `unversioned-worktree`。

自定义 `--version`、`--artifact-name`、macOS `--bundle-id` 必须用同一组参数传给检查器。`--no-zip`、`--no-archive`、`-NoZip` 只产生 staging 输出，`BUILD-INFO.txt` 写 `artifact=none`，不能生成归档 acceptance evidence。

在 GitHub 的 **Actions → native-build → 对应运行 → Artifacts** 下载上述 artifact。每个 artifact 包含平台归档、SHA-256 sidecar 和证据 JSON，保留期为 7 天。失败或尚未完成的任务没有可用的验收产物。复核下载副本时把 sidecar 值传给 `--expected-archive-sha256`；归档被改动会在解包前失败。

macOS 的 `debug-offscreen-macos` 任务还会运行 `python3 tests/qa/workspace-harness/crash_recovery_verify.py --rounds 3`：从生产状态路径启动一次性 Debug 子进程，对确切 PID 发送 `SIGKILL`，再经生产启动读取路径检查草稿字节完全一致。它和 Python QA、带 GPUI 调试选择器的 Debug 测试、`check-full-integration.py --quick --perf` 都不需要可见窗口、锁定显示器或独立外部服务，也不构建产品 release 二进制。

Linux 任务每次都会在 Xvfb、Mesa 软件渲染和默认虚拟 X11 中运行解包程序的 `--smoke-test`。这是在虚拟帧缓冲中打开真实 X11 窗口，强于离屏测试，但仍不等同于物理桌面、硬件 GPU 或 Wayland 会话。macOS 和 Windows 的桌面窗口检查不默认运行；需要诊断时，在 **Run workflow** 勾选 `desktop_smoke`。这项检查只证明该 runner 的窗口启动和自检路径可用，不覆盖输入法、读屏或打印。

常规 CI 生成本地试用包。macOS 应用使用 ad-hoc 签名，Windows ZIP 内的程序未签名，Linux 归档依赖系统 glibc、字体和显示及图形运行库。每个包都披露签名状态和许可清单。仓库尚未声明项目许可证，包内记为 `project_license=NOASSERTION`。

受保护的 `native-release` 工作流根据与 Cargo 版本一致的 tag 构建 macOS、Windows 和 Linux 包，支持正式版和 `alpha`、`beta`、`rc` 预发布版。工作流验证三端归档和更新清单签名后，再公开完整的 GitHub 草稿。发布使用共用密钥签署更新清单，macOS 与 Windows 原生代码签名为可选。程序优先从 GitHub 检查更新，失败时再尝试 Gitee。下载优先使用已校验清单的来源，失败时切换另一来源。可选的 Gitee 镜像目前尚无轻墨发布。符合条件的 macOS 安装可在应用内安装并重启，Linux 和 Windows 提供校验过的下载供手动安装。配置与操作见[发布指南](docs/releasing.md)。

## 本地试用与证据边界

上面的工作流是仓库中的定义。在当前检出目录运行命令不会执行 GitHub Actions，本地候选副本也不会生成托管 runner 的归档。只有真实的 `native-build` 运行及其可下载 artifact 才能作为对应 CI 证据。

| 证据 | 可以证明 | 不能证明 |
| --- | --- | --- |
| macOS 本地或托管 runner 的 headless / 离屏检查 | 该环境中的 release 测试、一次性编辑器/表格/工作区 harness、状态恢复和 CLI HTML/PDF 导出。 | 物理 macOS 桌面会话、真实键盘或输入法行为、读屏语义，或系统打印对话框和打印机路径。 |
| Linux 打包任务中的 Xvfb | 原生 x64 编译链接、打包、headless 导出，以及 Mesa 软件渲染和虚拟 X11 帧缓冲中的脚本化 GUI 自检。 | 物理 Linux 桌面、硬件 GPU、Wayland、输入法、读屏或打印。 |
| `windows-2022` 的 Windows 打包任务 | 该 Windows runner 上的原生 x64 编译链接、打包和 headless CLI 导出。 | 桌面程序能在真实 Windows 会话中启动并正确交互，或输入法、读屏和打印可用。 |
| macOS 上安装 `x86_64-pc-windows-msvc` target | 仅表示 Rust 认识目标名；依赖构建脚本和链接仍需要 Windows SDK/MSVC。 | Windows 构建、原生工具链链接、Windows 进程运行或 GUI 证据。 |
| 可移植 PE 头检查 | 文件格式、machine、subsystem 和归档布局。 | Windows 原生编译、打包、进程启动或桌面行为。 |
| workflow YAML 或本机 Apple Silicon 命令 | CI 门禁的定义或本地尝试。 | 真实 Windows runner 运行或可下载 Windows artifact。 |

macOS、Windows 和 Linux 的真实输入法、读屏语义与打印仍待验证。单条本地命令、单一平台的通过结果或虚拟显示都不能代替其他平台或真实桌面的证据。当前本地包为试用构建，正式发布由维护者创建符合 Cargo 版本的 tag 后触发。

当前 Apple Silicon 主机虽然安装了 Windows Rust target，但没有 Windows SDK/MSVC 头文件、`link.exe`、`pwsh` 或 Wine。实测 `cargo check --target x86_64-pc-windows-msvc` 会在 `ring` 等依赖的构建脚本中因缺少 `assert.h` 失败；这只是交叉目标静态尝试，不是 Windows 证据。最低发布证据仍必须是成功的 `windows-2022` 运行，以及能下载并校验 `github.sha`、源码树哈希、二进制哈希和归档哈希一致的 artifact；真实 GUI、输入法和打印验收还需匹配的交互式 Windows 机器或云桌面。

## 本地构建和验收

```sh
cargo fmt --check
cargo test --release --locked
cargo run --release --locked -- --smoke-test
python3 scripts/check-full-integration.py --quick --perf
python3 tests/qa/workspace-harness/crash_recovery_verify.py --rounds 3
python3 scripts/check-full-integration.py --all
```

[macOS](scripts/bundle-macos.sh)、[Linux](scripts/bundle-linux.sh) 和 [Windows](scripts/bundle-windows.ps1) 打包脚本只能在对应的原生系统上运行，并需要 Python 3.9 或更新版本生成披露与来源信息。CI 用 `actions/setup-python` 固定 Python 3.12，macOS QA 另行用系统 Python 3.9 执行发布 CLI；可用 `INKLING_PYTHON` 指定解释器。Windows 打包脚本要求 PowerShell 7（`pwsh`）。每个归档都带 `BUILD-INFO.txt`、`DISTRIBUTION.txt`、已提交的 `third_party/` Notice/SBOM、`PACKAGE_METADATA.json` 和分离的 `<archive>.sha256`；Notice/SBOM 由 `scripts/generate-third-party-notices.py` 生成，BUILD-INFO/DISTRIBUTION 由 `scripts/release-metadata.py` 生成，归档由 `scripts/deterministic-archive.py` 写入。三端归档格式和限制见[完成清单](docs/completion-checklist.md)。

无 Git 源码快照在打包前应重新生成并审阅显式 manifest 与已提交的披露清单：

```sh
python3 scripts/release-metadata.py --root . source-manifest --output source-manifest.txt
python3 scripts/generate-third-party-notices.py --root . --check
```

```sh
python3 scripts/make-trial-notes.py target/trial-notes
cargo run --release --locked -- --probe-source target/trial-notes/normal-10MiB.md
```

性能脚本区分源码与实时预览；不要把同步的离屏工作当成真人按键到屏幕的延迟。产品目标只适用于命名的代表性探针：小型和 100 KiB Rich 样本为 33 ms p95，1 MiB Native Rich 的普通键入为 50 ms p95，10 MiB Source 为 80 ms p95。5 MiB Native Rich 探针检查 Native 表面和逐字节文本保真，并执行两个独立的命名产品目标：孤立的 ATX 降级在 50 ms 内完成，普通键入在至少 40 个样本下 p95 不超过 50 ms。它的首键是启动诊断，不属于普通键入预算。同一探针分别测量 49 次 cold isolated 和 49 次 warm 的段首空行插入（首样本单列，两个分布各保留 48 个样本），计时包含同步编辑与 draw；每个样本都必须保留 committed parser root、不新增解析、并走局部重基路径。两组结构换行的 p50 硬上限均为 30 ms、p95 硬上限均为 75 ms、max 硬上限均为 120 ms；`p95 != max` 作为分布诊断报告，不再作为硬门禁。该快路径只覆盖在隔离顶层普通段落紧前方插入或删除空行；标题、列表、表格和围栏代码根节点仍走精确解析回退。结构编辑在 UI 线程增加 0 次完整解析，后续折叠、大纲或 Rich 使用合计至多 1 次合并后的后台语义解析。标准 CI 把未达标的命名产品目标报告为 `GAP`；结构换行时限与解析次数属于硬失败。广泛载入和 Rich 回归断言仍使用更宽松上限，避免共享 runner 的普通调度抖动触发无关失败；在受控主机上，`--strict-parity` 会让已报告的 GAP 失败。历史结果和测量边界见[首轮性能记录](docs/native-first-release.md)及[完整原生版验收](docs/full-native-implementation.md#历史证据)。

## 问题反馈

欢迎在 [GitHub Issues](https://github.com/Jacksonary/inkling/issues) 或 [Gitee Issues](https://gitee.com/weiguoliu/inkling/issues) 提交问题或改进建议。反馈问题时请注明轻墨版本、操作系统和复现步骤。

## 打赏支持

如果轻墨对你有帮助，欢迎请作者喝瓶啤酒。

<table>
  <tr>
    <td align="center"><img src="docs/images/weixinpay.png" width="240" alt="微信支付打赏二维码"><br>微信支付</td>
    <td align="center"><img src="docs/images/alipay.png" width="240" alt="支付宝打赏二维码"><br>支付宝</td>
  </tr>
</table>
