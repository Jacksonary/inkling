# Changelog

## 0.0.1-alpha.8

- Discover GitHub releases through the `releases.atom` feed instead of the
  unauthenticated API, so update checks no longer fail when the 60-request
  hourly API budget is exhausted.
- Allow in-app installation for ad-hoc-signed macOS builds while still
  requiring the signed update manifest, archive SHA-256, bundle identity, and
  a strict code-signature check; Developer ID builds keep the stricter
  notarized path.
- Make the settings and shortcut panels scroll with a visible scrollbar when
  their content exceeds the window.

## 0.0.1-alpha.7

- Fix Linux-only Clippy diagnostics so the release package job's strict lint
  gate passes: unused imports/bindings in the Linux launcher module, the
  shutdown-signal function cast, a macOS-only test helper's cfg, and a
  `&PathBuf` test parameter.

## 0.0.1-alpha.6

- Update `serde`, `serde_core`, and `serde_derive` to 1.0.230; the 1.0.229
  releases were yanked upstream and blocked lock resolution in disposable QA
  harnesses.
- Retry disposable harness lock seeding online when the offline registry index
  cannot resolve the reviewed root pins, for table, workspace, and editor
  harnesses.
- Refresh the committed table/workspace harness locks to the root resolution.

## 0.0.1-alpha.5

- Seed disposable QA harness locks with `cargo metadata` instead of
  `cargo generate-lockfile`, so a crate already pinned in the reviewed root
  lock stays valid after it is yanked upstream.
- Derive the settings-panel width assertion from the platform header height,
  fixing the Linux Debug suite's 456px vs 460px failure.

## 0.0.1-alpha.4

- Fix the crash-recovery harness on Linux CI runners by preserving the host
  `RUSTUP_HOME`/`CARGO_HOME` when the harness isolates `HOME`; the alpha.3
  release run failed before packaging because rustup could not select a
  toolchain.

## 0.0.1-alpha.3

### License and disclosures

- Declare the root project as Apache-2.0 with the official `LICENSE` text and a `NOTICE`.
- Regenerate third-party notices/SBOM with the declared root license and ship `LICENSE`/`NOTICE` in every archive.
- Replace the hand-edited canonical Apache-2.0 text with the official SPDX text; replace MIT/Zlib canonical copies with official bytes.
- Anchor archived notices/SBOM to the committed `third_party/` files and validate the root license text and SBOM license fields.
- Remove the checker's dependency on Cargo during archive verification.

### Reliability

- Autosave and recovery snapshots now have a maximum wait in addition to debounce, so continuous typing cannot postpone writes forever.
- Renaming or moving a Markdown note migrates its managed `<stem>.assets` directory and rewrites relative links, including open dirty tabs.
- Preserve the existing external-change, atomic-write, and crash-recovery behavior.
- Session restore v4 now restores windowed/maximized geometry together with each tab's mode, selection, Source/Rich and Reading viewports, heading folds and bookmarks. A content SHA-256 guard discards stale view state after external edits, and retired v3 files are backed up before a fresh v4 snapshot is written.
- Add local diagnostics: rotating log, panic hook, and startup error logging.
- Sidebar cross-file search now supports include/exclude globs plus `Aa`/whole-word toggles, with match counts per line.
- Add literal Replace All across workspace files. A non-writing plan validates every file, shows file/match/skip counts and an irreversible warning, then writes one file per transaction with SHA-256 change detection, compare-and-swap saves, dirty/saving/external/table-panel tab exclusion, and clean-tab refresh. Incomplete plans are refused, and match ranges are capped so large single-character queries stay bounded; regex remains a known limitation.

### Editor

- Add a bottom status bar with 1-based caret line/grapheme column, selection size, Unicode-whitespace word and character counts, encoding and line endings. Caret and selection projections are cached, large selections and documents over 256 KiB defer counts with bounded source copies, and Focus Mode hides the bar.
- Fix MoveLinesUp/Down caret tracking and make row/column selection consistent.
- Closing a background tab no longer switches the active tab.
- Documents with a single line over 16 KiB fall back to Source instead of silently truncating Native Rich.
- Add a case-insensitive/whole-word find engine (UI controls still pending).
- Publish editor text value/selection and basic AccessKit actions.
- Add a workspace snapshot/diff backend for future file-watching.
- Cmd/Ctrl+Alt+T now dispatches the same Insert Table command as the menu: one data row and two columns, followed by an outline refresh.

### Rendering and export

- PDF export now falls back across system CJK fonts and reports actionable errors when a document CJK glyph is still unavailable.
- Improve CJK punctuation, halfwidth katakana, callout label, and math fallback coverage.
- Fix canonical license attribution for copied third-party code.

### Platform and window

- Windows and Linux now show an in-window application menu bar built from the same menu tree as the native macOS menu. It supports mouse, F10, arrow keys, Home/End, Enter/Space, Escape, and Tab; narrow windows move App/Format/Insert into a “More” overflow menu.
- Menus whose rows are all unavailable (for example Format without a document) are muted and cannot be opened.

### Removed

- Remove session v1/v2 migration; only the current session format is read, and older files are preserved.
- Remove the `find_ranges` compatibility wrapper and the `rename_entry_with_notice` dual path.
- Remove the unreachable Zorite rich-editing backend, its vendored crate, comparison tests, and `--table-bench`. Portions still used by the Native editor are now first-party modules with MIT attribution.
- Remove legacy compatibility paths; Inkling is a new application and does not carry backward-compatible code paths.

## 0.0.1-alpha.2

Initial public alpha:

- Local Markdown and plain-text editing with Live Preview, Source, Reading and Focus modes.
- Tabs, workspace tree, Quick Open, in-document find/replace, workspace search, outline and bookmarks.
- Tables, tasks, images, math, Mermaid, Markmap, and basic PlantUML offline.
- Autosave, recovery copies, external-change detection, HTML/PDF export and printing.
- Chinese/English interface.
