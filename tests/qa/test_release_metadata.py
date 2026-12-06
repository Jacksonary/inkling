from __future__ import annotations

import importlib.util
import json
import os
import platform
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "release-metadata.py"
CHECK_SCRIPT = ROOT / "scripts" / "check-ci-package.py"
SPEC = importlib.util.spec_from_file_location("release_metadata", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
release = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = release
SPEC.loader.exec_module(release)


def python39_interpreter() -> Path | None:
    candidates = [
        os.environ.get("INKLING_PYTHON39"),
        "/usr/bin/python3" if platform.system() == "Darwin" else None,
        shutil.which("python3.9"),
    ]
    seen: set[str] = set()
    for candidate in candidates:
        if not candidate or candidate in seen:
            continue
        seen.add(candidate)
        try:
            result = subprocess.run(
                [candidate, "-c", "import sys; print(*sys.version_info[:2])"],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
        except OSError:
            continue
        if result.returncode == 0 and result.stdout.strip() == "3 9":
            return Path(candidate)
    return None


def metadata_fixture(zorite_manifest: Path | None = None) -> dict:
    def package(
        name: str,
        version: str,
        license_name: str,
        repository: str,
        source,
        manifest_path: Path | None = None,
    ):
        value = {
            "id": f"{name}@{version}",
            "name": name,
            "version": version,
            "license": license_name,
            "repository": repository,
            "source": source,
        }
        if manifest_path is not None:
            value["manifest_path"] = str(manifest_path)
        return value

    packages = [
        package("inkling", "0.1.0", None, None, None),
        package(
            "zorite-editor",
            "0.11.7",
            "MIT",
            "https://github.com/packetThrower/zorite-editor",
            None,
            zorite_manifest,
        ),
        package(
            "merman",
            "0.11.0",
            "MIT OR Apache-2.0",
            "https://github.com/Latias94/merman",
            "registry+https://github.com/rust-lang/crates.io-index",
        ),
        package(
            "ratex-parser",
            "0.1.16",
            "MIT",
            "https://github.com/erweixin/RaTeX",
            "registry+https://github.com/rust-lang/crates.io-index",
        ),
    ]
    return {
        "packages": packages,
        "resolve": {
            "root": "inkling@0.1.0",
            "nodes": [
                {
                    "id": "inkling@0.1.0",
                    "deps": [{"pkg": package["id"]} for package in packages[1:]],
                },
                *({"id": package["id"], "deps": []} for package in packages[1:]),
            ],
        },
    }


class ReleaseMetadataTests(unittest.TestCase):
    def setUp(self) -> None:
        # Keep fixture provenance independent of the runner's own CI identity.
        # Tests that exercise accepted CI metadata set their fixture values.
        environment = mock.patch.dict(os.environ, {"GITHUB_ACTIONS": "false"})
        environment.start()
        self.addCleanup(environment.stop)
        for name in ("INKLING_SOURCE_REVISION", "INKLING_BUILD_ID"):
            os.environ.pop(name, None)

    def make_repository(self, root: Path) -> None:
        (root / "src").mkdir()
        (root / "src/main.rs").write_text("fn main() {}\n", encoding="utf-8")
        (root / "Cargo.toml").write_text(
            "[package]\nname = \"inkling\"\nversion = \"0.1.0\"\n",
            encoding="utf-8",
        )
        (root / "Cargo.lock").write_text(
            """
[[package]]
name = "merman"
version = "0.11.0"
checksum = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"

[[package]]
name = "ratex-parser"
version = "0.1.16"
checksum = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
""".lstrip(),
            encoding="utf-8",
        )
        vendor_license = root / "vendor/zorite-editor/LICENSE"
        vendor_license.parent.mkdir(parents=True)
        vendor_license.write_text("Zorite MIT license text\n", encoding="utf-8")
        asset = root / "assets/icons/in-app/logo.png"
        asset.parent.mkdir(parents=True)
        asset.write_bytes(b"PNG fixture")
        release.write_source_manifest(
            root, [], root / release.SOURCE_MANIFEST_NAME
        )

    def make_cargo_repository(self, root: Path) -> None:
        self.make_repository(root)
        (root / "src/main.rs").write_text("fn main() {}\n", encoding="utf-8")
        (root / "Cargo.toml").write_text(
            "[package]\nname = \"inkling\"\nversion = \"0.1.0\"\n"
            "edition = \"2021\"\n",
            encoding="utf-8",
        )
        (root / "Cargo.lock").write_text(
            "version = 3\n\n[[package]]\nname = \"inkling\"\nversion = \"0.1.0\"\n",
            encoding="utf-8",
        )

    def make_git_repository(self, root: Path) -> str:
        subprocess.run(["git", "init", "-q", str(root)], check=True)
        subprocess.run(["git", "-C", str(root), "add", "."], check=True)
        subprocess.run(
            [
                "git",
                "-C",
                str(root),
                "-c",
                "user.name=Inkling QA",
                "-c",
                "user.email=qa@example.invalid",
                "commit",
                "-qm",
                "fixture",
            ],
            check=True,
        )
        return subprocess.run(
            ["git", "-C", str(root), "rev-parse", "HEAD"],
            stdout=subprocess.PIPE,
            text=True,
            check=True,
        ).stdout.strip()

    def test_tree_hash_excludes_build_products(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.make_repository(root)
            before = release.source_tree_hash(root)
            (root / "target").mkdir()
            (root / "target/mutable.bin").write_bytes(b"changes on every build")
            (root / ".DS_Store").write_bytes(b"local metadata")
            self.assertEqual(release.source_tree_hash(root), before)
            (root / "src/main.rs").write_text("fn main() { changed(); }\n", encoding="utf-8")
            self.assertNotEqual(release.source_tree_hash(root), before)

    def test_rustc_version_ignores_rustup_output(self) -> None:
        version = "rustc 1.100.0 (0ef1bc386 2026-11-09)"
        completed = subprocess.CompletedProcess(
            ["rustc", "--version"],
            0,
            stdout=f"info: syncing channel updates\n{version}\n".encode(),
        )
        with mock.patch.object(release.subprocess, "run", return_value=completed):
            self.assertEqual(release.detect_rustc_version(), version)

    def test_custom_outputs_and_bench_generated_files_do_not_change_provenance(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.make_cargo_repository(root)
            binary = root / "custom-target/release/inkling"
            binary.parent.mkdir(parents=True)
            binary.write_bytes(b"binary fixture")
            excludes = [str(root / "dist"), str(root / "custom-target")]
            with mock.patch.dict(
                release.os.environ,
                {"INKLING_BUILD_ID": "source-set-regression"},
            ):
                before_notice = release.render_notices(root, excludes)
                before_info = release.build_info(
                    root,
                    platform_name="linux",
                    architecture="x86_64",
                    version="0.1.0",
                    artifact="Inkling-0.1.0-linux-x86_64.tar.gz",
                    bundle_id="not-applicable",
                    binary=binary,
                    binary_relative="bin/inkling",
                    exclude_values=excludes,
                )
                (root / "dist/Inkling.app/Contents/MacOS").mkdir(parents=True)
                (root / "dist/Inkling.app/Contents/MacOS/Inkling").write_bytes(b"generated")
                (root / "custom-target/release/generated.bin").write_bytes(b"generated")
                (root / "bench/tauri2/dist").mkdir(parents=True)
                (root / "bench/tauri2/dist/generated.js").write_bytes(b"generated")
                (root / "bench/tauri2/src-tauri/gen").mkdir(parents=True)
                (root / "bench/tauri2/src-tauri/gen/schema.json").write_text("{}", encoding="utf-8")
                after_notice = release.render_notices(root, excludes)
                after_info = release.build_info(
                    root,
                    platform_name="linux",
                    architecture="x86_64",
                    version="0.1.0",
                    artifact="Inkling-0.1.0-linux-x86_64.tar.gz",
                    bundle_id="not-applicable",
                    binary=binary,
                    binary_relative="bin/inkling",
                    exclude_values=excludes,
                )
        self.assertEqual(after_notice, before_notice)
        self.assertEqual(after_info, before_info)
        self.assertIn("dist", before_notice)
        self.assertIn("custom-target", before_notice)

    def test_unversioned_snapshot_without_manifest_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.make_repository(root)
            (root / release.SOURCE_MANIFEST_NAME).unlink()
            with self.assertRaisesRegex(release.MetadataError, "source-manifest.txt"):
                release.source_snapshot(root)

    def test_git_revision_requires_head_match_and_clean_tracked_files(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.make_cargo_repository(root)
            head = self.make_git_repository(root)
            binary = root / "target/release/inkling"
            binary.parent.mkdir(parents=True)
            binary.write_bytes(b"binary fixture")
            with mock.patch.dict(
                release.os.environ,
                {
                    "INKLING_SOURCE_REVISION": head,
                    "INKLING_BUILD_ID": "git-clean",
                    "GITHUB_ACTIONS": "true",
                },
            ):
                info = release.build_info(
                    root,
                    platform_name="linux",
                    architecture="x86_64",
                    version="0.1.0",
                    artifact="Inkling-0.1.0-linux-x86_64.tar.gz",
                    bundle_id="not-applicable",
                    binary=binary,
                    binary_relative="bin/inkling",
                )
            self.assertIn(f"source_revision={head}", info)
            self.assertIn("source_state=exact", info)
            self.assertIn("source_verifiable=yes", info)
            self.assertIn("evidence_scope=ci", info)
            self.assertIn("acceptance_eligible=yes", info)

            with mock.patch.dict(
                release.os.environ,
                {
                    "INKLING_SOURCE_REVISION": head,
                    "INKLING_BUILD_ID": "git-local",
                    "GITHUB_ACTIONS": "false",
                },
            ):
                local_info = release.build_info(
                    root,
                    platform_name="linux",
                    architecture="x86_64",
                    version="0.1.0",
                    artifact="Inkling-0.1.0-linux-x86_64.tar.gz",
                    bundle_id="not-applicable",
                    binary=binary,
                    binary_relative="bin/inkling",
                )
            self.assertIn("source_state=local-clean", local_info)
            self.assertIn("evidence_scope=local", local_info)
            self.assertIn("acceptance_eligible=no", local_info)

            (root / "src/main.rs").write_text("fn main() { dirty(); }\n", encoding="utf-8")
            with mock.patch.dict(release.os.environ, {"INKLING_SOURCE_REVISION": head}):
                with self.assertRaisesRegex(release.MetadataError, "tracked files are dirty"):
                    release.build_info(
                        root,
                        platform_name="linux",
                        architecture="x86_64",
                        version="0.1.0",
                        artifact="Inkling-0.1.0-linux-x86_64.tar.gz",
                        bundle_id="not-applicable",
                        binary=binary,
                        binary_relative="bin/inkling",
                    )

            with mock.patch.dict(release.os.environ, {"INKLING_SOURCE_REVISION": "2" * 40}):
                with self.assertRaisesRegex(release.MetadataError, "does not match Git HEAD"):
                    release.build_info(
                        root,
                        platform_name="linux",
                        architecture="x86_64",
                        version="0.1.0",
                        artifact="Inkling-0.1.0-linux-x86_64.tar.gz",
                        bundle_id="not-applicable",
                        binary=binary,
                        binary_relative="bin/inkling",
                    )

    def test_git_source_set_excludes_declared_outputs_but_rejects_unexpected_untracked_source(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.make_cargo_repository(root)
            self.make_git_repository(root)
            dist = root / "dist"
            dist.mkdir()
            (dist / "generated.bin").write_bytes(b"generated")
            snapshot = release.source_snapshot(root, [str(dist)])
            self.assertEqual(snapshot["source_set"], "git-tracked")
            self.assertIn("dist", snapshot["source_excludes"])

            (root / "src/unexpected.rs").write_text("untracked source", encoding="utf-8")
            with self.assertRaisesRegex(release.MetadataError, "untracked source files"):
                release.source_snapshot(root, [str(dist)])

    def test_unsigned_public_distribution_metadata_keeps_platform_warnings(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.make_repository(root)
            apple = release.distribution_text(root, "macos", "ad-hoc", "public-release")
            windows = release.distribution_text(root, "windows", "none", "public-release")
            for notice in (apple, windows):
                self.assertIn("package_mode=public-release\n", notice)
                self.assertIn("public_distribution_claim=yes\n", notice)
            self.assertIn("notarized=no\n", apple)
            self.assertIn("developer_id_signed=no\n", apple)
            self.assertIn("Gatekeeper may prevent launch", apple)
            self.assertIn("code_signing=none\n", windows)
            self.assertIn("SmartScreen may require confirmation", windows)
            signed = release.distribution_text(root, "macos", "developer-id", "public-release")
            self.assertIn("notarized=yes\n", signed)

    def test_build_info_rejects_empty_build_id_and_marks_staging_artifact(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.make_repository(root)
            binary = root / "Inkling"
            binary.write_bytes(b"binary fixture")
            with mock.patch.dict(release.os.environ, {"INKLING_BUILD_ID": ""}):
                with self.assertRaisesRegex(release.MetadataError, "unsupported characters"):
                    release.build_info(
                        root,
                        platform_name="macos",
                        architecture="arm64",
                        version="0.1.0",
                        artifact="none",
                        bundle_id="local.inkling.app",
                        binary=binary,
                        binary_relative="Contents/MacOS/Inkling",
                    )
            with mock.patch.dict(
                release.os.environ,
                {"INKLING_BUILD_ID": "local-staging", "GITHUB_ACTIONS": "false"},
            ):
                info = release.build_info(
                    root,
                    platform_name="macos",
                    architecture="arm64",
                    version="0.1.0",
                    artifact="none",
                    bundle_id="local.inkling.app",
                    binary=binary,
                    binary_relative="Contents/MacOS/Inkling",
                )
        self.assertIn("artifact=none", info)
        self.assertIn("artifact_kind=staging", info)
        self.assertIn("evidence_scope=local", info)
        self.assertIn("acceptance_eligible=no", info)

    def test_cli_notice_and_build_info_stay_equal_with_custom_outputs(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / "repo"
            root.mkdir()
            self.make_cargo_repository(root)
            dist = root / "dist"
            custom_target = root / "custom-target"
            binary = custom_target / "release/inkling"
            binary.parent.mkdir(parents=True)
            binary.write_bytes(b"ELF fixture")
            (dist / "Inkling.app/Contents/MacOS").mkdir(parents=True)
            (dist / "Inkling.app/Contents/MacOS/Inkling").write_bytes(b"generated")
            environment = os.environ.copy()
            environment.update(
                {
                    "INKLING_BUILD_ID": "custom-output-regression",
                    "CARGO_TARGET_DIR": str(custom_target),
                }
            )
            base_command = [
                sys.executable,
                str(SCRIPT),
                "--root",
                str(root),
                "--exclude",
                str(dist),
                "--exclude",
                str(custom_target),
            ]

            def run(*arguments: str) -> None:
                result = subprocess.run(
                    [*base_command, *arguments],
                    cwd=root,
                    env=environment,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                )
                self.assertEqual(
                    result.returncode,
                    0,
                    f"custom-output CLI failed: {result.stdout}\n{result.stderr}",
                )

            first_notice = dist / "first-NOTICE.txt"
            first_info = dist / "first-BUILD-INFO.txt"
            run("notices", "--output", str(first_notice))
            run(
                "build-info",
                "--platform",
                "linux",
                "--architecture",
                "x86_64",
                "--version",
                "0.1.0",
                "--artifact",
                "Inkling-0.1.0-linux-x86_64.tar.gz",
                "--bundle-id",
                "not-applicable",
                "--binary",
                str(binary),
                "--binary-relative",
                "bin/inkling",
                "--output",
                str(first_info),
            )

            (dist / "another-generated.bin").write_bytes(b"generated")
            (root / "bench/tauri2/dist").mkdir(parents=True)
            (root / "bench/tauri2/dist/generated.js").write_bytes(b"generated")
            (root / "bench/tauri2/src-tauri/gen").mkdir(parents=True)
            (root / "bench/tauri2/src-tauri/gen/schema.json").write_text("{}", encoding="utf-8")
            second_notice = dist / "second-NOTICE.txt"
            second_info = dist / "second-BUILD-INFO.txt"
            run("notices", "--output", str(second_notice))
            run(
                "build-info",
                "--platform",
                "linux",
                "--architecture",
                "x86_64",
                "--version",
                "0.1.0",
                "--artifact",
                "Inkling-0.1.0-linux-x86_64.tar.gz",
                "--bundle-id",
                "not-applicable",
                "--binary",
                str(binary),
                "--binary-relative",
                "bin/inkling",
                "--output",
                str(second_info),
            )
            self.assertEqual(first_notice.read_bytes(), second_notice.read_bytes())
            self.assertEqual(first_info.read_bytes(), second_info.read_bytes())

    def test_notices_include_locked_components_assets_and_no_project_license(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.make_repository(root)
            manifest = root / "vendor/zorite-editor/Cargo.toml"
            manifest.write_text("[package]\nname = \"zorite-editor\"\n", encoding="utf-8")
            with mock.patch.object(
                release,
                "cargo_metadata",
                return_value=metadata_fixture(manifest),
            ):
                notices = release.render_notices(root)
        self.assertIn("project_license=NOASSERTION", notices)
        self.assertIn("No project license is granted or inferred", notices)
        self.assertIn("zorite-editor 0.11.7", notices)
        self.assertIn("Zorite MIT license text", notices)
        self.assertIn("merman 0.11.0", notices)
        self.assertIn("ratex-parser 0.1.16", notices)
        self.assertIn("a" * 64, notices)
        self.assertIn("assets/icons/in-app/logo.png", notices)
        self.assertIn("Bundled font files: NONE", notices)
        self.assertIn("license_text_missing_count=2", notices)
        self.assertIn("asset_license_not_declared_count=1", notices)

    def test_notices_report_an_existing_manifest_license_without_rewriting_it(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.make_repository(root)
            (root / "Cargo.toml").write_text(
                "[package]\nname = \"inkling\"\nversion = \"0.1.0\"\n"
                'license = "MIT OR Apache-2.0"\n',
                encoding="utf-8",
            )
            with mock.patch.object(release, "cargo_metadata", return_value=metadata_fixture()):
                notices = release.render_notices(root)
        self.assertIn("project_license=MIT OR Apache-2.0", notices)
        self.assertNotIn("do not declare a project license", notices)

    def test_spdx_sbom_reuses_locked_graph_checksums_and_license_disclosure(self) -> None:
        import json

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.make_repository(root)
            manifest = root / "vendor/zorite-editor/Cargo.toml"
            manifest.write_text("[package]\nname = \"zorite-editor\"\n", encoding="utf-8")
            with mock.patch.object(
                release,
                "cargo_metadata",
                return_value=metadata_fixture(manifest),
            ):
                first = release.render_spdx(root)
                second = release.render_spdx(root)
        self.assertEqual(first, second)
        document = json.loads(first)
        release.validate_spdx(document)
        self.assertEqual(document["spdxVersion"], "SPDX-2.3")
        self.assertEqual(document["dataLicense"], "CC0-1.0")
        self.assertEqual(len(document["packages"]), 4)
        root_package = next(package for package in document["packages"] if package["name"] == "inkling")
        self.assertEqual(root_package["licenseDeclared"], "NOASSERTION")
        self.assertIn("project_license=NOASSERTION", root_package["comment"])
        self.assertIn("license_text_missing_count=2", document["comment"])
        merman = next(package for package in document["packages"] if package["name"] == "merman")
        self.assertEqual(merman["checksums"][0]["checksumValue"], "a" * 64)
        self.assertEqual(merman["externalRefs"][0]["referenceLocator"], "pkg:cargo/merman@0.11.0")

    def test_build_info_records_source_tree_binary_path_and_revision(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.make_repository(root)
            binary = root / "Inkling.exe"
            binary.write_bytes(b"MZ fixture")
            sbom = root / "sbom.spdx.json"
            sbom.write_text(
                '{"SPDXID":"SPDXRef-DOCUMENT","spdxVersion":"SPDX-2.3",'
                '"dataLicense":"CC0-1.0","name":"Inkling-0.1.0",'
                '"documentNamespace":"https://spdx.org/spdxdocs/inkling-test",'
                '"creationInfo":{"created":"1980-01-01T00:00:00Z",'
                '"creators":["Tool: test"]},'
                '"documentDescribes":["SPDXRef-Package-inkling-0.1.0"],'
                '"packages":[{"SPDXID":"SPDXRef-Package-inkling-0.1.0",'
                '"name":"inkling","licenseConcluded":"NOASSERTION",'
                '"licenseDeclared":"NOASSERTION","copyrightText":"NOASSERTION"}],'
                '"relationships":[]}',
                encoding="utf-8",
            )
            revision = "1" * 40
            with mock.patch.dict(
                release.os.environ,
                {
                    "INKLING_SOURCE_REVISION": revision,
                    "INKLING_BUILD_ID": "123-1",
                    "GITHUB_ACTIONS": "false",
                },
            ):
                tree_hash = release.source_tree_hash(root)
                info = release.build_info(
                    root,
                    platform_name="windows",
                    architecture="x64",
                    version="0.1.0",
                    artifact="Inkling-0.1.0-windows-x64.zip",
                    bundle_id="not-applicable",
                    binary=binary,
                    binary_relative="Inkling.exe",
                    sbom=sbom,
                )
                sbom_hash = release.sha256_file(sbom)
        self.assertIn("source_revision=unversioned-worktree", info)
        self.assertIn("source_state=unversioned", info)
        self.assertIn("source_verifiable=no", info)
        self.assertIn(f"source_tree_sha256={tree_hash}", info)
        self.assertNotIn("binary_sha256=", info)
        self.assertIn("evidence_scope=local", info)
        self.assertIn("acceptance_eligible=no", info)
        self.assertIn("build_id=123-1", info)
        self.assertIn("python=3.", info)
        self.assertIn("code_signing=none", info)
        self.assertIn("notarized=not-applicable", info)
        self.assertIn(f"sbom_sha256={sbom_hash}", info)
        self.assertIn("sbom_package_count=1", info)

    def test_build_info_rejects_an_invented_source_revision(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.make_repository(root)
            binary = root / "Inkling.exe"
            binary.write_bytes(b"MZ fixture")
            with mock.patch.dict(release.os.environ, {"INKLING_SOURCE_REVISION": "main"}):
                with self.assertRaisesRegex(release.MetadataError, "lowercase Git hash"):
                    release.build_info(
                        root,
                        platform_name="windows",
                        architecture="x64",
                        version="0.1.0",
                        artifact="Inkling-0.1.0-windows-x64.zip",
                        bundle_id="not-applicable",
                        binary=binary,
                        binary_relative="Inkling.exe",
                    )

    def test_python39_cli_runs_notices_build_info_and_checker(self) -> None:
        interpreter = python39_interpreter()
        if interpreter is None:
            if platform.system() == "Darwin" or os.environ.get("INKLING_PYTHON39"):
                self.fail("Python 3.9 is required; set INKLING_PYTHON39")
            self.skipTest("Python 3.9 is unavailable; set INKLING_PYTHON39")
        with tempfile.TemporaryDirectory() as temporary:
            work = Path(temporary)
            notices = work / "THIRD_PARTY_NOTICES.txt"
            result = subprocess.run(
                [
                    str(interpreter),
                    str(SCRIPT),
                    "--root",
                    str(ROOT),
                    "notices",
                    "--output",
                    str(notices),
                ],
                cwd=ROOT,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            self.assertEqual(
                result.returncode,
                0,
                f"Python 3.9 notices failed: {result.stdout}\n{result.stderr}",
            )
            notice_bytes = notices.read_bytes()
            self.assertIn(b"project_license=NOASSERTION", notice_bytes)
            self.assertIn(b"zorite-editor 0.11.7", notice_bytes)
            self.assertIn(b"merman 0.11.0", notice_bytes)
            self.assertIn(b"ratex-parser 0.1.16", notice_bytes)
            self.assertNotIn(b"\r\n", notice_bytes)

            sbom = work / "sbom.spdx.json"
            result = subprocess.run(
                [
                    str(interpreter),
                    str(SCRIPT),
                    "--root",
                    str(ROOT),
                    "sbom",
                    "--output",
                    str(sbom),
                ],
                cwd=ROOT,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            self.assertEqual(
                result.returncode,
                0,
                f"Python 3.9 SPDX failed: {result.stdout}\n{result.stderr}",
            )
            spdx_document = json.loads(sbom.read_text(encoding="utf-8"))
            self.assertEqual(spdx_document["spdxVersion"], "SPDX-2.3")
            self.assertEqual(spdx_document["packages"][0]["licenseDeclared"], "NOASSERTION")

            binary = work / "Inkling.exe"
            binary.write_bytes(b"MZ Python 3.9 fixture")
            build_info = work / "BUILD-INFO.txt"
            environment = os.environ.copy()
            environment.update(
                {
                    "INKLING_SOURCE_REVISION": release.UNVERSIONED,
                    "INKLING_BUILD_ID": "python39-regression",
                }
            )
            result = subprocess.run(
                [
                    str(interpreter),
                    str(SCRIPT),
                    "--root",
                    str(ROOT),
                    "build-info",
                    "--platform",
                    "windows",
                    "--architecture",
                    "x64",
                    "--version",
                    "0.1.0",
                    "--artifact",
                    "Inkling-0.1.0-windows-x64.zip",
                    "--bundle-id",
                    "not-applicable",
                    "--sbom",
                    str(sbom),
                    "--binary",
                    str(binary),
                    "--binary-relative",
                    "Inkling.exe",
                    "--output",
                    str(build_info),
                ],
                cwd=ROOT,
                env=environment,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            self.assertEqual(
                result.returncode,
                0,
                f"Python 3.9 build-info failed: {result.stdout}\n{result.stderr}",
            )
            build_info_text = build_info.read_text(encoding="utf-8")
            self.assertIn("source_revision=unversioned-worktree", build_info_text)
            self.assertIn("source_state=unversioned", build_info_text)
            self.assertIn("platform=windows", build_info_text)
            self.assertIn("build_id=python39-regression", build_info_text)
            self.assertIn(f"sbom_sha256={release.sha256_file(sbom)}", build_info_text)
            self.assertIn(
                f"sbom_package_count={len(spdx_document['packages'])}",
                build_info_text,
            )

            result = subprocess.run(
                [str(interpreter), str(CHECK_SCRIPT), "--help"],
                cwd=ROOT,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            self.assertEqual(
                result.returncode,
                0,
                f"Python 3.9 checker import failed: {result.stdout}\n{result.stderr}",
            )
            self.assertIn("Verify an Inkling package", result.stdout)


if __name__ == "__main__":
    unittest.main()
