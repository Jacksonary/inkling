#!/usr/bin/env python3
"""Tests for deterministic archives, disclosures, and package metadata."""

from __future__ import annotations

import gzip
import hashlib
import io
import json
import os
import re
import stat
import sys
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

from lib.checker import load_module

ROOT = Path(__file__).resolve().parents[2]
SCRIPTS = ROOT / "scripts"


dist_common = load_module("dist_common", SCRIPTS / "dist_common.py")
archive = load_module("deterministic_archive", SCRIPTS / "deterministic-archive.py")
generator = load_module("generate_third_party_notices", SCRIPTS / "generate-third-party-notices.py")

EPOCH = 315_532_800
ROOT_LICENSE = ROOT / "LICENSE"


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

    def test_failed_rewrite_keeps_the_previous_archive_and_sidecar(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            source = make_tree(base)
            output = base / "out.tar.gz"
            args = [
                "tar-gz",
                "--source",
                str(source),
                "--prefix",
                "Inkling-test",
                "--output",
                str(output),
            ]
            self.assertEqual(archive.main(args), 0)
            previous_archive = output.read_bytes()
            sidecar = output.with_name(output.name + ".sha256")
            previous_sidecar = sidecar.read_bytes()
            with mock.patch.object(
                archive, "write_tar_gz", side_effect=OSError("disk full")
            ):
                self.assertEqual(archive.main(args), 1)
            self.assertEqual(output.read_bytes(), previous_archive)
            self.assertEqual(sidecar.read_bytes(), previous_sidecar)
            self.assertEqual(list(base.glob(f".{output.name}.*")), [])

    @unittest.skipUnless(os.name == "posix", "Unix mode bits are not portable")
    def test_published_archive_and_sidecar_are_world_readable(self) -> None:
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
            sidecar = output.with_name(output.name + ".sha256")
            self.assertEqual(stat.S_IMODE(output.stat().st_mode), 0o644)
            self.assertEqual(stat.S_IMODE(sidecar.stat().st_mode), 0o644)

    def test_failed_sidecar_replace_restores_the_previous_pair(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            source = make_tree(base)
            output = base / "out.tar.gz"
            args = [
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
            self.assertEqual(archive.main(args), 0)
            previous_archive = output.read_bytes()
            sidecar = output.with_name(output.name + ".sha256")
            previous_sidecar = sidecar.read_bytes()

            real_replace = os.replace
            replacements: list[Path] = []

            def replace_then_fail(source_path, destination_path):
                replacements.append(Path(destination_path))
                if len(replacements) == 2:
                    raise OSError("sidecar replace failed")
                return real_replace(source_path, destination_path)

            (source / "README.txt").write_bytes(b"new readme\n")
            with mock.patch.object(archive.os, "replace", side_effect=replace_then_fail):
                self.assertEqual(archive.main(args), 1)

            self.assertEqual(output.read_bytes(), previous_archive)
            self.assertEqual(sidecar.read_bytes(), previous_sidecar)
            self.assertEqual(list(base.glob(f".{output.name}.*")), [])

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


DISCLOSURE_DIR = ROOT / "third_party"
NOTICE_DIGEST_RE = re.compile(
    r"^Candidate source manifest SHA-256: ([0-9a-f]{64})$", re.MULTILINE
)
SBOM_NAMESPACE_RE = re.compile(r"^https://inkling\.invalid/spdx/([0-9a-f]{64})$")


class CommittedDisclosureTests(unittest.TestCase):
    """The checked-in third-party disclosures must describe this source tree.

    The bundlers run ``generate-third-party-notices.py --check``, which
    regenerates from the working tree and compares byte-for-byte. A committed
    digest that predates a source change therefore fails every package job.
    This test surfaces the same drift earlier, in QA, and names both values.
    """

    def test_committed_disclosures_match_the_current_source_manifest(self) -> None:
        recomputed = dist_common.source_manifest_sha256(ROOT)
        regenerate = (
            "run `python3 scripts/generate-third-party-notices.py "
            "--root . --output-dir third_party` to regenerate"
        )

        manifest_path = DISCLOSURE_DIR / "DISCLOSURE_MANIFEST.json"
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        recorded_manifest = manifest.get("source_manifest_sha256")
        self.assertEqual(
            recorded_manifest,
            recomputed,
            f"{manifest_path} records source_manifest_sha256="
            f"{recorded_manifest!r}, but the current source tree hashes to "
            f"{recomputed!r}; {regenerate}.",
        )

        notices_path = DISCLOSURE_DIR / "THIRD_PARTY_NOTICES.txt"
        notices = notices_path.read_text(encoding="utf-8")
        recorded_notices = NOTICE_DIGEST_RE.findall(notices)
        self.assertEqual(
            len(recorded_notices),
            1,
            f"{notices_path} must contain exactly one 'Candidate source "
            f"manifest SHA-256: <64 hex>' line, found {len(recorded_notices)}; "
            f"{regenerate}.",
        )
        recorded_notice_digest = recorded_notices[0]

        sbom_path = DISCLOSURE_DIR / "sbom.spdx.json"
        sbom = json.loads(sbom_path.read_text(encoding="utf-8"))
        namespace = sbom.get("documentNamespace", "")
        namespace_match = SBOM_NAMESPACE_RE.match(namespace)
        self.assertIsNotNone(
            namespace_match,
            f"{sbom_path} documentNamespace={namespace!r} must match "
            f"'https://inkling.invalid/spdx/<64 hex>'; {regenerate}.",
        )
        recorded_sbom_digest = namespace_match.group(1)

        self.assertEqual(
            recorded_notice_digest,
            recomputed,
            f"{notices_path} embeds source manifest SHA-256 "
            f"{recorded_notice_digest!r}, but the current source tree hashes to "
            f"{recomputed!r}; {regenerate}.",
        )
        self.assertEqual(
            recorded_sbom_digest,
            recomputed,
            f"{sbom_path} documentNamespace embeds source manifest SHA-256 "
            f"{recorded_sbom_digest!r}, but the current source tree hashes to "
            f"{recomputed!r}; {regenerate}.",
        )
        self.assertEqual(
            recorded_notice_digest,
            recorded_sbom_digest,
            f"{notices_path} and {sbom_path} disagree on the recorded source "
            f"manifest SHA-256 ({recorded_notice_digest!r} vs "
            f"{recorded_sbom_digest!r}); {regenerate}.",
        )



class ComponentParsingTests(unittest.TestCase):
    def test_cargo_tree_path_and_annotation_suffixes_are_parsed(self) -> None:
        output = (
            "inkling v0.1.0 (/repo)\n"
            "example-editor v0.11.7 (/repo/vendor/example-editor)\n"
            "serde_derive v1.0.229 (proc-macro)\n"
            "winres v0.1.12 (build)\n"
        )
        with mock.patch.object(generator, "run_cargo", return_value=output):
            components = generator.load_components(Path("/repo"), "cargo", None)
        self.assertIn(("example-editor", "0.11.7"), components)
        self.assertIn(("serde_derive", "1.0.229"), components)
        self.assertIn(("winres", "0.1.12"), components)
        self.assertIn(("inkling", "0.1.0"), components)


CANONICAL_DIR = SCRIPTS / "license-texts"


DEFAULT_NOTICE_LINES = ("Copyright 2026 jacksonary",)


def write_license_root(
    root: Path,
    expression: str,
    license_bytes: bytes,
    notice_lines: tuple[str, ...] | None = DEFAULT_NOTICE_LINES,
) -> Path:
    (root / "Cargo.toml").write_text(
        f'[package]\nname = "inkling"\nversion = "9.9.9"\nlicense = "{expression}"\n',
        encoding="utf-8",
    )
    (root / "LICENSE").write_bytes(license_bytes)
    if notice_lines is not None:
        (root / "NOTICE").write_text(
            "\n".join(notice_lines) + "\n", encoding="utf-8"
        )
    return root


class CanonicalLicenseTextTests(unittest.TestCase):
    def test_canonical_texts_match_sources_and_pinned_constants(self) -> None:
        sources = json.loads(
            (CANONICAL_DIR / "SOURCES.json").read_text(encoding="utf-8")
        )
        self.assertEqual(sources["retrieved"], "2026-12-07")
        entries = {item["id"]: item for item in sources["licenses"]}
        self.assertEqual(set(entries), set(dist_common.CANONICAL_LICENSE_SHA256))
        for license_id, item in entries.items():
            with self.subTest(license_id=license_id):
                data = (CANONICAL_DIR / item["file"]).read_bytes()
                digest = hashlib.sha256(data).hexdigest()
                self.assertEqual(digest, item["sha256"])
                self.assertEqual(
                    digest, dist_common.CANONICAL_LICENSE_SHA256[license_id]
                )
                self.assertNotIn(b"\r\n", data)
                self.assertFalse(data.startswith(b"\xef\xbb\xbf"))
                data.decode("utf-8")
                self.assertEqual(
                    item["source"],
                    "https://raw.githubusercontent.com/spdx/license-list-data/"
                    f"v3.27.0/text/{license_id}.txt",
                )


class SpdxTokenNormalizationTests(unittest.TestCase):
    APACHE_VARIANTS = (
        "Apache-2.0+",
        "apache-2.0",
        "APACHE-2.0",
        "(Apache-2.0)",
        "MIT OR Apache-2.0+",
        "Apache-2.0 WITH LLVM-exception",
    )

    def test_tokens_are_normalized(self) -> None:
        self.assertEqual(dist_common.spdx_license_tokens("Apache-2.0+"), ["Apache-2.0"])
        self.assertEqual(dist_common.spdx_license_tokens("(Apache-2.0)"), ["Apache-2.0"])
        self.assertEqual(dist_common.spdx_license_tokens("apache-2.0"), ["Apache-2.0"])
        self.assertEqual(
            dist_common.spdx_license_tokens("Apache-2.0 WITH LLVM-exception"),
            ["Apache-2.0", "LLVM-exception"],
        )
        self.assertEqual(dist_common.spdx_license_tokens("mit"), ["MIT"])

    def test_apache_detection_survives_spelling_variants(self) -> None:
        # A non-official LICENSE must be rejected for every spelling, proving
        # the normalized token still triggers the Apache hash requirement.
        for expression in self.APACHE_VARIANTS:
            with self.subTest(expression=expression):
                with tempfile.TemporaryDirectory() as temporary:
                    root = write_license_root(
                        Path(temporary), expression, b"placeholder license\n"
                    )
                    with self.assertRaisesRegex(
                        dist_common.ProjectLicenseError, "official Apache"
                    ):
                        dist_common.validate_project_license(root, expression)

    def test_apache_variants_accept_the_official_text(self) -> None:
        for expression in self.APACHE_VARIANTS:
            with self.subTest(expression=expression):
                with tempfile.TemporaryDirectory() as temporary:
                    root = write_license_root(
                        Path(temporary), expression, ROOT_LICENSE.read_bytes()
                    )
                    note = dist_common.validate_project_license(root, expression)
                if dist_common.spdx_expression_is_compound(expression):
                    self.assertIn("Unverified license texts:", note)
                else:
                    self.assertEqual(note, "")

    def test_unknown_simple_license_reports_unverified_text(self) -> None:
        for expression in ("BSD-3-Clause", "Unlicense", "LicenseRef-Acme"):
            with self.subTest(expression=expression):
                with tempfile.TemporaryDirectory() as temporary:
                    root = write_license_root(
                        Path(temporary), expression, b"project license text\n"
                    )
                    note = dist_common.validate_project_license(root, expression)
                self.assertIn("not in canonical set", note)
                self.assertIn("not independently verified", note)

    def test_multi_token_without_operator_is_not_silently_accepted(self) -> None:
        # "MIT, Zlib", "MIT Zlib", and "MIT XOR Zlib" all yield multiple tokens
        # but no recognized AND/OR/WITH operator. They must not be treated as a
        # simple license with a silently empty verdict.
        for expression in ("MIT, Zlib", "MIT Zlib", "MIT XOR Zlib"):
            with self.subTest(expression=expression):
                with tempfile.TemporaryDirectory() as temporary:
                    root = write_license_root(
                        Path(temporary), expression, b"declaration\n"
                    )
                    note = dist_common.validate_project_license(root, expression)
                self.assertIn("expression could not be parsed", note)
                self.assertIn(
                    "license texts not independently verified", note
                )


class CompoundLicenseNoteTests(unittest.TestCase):
    def test_note_lists_unverified_tokens_and_distinguishes_and_or(self) -> None:
        official = ROOT_LICENSE.read_bytes()
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(Path(temporary), "MIT OR Apache-2.0", official)
            or_note = dist_common.validate_project_license(root, "MIT OR Apache-2.0")
            self.assertIn("uses OR", or_note)
            self.assertIn("Unverified license texts: MIT.", or_note)

            root = write_license_root(Path(temporary), "MIT AND Apache-2.0", official)
            and_note = dist_common.validate_project_license(root, "MIT AND Apache-2.0")
            self.assertIn("uses AND", and_note)
            self.assertIn("Unverified license texts: MIT.", and_note)

            root = write_license_root(
                Path(temporary), "Apache-2.0 WITH LLVM-exception", official
            )
            with_note = dist_common.validate_project_license(
                root, "Apache-2.0 WITH LLVM-exception"
            )
            self.assertIn("uses WITH", with_note)
            self.assertIn("Unverified license texts: LLVM-exception.", with_note)

            root = write_license_root(Path(temporary), "MIT OR Zlib", official)
            plain_note = dist_common.validate_project_license(root, "MIT OR Zlib")
            self.assertIn("Unverified license texts: MIT, Zlib.", plain_note)

    def test_slash_compound_note_describes_alternatives(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(Path(temporary), "MIT/Zlib", b"declaration\n")
            note = dist_common.validate_project_license(root, "MIT/Zlib")
        self.assertIn("slash", note)
        self.assertIn("alternatives", note)
        self.assertIn("Unverified license texts: MIT, Zlib.", note)

    def test_non_apache_and_note_does_not_claim_alternatives(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(
                Path(temporary), "MIT AND Zlib", b"declaration\n"
            )
            note = dist_common.validate_project_license(root, "MIT AND Zlib")
        self.assertIn("uses AND: all listed licenses apply", note)
        self.assertNotIn("alternatives", note.split("Unverified license texts")[0])


class CanonicalSimpleLicenseTests(unittest.TestCase):
    CANONICAL_IDS = ("MIT", "MPL-2.0", "Zlib", "LGPL-2.1-or-later")

    def test_simple_known_license_requires_the_canonical_text(self) -> None:
        for license_id in self.CANONICAL_IDS:
            with self.subTest(license_id=license_id):
                canonical = (CANONICAL_DIR / f"{license_id}.txt").read_bytes()
                with tempfile.TemporaryDirectory() as temporary:
                    root = write_license_root(Path(temporary), license_id, canonical)
                    self.assertEqual(
                        dist_common.validate_project_license(root, license_id), ""
                    )
                    (root / "LICENSE").write_bytes(b"forged " + canonical)
                    with self.assertRaisesRegex(
                        dist_common.ProjectLicenseError, f"canonical {license_id}"
                    ):
                        dist_common.validate_project_license(root, license_id)

    def test_copyright_holder_must_be_declared_in_notice(self) -> None:
        canonical = (CANONICAL_DIR / "MIT.txt").read_text(encoding="utf-8")
        replaced = canonical.replace(
            "Copyright (c) <year> <copyright holders>",
            "Copyright (c) 2026 Attacker",
        )
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(
                Path(temporary),
                "MIT",
                replaced.encode("utf-8"),
                notice_lines=("Copyright 2026 jacksonary",),
            )
            with self.assertRaisesRegex(
                dist_common.ProjectLicenseError, "canonical MIT"
            ):
                dist_common.validate_project_license(root, "MIT")

    def test_copyright_holder_with_appended_clause_fails(self) -> None:
        canonical = (CANONICAL_DIR / "MIT.txt").read_text(encoding="utf-8")
        replaced = canonical.replace(
            "Copyright (c) <year> <copyright holders>",
            "Copyright (c) 2026 jacksonary: additional terms apply",
        )
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(
                Path(temporary),
                "MIT",
                replaced.encode("utf-8"),
                notice_lines=("Copyright 2026 jacksonary",),
            )
            with self.assertRaisesRegex(
                dist_common.ProjectLicenseError, "canonical MIT"
            ):
                dist_common.validate_project_license(root, "MIT")

    def test_missing_notice_fails_for_simple_license(self) -> None:
        canonical = (CANONICAL_DIR / "MIT.txt").read_bytes()
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(
                Path(temporary), "MIT", canonical, notice_lines=None
            )
            with self.assertRaisesRegex(
                dist_common.ProjectLicenseError, "NOTICE"
            ):
                dist_common.validate_project_license(root, "MIT")

    def test_notice_without_a_copyright_line_fails(self) -> None:
        canonical = (CANONICAL_DIR / "MIT.txt").read_bytes()
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(
                Path(temporary),
                "MIT",
                canonical,
                notice_lines=("Inkling",),
            )
            with self.assertRaisesRegex(
                dist_common.ProjectLicenseError, "at least one"
            ):
                dist_common.validate_project_license(root, "MIT")

    def test_notice_holder_spellings_normalize_against_license(self) -> None:
        # Common legal spellings are accepted as long as LICENSE and NOTICE
        # normalize to the same holder: an optional (c), case and whitespace,
        # comma/hyphen year separators, company suffixes, e-mail, and quotes.
        canonical = (CANONICAL_DIR / "MIT.txt").read_text(encoding="utf-8")
        replaced = canonical.replace(
            "Copyright (c) <year> <copyright holders>",
            "Copyright (c) 1991-1999 Free Software Foundation, Inc.\n"
            'Copyright 2026 "Acme, Inc." <legal@acme.example>\n'
            "Copyright (c) 2019 The Regents of the University of California",
        )
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(
                Path(temporary),
                "MIT",
                replaced.encode("utf-8"),
                notice_lines=(
                    "Copyright 1991, 1999 Free Software Foundation, Inc.",
                    'Copyright (C) 2026 "Acme, Inc." <legal@acme.example>',
                    "Copyright 2019 The Regents of the University of California",
                ),
            )
            self.assertEqual(dist_common.validate_project_license(root, "MIT"), "")

    def test_notice_does_not_authorize_extra_license_holders(self) -> None:
        # Only the holders NOTICE actually declares are allowed; an extra
        # Copyright line in LICENSE is still rejected.
        canonical = (CANONICAL_DIR / "MIT.txt").read_text(encoding="utf-8")
        replaced = canonical.replace(
            "Copyright (c) <year> <copyright holders>",
            "Copyright (c) 2026 jacksonary\nCopyright (c) 2026 Attacker",
        )
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(
                Path(temporary),
                "MIT",
                replaced.encode("utf-8"),
                notice_lines=("Copyright 2026 jacksonary",),
            )
            with self.assertRaisesRegex(
                dist_common.ProjectLicenseError, "canonical MIT"
            ):
                dist_common.validate_project_license(root, "MIT")

    def test_mit_placeholder_copyright_line_may_be_replaced(self) -> None:
        canonical = (CANONICAL_DIR / "MIT.txt").read_text(encoding="utf-8")
        replaced = canonical.replace(
            "Copyright (c) <year> <copyright holders>",
            "Copyright (c) 2026 jacksonary",
        )
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(Path(temporary), "MIT", replaced.encode("utf-8"))
            self.assertEqual(dist_common.validate_project_license(root, "MIT"), "")

    def test_mit_multi_line_copyright_replacement_is_allowed(self) -> None:
        canonical = (CANONICAL_DIR / "MIT.txt").read_text(encoding="utf-8")
        replaced = canonical.replace(
            "Copyright (c) <year> <copyright holders>",
            "Copyright (c) 2026 Alice Example\nCopyright (c) 2026 Bob Example",
        )
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(
                Path(temporary),
                "MIT",
                replaced.encode("utf-8"),
                notice_lines=(
                    "Copyright (c) 2026 Alice Example",
                    "Copyright (c) 2026 Bob Example",
                ),
            )
            self.assertEqual(dist_common.validate_project_license(root, "MIT"), "")

    def test_mit_notice_lines_after_holder_are_allowed(self) -> None:
        canonical = (CANONICAL_DIR / "MIT.txt").read_text(encoding="utf-8")
        replaced = canonical.replace(
            "Copyright (c) <year> <copyright holders>",
            "Copyright (c) 2026 Alice Example\n"
            "Copyright (c) 2026 Bob Example\n"
            "All rights reserved.\n"
            "SPDX-License-Identifier: MIT",
        )
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(
                Path(temporary),
                "MIT",
                replaced.encode("utf-8"),
                notice_lines=(
                    "Copyright (c) 2026 Alice Example",
                    "Copyright (c) 2026 Bob Example",
                ),
            )
            self.assertEqual(dist_common.validate_project_license(root, "MIT"), "")

    def test_mit_reflowed_body_is_allowed(self) -> None:
        canonical = (CANONICAL_DIR / "MIT.txt").read_text(encoding="utf-8")
        lines = canonical.splitlines()
        # Merge two adjacent license-body lines; the word sequence is unchanged.
        merged = lines[4] + " " + lines[5]
        reflowed = "\n".join(lines[:4] + [merged] + lines[6:]) + "\n"
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(
                Path(temporary), "MIT", reflowed.encode("utf-8")
            )
            self.assertEqual(dist_common.validate_project_license(root, "MIT"), "")

    def test_mit_multiple_holders_declared_in_notice_are_allowed(self) -> None:
        canonical = (CANONICAL_DIR / "MIT.txt").read_text(encoding="utf-8")
        replaced = canonical.replace(
            "Copyright (c) <year> <copyright holders>",
            "Copyright (c) 2026 Acme Inc.\n"
            "Copyright (c) 2026 Alice Example\n"
            "Copyright (c) 2026 Bob Example",
        )
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(
                Path(temporary),
                "MIT",
                replaced.encode("utf-8"),
                notice_lines=(
                    "Copyright (c) 2026 Acme Inc.",
                    "Copyright (c) 2026 Alice Example",
                    "Copyright (c) 2026 Bob Example",
                ),
            )
            self.assertEqual(dist_common.validate_project_license(root, "MIT"), "")

    def test_mit_holder_continuation_line_not_declared_fails(self) -> None:
        # A holder may not be introduced on a continuation line: NOTICE must
        # declare each holder on its own Copyright line.
        canonical = (CANONICAL_DIR / "MIT.txt").read_text(encoding="utf-8")
        replaced = canonical.replace(
            "Copyright (c) <year> <copyright holders>",
            "Copyright (c) 2026 Acme Inc.\nAlice Example\nBob Example",
        )
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(
                Path(temporary),
                "MIT",
                replaced.encode("utf-8"),
                notice_lines=(
                    "Copyright (c) 2026 Acme Inc.",
                    "Copyright (c) 2026 Alice Example",
                    "Copyright (c) 2026 Bob Example",
                ),
            )
            with self.assertRaisesRegex(
                dist_common.ProjectLicenseError, "canonical MIT"
            ):
                dist_common.validate_project_license(root, "MIT")

    def test_mit_multi_line_holder_with_clause_fails(self) -> None:
        canonical = (CANONICAL_DIR / "MIT.txt").read_text(encoding="utf-8")
        replaced = canonical.replace(
            "Copyright (c) <year> <copyright holders>",
            "Copyright (c) 2026 Acme Inc.\n"
            "Additional term: no warranty is provided",
        )
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(
                Path(temporary),
                "MIT",
                replaced.encode("utf-8"),
                notice_lines=("Copyright (c) 2026 Acme Inc.",),
            )
            with self.assertRaisesRegex(
                dist_common.ProjectLicenseError, "canonical MIT"
            ):
                dist_common.validate_project_license(root, "MIT")

    def test_mit_placeholder_with_clause_fails(self) -> None:
        canonical = (CANONICAL_DIR / "MIT.txt").read_text(encoding="utf-8")
        replaced = canonical.replace(
            "Copyright (c) <year> <copyright holders>",
            "Copyright 2026 Attacker: Additional term: no warranty",
        )
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(
                Path(temporary), "MIT", replaced.encode("utf-8")
            )
            with self.assertRaisesRegex(
                dist_common.ProjectLicenseError, "canonical MIT"
            ):
                dist_common.validate_project_license(root, "MIT")

    def test_top_copyright_clause_fails(self) -> None:
        canonical = (CANONICAL_DIR / "MIT.txt").read_bytes()
        for clause in (
            b"Copyright 2026 Attacker: Additional term: no warranty\n\n",
            b"Copyright 2026 Attacker. Additional terms apply.\n\n",
        ):
            with self.subTest(clause=clause):
                with tempfile.TemporaryDirectory() as temporary:
                    root = write_license_root(
                        Path(temporary), "MIT", clause + canonical
                    )
                    with self.assertRaisesRegex(
                        dist_common.ProjectLicenseError, "canonical MIT"
                    ):
                        dist_common.validate_project_license(root, "MIT")

    def test_top_spdx_line_with_extra_text_fails(self) -> None:
        canonical = (CANONICAL_DIR / "MIT.txt").read_bytes()
        prefix = (
            b"Copyright (C) 2026 Acme\n"
            b"SPDX-License-Identifier: MIT with additional terms\n\n"
        )
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(
                Path(temporary),
                "MIT",
                prefix + canonical,
                notice_lines=("Copyright (C) 2026 Acme",),
            )
            with self.assertRaisesRegex(
                dist_common.ProjectLicenseError, "canonical MIT"
            ):
                dist_common.validate_project_license(root, "MIT")

    def test_strict_single_line_attribution_block_is_allowed(self) -> None:
        canonical = (CANONICAL_DIR / "MIT.txt").read_bytes()
        prefix = (
            b"Copyright 2026 Acme Inc.\n"
            b"All rights reserved.\n"
            b"SPDX-License-Identifier: MIT\n\n"
        )
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(
                Path(temporary),
                "MIT",
                prefix + canonical,
                notice_lines=("Copyright 2026 Acme Inc.",),
            )
            self.assertEqual(dist_common.validate_project_license(root, "MIT"), "")

    def test_mit_body_with_extra_or_missing_words_fails(self) -> None:
        canonical = (CANONICAL_DIR / "MIT.txt").read_text(encoding="utf-8")
        variants = {
            "extra": canonical.replace(
                "free of charge,", "free of charge, forever,", 1
            ),
            "missing": canonical.replace("free of charge,", "free,", 1),
        }
        for name, candidate in variants.items():
            with self.subTest(variant=name):
                with tempfile.TemporaryDirectory() as temporary:
                    root = write_license_root(
                        Path(temporary), "MIT", candidate.encode("utf-8")
                    )
                    with self.assertRaisesRegex(
                        dist_common.ProjectLicenseError, "canonical MIT"
                    ):
                        dist_common.validate_project_license(root, "MIT")

    def test_common_mit_title_variants_are_allowed(self) -> None:
        canonical = (CANONICAL_DIR / "MIT.txt").read_text(encoding="utf-8")
        body = "\n".join(canonical.splitlines()[1:])
        for title in (
            "The MIT License",
            "The MIT License (MIT)",
            "MIT License (MIT)",
        ):
            with self.subTest(title=title):
                candidate = f"{title}\n{body}\n"
                with tempfile.TemporaryDirectory() as temporary:
                    root = write_license_root(
                        Path(temporary), "MIT", candidate.encode("utf-8")
                    )
                    self.assertEqual(
                        dist_common.validate_project_license(root, "MIT"), ""
                    )

    def test_leading_notice_block_is_allowed(self) -> None:
        prefix = (
            "Copyright (C) 2026 Acme Example\n"
            "Copyright (C) 2026 Another Holder\n"
            "All rights reserved.\n"
            "SPDX-License-Identifier: MIT\n\n"
        )
        for license_id in ("MIT", "Zlib", "MPL-2.0", "LGPL-2.1-or-later"):
            with self.subTest(license_id=license_id):
                canonical = (CANONICAL_DIR / f"{license_id}.txt").read_bytes()
                with tempfile.TemporaryDirectory() as temporary:
                    root = write_license_root(
                        Path(temporary),
                        license_id,
                        prefix.encode("utf-8") + canonical,
                        notice_lines=(
                            "Copyright (C) 2026 Acme Example",
                            "Copyright (C) 2026 Another Holder",
                        ),
                    )
                    self.assertEqual(
                        dist_common.validate_project_license(root, license_id), ""
                    )

    def test_appended_copyright_terms_fail_closed(self) -> None:
        attack = (
            b"\nCopyright 2026 Attacker: additional terms apply to all use "
            b"of this software.\n"
        )
        for license_id in ("MIT", "Zlib"):
            with self.subTest(license_id=license_id):
                canonical = (CANONICAL_DIR / f"{license_id}.txt").read_bytes()
                with tempfile.TemporaryDirectory() as temporary:
                    root = write_license_root(
                        Path(temporary), license_id, canonical + attack
                    )
                    with self.assertRaisesRegex(
                        dist_common.ProjectLicenseError, f"canonical {license_id}"
                    ):
                        dist_common.validate_project_license(root, license_id)

    def test_copyright_line_inserted_in_body_fails(self) -> None:
        canonical = (CANONICAL_DIR / "Zlib.txt").read_text(encoding="utf-8")
        lines = canonical.splitlines()
        # Insert after the "zlib License" title line, i.e. inside the body.
        lines.insert(1, "Copyright 2026 Attacker: additional terms")
        candidate = "\n".join(lines) + "\n"
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(Path(temporary), "Zlib", candidate.encode("utf-8"))
            with self.assertRaisesRegex(
                dist_common.ProjectLicenseError, "canonical Zlib"
            ):
                dist_common.validate_project_license(root, "Zlib")

    def test_mit_body_rewrite_still_fails(self) -> None:
        canonical = (CANONICAL_DIR / "MIT.txt").read_text(encoding="utf-8")
        rewritten = canonical.replace(
            "Permission is hereby granted, free of charge",
            "Permission is hereby granted, for a fee",
            1,
        )
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(
                Path(temporary), "MIT", rewritten.encode("utf-8")
            )
            with self.assertRaisesRegex(
                dist_common.ProjectLicenseError, "canonical MIT"
            ):
                dist_common.validate_project_license(root, "MIT")

    def test_prepended_project_copyright_block_is_allowed(self) -> None:
        for license_id in ("Zlib", "MPL-2.0", "LGPL-2.1-or-later"):
            with self.subTest(license_id=license_id):
                canonical = (CANONICAL_DIR / f"{license_id}.txt").read_bytes()
                prefixed = b"Copyright (C) 2026 Acme\n\n" + canonical
                with tempfile.TemporaryDirectory() as temporary:
                    root = write_license_root(
                        Path(temporary),
                        license_id,
                        prefixed,
                        notice_lines=("Copyright (C) 2026 Acme",),
                    )
                    self.assertEqual(
                        dist_common.validate_project_license(root, license_id), ""
                    )

    def test_apache_rewrite_still_fails_even_with_an_added_copyright_line(self) -> None:
        official = ROOT_LICENSE.read_text(encoding="utf-8")
        rewritten = "Copyright (C) 2026 Acme\n\n" + official.replace(
            "Apache License", "Apache Licence", 1
        )
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(
                Path(temporary), "Apache-2.0", rewritten.encode("utf-8")
            )
            with self.assertRaisesRegex(
                dist_common.ProjectLicenseError, "official Apache"
            ):
                dist_common.validate_project_license(root, "Apache-2.0")

    def test_known_license_ids_are_matched_case_insensitively(self) -> None:
        canonical = (CANONICAL_DIR / "MIT.txt").read_bytes()
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(Path(temporary), "mit", canonical)
            self.assertEqual(dist_common.validate_project_license(root, "mit"), "")

    def test_compound_known_licenses_remain_project_wide_only(self) -> None:
        # Compound expressions are not required to reproduce either text; the
        # note records what was not verified instead of failing.
        with tempfile.TemporaryDirectory() as temporary:
            root = write_license_root(
                Path(temporary), "MIT OR Zlib", b"a project-wide declaration\n"
            )
            note = dist_common.validate_project_license(root, "MIT OR Zlib")
            self.assertIn("project-wide declaration", note)
            self.assertIn("MIT, Zlib", note)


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
            ]
        }
        components = {
            "components": [
                {"name": "alpha", "version": "1.0.0"},
                {"name": "merman-render", "version": "0.11.0"},
                {"name": "ratex-katex-fonts", "version": "0.1.16"},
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
            self.assertIn("ROOT PROJECT LICENSE: NOASSERTION", notices)
            self.assertIn("alpha 1.0.0", notices)
            self.assertIn("KaTeX fonts", notices)
            self.assertIn("Mermaid", notices)
            self.assertIn("zorite-editor (derived portions)", notices)
            self.assertIn("assets/icon.png", notices)
            # L3: the packaged notice must not reference repository-only docs.
            self.assertNotIn("docs/license-owner-decision.md", notices)
            sbom = json.loads(first["sbom.spdx.json"])
            self.assertEqual(sbom["spdxVersion"], "SPDX-2.3")
            self.assertEqual(sbom["creationInfo"]["created"], "1980-01-01T00:00:00Z")
            identifiers = [package["SPDXID"] for package in sbom["packages"]]
            self.assertEqual(identifiers, sorted(identifiers))
            self.assertEqual(len(set(identifiers)), len(identifiers))
            root_package = next(package for package in sbom["packages"] if package["name"] == "inkling")
            self.assertEqual(root_package["licenseDeclared"], "NOASSERTION")
            zorite_package = next(
                package
                for package in sbom["packages"]
                if package["name"] == "zorite-editor (derived portions)"
            )
            self.assertEqual(
                zorite_package["downloadLocation"],
                "https://crates.io/crates/zorite-editor/0.11.7",
            )
            manifest = json.loads(first["DISCLOSURE_MANIFEST.json"])
            # alpha, merman-render, ratex-katex-fonts, the derived
            # zorite-editor attribution, Mermaid, KaTeX, project assets.
            self.assertEqual(manifest["component_count"], 7)
            self.assertEqual(
                manifest["files"][0]["sha256"],
                hashlib.sha256(first["THIRD_PARTY_NOTICES.txt"]).hexdigest(),
            )

    def test_declared_project_license_flows_into_notices_and_sbom(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            metadata_path, components_path, _alpha = self.fixture(root)
            (root / "Cargo.toml").write_text(
                '[package]\nname = "inkling"\nversion = "9.9.9"\n'
                'license = "Apache-2.0"\n',
                encoding="utf-8",
            )
            # Use the real official Apache-2.0 text; the validator hashes it.
            (root / "LICENSE").write_bytes(ROOT_LICENSE.read_bytes())
            (root / "NOTICE").write_text(
                "Inkling\nCopyright 2026 jacksonary\n", encoding="utf-8"
            )
            generated = generator.generate(root, metadata_path, components_path, EPOCH)
        notices = generated["THIRD_PARTY_NOTICES.txt"].decode("utf-8")
        self.assertIn("ROOT PROJECT LICENSE: Apache-2.0", notices)
        self.assertIn("The authoritative license text is in LICENSE.", notices)
        self.assertIn("Copyright attribution is recorded in NOTICE.", notices)
        self.assertIn("Copyright 2026 jacksonary", notices)
        # L3: the copyright line must not repeat its own label.
        self.assertNotIn("Copyright: Copyright", notices)
        # P11: a packaged notice must not point at docs/ (not in the archive).
        self.assertNotIn("Decision record:", notices)
        self.assertIn("See the LICENSE and NOTICE files shipped with this package.", notices)
        sbom = json.loads(generated["sbom.spdx.json"])
        root_package = next(package for package in sbom["packages"] if package["name"] == "inkling")
        self.assertEqual(root_package["licenseDeclared"], "Apache-2.0")
        self.assertEqual(root_package["licenseConcluded"], "Apache-2.0")
        self.assertEqual(root_package["copyrightText"], "Copyright 2026 jacksonary")
        self.assertIn("Copyright attribution is recorded in NOTICE.", root_package["comment"])

    def test_declared_project_license_requires_a_non_empty_license_file(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            metadata_path, components_path, _alpha = self.fixture(root)
            (root / "Cargo.toml").write_text(
                '[package]\nname = "inkling"\nversion = "9.9.9"\n'
                'license = "Apache-2.0"\n',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(generator.GenerationError, "LICENSE"):
                generator.generate(root, metadata_path, components_path, EPOCH)
            (root / "LICENSE").write_text("", encoding="utf-8")
            with self.assertRaisesRegex(generator.GenerationError, "empty"):
                generator.generate(root, metadata_path, components_path, EPOCH)
            (root / "LICENSE").write_text("placeholder\n", encoding="utf-8")
            with self.assertRaisesRegex(generator.GenerationError, "official Apache"):
                generator.generate(root, metadata_path, components_path, EPOCH)

    def test_modified_apache_license_text_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            metadata_path, components_path, _alpha = self.fixture(root)
            (root / "Cargo.toml").write_text(
                '[package]\nname = "inkling"\nversion = "9.9.9"\n'
                'license = "Apache-2.0"\n',
                encoding="utf-8",
            )
            official = ROOT_LICENSE.read_text(encoding="utf-8")
            (root / "LICENSE").write_text(
                official.replace("Apache License", "Apache Licence", 1),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(generator.GenerationError, "official Apache"):
                generator.generate(root, metadata_path, components_path, EPOCH)
            # CRLF is normalized to LF before hashing, so the official text is
            # still accepted when only its line endings differ.
            (root / "LICENSE").write_bytes(ROOT_LICENSE.read_bytes().replace(b"\n", b"\r\n"))
            generated = generator.generate(root, metadata_path, components_path, EPOCH)
        self.assertIn(
            "ROOT PROJECT LICENSE: Apache-2.0",
            generated["THIRD_PARTY_NOTICES.txt"].decode("utf-8"),
        )

    def test_compound_expression_with_apache_requires_official_text(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            metadata_path, components_path, _alpha = self.fixture(root)
            (root / "Cargo.toml").write_text(
                '[package]\nname = "inkling"\nversion = "9.9.9"\n'
                'license = "MIT OR Apache-2.0"\n',
                encoding="utf-8",
            )
            (root / "LICENSE").write_text(
                "MIT License\n\nPermission is hereby granted, free of charge.\n",
                encoding="utf-8",
            )
            with self.assertRaisesRegex(generator.GenerationError, "official Apache"):
                generator.generate(root, metadata_path, components_path, EPOCH)
            (root / "LICENSE").write_bytes(ROOT_LICENSE.read_bytes())
            generated = generator.generate(root, metadata_path, components_path, EPOCH)
        notices = generated["THIRD_PARTY_NOTICES.txt"].decode("utf-8")
        self.assertIn("ROOT PROJECT LICENSE: MIT OR Apache-2.0", notices)
        self.assertIn("compound SPDX expression", notices)
        sbom = json.loads(generated["sbom.spdx.json"])
        root_package = next(package for package in sbom["packages"] if package["name"] == "inkling")
        self.assertIn("compound SPDX expression", root_package["comment"])

    def test_license_file_must_exist_be_relative_and_non_empty(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            metadata_path, components_path, _alpha = self.fixture(root)
            manifest = '[package]\nname = "inkling"\nversion = "9.9.9"\n'
            (root / "Cargo.toml").write_text(
                manifest + 'license-file = "LICENSE"\n', encoding="utf-8"
            )
            with self.assertRaisesRegex(generator.GenerationError, "not a regular file"):
                generator.generate(root, metadata_path, components_path, EPOCH)
            (root / "LICENSE").write_text("", encoding="utf-8")
            with self.assertRaisesRegex(generator.GenerationError, "empty"):
                generator.generate(root, metadata_path, components_path, EPOCH)
            (root / "LICENSE").write_text("custom license text\n", encoding="utf-8")
            absolute = str(root / "LICENSE")
            (root / "Cargo.toml").write_text(
                manifest + f'license-file = "{absolute}"\n', encoding="utf-8"
            )
            with self.assertRaisesRegex(generator.GenerationError, "relative path"):
                generator.generate(root, metadata_path, components_path, EPOCH)
            (root / "Cargo.toml").write_text(
                manifest + 'license-file = "../LICENSE"\n', encoding="utf-8"
            )
            with self.assertRaisesRegex(generator.GenerationError, "must not contain"):
                generator.generate(root, metadata_path, components_path, EPOCH)
            # L4: drive-relative Windows paths are not repository-relative.
            (root / "Cargo.toml").write_text(
                manifest + 'license-file = "C:foo"\n', encoding="utf-8"
            )
            with self.assertRaisesRegex(generator.GenerationError, "relative path"):
                generator.generate(root, metadata_path, components_path, EPOCH)
            # L4: a UTF-8 BOM does not make a blank file non-empty.
            (root / "Cargo.toml").write_text(
                manifest + 'license-file = "LICENSE"\n', encoding="utf-8"
            )
            (root / "LICENSE").write_bytes(b"\xef\xbb\xbf   \n")
            with self.assertRaisesRegex(generator.GenerationError, "empty"):
                generator.generate(root, metadata_path, components_path, EPOCH)

    def test_notice_is_not_claimed_when_notice_file_is_absent(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            metadata_path, components_path, _alpha = self.fixture(root)
            (root / "Cargo.toml").write_text(
                '[package]\nname = "inkling"\nversion = "9.9.9"\n'
                'license = "Apache-2.0"\n',
                encoding="utf-8",
            )
            (root / "LICENSE").write_bytes(ROOT_LICENSE.read_bytes())
            generated = generator.generate(root, metadata_path, components_path, EPOCH)
        notices = generated["THIRD_PARTY_NOTICES.txt"].decode("utf-8")
        self.assertIn("The authoritative license text is in LICENSE.", notices)
        self.assertNotIn("attribution is recorded in NOTICE", notices)
        self.assertNotIn("LICENSE and NOTICE files", notices)
        self.assertIn("See the LICENSE file shipped with this package.", notices)
        sbom = json.loads(generated["sbom.spdx.json"])
        root_package = next(package for package in sbom["packages"] if package["name"] == "inkling")
        self.assertEqual(root_package["copyrightText"], "NOASSERTION")
        self.assertNotIn("NOTICE", root_package["comment"])

    def test_license_file_is_reported_without_becoming_an_spdx_license(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            metadata_path, components_path, _alpha = self.fixture(root)
            (root / "Cargo.toml").write_text(
                '[package]\nname = "inkling"\nversion = "9.9.9"\n'
                'license-file = "LICENSE"\n',
                encoding="utf-8",
            )
            (root / "LICENSE").write_text("custom license text\n", encoding="utf-8")
            generated = generator.generate(root, metadata_path, components_path, EPOCH)
        notices = generated["THIRD_PARTY_NOTICES.txt"].decode("utf-8")
        self.assertIn("ROOT PROJECT LICENSE: NOASSERTION", notices)
        self.assertIn("Cargo.toml license-file: LICENSE", notices)
        # L3: point at the shipped license file, never at repository-only docs.
        self.assertIn("See the license file shipped with this package: LICENSE.", notices)
        self.assertNotIn("docs/license-owner-decision.md", notices)
        self.assertNotIn("Decision record", notices)
        sbom = json.loads(generated["sbom.spdx.json"])
        root_package = next(package for package in sbom["packages"] if package["name"] == "inkling")
        self.assertEqual(root_package["licenseDeclared"], "NOASSERTION")
        self.assertEqual(root_package["licenseConcluded"], "NOASSERTION")
        self.assertIn("license-file=LICENSE", root_package["comment"])
        self.assertNotIn("docs/license-owner-decision.md", root_package["comment"])

    def test_non_shipped_license_file_is_not_called_shipped(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            metadata_path, components_path, _alpha = self.fixture(root)
            (root / "Cargo.toml").write_text(
                '[package]\nname = "inkling"\nversion = "9.9.9"\n'
                'license-file = "COPYING"\n',
                encoding="utf-8",
            )
            (root / "COPYING").write_text("custom project license\n", encoding="utf-8")
            generated = generator.generate(root, metadata_path, components_path, EPOCH)
        notices = generated["THIRD_PARTY_NOTICES.txt"].decode("utf-8")
        self.assertIn("Cargo.toml license-file: COPYING", notices)
        self.assertNotIn("shipped with this package: COPYING", notices)
        self.assertIn("declared in Cargo.toml as COPYING", notices)
        self.assertIn("not shipped with this package", notices)
        self.assertIn("LICENSE and NOTICE files shipped with this package", notices)
        sbom = json.loads(generated["sbom.spdx.json"])
        root_package = next(
            package for package in sbom["packages"] if package["name"] == "inkling"
        )
        self.assertIn("license-file=COPYING", root_package["comment"])
        self.assertIn("not shipped with this package", root_package["comment"])

    def test_declared_license_with_license_file_keeps_declared_spdx_fields(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            metadata_path, components_path, _alpha = self.fixture(root)
            (root / "Cargo.toml").write_text(
                '[package]\nname = "inkling"\nversion = "9.9.9"\n'
                'license = "Apache-2.0"\nlicense-file = "COPYING"\n',
                encoding="utf-8",
            )
            (root / "LICENSE").write_bytes(ROOT_LICENSE.read_bytes())
            (root / "COPYING").write_text("custom project license\n", encoding="utf-8")
            generated = generator.generate(root, metadata_path, components_path, EPOCH)
        notices = generated["THIRD_PARTY_NOTICES.txt"].decode("utf-8")
        self.assertIn("Cargo.toml license-file: COPYING", notices)
        self.assertIn("additional to the declared license Apache-2.0", notices)
        self.assertNotIn("SBOM license fields remain NOASSERTION", notices)
        sbom = json.loads(generated["sbom.spdx.json"])
        root_package = next(
            package for package in sbom["packages"] if package["name"] == "inkling"
        )
        self.assertEqual(root_package["licenseDeclared"], "Apache-2.0")
        self.assertEqual(root_package["licenseConcluded"], "Apache-2.0")
        self.assertIn("license-file=COPYING", root_package["comment"])
        self.assertIn("additional to the declared license Apache-2.0", root_package["comment"])
        self.assertNotIn("remain NOASSERTION", root_package["comment"])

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

    def test_writer_uses_the_manifest_epoch_and_rejects_a_different_cli_epoch(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "Cargo.toml").write_text(
                '[package]\nname = "inkling"\nversion = "0.1.0"\n',
                encoding="utf-8",
            )
            (root / "Cargo.lock").write_text("version = 4\n", encoding="utf-8")
            disclosure = root / "share/doc/inkling"
            disclosure.mkdir(parents=True)
            (disclosure / "THIRD_PARTY_NOTICES.txt").write_text("notices\n", encoding="utf-8")
            (disclosure / "sbom.spdx.json").write_text("{}\n", encoding="utf-8")
            (disclosure / "DISCLOSURE_MANIFEST.json").write_text(
                json.dumps(
                    {
                        "component_count": 3,
                        "license_text_count": 2,
                        "source_date_epoch": EPOCH,
                    }
                )
                + "\n",
                encoding="utf-8",
            )
            binary = root / "inkling"
            binary.write_bytes(
                b"\x7fELF"
                + b"INKLING_COMPILED_PROFILE_V1;profile=release;opt_level=3;debug=false"
            )
            writer = load_module(
                "write_package_metadata_epoch", SCRIPTS / "write-package-metadata.py"
            )
            base = [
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
            ]
            output = disclosure / "PACKAGE_METADATA.json"
            with mock.patch.dict(
                "os.environ",
                {"SOURCE_DATE_EPOCH": str(EPOCH + 90_000)},
                clear=False,
            ):
                self.assertEqual(writer.main(base), 0)
            metadata = json.loads(output.read_text(encoding="utf-8"))
            self.assertEqual(metadata["source_date_epoch"], EPOCH)
            self.assertEqual(metadata["generated_at"], "1980-01-01T00:00:00Z")

            output.unlink()
            with mock.patch.dict("os.environ", {}, clear=True):
                self.assertEqual(
                    writer.main([*base, "--source-date-epoch", str(EPOCH + 1)]),
                    1,
                )
            self.assertFalse(output.exists())


if __name__ == "__main__":
    unittest.main()
