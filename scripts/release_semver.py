#!/usr/bin/env python3
"""Use the Cargo package version consistently in releases and native bundles."""

from __future__ import annotations

import argparse
import re
import sys
from dataclasses import dataclass
from pathlib import Path

_NUMBER = r"(?:0|[1-9][0-9]*)"
_RELEASE = re.compile(
    rf"(?P<core>{_NUMBER}\.{_NUMBER}\.{_NUMBER})"
    r"(?:-(?P<prerelease>(?P<channel>alpha|beta|rc)(?:\.[0-9A-Za-z-]+)*))?"
)
_ARTIFACT = re.compile(r"[A-Za-z0-9](?:[A-Za-z0-9._+-]{0,78}[A-Za-z0-9])?")
_WINDOWS_RESERVED = re.compile(r"CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9]", re.IGNORECASE)
_MACOS_BUILD = re.compile(r"[1-9][0-9]{0,3}(?:\.(?:0|[1-9][0-9]?)){0,2}")
_COMPILED_VERSION = re.compile(rb"INKLING_COMPILED_VERSION_V1;version=([A-Za-z0-9.-]{1,80});end")
_COMPILED_UPDATES = re.compile(rb"INKLING_COMPILED_UPDATES_V1;enabled=(yes|no);end")
PACKAGE_MODES = ("trial", "public-release")
_ARCHITECTURES = {
    "linux": "x86_64",
    "macos": "arm64",
    "windows": "x64",
}


@dataclass(frozen=True)
class ReleaseVersion:
    full: str
    core: str
    prerelease: str | None
    channel: str

    def windows_parts(self) -> tuple[int, int, int, int]:
        major, minor, patch = (int(part) for part in self.core.split("."))
        if max(major, minor, patch) > 65535:
            raise ValueError("the Windows version resource limits each core component to 65535")
        return major, minor, patch, 0


def parse_release_version(version: str) -> ReleaseVersion:
    match = _RELEASE.fullmatch(version)
    if match is None:
        raise ValueError(
            f"invalid release version {version!r}; expected X.Y.Z or X.Y.Z-alpha/beta/rc"
            " with optional dot identifiers, without a leading v or +build metadata"
        )
    core = match["core"]
    prerelease = match["prerelease"]
    max_u64 = "18446744073709551615"
    if any((len(part), part) > (len(max_u64), max_u64) for part in core.split(".")):
        raise ValueError(f"release version core exceeds Cargo's integer range: {version!r}")
    if prerelease and any(
        len(part) > 1 and part.startswith("0") and part.isdigit()
        for part in prerelease.split(".")
    ):
        raise ValueError(f"numeric prerelease identifiers cannot have leading zeros: {version!r}")
    return ReleaseVersion(version, core, prerelease, match["channel"] or "stable")


def package_version(repo: Path) -> str:
    text = (repo / "Cargo.toml").read_text(encoding="utf-8")
    # Keep Python 3.9 support without adding a TOML dependency to packaging.
    # Cargo already parses and validates the manifest for the build.
    package = re.search(r"(?ms)^[ \t]*\[package\][ \t]*(?:#[^\n]*)?\n(.*?)(?=^[ \t]*\[|\Z)", text)
    if package is None:
        raise ValueError("Cargo.toml has no [package] section")
    version = re.search(
        r"""(?m)^[ \t]*version[ \t]*=[ \t]*(["'])([^"'\r\n]+)\1[ \t]*(?:#.*)?$""",
        package.group(1),
    )
    if version is None:
        raise ValueError("Cargo.toml has no literal package version")
    return parse_release_version(version.group(2)).full


def matching_package_version(repo: Path, expected: str | None) -> ReleaseVersion:
    compiled = package_version(repo)
    if expected and expected != compiled:
        raise ValueError(f"requested version {expected!r} differs from Cargo.toml version {compiled!r}")
    return parse_release_version(compiled)


def artifact_stem(platform: str, version: str, name: str | None = None) -> str:
    parse_release_version(version)
    suffix = ".tar.gz" if platform == "linux" else ".zip"
    base = name or f"Inkling-{version}-{platform}-{_ARCHITECTURES[platform]}"
    if base.endswith(suffix):
        base = base[:-len(suffix)]
    if (
        _ARTIFACT.fullmatch(base) is None
        or ".." in base
        or _WINDOWS_RESERVED.fullmatch(base.split(".", 1)[0]) is not None
    ):
        raise ValueError(f"invalid artifact name: {base!r}")
    return base


def macos_build_number(value: str) -> str:
    if _MACOS_BUILD.fullmatch(value) is None:
        raise ValueError(
            "CFBundleVersion must contain one to three decimal components: "
            "a positive first component of up to four digits and optional components of up to two digits"
        )
    return value


def compiled_markers(binary: Path, pattern: re.Pattern[bytes]) -> set[bytes]:
    markers: set[bytes] = set()
    tail = b""
    with binary.open("rb") as source:
        while chunk := source.read(1024 * 1024):
            window = tail + chunk
            markers.update(pattern.findall(window))
            tail = window[-128:]
    return markers


def verify_compiled_version(binary: Path, expected: str) -> None:
    versions = {match.decode("ascii") for match in compiled_markers(binary, _COMPILED_VERSION)}
    if versions != {expected}:
        raise ValueError(f"{binary.name} has compiled versions {sorted(versions)!r}, expected {expected!r}; rebuild it")


def compiled_updates(binary: Path, *, required: bool = False) -> bool | None:
    markers = compiled_markers(binary, _COMPILED_UPDATES)
    if len(markers) > 1:
        raise ValueError(f"{binary.name} has conflicting compiled update markers")
    if required and markers != {b"yes"}:
        raise ValueError(f"{binary.name} must be built with INKLING_RELEASE_UPDATES=1 for public release")
    return b"yes" in markers if markers else None


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    parser.add_argument("--version")
    parser.add_argument("--platform", choices=tuple(_ARCHITECTURES))
    parser.add_argument("--artifact-name")
    parser.add_argument("--build-number")
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--package-mode", choices=PACKAGE_MODES, default="trial")
    parser.add_argument("field", choices=("version", "core", "artifact", "build-number", "verify-binary"))
    args = parser.parse_args(argv)
    try:
        version = matching_package_version(args.root, args.version)
        if args.platform == "windows":
            version.windows_parts()
        if args.field == "artifact":
            if args.platform is None:
                parser.error("--platform is required for the artifact field")
            value = artifact_stem(args.platform, version.full, args.artifact_name)
        elif args.field == "build-number":
            if args.build_number is None:
                parser.error("--build-number is required for the build-number field")
            value = macos_build_number(args.build_number)
        elif args.field == "verify-binary":
            if args.binary is None:
                parser.error("--binary is required for the verify-binary field")
            verify_compiled_version(args.binary, version.full)
            compiled_updates(args.binary, required=args.package_mode == "public-release")
            return 0
        else:
            value = version.full if args.field == "version" else version.core
    except (OSError, ValueError) as error:
        print(f"release_semver.py: {error}", file=sys.stderr)
        return 1
    print(value)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
