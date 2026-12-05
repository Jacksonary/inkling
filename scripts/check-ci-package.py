#!/usr/bin/env python3
"""Verify an Inkling native package on the runner that built it.

The checks intentionally use only the archive that the repository packager
produced. They do not build or repackage, do not write to repository files, and
do not touch a user's application data directory. The unpacked executable must
carry the V1 compiled release-profile marker emitted by build.rs; Debug,
unstamped, conflicting, or unoptimized markers fail before runtime checks.
Linux installation and launcher checks use an isolated HOME/XDG_DATA_HOME.
Headless export and smoke checks snapshot the relevant desktop language
metadata to prove they leave it unchanged; real desktop integration remains a
manual acceptance item. Windows version resources are read through the native
FileVersionInfo API on Windows; other hosts keep the portable PE header and
archive/layout checks only.

The package must also contain a deterministic BUILD-INFO.txt and a
THIRD_PARTY_NOTICES.txt regenerated from Cargo.lock plus
`cargo metadata --locked`. A successful check can write an external evidence
JSON and archive SHA-256 sidecar. PE inspection is always recorded as static
metadata and never promoted to native Windows build or execution evidence.

Typical GitHub Actions use:

  python3 scripts/check-ci-package.py --platform linux \
      --archive target/linux/Inkling-0.1.0-linux-x86_64.tar.gz

  python3 scripts/check-ci-package.py --platform linux \
      --archive target/linux/Inkling-0.1.0-linux-x86_64.tar.gz \
      --smoke-only --smoke-timeout 240

For a custom package, repeat the packager's names:

  python3 scripts/check-ci-package.py --platform macos \
      --archive dist/Acme.zip --version 1.2.3 --artifact-name Acme \
      --bundle-id com.example.inkling

Staging-only packager output has artifact=none and no archive to verify. A
local verification writes evidence_scope=local and acceptance=false; CI-only
acceptance requires an exact clean Git revision matching GITHUB_SHA.

Requires Python 3.9 or newer.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import platform as host_platform
import plistlib
import re
import shutil
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import zipfile
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path, PurePosixPath
from typing import Callable, Iterable

sys.path.insert(0, str(Path(__file__).resolve().parent))

from dist_common import (  # noqa: E402
    DISCLOSURE_FILES,
    disclosure_member_path,
    package_metadata_path,
    sha256_file,
    source_manifest_sha256,
)
from release_semver import (  # noqa: E402
    artifact_stem as release_artifact_stem,
    compiled_updates,
    macos_build_number,
    matching_package_version,
    package_version,
    parse_release_version,
    verify_compiled_version,
)

ROOT = Path(__file__).resolve().parent.parent
MARKER = "inkling-ci-package-marker"
COMPILED_PROFILE_RE = re.compile(
    rb"INKLING_COMPILED_PROFILE_V1;profile=([A-Za-z0-9_-]+)"
    rb";opt_level=([A-Za-z0-9._-]+);debug=([A-Za-z]+)"
)
TITLE = "CI 包导出验收"
SMOKE_CAPABILITIES = (
    "tri-view",
    "reader",
    "undo",
    "recovery state",
    "save",
    "scan/search",
)
MACOS_BUNDLE_NAME = "Inkling"
BUILD_INFO_NAME = "BUILD-INFO.txt"
DISTRIBUTION_NAME = "DISTRIBUTION.txt"
THIRD_PARTY_NOTICES_NAME = "THIRD_PARTY_NOTICES.txt"
SPDX_SBOM_NAME = "sbom.spdx.json"
MACOS_LOCALIZATIONS = ("en", "zh-Hans")
MACOS_LOCALIZED_NAMES = {
    "en": {"CFBundleName": "Inkling", "CFBundleDisplayName": "Inkling"},
    "zh-Hans": {"CFBundleName": "轻墨", "CFBundleDisplayName": "轻墨"},
}


class CheckError(Exception):
    pass


def fail(message: str) -> None:
    raise CheckError(message)


@dataclass(frozen=True)
class Layout:
    platform: str
    archive_name: str
    root: str
    files: frozenset[str]
    binary: str


@dataclass(frozen=True)
class CommandResult:
    returncode: int
    output: str


def expected_layout(
    platform: str, version: str, artifact_name: str | None = None, *, notarized: bool = False
) -> Layout:
    if platform not in ("macos", "linux", "windows"):
        fail(f"unsupported platform: {platform}")
    try:
        base = release_artifact_stem(platform, version, artifact_name)
    except ValueError as error:
        fail(str(error))
    if platform == "macos":
        return Layout(
            platform=platform,
            archive_name=f"{base}.zip",
            root="Inkling.app",
            files=frozenset(
                {
                    "Contents/Info.plist",
                    "Contents/PkgInfo",
                    "Contents/MacOS/Inkling",
                    "Contents/Resources/Inkling.icns",
                    "Contents/Resources/DISTRIBUTION.txt",
                    "Contents/Resources/THIRD_PARTY_NOTICES.txt",
                    "Contents/Resources/sbom.spdx.json",
                    "Contents/Resources/PACKAGE_METADATA.json",
                    "Contents/Resources/en.lproj/InfoPlist.strings",
                    "Contents/Resources/zh-Hans.lproj/InfoPlist.strings",
                    "Contents/_CodeSignature/CodeResources",
                    "Contents/Resources/BUILD-INFO.txt",
                    *({"Contents/CodeResources"} if notarized else ()),
                }
            ),
            binary="Contents/MacOS/Inkling",
        )
    if platform == "linux":
        return Layout(
            platform=platform,
            archive_name=f"{base}.tar.gz",
            root=base,
            files=frozenset(
                {
                    "bin/inkling",
                    "BUILD-INFO.txt",
                    "DISTRIBUTION.txt",
                    "share/doc/inkling/THIRD_PARTY_NOTICES.txt",
                    "share/doc/inkling/sbom.spdx.json",
                    "share/doc/inkling/PACKAGE_METADATA.json",
                    "install.sh",
                    "README.txt",
                    "share/applications/local.inkling.app.desktop",
                    *(
                        f"share/icons/hicolor/{size}x{size}/apps/inkling.png"
                        for size in (16, 24, 32, 48, 64, 128, 256, 512)
                    ),
                }
            ),
            binary="bin/inkling",
        )
    if platform == "windows":
        return Layout(
            platform=platform,
            archive_name=f"{base}.zip",
            root=base,
            files=frozenset(
                {
                    "BUILD-INFO.txt",
                    "DISTRIBUTION.txt",
                    "Inkling.exe",
                    "README.txt",
                    "THIRD_PARTY_NOTICES.txt",
                    "sbom.spdx.json",
                    "PACKAGE_METADATA.json",
                }
            ),
            binary="Inkling.exe",
        )
    fail(f"unsupported platform: {platform}")
    raise AssertionError("unreachable")


def expected_directories(layout: Layout) -> frozenset[str]:
    directories = {layout.root}
    if layout.platform == "macos":
        directories.add(str(PurePosixPath(layout.root, "Contents/Resources")))
    for relative in layout.files:
        member = PurePosixPath(layout.root, relative)
        for parent in member.parents:
            text = str(parent)
            if text != ".":
                directories.add(text)
    return frozenset(directories)


def normalize_member(name: str, *, is_directory: bool) -> str:
    text = name.replace("\\", "/")
    while text.endswith("/"):
        text = text[:-1]
    if not text:
        fail("archive contains an empty member name")
    path = PurePosixPath(text)
    if path.is_absolute():
        fail(f"archive contains an absolute member path: {name!r}")
    parts = path.parts
    if any(part in ("", ".", "..") for part in parts):
        fail(f"archive contains an unsafe member path: {name!r}")
    if ":" in parts[0]:
        fail(f"archive contains a drive-qualified member path: {name!r}")
    if not is_directory and name.replace("\\", "/").endswith("/"):
        fail(f"archive member is marked as both file and directory: {name!r}")
    return str(path)


def validate_member_names(
    layout: Layout,
    files: Iterable[str],
    directories: Iterable[str],
) -> None:
    actual_files = list(files)
    actual_dirs = list(directories)
    if len(set(actual_files)) != len(actual_files):
        fail("archive contains duplicate file entries")
    if len(set(actual_dirs)) != len(actual_dirs):
        fail("archive contains duplicate directory entries")
    overlap = set(actual_files) & set(actual_dirs)
    if overlap:
        fail("archive lists the same path as both file and directory: " + ", ".join(sorted(overlap)))

    expected_files = {str(PurePosixPath(layout.root, relative)) for relative in layout.files}
    allowed_dirs = set(expected_directories(layout))
    missing = sorted(expected_files - set(actual_files))
    extra = sorted(set(actual_files) - expected_files)
    extra_dirs = sorted(set(actual_dirs) - allowed_dirs)
    if missing or extra or extra_dirs:
        details: list[str] = []
        if missing:
            details.append("missing files: " + ", ".join(missing))
        if extra:
            details.append("unexpected files: " + ", ".join(extra))
        if extra_dirs:
            details.append("unexpected directories: " + ", ".join(extra_dirs))
        fail("archive contents do not match the packager layout; " + "; ".join(details))
    if not expected_files:
        fail("archive layout is empty")


def safe_destination(root: Path, member: str) -> Path:
    destination = root.joinpath(*PurePosixPath(member).parts)
    resolved_root = root.resolve()
    resolved = destination.resolve()
    if resolved != resolved_root and resolved_root not in resolved.parents:
        fail(f"archive member escapes the extraction directory: {member!r}")
    return destination


def _zip_mode(info: zipfile.ZipInfo) -> int:
    return (info.external_attr >> 16) & 0o170000


def _zip_is_directory(info: zipfile.ZipInfo) -> bool:
    return (
        info.is_dir()
        or info.filename.endswith(("/", "\\"))
        or stat.S_ISDIR(_zip_mode(info))
    )


def _zip_is_symlink(info: zipfile.ZipInfo) -> bool:
    return stat.S_ISLNK(_zip_mode(info))


def _write_extracted_file(source, destination: Path, mode: int) -> None:
    destination.parent.mkdir(parents=True, exist_ok=True)
    with destination.open("wb") as output:
        shutil.copyfileobj(source, output)
    if os.name != "nt":
        os.chmod(destination, mode & 0o777 or 0o644)


def extract_zip(archive: Path, destination: Path, layout: Layout) -> None:
    with zipfile.ZipFile(archive) as bundle:
        files: list[str] = []
        directories: list[str] = []
        for info in bundle.infolist():
            is_directory = _zip_is_directory(info)
            member = normalize_member(info.filename, is_directory=is_directory)
            if is_directory:
                directories.append(member)
            else:
                if _zip_is_symlink(info):
                    fail(f"archive contains a symlink: {info.filename!r}")
                files.append(member)
        validate_member_names(layout, files, directories)
        for info in bundle.infolist():
            is_directory = _zip_is_directory(info)
            member = normalize_member(info.filename, is_directory=is_directory)
            target = safe_destination(destination, member)
            if is_directory:
                target.mkdir(parents=True, exist_ok=True)
                continue
            mode = (info.external_attr >> 16) & 0o777
            with bundle.open(info) as source:
                _write_extracted_file(source, target, mode)


def extract_tar(archive: Path, destination: Path, layout: Layout) -> None:
    with tarfile.open(archive, mode="r:gz") as bundle:
        files: list[str] = []
        directories: list[str] = []
        for member in bundle.getmembers():
            if member.isdir():
                member_type_directory = True
            elif member.isfile():
                member_type_directory = False
            else:
                fail(f"archive contains an unsupported entry type: {member.name!r}")
            name = normalize_member(member.name, is_directory=member_type_directory)
            if member_type_directory:
                directories.append(name)
            else:
                files.append(name)
        validate_member_names(layout, files, directories)
        for member in bundle.getmembers():
            name = normalize_member(member.name, is_directory=member.isdir())
            target = safe_destination(destination, name)
            if member.isdir():
                target.mkdir(parents=True, exist_ok=True)
                if os.name != "nt":
                    os.chmod(target, member.mode & 0o777 or 0o755)
                continue
            extracted = bundle.extractfile(member)
            if extracted is None:
                fail(f"could not read archive member: {member.name!r}")
            with extracted:
                _write_extracted_file(extracted, target, member.mode)


def extract_archive(archive: Path, destination: Path, layout: Layout) -> None:
    destination.mkdir(parents=True, exist_ok=True)
    if layout.platform == "linux":
        if not archive.name.endswith(".tar.gz"):
            fail(f"Linux package must be a .tar.gz archive: {archive.name}")
        extract_tar(archive, destination, layout)
        return
    if not archive.name.endswith(".zip"):
        fail(f"{layout.platform} package must be a .zip archive: {archive.name}")
    extract_zip(archive, destination, layout)

    binary = destination / layout.root / layout.binary
    if os.name != "nt":
        os.chmod(binary, 0o755)


def run_command(
    command: list[str],
    *,
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
    timeout: float,
) -> CommandResult:
    merged = os.environ.copy()
    if env:
        merged.update(env)
    try:
        completed = subprocess.run(
            command,
            cwd=cwd,
            env=merged,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
        )
    except subprocess.TimeoutExpired as error:
        output = error.stdout or ""
        if isinstance(output, bytes):
            output = output.decode("utf-8", "replace")
        return CommandResult(
            returncode=124,
            output=output + f"\nTIMEOUT after {timeout:g}s\n",
        )
    except OSError as error:
        return CommandResult(returncode=127, output=f"{error}\n")
    return CommandResult(completed.returncode, completed.stdout or "")


def last_lines(text: str, count: int = 20) -> str:
    lines = [line for line in text.strip().splitlines() if line.strip()]
    return "\n".join(lines[-count:])


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def verify_archive_sidecar(archive: Path) -> str:
    """Require a detached <archive>.sha256 and compare it to the archive bytes."""
    sidecar = archive.with_name(archive.name + ".sha256")
    try:
        line = sidecar.read_text(encoding="ascii").strip()
    except OSError as error:
        fail(f"archive checksum sidecar is missing or unreadable: {sidecar} ({error})")
    match = re.fullmatch(r"([0-9a-fA-F]{64})[ \t]+(\S+)", line)
    if match is None:
        fail(f"archive checksum sidecar is malformed: {sidecar}")
    expected, name = match.group(1).lower(), match.group(2)
    if name != archive.name:
        fail(
            f"archive checksum sidecar names {name!r}, expected {archive.name!r}"
        )
    actual = sha256(archive)
    if actual != expected:
        fail(
            f"archive checksum sidecar mismatch for {archive.name}: "
            f"sidecar={expected}, actual={actual}"
        )
    return actual


def _read_json(path: Path, label: str) -> dict[str, object]:
    try:
        value = json.loads(path.read_text(encoding="utf-8"))
    except OSError as error:
        fail(f"could not read {label} {path}: {error}")
    except json.JSONDecodeError as error:
        fail(f"{label} {path} is not valid JSON: {error}")
    if not isinstance(value, dict):
        fail(f"{label} {path} is not a JSON object")
    return value


def verify_package_disclosures(
    root: Path,
    layout: Layout,
    version: str,
    marker: str,
    archive_name: str,
    *,
    regenerate: Callable[[int, Path], dict[str, bytes]] | None = None,
) -> dict[str, object]:
    """Verify notices, SBOM, source/binary bindings, and disclosure digests."""
    metadata_path = root.joinpath(*PurePosixPath(package_metadata_path(layout.platform)).parts)
    metadata = _read_json(metadata_path, "package metadata")
    if metadata.get("schema") != "inkling-package-metadata/v1":
        fail(f"package metadata schema is {metadata.get('schema')!r}, expected inkling-package-metadata/v1")
    if metadata.get("platform") != layout.platform:
        fail(f"package metadata platform is {metadata.get('platform')!r}, expected {layout.platform!r}")
    if metadata.get("version") != version:
        fail(f"package metadata version is {metadata.get('version')!r}, expected {version!r}")

    expected_source = source_manifest_sha256(ROOT)
    if metadata.get("source_manifest_sha256") != expected_source:
        fail(
            "candidate source manifest digest differs from the checked-out source: "
            f"package={metadata.get('source_manifest_sha256')!r}, source={expected_source!r}"
        )
    if metadata.get("profile_marker") != marker:
        fail(
            "package metadata profile marker differs from the compiled binary: "
            f"metadata={metadata.get('profile_marker')!r}, binary={marker!r}"
        )

    archive_block = metadata.get("archive")
    if not isinstance(archive_block, dict):
        fail("package metadata has no archive object")
    if archive_block.get("name") != archive_name:
        fail(f"package metadata archive name is {archive_block.get('name')!r}, expected {archive_name!r}")
    if archive_block.get("sha256_sidecar") != archive_name + ".sha256":
        fail(
            "package metadata does not name the detached archive checksum sidecar "
            f"{archive_name + '.sha256'!r}"
        )

    disclosure_files = metadata.get("disclosure_files")
    if not isinstance(disclosure_files, dict):
        fail("package metadata has no disclosure_files object")
    expected_relative = {name: disclosure_member_path(layout.platform, name) for name in DISCLOSURE_FILES}
    if set(disclosure_files) != set(DISCLOSURE_FILES):
        fail(
            "package metadata disclosure file set differs: "
            f"{sorted(disclosure_files)} != {sorted(DISCLOSURE_FILES)}"
        )

    notices_path = root.joinpath(*PurePosixPath(expected_relative["THIRD_PARTY_NOTICES.txt"]).parts)
    sbom_path = root.joinpath(*PurePosixPath(expected_relative["sbom.spdx.json"]).parts)
    for name, path in (
        ("THIRD_PARTY_NOTICES.txt", notices_path),
        ("sbom.spdx.json", sbom_path),
    ):
        if not path.is_file():
            fail(f"archive is missing disclosure file {name}")
        actual = sha256(path)
        if disclosure_files.get(name) != actual:
            fail(
                f"{name} was modified after package metadata was written: "
                f"metadata={disclosure_files.get(name)!r}, actual={actual!r}"
            )

    try:
        notices = notices_path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as error:
        fail(f"could not read THIRD_PARTY_NOTICES.txt: {error}")
    required_notice_text = (
        "INKLING THIRD-PARTY NOTICES",
        "ROOT PROJECT LICENSE: OWNER DECISION REQUIRED",
        f"Candidate source manifest SHA-256: {expected_source}",
        "KaTeX fonts",
        "Mermaid",
        "path:vendor/zorite-editor",
    )
    missing = [text for text in required_notice_text if text not in notices]
    if missing:
        fail("THIRD_PARTY_NOTICES.txt is missing required facts: " + ", ".join(missing))

    sbom = _read_json(sbom_path, "SPDX SBOM")
    if sbom.get("spdxVersion") != "SPDX-2.3":
        fail(f"SBOM spdxVersion is {sbom.get('spdxVersion')!r}, expected SPDX-2.3")
    if sbom.get("dataLicense") != "CC0-1.0":
        fail(f"SBOM dataLicense is {sbom.get('dataLicense')!r}, expected CC0-1.0")
    if sbom.get("SPDXID") != "SPDXRef-DOCUMENT":
        fail("SBOM document SPDXID is not SPDXRef-DOCUMENT")
    creation = sbom.get("creationInfo")
    if not isinstance(creation, dict) or creation.get("created") != metadata.get("generated_at"):
        fail("SBOM creation timestamp does not match package metadata")
    if expected_source not in str(sbom.get("documentNamespace", "")):
        fail("SBOM document namespace does not embed the candidate source manifest digest")

    packages = sbom.get("packages")
    if not isinstance(packages, list) or not packages:
        fail("SBOM has no packages")
    identifiers = [package.get("SPDXID") for package in packages if isinstance(package, dict)]
    if len(identifiers) != len(packages) or any(not isinstance(item, str) for item in identifiers):
        fail("SBOM contains a package without a string SPDXID")
    if identifiers != sorted(identifiers):
        fail("SBOM packages are not sorted by SPDXID")
    if len(set(identifiers)) != len(identifiers):
        fail("SBOM contains duplicate SPDXIDs")
    component_count = metadata.get("component_count")
    if not isinstance(component_count, int) or component_count < 1:
        fail("package metadata has no positive component_count")
    if len(packages) != component_count + 1:
        fail(
            f"SBOM has {len(packages)} packages; expected component_count + root = "
            f"{component_count + 1}"
        )
    roots = [
        package
        for package in packages
        if isinstance(package, dict) and package.get("name") == "inkling"
    ]
    if len(roots) != 1:
        fail("SBOM must contain exactly one root 'inkling' package")
    if roots[0].get("versionInfo") != version:
        fail("SBOM root package version does not match the packaged product version")
    if roots[0].get("licenseDeclared") != "NOASSERTION":
        fail("SBOM root package must record licenseDeclared=NOASSERTION until the owner decides")
    for package in packages:
        if not isinstance(package, dict):
            fail("SBOM packages must be JSON objects")
        for field in ("SPDXID", "name", "licenseDeclared", "downloadLocation"):
            if not package.get(field):
                fail(f"SBOM package {package.get('SPDXID')!r} is missing {field}")
        if package.get("filesAnalyzed") is not False:
            fail(f"SBOM package {package.get('SPDXID')!r} must set filesAnalyzed=false")
    if not any(package.get("name") == "KaTeX fonts" for package in packages):
        fail("SBOM does not include the embedded KaTeX font package")
    if not any(package.get("name") == "Mermaid" for package in packages):
        fail("SBOM does not include the Mermaid attribution package")

    if regenerate is not None:
        epoch = metadata.get("source_date_epoch")
        if not isinstance(epoch, int):
            fail("package metadata source_date_epoch is not an integer")
        with tempfile.TemporaryDirectory(prefix="inkling-disclosure-regen-") as temporary:
            expected = regenerate(epoch, Path(temporary))
        for name in DISCLOSURE_FILES:
            if name not in expected:
                fail(f"disclosure regeneration did not produce {name}")
            packaged = (notices_path if name == "THIRD_PARTY_NOTICES.txt" else sbom_path).read_bytes()
            if expected[name] != packaged:
                fail(
                    f"{name} in the archive does not match deterministic regeneration from "
                    "the checked-out source; the disclosure was edited or generated from "
                    "different inputs"
                )
    return metadata




def read_key_values(path: Path) -> dict[str, str]:
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as error:
        fail(f"could not read {path.name}: {error}")
    values: dict[str, str] = {}
    for line_number, line in enumerate(text.splitlines(), 1):
        if not line or line.startswith("#"):
            continue
        if "=" not in line:
            # Human-readable headings and explanatory lines are allowed around
            # the machine-checked fields.
            continue
        key, value = line.split("=", 1)
        if re.fullmatch(r"[A-Za-z0-9_]+", key) is None:
            continue
        if value == "":
            fail(f"{path.name}:{line_number} has an empty value for {key}")
        if key in values:
            fail(f"{path.name}:{line_number} has a duplicate key")
        values[key] = value
    return values


def read_selected_values(path: Path, names: set[str]) -> dict[str, str]:
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as error:
        fail(f"could not read {path.name}: {error}")
    values: dict[str, str] = {}
    for line in text.splitlines():
        if "=" not in line:
            continue
        key, value = line.split("=", 1)
        if key not in names:
            continue
        if not value or key in values:
            fail(f"{path.name} has an empty or duplicate {key}")
        values[key] = value
    missing = sorted(names - values.keys())
    if missing:
        fail(f"{path.name} is missing fields: " + ", ".join(missing))
    return values


def validate_spdx_document(document: object) -> dict[str, object]:
    if not isinstance(document, dict):
        fail("SPDX SBOM is not a JSON object")
    required = {
        "SPDXID",
        "spdxVersion",
        "dataLicense",
        "name",
        "documentNamespace",
        "creationInfo",
        "documentDescribes",
        "packages",
        "relationships",
    }
    missing = sorted(required - document.keys())
    if missing:
        fail("SPDX SBOM is missing: " + ", ".join(missing))
    if document["spdxVersion"] != "SPDX-2.3" or document["dataLicense"] != "CC0-1.0":
        fail("SPDX version or data license is invalid")
    packages = document["packages"]
    if not isinstance(packages, list) or not packages:
        fail("SPDX SBOM contains no packages")
    ids = [package.get("SPDXID") if isinstance(package, dict) else None for package in packages]
    if not all(isinstance(value, str) and value.startswith("SPDXRef-Package-") for value in ids):
        fail("SPDX package identifier is invalid")
    if len(ids) != len(set(ids)):
        fail("SPDX package identifiers are not unique")
    described = document["documentDescribes"]
    if not isinstance(described, list) or not described or any(value not in ids for value in described):
        fail("SPDX documentDescribes does not reference a package")
    valid_ids = set(ids) | {"SPDXRef-DOCUMENT"}
    relationships = document["relationships"]
    if not isinstance(relationships, list):
        fail("SPDX relationships are invalid")
    for relationship in relationships:
        if not isinstance(relationship, dict):
            fail("SPDX relationship is not an object")
        if (
            relationship.get("spdxElementId") not in valid_ids
            or relationship.get("relatedSpdxElement") not in valid_ids
            or not relationship.get("relationshipType")
        ):
            fail("SPDX relationship references an unknown identifier")
    for package in packages:
        assert isinstance(package, dict)
        for field in ("name", "licenseConcluded", "licenseDeclared", "copyrightText"):
            if not isinstance(package.get(field), str) or not package[field]:
                fail(f"SPDX package has an invalid {field}")
    return document


def run_release_metadata(
    command: list[str], *, excludes: Iterable[str] = (), timeout: float
) -> CommandResult:
    exclude_args: list[str] = []
    for excluded in excludes:
        exclude_args.extend(("--exclude", excluded))
    return run_command(
        [
            sys.executable,
            str(ROOT / "scripts/release-metadata.py"),
            "--root",
            str(ROOT),
            *exclude_args,
            *command,
        ],
        cwd=ROOT,
        timeout=timeout,
    )


def current_source_state(excludes: Iterable[str], *, timeout: float) -> dict[str, object]:
    result = run_release_metadata(["source-state"], excludes=excludes, timeout=timeout)
    if result.returncode != 0:
        fail("could not inspect the current source set\n" + last_lines(result.output))
    try:
        value = json.loads(result.output)
    except json.JSONDecodeError as error:
        fail(f"source-state returned invalid JSON: {error}")
    if not isinstance(value, dict):
        fail("source-state did not return a JSON object")
    return value


def disclosure_inventory_counts(notices: bytes, component_count: int) -> dict[str, str]:
    """Count inventory components, not the deduplicated license text records."""
    inventory = notices.partition(b"\nCOMPONENT INVENTORY\n")[2].partition(b"\nLICENSE TEXTS\n")[0]
    entries = re.split(rb"(?m)^\[[0-9]+\] ", inventory)[1:]
    if len(entries) != component_count:
        fail("notice inventory does not match the SPDX component count")
    cargo = cargo_with_text = assets = assets_without_license = 0
    for entry in entries:
        kind = re.search(rb"(?m)^    Kind: ([a-z-]+)$", entry)
        license_value = re.search(rb"(?m)^    Normalized SPDX: (.+)$", entry)
        license_text = re.search(rb"(?m)^    License texts: (.+)$", entry)
        if kind is None or license_value is None or license_text is None:
            fail("notice inventory component is missing required license information")
        if kind[1] == b"cargo":
            cargo += 1
            cargo_with_text += int(license_text[1].startswith(b"LT-"))
        elif kind[1] in (b"logical", b"project-asset"):
            assets += 1
            assets_without_license += int(license_value[1] == b"NOASSERTION")
    return {
        "license_text_package_count": str(cargo),
        "license_text_present_package_count": str(cargo_with_text),
        "license_text_missing_count": str(cargo - cargo_with_text),
        "asset_count": str(assets),
        "asset_license_not_declared_count": str(assets_without_license),
    }


def verify_release_metadata(
    root: Path,
    layout: Layout,
    version: str,
    bundle_id: str,
    *,
    work: Path,
    expected_source_revision: str | None,
    timeout: float,
    require_macos_notarization: bool = False,
    require_windows_signature: bool = False,
    package_mode: str = "trial",
) -> tuple[dict[str, str], dict[str, object], dict[str, str], dict[str, object]]:
    build_info_relative = (
        f"Contents/Resources/{BUILD_INFO_NAME}"
        if layout.platform == "macos"
        else BUILD_INFO_NAME
    )
    info = read_key_values(root / build_info_relative)
    required = {
        "schema",
        "product",
        "version",
        "platform",
        "architecture",
        "artifact",
        "artifact_kind",
        "package_mode",
        "binary_relative",
        "source_tree_sha256",
        "source_set",
        "source_excludes",
        "source_revision",
        "source_state",
        "source_verifiable",
        "build_id",
        "build_host",
        "rustc",
        "python",
        "evidence_scope",
        "acceptance_eligible",
        "bundle_id",
        "sbom_sha256",
        "sbom_package_count",
        "code_signing",
        "notarized",
    }
    missing = sorted(required - info.keys())
    if missing:
        fail(f"{BUILD_INFO_NAME} is missing fields: " + ", ".join(missing))
    expected_bundle_id = bundle_id if layout.platform == "macos" else "not-applicable"
    code_signing = {
        "macos": "developer-id" if require_macos_notarization else "ad-hoc",
        "linux": "none",
        "windows": "authenticode" if require_windows_signature else "none",
    }[layout.platform]
    apple_notarization = "yes" if require_macos_notarization else "no"
    expected = {
        "schema": "1",
        "product": "Inkling",
        "version": version,
        "platform": layout.platform,
        "architecture": {"macos": "arm64", "linux": "x86_64", "windows": "x64"}[layout.platform],
        "artifact": layout.archive_name,
        "artifact_kind": "archive",
        "package_mode": package_mode,
        "binary_relative": layout.binary,
        "bundle_id": expected_bundle_id,
        "code_signing": code_signing,
        "notarized": apple_notarization if layout.platform == "macos" else "not-applicable",
    }
    mismatches = [
        f"{key}={info.get(key)!r}, expected {value!r}"
        for key, value in expected.items()
        if info.get(key) != value
    ]
    if mismatches:
        fail(f"{BUILD_INFO_NAME} differs: " + "; ".join(mismatches))
    if re.fullmatch(r"[A-Za-z0-9._:-]{1,128}", info["build_id"]) is None:
        fail(f"{BUILD_INFO_NAME} has an invalid build id: {info['build_id']!r}")
    if not info["build_host"] or any(character.isspace() for character in info["build_host"]):
        fail(f"{BUILD_INFO_NAME} has an invalid build host: {info['build_host']!r}")
    if not info["rustc"].startswith("rustc "):
        fail(f"{BUILD_INFO_NAME} has an invalid rustc value: {info['rustc']!r}")
    if re.fullmatch(r"3\.(?:9|[1-9][0-9]+)\.[0-9]+", info["python"]) is None:
        fail(f"{BUILD_INFO_NAME} has an unsupported Python version: {info['python']!r}")
    if info["evidence_scope"] not in ("local", "ci"):
        fail(f"{BUILD_INFO_NAME} has an invalid evidence scope: {info['evidence_scope']!r}")
    if info["acceptance_eligible"] not in ("yes", "no"):
        fail(f"{BUILD_INFO_NAME} has an invalid acceptance eligibility value")
    try:
        excludes_value = json.loads(info["source_excludes"])
    except json.JSONDecodeError as error:
        fail(f"{BUILD_INFO_NAME} source_excludes is invalid JSON: {error}")
    if not isinstance(excludes_value, list) or not all(
        isinstance(value, str) for value in excludes_value
    ):
        fail(f"{BUILD_INFO_NAME} source_excludes is not a string array")
    excludes = sorted(excludes_value)
    current = current_source_state(excludes, timeout=timeout)
    current_set = current.get("source_set")
    current_hash = current.get("source_tree_sha256")
    current_revision = current.get("revision")
    current_verifiable = current.get("revision_verifiable")
    current_dirty = current.get("dirty_tracked_files")
    if current.get("source_excludes") != excludes:
        fail("current source exclusions differ from BUILD-INFO.txt")
    if info["source_set"] != current_set:
        fail(
            f"{BUILD_INFO_NAME} source set {info['source_set']!r} differs from "
            f"the current {current_set!r}"
        )
    if info["source_tree_sha256"] != current_hash:
        fail(
            f"{BUILD_INFO_NAME} source tree SHA-256 {info['source_tree_sha256']} does not match "
            f"the current source tree {current_hash}"
        )

    source_state = info["source_state"]
    revision = info["source_revision"]
    if source_state == "exact":
        if current_set != "git-tracked" or current_verifiable is not True or current_dirty is not False:
            fail("BUILD-INFO.txt claims an exact revision but the source is not clean in Git")
        if revision != current_revision or info["source_verifiable"] != "yes":
            fail("BUILD-INFO.txt exact revision does not match Git HEAD")
        if info["evidence_scope"] != "ci":
            fail("only CI evidence may claim an exact source revision")
    elif source_state == "local-clean":
        if current_set != "git-tracked" or current_verifiable is not True or current_dirty is not False:
            fail("BUILD-INFO.txt claims clean local source without matching Git state")
        if revision != current_revision or info["source_verifiable"] != "yes":
            fail("BUILD-INFO.txt local revision does not match Git HEAD")
        if info["evidence_scope"] != "local":
            fail("local-clean source state requires evidence_scope=local")
    elif source_state == "dirty":
        if current_set != "git-tracked" or current_verifiable is not True or current_dirty is not True:
            fail("BUILD-INFO.txt claims dirty source without matching Git state")
        if revision != current_revision or info["source_verifiable"] != "yes":
            fail("BUILD-INFO.txt dirty revision does not match Git HEAD")
    elif source_state == "unversioned":
        if revision != "unversioned-worktree" or info["source_verifiable"] != "no":
            fail("BUILD-INFO.txt unversioned source fields are inconsistent")
    else:
        fail(f"{BUILD_INFO_NAME} has an invalid source state: {source_state!r}")

    if expected_source_revision and revision != expected_source_revision:
        fail(
            f"{BUILD_INFO_NAME} source revision {revision!r} does not match "
            f"the required revision {expected_source_revision!r}"
        )
    ci_mode = os.environ.get("GITHUB_ACTIONS") == "true"
    if expected_source_revision and info["evidence_scope"] != "ci":
        fail("revision-checked acceptance requires evidence_scope=ci")
    if ci_mode and source_state != "exact":
        fail("CI package does not have an exact, clean Git source revision")
    expected_eligible = (
        "yes"
        if info["evidence_scope"] == "ci"
        and source_state == "exact"
        and info["source_verifiable"] == "yes"
        else "no"
    )
    if info["acceptance_eligible"] != expected_eligible:
        fail("BUILD-INFO.txt acceptance_eligible is inconsistent with source verification")

    # The committed third_party/ disclosure is the single canonical
    # notices/SBOM pair (candidate-r4's 612-component inventory). The r6
    # release-metadata script remains responsible for BUILD-INFO provenance and
    # DISTRIBUTION status; it must not generate a second, divergent notices
    # inventory beside the committed one.
    notice_relative = disclosure_member_path(layout.platform, THIRD_PARTY_NOTICES_NAME)
    sbom_relative = disclosure_member_path(layout.platform, SPDX_SBOM_NAME)
    packaged_notices = root.joinpath(*PurePosixPath(notice_relative).parts)
    sbom_path = root.joinpath(*PurePosixPath(sbom_relative).parts)
    try:
        packaged_bytes = packaged_notices.read_bytes()
    except OSError as error:
        fail(f"could not read THIRD_PARTY_NOTICES.txt: {error}")
    for text in (
        b"INKLING THIRD-PARTY NOTICES",
        b"ROOT PROJECT LICENSE: OWNER DECISION REQUIRED",
        b"KaTeX fonts",
        b"Mermaid",
        b"path:vendor/zorite-editor",
    ):
        if text not in packaged_bytes:
            fail("THIRD_PARTY_NOTICES.txt omits required fact " + text.decode())
    try:
        spdx_document = validate_spdx_document(json.loads(sbom_path.read_bytes()))
    except OSError as error:
        fail(f"could not read sbom.spdx.json: {error}")
    except json.JSONDecodeError as error:
        fail(f"packaged sbom.spdx.json is invalid JSON: {error}")
    package_count = len(spdx_document["packages"])
    if info["sbom_package_count"] != str(package_count):
        fail("BUILD-INFO.txt SPDX package count differs from sbom.spdx.json")
    if info["sbom_sha256"] != sha256(sbom_path):
        fail("BUILD-INFO.txt SPDX SHA-256 differs from sbom.spdx.json")
    described = spdx_document["documentDescribes"]
    package_by_id = {
        package["SPDXID"]: package
        for package in spdx_document["packages"]
    }
    root_packages = [package_by_id[package_id] for package_id in described]
    if len(root_packages) != 1 or root_packages[0].get("name") != "inkling":
        fail("SPDX root package is not Inkling")
    if root_packages[0].get("licenseDeclared") != "NOASSERTION":
        fail("SPDX root package must not invent a project license")
    metadata = _read_json(
        root.joinpath(*PurePosixPath(package_metadata_path(layout.platform)).parts),
        "package metadata",
    )
    license_text_count = metadata.get("license_text_count")
    component_count = metadata.get("component_count")
    if not isinstance(license_text_count, int) or license_text_count < 0:
        fail("package metadata has an invalid license_text_count")
    if not isinstance(component_count, int) or component_count < 1:
        fail("package metadata has an invalid component_count")
    if package_count != component_count + 1:
        fail("SPDX package count does not match component_count + root")
    notice_info = {
        "project_license": "NOASSERTION",
        **disclosure_inventory_counts(packaged_bytes, component_count),
    }

    distribution_relative = (
        "Contents/Resources/DISTRIBUTION.txt"
        if layout.platform == "macos"
        else "DISTRIBUTION.txt"
    )
    expected_distribution = work / f"expected-{layout.platform}-{DISTRIBUTION_NAME}"
    generated = run_release_metadata(
        [
            "distribution",
            "--platform",
            layout.platform,
            "--code-signing",
            code_signing,
            "--package-mode",
            package_mode,
            "--output",
            str(expected_distribution),
        ],
        timeout=timeout,
    )
    if generated.returncode != 0:
        fail("could not generate the distribution status\n" + last_lines(generated.output))
    distribution_path = root / distribution_relative
    try:
        if distribution_path.read_bytes() != expected_distribution.read_bytes():
            fail("packaged DISTRIBUTION.txt is not the current signing/license disclosure")
    except OSError as error:
        fail(f"could not compare distribution status: {error}")
    distribution = read_key_values(distribution_path)
    distribution_expected = {
        "platform": layout.platform,
        "package_mode": package_mode,
        "public_distribution_claim": "yes" if package_mode == "public-release" else "no",
        "code_signing": info["code_signing"],
    }
    if not distribution.get("project_license"):
        fail("DISTRIBUTION.txt does not report the project license status")
    if layout.platform == "macos":
        distribution_expected.update(
            {
                "developer_id_signed": apple_notarization,
                "hardened_runtime": apple_notarization,
                "notarized": apple_notarization,
            }
        )
    mismatches = [
        f"{key}={distribution.get(key)!r}, expected {value!r}"
        for key, value in distribution_expected.items()
        if distribution.get(key) != value
    ]
    if mismatches:
        fail("DISTRIBUTION.txt differs: " + "; ".join(mismatches))
    return info, current, notice_info, spdx_document

def read_compiled_profiles(binary: Path) -> set[str]:
    """Return exact profile markers compiled into the executable.

    The build script stamps Cargo's PROFILE/OPT_LEVEL/DEBUG values through
    rustc-env, and src/main.rs retains the resulting marker with black_box.
    Reading the executable is lightweight, needs no GUI startup, and cannot be
    satisfied by a package-side label next to a Debug binary.
    """
    profiles: set[str] = set()
    carry = b""
    try:
        with binary.open("rb") as source:
            while chunk := source.read(1024 * 1024):
                data = carry + chunk
                for match in COMPILED_PROFILE_RE.finditer(data):
                    profiles.add(match.group(0).decode("ascii"))
                # A marker is shorter than 128 bytes; keep a safe overlap for
                # the next chunk without double-counting complete markers.
                carry = data[-256:]
    except OSError as error:
        fail(f"could not read compiled profile marker from {binary}: {error}")
    return profiles


def verify_compiled_profile(binary: Path) -> str:
    """Fail closed unless the executable says Cargo built the release profile."""
    profiles = read_compiled_profiles(binary)
    if not profiles:
        fail(
            "no compiled profile marker was found in the packaged binary; "
            "rebuild with the current build.rs and src/main.rs so Debug and "
            "Release artifacts can be distinguished"
        )
    if len(profiles) > 1:
        fail(
            "packaged binary contains conflicting compiled profile markers: "
            + ", ".join(sorted(profiles))
        )
    marker = next(iter(profiles))
    match = COMPILED_PROFILE_RE.fullmatch(marker.encode("ascii"))
    assert match is not None
    profile = match.group(1).decode("ascii")
    opt_level = match.group(2).decode("ascii")
    debug = match.group(3).decode("ascii")
    if profile != "release":
        fail(
            f"packaged binary was compiled with the {profile!r} profile, "
            "expected 'release'"
        )
    if opt_level in {"0", "none"}:
        fail(
            f"packaged binary reports profile=release but opt_level={opt_level!r}; "
            "this is not an optimized release artifact"
        )
    return f"release profile (opt_level={opt_level}, debug={debug})"


def verify_archive_digest(archive: Path, expected_sha256: str | None) -> str:
    actual = sha256(archive)
    if expected_sha256 is not None and actual != expected_sha256.lower():
        fail(
            f"archive SHA-256 {actual} does not match the recorded digest "
            f"{expected_sha256.lower()}"
        )
    return actual


def snapshot_tree(root: Path) -> dict[str, str]:
    return {
        str(path.relative_to(root)): sha256(path)
        for path in sorted(root.rglob("*"))
        if path.is_file()
    }


def parse_elf_headers(data: bytes) -> tuple[int, int]:
    if len(data) < 20 or data[:4] != b"\x7fELF":
        raise ValueError("not an ELF file")
    elf_class, elf_data = data[4], data[5]
    if elf_class != 2:
        raise ValueError(f"expected a 64-bit ELF, class={elf_class}")
    if elf_data != 1:
        raise ValueError(f"expected little-endian ELF, data={elf_data}")
    file_type, machine = struct.unpack_from("<HH", data, 16)
    if file_type not in (2, 3):
        raise ValueError(f"unexpected ELF type: {file_type}")
    return file_type, machine


def parse_pe_headers(data: bytes) -> tuple[int, int, int]:
    if len(data) < 0x40 or data[:2] != b"MZ":
        raise ValueError("not a PE file")
    pe_offset = struct.unpack_from("<I", data, 0x3C)[0]
    if pe_offset + 24 > len(data) or data[pe_offset:pe_offset + 4] != b"PE\0\0":
        raise ValueError("missing PE signature")
    machine, section_count = struct.unpack_from("<HH", data, pe_offset + 4)
    optional_size = struct.unpack_from("<H", data, pe_offset + 20)[0]
    optional_offset = pe_offset + 24
    if optional_size < 70 or optional_offset + optional_size > len(data):
        raise ValueError("truncated PE optional header")
    magic = struct.unpack_from("<H", data, optional_offset)[0]
    if magic != 0x20B:
        raise ValueError(f"expected PE32+ optional header, magic=0x{magic:04x}")
    subsystem = struct.unpack_from("<H", data, optional_offset + 68)[0]
    if section_count == 0:
        raise ValueError("PE has no sections")
    return machine, subsystem, section_count


WINDOWS_VERSION_SCRIPT = r"""
$ErrorActionPreference = 'Stop'
$utf8 = New-Object System.Text.UTF8Encoding $false
$path = $env:INKLING_VERSION_FILE
if ([string]::IsNullOrEmpty($path)) { throw 'INKLING_VERSION_FILE is not set' }
$info = [System.Diagnostics.FileVersionInfo]::GetVersionInfo($path)
$result = [ordered]@{
    ProductName = $info.ProductName
    FileDescription = $info.FileDescription
    OriginalFilename = $info.OriginalFilename
    FileVersion = $info.FileVersion
    ProductVersion = $info.ProductVersion
    FileParts = @($info.FileMajorPart, $info.FileMinorPart, $info.FileBuildPart, $info.FilePrivatePart)
    ProductParts = @($info.ProductMajorPart, $info.ProductMinorPart, $info.ProductBuildPart, $info.ProductPrivatePart)
    IsPreRelease = $info.IsPreRelease
}
if ($env:INKLING_REQUIRE_AUTHENTICODE -eq '1') {
    $signature = Get-AuthenticodeSignature -LiteralPath $path
    $result.SignatureStatus = $signature.Status.ToString()
    $result.SignatureType = $signature.SignatureType.ToString()
    $result.Timestamped = $null -ne $signature.TimeStamperCertificate
    $result.PublisherThumbprint = if ($null -ne $signature.SignerCertificate) {
        $signature.SignerCertificate.Thumbprint
    } else { $null }
}
$json = $result | ConvertTo-Json -Compress
$bytes = $utf8.GetBytes($json)
$stdout = [Console]::OpenStandardOutput()
$stdout.Write($bytes, 0, $bytes.Length)
$stdout.Flush()
"""

EXPECTED_WINDOWS_VERSION_FIELDS = {
    "ProductName": "Inkling",
    "FileDescription": "Inkling",
    "OriginalFilename": "Inkling.exe",
}


def read_windows_file_version_info(
    binary: Path, *, timeout: float, require_signature: bool = False
) -> dict[str, object]:
    """Read version fields with the native Windows FileVersionInfo API.

    The PowerShell script is constant and the path travels through the
    environment, so the executable name is never evaluated as script text.
    Output is parsed as UTF-8 JSON rather than terminal-formatted stdout.
    """
    encoded = base64.b64encode(WINDOWS_VERSION_SCRIPT.encode("utf-16le")).decode("ascii")
    environment = os.environ.copy()
    environment["INKLING_VERSION_FILE"] = str(binary)
    environment["INKLING_REQUIRE_AUTHENTICODE"] = "1" if require_signature else "0"
    command = [
        "pwsh",
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-EncodedCommand",
        encoded,
    ]
    try:
        completed = subprocess.run(
            command,
            env=environment,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=timeout,
        )
    except subprocess.TimeoutExpired:
        fail(f"Windows FileVersionInfo query timed out after {timeout:g}s")
    except OSError as error:
        fail(f"Windows FileVersionInfo query could not start: {error}")
    if completed.returncode != 0:
        detail = completed.stderr.decode("utf-8", "replace").strip()
        fail("Windows FileVersionInfo query failed" + (f": {detail}" if detail else ""))
    try:
        info = json.loads(completed.stdout.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        fail(f"Windows FileVersionInfo query returned invalid UTF-8 JSON: {error}")
    if not isinstance(info, dict):
        fail("Windows FileVersionInfo query did not return a JSON object")
    return info


def check_windows_version_fields(info: dict[str, object], version: str) -> None:
    release = parse_release_version(version)
    parts = list(release.windows_parts())
    expected = {
        **EXPECTED_WINDOWS_VERSION_FIELDS,
        "FileVersion": release.full,
        "ProductVersion": release.full,
        "FileParts": parts,
        "ProductParts": parts,
        "IsPreRelease": release.prerelease is not None,
    }
    mismatches = [
        f"{key}={info.get(key)!r}, expected {value!r}"
        for key, value in expected.items()
        if info.get(key) != value
    ]
    if mismatches:
        fail("Windows version resources differ: " + "; ".join(mismatches))


def smoke_success_marker(output: str) -> str | None:
    for line in output.splitlines():
        marker = line.strip()
        folded = marker.casefold()
        if (
            folded.startswith("inkling:")
            and " passed; no global recovery writes" in folded
            and all(capability in folded for capability in SMOKE_CAPABILITIES)
        ):
            return marker
    return None


def read_macos_plist(path: Path, *, timeout: float) -> dict[str, object]:
    result = run_command(
        ["plutil", "-convert", "json", "-o", "-", str(path)],
        timeout=timeout,
    )
    if result.returncode != 0:
        fail(f"plutil could not convert {path.name}\n" + last_lines(result.output))
    try:
        values = json.loads(result.output)
    except json.JSONDecodeError as error:
        fail(f"plutil returned invalid JSON for {path.name}: {error}")
    if not isinstance(values, dict):
        fail(f"plutil returned a non-dictionary plist for {path.name}")
    return values


def verify_macos_localization(
    app: Path,
    plist: dict[str, object],
    *,
    timeout: float,
) -> None:
    localizations = plist.get("CFBundleLocalizations")
    if localizations != list(MACOS_LOCALIZATIONS):
        fail(
            "Info.plist CFBundleLocalizations differs from the packager contract: "
            f"{localizations!r} != {list(MACOS_LOCALIZATIONS)!r}"
        )
    if plist.get("LSHasLocalizedDisplayName") is not True:
        fail("Info.plist LSHasLocalizedDisplayName is not true")
    for key in ("CFBundleName", "CFBundleDisplayName"):
        if plist.get(key) != MACOS_BUNDLE_NAME:
            fail(
                f"Info.plist {key} is {plist.get(key)!r}; "
                f"expected {MACOS_BUNDLE_NAME!r}"
            )

    resources = app / "Contents/Resources"
    for locale in MACOS_LOCALIZATIONS:
        strings_path = resources / f"{locale}.lproj/InfoPlist.strings"
        strings = read_macos_plist(strings_path, timeout=timeout)
        for key, expected in MACOS_LOCALIZED_NAMES[locale].items():
            actual = strings.get(key)
            if actual != expected:
                relative = strings_path.relative_to(app)
                fail(
                    f"{relative} {key} is {actual!r}; expected {expected!r}"
                )


def verify_macos_version(plist: dict[str, object], version: str) -> None:
    release = parse_release_version(version)
    expected_versions = {"CFBundleShortVersionString": release.core, "InklingReleaseVersion": version}
    for key, value in expected_versions.items():
        if plist.get(key) != value:
            fail(f"Info.plist {key} has {plist.get(key)!r}, expected {value!r}")
    build = plist.get("CFBundleVersion")
    if not isinstance(build, str):
        fail("Info.plist CFBundleVersion must be a string")
    try:
        macos_build_number(build)
    except ValueError as error:
        fail(str(error))


def verify_macos(
    app: Path,
    binary: Path,
    version: str,
    bundle_id: str,
    *,
    timeout: float,
    require_notarization: bool = False,
    expected_team_id: str | None = None,
) -> str | None:
    try:
        plist = plistlib.loads((app / "Contents/Info.plist").read_bytes())
    except (OSError, plistlib.InvalidFileException) as error:
        fail(f"could not read Info.plist: {error}")
    if plist.get("CFBundleExecutable") != "Inkling":
        fail("Info.plist CFBundleExecutable is not Inkling")
    verify_macos_version(plist, version)
    if plist.get("CFBundleIdentifier") != bundle_id:
        fail(
            "Info.plist bundle identifier differs: "
            f"{plist.get('CFBundleIdentifier')!r} != {bundle_id!r}"
        )
    verify_macos_localization(app, plist, timeout=timeout)
    editable_types = {
        identifier
        for doc_type in plist.get("CFBundleDocumentTypes", [])
        if doc_type.get("CFBundleTypeRole") == "Editor"
        and doc_type.get("LSHandlerRank") == "Alternate"
        for identifier in doc_type.get("LSItemContentTypes", [])
    }
    if editable_types != {"net.daringfireball.markdown", "public.plain-text"}:
        fail("Info.plist does not register Markdown and plain text as alternate editors")
    imported_markdown = {
        extension
        for type_decl in plist.get("UTImportedTypeDeclarations", [])
        if type_decl.get("UTTypeIdentifier") == "net.daringfireball.markdown"
        for extension in type_decl.get("UTTypeTagSpecification", {}).get(
            "public.filename-extension", []
        )
    }
    if imported_markdown != {"md", "markdown", "mdown", "mkd", "mkdn"}:
        fail("Info.plist Markdown filename extensions differ from supported documents")
    pkg_info = (app / "Contents/PkgInfo").read_bytes()
    if pkg_info != b"APPL????":
        fail("PkgInfo is not APPL????")

    arches = run_command(["lipo", "-archs", str(binary)], timeout=timeout)
    if arches.returncode != 0:
        fail("lipo could not inspect the packaged binary\n" + last_lines(arches.output))
    names = arches.output.split()
    if names != ["arm64"]:
        fail(f"macOS binary is not a thin arm64 build: {' '.join(names)!r}")

    verification = ["codesign", "--verify", "--strict", "--verbose=2"]
    if require_notarization:
        requirement = "anchor apple generic and certificate leaf[field.1.2.840.113635.100.6.1.13] exists"
        if expected_team_id is not None:
            if re.fullmatch(r"[A-Z0-9]{10}", expected_team_id) is None:
                fail("expected macOS Team ID must have 10 uppercase alphanumeric characters")
            requirement += f' and certificate leaf[subject.OU] = "{expected_team_id}"'
        verification.append(f"-R={requirement}")
    verify = run_command([*verification, str(app)], timeout=timeout)
    if verify.returncode != 0:
        fail("the unpacked app does not pass codesign verification\n" + last_lines(verify.output))
    display = run_command(["codesign", "-dv", "--verbose=4", str(app)], timeout=timeout)
    if display.returncode != 0:
        fail("codesign could not inspect the unpacked app\n" + last_lines(display.output))
    if require_notarization:
        if not re.search(r"^.*\bflags=.*\bruntime\b", display.output, re.MULTILINE):
            fail("the packaged app signature does not enable the hardened runtime")
        staple = run_command(["xcrun", "stapler", "validate", str(app)], timeout=timeout)
        if staple.returncode != 0:
            fail("the unpacked app does not have a valid notarization ticket\n" + last_lines(staple.output))
        return macos_publisher_identity(display.output, expected_team_id)
    elif "signature=adhoc" not in display.output.casefold():
        fail("the packaged app signature is not the expected ad-hoc signature\n" + last_lines(display.output))
    return None


def macos_publisher_identity(output: str, expected: str | None) -> str:
    teams = re.findall(r"^TeamIdentifier=(.*)$", output, re.MULTILINE)
    if len(teams) != 1 or re.fullmatch(r"[A-Z0-9]{10}", teams[0]) is None:
        fail("could not read a single Developer ID TeamIdentifier from codesign")
    if expected is not None and teams[0] != expected:
        fail(f"macOS publisher TeamIdentifier {teams[0]!r} differs from pinned identity {expected!r}")
    return teams[0]


def verify_linux(
    binary: Path, root: Path, version: str, *, timeout: float, package_mode: str = "trial"
) -> None:
    try:
        with binary.open("rb") as source:
            header = source.read(64)
        _file_type, machine = parse_elf_headers(header)
    except (OSError, ValueError) as error:
        fail(f"Linux binary header check failed: {error}")
    if machine != 62:
        fail(f"Linux binary is not x86_64 (ELF machine {machine})")
    if not os.access(binary, os.X_OK):
        fail("Linux binary is not executable after extraction")

    ldd = run_command(["ldd", str(binary)], timeout=timeout)
    missing = [line.strip() for line in ldd.output.splitlines() if "not found" in line]
    if missing:
        fail("Linux binary has unresolved shared libraries:\n" + "\n".join(missing))
    if ldd.returncode != 0:
        fail("ldd failed for the unpacked Linux binary\n" + last_lines(ldd.output))

    readme = (root / "README.txt").read_text(encoding="utf-8")
    if version not in readme or f"Linux x86_64 {package_label(package_mode)}" not in readme:
        fail("Linux README.txt does not describe the expected version and architecture")
    desktop = (root / "share/applications/local.inkling.app.desktop").read_text(encoding="utf-8")
    desktop_lines = set(desktop.splitlines())
    expected_launcher_fields = {
        "Name=Inkling",
        "Name[zh]=轻墨",
        "Name[zh_CN]=轻墨",
        "GenericName[zh]=Markdown 编辑器",
        "Comment[zh]=打开并编辑本地 Markdown 笔记",
        "Keywords[zh]=Markdown;编辑器;笔记;",
        "Exec=inkling %F",
        "MimeType=text/markdown;text/plain;",
        "StartupWMClass=local.inkling.app",
    }
    missing = sorted(expected_launcher_fields - desktop_lines)
    if missing:
        fail("Linux desktop entry is missing localized launcher fields: " + ", ".join(missing))
    verify_linux_installed_launcher(root, timeout=timeout)


def verify_linux_installed_launcher(root: Path, *, timeout: float) -> None:
    with tempfile.TemporaryDirectory(prefix="inkling-linux-install-") as temporary:
        install = Path(temporary)
        home = install / "home"
        data_home = install / "data"
        prefix = install / "prefix"
        bin_dir = install / "bin"
        home.mkdir()
        env = {
            "HOME": str(home),
            "XDG_DATA_HOME": str(data_home),
            "INKLING_INSTALL_PREFIX": str(prefix),
            "INKLING_BIN_DIR": str(bin_dir),
        }
        result = run_command(
            ["sh", str(root / "install.sh")],
            cwd=root,
            env=env,
            timeout=timeout,
        )
        if result.returncode != 0:
            fail(
                "Linux package install.sh failed in an isolated home directory\n"
                + last_lines(result.output)
            )

        launcher = bin_dir / "inkling"
        desktop = data_home / "applications/local.inkling.app.desktop"
        icon = data_home / "icons/hicolor/128x128/apps/inkling.png"
        if not launcher.is_symlink() or not launcher.is_file() or not os.access(launcher, os.X_OK):
            fail("Linux install.sh did not create an executable launcher symlink")
        if not desktop.is_file() or not icon.is_file():
            fail("Linux install.sh did not install the desktop entry and icons")
        mode = stat.S_IMODE(desktop.stat().st_mode)
        if mode != 0o755:
            fail(f"Linux installed desktop entry mode is {mode:o}, expected 755")

        installed_lines = set(desktop.read_text(encoding="utf-8").splitlines())
        expected = {
            f'Exec="{bin_dir / "inkling"}" %F',
            f"TryExec={bin_dir / 'inkling'}",
            "Name[zh]=轻墨",
        }
        missing = sorted(expected - installed_lines)
        if missing:
            fail("Linux installed desktop entry is missing: " + ", ".join(missing))

        # The validated Linux state directory is $XDG_DATA_HOME/Inkling. Its
        # saved choice is deliberately opposite the system locale in the two
        # export-usage cases below. This is the crux of the regression check:
        # CLI diagnostics used to call init_language(), which printed the saved
        # language and rewrote the per-user launcher entry. Both are OS state.
        state_dir = data_home / "Inkling"
        state_dir.mkdir()
        language_text = "version=1\nschema=1\nkind=language\nlang=zh-Hans\n"
        (state_dir / "language.v1").write_text(language_text, encoding="utf-8")
        desktop_before = desktop.read_bytes()
        state_before = snapshot_tree(state_dir)

        def assert_read_only(
            argv: str,
            locale_env: dict[str, str],
            expected_text: str,
        ) -> None:
            result = run_command(
                [str(launcher), argv],
                cwd=install,
                env={
                    **env,
                    "INKLING_DATA_DIR": str(state_dir),
                    **locale_env,
                },
                timeout=timeout,
            )
            if result.returncode != 2 or expected_text not in result.output:
                fail(
                    f"installed launcher {argv} did not follow the system locale "
                    f"for {locale_env!r}: expected exit 2 and {expected_text!r}\n"
                    + last_lines(result.output)
                )
            if desktop.read_bytes() != desktop_before:
                fail(
                    f"installed launcher {argv} rewrote the per-user .desktop entry"
                )
            if snapshot_tree(state_dir) != state_before:
                fail(
                    f"installed launcher {argv} changed the language state directory"
                )

        # Two distinct argv forms must follow the system locale and leave the
        # saved preference, its directory, and the launcher bytes untouched.
        # With lang=zh-Hans, both of these resolve to English system usage.
        assert_read_only(
            "--export-html",
            {"LANGUAGE": "en_US", "LC_ALL": "zh_CN.UTF-8", "LANG": "zh_CN.UTF-8"},
            "Usage",
        )
        assert_read_only(
            "--export-pdf",
            {"LANGUAGE": "zh_CN", "LC_ALL": "C", "LANG": "C"},
            "Usage",
        )

        locale_cases = (
            ("zh_CN", "en_US.UTF-8", "用法"),
            ("en_US", "zh_CN.UTF-8", "Usage"),
            ("zh_CN", "C", "Usage"),
        )
        for language, locale, expected_text in locale_cases:
            assert_read_only(
                "--export-html",
                {"LANGUAGE": language, "LC_ALL": locale, "LANG": locale},
                expected_text,
            )


def package_label(package_mode: str) -> str:
    return "public release package" if package_mode == "public-release" else "local trial package"


def windows_publisher_identity(info: dict[str, object], expected: str | None) -> str:
    if (
        info.get("SignatureStatus") != "Valid"
        or info.get("SignatureType") != "Authenticode"
        or info.get("Timestamped") is not True
    ):
        fail("unpacked executable does not have a valid timestamped Authenticode signature")
    thumbprint = info.get("PublisherThumbprint")
    if not isinstance(thumbprint, str) or re.fullmatch(r"[A-Fa-f0-9]{40}", thumbprint) is None:
        fail("could not read the Authenticode signer certificate thumbprint")
    thumbprint = thumbprint.upper()
    if expected is not None and thumbprint != expected:
        fail("Authenticode signer certificate thumbprint differs from the pinned identity")
    return thumbprint


def verify_windows(
    binary: Path, root: Path, version: str, *, timeout: float, require_signature: bool = False,
    expected_thumbprint: str | None = None, package_mode: str = "trial",
) -> tuple[str, str | None]:
    """Validate Windows metadata and return a short success description.

    Portable PE header checks run on every host. The version resource fields
    require the native Windows FileVersionInfo API, so this function performs
    the field check only on Windows. The Windows CI job runs this same gate on
    windows-2022, where a missing field is fatal.
    """
    try:
        with binary.open("rb") as source:
            header = source.read(4096)
        machine, subsystem, _sections = parse_pe_headers(header)
    except (OSError, ValueError) as error:
        fail(f"Windows executable header check failed: {error}")
    if machine != 0x8664:
        fail(f"Windows executable is not x64 (PE machine 0x{machine:04x})")
    if subsystem not in (2, 3):
        fail(f"Windows executable has unexpected PE subsystem {subsystem}")
    readme = (root / "README.txt").read_text(encoding="utf-8")
    if f"Windows x64 {package_label(package_mode)}" not in readme:
        fail("Windows README.txt does not describe the expected architecture")

    if os.name != "nt":
        if require_signature or package_mode == "public-release":
            fail("public Windows signature verification requires a native Windows runner")
        return "x64 PE headers (native version resources checked on Windows CI only)", None

    version_info = read_windows_file_version_info(
        binary, timeout=timeout, require_signature=True,
    )
    check_windows_version_fields(version_info, version)
    if require_signature:
        identity = windows_publisher_identity(version_info, expected_thumbprint)
        return "x64 PE headers, native FileVersionInfo resources, and timestamped Authenticode", identity
    if (
        version_info.get("SignatureStatus") != "NotSigned"
        or version_info.get("PublisherThumbprint") is not None
        or version_info.get("Timestamped") is not False
    ):
        fail("the Windows executable is expected to be unsigned")
    return "x64 PE headers and native FileVersionInfo resources", None


def write_fixture(source_dir: Path) -> Path:
    source_dir.mkdir(parents=True)
    note = source_dir / "note.md"
    note.write_text(
        "---\n"
        f"title: {TITLE}\n"
        "language: zh-CN\n"
        "---\n\n"
        f"# {TITLE}\n\n"
        "来源未改动 **inkling-ci-package-marker**。\n\n"
        "```rust\n"
        'fn main() { println!("inkling-ci"); }\n'
        "```\n",
        encoding="utf-8",
    )
    return note


def html_problem(path: Path) -> str | None:
    try:
        rendered = path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as error:
        return f"could not read HTML: {error}"
    lowered = rendered.casefold()
    required = (
        ("<!doctype html>", "HTML doctype"),
        (f"<title>{TITLE}</title>", "document title"),
        (MARKER, "fixture marker"),
        (f"<strong>{MARKER}</strong>", "rendered strong text"),
    )
    missing = [label for text, label in required if text.casefold() not in lowered]
    if missing:
        return "HTML is missing " + ", ".join(missing)
    unsafe = [token for token in ("<script", "javascript:") if token in lowered]
    if unsafe:
        return "HTML contains unsafe active content: " + ", ".join(unsafe)
    return None


def pdf_problem(path: Path) -> str | None:
    try:
        data = path.read_bytes()
    except OSError as error:
        return f"could not read PDF: {error}"
    if not data.startswith(b"%PDF-"):
        return "PDF has no %PDF header"
    if not data.rstrip().endswith(b"%%EOF"):
        return "PDF has no trailing %%EOF marker"
    if len(data) < 1024:
        return f"PDF is unexpectedly small ({len(data)} bytes)"
    if re.search(rb"/Type\s*/Page\b", data) is None:
        return "PDF has no page object"
    if b"/ToUnicode" not in data:
        return "PDF has no Unicode text map"
    if b"/FontFile" not in data:
        return "PDF does not embed a font"
    return None


DESKTOP_PROBE_TEXT = (
    "[Desktop Entry]\n"
    "Type=Application\n"
    "Name=Inkling\n"
    "Name[zh_CN]=轻墨\n"
    "Exec=inkling %F\n"
)


def prepare_desktop_probe(
    work: Path, platform: str, *, timeout: float
) -> tuple[dict[str, str], Path | CommandResult | None]:
    if platform == "linux":
        data_home = work / "desktop-probe-xdg"
        desktop = data_home / "applications/local.inkling.app.desktop"
        desktop.parent.mkdir(parents=True)
        desktop.write_text(DESKTOP_PROBE_TEXT, encoding="utf-8")
        return {"XDG_DATA_HOME": str(data_home)}, desktop
    if platform == "macos":
        return {}, run_command(
            ["defaults", "export", "local.inkling.app", "-"], timeout=timeout
        )
    return {}, None


def desktop_probe_problem(
    snapshot: Path | CommandResult | None, *, timeout: float = 30
) -> str | None:
    if snapshot is None:
        return None
    if isinstance(snapshot, Path):
        try:
            text = snapshot.read_text(encoding="utf-8")
        except OSError as error:
            return f"temporary launcher entry became unreadable: {error}"
        if text != DESKTOP_PROBE_TEXT:
            return "headless command rewrote the user launcher entry"
        return None
    current = run_command(
        ["defaults", "export", "local.inkling.app", "-"], timeout=timeout
    )
    if (current.returncode, current.output) != (snapshot.returncode, snapshot.output):
        return "headless command changed local.inkling.app macOS defaults"
    return None


def verify_exports(binary: Path, work: Path, timeout: float, platform: str) -> None:
    work.mkdir(parents=True, exist_ok=True)
    source_dir = work / "source"
    output_dir = work / "output"
    data_dir = work / "data"
    run_dir = work / "run"
    output_dir.mkdir()
    data_dir.mkdir()
    run_dir.mkdir()
    source = write_fixture(source_dir)
    plain_source = source.with_suffix(".txt")
    plain_source.write_text("# This is plain text.\n", encoding="utf-8")
    before = snapshot_tree(source_dir)
    desktop_env, desktop_snapshot = prepare_desktop_probe(
        work, platform, timeout=timeout
    )
    env = {"INKLING_DATA_DIR": str(data_dir), **desktop_env}

    def export(kind: str, input_path: Path, output_path: Path) -> CommandResult:
        return run_command(
            [str(binary), f"--export-{kind}", str(input_path), str(output_path)],
            cwd=run_dir,
            env=env,
            timeout=timeout,
        )

    outputs = {
        "html": output_dir / "note.html",
        "pdf": output_dir / "note.pdf",
    }
    for kind, output in outputs.items():
        result = export(kind, source, output)
        if result.returncode == 124:
            fail(f"headless {kind.upper()} export timed out after {timeout:g}s\n" + last_lines(result.output))
        if result.returncode != 0:
            fail(
                f"headless {kind.upper()} export failed with exit code {result.returncode}\n"
                + last_lines(result.output)
            )
        if not output.is_file() or output.stat().st_size == 0:
            fail(f"headless {kind.upper()} export did not create a nonempty file")

        # Use bytes unlike a generated export so rewriting an existing output
        # with deterministic content cannot accidentally pass the check.
        existing = output.with_name(f"existing.{kind}")
        original = b"\x00existing user data\xff\r\n"
        existing.write_bytes(original)
        refused = export(kind, source, existing)
        unchanged = existing.is_file() and existing.read_bytes() == original
        if refused.returncode != 2 or not unchanged:
            fail(
                f"headless {kind.upper()} no-overwrite check: expected exit 2 and unchanged bytes, "
                f"got exit {refused.returncode}, unchanged={unchanged}\n" + last_lines(refused.output)
            )

        plain_output = output.with_name(f"plain-text.{kind}")
        refused = export(kind, plain_source, plain_output)
        created = plain_output.exists() or plain_output.is_symlink()
        if refused.returncode != 2 or created:
            fail(
                f"headless {kind.upper()} plain-text check: expected exit 2 and no output, "
                f"got exit {refused.returncode}, output_created={created}\n" + last_lines(refused.output)
            )

        if snapshot_tree(source_dir) != before:
            fail(f"headless {kind.upper()} export modified or added files in the source directory")

    leftovers = sorted(str(path.relative_to(data_dir)) for path in data_dir.rglob("*"))
    if leftovers:
        fail("CLI export wrote into INKLING_DATA_DIR: " + ", ".join(leftovers))
    problem = desktop_probe_problem(desktop_snapshot, timeout=timeout)
    if problem:
        fail("headless export desktop mutation check failed: " + problem)

    problem = html_problem(outputs["html"])
    if problem:
        fail(problem)
    problem = pdf_problem(outputs["pdf"])
    if problem:
        fail(problem)
    print(
        "PASS headless HTML/PDF export from unpacked binary: "
        f"html={outputs['html'].stat().st_size} bytes, "
        f"pdf={outputs['pdf'].stat().st_size} bytes, source untouched; "
        "both formats refused overwrites (exit 2, unchanged bytes) and .txt (exit 2, no output)"
    )


def verify_smoke(binary: Path, work: Path, timeout: float, platform: str) -> None:
    work.mkdir(parents=True, exist_ok=True)
    data_dir = work / "smoke-data"
    run_dir = work / "smoke-run"
    data_dir.mkdir(parents=True)
    run_dir.mkdir()
    desktop_env, desktop_snapshot = prepare_desktop_probe(
        work, platform, timeout=timeout
    )
    result = run_command(
        [str(binary), "--smoke-test"],
        cwd=run_dir,
        env={"INKLING_DATA_DIR": str(data_dir), **desktop_env},
        timeout=timeout,
    )
    if result.returncode == 124:
        fail(
            f"desktop --smoke-test timed out after {timeout:g}s; the runner may have "
            "no usable software-rendered desktop session\n" + last_lines(result.output, 30)
        )
    marker = smoke_success_marker(result.output)
    if result.returncode != 0 or marker is None:
        fail(
            f"desktop --smoke-test failed with exit code {result.returncode} or omitted "
            "the complete success marker\n" + last_lines(result.output, 30)
        )
    problem = desktop_probe_problem(desktop_snapshot, timeout=timeout)
    if problem:
        fail("diagnostic smoke desktop mutation check failed: " + problem)
    print("PASS desktop --smoke-test from unpacked binary: " + marker)


def verify_archive(
    archive: Path,
    layout: Layout,
    version: str,
    bundle_id: str,
    *,
    command_timeout: float,
    export_timeout: float,
    smoke_timeout: float | None,
    run_exports: bool,
    expected_source_revision: str | None = None,
    expected_archive_sha256: str | None = None,
    require_macos_notarization: bool = False,
    require_windows_signature: bool = False,
    public_release: bool = False,
    expected_macos_team_id: str | None = None,
    expected_windows_thumbprint: str | None = None,
) -> dict[str, object]:
    package_mode = "public-release" if public_release else "trial"
    if public_release:
        if require_macos_notarization and expected_macos_team_id is None:
            fail("signed macOS public release requires --expected-macos-team-id")
        if require_windows_signature and expected_windows_thumbprint is None:
            fail("signed Windows public release requires --expected-windows-thumbprint")
    if expected_macos_team_id is not None:
        if re.fullmatch(r"[A-Z0-9]{10}", expected_macos_team_id) is None:
            fail("expected macOS Team ID must have 10 uppercase alphanumeric characters")
        require_macos_notarization = True
    if expected_windows_thumbprint is not None:
        if re.fullmatch(r"[A-Fa-f0-9]{40}", expected_windows_thumbprint) is None:
            fail("expected Windows thumbprint must have 40 hex characters")
        expected_windows_thumbprint = expected_windows_thumbprint.upper()
        require_windows_signature = True
    if require_macos_notarization and layout.platform != "macos":
        fail("macOS notarization verification requires a macOS package")
    if require_windows_signature and layout.platform != "windows":
        fail("Authenticode verification requires a Windows package")
    if archive.name != layout.archive_name:
        fail(f"unexpected archive name {archive.name!r}; expected {layout.archive_name!r}")
    if not archive.is_file():
        fail(f"archive not found: {archive}")
    archive_digest = verify_archive_digest(archive, expected_archive_sha256)
    if verify_archive_sidecar(archive) != archive_digest:
        fail("archive digest and detached sidecar disagree")
    print(f"Verifying {layout.platform} archive: {archive.name} ({archive.stat().st_size} bytes)")

    with tempfile.TemporaryDirectory(prefix=f"inkling-ci-{layout.platform}-") as temporary:
        work = Path(temporary)
        unpack = work / "unpacked"
        extract_archive(archive, unpack, layout)
        root = unpack / layout.root
        binary = root / layout.binary
        if not binary.is_file():
            fail(f"unpacked binary is missing: {binary}")
        print("PASS exact archive contents: " + ", ".join(sorted(layout.files)))
        profile_detail = verify_compiled_profile(binary)
        try:
            verify_compiled_version(binary, version)
            updates_enabled = compiled_updates(binary, required=public_release)
        except ValueError as error:
            fail(str(error))
        build_info, current_source, notice_info, spdx_document = verify_release_metadata(
            root,
            layout,
            version,
            bundle_id,
            work=work,
            expected_source_revision=expected_source_revision,
            timeout=command_timeout,
            require_macos_notarization=require_macos_notarization,
            require_windows_signature=require_windows_signature,
            package_mode=package_mode,
        )
        print("PASS build provenance, committed third-party notices, and distribution status")
        markers = sorted(read_compiled_profiles(binary))
        if len(markers) != 1:
            fail(f"expected exactly one compiled profile marker, found {len(markers)}")
        verify_package_disclosures(
            root,
            layout,
            version,
            markers[0],
            archive.name,
        )
        print("PASS package metadata, disclosure digests, and SPDX component inventory")
        print("PASS compiled " + profile_detail)

        publisher_identity = None
        if layout.platform == "macos":
            publisher_identity = verify_macos(
                root,
                binary,
                version,
                bundle_id,
                timeout=command_timeout,
                require_notarization=require_macos_notarization,
                expected_team_id=expected_macos_team_id,
            )
            metadata_detail = (
                "arm64 Mach-O, notarized Developer ID signature with hardened runtime"
                if require_macos_notarization
                else "arm64 Mach-O, ad-hoc signature, no Developer ID, not notarized"
            )
            print("PASS macOS " + metadata_detail)
        elif layout.platform == "linux":
            verify_linux(binary, root, version, timeout=command_timeout, package_mode=package_mode)
            metadata_detail = "x86_64 ELF and isolated package checks"
            print(
                "PASS Linux x86_64, ldd, localized desktop fallback, "
                "isolated install launcher, read-only CLI state, and "
                "LANGUAGE/LC_ALL cases"
            )
        else:
            metadata_detail, publisher_identity = verify_windows(
                binary,
                root,
                version,
                timeout=command_timeout,
                require_signature=require_windows_signature,
                expected_thumbprint=expected_windows_thumbprint,
                package_mode=package_mode,
            )
            print("PASS Windows " + metadata_detail)

        if run_exports:
            verify_exports(binary, work / "exports", export_timeout, layout.platform)
        if smoke_timeout is not None:
            verify_smoke(binary, work / "smoke", smoke_timeout, layout.platform)

        host_system = host_platform.system().lower()
        expected_host = {"macos": "darwin", "linux": "linux", "windows": "windows"}[layout.platform]
        headless_native = run_exports and host_system == expected_host
        ci_mode = os.environ.get("GITHUB_ACTIONS") == "true"
        evidence_scope = "ci" if ci_mode else "local"
        acceptance = (
            evidence_scope == "ci"
            and current_source.get("source_set") == "git-tracked"
            and current_source.get("revision_verifiable") is True
            and current_source.get("dirty_tracked_files") is False
            and expected_source_revision is not None
            and current_source.get("revision") == expected_source_revision
        )
        return {
            "schema": 1,
            "evidence_scope": evidence_scope,
            "acceptance": acceptance,
            "project": "Inkling",
            "package_version": version,
            "package_mode": package_mode,
            "platform": layout.platform,
            "generated_at": datetime.now(timezone.utc).isoformat(timespec="seconds"),
            "source": {
                "revision": build_info["source_revision"],
                "source_state": build_info["source_state"],
                "source_tree_sha256": build_info["source_tree_sha256"],
                "source_set": build_info["source_set"],
                "source_excludes": json.loads(build_info["source_excludes"]),
                "revision_verifiable": build_info["source_verifiable"] == "yes",
                "dirty_tracked_files": current_source.get("dirty_tracked_files"),
                "expected_revision": expected_source_revision,
            },
            "build": {
                "id": build_info["build_id"],
                "host": build_info["build_host"],
                "rustc": build_info["rustc"],
                "python": build_info["python"],
                "evidence_scope": build_info["evidence_scope"],
                "acceptance_eligible": build_info["acceptance_eligible"] == "yes",
                "github_run_id": os.environ.get("GITHUB_RUN_ID"),
                "github_run_attempt": os.environ.get("GITHUB_RUN_ATTEMPT"),
                "github_job": os.environ.get("GITHUB_JOB"),
                "github_ref": os.environ.get("GITHUB_REF"),
                "github_sha": os.environ.get("GITHUB_SHA"),
            },
            "host": {
                "system": host_system,
                "machine": host_platform.machine().lower(),
                "github_runner_os": os.environ.get("RUNNER_OS"),
                "github_runner_arch": os.environ.get("RUNNER_ARCH"),
            },
            "archive": {
                "name": archive.name,
                "sha256": archive_digest,
                "size": archive.stat().st_size,
            },
            "binary": {
                "path": layout.binary,
                "sha256": sha256(binary),
                "compiled_profile": profile_detail,
            },
            "binding": {
                "source_tree_sha256": build_info["source_tree_sha256"],
                "binary_sha256": sha256(binary),
                "archive_sha256": archive_digest,
            },
            "sbom": {
                "path": (
                    "Contents/Resources/sbom.spdx.json"
                    if layout.platform == "macos"
                    else "sbom.spdx.json"
                ),
                "sha256": build_info["sbom_sha256"],
                "spdx_version": spdx_document["spdxVersion"],
                "package_count": len(spdx_document["packages"]),
                "relationship_count": len(spdx_document["relationships"]),
            },
            "checks": {
                "archive_layout": "pass",
                "build_provenance": "pass",
                "third_party_notices": "pass",
                "native_metadata": "pass",
                "updates_enabled": updates_enabled,
                "metadata_detail": metadata_detail,
                "headless_exports": "native_process" if headless_native else "not_run",
                "desktop_gui_smoke": "pass" if smoke_timeout is not None else "not_run",
            },
            "signing": {
                "code_signing": build_info["code_signing"],
                "notarized": build_info["notarized"],
                "publisher_identity": publisher_identity,
                "expected_publisher_identity": expected_macos_team_id or expected_windows_thumbprint,
            },
            "licenses": {
                "project_license": notice_info["project_license"],
                "license_text_package_count": int(notice_info["license_text_package_count"]),
                "license_text_present_package_count": int(notice_info["license_text_present_package_count"]),
                "license_text_missing_count": int(notice_info["license_text_missing_count"]),
                "asset_count": int(notice_info["asset_count"]),
                "asset_license_not_declared_count": int(notice_info["asset_license_not_declared_count"]),
            },
            "evidence_boundary": {
                "windows_static_pe_is_native_build": False,
                "headless_cli_is_native_execution": headless_native,
                "gui_or_manual_desktop_verified": smoke_timeout is not None,
            },
        }


def write_evidence_bundle(
    evidence: dict[str, object], archive: Path, evidence_dir: Path
) -> tuple[Path, Path]:
    archive_info = evidence["archive"]
    assert isinstance(archive_info, dict)
    if sha256(archive) != archive_info["sha256"]:
        fail("archive changed after verification; refusing to write evidence")
    evidence_dir.mkdir(parents=True, exist_ok=True)
    evidence_path = evidence_dir / f"{archive.name}.evidence.json"
    sidecar_path = evidence_dir / f"{archive.name}.sha256"
    evidence_path.write_text(
        json.dumps(evidence, ensure_ascii=False, indent=2, sort_keys=True) + "\n",
        encoding="utf-8",
    )
    sidecar_path.write_text(
        f"{archive_info['sha256']}  {archive.name}\n", encoding="utf-8"
    )
    return evidence_path, sidecar_path


def parse_args(argv: list[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Verify an Inkling package using only the archive's unpacked contents."
    )
    parser.add_argument("--platform", required=True, choices=("macos", "linux", "windows"))
    parser.add_argument("--archive", required=True, type=Path)
    parser.add_argument(
        "--version",
        help="assert the full Cargo.toml package version",
    )
    parser.add_argument(
        "--artifact-name",
        help="archive base name used by the packager; defaults to the standard release name",
    )
    parser.add_argument(
        "--bundle-id",
        default="local.inkling.app",
        help="macOS CFBundleIdentifier used by the packager (default: local.inkling.app)",
    )
    parser.add_argument(
        "--smoke",
        action="store_true",
        help="also run --smoke-test from the unpacked binary",
    )
    parser.add_argument(
        "--smoke-only",
        action="store_true",
        help="verify the archive and run --smoke-test, but skip HTML/PDF export",
    )
    parser.add_argument("--command-timeout", type=float, default=60)
    parser.add_argument("--export-timeout", type=float, default=120)
    parser.add_argument("--smoke-timeout", type=float, default=240)
    parser.add_argument(
        "--source-revision",
        help="require BUILD-INFO.txt to identify this exact Git revision (CI passes github.sha)",
    )
    parser.add_argument(
        "--expected-archive-sha256",
        help="fail unless the input archive matches this recorded SHA-256",
    )
    parser.add_argument(
        "--require-macos-notarization",
        action="store_true",
        help="require a hardened Developer ID signature and a valid stapled Apple notarization ticket",
    )
    parser.add_argument(
        "--require-windows-signature",
        action="store_true",
        help="require a valid timestamped Authenticode signature on native Windows",
    )
    parser.add_argument(
        "--public-release",
        action="store_true",
        help="require public package metadata, compiled updates, and a native publisher pin where applicable",
    )
    parser.add_argument("--expected-macos-team-id", help="pin the Developer ID TeamIdentifier")
    parser.add_argument("--expected-windows-thumbprint", help="pin the Authenticode signing certificate")
    parser.add_argument(
        "--evidence-dir",
        type=Path,
        help="write an evidence JSON and SHA-256 sidecar after successful verification",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    if sys.version_info < (3, 9):
        print("check-ci-package.py requires Python 3.9 or newer", file=sys.stderr)
        return 2
    args = parse_args(argv)
    if args.smoke_only and args.smoke:
        print("check-ci-package.py: use --smoke or --smoke-only, not both", file=sys.stderr)
        return 2
    try:
        version = matching_package_version(ROOT, args.version).full
        if (
            re.fullmatch(r"[A-Za-z0-9](?:[A-Za-z0-9.-]*[A-Za-z0-9])?", args.bundle_id)
            is None
            or ".." in args.bundle_id
        ):
            fail(f"invalid bundle id: {args.bundle_id!r}")
        layout = expected_layout(
            args.platform, version, args.artifact_name,
            notarized=args.require_macos_notarization or args.expected_macos_team_id is not None,
        )
        expected_source_revision = args.source_revision
        if os.environ.get("GITHUB_ACTIONS") == "true":
            expected_source_revision = expected_source_revision or os.environ.get("GITHUB_SHA")
            if not expected_source_revision:
                fail("CI verification requires --source-revision or GITHUB_SHA")
        evidence = verify_archive(
            args.archive.resolve(),
            layout,
            version,
            args.bundle_id,
            command_timeout=args.command_timeout,
            export_timeout=args.export_timeout,
            smoke_timeout=args.smoke_timeout if (args.smoke or args.smoke_only) else None,
            run_exports=not args.smoke_only,
            expected_source_revision=expected_source_revision,
            expected_archive_sha256=args.expected_archive_sha256,
            require_macos_notarization=args.require_macos_notarization,
            require_windows_signature=args.require_windows_signature,
            public_release=args.public_release,
            expected_macos_team_id=args.expected_macos_team_id,
            expected_windows_thumbprint=args.expected_windows_thumbprint,
        )
        if args.evidence_dir is not None:
            evidence_path, sidecar_path = write_evidence_bundle(
                evidence, args.archive.resolve(), args.evidence_dir.resolve()
            )
            print(f"Evidence JSON: {evidence_path}")
            print(f"Archive SHA-256 sidecar: {sidecar_path}")
    except CheckError as error:
        print(f"FAIL {error}", file=sys.stderr)
        return 1
    except Exception as error:  # Keep CI failures readable without hiding tracebacks locally.
        print(f"FAIL unexpected {type(error).__name__}: {error}", file=sys.stderr)
        return 1
    print(f"PASS CI package verification for {args.platform}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
