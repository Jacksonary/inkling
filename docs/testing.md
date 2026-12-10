# Testing and evidence

Inkling separates automated checks from manual platform acceptance. A passing local command is not evidence for another platform or for real input, screen readers, or printing.

## Layers

| Layer | Command | Proves |
| --- | --- | --- |
| Formatting | `cargo fmt --all --check` | Rust formatting. |
| Lint | full Clippy command in README | Compiler warnings and the `clippy::correctness`, `clippy::suspicious`, `clippy::style`, `clippy::complexity`, and `clippy::perf` groups. |
| Dependency security | `cargo audit` and `cargo deny check` | No known advisory, license, ban, or source violation in the locked graph. |
| Source manifest currency | `python3 scripts/release-metadata.py source-manifest` then `git diff --exit-code -- source-manifest.txt` | The committed explicit source manifest matches the checked-out source set. |
| Rust tests | `cargo test --release --locked` | Release-mode unit/integration tests. |
| Debug UI tests | `cargo test --locked --bin inkling` | GPUI test selectors and offscreen behavior gated by `cfg(test)`, so the module also compiles into the release test profile; `native-build`'s `debug-offscreen` job runs this full suite on macOS, and the tag `native-release` `safety-gates` job runs it on macOS and Linux. Windows runs only the named headless subset. |
| QA scripts | `python3 -m unittest discover -s tests/qa -p 'test_*.py'` | Packaging, release metadata, disclosure, crash recovery, harness plumbing, and workflow gate semantics. |
| Integration harness | `python3 scripts/check-full-integration.py --quick --perf` | Headless editor/table/workspace behavior and named performance probes. |
| Crash recovery | `python3 tests/qa/workspace-harness/crash_recovery_verify.py --rounds 3` | SIGKILL followed by startup recovery to the old or the new snapshot, never a half-written one; at least one round must recover the complete new draft or the run fails. The tag path runs three rounds on macOS and Linux. |
| OS watcher e2e | `cargo test --locked --bin inkling -- --ignored --exact --nocapture app::workspace_watch::tests::real_watcher_reports_create_write_and_delete` | Real create/write/delete filesystem events reach the production watcher. The command must report `test result: ok. 1 passed`; a renamed test or an empty filter fails. |
| Ignored index smoke | `cargo test --release --locked --bin inkling -- --ignored --exact --nocapture editor::blocks::tests::large_document_index_performance` | `BlockIndex` construction over 1 MiB and 5 MiB documents stays within the release-profile smoke ceiling. |
| Writing preferences | `cargo test --locked --release --manifest-path tests/qa/writing-harness/Cargo.toml` | Atomic current-format replacement, corrupt/future-version fallback, oversized/symlinked files, and private permissions; the tag path runs this on macOS. |
| Disclosure | `python3 scripts/generate-third-party-notices.py --root . --check` | Committed notices/SBOM match the source tree. |

Unit tests that sample wall-clock work use the strict 50/100/250 ms budgets only when the test process runs serially with `RUST_TEST_THREADS=1`; `native-build`'s `debug-offscreen` job runs the named timing tests one at a time this way, and the performance harness sets the same variable. The default parallel `cargo test --release` suite scales those one-shot samples; a shared runner can pause a single sample without a code regression. Structural parser and identity assertions stay hard in every profile.

The watcher and index commands use `--exact` and assert the passed-test count.
`cargo test` exits 0 when a filter matches no tests, so checking only the exit
status would let a renamed or moved `#[ignore]`d test stay green forever.

## Shared test scaffolding

- Rust unit tests stay next to the code they exercise. Filesystem tests use real temporary directories; performance tests state their sample, boundary, and whether the number is offscreen harness work or human key-to-screen latency.
- App and offscreen UI tests use `TestAppContext`. `src/app.rs`'s `#[cfg(test)] mod tests` provides `TestShell` (a test app, window handle, and `Inkling` entity, with `new`, `with_bindings`, `diagnostics`, `resized`, `menu_bar`, and setup variants) and `ScopedDataDir` (a temporary `INKLING_DATA_DIR` that holds a process-wide guard and restores the previous value on drop). `src/app/tests/i18n_layout_tests.rs` is a separate test module that reuses both through `use super::*`; add new app-level layout tests there instead of building another shell.
- Python QA tests share `tests/qa/lib/`, imported as `from lib.<module> import ...`. `lib.checker.load_module` loads the hyphenated `scripts/*.py` checkers, `lib.fixtures.compiled_profile_marker` supplies the embedded release-profile marker, and `lib.shell` provides the explicitly named `shell_code_for_silent_failure` / `shell_code_for_structure` scanners plus `starts_shell_comment`. Keep these helpers free of import-time side effects.
- The focused probes under `tests/qa/` do not open a desktop window: `editor-offscreen/` contributes `cfg(test)` selector tests to the root binary, while `editor-harness/`, `rendering-harness/`, `table-harness/`, `workspace-harness/`, and `writing-harness/` run as isolated crates against production sources or temporary copies. `check-full-integration.py` drives the editor, rendering, table, and workspace harnesses; crash recovery and writing preferences have the named CI steps above.

## CI release gates

- Trigger surface: `native-build` runs on every push (including tag pushes,
  because its `push` trigger has no tag filter), pull requests, and
  `workflow_dispatch`. A release tag therefore starts `native-build` and
  `native-release` in parallel. `native-release`'s `validate` job runs for
  matching tag pushes and supported mirror-only dispatches, but `safety-gates`,
  packaging, and publication run only on tag pushes; the dispatch path stops at
  the mirror-repair jobs. `security.yml` runs for pull requests, a weekly
  schedule, and `workflow_dispatch`.
- `security.yml` runs `cargo audit` and `cargo deny check` for pull requests and
  scheduled runs. `native-build` has a push/dispatch `security` job, and
  `native-release` runs the same checks in `validate` for tag pushes.
- `native-build`'s `package` jobs need `security`, `debug-offscreen`, and the
  full `watcher-e2e` matrix. A failed manifest check, crash gate, watcher gate,
  or offscreen harness therefore blocks every platform archive and artifact
  upload.
- `debug-offscreen` has a 90-minute timeout. That job compiles the product
  graph several times on a cold cache (Debug suite, release-profile ignored
  index smoke, release writing-preference harness, and the disposable
  editor/table/workspace harnesses), so the old 60-minute limit could cancel
  the job before packaging started. It runs the Python QA suite, regenerates
  `source-manifest.txt` and fails on drift, runs the Debug test binary, the
  exact ignored watcher test, three crash-recovery rounds, the
  writing-preference harness with a 15-minute step timeout, and
  `check-full-integration.py --quick --perf`. Its exact ignored
  large-document index smoke runs with the release optimizer.
- A separate coverage step runs four pure-Node production property tests
  exactly with `--nocapture`:
  `app::status_bar::tests::status_bar_root_role_and_summary_are_shared_with_the_render`,
  `app::status_bar::tests::status_values_expose_live_numbers_to_assistive_technology`,
  `app::tests::menu_bar_active_descendant_helper_walks_a_synthetic_tree`, and
  `app::tests::menu_bar_top_level_keyboard_focus_claims_active_descendant`.
  The two status-bar tests build the production root/value elements through
  the same `apply_status_root_attrs`/`apply_status_value_attrs` entry points
  the renderer calls and project their AccessKit properties, rather than
  asserting a parallel test-only model; the menu-bar tests exercise the
  production active-descendant helpers and the shared render-input
  derivations. Together they cover the same
  Role/label/value/active-descendant data the renderer publishes without
  needing an AccessKit adapter; all four must actually be
  `ok`, and a missing, renamed, ignored, or failed test exits 1. This is a
  builder-level assertion: it proves the production element builders publish
  the right data, but not that `Render` passes the same `App` state snapshot
  into those builders. Extracting a shared builder so Render and the test
  project the same state is tracked as an app-owner item (R9-CI4); until it
  lands, a green 4/4 is not a wire-level Render assertion. The same step
  also runs the three real-AccessKit-tree tests for an informational record:
  hosted runners expose no adapter, so those tests report
  `skipped: real AccessKit tree unavailable`. The checker attributes each skip
  marker to its own named test and reports `real_tree_percent` (normally 0.0
  on hosted runners) as a warning; real-tree skips, failures, or missing names
  never fail CI. The same step also captures a separate
  `--nocapture rendering::font::` transcript for the font-skip record described
  below. VoiceOver/NVDA/Orca acceptance of a live tree remains manual.
- `native-release`'s `validate` job pins Python 3.12 with
  `actions/setup-python` and installs a separate 3.9 interpreter, then runs the
  QA suite with `INKLING_PYTHON39` bound to that path. The 3.9 subprocess
  coverage runs `release-metadata.py`'s `notices`/`sbom`/`build-info`, imports
  `check-ci-package.py`, and runs `py_compile` plus `--help` for
  `generate-third-party-notices.py`, `write-package-metadata.py`,
  `deterministic-archive.py`, and `prepare-release.py` (whose `--help` also
  imports `release_gitee.py`). `release_gitee.py` has no CLI, so its grammar is
  compiled explicitly. `safety-gates` also runs the full `tests/qa` suite on
  macOS with `INKLING_PYTHON39=/usr/bin/python3`, so a Python 3.10+ syntax
  regression in one of these release/packaging scripts blocks a tag instead of
  only turning the separate `native-build` workflow red.
- `native-build` also runs the exact watcher test on Linux (`inotify`) and
  Windows (`ReadDirectoryChangesW`) native runners in addition to macOS
  FSEvents; any matrix leg failing blocks packaging. The Windows leg then runs
  a headless Debug subset covering the debug-gated status-bar pixel test, two
  menu-bar geometry tests, the debug-gated tab a11y semantics test, and the
  `editor_offscreen` caret/scrollbar `TestAppContext` tests. Those tests open
  no desktop window or display server.
- `native-release`'s `safety-gates` job runs on macOS, Linux, and Windows. It
  runs three crash-recovery rounds (including mid-write kills) on macOS and
  Linux, the exact watcher test on all three runner families, and, on macOS
  and Linux, the full unfiltered Debug suite. Windows still skips that full
  suite, but the job runs the same headless Debug subset as `native-build`
  (debug-gated pixel/geometry/a11y selectors plus `editor_offscreen` caret and
  scrollbar tests) with a 20-minute step timeout. On macOS it also runs the
  pure-Node a11y production-property gate plus the informational real-tree
  record, the release-profile large-document index smoke, the
  writing-preference harness, and `check-full-integration.py --quick --perf`.
  Before the first Cargo step it sets `CARGO_HOME` and `INKLING_QA_CARGO_HOME`
  to the same `$RUNNER_TEMP/cargo-home` directory, so the integration
  harness's offline `cargo metadata` reuses the registry cache warmed by the
  job instead of starting from an empty `target/cargo-home`. Its `package` job
  needs both `validate` and `safety-gates`, so a tag cannot be signed or
  published when these gates fail. The job keeps a 90-minute timeout for the
  same cold-cache compile combination documented for `debug-offscreen`; the
  Linux Debug leg is the additional cost that justifies it.
- The editor performance runner converts product p95 targets to GAP by
  default. The 5 MiB class also has hard regression ceilings (500 ms first key,
  300 ms steady edit p95) in both the Rust harness and the Python runner, so a
  gross regression fails instead of passing as an informational gap. Both
  layers use an inclusive boundary: a value exactly at the ceiling passes. The
  structural-newline 30/75/120 ms p50/p95/max ceilings follow the same rule:
  `rich_perf.rs` asserts `<=` and `check-full-integration.py` fails only on
  `> ceiling`, so an exact-ceiling sample passes in both layers.

## What CI does not prove

- The full unfiltered Debug suite on Windows, or any Windows GUI interaction.
  Windows CI runs only the named headless Debug subset (pixel/geometry/a11y
  selectors plus `editor_offscreen`); the full Debug suite runs on macOS in
  the ordinary `native-build` workflow (`debug-offscreen`) and on both macOS
  and Linux only in the tag `native-release` `safety-gates` job. The Windows
  desktop smoke remains manual.
- Real IME candidate windows, composition, or dead keys.
- The real platform accessibility tree. Hosted runners expose no adapter, so
  the informational real-tree run reports 0/3 and only the pure-Node
  production property tests block CI; those tests do not prove a live tree.
  VoiceOver/NVDA/Orca behavior and a live tree acceptance remain manual.
- macOS CJK PDF font discovery when the runner image ships no CJK face. The
  affected `font.rs` tests print a skip marker and return. The macOS a11y
  record step in `native-build` and `native-release` captures a separate
  `cargo test --locked --bin inkling -- --nocapture rendering::font::`
  transcript and passes it to `scripts/check-a11y-coverage.py --font-log`, so
  each skipped test is named in the job log and step summary and raises an
  `::warning` (`FONT_COVERAGE status=SKIPPED`). That macOS record is
  non-blocking because hosted images are not guaranteed a CJK face. The
  checker always fails on a font test that reports `FAILED` and on a
  transcript with zero matching font tests (`status=NO_TESTS`), and it never
  counts an `#[ignore]`d or missing test as run. `--fail-on-font-skip` turns
  skips/ignored/missing into failures; the Linux `watcher-e2e` and
  `native-release` `safety-gates` legs, which install `fonts-noto-cjk` and
  `fontconfig` and therefore declare a usable CJK face, run the same
  transcript with that flag and block packaging on any skip. Replacing the
  in-source macOS skips with a hard candidate assertion remains a source TODO
  recorded in `tests/qa/README.md`.
- The system print dialog or a physical printer.
- A physical macOS/Windows/Linux desktop, hardware GPU, Wayland, or distribution-specific fonts.
- That a package is signed, notarized, or trusted by the OS.
- Filesystem-watcher behavior on network mounts, very large trees, or under
  desktop load; the e2e test proves one create/write/delete sequence on each
  native runner, not timing or coalescing under every workload.

Those remain manual acceptance items; record the platform, build, graphics backend, and result separately.

## Adding tests

- Put pure logic tests next to the function; use real temporary directories for filesystem behavior.
- For editor/UI behavior, use the offscreen harness under `tests/qa` or the existing `TestAppContext` patterns.
- Add a regression test for every fixed bug; keep assertions meaningful rather than matching implementation details.
- Performance tests must state the sample, measurement boundary, and whether the number is a synchronous harness result or human key-to-screen latency.
