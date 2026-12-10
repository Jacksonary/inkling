"""Exercise Cargo's host-conditioned build graph without compiling crates."""

from __future__ import annotations

import contextlib
import io
import json
import os
import runpy
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
GENERATOR = runpy.run_path(str(ROOT / "scripts/generate-third-party-notices.py"))
DEFAULT_EPOCH = 315_532_800
BUNDLE_SCRIPTS = (
    ROOT / "scripts" / "bundle-macos.sh",
    ROOT / "scripts" / "bundle-linux.sh",
    ROOT / "scripts" / "bundle-windows.ps1",
)


class DisclosureHostIndependenceTests(unittest.TestCase):
    def test_includes_other_hosts_build_tools_but_excludes_dev_only_crates(self) -> None:
        cargo = os.environ.get("CARGO", "cargo")
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)

            def make_crate(path: Path, name: str, dependencies: str = "") -> None:
                (path / "src").mkdir(parents=True)
                (path / "src/lib.rs").write_text("", encoding="utf-8")
                (path / "Cargo.toml").write_text(
                    f'[package]\nname = "{name}"\nversion = "1.0.0"\nedition = "2021"\n'
                    + dependencies,
                    encoding="utf-8",
                )

            hosts = {"macos": "apple-helper", "linux": "linux-helper", "windows": "windows-helper"}
            host_graph = ""
            for host, name in hosts.items():
                make_crate(root / name, name)
                host_graph += (
                    f"\n[target.'cfg(target_os = \"{host}\")'.dependencies]\n"
                    f'{name} = {{ path = "../{name}" }}\n'
                )
            make_crate(root / "build-tool", "build-tool", host_graph)
            make_crate(root / "dev-only", "dev-only")
            make_crate(
                root, "test-app",
                '[build-dependencies]\nbuild-tool = { path = "build-tool" }\n'
                '[dev-dependencies]\ndev-only = { path = "dev-only" }\n',
            )
            subprocess.run(
                [cargo, "generate-lockfile", "--offline"],
                cwd=root, check=True, capture_output=True, timeout=30,
            )
            actual = set(GENERATOR["load_components"](root, cargo, None))
            self.assertEqual(
                actual,
                {(name, "1.0.0") for name in ("test-app", "build-tool", *hosts.values())},
            )


def check_invocation(script: str) -> str:
    """Return the generator invocation, joining shell/PowerShell continuations."""
    lines = script.splitlines()
    for index, line in enumerate(lines):
        if "generate-third-party-notices.py" not in line:
            continue
        parts = [line]
        while parts[-1].rstrip().endswith(("\\", "`")):
            index += 1
            if index >= len(lines):
                break
            parts.append(lines[index])
        return "\n".join(parts)
    raise AssertionError("script does not invoke generate-third-party-notices.py")


class DisclosureCheckEpochTests(unittest.TestCase):
    def test_check_mode_uses_the_epoch_recorded_in_the_committed_manifest(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory)
            epoch = 1_234_567_890
            (output / "DISCLOSURE_MANIFEST.json").write_text(
                json.dumps({"source_date_epoch": epoch}), encoding="utf-8"
            )
            args = GENERATOR["parse_args"](["--check", "--output-dir", str(output)])
            with mock.patch.dict(os.environ, {"SOURCE_DATE_EPOCH": "42"}):
                self.assertEqual(
                    GENERATOR["check_generation_epoch"](args, output), epoch
                )

    def test_explicit_epoch_still_wins_in_check_mode(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory)
            (output / "DISCLOSURE_MANIFEST.json").write_text(
                json.dumps({"source_date_epoch": 1_234_567_890}), encoding="utf-8"
            )
            args = GENERATOR["parse_args"](
                ["--check", "--output-dir", str(output), "--source-date-epoch", "7"]
            )
            self.assertEqual(GENERATOR["check_generation_epoch"](args, output), 7)

    def test_check_without_a_manifest_falls_back_to_the_environment(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory)
            args = GENERATOR["parse_args"](["--check", "--output-dir", str(output)])
            with mock.patch.dict(os.environ, {"SOURCE_DATE_EPOCH": "99"}):
                self.assertEqual(GENERATOR["check_generation_epoch"](args, output), 99)

    def test_check_mode_rejects_non_object_manifests_without_a_traceback(self) -> None:
        for payload in ("[]", "null", "42", '"x"'):
            with self.subTest(payload=payload):
                with tempfile.TemporaryDirectory() as directory:
                    output = Path(directory)
                    (output / "DISCLOSURE_MANIFEST.json").write_text(
                        payload, encoding="utf-8"
                    )
                    args = GENERATOR["parse_args"](
                        ["--check", "--output-dir", str(output)]
                    )
                    with self.assertRaisesRegex(
                        GENERATOR["GenerationError"], "must contain a JSON object"
                    ):
                        GENERATOR["check_generation_epoch"](args, output)

                    stderr = io.StringIO()
                    with contextlib.redirect_stderr(stderr):
                        result = GENERATOR["main"](
                            [
                                "--root",
                                str(output),
                                "--output-dir",
                                str(output),
                                "--check",
                            ]
                        )
                    self.assertEqual(result, 1)
                    self.assertIn("FAIL ", stderr.getvalue())
                    self.assertNotIn("Traceback", stderr.getvalue())

    def test_check_and_generation_agree_under_a_non_default_environment_epoch(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / "root"
            output = Path(directory) / "out"
            root.mkdir()
            output.mkdir()
            generated = {
                "THIRD_PARTY_NOTICES.txt": b"notices",
                "sbom.spdx.json": b"sbom",
                "DISCLOSURE_MANIFEST.json": json.dumps(
                    {"source_date_epoch": DEFAULT_EPOCH}
                ).encode("utf-8"),
            }
            for name, data in generated.items():
                (output / name).write_bytes(data)

            seen: list[int] = []

            def fake_generate(inner_root, metadata_json, components_json, epoch):
                seen.append(epoch)
                return generated

            generator_globals = GENERATOR["main"].__globals__
            original = generator_globals["generate"]
            generator_globals["generate"] = fake_generate
            try:
                with mock.patch.dict(os.environ, {"SOURCE_DATE_EPOCH": "4000000000"}):
                    stderr = io.StringIO()
                    with contextlib.redirect_stderr(stderr):
                        result = GENERATOR["main"](
                            ["--root", str(root), "--output-dir", str(output), "--check"]
                        )
            finally:
                generator_globals["generate"] = original

            self.assertEqual(result, 0, stderr.getvalue())
            self.assertEqual(seen, [DEFAULT_EPOCH])

    def test_check_still_fails_when_committed_bytes_drift(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / "root"
            output = Path(directory) / "out"
            root.mkdir()
            output.mkdir()
            generated = {
                "THIRD_PARTY_NOTICES.txt": b"notices",
                "sbom.spdx.json": b"sbom",
                "DISCLOSURE_MANIFEST.json": json.dumps(
                    {"source_date_epoch": DEFAULT_EPOCH}
                ).encode("utf-8"),
            }
            for name, data in generated.items():
                (output / name).write_bytes(data)
            (output / "THIRD_PARTY_NOTICES.txt").write_bytes(b"stale")

            generator_globals = GENERATOR["main"].__globals__
            original = generator_globals["generate"]
            generator_globals["generate"] = lambda *args: generated
            try:
                with mock.patch.dict(os.environ, {"SOURCE_DATE_EPOCH": "4000000000"}):
                    stderr = io.StringIO()
                    with contextlib.redirect_stderr(stderr):
                        result = GENERATOR["main"](
                            ["--root", str(root), "--output-dir", str(output), "--check"]
                        )
            finally:
                generator_globals["generate"] = original

            self.assertEqual(result, 1)
            self.assertIn("differs", stderr.getvalue())


class BundleScriptEpochTests(unittest.TestCase):
    def test_bundle_scripts_do_not_override_the_check_epoch(self) -> None:
        # Passing the packaging SOURCE_DATE_EPOCH here would reintroduce the
        # drift this test guards against: --check resolves the manifest epoch.
        for script in BUNDLE_SCRIPTS:
            with self.subTest(script=script.name):
                invocation = check_invocation(script.read_text(encoding="utf-8"))
                self.assertIn("--check", invocation)
                self.assertNotIn("--source-date-epoch", invocation)

    def test_package_metadata_is_written_with_the_manifest_epoch(self) -> None:
        # PACKAGE_METADATA.json must use the same epoch as the committed
        # DISCLOSURE_MANIFEST.json/Notices/SBOM. The archive timestamp epoch is
        # a separate input and must not be forwarded to the metadata writer.
        for script in BUNDLE_SCRIPTS:
            text = script.read_text(encoding="utf-8")
            start = text.index("write-package-metadata.py")
            end = text.index("PACKAGE_METADATA.json", start)
            invocation = text[start:end]
            with self.subTest(script=script.name):
                self.assertNotIn("--source-date-epoch", invocation)


if __name__ == "__main__":
    unittest.main()
