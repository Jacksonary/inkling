#!/usr/bin/env python3
"""Repeatable crash-recovery verification for Inkling's production StateStore.

Each round creates an ordinary note and a dirty draft in a disposable tree,
runs a distinct child process that writes the draft through the production
`StateStore`, SIGKILLs that exact child, then starts another child that reads
the snapshot through the production startup path. The recovered UTF-8 bytes
must equal the draft bytes exactly while the original note bytes and metadata
stay unchanged.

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
)
RECOVERY_FILE = "recovery.recover"
DRAFT_FIXTURE_NONCE = "inkling-crash-recovery-v1"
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
        text = "# Large dirty draft\n\n" + line * 4096 + "tail-without-newline"
    return text.encode("utf-8")


def stat_identity(path: Path) -> tuple[int, int, int, int]:
    stat = path.stat()
    return (stat.st_size, stat.st_mtime_ns, stat.st_mode, stat.st_ino)


def wait_for_ready(proc: subprocess.Popen[str], ready: Path, nonce: str, timeout: float) -> dict[str, str]:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            output = proc.stdout.read() if proc.stdout else ""
            raise VerificationError(
                f"write child exited before the kill point with {proc.returncode}:\n{output}"
            )
        if ready.is_file():
            values: dict[str, str] = {}
            for line in ready.read_text(encoding="utf-8").splitlines():
                key, separator, value = line.partition("=")
                if separator:
                    values[key] = value
            if values.get("protocol") != DRAFT_FIXTURE_NONCE:
                raise VerificationError(f"unexpected ready marker: {values}")
            if values.get("pid") != str(proc.pid):
                raise VerificationError(
                    f"ready marker PID {values.get('pid')} does not match spawned PID {proc.pid}"
                )
            if values.get("nonce") != nonce:
                raise VerificationError("ready marker nonce does not match this round")
            return values
        time.sleep(0.02)
    raise VerificationError(f"write child did not reach the ready marker within {timeout:g}s")


def kill_exact_child(proc: subprocess.Popen[str], ready: Path, nonce: str, timeout: float) -> None:
    values = wait_for_ready(proc, ready, nonce, timeout)
    expected_bytes = int(values["bytes"])
    if expected_bytes < 0:
        raise VerificationError("ready marker reported a negative draft size")
    os.kill(proc.pid, signal.SIGKILL)
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired as error:
        raise VerificationError("the explicitly spawned child survived SIGKILL") from error
    if proc.returncode != -signal.SIGKILL:
        raise VerificationError(
            f"write child exit was {proc.returncode}, expected SIGKILL ({-signal.SIGKILL})"
        )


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

    draft = draft_payload(round_number)
    draft_path = round_root / "draft.bin"
    ready = round_root / "write.ready"
    recovered = round_root / "recovered.bin"
    metadata = round_root / "restore.meta"
    draft_path.write_bytes(draft)
    nonce = f"round-{round_number}-{os.getpid()}-{time.time_ns()}"

    env = isolated_env(round_root)
    env["INKLING_DATA_DIR"] = str(state)
    create = [
        str(binary),
        "write",
        str(state),
        str(workspace),
        str(note),
        str(draft_path),
        str(ready),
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
        kill_exact_child(child, ready, nonce, child_timeout)
    finally:
        # This PID came from the Popen above. Reap it if the readiness check
        # failed before SIGKILL so no test process can outlive the round.
        if child.poll() is None:
            os.kill(child.pid, signal.SIGKILL)
            child.wait(timeout=10)
    child_output = child.stdout.read() if child.stdout else ""

    snapshot = state / RECOVERY_FILE
    if not snapshot.is_file() or snapshot.stat().st_size == 0:
        raise VerificationError(
            f"round {round_number}: recovery snapshot missing after SIGKILL\n{child_output}"
        )
    if stat_identity(note) != before:
        raise VerificationError(f"round {round_number}: SIGKILL write phase changed the note metadata")
    if note.read_bytes() != DISK_NOTE:
        raise VerificationError(f"round {round_number}: SIGKILL write phase changed the note bytes")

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
        raise VerificationError(f"round {round_number}: restore child failed:\n{tail}")
    recovered_bytes = recovered.read_bytes()
    if recovered_bytes != draft:
        raise VerificationError(
            f"round {round_number}: recovered {len(recovered_bytes)} bytes, "
            f"expected {len(draft)} bytes"
        )
    values = read_metadata(metadata)
    if values.get("note") != str(note):
        raise VerificationError(f"round {round_number}: recovered note path hint is {values.get('note')}")
    if values.get("workspace") != str(workspace):
        raise VerificationError(
            f"round {round_number}: recovered workspace is {values.get('workspace')}"
        )
    if values.get("active") != "0" or values.get("format_bits") != "0":
        raise VerificationError(f"round {round_number}: recovered snapshot metadata is wrong: {values}")
    if values.get("bytes") != str(len(draft)):
        raise VerificationError(f"round {round_number}: restored byte count is wrong: {values}")

    if stat_identity(note) != before:
        raise VerificationError(f"round {round_number}: restart phase changed the note metadata")
    if note.read_bytes() != DISK_NOTE:
        raise VerificationError(f"round {round_number}: restart phase changed the note bytes")
    if snapshot.read_bytes() == b"":
        raise VerificationError(f"round {round_number}: startup read consumed the recovery snapshot")

    leftovers = sorted(path.name for path in state.iterdir() if path.name != RECOVERY_FILE)
    if leftovers:
        raise VerificationError(f"round {round_number}: unexpected state files remain: {leftovers}")

    return {
        "round": round_number,
        "draft_bytes": len(draft),
        "draft_sha256": hashlib.sha256(draft).hexdigest()[:16],
        "disk_sha256": digest_before[:16],
        "note_unchanged": True,
        "snapshot_bytes": snapshot.stat().st_size,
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
                f"disk_sha256={result['disk_sha256']} note_unchanged=yes exact_recovery=yes"
            )
        if args.with_app_save_as:
            app_result = run_app_save_as(work, args.app_timeout)
            print(f"APP SAVE AS PASS {app_result['test']}")
        print(f"RESULT PASS crash_restart_rounds={len(results)} note_unchanged=yes exact_draft=yes")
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
