#!/usr/bin/env python3
"""Sample macOS resident memory after an isolated benchmark opens its note."""

import argparse
import json
import re
import select
import subprocess
import time
from pathlib import Path

from run import command


def processes():
    rows = subprocess.check_output(["ps", "-axo", "pid=,rss=,comm="], text=True)
    return {int(pid): (int(rss), name) for row in rows.splitlines() if row.strip()
            for pid, rss, name in [row.strip().split(None, 2)]}


def measure(stack, mode, path):
    existing = processes()
    with subprocess.Popen(command(stack, mode, path) + ["--keep-open"], stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL, text=True) as proc:
        try:
            if not select.select([proc.stdout], [], [], 12)[0]:
                raise TimeoutError("document was not ready after 12 seconds")
            ready = proc.stdout.readline().strip()
            if not ready or '"error"' in ready:
                raise RuntimeError(f"editor did not open: {ready}")
            time.sleep(2)
            listing = subprocess.check_output(["lsappinfo", "list"], text=True)
            coalition = set()
            for entry in re.split(r"(?m)^\d+\) ", listing):
                if re.search(rf"(?m)^\s*pid\s*=\s*{proc.pid}\b", entry):
                    match = re.search(r"coalition:\s+\d+\s+\{([^}]+)\}", entry)
                    if match:
                        coalition.update(map(int, match[1].split()))
                    break
            current = processes()
            # Some unbundled apps aren't registered in LaunchServices. Keep
            # the newly appeared WebKit processes as a separate attribution.
            new_webkit = {pid for pid, (_, name) in current.items()
                          if pid not in existing and "com.apple.WebKit." in name}
            identifiers = {proc.pid} | coalition | (new_webkit if stack == "tauri" else set())
            parts = {pid: {"mib": round(current[pid][0] / 1024, 1),
                           "name": Path(current[pid][1]).name,
                           "attribution": "main" if pid == proc.pid else "coalition" if pid in coalition else "new_webkit"}
                     for pid in sorted(identifiers & current.keys())}
            return {"stack": stack, "mode": mode, "note": path.name, "parts": parts,
                    "sum_rss_mib": round(sum(part["mib"] for part in parts.values()), 1)}
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    proc.kill()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("stack", choices=("gpui", "tauri"))
    parser.add_argument("mode", choices=("source", "live", "rich", "grid"))
    parser.add_argument("notes", type=Path, nargs="+")
    opts = parser.parse_args()
    if opts.stack == "gpui" and opts.mode == "live":
        parser.error("live requires the Tauri prototype")
    for note in opts.notes:
        print(json.dumps(measure(opts.stack, opts.mode, note.resolve(strict=True))), flush=True)


if __name__ == "__main__":
    main()
