# Inkling QA probes

These probes exercise the production code with temporary fixtures and isolated
application data.

- `editor-offscreen/` runs in the root Debug test binary and the existing
  macOS `debug-offscreen` job. The caret tests cover blank-area click placement,
  focus, and blink timing across Source and Native Rich, plus Zorite's host
  click fallback. The scrollbar tests cover source and selection preservation,
  typing after a track click, the pointer hot zone, and Zorite scroll direction.
  The shortcut tests check formatting keys in all three editing surfaces and
  click the Zorite text color swatch in its selection menu.
- `editor-harness/` is assembled from the production editor sources and exercises
  GPUI Source and Native Rich. It prints parseable `PERF ...` lines for a short
  note, dense mixed content, typical prose, and a 1 MiB Native sample. The probes verify exact text,
  selection, cross-surface undo, and their applicable p95 budgets.
- `rendering-harness/` includes the production syntax lexer directly and checks
  that Rust fenced code yields semantic classes with bounded source spans. That
  is labelled as a lexer probe; the runner separately inspects the exported
  HTML code block and the PDF content-stream colors so a CSS class or lexer
  symbol cannot stand in for delivered highlighting.
- `table-harness/` is copied to a temporary directory. The runner generates a
  pure `tables.rs` from the production source with the GPUI `native` module
  removed, so table patches can be checked without a window or app state.
- `workspace-harness/` copies the production `workspace.rs` into a disposable
  crate and requires its runtime filesystem tests to pass. Those tests create
  real temporary trees for scan/search, no-clobber create/move, session and
  preferences persistence, and multi-document recovery. Application deletion
  uses the operating system trash and is outside this harness.
- The default CLI probe exports all 16 manifest Mermaid families in isolated
  folders. Each HTML result must contain one embedded native SVG and each PDF
  result must contain one structured RGB raster image derived from the PNG
  renderer; raw `render-fallback` output fails the check.

## Behavior checked in CI

These checks replace source text matches in `check-full-integration.py` where
the corresponding behavior can be exercised. The table below is the intended
behavior map across the focused harnesses and root Rust suite.

| Behavior | Regression coverage |
| --- | --- |
| Export HTML and PDF, preserve existing output, reject `.txt` | `verify_exports` in `scripts/check-ci-package.py` runs the unpacked binary for both formats. `cli_export_checks` in this QA runner also checks the local release CLI. |
| Print preview produces a PDF | `rendering::print_tests::print_artifact_has_safe_name_private_permissions_and_real_pdf` and `failed_viewer_handoff_removes_the_private_artifact` exercise the PDF and mock the viewer. `app::tests::plain_text_export_and_print_show_the_same_explanation` covers the plain text guard in the app. The native dialogs are outside these checks. |
| Reject a stale table patch and preserve other source | `app::tests::stale_table_patch_is_rejected_without_mutating_source` and `successive_and_closing_table_patches_preserve_unrelated_source`. |
| A large document enters Native Rich | `editor_offscreen::editor_click_blink::native_rich_blank_click_focuses_and_seats_the_end` loads a long note and asserts the selected surface. `editor::tests::live_rich_growth_switches_backend_without_losing_text_caret_or_history` checks the transition while editing. |
| Undo and redo use shared history across editor surfaces | `editor::tests::zorite_shortcut_uses_the_same_history_as_source_and_menu`, `live_rich_growth_switches_backend_without_losing_text_caret_or_history`, and `pasted_attached_crossline_formula_preserves_source_undo_and_caret`. |

The Rich selection fallback still has a static check pending a test that
exercises a formatting command against the recovered source selection.

## GitHub Actions coverage

The required `native-build` workflow has three distinct evidence layers:

| Job / step | Runs | Proves | Does not prove |
| --- | --- | --- | --- |
| `debug-offscreen-macos` / Python QA | `python3 -m unittest discover -s tests/qa -p 'test_*.py'` | QA script parsing, package-checker units, harness identity, and exact workflow wiring. | Application behavior. |
| `debug-offscreen-macos` / Debug binary | `cargo test --locked --bin inkling` | Root Debug assertions and GPUI test selectors, including caret, scrollbar, shortcuts, and offscreen layouts. | Release optimization or packaging. |
| `debug-offscreen-macos` / disposable harnesses | `python3 scripts/check-full-integration.py --quick --perf` | Pure tables, lexer, workspace files, 121-row and 50,001-row Native tables, task clicks, editor mode/selection/undo paths, 10 MiB Source, 1 MiB Native Rich, and named p95 metrics, without a GUI or product release binary. | A visible window, package, IME, screen reader, printing, or target-hardware frame timing. |
| Linux package job / quality | `cargo fmt --all --check`; scoped Clippy policy below | Formatting, Rust compiler warnings, and Clippy correctness/suspicious findings are hard failures on Linux. Default Clippy style/complexity/perf findings are visible warning reports. | macOS/Windows-specific lint diagnostics; those platforms are still release-tested and packaged. |
| Three package jobs / release | Locked release tests, one release binary build, native package, archive checks, and unpacked HTML/PDF exports. | The same three archive formats and headless export path as before. | GUI interaction unless the Linux Xvfb smoke or opt-in desktop smoke is relevant. |

The Linux package runs this exact scoped Clippy policy:

```sh
cargo clippy --locked --all-targets --all-features -- \
  -D warnings \
  -D clippy::correctness \
  -D clippy::suspicious \
  --force-warn clippy::style \
  --force-warn clippy::complexity \
  --force-warn clippy::perf
```

`-D warnings` applies to Rust compiler warnings and also promotes Clippy
warnings. `clippy::correctness` and `clippy::suspicious` are explicitly denied.
The baseline `clippy::single_range_in_vec_init` finding in the editor tests is
fixed, so suspicious findings no longer need a named exception. `--force-warn`
also keeps the default `style`, `complexity`, and `perf`
groups visible without failing the command. This is lint-level reporting rather
than a shell command whose failure is discarded.

The Linux package also runs its default Xvfb window smoke. macOS and Windows
desktop smoke remain manual `desktop_smoke` diagnostics. No editor harness is
wrapped in Xvfb, because it uses `TestAppContext` and does not open a desktop
window.

The editor harness prints `PERF` and `NATIVE_TABLE_LARGE` lines. Standard CI
records the p95 values and makes only broad regressions fail. The product
targets (33 ms for small/100 KiB Rich, 50 ms for 1 MiB Rich, and 80 ms for
10 MiB Source) are converted to hard parity failures only with
`--strict-parity`. Use that mode for a controlled host comparison; hosted
runner timings are comparable within one run, not portable performance claims.

Run the migrated caret and scrollbar tests without opening a desktop window:

```sh
cargo test --locked --bin inkling editor_offscreen::
```

## Running the release QA probes

Run everything from the repository root:

```sh
python3 scripts/check-full-integration.py --all
```

Run just the non-GUI harness layer used by CI:

```sh
python3 scripts/check-full-integration.py --quick --perf
```

The parity audit parses `Cargo.toml` with `tomllib`, so Mermaid and image
features work whether they are written on one line or as multiline arrays.
Native HTML/PDF export is still required to prove those features reach output;
an absent per-family export probe remains an explicit unverified gap. `GAP 0`
means no gaps in this current-platform, executed-probe scope; it is not a claim
that Windows, Linux, hardware dialogs, input methods, or screen readers passed.

Focused QA checks that do not build the application:

```sh
python3 -m py_compile scripts/check-full-integration.py
python3 -m unittest discover -s tests/qa -p 'test_*.py'
```

The runner builds into the shared `target/` directory, writes HTML/PDF and
synthetic fixtures only under a kernel temporary directory, and rewrites
`target/parity/qa-findings.md` with the latest evidence. It does not require the
old `target/full` scratch crates.
