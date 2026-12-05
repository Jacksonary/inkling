# Writing preference harness

Runs the production `src/app/preferences.rs` against temporary application
state. It covers simulated restart, atomic current-format replacement,
corrupt-current-file fallback, refusal to read older or overwrite newer
versions, discarding unknown current fields on the next write, oversized and
symlinked files, and private permissions on Unix. No document, workspace,
recovery file, or real printer is touched.

```sh
CARGO_TARGET_DIR=/private/tmp/inkling-writing-harness-target \
  cargo test --locked --manifest-path tests/qa/writing-harness/Cargo.toml --release
```
