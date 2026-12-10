**English** | [简体中文](README.zh-CN.md)

# Inkling

A local Markdown editor for Apple Silicon macOS, Windows x64, and Linux x86_64. The desktop app is built with Rust and GPUI; notes remain ordinary `.md` files, and common `.txt` / `.text` plain-text files can be edited directly. The everyday writing flow is modeled on MarkText. See the [product scope](docs/product-scope-and-desktop-architecture.md), [native CI and acceptance notes](docs/full-native-implementation.md), and [completion checklist](docs/completion-checklist.md) (design docs are currently in Chinese).

**Repository**: [GitHub](https://github.com/Jacksonary/inkling) | [Gitee](https://gitee.com/weiguoliu/inkling)

## Download

Download the latest platform packages from [GitHub Releases](https://github.com/Jacksonary/inkling/releases). Gitee is a source mirror: its [Releases page](https://gitee.com/weiguoliu/inkling/releases) carries source archives only and does not host platform packages.

| Platform | Package | Installation |
| --- | --- | --- |
| macOS (Apple Silicon) | ZIP | Extract Inkling.app and move it to Applications. |
| Windows (x64) | ZIP | Extract the archive and run inkling.exe. |
| Linux (x86_64) | tar.gz | Extract the archive and follow its installation instructions. |

## Try it

```sh
cargo run --release --locked -- examples/full-demo/home.zh-en.md
```

The argument may be a Markdown file, a `.txt` / `.text` file, a notes folder, or omitted. Try it on a copy of your own notes first. On macOS you can also build a local `.app` and ZIP:

```sh
sh scripts/bundle-macos.sh
open target/macos/Inkling.app
```

| Action | macOS / Windows · Linux |
| --- | --- |
| New, open, save | `⌘N` / `Ctrl+N`, `⌘O` / `Ctrl+O`, `⌘S` / `Ctrl+S` |
| Save As | `⇧⌘S` / `Ctrl+Shift+S` |
| Switch Live Preview and Source | `⇧⌘M` / `Ctrl+Shift+M`, or use the toolbar |
| Find / Find and Replace | `⌘F` / `⌥⌘F`, `Ctrl+F` / `Ctrl+Alt+F` |
| Search in Files | `⇧⌘G` / `Ctrl+Shift+G` |
| Focus Mode | `⇧⌘F` / `Ctrl+Shift+F` |
| Command Palette | `⇧⌘P` / `Ctrl+Shift+P`, or open it from the Edit menu |

The title bar shows the current file's relative path; an untitled note shows its name. The toolbar switches between Live Preview, Source, Reading, and Focus Mode. On Windows and Linux Inkling draws a menu bar at the top of the window (F10 opens it); narrow windows keep File, Edit, and View visible and move the other menus into a “More” overflow menu. macOS keeps the native menu bar. The leftmost button on the second row expands or collapses the sidebar. Use the File menu or shortcuts to create, open, and save files. The sidebar contains the workspace tree and a bookmark for the current note. Click the magnifier to open the search page: file names and Markdown/plain-text bodies are searched as you type, results are grouped by file, and individual matching lines can be opened. The heading outline expands beside the document on demand. The workspace tree lists regular files; external changes are picked up automatically, hidden entries, managed `.assets` folders and symlinked directories are ignored, and network filesystems without events can be refreshed manually. Unsupported formats show their name and format in the editor. Editable files, drag-to-open, Quick Open, and body search share one allowlist for Markdown (`.md`, `.markdown`, `.mdown`, `.mkd`, `.mkdn`) and plain text (`.txt`, `.text`). Quick Open finds files by name; Find and Replace works inside the document; the outline and local links jump to the corresponding location. Plain text always uses the Source editor and is never interpreted as Markdown: heading outline, Live Preview layout, Reading preview, link activation, formatting shortcuts, and table/image insertion remain off. Save As, rename, and move keep the `.txt` / `.text` extension by default. When editing an existing UTF-8 file, Inkling preserves the BOM and consistent LF or CRLF line endings. A file with mixed LF and CRLF can be opened and edited as a draft; Save As creates a separate LF copy. If Inkling detects an external change, it refuses to overwrite the file and keeps the current edit for Save As. Inkling checks again immediately before replacing the file; avoid editing the same file in two apps at once, because another app can still write during that final step. Autosave writes named notes back after a delay and also writes a recovery copy; untitled drafts or content conflicting with the original are silently restored as unsaved tabs on the next launch, without a persistent recovery bar. Damaged recovery copies are moved to a uniquely named backup and Inkling shows its location. If a recovery copy cannot be read, Inkling leaves it untouched until the next launch; existing files can still be saved normally.

When a Markdown note is moved or renamed, Inkling migrates its managed sibling folder named `<stem>.assets`, rewrites links to that folder in the moved note and in other notes in the same directory, and shows a notice when such a folder is affected. Relative links outside that managed folder are left unchanged; check them yourself after moving a note.

Inkling does not keep a persistent status message after a successful save or mode switch. A bottom status bar shows the 1-based caret line and grapheme column, the selected character count, word and character counts of the exact source, the saved encoding (UTF-8 or UTF-8 BOM) and line endings (LF, CRLF or Mixed); Focus Mode hides it. Words are runs separated by Unicode whitespace, so CJK text is not word-segmented and is counted per character instead. Character counts use Unicode scalar values and the normalized LF source: CRLF `\r` bytes and a BOM are not counted. Counts are cached per revision, large selections show `Selected …` until dragging pauses, and documents over 256 KiB defer counts. Export, print, open-link, image, and file-operation failures use one-shot native alerts that explain the cause. Live Preview, Source, and Reading share the same Markdown source. Live Preview uses the built-in GPUI editor, which lays out only the visible region. Reading mode can check Markdown tasks, and web links are handed to the system browser. Tables can be edited cell by cell in a native panel. Reading mode previews local images, formulas, Mermaid, Markmap, and basic PlantUML class and sequence diagrams offline. Editing and task checking share one undo history.

Reading and Live Preview automatically load remote images referenced by the document when the image URL and every redirect use HTTPS and resolve only to public Internet addresses. HTML and PDF export and printing work offline. Remote images are marked where they were omitted. Printing uses the system PDF viewer. Tauri and CodeMirror are used only for the performance comparison under `bench/`.

Reading and export render a small set of supported HTML tags. To show all raw HTML in a note as text, add `render_html: false` to the YAML metadata at the top of the file. Normal Markdown formatting still works.

Inkling uses one window per app data folder. Opening it again brings that window forward, and files selected through the system or passed on the command line open as tabs in it. If a single launch includes a folder and files, Inkling switches the workspace before opening those files. Different app data folders can run separately, so avoid editing the same file in both windows.

## Language

Inkling follows the system language by default. Change it in **Settings → General → Interface language**; restart Inkling to apply. After restart, the window title and in-app copy switch together. On macOS the menu bar and Dock name follow, and on Linux the per-user launcher name is synchronized; Windows keeps the executable name `Inkling.exe` while the window title follows the chosen language. `--export-html`, `--export-pdf`, `--smoke-test`, and `--probe` follow the device’s global system language, not a macOS per-app language override, and do not rewrite desktop language settings.

## GitHub Actions

[`native-build`](.github/workflows/native-build.yml) runs on `push`, `pull_request`, and manual **Run workflow**:

| Target | Runner | Artifact | Archive |
| --- | --- | --- | --- |
| Apple Silicon macOS | `macos-15` arm64 | `inkling-macos-arm64` | `Inkling-<version>-macos-arm64.zip` |
| Linux x86_64 | `ubuntu-22.04` x64 | `inkling-linux-x86_64` | `Inkling-<version>-linux-x86_64.tar.gz` |
| Windows x64 | `windows-2022` x64 | `inkling-windows-x64` | `Inkling-<version>-windows-x64.zip` |

Each package job first runs `cargo test --release --locked`, then explicitly builds `cargo build --release --locked --bin inkling`. On macOS, `--exports-only --no-build` verifies the full CLI export suite against that same binary before the packager reuses it; all packaging scripts receive `--skip-build` / `-SkipBuild` and require Python 3.9 or newer for release metadata. The macOS QA job exercises the system Python 3.9 interpreter through a dedicated CLI regression. Every archive contains `BUILD-INFO.txt`, `DISTRIBUTION.txt`, the repository `LICENSE` and `NOTICE`, `THIRD_PARTY_NOTICES.txt`, one `sbom.spdx.json`, and `PACKAGE_METADATA.json`, plus a detached `<archive>.sha256`. The build record contains the deterministic source-tree SHA-256, `github.sha`, workflow build ID, target, Rust version, Python version, build host, SPDX hash/count, and signing status. The notice and SPDX 2.3 JSON are the committed `third_party/` inventory generated from `Cargo.lock`, `cargo metadata --locked`, the locked registry sources, the hand-authored zorite-editor derived-code attribution, Mermaid/KaTeX attributions and project assets; they are bound to the source manifest in `DISCLOSURE_MANIFEST.json`, and record the root project's `Apache-2.0` license. `PACKAGE_METADATA.json` binds those disclosure digests to the compiled release profile, source manifest, and archive sidecar.

`scripts/check-ci-package.py` unpacks the archive in a temporary directory, rejects missing or extra files, recomputes the source-tree hash, and validates the Notice/SBOM bytes against both the recorded `PACKAGE_METADATA.json` digests and the committed repository `third_party/` anchor bytes; `disclosure_manifest_sha256` must match the committed `third_party/DISCLOSURE_MANIFEST.json` (the packaging scripts generate the disclosures and run `generate-third-party-notices.py --check`; the checker does not run Cargo or regenerate disclosures, and it does not independently verify `Cargo.lock` checksums). It also byte-compares the packaged `LICENSE` and `NOTICE` with the repository files, requires the repository `LICENSE` to be the official text of the declared license, validates SPDX identifiers and relationships plus the root `licenseConcluded`/`copyrightText`, checks that SPDX dependencies match the Notice package count, checks platform metadata, and requires the compiled `INKLING_COMPILED_PROFILE_V1` marker to say release with nonzero optimization. It then runs the unpacked app through HTML and PDF headless export. After all checks pass it writes `<archive>.sha256` plus an `.evidence.json` containing the source revision/tree hash, exact binary SHA-256, archive SHA-256, SPDX hash/count, host, and explicit runtime boundary. A different source revision/tree, missing or altered Notice/SBOM, archive digest, Debug binary, or unoptimized release binary fails. The anchor trust boundary stops at the current checkout: the checker binds packaged notices/SBOM to that checkout's `third_party/`, and a clean CI checkout at `github.sha` is the outer trust root; if `third_party/` for the same revision is rewritten and committed, the checker cannot tell the difference.

Source identity uses Git tracked files when available. An unversioned snapshot must contain an explicit `source-manifest.txt`; missing or malformed manifests fail closed, and arbitrary files are never scanned into the source set. The manifest is generated with packager output, resolved `CARGO_TARGET_DIR`, `target/`, `bench/tauri2/dist/`, and `bench/tauri2/src-tauri/gen/` excluded. Local evidence is marked `evidence_scope=local` and `acceptance=false`; a clean local Git tree records `source_state=local-clean`, never `exact`. Only a pinned CI run with a clean Git checkout, matching `github.sha`, and `evidence_scope=ci` may set `acceptance=true` and `source_state=exact`. Without `git rev-parse` plus clean tracked-file validation, the package records `unversioned-worktree`.

Custom package names stay consistent with verification: pass the same `--version`, `--artifact-name`, and macOS `--bundle-id` to the checker. Staging-only runs (`--no-zip`, `--no-archive`, or `-NoZip`) write `artifact=none` and cannot produce archive acceptance evidence.

On Linux, the same package job also runs `cargo fmt --all --check` before the release tests, followed by a full Clippy gate. `-D warnings` makes Rust compiler warnings blocking and also promotes Clippy warnings. `clippy::correctness`, `clippy::suspicious`, `clippy::style`, `clippy::complexity`, and `clippy::perf` are all explicitly denied, so no Clippy group is advisory. The baseline `clippy::single_range_in_vec_init` finding in the editor tests has been fixed, so suspicious findings no longer need a named exception. The gate uses ordinary command exit status and has no `continue-on-error`, `|| true`, or shell wrapper that masks failures. It is run once because repeating the full lint compile in all three release jobs would duplicate most of the graph. macOS- and Windows-only Rust branches are compiled and tested on their native package runners, but their target-specific lint diagnostics are not included in the Linux Clippy result.

On macOS, the `debug-offscreen-macos` job runs the Python QA suite; `python3 tests/qa/workspace-harness/crash_recovery_verify.py --rounds 3`, which starts a disposable Debug child from the production state path, sends that exact process `SIGKILL`, and checks through the production startup read that recovery restores either the old or the new committed snapshot, never a half-written one (at least one round must restore the complete new draft); the locked Debug test binary with GPUI test selectors enabled; the exact ignored OS watcher test; the exact ignored large-document index smoke against a release-optimized test binary; the writing-preference harness against temporary state with a step timeout; and `python3 scripts/check-full-integration.py --quick --perf`. The last command builds disposable harness crates from production sources and covers the headless editor, task checkboxes, a 121-row Native table, a 50,000-row Native table, exact source edits and undo, 10 MiB Source, 1 MiB Native Rich, and the 5 MiB Native Rich distribution. These checks do not need a visible window, locked display, separate external service, release product binary, package, or network after dependencies are available.

Both ignored commands pass `--exact` and require `test result: ok. 1 passed`, so a renamed or moved test (or a filter matching nothing) fails instead of exiting successfully with zero tests. The real watcher test is also run on Linux (`inotify`) and Windows (`ReadDirectoryChangesW`) native runners, not only macOS FSEvents. Every `package` job needs `security`, `debug-offscreen`, and the full `watcher-e2e` matrix, so a failed dependency audit, stale `source-manifest.txt`, crash-recovery round, large-document smoke, or any watcher runner blocks the archives.

The release path repeats the critical gates in `native-release`: the `validate` job runs `cargo audit`, `cargo deny check`, the Python QA suite, and the committed-manifest drift check; a `safety-gates` job runs on macOS, Linux, and Windows. It runs three crash-recovery rounds (including mid-write kills) on macOS and Linux, the exact watcher test on all three runner families, and the full unfiltered Debug suite on macOS and Linux; Windows skips that suite and runs the same named headless Debug subset as `native-build` instead. On macOS it also runs the release-profile large-document index smoke, the writing-preference harness, and `check-full-integration.py --quick --perf`. The release `package` job needs both jobs, so a tag cannot be signed or published when these gates fail.

Download artifacts from **Actions → native-build → the run → Artifacts**. Each artifact contains the platform archive, its SHA-256 sidecar, and evidence JSON. Artifacts are retained for 7 days. Failed or unfinished jobs have no acceptance artifact. To re-check a downloaded copy, pass the sidecar value through `--expected-archive-sha256`; an altered archive fails before extraction.

The Linux job runs the unpacked app's `--smoke-test` under Xvfb, Mesa software rendering, and a default virtual X11 display. This opens a real X11 window in a virtual framebuffer, which is stronger than an offscreen test but still differs from a physical desktop, hardware GPU, and a Wayland session. The macOS and Windows desktop-window checks are not run by default; select `desktop_smoke` in **Run workflow** when diagnosing. That check only proves the window starts and the self-test path works on that runner; it does not cover input methods, screen readers, or printing.

Ordinary CI produces local trial packages. The macOS app is signed ad hoc, the Windows ZIP contains an unsigned executable, and the Linux archive depends on system glibc, fonts, and display and graphics libraries. Every package discloses its signing status and license inventory. The repository declares `project_license=Apache-2.0` in `Cargo.toml`; the authoritative text is in `LICENSE` and attribution in `NOTICE`.

The protected `native-release` workflow builds macOS, Windows and Linux packages for tags that match the Cargo version. It supports stable releases and `alpha`, `beta`, and `rc` prereleases. It verifies every package and the signed update manifest before promoting a complete GitHub draft. The release build signs the update manifest with the shared key. Native macOS and Windows code signing is optional. Updates check GitHub first and fall back to Gitee on failure. A download starts from the source of the verified manifest and retries the other source on failure. The optional Gitee mirror currently has no mirrored platform archives; its release entry carries source archives only. Eligible macOS installations can install and restart from the app. Linux and Windows provide verified downloads for manual installation. See the [release guide](docs/releasing.md).

## Local trial and evidence scope

The workflow described above is a definition. Commands run from this checkout do not run GitHub Actions, and a local candidate does not produce the hosted runner's archives. Treat `native-build` as CI evidence only when a real run and its downloadable artifact establish it.

| Evidence | Can establish | Does not establish |
| --- | --- | --- |
| macOS local or hosted headless/offscreen checks | Release tests, disposable editor/table/workspace harnesses, state recovery, and CLI HTML/PDF exports on that runner. | A physical macOS desktop session, real keyboard or IME behavior, screen-reader semantics, or the system print dialog and printer path. |
| Linux package job under Xvfb | Native x64 compile/link, packaging, headless exports, and a scripted GUI smoke in a virtual X11 framebuffer with Mesa software rendering. | A physical Linux desktop, hardware GPU behavior, Wayland, input methods, screen readers, or printing. |
| Windows package job on `windows-2022` | Native x64 compile/link, packaging, and headless CLI export evidence from that Windows runner. | That the desktop application starts or behaves correctly in a real Windows session, or that IME, screen readers, and printing work. |
| `x86_64-pc-windows-msvc` target installed on macOS | Only that Rust knows the target name; dependency build scripts and the MSVC linker still need the Windows SDK/MSVC toolchain. | A Windows build, PE linked by the native toolchain, Windows process execution, or GUI evidence. |
| Portable PE-header inspection | File format, machine type, subsystem, and archive layout. | Native Windows compilation, packaging, process launch, or desktop behavior. |
| Workflow YAML or a local Apple Silicon command | The intended CI gate. | A Windows runner run or downloadable Windows artifact. |

IME, screen-reader semantics, and real printing remain pending on macOS, Windows, and Linux. A successful local command, one platform's gate, or a virtual display cannot be used to claim coverage for the others.

This Apple Silicon host has the Windows Rust target installed but no Windows SDK/MSVC headers, `link.exe`, `pwsh`, or Wine. A local `cargo check --target x86_64-pc-windows-msvc` therefore ends in a dependency build such as `ring` requiring `assert.h`; it is a cross-target static attempt, not Windows evidence. The minimum release evidence remains a successful `windows-2022` run whose uploaded archive, SHA-256 sidecar, and evidence JSON identify `github.sha`, source-tree hash, binary hash, and archive hash. Native GUI/IME/print acceptance requires a matching interactive Windows machine or cloud desktop.

## Build and test locally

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
cargo run --release --locked -- --smoke-test
cargo test --locked --bin inkling -- --ignored --exact --nocapture \
  app::workspace_watch::tests::real_watcher_reports_create_write_and_delete
cargo test --release --locked --bin inkling -- --ignored --exact --nocapture \
  editor::blocks::tests::large_document_index_performance
cargo test --locked --release --manifest-path tests/qa/writing-harness/Cargo.toml
python3 scripts/check-full-integration.py --quick --perf
python3 tests/qa/workspace-harness/crash_recovery_verify.py --rounds 3
python3 scripts/release-metadata.py source-manifest
git diff --exit-code -- source-manifest.txt
python3 scripts/generate-third-party-notices.py --root . --check
cargo audit
cargo deny check
python3 scripts/check-full-integration.py --all
```

The [macOS](scripts/bundle-macos.sh), [Linux](scripts/bundle-linux.sh), and [Windows](scripts/bundle-windows.ps1) packaging scripts must run on their native systems and need Python 3.9 or newer for disclosures and provenance. CI pins Python 3.12 with `actions/setup-python`; the macOS QA job separately executes the system Python 3.9 release CLI. `INKLING_PYTHON` selects the interpreter. The Windows packager requires PowerShell 7 (`pwsh`). Every archive carries `BUILD-INFO.txt`, `DISTRIBUTION.txt`, the committed `third_party/` notices and SPDX SBOM, the repository `LICENSE` and `NOTICE`, and `PACKAGE_METADATA.json`, plus a detached `<archive>.sha256`. Notices/SBOM are generated by `scripts/generate-third-party-notices.py` and bound to the source manifest; `scripts/release-metadata.py` supplies BUILD-INFO and DISTRIBUTION. Archives are written by `scripts/deterministic-archive.py`. See the [completion checklist](docs/completion-checklist.md) for the three-platform archive formats and limitations.

For a no-Git source snapshot, regenerate and review the explicit manifest and the committed disclosure inventory before packaging:

```sh
python3 scripts/release-metadata.py --root . source-manifest --output source-manifest.txt
python3 scripts/generate-third-party-notices.py --root . --check
```

```sh
python3 scripts/make-trial-notes.py target/trial-notes
cargo run --release --locked -- --probe-source target/trial-notes/normal-10MiB.md
```

The performance scripts distinguish Source from Live Preview; do not treat synchronous offscreen work as human key-to-screen latency. The product targets apply to named representative probes: 33 ms p95 for the small and 100 KiB Rich samples, 50 ms p95 for ordinary typing in 1 MiB Native Rich, and 80 ms p95 for 10 MiB Source. The 5 MiB Native Rich probe checks the Native surface and byte-exact text and enforces two independent named product targets: an isolated ATX demotion completes in at most 50 ms, and ordinary typing has a p95 of at most 50 ms across at least 40 samples. Its first key is a startup diagnostic, not part of the normal typing budget. The same probe measures 49 cold-isolated and 49 warm leading-blank-newline edits (the first sample is reported separately, leaving 48 in each distribution), including the synchronous edit and draw; every sample must preserve the committed parser root, add no parser run, and take the local rebase path. Both structural distributions have hard p50 ≤30 ms, p95 ≤75 ms, and max ≤120 ms ceilings. `p95 != max` is reported as a distribution diagnostic rather than a hard gate. This fast path applies only when a blank line is inserted or removed immediately before an isolated top-level paragraph; heading, list, table, and fenced-code roots intentionally use the exact parser fallback. The structural edit adds zero full parser runs on the UI thread, and fold, outline, or later Rich use shares at most one coalesced background semantic parse. Standard CI reports each missed named product target as `GAP`; the structural limits and parser counts are hard failures. Its broad Load/Open Rich assertions use deliberately wider regression ceilings so a slow shared runner does not become a random build failure. `--strict-parity` turns reported GAPs into failures for controlled host measurements. Historical results and measurement boundaries are in the [first performance record](docs/native-first-release.md) and the [full native acceptance notes](docs/full-native-implementation.md#历史证据).

## Documentation

- [User guide](docs/user-guide.md)
- [Known limitations](docs/known-limitations.md)
- [Architecture](docs/architecture.md)
- [Testing and evidence](docs/testing.md)
- [Contributing](CONTRIBUTING.md)
- [Security policy](SECURITY.md)
- [Privacy](PRIVACY.md)
- [Changelog](CHANGELOG.md)

## License

Inkling is licensed under the [Apache License 2.0](LICENSE). Copyright attribution is recorded in [NOTICE](NOTICE).

## Feedback

Report bugs or suggest improvements on [GitHub Issues](https://github.com/Jacksonary/inkling/issues) or [Gitee Issues](https://gitee.com/weiguoliu/inkling/issues). For bug reports, include the Inkling version, operating system, and steps to reproduce the issue.

## Buy Me a Beer

If Inkling is useful to you, feel free to buy the author a beer.

<table>
  <tr>
    <td align="center"><img src="docs/images/weixinpay.png" width="240" alt="WeChat Pay donation QR code"><br>WeChat Pay</td>
    <td align="center"><img src="docs/images/alipay.png" width="240" alt="Alipay donation QR code"><br>Alipay</td>
  </tr>
</table>
