#!/usr/bin/env python3
"""Shared, dependency-free helpers for Inkling distribution gates.

Everything in this module is deliberately deterministic: file ordering, JSON
serialisation, source-manifest scope, and the disclosure/package layouts. The
packagers, the disclosure generator, the package-metadata writer, and
``check-ci-package.py`` all import or mirror these definitions so a mismatch is
a gate failure rather than a documentation claim.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import stat
import time
from pathlib import Path, PurePosixPath

# 1980-01-01T00:00:00Z. It is the earliest timestamp a ZIP entry can carry and
# is used as the fixed default when SOURCE_DATE_EPOCH is not supplied.
SOURCE_DATE_EPOCH_DEFAULT = 315_532_800

COMPILED_PROFILE_RE = re.compile(
    rb"INKLING_COMPILED_PROFILE_V1;profile=([A-Za-z0-9_-]+)"
    rb";opt_level=([A-Za-z0-9._-]+);debug=([A-Za-z]+)"
)

DISCLOSURE_FILES = ("THIRD_PARTY_NOTICES.txt", "sbom.spdx.json")

# Directory, relative to the archive root, that carries the disclosure files.
# PACKAGE_METADATA.json lives in the same directory for every platform.
DISCLOSURE_DIRS = {
    "linux": "share/doc/inkling",
    "macos": "Contents/Resources",
    "windows": "",
}

TARGETS = (
    "aarch64-apple-darwin",
    "x86_64-unknown-linux-gnu",
    "x86_64-pc-windows-msvc",
)

SOURCE_MANIFEST_FILES = (
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "build.rs",
    "scripts/bundle-linux.sh",
    "scripts/bundle-macos.sh",
    "scripts/bundle-windows.ps1",
    "scripts/dist_common.py",
    "scripts/generate-third-party-notices.py",
    "scripts/deterministic-archive.py",
    "scripts/release_semver.py",
    "scripts/write-package-metadata.py",
)
SOURCE_MANIFEST_DIRS = ("src", "vendor", "assets")
SOURCE_MANIFEST_SKIP_DIRS = {".git", "target", "__pycache__", ".DS_Store"}


def fail(message: str) -> "NoReturn":  # type: ignore[name-defined]
    raise SystemExit(f"error: {message}")


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def canonical_json_bytes(value: object) -> bytes:
    """UTF-8 JSON with sorted keys and no insignificant whitespace."""
    text = json.dumps(
        value,
        ensure_ascii=False,
        sort_keys=True,
        separators=(",", ":"),
        allow_nan=False,
    )
    return text.encode("utf-8") + b"\n"


def write_canonical_json(path: Path, value: object) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(canonical_json_bytes(value))


def source_date_epoch(value: int | str | None = None) -> int:
    if value is None:
        value = os.environ.get("SOURCE_DATE_EPOCH")
    if value is None or (isinstance(value, str) and not value.strip()):
        return SOURCE_DATE_EPOCH_DEFAULT
    try:
        epoch = int(str(value).strip())
    except ValueError as error:
        raise ValueError(f"SOURCE_DATE_EPOCH is not an integer: {value!r}") from error
    if epoch < 0:
        raise ValueError(f"SOURCE_DATE_EPOCH must not be negative: {epoch}")
    return epoch


def generated_at(epoch: int) -> str:
    """UTC RFC3339 timestamp with a trailing Z, independent of the host TZ."""
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(epoch))


def archive_sidecar_path(archive: Path) -> Path:
    return archive.with_name(archive.name + ".sha256")


def sidecar_text(digest: str, archive_name: str) -> str:
    return f"{digest}  {archive_name}\n"


def write_archive_sidecar(archive: Path, digest: str) -> Path:
    sidecar = archive_sidecar_path(archive)
    sidecar.write_text(sidecar_text(digest, archive.name), encoding="ascii")
    return sidecar


def read_archive_sidecar(archive: Path) -> tuple[str, str]:
    sidecar = archive_sidecar_path(archive)
    try:
        line = sidecar.read_text(encoding="ascii").strip()
    except OSError as error:
        raise ValueError(f"archive checksum sidecar is missing or unreadable: {sidecar} ({error})") from error
    match = re.fullmatch(r"([0-9a-fA-F]{64})[ \t]+(\S+)", line)
    if match is None:
        raise ValueError(f"archive checksum sidecar is malformed: {sidecar}")
    digest, name = match.group(1).lower(), match.group(2)
    if name != archive.name:
        raise ValueError(
            f"archive checksum sidecar names {name!r}, expected {archive.name!r}"
        )
    return digest, name


def _iter_manifest_paths(root: Path) -> list[Path]:
    paths: list[Path] = []
    for relative in SOURCE_MANIFEST_FILES:
        path = root / relative
        if path.is_file():
            paths.append(path)
    for directory in SOURCE_MANIFEST_DIRS:
        base = root / directory
        if not base.is_dir():
            continue
        for dirpath, dirnames, filenames in os.walk(base):
            dirnames[:] = sorted(
                name for name in dirnames if name not in SOURCE_MANIFEST_SKIP_DIRS
            )
            for name in sorted(filenames):
                if name in SOURCE_MANIFEST_SKIP_DIRS:
                    continue
                path = Path(dirpath) / name
                if path.is_file() and not path.is_symlink():
                    paths.append(path)
    return sorted(set(paths), key=lambda item: item.relative_to(root).as_posix())


def source_manifest(root: Path) -> dict[str, object]:
    root = root.resolve()
    files = []
    for path in _iter_manifest_paths(root):
        relative = path.relative_to(root).as_posix()
        files.append(
            {
                "path": relative,
                "sha256": sha256_file(path),
                "size": path.stat().st_size,
            }
        )
    return {"schema": "inkling-source-manifest/v1", "files": files}


def source_manifest_sha256(root: Path) -> str:
    return sha256_bytes(canonical_json_bytes(source_manifest(root)))


def compiled_profile_markers(binary: Path) -> set[str]:
    markers: set[str] = set()
    carry = b""
    with binary.open("rb") as source:
        while chunk := source.read(1024 * 1024):
            data = carry + chunk
            for match in COMPILED_PROFILE_RE.finditer(data):
                markers.add(match.group(0).decode("ascii"))
            carry = data[-256:]
    return markers


def single_compiled_profile_marker(binary: Path) -> str:
    markers = sorted(compiled_profile_markers(binary))
    if not markers:
        raise ValueError(
            "no compiled profile marker found in the packaged binary; "
            "rebuild with the current build.rs and src/main.rs"
        )
    if len(markers) > 1:
        raise ValueError(
            "packaged binary contains conflicting compiled profile markers: "
            + ", ".join(markers)
        )
    return markers[0]


def normalize_mode(mode: int, *, directory: bool) -> int:
    if directory:
        return 0o755
    if mode & 0o111:
        return 0o755
    return 0o644


def normalized_members(source: Path, prefix: str) -> list[tuple[str, Path | None, int]]:
    """Return sorted (archive-name, path-or-None-for-dir, normalized-mode)."""
    source = source.resolve()
    if not prefix or "/" in prefix or "\\" in prefix or prefix in (".", ".."):
        raise ValueError(f"invalid archive prefix: {prefix!r}")
    members: list[tuple[str, Path | None, int]] = [(prefix, None, 0o755)]
    for dirpath, dirnames, filenames in os.walk(source):
        dirnames[:] = sorted(name for name in dirnames if name not in SOURCE_MANIFEST_SKIP_DIRS)
        relative_dir = Path(dirpath).relative_to(source)
        for name in dirnames:
            path = Path(dirpath) / name
            relative = (relative_dir / name).as_posix()
            members.append((f"{prefix}/{relative}", None, 0o755))
        for name in sorted(filenames):
            if name in SOURCE_MANIFEST_SKIP_DIRS:
                continue
            path = Path(dirpath) / name
            if path.is_symlink():
                raise ValueError(f"refusing to archive symlink: {path}")
            relative = (relative_dir / name).as_posix()
            mode = normalize_mode(stat.S_IMODE(path.stat().st_mode), directory=False)
            members.append((f"{prefix}/{relative}", path, mode))
    return sorted(members, key=lambda item: item[0])


def _relative_member_path(group_root: str, group_name: str, member: str) -> str:
    """Join archive layout parts with POSIX separators, dropping empty parts."""
    parts = [part for part in (group_root, group_name, member) if part]
    return str(PurePosixPath(*parts))


def disclosure_member_path(platform: str, filename: str) -> str:
    directory = DISCLOSURE_DIRS[platform]
    return _relative_member_path("", directory, filename)


def package_metadata_path(platform: str) -> str:
    return disclosure_member_path(platform, "PACKAGE_METADATA.json")
