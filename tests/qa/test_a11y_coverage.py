from __future__ import annotations

import contextlib
import io
import os
import re
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

from lib.checker import load_module
from lib.shell import shell_code_for_structure as _shell_code

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "check-a11y-coverage.py"
WORKFLOWS = ROOT / ".github" / "workflows"
APP_SOURCE = ROOT / "src" / "app.rs"
STATUS_BAR_SOURCE = ROOT / "src" / "app" / "status_bar.rs"
FONT_SOURCE = ROOT / "src" / "rendering" / "font.rs"
SKIP_MARKER = "skipped: real AccessKit tree unavailable"


def test_name_loops(workflow: str) -> list[tuple[list[str], str]]:
    """Return ``(names, body)`` for every ``for test_name in`` shell loop.

    The workflows hard-code the required and real-tree test names in shell
    loops. Parsing the loop body keeps the comparison structural instead of
    matching a substring anywhere in the YAML. Shell comments are stripped
    before classification, so a commented ``|| true`` cannot move a required
    loop into the informational bucket.
    """

    lines = workflow.splitlines()
    loops: list[tuple[list[str], str]] = []
    index = 0
    while index < len(lines):
        if _shell_code(lines[index]).strip() != "for test_name in \\":
            index += 1
            continue
        names: list[str] = []
        index += 1
        while index < len(lines):
            line = _shell_code(lines[index]).strip()
            if not line:
                index += 1
                continue
            if line.endswith("; do"):
                names.append(line[: -len("; do")].strip())
                break
            names.append(line.removesuffix("\\").strip())
            index += 1
        body_start = index + 1
        index = body_start
        while index < len(lines) and _shell_code(lines[index]).strip() != "done":
            index += 1
        loops.append(
            (
                names,
                "\n".join(_shell_code(line) for line in lines[body_start:index]),
            )
        )
        index += 1
    return loops


def load_checker():
    return load_module("inkling_a11y_coverage", SCRIPT)


# Pure-Node production-property tests: the blocking gate. They do not need a
# platform accessibility adapter.
REQUIRED_TESTS = (
    "app::status_bar::tests::status_bar_root_role_and_summary_are_shared_with_the_render",
    "app::status_bar::tests::status_values_expose_live_numbers_to_assistive_technology",
    "app::tests::menu_bar_active_descendant_helper_walks_a_synthetic_tree",
    "app::tests::menu_bar_top_level_keyboard_focus_claims_active_descendant",
)

# Adapter-dependent end-to-end tests: informational coverage only.
REAL_TREE_TESTS = (
    "app::tests::status_bar_exposes_a_status_role_and_label_when_an_a11y_tree_is_available",
    "app::tests::status_bar_is_not_a_tab_stop_and_fits_a_narrow_window",
    "app::tests::menu_bar_a11y_active_descendant_is_a_menu_bar_descendant",
)


def transcript(entries, skip_names=()) -> str:
    lines: list[str] = []
    for name, status in entries:
        lines.append("running 1 test")
        if name in skip_names:
            # --nocapture interleaves stderr after the test-name prefix and
            # before the libtest result token.
            lines.append(f"test {name} ... ")
            lines.append(f"     {SKIP_MARKER} on this platform")
            lines.append(status)
        else:
            lines.append(f"test {name} ... {status}")
        lines.append("test result: ok. 1 passed; 0 failed")
    return "\n".join(lines) + "\n"


def coverage_transcript(
    required=("ok", "ok", "ok", "ok"),
    real=("ok", "ok", "ok"),
    skip_real: tuple[int, ...] = (),
) -> str:
    entries = list(zip(REQUIRED_TESTS, required)) + list(zip(REAL_TREE_TESTS, real))
    return transcript(entries, {REAL_TREE_TESTS[index] for index in skip_real})


class A11yCoverageCheckerTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.checker = load_checker()

    def run_checker(self, text: str, *extra_args: str) -> tuple[int, str]:
        with tempfile.TemporaryDirectory() as temporary:
            log = Path(temporary) / "debug-tests.log"
            log.write_text(text, encoding="utf-8")
            output = io.StringIO()
            with (
                contextlib.redirect_stdout(output),
                mock.patch.dict(os.environ, {}, clear=False),
            ):
                os.environ.pop("GITHUB_STEP_SUMMARY", None)
                code = self.checker.main([str(log), *extra_args])
            return code, output.getvalue()

    def run_font_checker(
        self, font_text: str, *extra_args: str
    ) -> tuple[int, str]:
        with tempfile.TemporaryDirectory() as temporary:
            log = Path(temporary) / "debug-tests.log"
            font_log = Path(temporary) / "font-tests.log"
            log.write_text(coverage_transcript(), encoding="utf-8")
            font_log.write_text(font_text, encoding="utf-8")
            output = io.StringIO()
            with (
                contextlib.redirect_stdout(output),
                mock.patch.dict(os.environ, {}, clear=False),
            ):
                os.environ.pop("GITHUB_STEP_SUMMARY", None)
                code = self.checker.main(
                    [str(log), "--font-log", str(font_log), *extra_args]
                )
            return code, output.getvalue()

    def test_zero_real_tree_coverage_is_reported_without_failing(self) -> None:
        code, output = self.run_checker(coverage_transcript(skip_real=(0, 1, 2)))
        self.assertEqual(code, 0)
        self.assertIn("A11Y_TREE_COVERAGE status=OK", output)
        self.assertIn("required=4 passed=4", output)
        self.assertIn("real_tree_exercised=0", output)
        self.assertIn("real_tree_percent=0.0", output)
        self.assertIn("skip_markers=3", output)
        self.assertIn("::warning title=AccessKit real-tree coverage::", output)
        self.assertIn("required pure-Node property tests above are the", output)

    def test_full_real_tree_coverage_reports_three_of_three(self) -> None:
        code, output = self.run_checker(coverage_transcript())
        self.assertEqual(code, 0)
        self.assertIn("real_tree_exercised=3", output)
        self.assertIn("real_tree_percent=100.0", output)
        self.assertNotIn("::warning", output)

    def test_missing_or_failed_required_test_fails_the_gate(self) -> None:
        for required, fragment in (
            (("ok", "ok"), "menu_bar_active_descendant"),
            (("ok", "FAILED", "ok"), "status_values_expose_live_numbers"),
        ):
            with self.subTest(required=required):
                code, output = self.run_checker(
                    coverage_transcript(required=required)
                )
                self.assertEqual(code, 1)
                self.assertIn("A11Y_TREE_COVERAGE status=FAIL", output)
                self.assertIn(fragment, output)

    def test_ignored_required_test_fails_the_gate(self) -> None:
        code, output = self.run_checker(
            coverage_transcript(required=("ok", "ignored", "ok"))
        )
        self.assertEqual(code, 1)
        self.assertIn("A11Y_TREE_COVERAGE status=FAIL", output)

    def test_required_test_reporting_a_skip_fails_the_gate(self) -> None:
        # Libtest reports `ok` when a required test returns early after printing
        # a skip marker, so the result token alone must not satisfy the gate.
        for marker in (
            SKIP_MARKER + " on this platform",
            "skipped: required property unavailable on this host",
        ):
            with self.subTest(marker=marker):
                lines: list[str] = []
                for index, name in enumerate(REQUIRED_TESTS):
                    lines.append("running 1 test")
                    if index == 1:
                        lines.append(f"test {name} ... ")
                        lines.append(f"     {marker}")
                        lines.append("ok")
                    else:
                        lines.append(f"test {name} ... ok")
                    lines.append("test result: ok. 1 passed; 0 failed")
                for name in REAL_TREE_TESTS:
                    lines.append("running 1 test")
                    lines.append(f"test {name} ... ok")
                    lines.append("test result: ok. 1 passed; 0 failed")
                code, output = self.run_checker("\n".join(lines) + "\n")
                self.assertEqual(code, 1)
                self.assertIn("A11Y_TREE_COVERAGE status=FAIL", output)
                self.assertIn(REQUIRED_TESTS[1], output)
                self.assertIn("reported a skip", output)

    def test_real_tree_failure_or_missing_is_informational(self) -> None:
        for real, expected in (
            (("FAILED", "ok", "ok"), "real_tree_exercised=1"),
            (("ok", "ok"), "real_tree_exercised=1"),
        ):
            with self.subTest(real=real):
                code, output = self.run_checker(
                    coverage_transcript(real=real, skip_real=(1,))
                )
                self.assertEqual(code, 0)
                self.assertIn("A11Y_TREE_COVERAGE status=OK", output)
                self.assertIn(expected, output)
                self.assertIn("::warning title=AccessKit real-tree coverage::", output)

    def test_marker_before_test_name_still_attributes_to_that_test(self) -> None:
        text = (
            "running 1 test\n"
            f"     {SKIP_MARKER} on this platform\n"
            f"test {REAL_TREE_TESTS[0]} ... \n"
            "ok\n"
            "test result: ok. 1 passed; 0 failed\n"
            + "".join(
                "running 1 test\n"
                f"test {name} ... ok\n"
                "test result: ok. 1 passed; 0 failed\n"
                for name in (*REQUIRED_TESTS, *REAL_TREE_TESTS[1:])
            )
        )
        code, output = self.run_checker(text)
        self.assertEqual(code, 0)
        self.assertIn("real_tree_exercised=2", output)
        self.assertIn("skipped_real_tree=1", output)

    def test_duplicate_or_unattributed_markers_are_informational(self) -> None:
        # Markers before the first libtest banner cannot belong to any test.
        text = (
            f"     {SKIP_MARKER} on this platform\n" * 3
            + coverage_transcript(skip_real=(0,))
        )
        code, output = self.run_checker(text)
        self.assertEqual(code, 0)
        self.assertIn("A11Y_TREE_COVERAGE status=OK", output)
        self.assertIn("real_tree_exercised=2", output)
        self.assertIn("skip_markers=4", output)
        self.assertIn("3 unattributed", output)
        self.assertIn("::warning title=AccessKit real-tree coverage::", output)

    def test_four_markers_for_one_real_tree_test_stay_informational(self) -> None:
        text = (
            "running 1 test\n"
            f"test {REAL_TREE_TESTS[0]} ... \n"
            + f"     {SKIP_MARKER} on this platform\n" * 4
            + "ok\n"
            "test result: ok. 1 passed; 0 failed\n"
            + "".join(
                "running 1 test\n"
                f"test {name} ... ok\n"
                "test result: ok. 1 passed; 0 failed\n"
                for name in (*REQUIRED_TESTS, *REAL_TREE_TESTS[1:])
            )
        )
        code, output = self.run_checker(text)
        self.assertEqual(code, 0)
        self.assertIn("skip_markers=4", output)
        self.assertIn("::warning", output)

    def font_transcript(
        self,
        *,
        results: dict[str, str] | None = None,
        skip: tuple[str, ...] = (),
        platform: str | None = None,
        prefix: str = "",
    ) -> str:
        """Build a transcript containing every font test expected on a host."""

        results = results or {}
        lines: list[str] = []
        if prefix:
            lines.append(prefix)
        for name in self.checker.expected_font_tests(platform):
            status = results.get(name, "ok")
            lines.append("running 1 test")
            if name in skip:
                lines.append(f"test {name} ... ")
                lines.append(
                    f"     skipping {name.rsplit('::', 1)[-1]}: no CJK face"
                )
                lines.append(status)
            else:
                lines.append(f"test {name} ... {status}")
            lines.append("test result: ok. 1 passed; 0 failed")
        return "\n".join(lines) + "\n"

    def test_font_skips_are_named_without_failing(self) -> None:
        # Use a platform-independent font test (not in FONT_TEST_PLATFORMS):
        # the behavior under test is skip accounting, not macOS-specific
        # candidates, so the fixture must be generated on every host.
        skipped = "rendering::font::tests::discovers_and_measures_local_font"
        for platform in ("macos", "linux", "windows"):
            with self.subTest(platform=platform):
                self.assertIn(
                    skipped, self.checker.expected_font_tests(platform)
                )
                code, output = self.run_font_checker(
                    self.font_transcript(skip=(skipped,), platform=platform),
                    "--font-platform",
                    platform,
                )
                self.assertEqual(code, 0)
                self.assertIn("A11Y_TREE_COVERAGE status=OK", output)
                self.assertIn("FONT_COVERAGE status=SKIPPED", output)
                self.assertIn("skip_markers=1", output)
                self.assertIn("no CJK face", output)
                self.assertIn("::warning title=PDF font coverage::", output)

    def test_font_skip_fixture_is_platform_independent(self) -> None:
        # Guard the fixture above: a test not listed in FONT_TEST_PLATFORMS
        # must be present in expected_font_tests for every platform, so the
        # skip-accounting test cannot fail only because CI runs on Linux.
        skipped = "rendering::font::tests::discovers_and_measures_local_font"
        self.assertNotIn(skipped, self.checker.FONT_TEST_PLATFORMS)
        for platform in ("macos", "linux", "windows"):
            with self.subTest(platform=platform):
                self.assertIn(
                    skipped, self.checker.expected_font_tests(platform)
                )
                transcript = self.font_transcript(
                    skip=(skipped,), platform=platform
                )
                self.assertIn(f"test {skipped} ... ", transcript)
                self.assertIn("skipping discovers_and_measures_local_font", transcript)

        # Simulate the host-default path on Linux/Windows, where the old
        # macOS-only fixture disappeared from the transcript entirely.
        for simulated in ("linux", "windows"):
            with (
                self.subTest(simulated_host=simulated),
                mock.patch.object(
                    self.checker,
                    "current_font_platform",
                    return_value=simulated,
                ),
            ):
                transcript = self.font_transcript(skip=(skipped,))
                self.assertIn(f"test {skipped} ... ", transcript)
                code, output = self.run_font_checker(transcript)
                self.assertEqual(code, 0)
                self.assertIn("FONT_COVERAGE status=SKIPPED", output)
                self.assertIn("skip_markers=1", output)

    def test_font_skip_can_fail_when_a_cjk_face_is_required(self) -> None:
        skipped = "rendering::font::tests::discovers_and_measures_local_font"
        code, output = self.run_font_checker(
            self.font_transcript(skip=(skipped,)), "--fail-on-font-skip"
        )
        self.assertEqual(code, 1)
        self.assertIn("FONT_COVERAGE status=SKIPPED", output)

    def test_font_failed_test_fails_the_gate_even_without_the_flag(self) -> None:
        failed = "rendering::font::tests::discovers_and_measures_local_font"
        code, output = self.run_font_checker(
            self.font_transcript(results={failed: "FAILED"})
        )
        self.assertEqual(code, 1)
        self.assertIn("FONT_COVERAGE status=FAIL", output)
        self.assertIn(f"FAILED font test: {failed}", output)
        self.assertIn("::error title=PDF font coverage::", output)

    def test_font_ignored_test_is_not_counted_as_ran(self) -> None:
        ignored = "rendering::font::tests::discovers_and_measures_local_font"
        transcript = self.font_transcript(results={ignored: "ignored"})
        code, output = self.run_font_checker(transcript)
        self.assertEqual(code, 0)
        self.assertIn("FONT_COVERAGE status=SKIPPED", output)
        self.assertIn("ignored=1", output)
        self.assertIn(f"ignored font test did not run: {ignored}", output)
        expected = len(self.checker.expected_font_tests())
        self.assertIn(f"tests_ran={expected - 1}", output)
        code, output = self.run_font_checker(transcript, "--fail-on-font-skip")
        self.assertEqual(code, 1)

    def test_font_missing_configured_test_is_reported(self) -> None:
        missing = (
            "rendering::font::tests::"
            "choose_best_keeps_the_face_missing_the_fewest_glyphs"
        )
        transcript = "\n".join(
            line
            for line in self.font_transcript().splitlines()
            if missing not in line
        )
        code, output = self.run_font_checker(transcript)
        self.assertEqual(code, 0)
        self.assertIn("FONT_COVERAGE status=SKIPPED", output)
        self.assertIn("missing=1", output)
        self.assertIn(f"configured font test is missing: {missing}", output)
        code, output = self.run_font_checker(transcript, "--fail-on-font-skip")
        self.assertEqual(code, 1)

    def test_font_platform_expectations_skip_platform_only_tests(self) -> None:
        transcript = self.font_transcript(platform="linux")
        code, output = self.run_font_checker(
            transcript, "--font-platform", "linux"
        )
        self.assertEqual(code, 0)
        self.assertIn("FONT_COVERAGE status=OK", output)
        self.assertNotIn("missing=", output)
        expected = len(self.checker.expected_font_tests("linux"))
        self.assertIn(f"tests_ran={expected}", output)

    def test_windows_expectations_exclude_unix_only_font_tests(self) -> None:
        checker = load_checker()
        fontconfig = (
            "rendering::font::tests::"
            "fontconfig_finds_a_font_in_a_configured_nonstandard_directory"
        )
        base = "rendering::font::tests::base_candidates_list_platform_cjk_faces"
        macos_only = (
            "rendering::font::tests::"
            "macos_candidates_are_real_files_or_explicitly_skipped"
        )
        # `fontconfig_finds_a_font_in_a_configured_nonstandard_directory` is
        # gated by #[cfg(unix)], so macOS and Linux must expect it while
        # Windows must not: expecting it there reports a permanent false
        # "configured font test is missing" warning.
        for platform in ("macos", "linux"):
            with self.subTest(platform=platform):
                self.assertIn(fontconfig, checker.expected_font_tests(platform))
        self.assertNotIn(fontconfig, checker.expected_font_tests("windows"))
        self.assertIn(base, checker.expected_font_tests("windows"))
        self.assertNotIn(macos_only, checker.expected_font_tests("windows"))

        transcript = self.font_transcript(platform="windows")
        code, output = self.run_font_checker(
            transcript, "--font-platform", "windows"
        )
        self.assertEqual(code, 0)
        self.assertIn("FONT_COVERAGE status=OK", output)
        self.assertNotIn("missing=", output)

    def test_font_unattributed_marker_is_reported(self) -> None:
        code, output = self.run_font_checker(
            self.font_transcript(
                prefix="skipping some_other_test: environment lacks a font"
            )
        )
        self.assertEqual(code, 0)
        self.assertIn("unattributed=1", output)
        self.assertIn("did not name a known font test", output)

    def test_font_clean_transcript_stays_ok(self) -> None:
        code, output = self.run_font_checker(self.font_transcript())
        self.assertEqual(code, 0)
        self.assertIn("FONT_COVERAGE status=OK", output)
        expected = len(self.checker.expected_font_tests())
        self.assertIn(f"tests_ran={expected}", output)
        self.assertNotIn("::warning title=PDF font coverage::", output)

    def test_font_empty_filter_match_fails(self) -> None:
        # A renamed module or filter that matches nothing must not look like a
        # clean font run, on any host.
        code, output = self.run_font_checker(
            "running 0 tests\n\ntest result: ok. 0 passed; 0 failed\n"
        )
        self.assertEqual(code, 1)
        self.assertIn("FONT_COVERAGE status=NO_TESTS", output)
        self.assertIn("::error title=PDF font coverage::", output)


class A11ySourceAndWorkflowTests(unittest.TestCase):
    def test_source_keeps_required_and_real_tree_tests(self) -> None:
        app = APP_SOURCE.read_text(encoding="utf-8")
        status_bar = STATUS_BAR_SOURCE.read_text(encoding="utf-8")
        for name in REQUIRED_TESTS:
            source = status_bar if name.startswith("app::status_bar::") else app
            with self.subTest(name=name):
                self.assertIn(f"fn {name.rsplit('::', 1)[-1]}(", source)
        for name in REAL_TREE_TESTS:
            with self.subTest(name=name):
                self.assertIn(f"fn {name.rsplit('::', 1)[-1]}(", app)
        self.assertEqual(app.count(SKIP_MARKER), len(REAL_TREE_TESTS))

    def test_checker_constants_match_the_test_lists(self) -> None:
        checker = load_checker()
        self.assertEqual(tuple(checker.REQUIRED_TESTS), REQUIRED_TESTS)
        self.assertEqual(tuple(checker.REAL_TREE_TESTS), REAL_TREE_TESTS)

    def test_workflow_test_name_loops_match_the_checker(self) -> None:
        # The required set is hard-coded in three places: the checker, this QA
        # module, and the workflow shell loops. Comparing the workflow loops
        # structurally means a checker/test list that silently shrinks (while
        # the workflow still asks for the old tests) fails here, and a commented
        # or disabled workflow entry cannot keep the gate green.
        checker = load_checker()
        required = tuple(checker.REQUIRED_TESTS)
        real_tree = tuple(checker.REAL_TREE_TESTS)
        required_loops = 0
        real_tree_loops = 0
        for path in sorted((*WORKFLOWS.glob("*.yml"), *WORKFLOWS.glob("*.yaml"))):
            workflow = path.read_text(encoding="utf-8")
            loops = test_name_loops(workflow)
            if loops:
                self.assertTrue(
                    path.name.startswith(("native-build", "native-release")),
                    f"unexpected workflow with test-name loops: {path.name}",
                )
            for names, body in loops:
                with self.subTest(workflow=path.name, names=names):
                    if "|| true" in body:
                        self.assertEqual(
                            tuple(names),
                            real_tree,
                            f"{path.name}: informational loop diverged from "
                            "the real-tree test list",
                        )
                        real_tree_loops += 1
                    elif "|| status=$?" in body:
                        self.assertEqual(
                            tuple(names),
                            required,
                            f"{path.name}: required loop diverged from the "
                            "checker's REQUIRED_TESTS",
                        )
                        required_loops += 1
        self.assertGreaterEqual(
            required_loops, 2, "expected required a11y loops in both workflows"
        )
        self.assertGreaterEqual(
            real_tree_loops, 2, "expected real-tree loops in both workflows"
        )

    def test_workflow_loop_parser_strips_comments_before_classifying(self) -> None:
        # A commented `|| true` in a required loop must not reclassify it as an
        # informational loop, and a commented test name must not enter the
        # loop's name list.
        workflow = (
            "          for test_name in \\\n"
            "            app::real::one \\\n"
            "            # app::commented \\\n"
            "            app::real::two; do\n"
            "            # || true\n"
            "            cargo test --bin inkling -- --exact \"$test_name\" || status=$?\n"
            "          done\n"
        )
        loops = test_name_loops(workflow)
        self.assertEqual(len(loops), 1)
        names, body = loops[0]
        self.assertEqual(names, ["app::real::one", "app::real::two"])
        self.assertIn("|| status=$?", body)
        self.assertNotIn("|| true", body)

        # The same trap in reverse: a commented `|| status=$?` must not turn an
        # informational loop into a required one.
        workflow = (
            "          for test_name in \\\n"
            "            app::real::one \\\n"
            "            app::real::two; do\n"
            "            # || status=$?\n"
            "            cargo test --bin inkling -- --exact \"$test_name\" || true\n"
            "          done\n"
        )
        names, body = test_name_loops(workflow)[0]
        self.assertEqual(names, ["app::real::one", "app::real::two"])
        self.assertIn("|| true", body)
        self.assertNotIn("|| status=$?", body)

    def test_font_skip_lists_match_the_source(self) -> None:
        checker = load_checker()
        source = FONT_SOURCE.read_text(encoding="utf-8")
        emitted = set(re.findall(r'"skipping ([A-Za-z0-9_]+):', source))
        configured = {
            qualified.rsplit("::", 1)[-1] for qualified in checker.FONT_TESTS
        }
        # FONT_TESTS is the complete font-test manifest, so it is a superset
        # of the tests that emit skip markers; every emitted marker must still
        # name a configured test.
        self.assertTrue(
            emitted <= configured,
            "font.rs skip markers and check-a11y-coverage.py drifted apart: "
            f"{sorted(emitted - configured)}",
        )
        for qualified in checker.FONT_TESTS:
            name = qualified.rsplit("::", 1)[-1]
            with self.subTest(test=name):
                self.assertRegex(
                    source,
                    rf"fn {re.escape(name)}\(",
                    f"{name} is listed by the font coverage checker but absent "
                    "from src/rendering/font.rs",
                )

    def test_font_manifest_covers_every_test_in_the_source(self) -> None:
        # Guard against drift in either direction: every `#[test]` in
        # font.rs must be in FONT_TESTS, and every configured test must still
        # exist. Platform cfg gating is described by FONT_TEST_PLATFORMS; this
        # check only aligns the name set, not Rust cfg evaluation.
        checker = load_checker()
        source = FONT_SOURCE.read_text(encoding="utf-8")
        source_tests = set(
            re.findall(
                r"(?m)^\s*#\[test\]\s*(?:#\[[^\]]*\]\s*)*"
                r"fn\s+([A-Za-z0-9_]+)\s*\(",
                source,
            )
        )
        self.assertTrue(source_tests, "no #[test] functions found in font.rs")
        qualified = {
            f"rendering::font::tests::{name}" for name in source_tests
        }
        configured = set(checker.FONT_TESTS)
        self.assertEqual(
            qualified - configured,
            set(),
            "font.rs tests missing from check-a11y-coverage.py FONT_TESTS",
        )
        self.assertEqual(
            configured - qualified,
            set(),
            "FONT_TESTS lists font tests that no longer exist in font.rs",
        )


if __name__ == "__main__":
    unittest.main()
