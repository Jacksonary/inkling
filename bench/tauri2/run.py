#!/usr/bin/env python3
"""Compare GPUI and Tauri fixtures in separate, sequential desktop processes."""

import argparse
import json
import re
import statistics
import subprocess
import tempfile
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
DEFAULT_NOTES = ("normal-100KiB.md", "table-200KiB.md", "normal-1MiB.md")


def command(stack, mode, note):
    if stack == "tauri":
        return [ROOT / "target/tauri2/release/inkling-tauri-benchmark", mode, note]
    if mode == "grid":
        raise ValueError(
            "grid mode is only available with --stack tauri; the Native "
            "--table-bench CLI was removed"
        )
    app = ROOT / "target/macos/Inkling.app/Contents/MacOS/Inkling"
    return [app, "--probe" if mode == "rich" else "--probe-source", note]


def run(stack, mode, note, timeout, exercise=False):
    cmd = command(stack, mode, note)
    if exercise:
        cmd.append("--exercise")
    with tempfile.TemporaryDirectory(prefix="inkling-grid-") as temp:
        copy = Path(temp) / "copy.md"
        if mode == "grid" and exercise:
            cmd.extend(["--output", copy])
        try:
            ret = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
        except subprocess.TimeoutExpired as err:
            stages = (err.stderr or b"").decode(errors="replace").splitlines()
            return {"timeout_s": timeout, "stages": stages[-5:]}
        if ret.returncode:
            return {"status": ret.returncode, "output": (ret.stdout + ret.stderr)[-1600:]}
        if mode == "grid" or stack == "tauri":
            result = json.loads(ret.stdout.strip().splitlines()[-1])
            if mode == "grid" and exercise:
                original = note.read_bytes()
                expected = re.sub(rb"(^\| 1 \| [^|\r\n]+?)( +\|)",
                                  lambda m: m[1] + ("中文试写" + "字" * 15).encode() + m[2],
                                  original, count=1, flags=re.MULTILINE)
                result["external_copy_check"] = expected != original and copy.is_file() and copy.read_bytes() == expected
            return result
    match = re.search(r"open_ms=([0-9.]+)", ret.stdout)
    if not match:
        raise ValueError(f"GPUI probe result missing: {ret.stdout}{ret.stderr}")
    stats = {"elapsed_ms": float(match.group(1))}
    if exercise:
        stats.update(json.loads(ret.stdout.strip().splitlines()[-1]))
    return stats


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("notes", nargs="*", type=Path)
    parser.add_argument("--stack", choices=("both", "gpui", "tauri"), default="both")
    parser.add_argument("--mode", choices=("both", "all", "source", "live", "rich", "grid"), default="both")
    parser.add_argument("--exercise", action="store_true", help="also perform scripted edits and scroll updates")
    parser.add_argument("--runs", default=3, type=int)
    parser.add_argument("--timeout", default=12, type=int)
    parser.add_argument("--json", type=Path)
    args = parser.parse_args()
    if args.runs < 1 or args.timeout < 1:
        parser.error("--runs and --timeout must be positive")
    if args.stack == "gpui" and args.mode == "grid":
        parser.error(
            "--mode grid requires --stack tauri; the Native --table-bench CLI was removed"
        )
    stacks = ("gpui", "tauri") if args.stack == "both" else (args.stack,)
    modes = {"both": ("source", "rich"), "all": ("source", "live", "rich")}.get(args.mode, (args.mode,))
    notes = args.notes or [ROOT / "target/trial-notes" / name for name in DEFAULT_NOTES]
    records = []
    for note in notes:
        for mode in modes:
            for stack in stacks:
                if stack == "gpui" and mode in ("live", "grid"):
                    # Neither mode has a GPUI entry point: `live` is Tauri-only,
                    # and the Native grid benchmark used the removed
                    # `--table-bench` CLI.
                    continue
                trials = []
                for _ in range(args.runs):
                    result = run(stack, mode, note.resolve(strict=True), args.timeout, args.exercise)
                    trials.append(result)
                    if "elapsed_ms" not in result:
                        break
                durations = [trial["elapsed_ms"] for trial in trials if "elapsed_ms" in trial]
                summary = {"note": note.name, "stack": stack, "mode": mode, "trials": trials}
                if durations:
                    summary["median_ms"] = statistics.median(durations)
                print(json.dumps(summary, ensure_ascii=False), flush=True)
                records.append(summary)
    if args.json:
        args.json.write_text(json.dumps(records, ensure_ascii=False, indent=2) + "\n")


if __name__ == "__main__":
    main()
