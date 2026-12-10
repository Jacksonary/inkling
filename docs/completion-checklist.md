# 轻墨发布前完成清单

验收分为两类证据：GitHub Actions 托管 runner 上必须通过的打包门禁，以及在与目标平台匹配的 GUI 环境中进行的交互验证。托管 VM 或云桌面可以承担两类验证。

打包完成以 [`native-build`](../.github/workflows/native-build.yml) 的实际运行和可下载 artifact 为准；交互覆盖以对应图形环境中的操作记录为准。本地回归、某一种平台的成功或某一层检查都不能自动勾选其他项目。

## 发布门禁

矩阵为 `macos-15` arm64、`ubuntu-22.04` x64 和 `windows-2022` x64。每次运行包含以下步骤：

发布脚本的最低 Python 版本是 3.9。CI 通过 `actions/setup-python@v5` 固定 Python 3.12；macOS 的 `/usr/bin/python3` 3.9.6 还必须实际执行 `release-metadata.py` 的 `notices`/`sbom`/`build-info`、检查器 `--help`，并对 4 个 publish/packaging 脚本 `generate-third-party-notices.py`、`write-package-metadata.py`、`deterministic-archive.py`、`prepare-release.py` 执行 `py_compile` 与 `--help`（`prepare-release.py --help` 同时导入 `release_gitee.py`）；`release_gitee.py` 没有独立 CLI，单独执行 `py_compile` 覆盖其语法。不能只以开发机 Python 3.12 的通过结果作为兼容性证据。Windows `bundle-windows.ps1` 要求 PowerShell 7（`pwsh`），不再声明 PowerShell 5.1 兼容。

| 步骤 | 通过条件 |
| --- | --- |
| 依赖安全 | `security` 任务在 push/dispatch 上执行 `cargo audit` 和 `cargo deny check`；所有 `package` 任务依赖它（PR 上由 `security.yml` 覆盖，跳过时仍允许打包）。 |
| OS watcher 矩阵 | `watcher-e2e` 在 `ubuntu-22.04`（inotify）和 `windows-2022`（ReadDirectoryChangesW）上运行精确匹配的 `#[ignore]` watcher 测试，并要求 `test result: ok. 1 passed`；macOS FSEvents 由 `debug-offscreen` 覆盖。任一矩阵分支失败都会阻止三个归档任务。 |
| 格式与 full Clippy | Linux 打包任务在 release 测试前成功运行 `cargo fmt --all --check` 和 full Clippy 命令：Rust 编译器警告以及 `clippy::correctness`、`clippy::suspicious`、`clippy::style`、`clippy::complexity`、`clippy::perf` 全部是硬失败；编辑器测试中基线的 `clippy::single_range_in_vec_init` 已修复，不再需要按名称设置例外。没有 `continue-on-error` 或 `|| true`。macOS/Windows 专属分支由各自原生 release 测试和打包覆盖，但不计入 Linux lint 结论。 |
| 锁定测试 | 三个任务都成功执行 `cargo test --release --locked`。 |
| 单一二进制 | 随后执行一次 `cargo build --release --locked --bin inkling`；打包脚本用 `--skip-build` / `-SkipBuild` 复用该文件。 |
| 来源绑定 | 三个任务继承同一个 `INKLING_SOURCE_REVISION=${github.sha}` 和 `INKLING_BUILD_ID`。Git checkout 以 tracked manifest 为源码集；无 `.git` 快照必须使用显式 `source-manifest.txt`，缺失/损坏即失败，不再扫描任意生成物。生成 manifest 时排除 packager 输出、resolved `CARGO_TARGET_DIR`、`target/`、`bench/tauri2/dist/` 和 `bench/tauri2/src-tauri/gen/`。每个包的 `BUILD-INFO.txt` 记录源码集、排除项、确定性源码树 SHA-256、来源状态、版本、目标、构建主机、Rust/Python 版本；检查器复算并要求一致。 |
| 许可证与分发状态 | 包内使用已提交的 `third_party/THIRD_PARTY_NOTICES.txt` 与单一 SPDX 2.3 `sbom.spdx.json`，由 `scripts/generate-third-party-notices.py` 从 `Cargo.lock`、`cargo metadata --locked`、锁定的 registry 源码、手写的 zorite-editor derived 代码归属、Mermaid/KaTeX 归属和项目资产生成。清单纳入所有目标条件下的普通依赖和构建依赖，组件和许可正文数量以 `DISCLOSURE_MANIFEST.json` 为准。该文件将披露摘要绑定到源码 manifest；`PACKAGE_METADATA.json` 再绑定 release marker、manifest 和归档 sidecar。根项目在 `Cargo.toml` 中声明 `Apache-2.0`，Notice、SPDX root 和证据均记录 `Apache-2.0`；`LICENSE` 提供 Apache-2.0 原文，`NOTICE` 记录版权归属，两者随归档原样分发。`DISTRIBUTION.txt` 明确分发、签名和安装器状态。 |
| 归档解包检查 | `scripts/check-ci-package.py` 在临时目录解开归档，确认精确布局，校验包内 Notice/SBOM 字节与 `PACKAGE_METADATA.json` 摘要，并与仓库已提交的 `third_party/` 锚点逐字节比较；`disclosure_manifest_sha256` 必须匹配仓库 `third_party/DISCLOSURE_MANIFEST.json`。它逐字节比较 `LICENSE`/`NOTICE` 与仓库根文件，要求仓库 `LICENSE` 是所声明许可证的官方原文，并校验 SPDX 2.3 package/relationship ID、根包 `licenseConcluded`/`copyrightText` 和 Notice 包数，再检查平台元数据；Notice/SBOM 由打包脚本生成并执行 `--check`，checker 不重新生成、不运行 Cargo，也不独立核对 `Cargo.lock` checksum；macOS 校验 ad-hoc 签名以及“无 Developer ID、无 hardened runtime、未公证”，Linux/Windows 校验 ELF/PE 头。Windows 主机还用 PowerShell 7 原生 FileVersionInfo 校验版本资源，Linux 用隔离安装验证 CLI 不写桌面项或语言状态。 |
| 解包 headless 导出 | 只调用解包后的程序，从自带夹具导出 HTML 和 PDF。HTML 检查标题、夹具内容和强文本；PDF 检查 `%PDF`、页对象、Unicode 映射和嵌入字体。源目录必须保持不变。 |
| Linux 窗口自检 | 每次 Linux 运行都在 Xvfb 与 Mesa 软件渲染下执行解包程序的 `--smoke-test`。 |
| 摘要与证据 | 全部检查成功后才写 `<archive>.sha256` 与 `.evidence.json`。证据记录 `evidence_scope=ci|local`、acceptance 状态、源码 revision/源码集、源码树 SHA-256、解包二进制 SHA-256、归档 SHA-256、SPDX SHA-256/包数/关系数、构建主机、Python/Rust 版本、许可缺失计数和运行边界。本地 clean Git 只能写 `source_state=local-clean`；本地 evidence 永远不是 acceptance。只有 CI 中 clean Git、expected revision 匹配且 scope 为 `ci` 才可 acceptance 与 `source_state=exact`。使用 sidecar 复核时通过 `--expected-archive-sha256`；篡改归档会失败。 |
| artifact 上传 | 上述检查通过后才上传 `inkling-macos-arm64`、`inkling-linux-x86_64`、`inkling-windows-x64`，每个 artifact 同时含归档、SHA-256 和证据 JSON。 |

下载入口是 **Actions → native-build → 对应运行 → Artifacts**，保留期为 7 天。三个 package 任务及对应下载都成功，并且 `security`、`debug-offscreen`、`watcher-e2e` 门禁全部通过，才算取得三端 CI 证据。

同一个工作流还在 macOS 单独运行 `debug-offscreen-macos`，检查 Python QA 脚本，执行包含 GPUI 调试选择器的离屏回归测试，并运行 `python3 scripts/check-full-integration.py --quick --perf`。它还会执行 3 轮崩溃恢复、精确匹配的 `#[ignore]` watcher 测试、release profile 的大文档索引 smoke、writing-preference harness 和 manifest 漂移检查。最后一项生成一次性 crate，覆盖 121 行和 50,001 行 Native 表、任务框、模式/选择/撤销、10 MiB Source、1 MiB Native Rich 与命名的性能指标，不构建产品 release、不运行 CLI 导出，也不要求交互桌面；这个任务不生成归档。

发布 tag 的 `native-release` 不依赖 `native-build`，因此在自身 `safety-gates` 中重复关键门禁：macOS 与 Linux 执行 3 轮崩溃恢复，macOS/Linux/Windows 都执行精确 watcher 测试；macOS 与 Linux 还执行完整无过滤的 Debug 套件，macOS 另执行 a11y 纯 Node 生产属性门禁（4 个共享 Role/label/value/active-descendant 测试必须通过）与真实 AccessKit 树信息性记录（hosted runner 无适配器，0/3 的 `real_tree_percent` 仅告警、不阻塞）、release profile 大文档 smoke、writing-preference harness 和 `check-full-integration.py --quick --perf`。该 job 在任何 Cargo 步骤前把 `CARGO_HOME` 与 `INKLING_QA_CARGO_HOME` 指向同一个 `$RUNNER_TEMP/cargo-home`，避免离线 metadata 使用空的 `target/cargo-home`；超时设为 90 分钟以覆盖同等冷缓存编译量。发布 `package` 依赖 `validate` 与 `safety-gates`，任一失败都会阻止签名和发布。

性能数值是离屏 harness 证据，不是目标硬件或真人输入延迟证明。常驻 CI 把产品 p95 目标缺口记为 `GAP`，只用宽松回归上限阻止明显退化；受控主机的严格比较使用 `--strict-parity`。

`workflow_dispatch` 还提供可选的 `desktop_smoke` 复选框，默认关闭。勾选后，只有 macOS 和 Windows 任务会尝试在托管 runner 上执行解包程序的 `--smoke-test`。它是窗口诊断项，不是 artifact 上传门禁，也不证明输入法、读屏或打印。

## 产物形态

| 平台 | 归档 | 可声明 | 不可据此声明 |
| --- | --- | --- | --- |
| macOS arm64 | `Inkling-<version>-macos-arm64.zip`，含 `Inkling.app` | 结构和 ad-hoc 签名校验通过；包内和 README 均明示无 Developer ID、无 hardened runtime、未公证 | Developer ID 签名、notarization、公开分发资格 |
| Windows x64 | `Inkling-<version>-windows-x64.zip`，含 `Inkling.exe` | 便携目录可解压运行 | 安装器、代码签名、SmartScreen 信誉 |
| Linux x86_64 | `Inkling-<version>-linux-x86_64.tar.gz`，含 `bin/inkling`、桌面项、`install.sh` 和说明 | 目标系统依赖齐全时可运行 | AppImage、`.deb`、Flatpak、自包含运行时或更老 glibc 兼容性 |

脚本实现和归档结构以 [macOS](../scripts/bundle-macos.sh)、[Linux](../scripts/bundle-linux.sh)、[Windows](../scripts/bundle-windows.ps1) 为准。

同一源码树哈希下若两次构建的归档 SHA-256 不同，不能宣称 bit-identical。此时必须按证据中的构建主机、Rust 版本、构建 ID 和目标平台解释差异；只有同一源码树、同一锁定依赖、同一工具链和同一目标重复构建并比对 sidecar 后，才可声明可复现归档。

自定义 `--version`、`--artifact-name`、`--bundle-id` / `-Version`、`-ArtifactName` 必须用同一组参数传给检查器，使归档名、Linux/Windows 顶层目录和 macOS bundle id 从同一来源派生。`--no-zip`、`--no-archive`、`-NoZip` 仅产生 staging 输出，`BUILD-INFO.txt` 写 `artifact=none` / `artifact_kind=staging`，不能生成归档 acceptance evidence。

## Windows x64 原生证据最小矩阵

| 层级 | 执行位置 | 最小验收 | 不可冒充的证据 |
| --- | --- | --- | --- |
| 本机交叉尝试 | Apple Silicon macOS | 可记录 `cargo check --target x86_64-pc-windows-msvc` 的通过或失败；本机缺少 Windows SDK/MSVC 时，依赖构建脚本会先失败 | 不算 Windows 构建、打包或运行分 |
| 原生构建与打包 | `windows-2022` x64 | `cargo test --release --locked`、`cargo build --release --locked --bin inkling`、`pwsh -NoProfile -File scripts/bundle-windows.ps1 -SkipBuild` 全部成功，`FileVersionInfo` 和 x64 PE 检查通过 | PE 头静态检查、macOS 上安装 target、workflow YAML |
| 原生进程运行 | `windows-2022` x64 | `check-ci-package.py` 解包后实际启动 `Inkling.exe`，HTML/PDF headless 导出成功；证据 JSON 的 `headless_exports` 为 `native_process` | 仅解包、仅解析 PE、仅看 CI 配置 |
| 窗口诊断 | 可用的交互式 Windows VM/真机 | 显式勾选 `desktop_smoke` 或手动运行同一解包程序，`--smoke-test` 完整 marker 通过；生成独立桌面证据 | 不覆盖输入法、读屏、打印或真实用户流程 |
| 人工平台验收 | 真实 Windows 桌面或云桌面 | 完成交互覆盖表中的输入、IME、读屏、打印、文件与大文件检查，并记录机器、会话和构建摘要 | 不能由 headless 或可选 smoke 代替 |

本机 Apple Silicon 取得 Windows 原生证据的硬障碍是：当前没有 Windows SDK/MSVC C/C++ 头文件和链接器、没有 `pwsh`/Wine，Windows 打包脚本也主动要求 Windows x64 主机。安装 Rust target 只能改变交叉目标类型检查的起点，不会变成 Windows 真机或 runner 证据。

## 交互覆盖

以下检查独立于 artifact 门禁，需要在实际 GUI 会话中留下平台、构建、图形后端和操作结果。记录应区分托管 VM、云桌面或本地机器。

| 范围 | 需要验证的内容 |
| --- | --- |
| 三视图和文档位置 | 混合段落、列表、表格和代码的往返切换；选区方向、上方可见位置、折叠状态、标签恢复和共享撤销。 |
| 原地写作 | 表格逐格编辑和长表修改；任务框、图片、跨块粘贴、中文输入、格式和撤销样本。 |
| 文件和可靠性 | 快开、搜索、大纲、会话、新建与重命名、移动后的链接提示、可恢复删除、自动保存、外部冲突和恢复副本。 |
| 语法和导出 | GFM、脚注、元数据、目录、标题锚点、公式、支持的 Mermaid 图型和 HTML 安全性；PDF 的中文、分页、表格、图片和代码着色。 |
| 设置和打印 | 外观、字体、宽度、专注、打字机、快捷键和重启后保持；通过系统 PDF 查看器进入打印对话框，不提交真实打印任务。 |
| 输入法、无障碍和平台 | 记录 macOS、Windows、Linux 的中文候选窗、组字和候选选择；至少一项系统读屏；Linux 注明 X11 或 Wayland。这些是覆盖项，不阻塞打包。 |
| 大文件 | 1/5/10 MiB 与长表的打开、修改、保存和逐字节对照；脚本编辑时延与真人交互时延分开报告。 |

缺少匹配 GUI 证据时，应写“打包可完成，交互覆盖未验证”。IME、读屏和打印缺口不影响 artifact 的存在，但不能用于宣称完整 MarkText 对标或完整三端交互验收。

## 完成判定

打包门禁完成要求 `security`、`debug-offscreen` 和 `watcher-e2e` 矩阵全部成功，三个 `native-build` package 任务成功、对应 artifact 在保留期内可下载，并且解包 headless 导出和 Linux Xvfb 自检通过。发布 tag 还要求 `native-release` 的 `validate` 与 `safety-gates` 成功。交互覆盖完成要求清单中的项目都有可定位的平台和图形会话记录。

正常回归仍可运行：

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
python3 scripts/check-full-integration.py --all --strict-parity
cargo run --release --locked -- --smoke-test
```

`check-full-integration.py` 的报告写在 `target/parity/qa-findings.md`。脚本结果、托管 runner 结果和人工 GUI 记录应分别保留。历史本地结果只是基线，不自动勾选本清单；日期和范围见[完整原生版验收](full-native-implementation.md#历史证据)。
