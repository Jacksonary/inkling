#!/usr/bin/env python3
"""Generate auditable third-party notices and an SPDX 2.3 JSON SBOM.

Inputs are facts, not guesses:

* ``cargo metadata`` supplies component versions and SPDX license expressions.
* ``cargo tree`` (normal+build, union of macOS arm64, Linux x86_64, and Windows
  x64) supplies the release component set. Dev-only packages are excluded.
* ``Cargo.lock`` supplies registry checksums.
* Each registry/vendored package directory supplies its own license files.
* ``merman-render``'s ``THIRD_PARTY_LICENSES`` directory supplies bundled
  Mermaid/D3/rough.js attributions.
* ``ratex-katex-fonts/fonts`` supplies the embedded KaTeX font binaries, the
  upstream OFL text, and the font notice.
* ``assets/`` supplies the project icon/logo files. They carry no third-party
  license statement in this repository; the notices mark that as an owner
  decision instead of inventing a license.

When a crate declares a license but ships no license file, the generator uses
one of the checked-in canonical texts in ``scripts/license-texts``. That
directory records the upstream URL, retrieval date, and SHA-256 for every
canonical text. Generation fails closed if a required identifier has no text.

Output is deterministic for a fixed Cargo.lock and registry content: fixed
generation time (SOURCE_DATE_EPOCH, default 1980-01-01T00:00:00Z), sorted
components, sorted licence texts, and canonical JSON.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
from pathlib import Path, PurePosixPath
from urllib.parse import quote

sys.path.insert(0, str(Path(__file__).resolve().parent))

from dist_common import (  # noqa: E402
    TARGETS,
    canonical_json_bytes,
    fail,
    generated_at,
    sha256_bytes,
    sha256_file,
    source_date_epoch,
    source_manifest_sha256,
)

SCHEMA_NOTICES = "inkling-third-party-notices/v1"
SCHEMA_SBOM = "inkling-spdx-sbom/v1"
SCHEMA_MANIFEST = "inkling-disclosure-manifest/v1"
ROOT_PACKAGE_NAME = "inkling"
OWNER_DECISION_DOC = "docs/license-owner-decision.md"
PROJECT_ASSET_LICENSE_STATUS = (
    "NOASSERTION: repository asset with no separate third-party license file; "
    "owner must confirm ownership/authorization before public distribution"
)

LICENSE_FILE_NAMES = {
    "license",
    "licence",
    "copying",
    "copyright",
    "notice",
    "notices",
    "unlicense",
    "ofl.txt",
    "font_notice.txt",
}
LICENSE_FILE_PREFIXES = (
    "license-",
    "license.",
    "licence-",
    "licence.",
    "copying.",
    "notice.",
    "notices.",
    "unlicense.",
    "third_party_notices",
)
NON_TEXT_SUFFIXES = {".rs", ".toml", ".json", ".lock", ".html", ".css", ".js", ".map"}
FONT_SUFFIXES = {".ttf", ".otf", ".woff", ".woff2"}
SPDX_OPERATORS = {"AND", "OR", "WITH"}


class GenerationError(Exception):
    pass


def run(command: list[str], *, cwd: Path) -> str:
    completed = subprocess.run(
        command,
        cwd=cwd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    if completed.returncode != 0:
        raise GenerationError(
            f"command failed ({completed.returncode}): {' '.join(command)}\n"
            + completed.stderr.strip()
        )
    return completed.stdout


def run_cargo(cargo: str, arguments: list[str], *, cwd: Path) -> str:
    """Prefer offline resolution; retry online only when the local cache lacks data."""
    offline = [cargo, *arguments, "--offline"]
    try:
        return run(offline, cwd=cwd)
    except GenerationError as offline_error:
        try:
            return run([cargo, *arguments], cwd=cwd)
        except GenerationError as online_error:
            raise GenerationError(
                "cargo resolution failed offline and online.\n"
                f"offline: {offline_error}\n"
                f"online: {online_error}"
            ) from online_error


def load_metadata(root: Path, cargo: str, metadata_json: Path | None) -> dict:
    if metadata_json is not None:
        return json.loads(metadata_json.read_text(encoding="utf-8"))
    text = run_cargo(
        cargo,
        ["metadata", "--locked", "--format-version", "1"],
        cwd=root,
    )
    return json.loads(text)


def load_components(
    root: Path, cargo: str, components_json: Path | None
) -> list[tuple[str, str]]:
    if components_json is not None:
        raw = json.loads(components_json.read_text(encoding="utf-8"))
        pairs = raw["components"] if isinstance(raw, dict) else raw
        return sorted({(item["name"], item["version"]) for item in pairs})

    pairs: set[tuple[str, str]] = set()
    for target in TARGETS:
        text = run_cargo(
            cargo,
            [
                "tree",
                "--locked",
                "--prefix",
                "none",
                "--no-dedupe",
                "--edges",
                "normal,build",
                "--target",
                target,
                "--format",
                "{p}",
            ],
            cwd=root,
        )
        for line in text.splitlines():
            # ``{p}`` renders as ``name vversion`` optionally followed by one or
            # more annotations such as ``(proc-macro)``, ``(build)``, or a
            # ``(path+file:///...)`` source. Path dependencies are part of the
            # release graph, so strip every trailing annotation before parsing;
            # otherwise vendored crates would be silently omitted.
            line = line.strip()
            while True:
                stripped = re.sub(r"\s+\([^()]*\)$", "", line)
                if stripped == line:
                    break
                line = stripped
            match = re.fullmatch(r"(.+) v(\S+)", line)
            if match is None:
                continue
            pairs.add((match.group(1), match.group(2)))
    return sorted(pairs)


def load_lock_checksums(root: Path) -> dict[tuple[str, str], str]:
    """Read Cargo-generated lock fields on Python 3.9, which lacks tomllib."""
    text = (root / "Cargo.lock").read_text(encoding="utf-8")
    checksums: dict[tuple[str, str], str] = {}
    blocks = re.split(r"(?m)^\[\[package\]\][ \t]*$", text)[1:]
    for block in blocks:
        fields = dict(re.findall(r'(?m)^(name|version|checksum)[ \t]*=[ \t]*"([^"]+)"[ \t]*$', block))
        if {"name", "version", "checksum"} <= fields.keys():
            checksums[(fields["name"], fields["version"])] = fields["checksum"]
    return checksums


def package_version(root: Path) -> str:
    text = (root / "Cargo.toml").read_text(encoding="utf-8")
    package = re.search(r"(?ms)^\[package\]\s*$(.*?)(?=^\[|\Z)", text)
    if package is None:
        raise GenerationError("Cargo.toml has no [package] section")
    version = re.search(r'(?m)^\s*version\s*=\s*"([^"]+)"', package.group(1))
    if version is None:
        raise GenerationError("Cargo.toml has no package version")
    return version.group(1)


def vendor_upstream(root: Path, relative: str) -> str:
    patch = root / relative / "VENDOR_PATCH.md"
    try:
        text = patch.read_text(encoding="utf-8")
    except OSError:
        return ""
    match = re.search(
        r"^Upstream:\s*\[`[^`]+`[^\]]*\]\(([^)]+)\)",
        text,
        re.MULTILINE,
    )
    return match.group(1) if match else ""


def source_description(root: Path, package: dict) -> tuple[str, str]:
    source = package.get("source")
    name = package["name"]
    version = package["version"]
    manifest = Path(package["manifest_path"])
    if source is None:
        try:
            relative = manifest.parent.resolve().relative_to(root.resolve()).as_posix()
        except ValueError:
            relative = str(manifest.parent)
        upstream = vendor_upstream(root, relative)
        if relative.startswith("vendor/"):
            return f"path:{relative}", upstream or "NOASSERTION"
        return f"path:{relative}", "NOASSERTION"
    if "crates.io" in source:
        return (
            f"https://crates.io/crates/{name}/{version}",
            f"https://crates.io/crates/{name}/{version}",
        )
    return source, "NOASSERTION"


def collect_package_texts(package_dir: Path) -> tuple[list[dict], dict[str, list[dict]], list[dict]]:
    """Return (own license texts, third-party bundles, embedded font assets)."""
    own: list[dict] = []
    third: dict[str, list[dict]] = {}
    assets: list[dict] = []
    if not package_dir.is_dir():
        return own, third, assets

    for dirpath, dirnames, filenames in os.walk(package_dir):
        dirnames[:] = sorted(
            name for name in dirnames if name not in {".git", "target", "__pycache__", "node_modules"}
        )
        relative_dir = Path(dirpath).relative_to(package_dir)
        parts = relative_dir.parts
        third_index = parts.index("THIRD_PARTY_LICENSES") if "THIRD_PARTY_LICENSES" in parts else None
        licenses_index = parts.index("LICENSES") if "LICENSES" in parts else None
        depth = len(parts)
        limit = 5 if third_index is not None else (4 if licenses_index is not None else 2)
        if depth > limit:
            dirnames[:] = []
            continue
        for filename in sorted(filenames):
            path = Path(dirpath) / filename
            if not path.is_file():
                continue
            relative = path.relative_to(package_dir).as_posix()
            lower = filename.casefold()
            is_asset_font = (
                any(part == "fonts" for part in parts)
                and (Path(filename).suffix.casefold() in FONT_SUFFIXES
                     or lower in {"ofl.txt", "font_notice.txt"})
            )
            if is_asset_font:
                assets.append(
                    {
                        "path": relative,
                        "sha256": sha256_file(path),
                        "size": path.stat().st_size,
                        "kind": "html-font" if Path(filename).suffix.casefold() in FONT_SUFFIXES else "html-font-license",
                    }
                )
                # OFL/FONT_NOTICE belong to the font artifact, not to the
                # crate's own source license. The crate's declared license is
                # handled below (canonical text when no crate-level file exists).
                continue
            is_license = (
                lower in LICENSE_FILE_NAMES
                or lower.startswith(LICENSE_FILE_PREFIXES)
                or third_index is not None
                or licenses_index is not None
            )
            if not is_license:
                continue
            if Path(filename).suffix.casefold() in NON_TEXT_SUFFIXES:
                continue
            try:
                text = path.read_text(encoding="utf-8", errors="replace")
            except OSError:
                continue
            item = {
                "path": relative,
                "sha256": sha256_file(path),
                "text": text if text.endswith("\n") else text + "\n",
            }
            if third_index is not None:
                remainder = parts[third_index + 1 :]
                group = remainder[0] if remainder else "bundled-third-party"
                third.setdefault(group, []).append(item)
            else:
                own.append(item)
    return own, third, assets


def license_ids(expression: str) -> list[str]:
    return [
        token
        for token in re.findall(r"[A-Za-z0-9][A-Za-z0-9.+-]*", expression or "")
        if token not in SPDX_OPERATORS
    ]


def normalize_spdx_expression(expression: str | None) -> str:
    if not expression:
        return "NOASSERTION"
    text = re.sub(r"\s*/\s*", " OR ", expression)
    text = re.sub(r"\s+", " ", text).strip()
    if not text or re.search(r"[^A-Za-z0-9.+\-() ]", text):
        return "NOASSERTION"
    tokens = license_ids(text)
    if not tokens or any(token in {"None", "null"} for token in tokens):
        return "NOASSERTION"
    return text


def load_canonical_texts(script_dir: Path) -> tuple[dict[str, str], dict[str, dict]]:
    base = script_dir / "license-texts"
    sources_path = base / "SOURCES.json"
    try:
        sources = json.loads(sources_path.read_text(encoding="utf-8"))
    except OSError as error:
        raise GenerationError(f"canonical license index is missing: {sources_path} ({error})") from error
    texts: dict[str, str] = {}
    index: dict[str, dict] = {}
    for item in sources.get("licenses", []):
        license_id = item["id"]
        path = base / item["file"]
        try:
            data = path.read_bytes()
        except OSError as error:
            raise GenerationError(f"canonical license text is missing: {path}") from error
        digest = sha256_bytes(data)
        if digest != item.get("sha256"):
            raise GenerationError(
                f"canonical license text {path.name} has SHA-256 {digest}, "
                f"expected {item.get('sha256')}"
            )
        texts[license_id] = data.decode("utf-8")
        index[license_id] = item
    return texts, index


def spdx_id(name: str, version: str, used: set[str]) -> str:
    raw = f"SPDXRef-Package-{name}-{version}"
    cleaned = re.sub(r"[^A-Za-z0-9.-]+", "-", raw).strip("-")
    cleaned = re.sub(r"-{2,}", "-", cleaned)
    if not cleaned:
        cleaned = "SPDXRef-Package-component"
    candidate = cleaned
    suffix = 2
    while candidate in used:
        candidate = f"{cleaned}-{suffix}"
        suffix += 1
    used.add(candidate)
    return candidate


def purl(name: str, version: str) -> str:
    safe = ".-_~"
    return f"pkg:cargo/{quote(name, safe=safe)}@{quote(version, safe=safe)}"


def render_notices(
    *,
    version: str,
    records: list[dict],
    texts: dict[str, dict],
    manifest_digest: str,
    epoch: int,
    canonical_index: dict[str, dict],
) -> str:
    lines: list[str] = []
    lines.append("INKLING THIRD-PARTY NOTICES")
    lines.append("=" * 79)
    lines.append("")
    lines.append(f"Product: Inkling {version}")
    lines.append(
        f"Generated at: {generated_at(epoch)} "
        f"(SOURCE_DATE_EPOCH={epoch}; fixed default 1980-01-01T00:00:00Z)"
    )
    lines.append(f"Candidate source manifest SHA-256: {manifest_digest}")
    lines.append(
        "Scope: release dependency graph for aarch64-apple-darwin, "
        "x86_64-unknown-linux-gnu, and x86_64-pc-windows-msvc "
        "(normal+build dependencies; dev-only packages excluded)."
    )
    lines.append(
        "This file is generated from Cargo.lock/cargo metadata, the locked "
        "registry sources, vendor/zorite-editor, embedded KaTeX fonts, the "
        "Mermaid attribution shipped by merman-render, and repository assets."
    )
    lines.append("")
    lines.append("ROOT PROJECT LICENSE: OWNER DECISION REQUIRED")
    lines.append("-" * 79)
    lines.append(
        "The root Inkling package declares no SPDX license in Cargo.toml and "
        "this repository contains no root LICENSE file. The implementer did "
        "not choose a license on the owner's behalf. The SPDX SBOM records the "
        "root package as NOASSERTION until the owner decides."
    )
    lines.append(f"Decision record: {OWNER_DECISION_DOC}")
    lines.append("")
    lines.append("REPRODUCIBILITY")
    lines.append("-" * 79)
    lines.append(
        "Regenerate with: python3 scripts/generate-third-party-notices.py --check"
    )
    lines.append(
        "The generation timestamp is fixed by SOURCE_DATE_EPOCH (default "
        "315532800). Component order, licence-text order, and JSON keys are sorted."
    )
    lines.append("")
    lines.append("COMPONENT INVENTORY")
    lines.append("-" * 79)
    lines.append(
        "Each Cargo component, bundled attribution group, embedded asset, and "
        "project-owned asset follows. File digests are SHA-256."
    )
    lines.append("")

    for index, record in enumerate(records, start=1):
        lines.append(f"[{index}] {record['name']} {record['version']}".rstrip())
        lines.append(f"    Kind: {record['kind']}")
        lines.append(f"    SPDX license: {record['license_raw'] or 'NOASSERTION'}")
        lines.append(f"    Normalized SPDX: {record['license_normalized']}")
        lines.append(f"    Source: {record['source']}")
        if record.get("checksum"):
            lines.append(f"    Cargo.lock checksum: {record['checksum']}")
        if record.get("bundled_by"):
            lines.append(f"    Bundled by: {record['bundled_by']}")
        if record.get("note"):
            lines.append(f"    Note: {record['note']}")
        if record["text_ids"]:
            lines.append("    License texts: " + ", ".join(record["text_ids"]))
        else:
            lines.append("    License texts: none attached (see owner decision)")
        if record["files"]:
            lines.append("    Files:")
            for item in record["files"]:
                lines.append(f"      - {item['path']}  sha256={item['sha256']}  size={item['size']}")
        lines.append("")

    lines.append("LICENSE TEXTS")
    lines.append("=" * 79)
    lines.append(
        "Texts are deduplicated by SHA-256. A component's 'License texts' list "
        "references the identifiers below."
    )
    lines.append("")
    for text_id in sorted(texts, key=lambda key: texts[key]["id"]):
        item = texts[text_id]
        lines.append(f"### {item['id']}")
        lines.append(f"Source: {item['source']}")
        if item.get("canonical_id"):
            source = canonical_index.get(item["canonical_id"], {})
            if source.get("source"):
                lines.append(f"Upstream: {source['source']}")
        lines.append("-" * 79)
        lines.append(item["text"].rstrip("\n"))
        lines.append("")
    return "\n".join(lines).rstrip("\n") + "\n"


def build_sbom(
    *,
    version: str,
    records: list[dict],
    manifest_digest: str,
    epoch: int,
    packages: dict[tuple[str, str], dict],
) -> dict:
    used: set[str] = set()
    spdx_packages: list[dict] = []
    relationships: list[dict] = []

    root_id = spdx_id(ROOT_PACKAGE_NAME, version, used)
    spdx_packages.append(
        {
            "SPDXID": root_id,
            "name": ROOT_PACKAGE_NAME,
            "versionInfo": version,
            "downloadLocation": "NOASSERTION",
            "filesAnalyzed": False,
            "licenseConcluded": "NOASSERTION",
            "licenseDeclared": "NOASSERTION",
            "copyrightText": "NOASSERTION",
            "comment": (
                "Root license is an owner decision; no root LICENSE is shipped. "
                f"See {OWNER_DECISION_DOC}."
            ),
        }
    )
    relationships.append(
        {
            "spdxElementId": "SPDXRef-DOCUMENT",
            "relationshipType": "DESCRIBES",
            "relatedSpdxElement": root_id,
        }
    )

    record_ids: dict[int, str] = {}
    for record in records:
        identifier = spdx_id(record["name"], record["version"], used)
        record_ids[id(record)] = identifier
        package = {
            "SPDXID": identifier,
            "name": record["name"],
            "versionInfo": record["version"],
            "downloadLocation": record["download_location"],
            "filesAnalyzed": False,
            "licenseConcluded": record["license_normalized"],
            "licenseDeclared": record["license_normalized"],
            "copyrightText": "NOASSERTION",
            "comment": record["note"],
        }
        if record.get("purl"):
            package["externalRefs"] = [
                {
                    "referenceCategory": "PACKAGE-MANAGER",
                    "referenceType": "purl",
                    "referenceLocator": record["purl"],
                }
            ]
        spdx_packages.append(package)
        relationships.append(
            {
                "spdxElementId": root_id,
                "relationshipType": "DEPENDS_ON",
                "relatedSpdxElement": identifier,
            }
        )

    for record in records:
        parent = record.get("bundled_by")
        if parent:
            parent_id = next(
                record_ids[id(item)]
                for item in records
                if item["name"] == parent and item["kind"] in {"cargo", "logical"}
            )
            relationships.append(
                {
                    "spdxElementId": parent_id,
                    "relationshipType": "CONTAINS",
                    "relatedSpdxElement": record_ids[id(record)],
                }
            )

    spdx_packages.sort(key=lambda item: item["SPDXID"])
    relationships.sort(
        key=lambda item: (
            item["relationshipType"],
            item["spdxElementId"],
            item["relatedSpdxElement"],
        )
    )
    return {
        "spdxVersion": "SPDX-2.3",
        "dataLicense": "CC0-1.0",
        "SPDXID": "SPDXRef-DOCUMENT",
        "name": f"Inkling-{version}",
        "documentNamespace": f"https://inkling.invalid/spdx/{manifest_digest}",
        "creationInfo": {
            "created": generated_at(epoch),
            "creators": [
                "Tool: inkling-generate-third-party-notices",
                "Organization: Inkling project",
            ],
        },
        "documentDescribes": [root_id],
        "packages": spdx_packages,
        "relationships": relationships,
    }


def generate(root: Path, metadata_json: Path | None, components_json: Path | None, epoch: int) -> dict[str, bytes]:
    script_dir = Path(__file__).resolve().parent
    metadata = load_metadata(root, os.environ.get("CARGO", "cargo"), metadata_json)
    components = load_components(root, os.environ.get("CARGO", "cargo"), components_json)
    checksums = load_lock_checksums(root)
    canonical_texts, canonical_index = load_canonical_texts(script_dir)
    version = package_version(root)
    manifest_digest = source_manifest_sha256(root)

    packages_by_key: dict[tuple[str, str], dict] = {}
    for package in metadata["packages"]:
        packages_by_key[(package["name"], package["version"])] = package

    texts: dict[str, dict] = {}

    def add_text(text: str, label: str, canonical_id: str | None = None) -> str:
        digest = sha256_bytes(text.encode("utf-8"))
        if digest not in texts:
            texts[digest] = {
                "id": f"LT-{digest[:16]}",
                "source": label,
                "text": text if text.endswith("\n") else text + "\n",
                "canonical_id": canonical_id,
            }
        return texts[digest]["id"]

    records: list[dict] = []

    for name, component_version in components:
        if name == ROOT_PACKAGE_NAME:
            continue
        package = packages_by_key.get((name, component_version))
        if package is None:
            raise GenerationError(
                f"cargo tree listed {name} {component_version}, but cargo metadata did not"
            )
        package_dir = Path(package["manifest_path"]).parent
        own, third, assets = collect_package_texts(package_dir)
        source, download = source_description(root, package)
        license_raw = package.get("license") or ""
        normalized = normalize_spdx_expression(license_raw)
        text_ids: list[str] = []
        for item in own:
            text_ids.append(add_text(item["text"], f"{name} {component_version}: {item['path']}"))
        if not own:
            for license_id in license_ids(license_raw):
                if license_id not in canonical_texts:
                    raise GenerationError(
                        f"{name} {component_version} declares {license_raw!r} but ships no "
                        f"license file, and scripts/license-texts has no canonical {license_id} text"
                    )
                text_ids.append(
                    add_text(
                        canonical_texts[license_id],
                        f"canonical SPDX text for {license_id}",
                        canonical_id=license_id,
                    )
                )
        record = {
            "name": name,
            "version": component_version,
            "kind": "cargo",
            "license_raw": license_raw or "NOASSERTION",
            "license_normalized": normalized,
            "source": source,
            "download_location": download,
            "checksum": checksums.get((name, component_version), ""),
            "purl": purl(name, component_version),
            "text_ids": sorted(set(text_ids)),
            "files": [
                {"path": item["path"], "sha256": item["sha256"], "size": item["size"]}
                for item in assets
            ],
            "note": "",
            "bundled_by": None,
        }
        if assets:
            record["note"] = "Embeds font/asset files listed below."
        records.append(record)

        for group, items in sorted(third.items()):
            if name == "merman-render" and group == "mermaid":
                continue  # represented by the explicit Mermaid record below.
            group_ids = sorted(
                {
                    add_text(item["text"], f"{name} {component_version}: {item['path']}")
                    for item in items
                }
            )
            records.append(
                {
                    "name": f"{group} (bundled with {name})",
                    "version": "NOASSERTION",
                    "kind": "third-party-bundle",
                    "license_raw": "NOASSERTION",
                    "license_normalized": "NOASSERTION",
                    "source": f"{name} {component_version} THIRD_PARTY_LICENSES/{group}",
                    "download_location": "NOASSERTION",
                    "checksum": "",
                    "purl": "",
                    "text_ids": group_ids,
                    "files": [],
                    "note": "Attribution shipped by the parent crate; upstream SPDX was not declared there.",
                    "bundled_by": name,
                }
            )

    # Explicit Mermaid record (merman-render's THIRD_PARTY_LICENSES/mermaid).
    merman = packages_by_key.get(("merman-render", next(
        (version for name, version in components if name == "merman-render"), ""
    )))
    if merman is None:
        raise GenerationError("merman-render is required for Mermaid rendering but is absent")
    mermaid_dir = Path(merman["manifest_path"]).parent / "THIRD_PARTY_LICENSES/mermaid"
    mermaid_texts = []
    if mermaid_dir.is_dir():
        for path in sorted(mermaid_dir.rglob("*")):
            if path.is_file():
                mermaid_texts.append(
                    {
                        "path": path.relative_to(mermaid_dir).as_posix(),
                        "sha256": sha256_file(path),
                        "text": path.read_text(encoding="utf-8", errors="replace"),
                    }
                )
    else:
        raise GenerationError(
            "merman-render does not ship THIRD_PARTY_LICENSES/mermaid; "
            "the Mermaid attribution cannot be verified"
        )
    if not mermaid_texts:
        raise GenerationError(
            "merman-render THIRD_PARTY_LICENSES/mermaid is empty; "
            "the Mermaid attribution cannot be verified"
        )
    mermaid_ids = sorted(
        {
            add_text(
                item["text"] if item["text"].endswith("\n") else item["text"] + "\n",
                f"merman-render {merman['version']}: THIRD_PARTY_LICENSES/mermaid/{item['path']}",
            )
            for item in mermaid_texts
        }
    )
    records.append(
        {
            "name": "Mermaid",
            "version": "12.3.0",
            "kind": "logical",
            "license_raw": "MIT",
            "license_normalized": "MIT",
            "source": "https://github.com/mermaid-js/mermaid",
            "download_location": "https://github.com/mermaid-js/mermaid",
            "checksum": "",
            "purl": "pkg:generic/mermaid@12.3.0",
            "text_ids": mermaid_ids,
            "files": [],
            "note": (
                "merman-render 0.11.0 targets Mermaid 12.3.0 and ships this "
                "attribution; the upstream snapshot revision is not recorded there."
            ),
            "bundled_by": None,
        }
    )

    # Embedded KaTeX fonts (ratex-katex-fonts embeds them with ratex-svg's
    # embed-fonts feature).
    katex = packages_by_key.get(("ratex-katex-fonts", next(
        (version for name, version in components if name == "ratex-katex-fonts"), ""
    )))
    if katex is None:
        raise GenerationError("ratex-katex-fonts is required for embedded math fonts but is absent")
    katex_fonts = []
    katex_texts = []
    katex_fonts_dir = Path(katex["manifest_path"]).parent / "fonts"
    if not katex_fonts_dir.is_dir():
        raise GenerationError("ratex-katex-fonts/fonts is missing; embedded font facts are unavailable")
    for path in sorted(katex_fonts_dir.iterdir()):
        if not path.is_file():
            continue
        relative = path.relative_to(katex_fonts_dir).as_posix()
        if path.suffix.casefold() == ".ttf":
            katex_fonts.append(
                {"path": f"fonts/{relative}", "sha256": sha256_file(path), "size": path.stat().st_size}
            )
        elif path.name.casefold() in {"ofl.txt", "font_notice.txt"}:
            katex_texts.append(
                {
                    "path": relative,
                    "sha256": sha256_file(path),
                    "text": path.read_text(encoding="utf-8", errors="replace"),
                }
            )
    if not katex_fonts or not any(item["path"].casefold() == "ofl.txt" for item in katex_texts):
        raise GenerationError("KaTeX fonts or their OFL text are missing; refusing to under-report")
    katex_ids = sorted(
        {
            add_text(
                item["text"] if item["text"].endswith("\n") else item["text"] + "\n",
                f"ratex-katex-fonts {katex['version']}: fonts/{item['path']}",
            )
            for item in katex_texts
        }
    )
    records.append(
        {
            "name": "KaTeX fonts",
            "version": "NOASSERTION",
            "kind": "logical",
            "license_raw": "OFL-1.1",
            "license_normalized": "OFL-1.1",
            "source": "https://github.com/KaTeX/KaTeX",
            "download_location": "https://github.com/KaTeX/KaTeX",
            "checksum": "",
            "purl": "pkg:generic/katex-fonts",
            "text_ids": katex_ids,
            "files": katex_fonts,
            "note": (
                "Embedded by ratex-svg's embed-fonts feature via ratex-katex-fonts. "
                "Font binaries are OFL-1.1; the Rust crate itself is MIT."
            ),
            "bundled_by": None,
        }
    )

    # Repository icon/logo assets. No third-party license file exists locally.
    project_assets = []
    assets_root = root / "assets"
    if assets_root.is_dir():
        for path in sorted(assets_root.rglob("*")):
            if path.is_file() and path.name != ".DS_Store":
                project_assets.append(
                    {
                        "path": path.relative_to(root).as_posix(),
                        "sha256": sha256_file(path),
                        "size": path.stat().st_size,
                    }
                )
    if not project_assets:
        raise GenerationError("assets/ is empty or missing; package icon facts are unavailable")
    records.append(
        {
            "name": "Inkling project icon and logo assets",
            "version": version,
            "kind": "project-asset",
            "license_raw": "NOASSERTION",
            "license_normalized": "NOASSERTION",
            "source": "repository:assets/",
            "download_location": "NOASSERTION",
            "checksum": "",
            "purl": "",
            "text_ids": [],
            "files": project_assets,
            "note": PROJECT_ASSET_LICENSE_STATUS,
            "bundled_by": None,
        }
    )

    records.sort(key=lambda item: (item["name"].casefold(), item["version"], item["kind"]))
    notices = render_notices(
        version=version,
        records=records,
        texts=texts,
        manifest_digest=manifest_digest,
        epoch=epoch,
        canonical_index=canonical_index,
    ).encode("utf-8")
    sbom = canonical_json_bytes(
        build_sbom(
            version=version,
            records=records,
            manifest_digest=manifest_digest,
            epoch=epoch,
            packages=packages_by_key,
        )
    )
    components_count = len(records)
    manifest = {
        "schema": SCHEMA_MANIFEST,
        "generated_at": generated_at(epoch),
        "source_date_epoch": epoch,
        "source_manifest_sha256": manifest_digest,
        "component_count": components_count,
        "cargo_component_count": sum(1 for item in records if item["kind"] == "cargo"),
        "third_party_bundle_count": sum(1 for item in records if item["kind"] == "third-party-bundle"),
        "logical_component_count": sum(1 for item in records if item["kind"] in {"logical", "project-asset"}),
        "license_text_count": len(texts),
        "files": [
            {"name": "THIRD_PARTY_NOTICES.txt", "sha256": sha256_bytes(notices)},
            {"name": "sbom.spdx.json", "sha256": sha256_bytes(sbom)},
        ],
    }
    return {
        "THIRD_PARTY_NOTICES.txt": notices,
        "sbom.spdx.json": sbom,
        "DISCLOSURE_MANIFEST.json": canonical_json_bytes(manifest),
    }


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    parser.add_argument("--output-dir", type=Path)
    parser.add_argument("--metadata-json", type=Path, help="reuse a cargo metadata JSON document")
    parser.add_argument("--components-json", type=Path, help="reuse a name/version component list")
    parser.add_argument("--source-date-epoch", type=int, default=None)
    parser.add_argument(
        "--check",
        action="store_true",
        help="compare fresh output with --output-dir (default: <root>/third_party) and fail on drift",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    root = args.root.resolve()
    output_dir = (args.output_dir or root / "third_party").resolve()
    try:
        epoch = (
            source_date_epoch(args.source_date_epoch)
            if args.source_date_epoch is not None
            else source_date_epoch()
        )
        generated = generate(root, args.metadata_json, args.components_json, epoch)
    except (GenerationError, OSError, ValueError, KeyError, json.JSONDecodeError) as error:
        print(f"FAIL {error}", file=sys.stderr)
        return 1

    if args.check:
        problems = []
        for name, data in generated.items():
            path = output_dir / name
            try:
                existing = path.read_bytes()
            except OSError:
                problems.append(f"{path} is missing")
                continue
            if existing != data:
                problems.append(
                    f"{path} differs: existing SHA-256 {sha256_bytes(existing)}, "
                    f"regenerated {sha256_bytes(data)}"
                )
        if problems:
            for problem in problems:
                print(f"FAIL {problem}", file=sys.stderr)
            return 1
        print(f"PASS third-party disclosures are current in {output_dir}")
        return 0

    output_dir.mkdir(parents=True, exist_ok=True)
    for name, data in generated.items():
        (output_dir / name).write_bytes(data)
    manifest = json.loads(generated["DISCLOSURE_MANIFEST.json"])
    print(f"Wrote {output_dir / 'THIRD_PARTY_NOTICES.txt'} ({len(generated['THIRD_PARTY_NOTICES.txt'])} bytes)")
    print(f"Wrote {output_dir / 'sbom.spdx.json'} ({len(generated['sbom.spdx.json'])} bytes)")
    print(
        f"Components: {manifest['component_count']} "
        f"(cargo {manifest['cargo_component_count']}, "
        f"bundled {manifest['third_party_bundle_count']}, "
        f"logical/project {manifest['logical_component_count']}); "
        f"license texts: {manifest['license_text_count']}"
    )
    print(f"Source manifest SHA-256: {manifest['source_manifest_sha256']}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
