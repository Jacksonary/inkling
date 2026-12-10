# Inkling QA probes

These probes exercise the production code with temporary fixtures and isolated
application data.

- `editor-offscreen/` is gated by `cfg(test)`, so it runs in both the Debug and
  release test binaries and in the root test suite. The macOS `debug-offscreen`
  job runs it unfiltered in the Debug profile. The caret tests cover blank-area
  click placement, focus, and blink timing across Source and Native Rich. The
  scrollbar tests cover source and selection preservation, typing after a track
  click, and the pointer hot zone. The shortcut tests check formatting keys in
  Source and Native Rich.
- `editor-harness/` is assembled from the production editor sources and exercises
  GPUI Source and Native Rich. It prints parseable `PERF ...` lines for a short
  note, dense mixed content, typical prose, a 1 MiB Native sample, and a 5 MiB
  Native sample with first-key, steady-state, and structural-edit ceilings. The
  probes verify exact text, selection, cross-surface undo, and their applicable
  p95 budgets.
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
| A large document enters Native Rich | `editor_offscreen::editor_click_blink::native_rich_blank_click_focuses_and_seats_the_end` loads a long note and asserts the selected surface. |
| Undo and redo use shared history across editor surfaces | `app::tests::production_native_rich_inline_and_panel_table_edits_share_undo` and `editor::tests::pasted_attached_crossline_formula_preserves_source_undo_and_caret`. |

## GitHub Actions coverage

The required `native-build` workflow has these blocking evidence layers. The
`package` jobs need `security`, `debug-offscreen`, and every `watcher-e2e`
matrix leg, so each layer below can block archive generation.

| Job / step | Runs | Proves | Does not prove |
| --- | --- | --- | --- |
| `security` / dependency audit | `cargo audit`; `cargo deny check` | No known advisory, license, ban, or source violation in the locked graph. | Runtime behavior. |
| `debug-offscreen-macos` / Python QA | `python3 -m unittest discover -s tests/qa -p 'test_*.py'` | QA script parsing, package-checker units, harness identity, and exact workflow wiring. | Application behavior. |
| `debug-offscreen-macos` / Debug binary | `cargo test --locked --bin inkling`; a separate step runs four pure-Node production-property tests with `--exact --nocapture` plus `scripts/check-a11y-coverage.py`, then the three real-tree tests and a `--nocapture rendering::font::` transcript for informational records | Root Debug assertions and `cfg(test)` GPUI selectors, including caret, scrollbar, shortcuts, and offscreen layouts. The checker requires the four shared status/menu property tests to pass; missing, renamed, ignored, or failed ones exit 1. Those four project the production builders, not the `Render` call site, so 4/4 does not prove Render passes the same state (R9-CI4). The real-tree run reports `real_tree_percent` (normally 0.0 without an adapter) as a warning only; a 0/3, skipped, missing, renamed, or failed real-tree result never exits 1. A `FAILED` font test or a transcript with zero matching font tests exits 1; `#[ignore]`d/missing tests are never counted as run. macOS font skips are named with `FONT_COVERAGE status=SKIPPED` and warn; the Linux `watcher-e2e`/`safety-gates` legs fail on any skip (`--fail-on-font-skip`). | Release optimization or packaging; real platform accessibility tree in CI; the Render-to-builder wiring; macOS CJK font discovery when the host has no CJK face. |
| `debug-offscreen-macos` / data safety | `crash_recovery_verify.py --rounds 3`; writing-preference harness; exact ignored large-document smoke with the release optimizer | Atomic snapshot recovery, writing-preference persistence, and `BlockIndex` performance on 1/5 MiB documents. | A visible window or human input latency. |
| `debug-offscreen-macos` / disposable harnesses | `python3 scripts/check-full-integration.py --quick --perf` | Pure tables, lexer, workspace files, 121-row and 50,001-row Native tables, task clicks, editor mode/selection/undo paths, 10 MiB Source, 1 MiB Native Rich, and named p95 metrics, without a GUI or product release binary. | A visible window, package, IME, screen reader, printing, or target-hardware frame timing. |
| `watcher-e2e` / Linux and Windows | The exact ignored OS watcher test on `ubuntu-22.04` and `windows-2022`; the Windows leg also runs a headless Debug subset | Real `inotify` and `ReadDirectoryChangesW` events reach the production watcher. The Windows subset covers the debug-gated status-bar pixel test, menu-bar geometry tests, tab a11y semantics, and `editor_offscreen` caret/scrollbar paths without opening a desktop window. | Network filesystems or timing under desktop load; the full Windows Debug suite and GUI interaction. |
| Linux package job / quality | `cargo fmt --all --check`; full Clippy policy below | Formatting, Rust compiler warnings, and all Clippy correctness/suspicious/style/complexity/perf findings are hard failures on Linux. | macOS/Windows-specific lint diagnostics; those platforms are still release-tested and packaged. |
| Three package jobs / release | Locked release tests, one release binary build, native package, archive checks, and unpacked HTML/PDF exports. | The same three archive formats and headless export path as before. | GUI interaction unless the Linux Xvfb smoke or opt-in desktop smoke is relevant. |

The protected tag workflow repeats the critical checks in `native-release`:
`safety-gates` runs three crash-recovery rounds on macOS and Linux, the exact
watcher test on macOS, Linux, and Windows, and, on macOS and Linux, the full
unfiltered Debug suite. Windows skips the full suite but runs the same
headless Debug subset as `native-build` (debug-gated pixel/geometry/a11y
selectors plus `editor_offscreen` caret and scrollbar tests) with a 20-minute
step timeout. On macOS it also runs the pure-Node a11y
production-property gate (four required shared status/menu tests:
`app::status_bar::tests::status_bar_root_role_and_summary_are_shared_with_the_render`,
`app::status_bar::tests::status_values_expose_live_numbers_to_assistive_technology`,
`app::tests::menu_bar_active_descendant_helper_walks_a_synthetic_tree`, and
`app::tests::menu_bar_top_level_keyboard_focus_claims_active_descendant`) plus the
informational real-tree record (`real_tree_percent`, normally 0.0 without an
adapter), the release-profile large-document smoke, the
writing-preference harness, and `check-full-integration.py --quick --perf`.
Before any Cargo step it sets `CARGO_HOME` and `INKLING_QA_CARGO_HOME` to
`$RUNNER_TEMP/cargo-home`, so the integration harness's offline metadata reuses
the warmed registry instead of an empty `target/cargo-home`. Tag packaging
depends on `validate` and `safety-gates`, so these failures block signing and
publication rather than only turning `native-build` red.

Open source TODO (cannot be fixed in `tests/qa` alone): several
`src/rendering/font.rs` macOS CJK tests print a skip marker and return when the
runner image has no CJK font installed. They should hard-assert that the
candidate list is non-empty on macOS or move into an observable gate. Until
then, the a11y record step in both `native-build` and `native-release` also
captures a separate
`cargo test --locked --bin inkling -- --nocapture rendering::font::` transcript
and passes it to `scripts/check-a11y-coverage.py --font-log`. That checker
names every skipped test in the job log and step summary and emits an
`::warning` (`FONT_COVERAGE status=SKIPPED`). The macOS record is deliberately
non-blocking because hosted images are not guaranteed a CJK face. On the Linux
`watcher-e2e` and `native-release` `safety-gates` legs, where `fonts-noto-cjk`
and `fontconfig` are installed, the same transcript is run
with `--fail-on-font-skip --font-platform linux`, so a skip or missing test
blocks packaging. The checker always fails a `FAILED` font test and a
transcript with zero matching tests, and never counts an `#[ignore]`d test as
run.

The Linux package runs this exact full Clippy policy:

```sh
cargo clippy --locked --all-targets --all-features -- \
  -D warnings \
  -D clippy::correctness \
  -D clippy::suspicious \
  -D clippy::style \
  -D clippy::complexity \
  -D clippy::perf
```

`-D warnings` applies to Rust compiler warnings and also promotes Clippy
warnings. `clippy::correctness`, `clippy::suspicious`, `clippy::style`,
`clippy::complexity`, and `clippy::perf` are all explicitly denied. The
baseline `clippy::single_range_in_vec_init` finding in the editor tests is
fixed, so suspicious findings no longer need a named exception. Every Clippy
group is a hard failure rather than a visible warning report. This is a real
lint gate, not a shell command whose failure is discarded.

The Linux package also runs its default Xvfb window smoke. macOS and Windows
desktop smoke remain manual `desktop_smoke` diagnostics. No editor harness is
wrapped in Xvfb, because it uses `TestAppContext` and does not open a desktop
window.

The editor harness prints `PERF` and `NATIVE_TABLE_LARGE` lines. Standard CI
records the p95 values and makes only broad regressions fail. The product
targets (33 ms for small/100 KiB Rich, 50 ms for 1 MiB Rich, 50 ms first key
and steady p95 for 5 MiB Rich, and 80 ms for 10 MiB Source) are converted to
hard parity failures only with `--strict-parity`. The 5 MiB class additionally
has hard but deliberately wide regression ceilings (500 ms first key, 300 ms
steady p95) in both the Rust harness and the Python runner, so a gross
regression fails even without `--strict-parity`. Use that mode for a controlled
host comparison; hosted runner timings are comparable within one run, not
portable performance claims.

The protected tag workflow also runs the full `tests/qa` suite on macOS with
`INKLING_PYTHON39=/usr/bin/python3`, so the oldest supported release-script
interpreter is exercised before signing. `native-release`'s `validate` job pins
Python 3.12 and installs a 3.9 interpreter for the same regression.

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
