from __future__ import annotations

import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github" / "workflows" / "native-build.yml"


def job_block(workflow: str, name: str) -> str:
    """Return one two-space-indented YAML job without requiring PyYAML."""
    start = re.search(rf"(?m)^  {re.escape(name)}:\s*$", workflow)
    if start is None:
        raise AssertionError(f"workflow job {name!r} was not found")
    end = re.search(r"(?m)^  [A-Za-z0-9_-]+:\s*$", workflow[start.end() :])
    stop = start.end() + end.start() if end is not None else len(workflow)
    return workflow[start.start() : stop]


class NativeBuildWorkflowTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.workflow = WORKFLOW.read_text(encoding="utf-8")

    def test_locked_three_platform_release_graph_is_preserved(self) -> None:
        package = job_block(self.workflow, "package")
        for required in (
            "name: package-${{ matrix.name }}",
            "name: macos-arm64",
            "os: macos-15",
            "platform: macos",
            "name: linux-x86_64",
            "os: ubuntu-22.04",
            "platform: linux",
            "name: windows-x64",
            "os: windows-2022",
            "platform: windows",
            "cargo test --release --locked",
            "cargo build --release --locked --bin inkling",
            "python3 scripts/check-full-integration.py --exports-only --no-build",
            "scripts/bundle-macos.sh --skip-build",
            "scripts/bundle-linux.sh --skip-build",
            "scripts/bundle-windows.ps1 -SkipBuild",
            "scripts/check-ci-package.py",
            "--archive ${{ matrix.archive }}",
            "--source-revision \"${INKLING_SOURCE_REVISION}\"",
            "--evidence-dir target/evidence",
            "Linux Xvfb window smoke",
            "--smoke-only",
            "actions/upload-artifact@v4",
            "Optional macOS desktop smoke",
            "Optional Windows desktop smoke",
        ):
            with self.subTest(required=required):
                self.assertIn(required, package)

        self.assertEqual(package.count("cargo test --release --locked"), 1)
        self.assertEqual(package.count("cargo build --release --locked --bin inkling"), 1)
        self.assertLess(package.index("Build the single release binary"), package.index("Verify full CLI export suite"))
        self.assertLess(package.index("Verify full CLI export suite"), package.index("Package macOS arm64 app"))
        self.assertLess(package.index("Verify archive"), package.index("Upload verified CI package"))
        self.assertLess(package.index("Linux Xvfb window smoke"), package.index("Upload verified CI package"))
        self.assertLess(package.index("Upload verified CI package"), package.index("Optional macOS desktop smoke"))
        self.assertLess(package.index("Upload verified CI package"), package.index("Optional Windows desktop smoke"))
        self.assertLess(
            package.index("Optional Windows desktop smoke"),
            package.index("Upload optional desktop smoke evidence"),
        )

    def test_all_packages_record_the_same_checkout_and_upload_evidence(self) -> None:
        package = job_block(self.workflow, "package")
        self.assertIn("uses: actions/setup-python@v5", package)
        self.assertIn("python-version: '3.12'", package)
        self.assertIn("INKLING_SOURCE_REVISION: ${{ github.sha }}", self.workflow)
        self.assertIn(
            "INKLING_BUILD_ID: ${{ github.run_id }}-${{ github.run_attempt }}",
            self.workflow,
        )
        self.assertIn('--source-revision "${INKLING_SOURCE_REVISION}"', package)
        self.assertIn("--evidence-dir target/evidence", package)
        self.assertIn("INKLING_PYTHON: ${{ matrix.python }}", package)
        upload = package[package.index("Upload verified CI package") :]
        self.assertIn("target/evidence/*", upload)
        self.assertIn("name: inkling-${{ matrix.name }}", upload)
        self.assertNotIn("continue-on-error", package)

    def test_macos_qa_pins_python_and_real_39_subprocess(self) -> None:
        offscreen = job_block(self.workflow, "debug-offscreen")
        self.assertIn("uses: actions/setup-python@v5", offscreen)
        self.assertIn("python-version: '3.12'", offscreen)
        self.assertIn("INKLING_PYTHON39: /usr/bin/python3", offscreen)

    def test_windows_packager_requires_powershell_7(self) -> None:
        powershell = (ROOT / "scripts" / "bundle-windows.ps1").read_text(encoding="utf-8")
        checker = (ROOT / "scripts" / "check-ci-package.py").read_text(encoding="utf-8")
        self.assertIn("#Requires -Version 7.0", powershell)
        self.assertIn("pwsh -NoProfile -File scripts/bundle-windows.ps1", powershell)
        self.assertNotIn("powershell -NoProfile -File scripts/bundle-windows.ps1", powershell)
        self.assertIn('"pwsh",', checker)
        self.assertNotIn('"powershell.exe",', checker)

    def test_macos_export_suite_reuses_the_single_release_binary(self) -> None:
        package = job_block(self.workflow, "package")
        start = package.index("Verify full CLI export suite")
        end = package.index("Package macOS arm64 app", start)
        step = package[start:end]
        self.assertIn("--exports-only --no-build", step)
        self.assertIn("if: runner.os == 'macOS'", step)
        self.assertNotIn("cargo build", step)
        self.assertNotIn("cargo test", step)

    def test_linux_package_installs_pdf_extraction_tools(self) -> None:
        package = job_block(self.workflow, "package")
        self.assertIn("poppler-utils", package)
        self.assertLess(
            package.index("Install Linux native prerequisites"),
            package.index("cargo test --release --locked"),
        )

    def test_format_and_scoped_clippy_are_a_real_linux_gate(self) -> None:
        package = job_block(self.workflow, "package")
        self.assertIn("if: runner.os == 'Linux'", package)
        self.assertIn("cargo fmt --all --check", package)
        self.assertLess(package.index("cargo fmt --all --check"), package.index("cargo clippy"))
        self.assertLess(package.index("cargo clippy"), package.index("cargo test --release --locked"))
        self.assertEqual(package.count("cargo clippy"), 1)

        start = package.index("cargo clippy")
        end = package.index("\n\n      # Test in the same optimized graph", start)
        command = package[start:end]
        command = re.sub(r"\\\s*\n\s*", " ", command)
        self.assertEqual(
            command.split(),
            [
                "cargo",
                "clippy",
                "--locked",
                "--all-targets",
                "--all-features",
                "--",
                "-D",
                "warnings",
                "-D",
                "clippy::correctness",
                "-D",
                "clippy::suspicious",
                "--force-warn",
                "clippy::style",
                "--force-warn",
                "clippy::complexity",
                "--force-warn",
                "clippy::perf",
            ],
        )
        self.assertNotIn("continue-on-error", package)
        self.assertNotIn("|| true", package)
        self.assertNotIn("set +e", package)
        self.assertNotIn("--cap-lints", package)

    def test_quality_docs_describe_the_scoped_clippy_policy(self) -> None:
        documents = (
            ROOT / "README.md",
            ROOT / "docs" / "full-native-implementation.md",
            ROOT / "docs" / "completion-checklist.md",
            ROOT / "tests" / "qa" / "README.md",
        )
        old_unscoped_gate = (
            "cargo clippy --locked --all-targets --all-features -- -D warnings"
        )
        for path in documents:
            text = path.read_text(encoding="utf-8")
            with self.subTest(path=path.relative_to(ROOT)):
                self.assertNotIn(old_unscoped_gate, text)
                self.assertIn("--force-warn clippy::style", text)
                self.assertIn("-D clippy::correctness", text)
                self.assertIn("-D clippy::suspicious", text)
                self.assertNotIn("--force-warn clippy::single_range_in_vec_init", text)
                self.assertNotIn("-A clippy::all", text)

    def test_non_gui_harness_reuses_quick_perf_mode(self) -> None:
        offscreen = job_block(self.workflow, "debug-offscreen")
        self.assertIn("INKLING_PYTHON39: /usr/bin/python3", offscreen)
        self.assertNotIn("${{ runner.temp }}", offscreen)
        self.assertIn("CARGO_HOME=%s/cargo-home", offscreen)
        self.assertIn("INKLING_QA_CARGO_HOME=%s/cargo-home", offscreen)
        self.assertIn('"$RUNNER_TEMP" "$RUNNER_TEMP" >> "$GITHUB_ENV"', offscreen)
        self.assertIn("python3 -m unittest discover -s tests/qa", offscreen)
        self.assertIn("cargo test --locked --bin inkling", offscreen)
        self.assertIn(
            "python3 scripts/check-full-integration.py --quick --perf",
            offscreen,
        )
        self.assertLess(
            offscreen.index("cargo test --locked --bin inkling"),
            offscreen.index("python3 scripts/check-full-integration.py --quick --perf"),
        )
        crash = "python3 tests/qa/workspace-harness/crash_recovery_verify.py --rounds 3"
        self.assertEqual(offscreen.count(crash), 1)
        self.assertNotIn("--with-app-save-as", offscreen)
        self.assertNotIn("cargo build --release", offscreen)
        self.assertNotIn("cargo test --release", offscreen)
        self.assertNotIn("xvfb-run", offscreen)
        self.assertNotIn("desktop_smoke", offscreen)

    def test_workflow_does_not_add_ignored_or_silent_quality_failures(self) -> None:
        self.assertNotIn("continue-on-error", self.workflow)
        self.assertNotIn("|| true", self.workflow)
        self.assertNotIn("--allow-warnings", self.workflow)
        self.assertIn("permissions:\n  contents: read", self.workflow)


if __name__ == "__main__":
    unittest.main()
