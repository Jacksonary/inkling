# Architecture

Inkling is a native Rust desktop editor built on GPUI. Markdown source is the single source of truth; views and exports are projections of the same bytes.

## Modules

| Module | Responsibility |
| --- | --- |
| `src/main.rs` | Process entry: CLI modes (open, headless HTML/PDF export, smoke test, probe), single-instance handoff, shutdown signals, and application launch. |
| `src/app.rs` + `src/app/*` | Application shell: window lifecycle, tabs, sidebar/search, outline, command palette, settings/preferences, menus, update UI, image import/delete/preview, find and quick-open overlays, persistence, session restore, and workspace switching. Extracted modules include `shell`, `session_restore`, `workspace_switch`, `persistence`, `image_import`, `find_ui`, `quick_open_ui`, `image_ui`, `preferences_ui`, `command_palette_ui`, `tabs_ui`, `outline_ui`, and `document_ui`. |
| `src/actions.rs` | Crate-root `gpui` action definitions (62 actions in the `app` namespace) shared by the shell, menus, command palette, tables, and accessibility. Keeping them at the crate root removes the former `app <-> tables` cycle. |
| `src/instance.rs` | Per-data-directory single-instance lock and private IPC inbox that forwards open paths to the primary process. |
| `src/editor.rs` + `src/editor/*` | Editing core: source model, transactions, selection, undo/redo, IME, layout, hit testing, tables, images, find/replace, accessibility. Extracted modules include `folds`, `rows`, `ime`, `menus`, and `prepaint`. |
| `src/reader.rs` | Virtualized reading view and task rendering. |
| `src/rendering/*` | Shared Markdown parsing and HTML/PDF/print export, syntax highlighting, diagrams, fonts, sanitization. The shared `text_metrics`, `media_geometry`, `image_decode`, and `footnotes` modules define measurements, media sizing, decoding, and footnote numbering used across surfaces. |
| `src/document.rs` | File snapshot, encoding/line-ending preservation, atomic save, conflict detection. |
| `src/durability.rs` | Atomic write primitives (`write_atomic`, `StagedWrite`) and directory-entry fsync shared by document, workspace, instance, update, and settings writers. |
| `src/workspace.rs` | File tree, search, session/recovery state, and file operations. Polling snapshot/diff, recovery rerooting, and cross-display window-clamping helpers are `#[cfg(test)]` only; production uses the filesystem watcher and session restore paths. |
| `src/assets.rs` | Managed `<stem>.assets` directories, image import, link rewriting. |
| `src/tables.rs` + `src/tables/native.rs` | Table parsing and native cell editing. Production code depends on `crate::actions`, not `crate::app`. |
| `src/media.rs` + `src/media_remote.rs` | Image decoding/cache and guarded remote-image fetching. |
| `src/update.rs` + `src/update/install_macos.rs` | Signed update manifest, download verification, macOS installation. |
| `src/platform/*` | Platform-specific filesystem (`fs`), path (`paths`), and font-discovery (`font`) helpers behind one API per target. |
| `src/diagnostics.rs` | Local rotating log and panic hook. |
| `src/i18n.rs` | Inline bilingual copy and system-language detection. |

Current source sizes (`wc -l` at this revision): `src/app.rs` is 33,952 lines with its inline `mod tests` starting at line 13,845, and `src/app/**` adds 27,890 lines; `src/editor.rs` is 25,760 lines with `mod tests` starting at 14,562, and `src/editor/**` adds 30,248 lines. `SourceElement::prepaint` in `src/editor.rs` is now 844 lines (about 2,730 before extraction), with folds, row metrics, IME, menus, and prepaint helpers moved into `src/editor/*`.

Production dependency direction flows `app -> {editor, reader, tables, rendering, media, document, workspace, actions, platform}`. `tables` depends on `actions`; `editor`, `reader`, and `rendering` depend on `actions`, `platform`, and shared `rendering` helpers, not on the UI shell. `rendering`, `document`, `durability`, `workspace`, `media`, `instance`, and `platform` do not import `app`. `app` still owns `tables::TableView`, but the `app <-> tables` cycle is gone: `src/tables/native.rs` imports action types from `crate::actions`; its only remaining `crate::app` reference is `bind_keys` inside a `#[cfg(test)]` module.

## Data flow

1. `Document` loads bytes and preserves BOM/line endings. A tab owns an `Editor` built from the same text.
2. Every edit becomes one source transaction. The source text remains authoritative; Live Preview, Reading, HTML and PDF are projections.
3. Semantic parsing is revision-keyed and runs off the UI thread. Stale results are discarded.
4. Save writes a temporary file, syncs it, renames it atomically, then syncs the parent directory. External changes are detected before replacement.
5. `workspace` stores session/recovery state under the application data directory; recovery copies are versioned and quarantined when damaged.

## Invariants

- Original Markdown bytes are preserved outside edited ranges.
- No compatibility layers, deprecated wrappers, or dual behavior for previous versions.
- Hot editing paths avoid unbounded filesystem or network work on the UI thread. User-initiated file operations may still perform bounded synchronous I/O there: sidebar moves read and rewrite sibling notes, rename the note/assets, and fsync directories inline; folder loading canonicalizes paths inline. Large parsing/export work is dispatched off-thread.
- Paths are confined to the workspace where the operation expects that; symlinks, `..`, and no-clobber rules are enforced.
- User-visible copy is bilingual through `tr!` / `trf!` / `trn!`.
- Remote images are HTTPS-only, public-address-only, bounded, and never executed.

## Known architecture debt

- `SourceElement::prepaint` is still a large (844-line) function that combines layout, hit testing, and painting, although it is down from about 2,730 lines; the `src/editor/prepaint.rs` helpers should absorb more of it.
- `app.rs` and `editor.rs` still carry large `impl` blocks and many fields (33,952 and 25,760 lines respectively); extraction into `src/app/*` and `src/editor/*` is in progress and should continue.
- Native Rich and Reader share the `rendering::text_metrics` and `rendering::media_geometry` estimation models, but still keep separate row models and paint paths.
- State-file writers in `appearance.rs`, `preferences.rs`, and `language.rs` are thin wrappers over `durability`, but each still owns a local `write_atomic` wrapper and sync options.
- Sidebar move/rename still runs bounded `fs::read`/`fs::rename`/directory-fsync work synchronously on the UI thread; moving it to a background task is tracked.

These are tracked in the audit and should be reduced incrementally with tests.
