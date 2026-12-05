#!/usr/bin/env python3
"""Tests for deterministic archives, disclosures, and package metadata."""

from __future__ import annotations

import gzip
import hashlib
import importlib.util
import io
import json
import stat
import sys
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
SCRIPTS = ROOT / "scripts"


def load_module(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


dist_common = load_module("dist_common", SCRIPTS / "dist_common.py")
archive = load_module("deterministic_archive", SCRIPTS / "deterministic-archive.py")
generator = load_module("generate_third_party_notices", SCRIPTS / "generate-third-party-notices.py")

EPOCH = 315_532_800


def make_tree(root: Path) -> Path:
    source = root / "payload"
    (source / "bin").mkdir(parents=True)
    (source / "share" / "doc").mkdir(parents=True)
    (source / "bin" / "inkling").write_bytes(b"#!/bin/sh\necho inkling\n")
    (source / "bin" / "inkling").chmod(0o755)
    (source / "share" / "doc" / "notes.txt").write_bytes(b"notes\n")
    (source / "README.txt").write_bytes(b"readme\n")
    return source


class DeterministicArchiveTests(unittest.TestCase):
    def test_linux_tar_gz_is_bit_identical_and_normalised(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            source = make_tree(base)
            first = base / "first.tar.gz"
            second = base / "second.tar.gz"
            archive.write_tar_gz(source, "Inkling-test", first, EPOCH)
            # Change mtimes and non-executable modes; normalisation must erase it.
            (source / "README.txt").write_bytes(b"readme\n")
            (source / "README.txt").chmod(0o600)
            (source / "share" / "doc" / "notes.txt").write_bytes(b"notes\n")
            archive.write_tar_gz(source, "Inkling-test", second, EPOCH)
            self.assertEqual(first.read_bytes(), second.read_bytes())

            with tarfile.open(first, "r:gz") as bundle:
                members = bundle.getmembers()
            names = [member.name for member in members]
            self.assertEqual(names, sorted(names))
            by_name = {member.name: member for member in members}
            self.assertEqual(by_name["Inkling-test"].mode, 0o755)
            self.assertEqual(by_name["Inkling-test/bin/inkling"].mode, 0o755)
            self.assertEqual(by_name["Inkling-test/README.txt"].mode, 0o644)
            self.assertEqual(by_name["Inkling-test/share/doc/notes.txt"].mode, 0o644)
            for member in members:
                self.assertEqual(member.mtime, EPOCH)
                self.assertEqual(member.uid, 0)
                self.assertEqual(member.gid, 0)
                self.assertEqual(member.uname, "")
                self.assertEqual(member.gname, "")

            raw = first.read_bytes()
            self.assertEqual(raw[:2], b"\x1f\x8b")
            self.assertEqual(int.from_bytes(raw[4:8], "little"), EPOCH)
            self.assertEqual(raw[3] & 0x08, 0)  # no original filename in the gzip header

    def test_zip_is_bit_identical_with_fixed_timestamps(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            source = make_tree(base)
            first = base / "first.zip"
            second = base / "second.zip"
            archive.write_zip(source, "Inkling.app", first, EPOCH)
            (source / "README.txt").chmod(0o600)
            archive.write_zip(source, "Inkling.app", second, EPOCH)
            self.assertEqual(first.read_bytes(), second.read_bytes())
            with zipfile.ZipFile(first) as bundle:
                infos = bundle.infolist()
            self.assertEqual([info.filename for info in infos], sorted(info.filename for info in infos))
            for info in infos:
                self.assertEqual(info.date_time, (1980, 1, 1, 0, 0, 0))
            by_name = {info.filename: info for info in infos}
            self.assertEqual((by_name["Inkling.app/bin/inkling"].external_attr >> 16) & 0o777, 0o755)
            self.assertEqual((by_name["Inkling.app/README.txt"].external_attr >> 16) & 0o777, 0o644)

    def test_cli_writes_sidecar_and_rejects_symlinks(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            source = make_tree(base)
            output = base / "out.tar.gz"
            self.assertEqual(
                archive.main(
                    [
                        "tar-gz",
                        "--source",
                        str(source),
                        "--prefix",
                        "Inkling-test",
                        "--output",
                        str(output),
                        "--source-date-epoch",
                        str(EPOCH),
                    ]
                ),
                0,
            )
            digest, name = dist_common.read_archive_sidecar(output)
            self.assertEqual(name, output.name)
            self.assertEqual(digest, hashlib.sha256(output.read_bytes()).hexdigest())

            (source / "link").symlink_to(source / "README.txt")
            with self.assertRaises(ValueError):
                dist_common.normalized_members(source, "Inkling-test")


class SourceManifestTests(unittest.TestCase):
    def test_digest_is_stable_and_sensitive_to_source_files(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "src").mkdir()
            (root / "Cargo.toml").write_text("[package]\nname = \"x\"\n", encoding="utf-8")
            (root / "Cargo.lock").write_text("version = 4\n", encoding="utf-8")
            (root / "src" / "main.rs").write_text("fn main() {}\n", encoding="utf-8")
            first = dist_common.source_manifest_sha256(root)
            self.assertEqual(first, dist_common.source_manifest_sha256(root))
            (root / "src" / "main.rs").write_text("fn main() { println!(\"x\"); }\n", encoding="utf-8")
            self.assertNotEqual(first, dist_common.source_manifest_sha256(root))


class ComponentParsingTests(unittest.TestCase):
    def test_cargo_tree_path_and_annotation_suffixes_are_parsed(self) -> None:
        output = (
            "inkling v0.1.0 (/repo)\n"
            "zorite-editor v0.11.7 (/repo/vendor/zorite-editor)\n"
            "serde_derive v1.0.229 (proc-macro)\n"
            "winres v0.1.12 (build)\n"
        )
        with mock.patch.object(generator, "run_cargo", return_value=output):
            components = generator.load_components(Path("/repo"), "cargo", None)
        self.assertIn(("zorite-editor", "0.11.7"), components)
        self.assertIn(("serde_derive", "1.0.229"), components)
        self.assertIn(("winres", "0.1.12"), components)
        self.assertIn(("inkling", "0.1.0"), components)


def write_fake_package(root: Path, name: str, version: str, license_text: str | None) -> Path:
    package = root / "fake-registry" / f"{name}-{version}"
    package.mkdir(parents=True)
    (package / "Cargo.toml").write_text(
        f'[package]\nname = "{name}"\nversion = "{version}"\nlicense = "MIT"\n',
        encoding="utf-8",
    )
    (package / "src").mkdir()
    (package / "src" / "lib.rs").write_text("pub fn x() {}\n", encoding="utf-8")
    if license_text is not None:
        (package / "LICENSE-MIT").write_text(license_text, encoding="utf-8")
    return package


class GeneratorTests(unittest.TestCase):
    def fixture(self, root: Path) -> tuple[Path, Path, Path]:
        (root / "src").mkdir()
        (root / "Cargo.toml").write_text(
            '[package]\nname = "inkling"\nversion = "9.9.9"\n', encoding="utf-8"
        )
        (root / "Cargo.lock").write_text(
            'version = 4\n\n[[package]]\nname = "alpha"\nversion = "1.0.0"\n'
            'source = "registry+https://github.com/rust-lang/crates.io-index"\n'
            'checksum = "' + "a" * 64 + '"\n',
            encoding="utf-8",
        )
        (root / "rust-toolchain.toml").write_text("[toolchain]\n", encoding="utf-8")
        (root / "build.rs").write_text("fn main() {}\n", encoding="utf-8")
        (root / "src" / "main.rs").write_text("fn main() {}\n", encoding="utf-8")
        (root / "assets").mkdir()
        (root / "assets" / "icon.png").write_bytes(b"\x89PNG\r\n\x1a\nfixture")

        alpha = write_fake_package(
            root, "alpha", "1.0.0", "MIT License\n\nCopyright (c) fixture\n"
        )
        merman = root / "fake-registry" / "merman-render-0.11.0"
        (merman / "THIRD_PARTY_LICENSES" / "mermaid").mkdir(parents=True)
        (merman / "THIRD_PARTY_LICENSES" / "mermaid" / "LICENSE").write_text(
            "MIT License\n\nCopyright (c) Mermaid fixture\n", encoding="utf-8"
        )
        (merman / "LICENSE-MIT").write_text("MIT License\n", encoding="utf-8")
        katex = root / "fake-registry" / "ratex-katex-fonts-0.1.16"
        (katex / "fonts").mkdir(parents=True)
        (katex / "fonts" / "KaTeX_Main-Regular.ttf").write_bytes(b"\x00\x01\x00\x00fixture")
        (katex / "fonts" / "OFL.txt").write_text(
            "SIL OPEN FONT LICENSE Version 1.1\n", encoding="utf-8"
        )
        (katex / "fonts" / "FONT_NOTICE.txt").write_text(
            "KaTeX fonts are OFL-1.1.\n", encoding="utf-8"
        )
        (katex / "LICENSE-MIT").write_text("MIT License\n", encoding="utf-8")

        zorite = root / "vendor" / "zorite-editor"
        (zorite / "src").mkdir(parents=True)
        (zorite / "Cargo.toml").write_text(
            '[package]\nname = "zorite-editor"\nversion = "0.11.7"\nlicense = "MIT"\n',
            encoding="utf-8",
        )
        (zorite / "src" / "lib.rs").write_text("pub fn x() {}\n", encoding="utf-8")
        (zorite / "LICENSE").write_text("MIT License\n\nCopyright (c) fixture\n", encoding="utf-8")
        (zorite / "VENDOR_PATCH.md").write_text(
            "# Vendored patch\n\nUpstream: [`zorite-editor` 0.11.7]"
            "(https://crates.io/crates/zorite-editor/0.11.7), MIT.\n",
            encoding="utf-8",
        )

        metadata = {
            "packages": [
                {
                    "name": "alpha",
                    "version": "1.0.0",
                    "license": "MIT",
                    "manifest_path": str(alpha / "Cargo.toml"),
                    "source": "registry+https://github.com/rust-lang/crates.io-index",
                },
                {
                    "name": "merman-render",
                    "version": "0.11.0",
                    "license": "MIT OR Apache-2.0",
                    "manifest_path": str(merman / "Cargo.toml"),
                    "source": "registry+https://github.com/rust-lang/crates.io-index",
                },
                {
                    "name": "ratex-katex-fonts",
                    "version": "0.1.16",
                    "license": "MIT",
                    "manifest_path": str(katex / "Cargo.toml"),
                    "source": "registry+https://github.com/rust-lang/crates.io-index",
                },
                {
                    "name": "zorite-editor",
                    "version": "0.11.7",
                    "license": "MIT",
                    "manifest_path": str(zorite / "Cargo.toml"),
                    "source": None,
                },
            ]
        }
        components = {
            "components": [
                {"name": "alpha", "version": "1.0.0"},
                {"name": "merman-render", "version": "0.11.0"},
                {"name": "ratex-katex-fonts", "version": "0.1.16"},
                {"name": "zorite-editor", "version": "0.11.7"},
            ]
        }
        metadata_path = root / "metadata.json"
        components_path = root / "components.json"
        metadata_path.write_text(json.dumps(metadata), encoding="utf-8")
        components_path.write_text(json.dumps(components), encoding="utf-8")
        return metadata_path, components_path, alpha

    def test_generates_sorted_notices_and_valid_spdx(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            metadata_path, components_path, _alpha = self.fixture(root)
            first = generator.generate(root, metadata_path, components_path, EPOCH)
            second = generator.generate(root, metadata_path, components_path, EPOCH)
            self.assertEqual(first, second)
            notices = first["THIRD_PARTY_NOTICES.txt"].decode("utf-8")
            self.assertIn("ROOT PROJECT LICENSE: OWNER DECISION REQUIRED", notices)
            self.assertIn("alpha 1.0.0", notices)
            self.assertIn("KaTeX fonts", notices)
            self.assertIn("Mermaid", notices)
            self.assertIn("path:vendor/zorite-editor", notices)
            self.assertIn("assets/icon.png", notices)
            sbom = json.loads(first["sbom.spdx.json"])
            self.assertEqual(sbom["spdxVersion"], "SPDX-2.3")
            self.assertEqual(sbom["creationInfo"]["created"], "1980-01-01T00:00:00Z")
            identifiers = [package["SPDXID"] for package in sbom["packages"]]
            self.assertEqual(identifiers, sorted(identifiers))
            self.assertEqual(len(set(identifiers)), len(identifiers))
            root_package = next(package for package in sbom["packages"] if package["name"] == "inkling")
            self.assertEqual(root_package["licenseDeclared"], "NOASSERTION")
            zorite_package = next(
                package for package in sbom["packages"] if package["name"] == "zorite-editor"
            )
            self.assertEqual(zorite_package["downloadLocation"], "https://crates.io/crates/zorite-editor/0.11.7")
            manifest = json.loads(first["DISCLOSURE_MANIFEST.json"])
            # alpha, merman-render, ratex-katex-fonts, zorite-editor, Mermaid,
            # KaTeX, project assets.
            self.assertEqual(manifest["component_count"], 7)
            self.assertEqual(
                manifest["files"][0]["sha256"],
                hashlib.sha256(first["THIRD_PARTY_NOTICES.txt"]).hexdigest(),
            )

    def test_missing_mermaid_attribution_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            metadata_path, components_path, _alpha = self.fixture(root)
            mermaid = root / "fake-registry/merman-render-0.11.0/THIRD_PARTY_LICENSES/mermaid"
            for path in mermaid.rglob("*"):
                if path.is_file():
                    path.unlink()
            with self.assertRaisesRegex(generator.GenerationError, "Mermaid attribution"):
                generator.generate(root, metadata_path, components_path, EPOCH)


class PackageMetadataTests(unittest.TestCase):
    def test_writer_binds_source_digest_profile_and_disclosures(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "Cargo.toml").write_text('[package]\nname = "inkling"\nversion = "0.1.0"\n', encoding="utf-8")
            (root / "Cargo.lock").write_text("version = 4\n", encoding="utf-8")
            disclosure = root / "share/doc/inkling"
            disclosure.mkdir(parents=True)
            (disclosure / "THIRD_PARTY_NOTICES.txt").write_text("notices\n", encoding="utf-8")
            (disclosure / "sbom.spdx.json").write_text("{}\n", encoding="utf-8")
            (disclosure / "DISCLOSURE_MANIFEST.json").write_text(
                json.dumps({"component_count": 3, "license_text_count": 2}) + "\n",
                encoding="utf-8",
            )
            binary = root / "inkling"
            binary.write_bytes(
                b"\x7fELF"
                + b"INKLING_COMPILED_PROFILE_V1;profile=release;opt_level=3;debug=false"
            )
            output = disclosure / "PACKAGE_METADATA.json"
            writer = load_module("write_package_metadata", SCRIPTS / "write-package-metadata.py")
            self.assertEqual(
                writer.main(
                    [
                        "--platform",
                        "linux",
                        "--version",
                        "0.1.0",
                        "--root",
                        str(root),
                        "--binary",
                        str(binary),
                        "--disclosure-dir",
                        str(disclosure),
                        "--archive-name",
                        "Inkling-0.1.0-linux-x86_64.tar.gz",
                        "--source-date-epoch",
                        str(EPOCH),
                    ]
                ),
                0,
            )
            metadata = json.loads(output.read_text(encoding="utf-8"))
            self.assertEqual(metadata["source_manifest_sha256"], dist_common.source_manifest_sha256(root))
            self.assertIn("profile=release", metadata["profile_marker"])
            self.assertEqual(metadata["component_count"], 3)
            self.assertEqual(
                metadata["archive"]["sha256_sidecar"],
                "Inkling-0.1.0-linux-x86_64.tar.gz.sha256",
            )


if __name__ == "__main__":
    unittest.main()
