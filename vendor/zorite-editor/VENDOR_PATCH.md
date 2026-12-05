# Vendored zorite-editor 0.11.7 patch

Upstream: [`zorite-editor` 0.11.7](https://crates.io/crates/zorite-editor/0.11.7),
MIT. The published crate records Git commit `047535fbdda491acf6fd0ce26944d09cc9553bb0`
in `.cargo_vcs_info.json`. The `zorite-editor-0.11.7.crate` SHA-256 is
`c9c5e09e34c327325cd092ba40b354587fe3fa049e30358e91237eec484cf76d`.
See `LICENSE` for the unchanged upstream license text.

Local changes:

- `src/code_fence.rs` recognizes a newly typed backtick or tilde opener,
  masks only that source line for derived Markdown scans, and builds the
  Return edit (opener, empty body, matching closer).
- `src/lib.rs` activates draft state only for direct single-character typing
  in Rich mode. Loaded fences, paste, and IME composition keep their existing
  semantics. Draft state participates in the editor's snapshots. A one-shot
  pre-commit memory also restores it when the host's shared undo writes the
  exact prior source back through `set_text`.
- `src/element.rs` renders the draft line as full plain source and excludes it
  from code-card layout, syntax-highlight grouping, and heading fold scans.
- `src/markdown_syntax.rs` recognizes paired inline HTML `<sub>` and `<sup>`
  tags in Rich display, hides the tags, and substitutes portable Unicode script
  glyphs for common letters, digits, and signs while retaining the exact
  display→source byte map. Caret-in-construct and selected lines reveal the
  original Markdown bytes; code spans keep tag-like text literal, and escaped
  or unmatched tags stay raw. `src/element.rs` applies the
  document's explicit `render_html: false` front-matter opt-out to this path.

- `src/list_marker.rs` shares disc, ring, and square geometry with the host.
  Rich list rows use parsed nesting to paint the matching marker.

- `src/prose.rs` shares heading scale and prose spacing with Inkling's
  Reader. `src/element.rs` uses the same leading when measuring, painting,
  and locating Rich rows, preserving editable source blank lines. It also
  provides shared task-marker, content-inset, and table geometry metrics for
  Native Rich and the Reader.

- `src/element.rs` and `src/lib.rs` remove the six-dot gutter handle and block
  reordering by mouse drag. Block-aware keyboard moves and duplication remain.

- `src/markdown_syntax.rs` reveals `~` and `~~` pairs under the caret or in
  the selection and hides their stroke until editing moves away.
  `src/lib.rs` allows normal character deletion for these visible delimiters.

- `src/lib.rs` and `src/element.rs` check document-level code rows before
  matching inline links, so code can be clicked and selected as literal text.

- `src/lib.rs` removes the underline and highlight editing commands, bindings,
  and selection menu controls. Existing markup rendering and text coloring
  stay available.

Only the crate manifest, license, patch note, and library sources are vendored.
The root `Cargo.lock` governs the app's path dependency.

To review the patch before a refresh, verify the checksum above, extract the
published crate into a temporary directory, and compare its sources and manifest:

```sh
upstream=$(mktemp -d)
tar -xzf /path/to/zorite-editor-0.11.7.crate -C "$upstream"
diff -ru "$upstream/zorite-editor-0.11.7/src" vendor/zorite-editor/src
diff -u "$upstream/zorite-editor-0.11.7/Cargo.toml" vendor/zorite-editor/Cargo.toml
```

Review the changes above against the new release, carry over the patches still
needed, update the baseline and root lockfile, and run the root tests.
