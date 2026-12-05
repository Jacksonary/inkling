#!/bin/sh
# Install the pinned Tauri CLI on the Ubuntu x86_64 release runner.
set -eu

if [ "$#" -ne 1 ]; then
    printf 'Usage: %s ABSOLUTE_OUTPUT_PATH\n' "$0" >&2
    exit 2
fi

exec python3 -I - "$1" <<'PY'
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile

# These are the size and SHA-256 published for this asset in the Tauri release.
URL = (
    "https://github.com/tauri-apps/tauri/releases/download/tauri-cli-v2.12.4/"
    "cargo-tauri-x86_64-unknown-linux-gnu.tgz"
)
SIZE = 9038200
SHA256 = "820ae3c7580ca637cad15f65638960ee2a96e5a491e224691c86d6f25e6c9e8a"

destination = Path(sys.argv[1])
if not destination.is_absolute():
    sys.exit("release signer output path must be absolute")

try:
    with tempfile.TemporaryDirectory(prefix=".inkling-signer-", dir=destination.parent) as work:
        archive = Path(work) / "signer.tgz"
        subprocess.run(
            [
                "curl", "--disable", "--fail", "--silent", "--show-error", "--location",
                "--proto", "=https", "--proto-redir", "=https", "--max-redirs", "3",
                "--connect-timeout", "10", "--max-time", "180", "--retry", "2",
                "--max-filesize", str(SIZE), "--output", str(archive), URL,
            ],
            check=True,
        )
        if archive.stat().st_size != SIZE or hashlib.sha256(archive.read_bytes()).hexdigest() != SHA256:
            sys.exit("release signer archive did not match its pinned size and SHA-256")

        executable = Path(work) / "cargo-tauri"
        with tarfile.open(archive, "r:gz") as bundle:
            matches = [member for member in bundle if member.name == "cargo-tauri"]
            if len(matches) != 1 or matches[0].type not in (tarfile.REGTYPE, tarfile.AREGTYPE):
                sys.exit("release signer archive must contain one regular cargo-tauri file")
            with bundle.extractfile(matches[0]) as source, executable.open("xb") as target:
                shutil.copyfileobj(source, target)
        executable.chmod(0o700)
        # Publish the verified executable atomically. An existing path is an error.
        os.link(executable, destination)
except (OSError, subprocess.SubprocessError, tarfile.TarError) as error:
    sys.exit(f"could not install release signer: {error}")
PY
