# Crash recovery acceptance verifier

`crash_recovery_verify.py` checks the user-visible recovery contract without a
window, desktop session, real user data, or native file dialog:

1. A normal Markdown note already exists on disk.
2. A distinct child process builds one dirty-draft `Recovery` snapshot through
   the production `workspace::StateStore` write path.
3. The child reports its own PID after the atomic write completes, and the
   parent sends `SIGKILL` to that exact PID. No cleanup or quit path runs.
4. A second child process performs the production startup read and writes the
   recovered draft bytes to a temporary output file.
5. The verifier requires byte-for-byte equality between the dirty draft and the
   recovered bytes. It also checks the original note's bytes, size, mode, inode,
   and mtime before the crash and after restart, and confirms the snapshot was
   not consumed by the startup read.

The driver repeats this for three deterministic drafts by default: small prose,
Unicode/mixed-line-ending text, and a roughly 200 KB draft. Every round uses a
fresh state directory below a kernel temporary directory. Child environments
point `HOME`, `XDG_DATA_HOME`, `INKLING_DATA_DIR`, and `TMPDIR` at that round.

## Run the portable gate

From the repository root:

```sh
python3 tests/qa/workspace-harness/crash_recovery_verify.py --rounds 3
```

This supports macOS and Linux, needs Rust 1.100's locked dependencies, and uses
`SIGKILL`, so it intentionally does not claim Windows coverage. It requires no
unlocked display and no input from the lock screen.

The script copies the production `workspace.rs`, its submodules, `document.rs`,
`durability.rs`, and `i18n.rs` into a disposable crate. It always sets
`CARGO_TARGET_DIR` below that disposable directory; it never builds in the
repository's `target/`.

## Add the existing offscreen Force Save As proof

```sh
python3 tests/qa/workspace-harness/crash_recovery_verify.py \
  --rounds 3 --with-app-save-as
```

The optional flag also runs the existing GPUI `TestAppContext` test
`app::tests::recovery_save_as_preserves_original_bom_and_line_endings`. That test
restores a draft, checks that it requires Force Save As, saves a copy with the
original BOM and CRLF style, and verifies the original disk note is unchanged.
It builds the desktop test binary in another temporary target directory.

## What is not in this harness

The crash verifier does not synthesize native keyboard or mouse input, drive a
native Save As dialog, or run a visible application window. Linux Xvfb is
therefore not wrapped around it: the GUI path would still depend on a desktop
file picker and window state, which makes exact byte assertions nondeterministic.
The offscreen app test covers the Force Save As decision and copy behavior
deterministically. The portable crash/restart gate covers the process boundary,
production snapshot format, atomic write, and production startup read.

Failure artifacts are retained automatically. Successful runs delete their
temporary tree unless `--keep` is passed. A round that fails before the kill
point still reaps the child by the PID returned from `Popen`; no name-based or
process-group kill is used.
