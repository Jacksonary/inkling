#!/usr/bin/env python3
"""Generate deterministic release notices and build provenance.

The notices come from the locked Cargo metadata and the source files that are
actually relevant to the desktop package. The project license and copyright are
read from Cargo.toml and NOTICE; when no license is declared both are reported
as NOASSERTION. This script never chooses or invents a license for the Inkling
sources.

Requires Python 3.9 or newer.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import subprocess
import sys
import urllib.parse
from pathlib import Path, PurePosixPath

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))
import dist_common  # noqa: E402

SCHEMA = 1
SOURCE_STATE_SCHEMA = 1
UNVERSIONED = "unversioned-worktree"
SOURCE_MANIFEST_NAME = "source-manifest.txt"
# zorite-editor is no longer a Cargo dependency or a vendored crate, but
# utility code copied into src/editor/ retains its MIT attribution. Keep the
# notices and SBOM fallback record in sync with
# scripts/generate-third-party-notices.py.
ZORITE_DERIVED_NAME = "zorite-editor (derived portions)"
ZORITE_DERIVED_VERSION = "0.11.7"
ZORITE_DERIVED_SOURCE = "https://github.com/packetThrower/zorite-editor"
ZORITE_DERIVED_DOWNLOAD = "https://crates.io/crates/zorite-editor/0.11.7"
ZORITE_DERIVED_PURL = "pkg:cargo/zorite-editor@0.11.7"
ZORITE_DERIVED_NOTE = (
    "Portions derived from zorite-editor 0.11.7 (MIT). The crate is no longer "
    "a dependency or a vendored component; only utility code copied into "
    "src/editor/ retains this attribution."
)
IGNORED_DIRECTORIES = {
    ".git",
    ".claude",
    ".codex",
    ".agents",
    "target",
    "node_modules",
    "__pycache__",
}
# `.git` is a directory in a normal checkout and a file in a linked worktree.
# Both are repository metadata, never source.
IGNORED_NAMES = {".DS_Store", ".git"}
GENERATED_SOURCE_PREFIXES = (
    "bench/tauri2/dist",
    "bench/tauri2/src-tauri/gen",
)
LICENSE_FILE_RE = re.compile(r"(?i)^(licen[cs]e|copying|notice)(?:[-._].*)?$")
ASSET_FILE_RE = re.compile(
    r"(?i)\.(?:png|jpe?g|gif|webp|bmp|tiff?|ico|icns|svg|ttf|otf|ttc|woff2?)$"
)


class MetadataError(Exception):
    pass


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def normalize_source_excludes(root: Path, values: list[str]) -> list[str]:
    root = root.resolve()
    requested = list(values)
    requested.append(str(root / "target"))
    configured_target = os.environ.get("CARGO_TARGET_DIR")
    if configured_target:
        requested.append(configured_target)
    normalized: set[str] = set(GENERATED_SOURCE_PREFIXES)
    for value in requested:
        path = Path(value)
        if not path.is_absolute():
            path = root / path
        try:
            relative = path.resolve().relative_to(root)
        except ValueError:
            continue
        text = relative.as_posix()
        if text == ".":
            raise MetadataError("a source exclusion cannot be the repository root")
        normalized.add(text)
    return sorted(normalized)


def is_excluded(relative: str, excludes: list[str]) -> bool:
    return any(
        relative == excluded or relative.startswith(excluded + "/")
        for excluded in excludes
    )


def git_paths(root: Path, *arguments: str) -> list[str] | None:
    result = subprocess.run(
        ["git", "-C", str(root), *arguments],
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        check=False,
    )
    if result.returncode != 0:
        return None
    return [
        os.fsdecode(value)
        for value in result.stdout.split(b"\0")
        if value
    ]


def git_revision_state(root: Path) -> tuple[str | None, bool]:
    revision = subprocess.run(
        ["git", "-C", str(root), "rev-parse", "--verify", "HEAD"],
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
        check=False,
    )
    if revision.returncode != 0:
        return None, True
    head = revision.stdout.strip()
    if re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}", head) is None:
        return None, True
    dirty = subprocess.run(
        ["git", "-C", str(root), "status", "--porcelain=v1", "--untracked-files=no"],
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
        check=False,
    )
    if dirty.returncode != 0:
        return None, True
    return head, bool(dirty.stdout.strip())


def filesystem_source_files(root: Path, excludes: list[str]) -> list[Path]:
    files: list[Path] = []
    for directory, child_directories, names in os.walk(root):
        current = Path(directory)
        retained: list[str] = []
        for name in sorted(child_directories):
            path = current / name
            relative = path.relative_to(root)
            if name in IGNORED_DIRECTORIES:
                continue
            if is_excluded(relative.as_posix(), excludes):
                continue
            if path.is_symlink():
                raise MetadataError(f"source tree contains a symlink: {relative.as_posix()}")
            retained.append(name)
        child_directories[:] = retained
        for name in sorted(names):
            path = current / name
            relative = path.relative_to(root)
            if name in IGNORED_NAMES or name.endswith(".pyc"):
                continue
            if path.is_symlink():
                raise MetadataError(f"source tree contains a symlink: {relative.as_posix()}")
            if path.is_file():
                files.append(path)
    return sorted(files, key=lambda path: path.relative_to(root).as_posix())


def source_files(root: Path, exclude_values: list[str]) -> tuple[list[Path], str, list[str]]:
    excludes = normalize_source_excludes(root, exclude_values)
    git_marker = root / ".git"
    tracked = (
        git_paths(root, "ls-files", "-z", "--cached")
        if git_marker.exists() or git_marker.is_symlink()
        else None
    )
    if tracked is not None:
        untracked = git_paths(
            root,
            "ls-files",
            "-z",
            "--others",
            "--exclude-standard",
        )
        untracked = [
            path for path in (untracked or []) if not is_excluded(path, excludes)
        ]
        if untracked:
            raise MetadataError(
                "untracked source files are not covered by the source manifest: "
                + ", ".join(untracked[:20])
            )
        selected = [root / path for path in tracked if not is_excluded(path, excludes)]
        missing = [path.relative_to(root).as_posix() for path in selected if not path.is_file()]
        if missing:
            raise MetadataError("tracked source files are missing: " + ", ".join(missing[:20]))
        return selected, "git-tracked", excludes
    manifest_path = root / SOURCE_MANIFEST_NAME
    if not manifest_path.is_file():
        raise MetadataError(
            f"unversioned source requires {SOURCE_MANIFEST_NAME}; "
            "generate it from a reviewed source snapshot"
        )
    entries = [
        line.strip()
        for line in manifest_path.read_text(encoding="utf-8").splitlines()
        if line.strip() and not line.lstrip().startswith("#")
    ]
    if len(entries) != len(set(entries)):
        raise MetadataError(f"{SOURCE_MANIFEST_NAME} contains duplicate paths")
    if SOURCE_MANIFEST_NAME not in entries:
        raise MetadataError(f"{SOURCE_MANIFEST_NAME} must include itself")
    selected: list[Path] = []
    for entry in entries:
        relative = Path(entry)
        if relative.is_absolute() or ".." in relative.parts or entry.endswith("/"):
            raise MetadataError(f"unsafe source manifest path: {entry!r}")
        path = root / relative
        if path.is_symlink() or not path.is_file():
            raise MetadataError(f"source manifest file is missing or unsafe: {entry!r}")
        if not is_excluded(relative.as_posix(), excludes):
            selected.append(path)
    # An explicit manifest is the only record of the source set when the
    # snapshot has no .git directory. It must cover the whole tree, not only
    # the files that happen to be listed: a stale manifest would otherwise
    # produce a source_tree_sha256 that omits real compiled sources.
    listed = {entry for entry in entries if not is_excluded(entry, excludes)}
    expected = {
        path.relative_to(root).as_posix()
        for path in filesystem_source_files(root, excludes)
    }
    missing = sorted(expected - listed)
    unexpected = sorted(listed - expected)
    if missing or unexpected:
        problems: list[str] = []
        if missing:
            problems.append("missing " + ", ".join(missing[:20]))
        if unexpected:
            problems.append("unlisted " + ", ".join(unexpected[:20]))
        raise MetadataError(
            f"{SOURCE_MANIFEST_NAME} does not match the source tree: "
            + "; ".join(problems)
        )
    return selected, "explicit-manifest", excludes


def write_source_manifest(root: Path, exclude_values: list[str], output: Path) -> None:
    excludes = normalize_source_excludes(root, exclude_values)
    files = filesystem_source_files(root, excludes)
    output_relative = output.resolve().relative_to(root.resolve()).as_posix()
    entries = {
        path.relative_to(root).as_posix()
        for path in files
    }
    entries.add(output_relative)
    write_text(output, "\n".join(sorted(entries)) + "\n")


def source_snapshot(root: Path, exclude_values: list[str] | None = None) -> dict:
    files, source_set, excludes = source_files(root, exclude_values or [])
    digest = hashlib.sha256(b"INKLING_SOURCE_TREE_V1\0")
    for path in files:
        relative = path.relative_to(root).as_posix().encode("utf-8")
        data = path.read_bytes()
        digest.update(relative)
        digest.update(b"\0")
        digest.update(len(data).to_bytes(8, "little"))
        digest.update(data)
    if source_set == "git-tracked":
        head, dirty = git_revision_state(root)
    else:
        head, dirty = None, None
    return {
        "schema": SOURCE_STATE_SCHEMA,
        "source_set": source_set,
        "source_excludes": excludes,
        "source_file_count": len(files),
        "source_tree_sha256": digest.hexdigest(),
        "revision": head or UNVERSIONED,
        "revision_verifiable": head is not None,
        "dirty_tracked_files": dirty if head is not None else None,
    }


def source_tree_hash(root: Path, exclude_values: list[str] | None = None) -> str:
    """Hash paths and bytes, excluding build products and editor-local state."""
    return source_snapshot(root, exclude_values)["source_tree_sha256"]


def cargo_metadata(root: Path) -> dict:
    completed = subprocess.run(
        ["cargo", "metadata", "--locked", "--format-version", "1"],
        cwd=root,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )
    if completed.returncode != 0:
        detail = completed.stderr.decode("utf-8", "replace").strip()
        raise MetadataError(f"cargo metadata --locked failed: {detail}")
    try:
        metadata = json.loads(completed.stdout)
    except json.JSONDecodeError as error:
        raise MetadataError(f"cargo metadata returned invalid JSON: {error}") from error
    if not isinstance(metadata, dict):
        raise MetadataError("cargo metadata did not return an object")
    return metadata


def lock_checksums(root: Path) -> dict[tuple[str, str], str]:
    text = (root / "Cargo.lock").read_text(encoding="utf-8")
    checksums: dict[tuple[str, str], str] = {}
    for block in re.split(r"(?m)^\[\[package\]\]\s*$", text)[1:]:
        name = re.search(r'(?m)^name\s*=\s*"([^"]+)"', block)
        version = re.search(r'(?m)^version\s*=\s*"([^"]+)"', block)
        checksum = re.search(r'(?m)^checksum\s*=\s*"([^"]+)"', block)
        if name and version and checksum:
            checksums[(name.group(1), version.group(1))] = checksum.group(1)
    return checksums


def reachable_packages(metadata: dict) -> list[dict]:
    by_id = {package["id"]: package for package in metadata["packages"]}
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    pending = [metadata["resolve"]["root"]]
    seen: set[str] = set()
    while pending:
        package_id = pending.pop()
        if package_id in seen:
            continue
        node = nodes.get(package_id)
        if node is None:
            raise MetadataError(f"cargo metadata omitted resolution node {package_id}")
        seen.add(package_id)
        pending.extend(
            dependency["pkg"]
            for dependency in node["deps"]
            if dependency["pkg"] in by_id
        )
    return sorted(
        (by_id[package_id] for package_id in seen if package_id != metadata["resolve"]["root"]),
        key=lambda package: (
            package["name"].casefold(),
            package["version"],
            package["id"],
        ),
    )


def _root_package_section(root: Path) -> str:
    try:
        manifest = (root / "Cargo.toml").read_text(encoding="utf-8")
    except OSError:
        return ""
    package = re.search(r"(?ms)^\[package\]\s*$(.*?)(?=^\[|\Z)", manifest)
    return package.group(1) if package is not None else ""


def declared_project_license(root: Path) -> str:
    """Return the root package SPDX license from Cargo.toml, or NOASSERTION.

    ``license-file`` is not an SPDX license identifier. A manifest that only
    names a license file keeps NOASSERTION here; the path is reported separately
    by :func:`declared_project_license_file`.
    """
    section = _root_package_section(root)
    license_match = re.search(r'(?m)^\s*license\s*=\s*"([^"]+)"', section)
    if license_match:
        return license_match.group(1)
    return "NOASSERTION"


def declared_project_license_file(root: Path) -> str:
    """Return the Cargo.toml ``license-file`` path, or an empty string."""
    section = _root_package_section(root)
    file_match = re.search(r'(?m)^\s*license-file\s*=\s*"([^"]+)"', section)
    return file_match.group(1) if file_match else ""


def license_file_is_shipped(license_file: str) -> bool:
    """True only for a root LICENSE/NOTICE that the packagers copy verbatim.

    Mirrors ``generate-third-party-notices.py`` so the two metadata writers use
    the same shipped/not-shipped wording.
    """
    normalized = (license_file or "").strip().replace("\\", "/")
    return PurePosixPath(normalized).parts in {("LICENSE",), ("NOTICE",)}


def validate_declared_project_license(
    root: Path, project_license: str, project_license_file: str = ""
) -> str:
    """Fail closed unless the declared license is backed by its authoritative text.

    Shares :func:`dist_common.validate_project_license` with the disclosure
    generator so the two metadata writers cannot drift.
    """
    try:
        return dist_common.validate_project_license(
            root, project_license, project_license_file
        )
    except dist_common.ProjectLicenseError as error:
        raise MetadataError(str(error)) from error


def declared_project_copyright(root: Path) -> str:
    """Return the first Copyright line in NOTICE, or NOASSERTION when absent."""
    try:
        notice = (root / "NOTICE").read_text(encoding="utf-8")
    except OSError:
        return "NOASSERTION"
    for line in notice.splitlines():
        line = line.strip()
        if re.fullmatch(r"(?i)copyright\b.*", line):
            return line
    return "NOASSERTION"


def package_license_files(package: dict) -> list[Path]:
    manifest = package.get("manifest_path")
    if not manifest:
        return []
    package_root = Path(manifest).parent
    if not package_root.is_dir():
        return []
    files = {
        path
        for path in package_root.iterdir()
        if path.is_file() and LICENSE_FILE_RE.fullmatch(path.name)
    }
    declared = package.get("license_file")
    if declared:
        path = package_root / declared
        if path.is_file():
            files.add(path)
    return sorted(files, key=lambda path: path.name)


def relevant_assets(root: Path) -> list[Path]:
    assets = root / "assets"
    if not assets.is_dir():
        return []
    return sorted(
        (
            path
            for path in assets.rglob("*")
            if path.is_file() and ASSET_FILE_RE.search(path.name)
        ),
        key=lambda path: path.relative_to(root).as_posix(),
    )


def spdx_package_id(package: dict) -> str:
    slug = re.sub(r"[^A-Za-z0-9.-]+", "-", f"{package['name']}-{package['version']}")
    suffix = sha256_bytes(package["id"].encode("utf-8"))[:12]
    return f"SPDXRef-Package-{slug}-{suffix}"


def normalized_spdx_license(expression: str | None) -> str:
    if not expression:
        return "NOASSERTION"
    normalized = re.sub(r"\s*/\s*", " OR ", expression.strip())
    if re.fullmatch(r"[A-Za-z0-9.+() -]+", normalized) is None:
        return "NOASSERTION"
    return normalized


def validate_spdx(document: dict) -> None:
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
        raise MetadataError("SPDX document is missing: " + ", ".join(missing))
    if document["spdxVersion"] != "SPDX-2.3" or document["dataLicense"] != "CC0-1.0":
        raise MetadataError("SPDX version or data license is invalid")
    packages = document["packages"]
    if not isinstance(packages, list) or not packages:
        raise MetadataError("SPDX document has no packages")
    ids = [package.get("SPDXID") for package in packages]
    if not all(isinstance(package_id, str) and package_id.startswith("SPDXRef-Package-") for package_id in ids):
        raise MetadataError("SPDX package identifier is invalid")
    if len(ids) != len(set(ids)):
        raise MetadataError("SPDX package identifiers are not unique")
    described = document["documentDescribes"]
    if not described or any(package_id not in ids for package_id in described):
        raise MetadataError("SPDX documentDescribes does not reference a package")
    valid_ids = set(ids) | {"SPDXRef-DOCUMENT"}
    for relationship in document["relationships"]:
        if (
            relationship.get("spdxElementId") not in valid_ids
            or relationship.get("relatedSpdxElement") not in valid_ids
            or not relationship.get("relationshipType")
        ):
            raise MetadataError("SPDX relationship references an unknown identifier")


def render_spdx(root: Path, exclude_values: list[str] | None = None) -> str:
    metadata = cargo_metadata(root)
    root_id = metadata["resolve"]["root"]
    packages_by_id = {package["id"]: package for package in metadata["packages"]}
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    pending = [root_id]
    reachable: set[str] = set()
    while pending:
        package_id = pending.pop()
        if package_id in reachable:
            continue
        node = nodes.get(package_id)
        if node is None:
            raise MetadataError(f"cargo metadata omitted resolution node {package_id}")
        reachable.add(package_id)
        pending.extend(
            dependency["pkg"]
            for dependency in node["deps"]
            if dependency["pkg"] in packages_by_id
        )
    packages = sorted(
        (
            packages_by_id[package_id]
            for package_id in reachable
            if package_id != root_id
        ),
        key=lambda package: (
            package["name"].casefold(),
            package["version"],
            package["id"],
        ),
    )
    root_package = packages_by_id[root_id]
    checksums = lock_checksums(root)
    source = source_snapshot(root, exclude_values or [])
    project_license = declared_project_license(root)
    project_license_file = declared_project_license_file(root)
    project_license_note = validate_declared_project_license(
        root, project_license, project_license_file
    )
    project_copyright = declared_project_copyright(root)
    missing_license_text = [package for package in packages if not package_license_files(package)]
    assets = relevant_assets(root)
    ids = {package["id"]: spdx_package_id(package) for package in packages}
    root_spdx_id = f"SPDXRef-Package-inkling-{root_package['version']}"
    ids[root_id] = root_spdx_id

    root_comment = (
        f"project_license={project_license};"
        f"cargo_lock_sha256={sha256_file(root / 'Cargo.lock')};"
        f"source_tree_sha256={source['source_tree_sha256']};"
        f"source_set={source['source_set']}"
    )
    if project_license_file:
        if project_license == "NOASSERTION":
            if license_file_is_shipped(project_license_file):
                root_comment += (
                    f";Cargo.toml license-file={project_license_file} is the "
                    "project-wide license text shipped with this package"
                )
            else:
                root_comment += (
                    f";Cargo.toml license-file={project_license_file} is "
                    "declared in the manifest but is not shipped with this "
                    "package; the packaged LICENSE and NOTICE files carry the "
                    "shipped text"
                )
        else:
            root_comment += (
                f";Cargo.toml license-file={project_license_file} is additional "
                f"to the declared license {project_license}"
            )
    if project_license_note:
        root_comment += f";license_note={project_license_note}"

    spdx_packages = [
        {
            "SPDXID": root_spdx_id,
            "name": root_package["name"],
            "versionInfo": root_package["version"],
            "downloadLocation": "NOASSERTION",
            "filesAnalyzed": False,
            "licenseConcluded": project_license,
            "licenseDeclared": project_license,
            "copyrightText": project_copyright,
            "primaryPackagePurpose": "APPLICATION",
            "comment": root_comment,
        }
    ]
    for package in packages:
        raw_license = package.get("license") or "NOASSERTION"
        license_expression = normalized_spdx_license(package.get("license"))
        checksum = checksums.get((package["name"], package["version"]))
        repository = package.get("repository") or "NOASSERTION"
        purl_version = urllib.parse.quote(package["version"], safe="._-")
        purl_name = urllib.parse.quote(package["name"], safe="._-")
        missing_text = not package_license_files(package)
        item = {
            "SPDXID": ids[package["id"]],
            "name": package["name"],
            "versionInfo": package["version"],
            "downloadLocation": repository,
            "filesAnalyzed": False,
            "licenseConcluded": license_expression,
            "licenseDeclared": license_expression,
            "copyrightText": "NOASSERTION",
            "primaryPackagePurpose": "LIBRARY",
            "externalRefs": [
                {
                    "referenceCategory": "PACKAGE-MANAGER",
                    "referenceType": "purl",
                    "referenceLocator": f"pkg:cargo/{purl_name}@{purl_version}",
                }
            ],
            "comment": (
                f"manifest_license={raw_license};"
                f"license_text_missing={'yes' if missing_text else 'no'};"
                f"source={package.get('source') or 'path/vendor'}"
            ),
        }
        if checksum:
            item["checksums"] = [{"algorithm": "SHA256", "checksumValue": checksum}]
        spdx_packages.append(item)

    # Logical record for code copied from zorite-editor. Cargo metadata cannot
    # discover it now that the crate is neither a dependency nor vendored, so
    # the notices hardcode the same attribution; keep the SBOM consistent.
    derived_id = (
        "SPDXRef-Package-zorite-editor-derived-portions-"
        + ZORITE_DERIVED_VERSION
    )
    spdx_packages.append(
        {
            "SPDXID": derived_id,
            "name": ZORITE_DERIVED_NAME,
            "versionInfo": ZORITE_DERIVED_VERSION,
            "downloadLocation": ZORITE_DERIVED_DOWNLOAD,
            "filesAnalyzed": False,
            "licenseConcluded": "MIT",
            "licenseDeclared": "MIT",
            "copyrightText": "NOASSERTION",
            "primaryPackagePurpose": "LIBRARY",
            "externalRefs": [
                {
                    "referenceCategory": "PACKAGE-MANAGER",
                    "referenceType": "purl",
                    "referenceLocator": ZORITE_DERIVED_PURL,
                }
            ],
            "comment": ZORITE_DERIVED_NOTE,
        }
    )

    # The package test in `check-ci-package.py` requires the SBOM package array
    # to be ordered by SPDXID, so emit it in that order here as well instead of
    # relying on the (name-ordered) Cargo traversal.
    spdx_packages.sort(key=lambda package: package["SPDXID"])

    relationship_set: set[tuple[str, str, str]] = {
        ("SPDXRef-DOCUMENT", "DESCRIBES", root_spdx_id),
        (root_spdx_id, "DEPENDS_ON", derived_id),
    }
    for package_id in reachable:
        for dependency in nodes[package_id]["deps"]:
            related = dependency["pkg"]
            if related in reachable:
                relationship_set.add(
                    (ids[package_id], "DEPENDS_ON", ids[related])
                )
    relationships = [
        {
            "spdxElementId": source_id,
            "relationshipType": relation,
            "relatedSpdxElement": target_id,
        }
        for source_id, relation, target_id in sorted(relationship_set)
    ]
    document = {
        "SPDXID": "SPDXRef-DOCUMENT",
        "spdxVersion": "SPDX-2.3",
        "dataLicense": "CC0-1.0",
        "name": f"Inkling-{root_package['version']}",
        "documentNamespace": (
            "https://spdx.org/spdxdocs/inkling-"
            f"{root_package['version']}-{sha256_file(root / 'Cargo.lock')[:24]}-"
            f"{source['source_tree_sha256'][:24]}"
        ),
        "creationInfo": {
            "created": "1980-01-01T00:00:00Z",
            "creators": ["Tool: Inkling release-metadata.py"],
            "comment": "Deterministic zero build timestamp; package identity comes from Cargo.lock and the source manifest.",
        },
        "documentDescribes": [root_spdx_id],
        "packages": spdx_packages,
        "relationships": relationships,
        "comment": (
            f"project_license={project_license};"
            f"source_tree_sha256={source['source_tree_sha256']};"
            f"license_text_missing_count={len(missing_license_text)};"
            f"asset_license_not_declared_count={len(assets)}"
        ),
    }
    validate_spdx(document)
    return json.dumps(
        document,
        ensure_ascii=False,
        sort_keys=True,
        indent=2,
        separators=(",", ": "),
    ) + "\n"


def render_notices(root: Path, exclude_values: list[str] | None = None) -> str:
    metadata = cargo_metadata(root)
    packages = reachable_packages(metadata)
    checksums = lock_checksums(root)
    source = source_snapshot(root, exclude_values or [])
    project_license = declared_project_license(root)
    project_license_file = declared_project_license_file(root)
    project_license_note = validate_declared_project_license(
        root, project_license, project_license_file
    )
    project_copyright = declared_project_copyright(root)
    if project_license == "NOASSERTION":
        project_status = [
            "project_license=NOASSERTION",
            "The Inkling source tree and Cargo.toml do not declare a project license.",
            "No project license is granted or inferred by this notice. The repository",
            "owner must choose and add a project license before source or binary",
            "redistribution.",
        ]
    else:
        project_status = [
            f"project_license={project_license}",
            "The project license value above is declared by Cargo.toml.",
            "The authoritative license text is in LICENSE.",
            "This notice reports that declaration; it does not replace its license text.",
        ]
        if project_copyright != "NOASSERTION":
            project_status.append("Copyright attribution is recorded in NOTICE.")
        if project_license_note:
            project_status.append(project_license_note)
    if project_license_file:
        if project_license == "NOASSERTION":
            project_status.append(
                f"Cargo.toml license-file: {project_license_file} (not an SPDX "
                "license identifier; the SBOM license fields remain "
                "NOASSERTION)."
            )
            if license_file_is_shipped(project_license_file):
                project_status.append(
                    "See the license file shipped with this package: "
                    f"{project_license_file}."
                )
            else:
                project_status.append(
                    "The license file is declared in Cargo.toml as "
                    f"{project_license_file}, which is not shipped with this "
                    "package; see the LICENSE and NOTICE files shipped with "
                    "this package."
                )
        else:
            project_status.append(
                f"Cargo.toml license-file: {project_license_file} (not an SPDX "
                "license identifier; it is additional to the declared license "
                f"{project_license})."
            )
    lines = [
        "INKLING THIRD-PARTY NOTICES",
        "===========================",
        "",
        f"format=inkling-third-party-v{SCHEMA}",
        "generated_from=Cargo.lock + cargo metadata --locked",
        f"cargo_lock_sha256={sha256_file(root / 'Cargo.lock')}",
        f"source_set={source['source_set']}",
        f"source_file_count={source['source_file_count']}",
        f"source_excludes={json.dumps(source['source_excludes'], ensure_ascii=False, separators=(',', ':'))}",
        f"source_tree_sha256={source['source_tree_sha256']}",
        "",
        "Project license status",
        "----------------------",
        *project_status,
        "",
        "Named release components",
        "------------------------",
    ]
    by_name: dict[str, list[dict]] = {}
    for package in packages:
        by_name.setdefault(package["name"], []).append(package)
    for label, names in (
        ("Zorite Markdown", ("zorite-markdown",)),
        ("Mermaid renderer", ("merman", "merman-unicode-linebreak")),
        ("RaTeX math renderer", ("ratex-parser", "ratex-layout", "ratex-svg")),
    ):
        for name in names:
            for package in by_name.get(name, []):
                lines.append(
                    f"{label}: {package['name']} {package['version']} "
                    f"license={package.get('license') or 'NOASSERTION'} "
                    f"repository={package.get('repository') or 'NOASSERTION'}"
                )
    lines.append(
        f"Zorite editor derived portions: zorite-editor "
        f"{ZORITE_DERIVED_VERSION} license=MIT "
        f"source={ZORITE_DERIVED_SOURCE} "
        "(portions copied into src/editor; the crate is no longer a dependency)"
    )
    lines.extend(
        [
            "",
            "Resolved Cargo packages",
            "-----------------------",
            "name\tversion\tlicense\tsource\tchecksum\trepository",
        ]
    )
    for package in packages:
        key = (package["name"], package["version"])
        source = package.get("source") or "path/vendor"
        lines.append(
            "\t".join(
                (
                    package["name"],
                    package["version"],
                    package.get("license") or "NOASSERTION",
                    source,
                    checksums.get(key, "NOCHECKSUM"),
                    package.get("repository") or "NOASSERTION",
                )
            )
        )

    lines.extend(
        [
            "",
            "Upstream license texts available in locked sources",
            "---------------------------------------------------",
        ]
    )
    license_sections: list[tuple[str, Path]] = []
    license_text_missing: list[dict] = []
    for package in packages:
        files = package_license_files(package)
        if not files:
            license_text_missing.append(package)
        for path in files:
            label = f"{package['name']} {package['version']}: {path.name}"
            license_sections.append((label, path))
    lines.extend(
        [
            f"license_text_package_count={len(packages)}",
            f"license_text_present_package_count={len(packages) - len(license_text_missing)}",
            f"license_text_missing_count={len(license_text_missing)}",
            "license_text_missing_packages:",
        ]
    )
    if not license_text_missing:
        lines.append("NONE")
    for package in license_text_missing:
        lines.append(
            f"- {package['name']} {package['version']} "
            f"license={package.get('license') or 'NOASSERTION'}"
        )
    lines.append("")
    if not license_sections:
        lines.append("NONE")
    for label, path in license_sections:
        lines.extend(
            (
                f"--- {label} (sha256={sha256_file(path)}) ---",
                path.read_text(encoding="utf-8"),
            )
        )

    lines.extend(
        [
            "",
            "Packaged visual assets and fonts",
            "--------------------------------",
            "Bundled font files: NONE. The desktop UI uses operating-system fonts.",
            "asset_source=NOASSERTION; asset_license=NOASSERTION",
            "Only repository files under assets/ are listed here; bench/ is not packaged.",
        ]
    )
    assets = relevant_assets(root)
    lines.extend(
        [
            f"asset_count={len(assets)}",
            f"asset_license_not_declared_count={len(assets)}",
            "asset_license_status=NOT_DECLARED",
            "path\tsha256\tsource_status\tlicense_status",
        ]
    )
    for path in assets:
        lines.append(
            f"{path.relative_to(root).as_posix()}\t{sha256_file(path)}\t"
            "NOT_DECLARED\tNOT_DECLARED"
        )
    if not assets:
        lines.append("NONE")

    lines.extend(
        [
            "",
            "Notes",
            "-----",
            "License expressions and checksums above are locked package metadata.",
            "Where an upstream package does not ship a license file, retain its",
            "repository and package identity when distributing this notice.",
            "This machine-readable inventory is a disclosure aid, not legal advice.",
            "",
        ]
    )
    return "\n".join(lines)


def signing_status(platform_name: str, code_signing: str | None) -> tuple[str, str]:
    if platform_name == "macos":
        signing = code_signing or "ad-hoc"
        if signing in ("ad-hoc", "developer-id"):
            return signing, "yes" if signing == "developer-id" else "no"
    elif platform_name == "windows":
        signing = code_signing or "none"
        if signing in ("none", "authenticode"):
            return signing, "not-applicable"
    elif platform_name == "linux" and code_signing in (None, "none"):
        return "none", "not-applicable"
    raise MetadataError(f"invalid signing mode {code_signing!r} for {platform_name}")


def distribution_text(
    root: Path, platform_name: str, code_signing: str | None = None,
    package_mode: str = "trial",
) -> str:
    signing, notarized = package_signing(platform_name, code_signing, package_mode)
    common = [
        "INKLING DISTRIBUTION STATUS",
        "===========================",
        f"platform={platform_name}",
        f"project_license={declared_project_license(root)}",
        f"package_mode={package_mode}",
        f"public_distribution_claim={'yes' if package_mode == 'public-release' else 'no'}",
        f"code_signing={signing}",
    ]
    if platform_name == "macos":
        official = signing == "developer-id"
        common.extend(
            (
                f"developer_id_signed={notarized}",
                f"hardened_runtime={notarized}",
                f"notarized={notarized}",
                "installer=none",
            )
        )
        if official:
            common.append("This archive includes a notarized Developer ID signed app.")
        elif package_mode == "public-release":
            common.extend(
                (
                    "This archive uses an ad-hoc signature. Developer ID signing and Apple",
                    "notarization are unavailable, so Gatekeeper may prevent launch.",
                )
            )
        else:
            common.extend(
                (
                    "Gatekeeper: this ZIP is for local testing; Distribution does not",
                    "have Developer ID signing or Apple notarization.",
                )
            )
    elif platform_name == "windows":
        common.extend(
            (
                "installer=none",
                "SmartScreen reputation=not-evaluated",
            )
        )
        if signing == "none":
            common.append("This executable is unsigned. Windows SmartScreen may require confirmation.")
    elif platform_name == "linux":
        common.extend(
            (
                "package_format=portable-tar.gz",
                "self_contained_runtime=no",
            )
        )
    else:
        raise MetadataError(f"unsupported platform: {platform_name}")
    return "\n".join(common) + "\n"


def package_signing(
    platform_name: str, code_signing: str | None, package_mode: str
) -> tuple[str, str]:
    signing, notarized = signing_status(platform_name, code_signing)
    if package_mode not in ("trial", "public-release"):
        raise MetadataError(f"invalid package mode: {package_mode!r}")
    return signing, notarized


def write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    # Path.write_text() did not gain the newline keyword until Python 3.10.
    # Keep macOS's system Python 3.9 and other supported runners working.
    with path.open("w", encoding="utf-8", newline="\n") as output:
        output.write(text)


def detect_rustc_version() -> str:
    try:
        result = subprocess.run(
            ["rustc", "--version"],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            check=False,
        )
    except OSError as error:
        raise MetadataError("could not obtain a valid rustc version") from error
    output = result.stdout.decode("utf-8", "replace")
    version_lines = [
        line.strip()
        for line in output.splitlines()
        if re.fullmatch(
            r"rustc \d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?"
            r" \([0-9a-f]+ \d{4}-\d{2}-\d{2}\)",
            line.strip(),
        )
    ]
    if result.returncode != 0 or not version_lines:
        raise MetadataError("could not obtain a valid rustc version")
    return version_lines[-1]


def verified_revision(
    root: Path, requested: str | None, evidence_scope: str
) -> tuple[str, str, str]:
    head, dirty = git_revision_state(root)
    requested = requested or os.environ.get("INKLING_SOURCE_REVISION")
    if requested == UNVERSIONED:
        return UNVERSIONED, "unversioned", "no"
    if requested and re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}", requested) is None:
        raise MetadataError(
            "INKLING_SOURCE_REVISION must be a 40/64-character lowercase Git hash "
            f"or {UNVERSIONED}, got {requested!r}"
        )
    if head is None:
        return UNVERSIONED, "unversioned", "no"
    if requested and requested != head:
        raise MetadataError(
            f"requested source revision {requested} does not match Git HEAD {head}"
        )
    if dirty:
        if requested:
            raise MetadataError(
                f"tracked files are dirty at source revision {head}; "
                "cannot claim an exact revision"
            )
        return head, "dirty", "yes"
    return head, ("exact" if evidence_scope == "ci" else "local-clean"), "yes"


def build_info(
    root: Path,
    *,
    platform_name: str,
    architecture: str,
    version: str,
    artifact: str,
    bundle_id: str,
    binary: Path,
    binary_relative: str,
    exclude_values: list[str] | None = None,
    sbom: Path | None = None,
    code_signing: str | None = None,
    package_mode: str = "trial",
) -> str:
    if not binary.is_file():
        raise MetadataError(f"packaged binary is missing: {binary}")
    source = source_snapshot(root, exclude_values or [])
    evidence_scope = "ci" if os.environ.get("GITHUB_ACTIONS") == "true" else "local"
    revision, source_state, source_verifiable = verified_revision(
        root, None, evidence_scope
    )
    build_id = os.environ.get("INKLING_BUILD_ID", "local-unassigned")
    if not re.fullmatch(r"[A-Za-z0-9._:-]{1,128}", build_id):
        raise MetadataError(f"INKLING_BUILD_ID contains unsupported characters: {build_id!r}")
    rustc_version = detect_rustc_version()
    build_host = f"{platform.system().lower()}-{platform.machine().lower()}"
    if not build_host.strip("-") or "\n" in build_host:
        raise MetadataError("could not determine a non-empty build host")
    if (
        not bundle_id
        or re.fullmatch(r"[A-Za-z0-9](?:[A-Za-z0-9.-]*[A-Za-z0-9])?", bundle_id) is None
        or ".." in bundle_id
    ):
        raise MetadataError(f"invalid bundle id: {bundle_id!r}")
    artifact = artifact.strip()
    if not artifact:
        raise MetadataError("artifact must be a name or the literal none")
    if artifact == "none":
        artifact_kind = "staging"
    else:
        if "/" in artifact or "\\" in artifact or artifact.startswith(".") or ".." in artifact:
            raise MetadataError(f"invalid artifact name: {artifact!r}")
        artifact_kind = "archive"
    acceptance_eligible = (
        "yes"
        if evidence_scope == "ci" and source_state == "exact" and source_verifiable == "yes"
        else "no"
    )
    sbom_lines: list[str] = []
    if sbom is not None:
        try:
            sbom_document = json.loads(sbom.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as error:
            raise MetadataError(f"could not read SPDX SBOM: {error}")
        if not isinstance(sbom_document, dict):
            raise MetadataError("SPDX SBOM is not a JSON object")
        validate_spdx(sbom_document)
        sbom_lines = [
            f"sbom_sha256={sha256_file(sbom)}",
            f"sbom_package_count={len(sbom_document['packages'])}",
        ]
    signing, notarized = package_signing(platform_name, code_signing, package_mode)
    if package_mode == "public-release" and artifact_kind != "archive":
        raise MetadataError("public release requires a completed archive")
    lines = [
        "INKLING BUILD INFORMATION",
        f"schema={SCHEMA}",
        "product=Inkling",
        f"version={version}",
        f"platform={platform_name}",
        f"architecture={architecture}",
        f"artifact={artifact}",
        f"artifact_kind={artifact_kind}",
        f"package_mode={package_mode}",
        f"binary_relative={binary_relative}",
        f"source_tree_sha256={source['source_tree_sha256']}",
        f"source_set={source['source_set']}",
        f"source_excludes={json.dumps(source['source_excludes'], ensure_ascii=False, separators=(',', ':'))}",
        f"source_revision={revision}",
        f"source_state={source_state}",
        f"source_verifiable={source_verifiable}",
        f"build_id={build_id}",
        f"build_host={build_host}",
        f"rustc={rustc_version}",
        f"python={platform.python_version()}",
        f"evidence_scope={evidence_scope}",
        f"acceptance_eligible={acceptance_eligible}",
        f"bundle_id={bundle_id}",
        *sbom_lines,
        f"code_signing={signing}",
        f"notarized={notarized}",
        "",
    ]
    return "\n".join(lines)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Generate Inkling release notices/provenance")
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    parser.add_argument(
        "--exclude",
        action="append",
        default=[],
        help="additional generated path to omit from the source set; repeatable",
    )
    subparsers = parser.add_subparsers(dest="command", required=True)

    notices = subparsers.add_parser("notices")
    notices.add_argument("--output", type=Path, required=True)

    sbom = subparsers.add_parser("sbom")
    sbom.add_argument("--output", type=Path, required=True)

    distribution = subparsers.add_parser("distribution")
    distribution.add_argument("--platform", required=True, choices=("macos", "windows", "linux"))
    distribution.add_argument("--code-signing", choices=("ad-hoc", "developer-id", "none", "authenticode"))
    distribution.add_argument("--package-mode", choices=("trial", "public-release"), default="trial")
    distribution.add_argument("--output", type=Path, required=True)

    tree_hash = subparsers.add_parser("tree-hash")
    subparsers.add_parser("source-state")
    manifest = subparsers.add_parser("source-manifest")
    manifest.add_argument("--output", type=Path)

    info = subparsers.add_parser("build-info")
    info.add_argument("--platform", required=True, choices=("macos", "windows", "linux"))
    info.add_argument("--architecture", required=True)
    info.add_argument("--version", required=True)
    info.add_argument("--artifact", required=True)
    info.add_argument("--bundle-id", required=True)
    info.add_argument("--binary", type=Path, required=True)
    info.add_argument("--binary-relative", required=True)
    info.add_argument("--output", type=Path, required=True)
    info.add_argument("--sbom", type=Path)
    info.add_argument("--code-signing", choices=("ad-hoc", "developer-id", "none", "authenticode"))
    info.add_argument("--package-mode", choices=("trial", "public-release"), default="trial")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    if sys.version_info < (3, 9):
        print("release-metadata.py requires Python 3.9 or newer", file=sys.stderr)
        return 2
    args = parse_args(argv)
    root = args.root.resolve()
    try:
        if args.command == "notices":
            write_text(args.output, render_notices(root, args.exclude))
        elif args.command == "sbom":
            write_text(args.output, render_spdx(root, args.exclude))
        elif args.command == "distribution":
            write_text(args.output, distribution_text(root, args.platform, args.code_signing, args.package_mode))
        elif args.command == "tree-hash":
            print(source_tree_hash(root, args.exclude))
        elif args.command == "source-state":
            print(
                json.dumps(
                    source_snapshot(root, args.exclude),
                    ensure_ascii=False,
                    sort_keys=True,
                    separators=(",", ":"),
                )
            )
        elif args.command == "source-manifest":
            output = args.output or (root / SOURCE_MANIFEST_NAME)
            write_source_manifest(root, args.exclude, output)
        elif args.command == "build-info":
            write_text(
                args.output,
                build_info(
                    root,
                    platform_name=args.platform,
                    architecture=args.architecture,
                    version=args.version,
                    artifact=args.artifact,
                    bundle_id=args.bundle_id,
                    binary=args.binary,
                    binary_relative=args.binary_relative,
                    exclude_values=args.exclude,
                    sbom=args.sbom,
                    code_signing=args.code_signing,
                    package_mode=args.package_mode,
                ),
            )
        else:
            raise MetadataError(f"unknown command: {args.command}")
    except (OSError, MetadataError, KeyError, ValueError) as error:
        print(f"release-metadata.py: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
