# Crash recovery acceptance verifier

`crash_recovery_verify.py` checks the user-visible recovery contract without a
window, desktop session, real user data, or native file dialog:

1. A normal Markdown note already exists on disk.
2. A seed child builds one known previous `Recovery` snapshot through the
   production `workspace::StateStore` write path, then exits.
3. A distinct write child publishes a pre-write marker with its own PID and
   calls the same production write path. The parent watches the state
   directory: the atomic implementation creates a temporary file while leaving
   the target untouched, whereas a degraded truncate-in-place implementation
   changes the target itself. Round one waits for the child's completion marker
   and then sends `SIGKILL`, so the complete new snapshot is always decoded.
   Later rounds send `SIGKILL` to that exact PID at the first observable write
   activity (or after the completion marker if the write won the race). No
   cleanup or quit path runs.
4. A second child process performs the production startup read and writes the
   recovered draft bytes to a temporary output file.
5. The verifier requires the target snapshot to decode through the production
   startup path to *either* the seeded previous draft *or* the new dirty draft,
   never a truncated or half-written mixture. At least one round must recover
   the complete new draft byte-for-byte; otherwise the run fails because the
   new-snapshot encode/decode path was never exercised. It also checks the
   original note's bytes, size, mode, inode, and mtime before the crash and
   after restart, confirms the snapshot was not consumed by the startup read,
   and confirms temporary-file crash residue is not touched by startup.

The last round writes a 16 MiB draft, which widens the copy window enough for
the parent to observe write activity reliably. In that round, observing the
target change without ever seeing an atomic temporary file fails the round even
if the new bytes happen to be complete, so a truncate-in-place regression
cannot pass by finishing quickly. The current atomic write leaves the previous
snapshot intact until the atomic rename.

The driver repeats this for three deterministic drafts by default: small prose,
Unicode/mixed-line-ending text, and the 16 MiB draft. Every round uses a
fresh state directory below a kernel temporary directory. Child environments
point `HOME`, `XDG_DATA_HOME`, `INKLING_DATA_DIR`, and `TMPDIR` at that round.
`RUSTUP_HOME` and `CARGO_HOME` are not isolated: an explicit caller value is
preserved, and otherwise they fall back to the original `HOME`'s `.rustup` and
`.cargo` directories when those exist. GitHub Linux runners export neither
variable, so without that fallback overriding `HOME` would hide the installed
toolchain and `cargo build` would fail with "could not choose a version of
cargo to run".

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
production snapshot format, the atomic-write window in rounds after the first
(the kill lands while the snapshot write is in progress), a guaranteed
complete-new-snapshot decode in round one, target integrity (previous or new
snapshot, never a partial write), and the production startup read.

Failure artifacts are retained automatically. Successful runs delete their
temporary tree unless `--keep` is passed. A round that fails before the kill
point still reaps the child by the PID returned from `Popen`; no name-based or
process-group kill is used.
