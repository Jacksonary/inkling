#!/usr/bin/env python3
"""Repeatable crash-recovery verification for Inkling's production StateStore.

Each round seeds a known previous snapshot, then runs a distinct child process
that writes a dirty draft through the production `StateStore`. The child
publishes a pre-write marker and a completion marker; the parent watches the
state directory. Round one waits for completion and then SIGKILLs that exact
child, so the complete new snapshot's encoding and decoding are always
exercised. Later rounds SIGKILL at the first observable write activity, so the
signal lands inside the atomic-write window. Another child then reads the
snapshot through the production startup path.

After the kill the target snapshot must decode to either the previous draft or
the new draft. A truncated or half-written target (what an in-place truncate
write would leave behind) fails the round. At least one round must recover the
complete new draft; otherwise the new-snapshot encoding, decoding, and
byte-fidelity path was never exercised and the whole run fails. The original
note metadata and bytes must stay unchanged.

The core gate needs only a Rust toolchain on POSIX macOS/Linux. It does not
open a window, use a desktop session, read real Inkling state, or accept input
from the lock screen. `--with-app-save-as` additionally runs the existing
offscreen GPUI test for recovered drafts and Force Save As.

No Cargo command uses the repository's shared `target/`; every build receives
a temporary `CARGO_TARGET_DIR`. The child processes are killed by their own
PIDs, never by name or process group.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import platform
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]
PRODUCTION_FILES = (
    "src/workspace.rs",
    "src/workspace/recycle.rs",
    "src/assets.rs",
    "src/document.rs",
    "src/durability.rs",
    "src/i18n.rs",
    "src/platform/mod.rs",
    "src/platform/fs.rs",
    "src/platform/paths.rs",
    "src/platform/font.rs",
)
RECOVERY_FILE = "recovery.recover"
DRAFT_FIXTURE_NONCE = "inkling-crash-recovery-v1"
# The largest round writes this much text. The size keeps the copy window wide
# enough for the parent to observe write activity and land SIGKILL inside it;
# it stays below the production 64 MiB recovery limit.
WRITE_WINDOW_DRAFT_BYTES = 16 * 1024 * 1024
# A write this large leaves the atomic temporary file visible long enough that
# changing the target without ever creating one proves a truncate-in-place
# implementation, even if that write managed to run to completion before the
# kill.
ATOMIC_WITNESS_MIN_DRAFT_BYTES = 1 * 1024 * 1024
# An atomic rename can change the target between two polls, and the child only
# publishes its completion marker afterwards. Before treating that observation
# as a truncate-in-place regression, keep re-checking the completion marker
# while the target is stable; a rename changes the target once, whereas an
# in-place write keeps changing it. Only a target that has remained stable for
# this whole window with no completion marker counts as a failure.
IN_PLACE_CONFIRMATION_POLLS = 12
IN_PLACE_CONFIRMATION_SECONDS = 1.0
# Fallback for callers that cannot supply the seeded target's inode: a
# truncate-and-write produces at most two observable target states, so one or
# two identity changes are not conclusive. Only a target rewritten repeatedly
# changes three times. When the inode is available a same-inode size change is
# already deterministic evidence, so this count is not consulted.
IN_PLACE_CONFIRMATION_CHANGES = 3
POLL_INTERVAL_SECONDS = 0.0005
DISK_NOTE = (
    b"\xef\xbb\xbf# Ordinary note\r\n"
    b"\r\n"
    b"This note is already on disk and must not change.\r\n"
    b"Keep the original bytes, including this final line.\r\n"
)


class VerificationError(RuntimeError):
    pass


def run(
    args: list[str],
    *,
    cwd: Path,
    env: dict[str, str],
    timeout: float,
    label: str,
) -> subprocess.CompletedProcess[str]:
    proc = subprocess.run(
        args,
        cwd=cwd,
        env=env,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        timeout=timeout,
    )
    if proc.returncode != 0:
        tail = "\n".join(proc.stdout.strip().splitlines()[-30:])
        raise VerificationError(f"{label} failed with exit {proc.returncode}:\n{tail}")
    return proc


def isolated_env(root: Path) -> dict[str, str]:
    env = os.environ.copy()
    # Overriding HOME below must not also hide the Rust toolchain: rustup
    # locates its toolchains through RUSTUP_HOME (defaulting to $HOME/.rustup)
    # and offline builds read the crate cache under CARGO_HOME. A GitHub Linux
    # runner sets neither variable explicitly, so without this fallback the
    # child would look for toolchains under the disposable HOME and `cargo`
    # would fail with "could not choose a version of cargo to run".
    #
    # The caller's explicit value always wins. Otherwise fall back to the
    # conventional directories under the original HOME, but only when they
    # exist: pointing rustup at a missing directory produces the same
    # misleading "no default toolchain" error, so an absent directory is left
    # unset rather than materialized. POSIX and Windows runners both keep the
    # toolchain and registry at these conventions.
    original_home = env.get("HOME")
    if original_home:
        original = Path(original_home)
        rustup_home = original / ".rustup"
        cargo_home = original / ".cargo"
        if not env.get("RUSTUP_HOME") and rustup_home.is_dir():
            env["RUSTUP_HOME"] = str(rustup_home)
        if not env.get("CARGO_HOME") and cargo_home.is_dir():
            env["CARGO_HOME"] = str(cargo_home)
    env.update(
        {
            "HOME": str(root / "home"),
            "XDG_DATA_HOME": str(root / "xdg-data"),
            "INKLING_DATA_DIR": str(root / "state"),
            "TMPDIR": str(root / "tmp"),
            "CARGO_TERM_COLOR": "never",
        }
    )
    for key in ("HOME", "XDG_DATA_HOME", "INKLING_DATA_DIR", "TMPDIR"):
        Path(env[key]).mkdir(parents=True, exist_ok=True)
    return env


def assemble_crate(work: Path) -> Path:
    missing = [name for name in PRODUCTION_FILES if not (REPO / name).is_file()]
    if missing:
        raise VerificationError("production sources are missing: " + ", ".join(missing))
    crate = work / "workspace-harness"
    shutil.copytree(
        HERE,
        crate,
        ignore=shutil.ignore_patterns("target", "__pycache__", "*.pyc"),
    )
    for name in PRODUCTION_FILES:
        destination = crate / name
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(REPO / name, destination)
    return crate


def build_child(work: Path, crate: Path, timeout: float) -> Path:
    target = work / "target"
    env = isolated_env(work)
    env["CARGO_TARGET_DIR"] = str(target)
    base = [
        "cargo",
        "build",
        "--manifest-path",
        str(crate / "Cargo.toml"),
        "--bin",
        "inkling-recovery-child",
        "--locked",
    ]
    try:
        run(
            [*base, "--offline"],
            cwd=work,
            env=env,
            timeout=timeout,
            label="child fixture build (offline)",
        )
    except (VerificationError, subprocess.TimeoutExpired):
        run(
            base,
            cwd=work,
            env=env,
            timeout=timeout,
            label="child fixture build",
        )
    binary = target / "debug" / "inkling-recovery-child"
    if not binary.is_file():
        raise VerificationError(f"child fixture was not built at {binary}")
    return binary


def draft_payload(round_number: int) -> bytes:
    if round_number == 1:
        text = (
            "# Dirty draft\n"
            "\n"
            "The user typed this line after the note was opened.\n"
            "Trailing spaces stay here:   \n"
        )
    elif round_number == 2:
        text = (
            "# 草稿 / dirty draft\n"
            "\n"
            "Chinese: 轻墨编辑器保持精确字节。\n"
            "Combining: e\u0301 and emoji: 🧪🚀\n"
            "Tab:\tvalue\n"
            "Lone CR:\rinside the draft\n"
            "CRLF:\r\nstay literal\r\n"
            "End without newline"
        )
    else:
        line = "round three repeated prose 精确恢复 \u03bb \U0001f9ec\r\n"
        repeats = WRITE_WINDOW_DRAFT_BYTES // len(line.encode("utf-8"))
        text = "# Large dirty draft\n\n" + line * repeats + "tail-without-newline"
    return text.encode("utf-8")


def old_draft_payload(round_number: int) -> bytes:
    """A distinct, valid snapshot that the crash must preserve or replace."""
    return (
        f"# Previous snapshot {round_number}\n"
        "\n"
        "This snapshot was persisted before the crash round started.\n"
        f"previous-round={round_number}\n"
    ).encode("utf-8")


def stat_identity(path: Path) -> tuple[int, int, int, int]:
    stat = path.stat()
    return (stat.st_size, stat.st_mtime_ns, stat.st_mode, stat.st_ino)


def parse_marker(path: Path) -> dict[str, str] | None:
    try:
        contents = path.read_text(encoding="utf-8")
    except FileNotFoundError:
        return None
    except (OSError, UnicodeDecodeError):
        return None
    values: dict[str, str] = {}
    for line in contents.splitlines():
        key, separator, value = line.partition("=")
        if separator:
            values[key] = value
    return values


def wait_for_ready(proc: subprocess.Popen[str], ready: Path, nonce: str, timeout: float) -> dict[str, str]:
    deadline = time.monotonic() + timeout
    required = {"protocol", "pid", "nonce", "bytes", "phase"}
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            output = proc.stdout.read() if proc.stdout else ""
            raise VerificationError(
                f"write child exited before the kill point with {proc.returncode}:\n{output}"
            )
        values = parse_marker(ready)
        if values is not None and required <= values.keys():
            if values.get("protocol") != DRAFT_FIXTURE_NONCE:
                raise VerificationError(f"unexpected ready marker: {values}")
            if values.get("pid") != str(proc.pid):
                raise VerificationError(
                    f"ready marker PID {values.get('pid')} does not match spawned PID {proc.pid}"
                )
            if values.get("nonce") != nonce:
                raise VerificationError("ready marker nonce does not match this round")
            if values.get("phase") != "pre-write":
                raise VerificationError(
                    f"ready marker reported phase {values.get('phase')!r}, expected pre-write"
                )
            return values
        time.sleep(0.001)
    raise VerificationError(f"write child did not reach the ready marker within {timeout:g}s")


def observed_write_activity(state: Path, old_size: int) -> str | None:
    """Describe the first observable sign that the production write started.

    An atomic implementation creates a temporary file in the state directory
    and leaves the target untouched until an atomic rename. A degraded
    truncate-in-place implementation instead changes the target itself, which
    this detector reports as ``in-place-target-write``. The caller confirms
    that the change is not an atomic rename that landed between polls before
    treating it as a failure.
    """
    try:
        entries = list(state.iterdir())
    except FileNotFoundError:
        return "state-missing"
    if any(entry.name != RECOVERY_FILE for entry in entries):
        return "atomic-temp-file"
    try:
        size = (state / RECOVERY_FILE).stat().st_size
    except FileNotFoundError:
        return "target-removed"
    if size != old_size:
        return "in-place-target-write"
    return None


def kill_during_write(
    proc: subprocess.Popen[str],
    ready: Path,
    done: Path,
    state: Path,
    old_size: int,
    nonce: str,
    timeout: float,
    *,
    old_identity: tuple[int, int, int, int] | None,
    wait_for_completion: bool,
) -> str:
    values = wait_for_ready(proc, ready, nonce, timeout)
    expected_bytes = int(values["bytes"])
    if expected_bytes < 0:
        raise VerificationError("ready marker reported a negative draft size")
    deadline = time.monotonic() + timeout
    phase = None
    in_place_polls = 0
    in_place_since: float | None = None
    last_target_identity: tuple[int, int, int, int] | None = None
    identity_changes = 0
    # `in_place_confirmed` means the target was proven to be rewritten in
    # place (its inode survived the size change, or the fallback change count
    # was reached). A later `done` marker then describes a completed in-place
    # write and must not excuse it.
    in_place_confirmed = False
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            output = proc.stdout.read() if proc.stdout else ""
            raise VerificationError(
                f"write child exited before the kill point with {proc.returncode}:\n{output}"
            )
        if done.is_file() and not in_place_confirmed:
            phase = "write-complete"
            break
        # The first round deliberately waits for the completion marker before
        # SIGKILL. That deterministically exercises the new snapshot's encode,
        # decode, and byte fidelity. Later rounds kill at the first observable
        # write activity to prove the atomic-window behavior itself.
        if not wait_for_completion:
            activity = observed_write_activity(state, old_size)
            if activity == "in-place-target-write":
                # Read the target identity before honouring `done`. An atomic
                # rename installs the temporary file's inode, so a size change
                # that keeps the seeded snapshot's inode (with no temporary
                # file in the state directory) is deterministic
                # truncate-in-place evidence.
                try:
                    identity = stat_identity(state / RECOVERY_FILE)
                except FileNotFoundError:
                    identity = None
                same_inode = (
                    identity is not None
                    and old_identity is not None
                    and identity[3] == old_identity[3]
                )
                if same_inode:
                    in_place_confirmed = True
                # The marker can land between the check above and this read.
                # Re-check it before treating a stable target as a failure;
                # confirmed in-place evidence is not excused by a late marker.
                if done.is_file() and not in_place_confirmed:
                    phase = "write-complete"
                    break
                if same_inode:
                    phase = activity
                    break
                # Fallback for callers that cannot provide the seeded inode:
                # a rename changes the target once; a truncate-in-place write
                # keeps changing it. Only enough accumulated identity changes
                # (or a stable target with no marker) count as failure
                # evidence, and the completion marker gets a sustained window
                # to appear first.
                now = time.monotonic()
                if in_place_since is None:
                    in_place_since = now
                    last_target_identity = identity
                    in_place_polls = 0
                    identity_changes = 0
                    in_place_confirmed = False
                else:
                    if identity != last_target_identity:
                        # The marker can also land between the check above and
                        # this stat.
                        if done.is_file() and not in_place_confirmed:
                            phase = "write-complete"
                            break
                        identity_changes += 1
                        last_target_identity = identity
                        in_place_polls = 0
                        if identity_changes >= IN_PLACE_CONFIRMATION_CHANGES:
                            in_place_confirmed = True
                    else:
                        in_place_polls += 1
                stable = in_place_polls >= IN_PLACE_CONFIRMATION_POLLS
                sustained = now - in_place_since >= IN_PLACE_CONFIRMATION_SECONDS
                if in_place_confirmed and sustained:
                    # Repeated rewrites are conclusive regardless of a `done`
                    # marker that appears after the write eventually finishes.
                    phase = activity
                    break
                if stable and sustained:
                    # One last marker check: an atomic write publishes
                    # `done` immediately after the rename, so a late
                    # scheduler must not turn a successful rename into a
                    # truncate-in-place verdict.
                    phase = "write-complete" if done.is_file() else activity
                    break
            elif activity is not None:
                phase = activity
                break
            else:
                in_place_polls = 0
                in_place_since = None
                last_target_identity = None
                identity_changes = 0
                in_place_confirmed = False
        time.sleep(POLL_INTERVAL_SECONDS)
    if phase is None:
        raise VerificationError(f"write child did not enter the write window within {timeout:g}s")
    os.kill(proc.pid, signal.SIGKILL)
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired as error:
        raise VerificationError("the explicitly spawned child survived SIGKILL") from error
    if proc.returncode != -signal.SIGKILL:
        raise VerificationError(
            f"write child exit was {proc.returncode}, expected SIGKILL ({-signal.SIGKILL})"
        )
    return phase


def read_metadata(path: Path) -> dict[str, str]:
    values: dict[str, str] = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        key, separator, value = line.partition("=")
        if separator:
            values[key] = value
    return values


def round_check(
    round_number: int,
    binary: Path,
    work: Path,
    child_timeout: float,
) -> dict[str, object]:
    round_root = work / f"round-{round_number}"
    workspace = round_root / "workspace"
    note = workspace / "ordinary.md"
    state = round_root / "state"
    tmp = round_root / "tmp"
    workspace.mkdir(parents=True)
    state.mkdir()
    tmp.mkdir()
    note.write_bytes(DISK_NOTE)
    before = stat_identity(note)
    digest_before = hashlib.sha256(DISK_NOTE).hexdigest()

    env = isolated_env(round_root)
    env["INKLING_DATA_DIR"] = str(state)

    # Seed a known previous snapshot. The crash may leave this snapshot or
    # replace it with the new draft, but never a truncated mixture of the two.
    old_draft = old_draft_payload(round_number)
    old_draft_path = round_root / "previous.bin"
    old_draft_path.write_bytes(old_draft)
    seeded = subprocess.run(
        [
            str(binary),
            "seed",
            str(state),
            str(workspace),
            str(note),
            str(old_draft_path),
        ],
        cwd=round_root,
        env=env,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        timeout=child_timeout,
    )
    if seeded.returncode != 0:
        tail = "\n".join(seeded.stdout.strip().splitlines()[-20:])
        raise VerificationError(f"round {round_number}: seed child failed:\n{tail}")
    snapshot = state / RECOVERY_FILE
    if not snapshot.is_file() or snapshot.stat().st_size == 0:
        raise VerificationError(f"round {round_number}: seed child did not create a snapshot")
    old_snapshot = snapshot.read_bytes()
    old_size = len(old_snapshot)
    # The seed wrote the target with an atomic rename, so this identity fixes
    # the inode that a later atomic rename must replace. A write child that
    # changes the size without changing this inode is truncating in place.
    old_identity = stat_identity(snapshot)

    draft = draft_payload(round_number)
    if draft == old_draft:
        raise VerificationError(f"round {round_number}: old and new drafts must differ")
    draft_path = round_root / "draft.bin"
    ready = round_root / "write.ready"
    done = round_root / "write.done"
    recovered = round_root / "recovered.bin"
    metadata = round_root / "restore.meta"
    draft_path.write_bytes(draft)
    nonce = f"round-{round_number}-{os.getpid()}-{time.time_ns()}"

    create = [
        str(binary),
        "write",
        str(state),
        str(workspace),
        str(note),
        str(draft_path),
        str(ready),
        str(done),
        nonce,
    ]
    child = subprocess.Popen(
        create,
        cwd=round_root,
        env=env,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    try:
        kill_phase = kill_during_write(
            child,
            ready,
            done,
            state,
            old_size,
            nonce,
            child_timeout,
            old_identity=old_identity,
            wait_for_completion=round_number == 1,
        )
    finally:
        # This PID came from the Popen above. Reap it if the readiness check
        # failed before SIGKILL so no test process can outlive the round.
        if child.poll() is None:
            os.kill(child.pid, signal.SIGKILL)
            child.wait(timeout=10)
    child_output = child.stdout.read() if child.stdout else ""

    # An atomic replacement never touches the target before its rename and
    # always exposes a temporary file first. For a draft large enough that the
    # temporary file cannot be missed, observing the target change without that
    # witness is a truncate-in-place regression even when the new bytes happen
    # to be complete.
    if (
        kill_phase == "in-place-target-write"
        and len(draft) >= ATOMIC_WITNESS_MIN_DRAFT_BYTES
    ):
        raise VerificationError(
            f"round {round_number}: the recovery target changed without an atomic temporary "
            f"file (kill phase {kill_phase}); the production snapshot write is not atomic"
        )

    if not snapshot.is_file():
        raise VerificationError(
            f"round {round_number}: recovery snapshot is missing after SIGKILL "
            f"(kill phase {kill_phase})\n{child_output}"
        )
    snapshot_bytes = snapshot.read_bytes()
    if snapshot_bytes == b"":
        raise VerificationError(
            f"round {round_number}: recovery snapshot is empty after SIGKILL "
            f"(kill phase {kill_phase})"
        )
    if stat_identity(note) != before:
        raise VerificationError(f"round {round_number}: SIGKILL write phase changed the note metadata")
    if note.read_bytes() != DISK_NOTE:
        raise VerificationError(f"round {round_number}: SIGKILL write phase changed the note bytes")

    # Temporary files created by an interrupted atomic write are expected crash
    # residue. They must be the only extra state files and must survive the
    # startup read untouched.
    residue = sorted(path.name for path in state.iterdir() if path.name != RECOVERY_FILE)

    restored = subprocess.run(
        [
            str(binary),
            "restore",
            str(state),
            str(recovered),
            str(metadata),
        ],
        cwd=round_root,
        env=env,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        timeout=child_timeout,
    )
    if restored.returncode != 0:
        tail = "\n".join(restored.stdout.strip().splitlines()[-20:])
        raise VerificationError(
            f"round {round_number}: snapshot is truncated or half-written after SIGKILL "
            f"(kill phase {kill_phase}); production startup rejected it:\n{tail}"
        )
    recovered_bytes = recovered.read_bytes()
    if recovered_bytes == draft:
        outcome = "new"
    elif recovered_bytes == old_draft:
        outcome = "old"
    else:
        raise VerificationError(
            f"round {round_number}: recovered {len(recovered_bytes)} bytes that match neither "
            f"the previous snapshot ({len(old_draft)} bytes) nor the new draft "
            f"({len(draft)} bytes); snapshot was truncated or half-written "
            f"(kill phase {kill_phase})"
        )
    if outcome == "old" and snapshot_bytes != old_snapshot:
        raise VerificationError(
            f"round {round_number}: recovered the old draft but the target bytes changed"
        )
    if outcome == "new":
        # The startup read must return every byte of the new draft, not a
        # truncated prefix or a mixture with the previous snapshot.
        if recovered_bytes != draft or len(recovered_bytes) != len(draft):
            raise VerificationError(
                f"round {round_number}: recovered bytes do not match the complete new draft "
                f"({len(recovered_bytes)} of {len(draft)} bytes)"
            )
        if snapshot_bytes == old_snapshot:
            raise VerificationError(f"round {round_number}: new draft was reported from unchanged bytes")

    values = read_metadata(metadata)
    if values.get("note") != str(note):
        raise VerificationError(f"round {round_number}: recovered note path hint is {values.get('note')}")
    if values.get("workspace") != str(workspace):
        raise VerificationError(
            f"round {round_number}: recovered workspace is {values.get('workspace')}"
        )
    if values.get("active") != "0" or values.get("format_bits") != "0":
        raise VerificationError(f"round {round_number}: recovered snapshot metadata is wrong: {values}")
    if values.get("bytes") != str(len(recovered_bytes)):
        raise VerificationError(f"round {round_number}: restored byte count is wrong: {values}")

    if stat_identity(note) != before:
        raise VerificationError(f"round {round_number}: restart phase changed the note metadata")
    if note.read_bytes() != DISK_NOTE:
        raise VerificationError(f"round {round_number}: restart phase changed the note bytes")
    if snapshot.read_bytes() != snapshot_bytes:
        raise VerificationError(f"round {round_number}: startup read changed the recovery snapshot")
    after_residue = sorted(path.name for path in state.iterdir() if path.name != RECOVERY_FILE)
    if after_residue != residue:
        raise VerificationError(
            f"round {round_number}: startup read changed crash residue: "
            f"{residue} -> {after_residue}"
        )

    return {
        "round": round_number,
        "draft_bytes": len(draft),
        "draft_sha256": hashlib.sha256(draft).hexdigest()[:16],
        "disk_sha256": digest_before[:16],
        "kill_phase": kill_phase,
        "outcome": outcome,
        "note_unchanged": True,
        "snapshot_bytes": len(snapshot_bytes),
        "recovered_exact": True,
    }


def run_app_save_as(work: Path, timeout: float) -> dict[str, str]:
    target = work / "app-target"
    env = isolated_env(work)
    env["CARGO_TARGET_DIR"] = str(target)
    command = [
        "cargo",
        "test",
        "--locked",
        "--bin",
        "inkling",
        "app::tests::recovery_save_as_preserves_original_bom_and_line_endings",
        "--",
        "--exact",
        "--test-threads=1",
        "--nocapture",
    ]
    try:
        proc = run(command, cwd=REPO, env=env, timeout=timeout, label="offscreen app Force Save As test")
    except subprocess.TimeoutExpired as error:
        raise VerificationError(f"offscreen app Force Save As test timed out after {timeout:g}s") from error
    if "test result: ok. 1 passed" not in proc.stdout:
        raise VerificationError(
            "offscreen app Force Save As command succeeded without the named passing test:\n"
            + "\n".join(proc.stdout.strip().splitlines()[-20:])
        )
    return {
        "test": "app::tests::recovery_save_as_preserves_original_bom_and_line_endings",
        "result": "PASS",
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--rounds", type=int, default=3, help="crash/restart rounds (default: 3)")
    parser.add_argument("--child-timeout", type=float, default=30.0, help="seconds to reach a child marker")
    parser.add_argument("--build-timeout", type=float, default=600.0, help="seconds for the fixture build")
    parser.add_argument("--app-timeout", type=float, default=2400.0, help="seconds for the offscreen app test")
    parser.add_argument(
        "--with-app-save-as",
        action="store_true",
        help="also run the existing offscreen GPUI recovered-draft Force Save As test",
    )
    parser.add_argument("--keep", action="store_true", help="keep the disposable work directory")
    args = parser.parse_args()
    if args.rounds < 1:
        parser.error("--rounds must be at least 1")
    if not sys.platform.startswith(("darwin", "linux")):
        parser.error("this verifier uses POSIX SIGKILL and supports macOS/Linux")

    work = Path(tempfile.mkdtemp(prefix="inkling-crash-recovery-"))
    ok = False
    try:
        print(
            f"CRASH RECOVERY target=production workspace platform={platform.platform()} "
            f"rounds={args.rounds} work={work}"
        )
        crate = assemble_crate(work)
        binary = build_child(work, crate, args.build_timeout)
        results = []
        for number in range(1, args.rounds + 1):
            result = round_check(number, binary, work, args.child_timeout)
            results.append(result)
            print(
                f"ROUND {number} PASS draft_bytes={result['draft_bytes']} "
                f"draft_sha256={result['draft_sha256']} "
                f"disk_sha256={result['disk_sha256']} "
                f"kill_phase={result['kill_phase']} outcome={result['outcome']} "
                f"note_unchanged=yes atomic_target=old_or_new"
            )
        if args.with_app_save_as:
            app_result = run_app_save_as(work, args.app_timeout)
            print(f"APP SAVE AS PASS {app_result['test']}")
        outcomes = [result["outcome"] for result in results]
        if "new" not in outcomes:
            raise VerificationError(
                "no crash round restored the new snapshot; the new-snapshot encode/decode "
                f"and byte-fidelity path was not exercised (outcomes: {outcomes}); "
                "increase --rounds or investigate why every SIGKILL landed before the rename"
            )
        new_result = next(result for result in results if result["outcome"] == "new")
        print(
            f"NEW SNAPSHOT PASS round={new_result['round']} "
            f"recovered_bytes={new_result['draft_bytes']} "
            f"draft_sha256={new_result['draft_sha256']} exact=yes"
        )
        print(
            f"RESULT PASS crash_restart_rounds={len(results)} note_unchanged=yes "
            f"target=old_or_new never_truncated=yes new_snapshot_verified=yes "
            f"outcomes={','.join(outcomes)}"
        )
        ok = True
        return 0
    except VerificationError as error:
        print(f"RESULT FAIL {error}", file=sys.stderr)
        return 1
    except subprocess.TimeoutExpired as error:
        print(f"RESULT FAIL timed out: {error}", file=sys.stderr)
        return 1
    finally:
        if ok and not args.keep:
            shutil.rmtree(work, ignore_errors=True)
        elif not ok:
            print(f"ARTIFACTS retained for diagnosis: {work}", file=sys.stderr)


if __name__ == "__main__":
    raise SystemExit(main())
