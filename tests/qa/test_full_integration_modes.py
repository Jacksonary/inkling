from __future__ import annotations

import contextlib
import io
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

from lib.checker import load_module
from lib.fixtures import compiled_profile_marker

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "check-full-integration.py"


def load_qa_module():
    return load_module("inkling_qa_integration_modes", SCRIPT)


PERF_PROBES = (
    "rich_small_native",
    "rich_dense_mixed_100KiB",
    "rich_prose_80KiB",
    "rich_native_1MiB",
    "rich_native_5MiB",
    "source_10MiB",
)
PERF_SURFACES = {
    "rich_small_native": "native",
    "rich_dense_mixed_100KiB": "native",
    "rich_prose_80KiB": "native",
    "rich_native_1MiB": "native",
    "rich_native_5MiB": "native",
    "source_10MiB": "source",
}
PERF_BYTES = {
    "rich_small_native": 1000,
    "rich_dense_mixed_100KiB": 100_000,
    "rich_prose_80KiB": 80_500,
    "rich_native_1MiB": 1_048_832,
    "rich_native_5MiB": 5_243_040,
    "source_10MiB": 10_487_040,
}
PERF_BUDGETS = {
    "rich_small_native": 33.0,
    "rich_dense_mixed_100KiB": 33.0,
    "rich_prose_80KiB": 33.0,
    "rich_native_1MiB": 50.0,
    "rich_native_5MiB": 50.0,
    "source_10MiB": 80.0,
}


def perf_line(probe: str, **overrides: str | None) -> str:
    """Build a complete reporter line for schema-focused Python tests."""
    values = {
        "surface": PERF_SURFACES[probe],
        "load_mode_ms" if probe.startswith("rich_") else "load_ms": "100.0",
        "open_p50_ms": "90.0",
        "open_p95_ms": "100.0",
        "open_max_ms": "110.0",
        "open_samples": "3",
        "open_kind": "warm_reopen",
        "edit_p50_ms": "2.0",
        "edit_p95_ms": "3.0",
        "edit_max_ms": "4.0",
        "edit_samples": "48",
        "bytes": str(PERF_BYTES[probe]),
        "budget_ms": f"{PERF_BUDGETS[probe]:.1f}",
        "workload": "representative_markdown",
        "fidelity": "exact",
        "rss_kib": "12345",
        "rss_scope": "process",
        "rss_source": "procfs",
        "platform": "linux",
    }
    if probe == "rich_native_5MiB":
        values.update(
            {
                "first_heading_demotion_ms": "40.0",
                "first_key_ms": "40.0",
                "first_key_budget_ms": "50.0",
                "edit_kind": "normal_after_demotion",
                "edit_target_p50_ms": "10.0",
                "edit_target_p95_ms": "50.0",
                "heading_demotion_first_ms": "20.0",
                "heading_demotion_p50_ms": "21.0",
                "heading_demotion_p95_ms": "22.0",
                "heading_demotion_max_ms": "23.0",
                "heading_demotion_samples": "8",
                "heading_demotion_kind": "rotated_isolated_atx",
                "heading_reset_excluded": "true",
                "structural_edit_p50_ms": "2.0",
                "structural_edit_p95_ms": "3.0",
                "structural_edit_max_ms": "4.0",
                "structural_edit_samples": "48",
                "structural_edit_distribution": "warm",
                "structural_edit_p50_budget_ms": "30.0",
                "structural_edit_p95_budget_ms": "75.0",
                "structural_edit_max_budget_ms": "120.0",
                "structural_edit_bytes": "1",
                "structural_edit_kind": "paragraph_newline",
                "structural_edit_path": "paragraph_leading_blank_local_rebase",
                "structural_edit_fidelity": "exact",
                "structural_ui_parser_runs": "0",
                "structural_ui_overlapping_parser_runs": "0",
                "structural_background_parser_runs": "1",
                "structural_semantic_parser_runs": "1",
                "structural_semantic_overlapping_parser_runs": "0",
                "structural_semantic_build_sync": "true",
                "structural_parser_runs_before": "1",
                "structural_parser_runs_after": "1",
                "structural_local_rebases": "49/49",
                "structural_root_preserved": "true",
                "structural_cold_successes": "49",
                "structural_warm_successes": "49",
                "structural_cold_parser_runs": "0",
                "structural_warm_parser_runs": "0",
                "structural_cold_overlapping_parser_runs": "0",
                "structural_warm_overlapping_parser_runs": "0",
                "structural_cold_layout_rebases": "49/49",
                "structural_warm_layout_rebases": "49/49",
                "structural_cold_isolated": "true",
                "structural_cold_first_ms": "5.0",
                "structural_cold_p50_ms": "2.0",
                "structural_cold_p95_ms": "3.0",
                "structural_cold_max_ms": "4.0",
                "structural_cold_samples": "48",
                "structural_warm_first_ms": "5.0",
                "structural_warm_p50_ms": "2.0",
                "structural_warm_p95_ms": "3.0",
                "structural_warm_max_ms": "4.0",
                "structural_warm_samples": "48",
                "structural_p95_ne_max": "true",
                "structural_cold_p95_ne_max": "true",
                "structural_warm_p95_ne_max": "true",
            }
        )
    for key, value in overrides.items():
        if value is None:
            values.pop(key, None)
        else:
            values[key] = value
    return "PERF " + probe + " " + " ".join(f"{key}={value}" for key, value in values.items())


def all_perf_lines(**five_mib_overrides: str | None) -> list[str]:
    return [
        perf_line(
            probe,
            **(five_mib_overrides if probe == "rich_native_5MiB" else {}),
        )
        for probe in PERF_PROBES
    ]


class OffscreenEvidenceTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.qa = load_qa_module()

    @staticmethod
    def output() -> str:
        tests = "\n".join(
            f"test {name} ... ok" for name in OffscreenEvidenceTests.qa.OFFSCREEN_REQUIRED_TESTS
        )
        return (
            tests
            + "\nNATIVE_TABLE rows=121 bytes=2400 load_mode_ms=1.0 click_nav_undo_ms=2.0 "
            "surface=native fidelity=exact\n"
            + "NATIVE_TABLE_LARGE rows=50001 bytes=5500000 load_mode_ms=12.0 "
            "scroll_ms=20.0 edit_ms=3.0 undo_ms=1.0 painted_rows=bounded "
            "surface=native fidelity=exact\n"
        )

    def test_accepts_named_tests_and_visible_large_table_evidence(self) -> None:
        self.assertEqual(self.qa.offscreen_acceptance_problem(self.output()), "")

    def test_required_test_names_exist_in_the_harness_sources(self) -> None:
        sources = "\n".join(
            path.read_text(encoding="utf-8")
            for path in sorted((ROOT / "tests" / "qa" / "editor-harness" / "tests").glob("*.rs"))
        )
        for name in self.qa.OFFSCREEN_REQUIRED_TESTS:
            with self.subTest(name=name):
                self.assertIn(f"fn {name}(", sources)
        for probe in self.qa.PERF_EXPECTATIONS:
            with self.subTest(probe=probe):
                self.assertIn(f"PERF {probe} ", sources)

    def test_accepts_cargo_color_output(self) -> None:
        colored = self.output().replace("test ", "\x1b[32mtest \x1b[0m").replace(
            "NATIVE_TABLE", "\x1b[36mNATIVE_TABLE"
        )
        self.assertEqual(self.qa.offscreen_acceptance_problem(colored), "")

    def test_rejects_missing_named_test_and_unbounded_large_table(self) -> None:
        first = self.qa.OFFSCREEN_REQUIRED_TESTS[0]
        broken = self.output().replace(f"test {first} ... ok\n", "")
        broken = broken.replace("painted_rows=bounded", "painted_rows=all")
        problem = self.qa.offscreen_acceptance_problem(broken)
        self.assertIn(first, problem)
        self.assertIn("viewport-bounded", problem)

    def test_source_10_mib_is_a_named_performance_target(self) -> None:
        problem = self.qa.perf_problem(
            self.qa.parse_perf_metrics(all_perf_lines())
        )
        self.assertEqual(problem, "")
        gap = self.qa.performance_gaps(
            [perf_line("source_10MiB", edit_p95_ms="81")]
        )
        self.assertEqual(len(gap), 1)

    def test_source_10_mib_rejects_legacy_budgetless_evidence(self) -> None:
        metrics = all_perf_lines()
        metrics[-1] = perf_line("source_10MiB", budget_ms=None)
        problem = self.qa.perf_problem(self.qa.parse_perf_metrics(metrics))
        self.assertIn("source_10MiB has incomplete p95 or budget metrics", problem)
        gap = self.qa.performance_gaps(
            [perf_line("source_10MiB", edit_p95_ms="81", budget_ms=None)]
        )
        self.assertEqual(len(gap), 1)

    def test_source_probe_emits_its_edit_budget_and_maxima(self) -> None:
        text = (
            ROOT / "tests" / "qa" / "editor-harness" / "tests" / "rich_perf.rs"
        ).read_text(encoding="utf-8")
        source_line = next(
            line for line in text.splitlines() if '"PERF source_10MiB ' in line
        )
        self.assertIn("budget_ms={:.1}", source_line)
        self.assertIn("open_max_ms={:.1}", source_line)
        self.assertIn("edit_max_ms={:.2}", source_line)

    def test_rich_budget_and_source_threshold_remain_strict(self) -> None:
        rich = self.qa.parse_perf_metrics(
            all_perf_lines()
        )
        rich["rich_small_native"].pop("edit_p95_ms")
        self.assertIn(
            "rich_small_native has incomplete p95 or budget metrics",
            self.qa.perf_problem(rich),
        )
        source = self.qa.parse_perf_metrics(
            all_perf_lines()
        )
        source["source_10MiB"]["budget_ms"] = "33.0"
        self.assertIn(
            "source_10MiB reported budget_ms=33, expected 80",
            self.qa.perf_problem(source),
        )

    def test_five_mib_probe_reports_split_classes_and_maxima(self) -> None:
        text = (
            ROOT / "tests" / "qa" / "editor-harness" / "tests" / "rich_perf.rs"
        ).read_text(encoding="utf-8")
        five_mib = next(
            line for line in text.splitlines() if '"PERF rich_native_5MiB ' in line
        )
        for token in (
            "first_heading_demotion_ms={:.2}",
            "first_key_ms={:.2}",
            "first_key_budget_ms={:.1}",
            "edit_max_ms={:.2}",
            "heading_demotion_max_ms={:.2}",
            "structural_edit_p50_ms={:.2}",
            "structural_edit_p95_ms={:.2}",
            "structural_edit_max_ms={:.2}",
            "structural_edit_samples={}",
            "structural_edit_kind=paragraph_newline",
            "structural_edit_path=paragraph_leading_blank_local_rebase",
            "structural_edit_p95_ms={:.2}",
            "structural_edit_samples={}",
            "structural_edit_distribution=warm",
            "structural_ui_parser_runs={}",
            "structural_ui_overlapping_parser_runs={}",
            "structural_background_parser_runs={}",
            "structural_semantic_parser_runs={}",
            "structural_semantic_overlapping_parser_runs={}",
            "structural_semantic_build_sync=true",
            "structural_cold_p95_ms={:.2}",
            "structural_warm_p95_ms={:.2}",
        ):
            with self.subTest(token=token):
                self.assertIn(token, five_mib)
        for token in (
            "first_heading_parser_runs_before={}",
            "first_heading_parser_runs_after={}",
            "rotated_heading_local_rebases={}/{}",
            "structural_parser_runs_before={}",
            "structural_parser_runs_after={}",
            "structural_local_rebases={}/{}",
            "structural_root_preserved={}",
            "structural_cold_successes={}",
            "structural_warm_successes={}",
            "structural_cold_parser_runs={}",
            "structural_warm_parser_runs={}",
            "structural_cold_overlapping_parser_runs={}",
            "structural_warm_overlapping_parser_runs={}",
            "structural_cold_layout_rebases={}/{}",
            "structural_warm_layout_rebases={}/{}",
        ):
            with self.subTest(token=token):
                self.assertIn(token, text)
        self.assertIn("const NORMAL_EDIT_SAMPLES: usize = 48;", text)
        self.assertIn("const STRUCTURAL_EDIT_SAMPLES: usize = 48;", text)
        self.assertIn("measure_typing(cx, &view, surface, NORMAL_EDIT_SAMPLES)", text)
        self.assertIn("rotated_heading_starts(&original, REPEATED_HEADING_DEMOTIONS)", text)
        self.assertIn("fn assert_heading_local_rebase(", text)
        self.assertIn("after.parser_runs, before.parser_runs", text)
        self.assertIn("after.overlapping_parser_runs, before.overlapping_parser_runs", text)
        self.assertIn("cold_successes += 1", text)
        self.assertIn("warm_successes += 1", text)
        self.assertIn("cold_layout_rebases += usize::from(layout_delta == 1)", text)
        self.assertIn("warm_layout_rebases += usize::from(layout_delta == 1)", text)
        self.assertIn("harness_layout_incremental_rebases()", text)
        self.assertIn("synchronously from the harness", text)
        self.assertIn("after.committed_root_id, before.committed_root_id", text)
        self.assertIn("fn commonmark_blank_line(line: &str, lf_terminated: bool)", text)
        self.assertNotIn("lines[index - 1].trim().is_empty()", text)
        self.assertIn("harness_index_matches_fresh_parse()", text)
        self.assertIn("structural edit+draw p95 exceeded the 75 ms", text)
        self.assertIn("structural edit+draw max exceeded the 120 ms", text)
        self.assertNotIn("structural p95 must differ from max", text)
        self.assertIn("rss_fields()", text)
        self.assertIn("rss_source={source} platform={}", text)

    def test_five_mib_has_a_hard_regression_ceiling_not_only_a_gap(self) -> None:
        # The product target is 50 ms and normally becomes a GAP. A gross
        # regression must fail, so the ceiling must be enforced in both the
        # Python runner and the Rust harness.
        steady = self.qa.perf_problem(
            self.qa.parse_perf_metrics(
                all_perf_lines(edit_p50_ms="2", edit_p95_ms="301", edit_max_ms="302")
            )
        )
        self.assertIn("300 ms regression ceiling", steady)

        first = self.qa.perf_problem(
            self.qa.parse_perf_metrics(
                all_perf_lines(
                    first_key_ms="501",
                    first_heading_demotion_ms="501",
                )
            )
        )
        self.assertIn("500 ms regression ceiling", first)

        at_ceiling = self.qa.perf_problem(
            self.qa.parse_perf_metrics(
                all_perf_lines(
                    edit_p50_ms="2",
                    edit_p95_ms="300",
                    edit_max_ms="301",
                    first_key_ms="500",
                    first_heading_demotion_ms="500",
                )
            )
        )
        self.assertEqual(at_ceiling, "")

        source = (
            ROOT / "tests" / "qa" / "editor-harness" / "tests" / "rich_perf.rs"
        ).read_text(encoding="utf-8")
        self.assertIn("RICH_5M_FIRST_KEY_CEILING_MS: f64 = 500.0", source)
        self.assertIn("RICH_5M_EDIT_P95_CEILING_MS: f64 = 300.0", source)
        # The Python runner accepts a value exactly at the ceiling; the Rust
        # harness must use an inclusive comparison for the same boundary.
        self.assertIn("first_demotion <= Duration::from_millis", source)
        self.assertIn("edit.p95 <= Duration::from_millis", source)
        self.assertIn("first key exceeded", source)
        self.assertIn("steady-state edit p95 exceeded", source)

    def test_accepts_real_show_output_and_interleaved_nocapture_status(self) -> None:
        first = self.qa.OFFSCREEN_REQUIRED_TESTS[0]
        names = self.qa.OFFSCREEN_REQUIRED_TESTS
        markers = (
            "NATIVE_TABLE rows=121 bytes=2400 surface=native fidelity=exact\n"
            "NATIVE_TABLE_LARGE rows=50001 bytes=5500000 scroll_ms=20.0 "
            "edit_ms=3.0 undo_ms=1.0 painted_rows=bounded surface=native fidelity=exact"
        )
        show_output = (
            f"running {len(names)} tests\n"
            + "\n".join(f"test {name} ... ok" for name in names)
            + "\n\nsuccesses:\n"
            f"---- {first} stdout ----\n"
            f"PERF {first} bytes=1 edit_p95_ms=1.0\n"
            + markers
        )
        nocapture = (
            f"running {len(names)} tests\n"
            + "\n".join(
                f"test {name} ... PERF {name} bytes=1 edit_p95_ms=1.0\nok"
                for name in names
            )
            + "\n"
            + markers
        )
        self.assertEqual(self.qa.offscreen_acceptance_problem(show_output), "")
        self.assertEqual(self.qa.offscreen_acceptance_problem(nocapture), "")

    def test_prefix_output_alone_does_not_count_as_a_pass(self) -> None:
        first = self.qa.OFFSCREEN_REQUIRED_TESTS[0]
        output = f"test {first} ... PERF {first} bytes=1 edit_p95_ms=1.0\n"
        problem = self.qa.offscreen_acceptance_problem(output)
        self.assertIn(first, problem)


class PerformanceMarkerSchemaTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.qa = load_qa_module()

    def problem(self, **overrides: str | None) -> str:
        return self.qa.perf_problem(
            self.qa.parse_perf_metrics(all_perf_lines(**overrides))
        )

    def test_complete_schema_accepts_maxima_first_key_and_positive_rss(self) -> None:
        self.assertEqual(self.problem(), "")

    def test_schema_rejects_missing_maxima_short_steady_samples_and_bad_order(self) -> None:
        self.assertIn(
            "did not report edit_max_ms",
            self.problem(edit_max_ms=None),
        )
        self.assertIn(
            "steady samples; expected at least 40",
            self.problem(edit_samples="39"),
        )
        self.assertIn(
            "open p50/p95/max out of order",
            self.problem(open_p50_ms="120.0"),
        )
        self.assertIn(
            "non-positive open_samples='0'",
            self.problem(open_samples="0"),
        )
        self.assertIn(
            "non-integer edit_samples='40.5'",
            self.problem(edit_samples="40.5"),
        )

    def test_schema_rejects_nonfinite_timing_fields(self) -> None:
        for field in ("edit_max_ms", "open_p95_ms", "heading_demotion_max_ms"):
            with self.subTest(field=field):
                self.assertIn(
                    f"non-finite {field}",
                    self.problem(**{field: "nan"}),
                )
        self.assertIn(
            "non-finite edit_p95_ms",
            self.problem(edit_p95_ms="inf"),
        )

    def test_schema_requires_finite_first_key_budget_and_consistency(self) -> None:
        self.assertIn(
            "first_key_budget_ms=60, expected 50",
            self.problem(first_key_budget_ms="60.0"),
        )
        self.assertIn(
            "first_key_ms=45 does not match first_heading_demotion_ms=40",
            self.problem(first_key_ms="45.0"),
        )
        self.assertIn(
            "non-finite first_key_ms",
            self.problem(first_key_ms="NaN"),
        )

    def test_schema_requires_structural_local_hard_gates(self) -> None:
        self.assertIn(
            "structural_edit_path='paragraph_only', "
            "expected 'paragraph_leading_blank_local_rebase'",
            self.problem(structural_edit_path="paragraph_only"),
        )
        self.assertIn(
            "did not report structural_edit_p50_ms",
            self.problem(structural_edit_p50_ms=None),
        )
        self.assertEqual(
            self.problem(
                structural_edit_p95_ms="4.0",
                structural_edit_max_ms="4.0",
            ),
            "",
            "equal p95/max is diagnostic when the explicit max gate passes",
        )
        self.assertIn(
            "structural edit+draw max=121 ms exceeds 120 ms",
            self.problem(structural_edit_max_ms="121.0"),
        )
        self.assertIn(
            "structural_cold edit+draw max=121 ms exceeds 120 ms",
            self.problem(structural_cold_max_ms="121.0"),
        )
        self.assertIn(
            "reported 47 structural edits; expected exactly 48",
            self.problem(structural_edit_samples="47"),
        )
        self.assertIn(
            "structural_warm_samples=39; expected exactly 48",
            self.problem(structural_warm_samples="39"),
        )
        self.assertIn(
            "structural_root_preserved='false'; expected 'true'",
            self.problem(structural_root_preserved="false"),
        )
        self.assertIn(
            "ran the parser during a structural local rebase (1 -> 2)",
            self.problem(structural_parser_runs_after="2"),
        )
        self.assertIn(
            "structural UI parser runs=1; expected 0",
            self.problem(structural_ui_parser_runs="1"),
        )
        self.assertIn(
            "structural background parser runs=2; expected at most 1",
            self.problem(structural_background_parser_runs="2"),
        )
        self.assertEqual(
            self.problem(structural_cold_layout_rebases="20/49"),
            "",
            "partial NativeLayout hits remain reportable evidence",
        )
        self.assertIn(
            "structural parser deltas cold/warm=1/0; expected 0/0",
            self.problem(structural_cold_parser_runs="1"),
        )
        self.assertIn(
            "structural cold layout rebase denominator=40; expected 49 successful samples",
            self.problem(structural_cold_layout_rebases="40/40"),
        )
        self.assertIn(
            "semantic parser runs=0 do not match background counter=1",
            self.problem(structural_semantic_parser_runs="0"),
        )

    def test_structural_boundaries_are_inclusive_in_both_layers(self) -> None:
        # Exact-ceiling values must pass; one tenth over must fail. These are
        # the values the Rust harness asserts with `<=` in rich_perf.rs, so a
        # `<` regression there would make Rust fail where Python passes.
        self.assertEqual(
            self.problem(
                structural_edit_p50_ms="30.0",
                structural_edit_p95_ms="30.0",
                structural_edit_max_ms="30.0",
            ),
            "",
            "structural p50 at 30 ms must be accepted",
        )
        self.assertEqual(
            self.problem(
                structural_edit_p50_ms="2.0",
                structural_edit_p95_ms="75.0",
                structural_edit_max_ms="75.0",
            ),
            "",
            "structural p95 at 75 ms must be accepted",
        )
        self.assertEqual(
            self.problem(
                structural_edit_p50_ms="2.0",
                structural_edit_p95_ms="3.0",
                structural_edit_max_ms="120.0",
            ),
            "",
            "structural max at 120 ms must be accepted",
        )
        for overrides, expected in (
            (
                {"structural_edit_p50_ms": "30.1", "structural_edit_p95_ms": "30.1",
                 "structural_edit_max_ms": "30.1"},
                "structural edit+draw p50=30.1 ms exceeds 30 ms",
            ),
            (
                {"structural_edit_p50_ms": "2.0", "structural_edit_p95_ms": "75.1",
                 "structural_edit_max_ms": "75.1"},
                "structural edit+draw p95=75.1 ms exceeds 75 ms",
            ),
            (
                {"structural_edit_p50_ms": "2.0", "structural_edit_p95_ms": "3.0",
                 "structural_edit_max_ms": "120.1"},
                "structural edit+draw max=120.1 ms exceeds 120 ms",
            ),
        ):
            with self.subTest(overrides=overrides):
                self.assertIn(expected, self.problem(**overrides))
        # Cold and warm groups share the same boundary contract.
        self.assertEqual(
            self.problem(
                structural_cold_p50_ms="30.0",
                structural_cold_p95_ms="75.0",
                structural_cold_max_ms="120.0",
                structural_warm_p50_ms="30.0",
                structural_warm_p95_ms="75.0",
                structural_warm_max_ms="120.0",
            ),
            "",
        )
        self.assertIn(
            "structural_warm edit+draw max=120.1 ms exceeds 120 ms",
            self.problem(structural_warm_max_ms="120.1"),
        )

        # The Rust harness must keep inclusive comparisons next to the same
        # 30/75/120 ms ceilings.
        source = (
            ROOT / "tests" / "qa" / "editor-harness" / "tests" / "rich_perf.rs"
        ).read_text(encoding="utf-8")
        self.assertIn(
            "summary.max <= Duration::from_millis(120)", source
        )
        self.assertIn(
            "summary.p50 <= Duration::from_millis(30)", source
        )
        self.assertIn(
            "summary.p95 <= Duration::from_millis(75)", source
        )

    def test_rss_is_positive_when_available_and_honest_when_unavailable(self) -> None:
        self.assertEqual(self.problem(), "")
        self.assertIn(
            "non-positive process RSS=0",
            self.problem(rss_kib="0"),
        )
        self.assertIn(
            "procfs RSS on platform='macos'",
            self.problem(platform="macos", rss_source="procfs"),
        )
        self.assertEqual(
            self.problem(platform="macos", rss_source="ps", rss_kib="4096"),
            "",
        )
        self.assertEqual(
            self.problem(
                platform="linux",
                rss_source="unavailable",
                rss_kib="unavailable",
            ),
            "",
        )
        self.assertEqual(
            self.problem(
                platform="windows",
                rss_source="unavailable",
                rss_kib="unavailable",
            ),
            "",
        )
        self.assertNotEqual(
            self.problem(
                platform="windows",
                rss_source="procfs",
                rss_kib="4096",
            ),
            "",
        )

    def test_first_key_and_steady_targets_produce_separate_gaps(self) -> None:
        first_only = self.qa.performance_gaps(
            [
                perf_line(
                    "rich_native_5MiB",
                    first_heading_demotion_ms="60.0",
                    first_key_ms="60.0",
                )
            ]
        )
        self.assertEqual(len(first_only), 1)
        self.assertEqual(first_only[0].status, "GAP")
        self.assertEqual(first_only[0].name, "5 MiB Native Rich 首键性能")
        self.assertIn("first_key=60.00 ms", first_only[0].detail)

        steady_only = self.qa.performance_gaps(
            [perf_line("rich_native_5MiB", edit_p95_ms="60.0")]
        )
        self.assertEqual(len(steady_only), 1)
        self.assertEqual(steady_only[0].name, "5 MiB Native Rich 普通键入性能")
        self.assertIn("max=4.0 ms", steady_only[0].detail)

        both = self.qa.performance_gaps(
            [
                perf_line(
                    "rich_native_5MiB",
                    first_heading_demotion_ms="60.0",
                    first_key_ms="60.0",
                    edit_p95_ms="60.0",
                )
            ]
        )
        self.assertEqual(len(both), 2)

    def test_structural_edit_is_a_hard_fail_not_a_parity_gap(self) -> None:
        line = perf_line(
            "rich_native_5MiB",
            structural_edit_p95_ms="5000.0",
            structural_edit_max_ms="6000.0",
        )
        self.assertEqual(self.qa.performance_gaps([line]), [])
        self.assertIn(
            "structural edit+draw p95=5000 ms exceeds 75 ms",
            self.problem(structural_edit_p95_ms="5000.0", structural_edit_max_ms="6000.0"),
        )


class CompiledProfileAndExportsOnlyTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.qa = load_qa_module()

    @staticmethod
    def marker(profile: str = "release", opt_level: str = "3", debug: str = "false") -> bytes:
        return compiled_profile_marker(profile, opt_level, debug)

    def test_compiled_profile_check_accepts_release_and_rejects_debug_or_missing(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            binary = Path(temporary) / "inkling"
            for profile, opt_level, expected_status in (
                ("release", "3", "PASS"),
                ("debug", "0", "FAIL"),
            ):
                with self.subTest(profile=profile):
                    binary.write_bytes(self.marker(profile, opt_level))
                    with mock.patch.object(self.qa, "BINARY", binary):
                        result = self.qa.compiled_profile_check()
                    self.assertEqual(result.status, expected_status)
            binary.write_bytes(b"unstamped Debug binary")
            with mock.patch.object(self.qa, "BINARY", binary):
                result = self.qa.compiled_profile_check()
            self.assertEqual(result.status, "FAIL")
            self.assertIn("no compiled profile marker", result.detail)

    def test_exports_only_reuses_the_existing_binary_and_skips_other_probes(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            work = Path(temporary) / "qa-work"
            work.mkdir()
            build_result = self.qa.Result("PASS", "P0", "release binary")
            profile_result = self.qa.Result("PASS", "P0", "compiled release profile")
            with (
                contextlib.redirect_stdout(io.StringIO()),
                mock.patch.object(self.qa.tempfile, "mkdtemp", return_value=str(work)),
                mock.patch.object(self.qa, "build_release", return_value=(build_result, True)) as build,
                mock.patch.object(self.qa, "compiled_profile_check", return_value=profile_result),
                mock.patch.object(self.qa, "binary_freshness", return_value=build_result),
                mock.patch.object(self.qa, "static_checks", return_value=[]),
                mock.patch.object(self.qa, "fixture_checks") as fixture,
                mock.patch.object(self.qa, "table_checks") as table,
                mock.patch.object(self.qa, "syntax_checks") as syntax,
                mock.patch.object(self.qa, "workspace_checks") as workspace,
                mock.patch.object(self.qa, "cli_export_checks", return_value=[]) as exports,
                mock.patch.object(self.qa, "mermaid_cli_checks", return_value=[]) as mermaid,
                mock.patch.object(self.qa, "editor_perf_checks") as perf,
                mock.patch.object(self.qa, "smoke_check") as smoke,
                mock.patch.object(self.qa, "parity_audit") as parity,
                mock.patch.object(self.qa, "write_findings") as findings,
                mock.patch.object(sys, "argv", [str(SCRIPT), "--exports-only", "--no-build"]),
            ):
                self.assertEqual(self.qa.main(), 0)

            build.assert_called_once()
            self.assertTrue(build.call_args.args[0].no_build)
            exports.assert_called_once()
            mermaid.assert_called_once()
            fixture.assert_not_called()
            table.assert_not_called()
            syntax.assert_not_called()
            workspace.assert_not_called()
            perf.assert_not_called()
            smoke.assert_not_called()
            parity.assert_not_called()
            findings.assert_not_called()

    def test_exports_only_stops_when_profile_check_fails(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            work = Path(temporary) / "qa-work"
            work.mkdir()
            build_result = self.qa.Result("PASS", "P0", "release binary")
            profile_result = self.qa.Result(
                "FAIL", "P0", "compiled release profile", "profile=debug"
            )
            with (
                contextlib.redirect_stdout(io.StringIO()),
                mock.patch.object(self.qa.tempfile, "mkdtemp", return_value=str(work)),
                mock.patch.object(self.qa, "build_release", return_value=(build_result, True)),
                mock.patch.object(self.qa, "compiled_profile_check", return_value=profile_result),
                mock.patch.object(self.qa, "binary_freshness", return_value=build_result),
                mock.patch.object(self.qa, "static_checks", return_value=[]),
                mock.patch.object(self.qa, "cli_export_checks") as exports,
                mock.patch.object(self.qa, "mermaid_cli_checks") as mermaid,
                mock.patch.object(sys, "argv", [str(SCRIPT), "--exports-only"]),
            ):
                self.assertEqual(self.qa.main(), 1)

            exports.assert_not_called()
            mermaid.assert_not_called()

    def test_exports_only_rejects_incompatible_probe_modes(self) -> None:
        for extra in ("--quick", "--perf", "--smoke"):
            with self.subTest(extra=extra):
                with (
                    contextlib.redirect_stderr(io.StringIO()),
                    mock.patch.object(sys, "argv", [str(SCRIPT), "--exports-only", extra]),
                    self.assertRaises(SystemExit),
                ):
                    self.qa.main()

    def test_record_build_identity_rejects_every_other_mode(self) -> None:
        # `--all` expands to --perf/--smoke, but the record mode returns before
        # that expansion. It must still be rejected instead of silently
        # ignoring --all and exiting 0.
        for extra in (
            "--all",
            "--exports-only",
            "--quick",
            "--perf",
            "--smoke",
            "--no-build",
        ):
            with self.subTest(extra=extra):
                with (
                    contextlib.redirect_stderr(io.StringIO()),
                    mock.patch.object(
                        sys,
                        "argv",
                        [str(SCRIPT), "--record-build-identity", extra],
                    ),
                    self.assertRaises(SystemExit),
                ):
                    self.qa.main()


class BinaryFreshnessTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.qa = load_qa_module()

    def test_cargo_target_dir_falls_back_to_cargo_target_dir_with_explicit_priority(self) -> None:
        root = Path("/repo")
        self.assertEqual(
            self.qa.resolve_cargo_target({}, root),
            root / "target",
        )
        self.assertEqual(
            self.qa.resolve_cargo_target({"CARGO_TARGET_DIR": "/tmp/shared-target"}, root),
            Path("/tmp/shared-target"),
        )
        self.assertEqual(
            self.qa.resolve_cargo_target({"CARGO_TARGET_DIR": "build/target"}, root),
            root / "build" / "target",
        )
        self.assertEqual(
            self.qa.resolve_cargo_target(
                {
                    "CARGO_TARGET_DIR": "/tmp/shared-target",
                    "INKLING_QA_CARGO_TARGET": "/tmp/qa-target",
                },
                root,
            ),
            Path("/tmp/qa-target"),
        )

    @staticmethod
    def binary_name() -> str:
        return "inkling.exe" if os.name == "nt" else "inkling"

    def test_cargo_build_target_appends_the_cross_target_directory(self) -> None:
        root = Path("/repo")
        triple = "aarch64-apple-darwin"
        self.assertEqual(
            self.qa.resolve_cargo_binary({}, root),
            root / "target" / "release" / self.binary_name(),
        )
        self.assertEqual(
            self.qa.resolve_cargo_binary(
                {
                    "CARGO_TARGET_DIR": "/tmp/shared-target",
                    "CARGO_BUILD_TARGET": triple,
                },
                root,
            ),
            Path("/tmp/shared-target") / triple / "release" / self.binary_name(),
        )
        self.assertEqual(
            self.qa.resolve_cargo_binary(
                {
                    "CARGO_TARGET_DIR": "build/target",
                    "CARGO_BUILD_TARGET": triple,
                },
                root,
            ),
            root / "build" / "target" / triple / "release" / self.binary_name(),
        )
        # The QA override still wins over CARGO_TARGET_DIR, and the build
        # target applies on top of whichever directory won.
        self.assertEqual(
            self.qa.resolve_cargo_binary(
                {
                    "INKLING_QA_CARGO_TARGET": "/tmp/qa-target",
                    "CARGO_TARGET_DIR": "/tmp/shared-target",
                    "CARGO_BUILD_TARGET": triple,
                },
                root,
            ),
            Path("/tmp/qa-target") / triple / "release" / self.binary_name(),
        )
        # An empty or whitespace-only target is not a directory component.
        self.assertEqual(
            self.qa.resolve_cargo_binary(
                {"CARGO_TARGET_DIR": "/tmp/shared-target", "CARGO_BUILD_TARGET": "  "},
                root,
            ),
            Path("/tmp/shared-target") / "release" / self.binary_name(),
        )

    def test_examples_digest_hashes_only_build_inputs(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            examples = root / "examples"
            examples.mkdir()
            (examples / "trial.md").write_text("# tracked\n", encoding="utf-8")
            try:
                subprocess.run(
                    ["git", "-C", str(root), "init", "-q"],
                    check=True,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
                subprocess.run(
                    ["git", "-C", str(root), "add", "examples/trial.md"],
                    check=True,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
            except (OSError, subprocess.CalledProcessError):
                self.skipTest("git is not available for the tracked-file fixture")

            tracked_digest = self.qa.examples_sha256(root)
            # A stray local file must not change the identity digest, or a
            # correct release binary would look stale.
            (examples / "scratch.md").write_text("# untracked\n", encoding="utf-8")
            self.assertEqual(self.qa.examples_sha256(root), tracked_digest)
            # A real tracked change must still invalidate the identity.
            (examples / "trial.md").write_text("# changed\n", encoding="utf-8")
            self.assertNotEqual(self.qa.examples_sha256(root), tracked_digest)

    def test_examples_digest_uses_the_explicit_include_str_allowlist(self) -> None:
        # Only `examples/trial.md` is compiled into the release binary. The
        # full-demo tree is a test fixture; hashing it made the build identity
        # depend on files the binary never contains, and a real but untracked
        # trial.md used to be skipped whenever another example was tracked.
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            examples = root / "examples"
            fixture = examples / "full-demo"
            fixture.mkdir(parents=True)
            trial = examples / "trial.md"
            trial.write_text("# trial\n", encoding="utf-8")
            demo = fixture / "home.zh-en.md"
            demo.write_text("# fixture\n", encoding="utf-8")
            (fixture / "README.md").write_text("fixture docs\n", encoding="utf-8")

            paths = self.qa.examples_build_paths(root)
            self.assertEqual(
                [path.relative_to(root).as_posix() for path in paths],
                ["examples/trial.md"],
            )
            digest = self.qa.examples_sha256(root)
            # Test-only fixtures are not build inputs.
            demo.write_text("# changed fixture\n", encoding="utf-8")
            (fixture / "README.md").write_text("changed docs\n", encoding="utf-8")
            self.assertEqual(self.qa.examples_sha256(root), digest)
            # The real include_str! input still invalidates the identity even
            # though the fixture tree is present and tracked.
            trial.write_text("# changed trial\n", encoding="utf-8")
            self.assertNotEqual(self.qa.examples_sha256(root), digest)

    def test_untracked_examples_do_not_mark_a_fresh_binary_stale(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root, binary = self.make_tree(temporary, stale=False)
            examples = root / "examples"
            examples.mkdir()
            trial = examples / "trial.md"
            trial.write_text("# tracked\n", encoding="utf-8")
            os.utime(trial, (1_000_000.0, 1_000_000.0))
            try:
                subprocess.run(
                    ["git", "-C", str(root), "init", "-q"],
                    check=True,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
                subprocess.run(
                    ["git", "-C", str(root), "add", "examples/trial.md"],
                    check=True,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
            except (OSError, subprocess.CalledProcessError):
                self.skipTest("git is not available for the tracked-file fixture")
            with (
                mock.patch.object(self.qa, "ROOT", root),
                mock.patch.object(self.qa, "BINARY", binary),
            ):
                self.qa.write_build_identity()
                stray = examples / "scratch.md"
                stray.write_text("# untracked\n", encoding="utf-8")
                os.utime(stray, (3_000_000.0, 3_000_000.0))
                strict = self.qa.binary_freshness(strict=True)
            self.assertEqual(strict.status, "PASS", strict.detail)

    @staticmethod
    def make_tree(temporary: str, *, stale: bool) -> tuple[Path, Path]:
        root = Path(temporary) / "repo"
        (root / "src").mkdir(parents=True)
        for name in ("Cargo.toml", "Cargo.lock"):
            (root / name).write_text("", encoding="utf-8")
        (root / "src" / "main.rs").write_text("", encoding="utf-8")
        binary = root / "target" / "release" / "inkling"
        binary.parent.mkdir(parents=True)
        binary.write_bytes(b"binary")
        old = 1_000_000.0
        new = 2_000_000.0
        if stale:
            os.utime(binary, (old, old))
            for path in (root / "Cargo.toml", root / "Cargo.lock", root / "src" / "main.rs"):
                os.utime(path, (new, new))
        else:
            os.utime(binary, (new, new))
            for path in (root / "Cargo.toml", root / "Cargo.lock", root / "src" / "main.rs"):
                os.utime(path, (old, old))
        return root, binary

    def test_stale_binary_is_a_skip_for_no_build_but_a_failure_for_exports(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root, binary = self.make_tree(temporary, stale=True)
            with (
                mock.patch.object(self.qa, "ROOT", root),
                mock.patch.object(self.qa, "BINARY", binary),
            ):
                relaxed = self.qa.binary_freshness(strict=False)
                strict = self.qa.binary_freshness(strict=True)
            self.assertEqual(relaxed.status, "SKIP")
            self.assertEqual(strict.status, "FAIL")
            self.assertIn("exports-only", strict.detail)

    def test_fresh_binary_passes_in_both_modes(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root, binary = self.make_tree(temporary, stale=False)
            with (
                mock.patch.object(self.qa, "ROOT", root),
                mock.patch.object(self.qa, "BINARY", binary),
            ):
                self.qa.write_build_identity()
                self.assertEqual(self.qa.binary_freshness(strict=False).status, "PASS")
                self.assertEqual(self.qa.binary_freshness(strict=True).status, "PASS")

    def test_missing_build_identity_fails_exports_only(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root, binary = self.make_tree(temporary, stale=False)
            with (
                mock.patch.object(self.qa, "ROOT", root),
                mock.patch.object(self.qa, "BINARY", binary),
            ):
                self.assertEqual(self.qa.binary_freshness(strict=False).status, "SKIP")
                strict = self.qa.binary_freshness(strict=True)
            self.assertEqual(strict.status, "FAIL")
            self.assertIn("build identity is missing", strict.detail)

    def test_source_change_with_unchanged_mtime_fails_the_identity_gate(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root, binary = self.make_tree(temporary, stale=False)
            with (
                mock.patch.object(self.qa, "ROOT", root),
                mock.patch.object(self.qa, "BINARY", binary),
            ):
                self.qa.write_build_identity()
                source = root / "src" / "main.rs"
                old_mtime = source.stat().st_mtime
                source.write_text("fn changed() {}\n", encoding="utf-8")
                os.utime(source, (old_mtime, old_mtime))
                # The timestamp check still passes, so only the recorded
                # source-manifest digest can catch this change.
                strict = self.qa.binary_freshness(strict=True)
            self.assertEqual(strict.status, "FAIL")
            self.assertIn("build identity does not match", strict.detail)

    def test_examples_change_with_unchanged_mtime_fails_the_identity_gate(self) -> None:
        # examples/trial.md is embedded in the release binary via include_str!,
        # so it belongs to the identity digest, not only the timestamp scan.
        with tempfile.TemporaryDirectory() as temporary:
            root, binary = self.make_tree(temporary, stale=False)
            sample = root / "examples" / "trial.md"
            sample.parent.mkdir(parents=True, exist_ok=True)
            old = 1_000_000.0
            sample.write_text("# first\n", encoding="utf-8")
            os.utime(sample, (old, old))
            with (
                mock.patch.object(self.qa, "ROOT", root),
                mock.patch.object(self.qa, "BINARY", binary),
            ):
                self.qa.write_build_identity()
                sample.write_text("# second\n", encoding="utf-8")
                os.utime(sample, (old, old))
                strict = self.qa.binary_freshness(strict=True)
            self.assertEqual(strict.status, "FAIL")
            self.assertIn("build identity does not match", strict.detail)

    def test_build_script_and_embedded_assets_are_freshness_inputs(self) -> None:
        for relative in (
            Path("build.rs"),
            Path("assets") / "update-public-key.txt",
            Path("src") / "rendering" / "html.css",
            Path("examples") / "trial.md",
        ):
            with self.subTest(relative=relative), tempfile.TemporaryDirectory() as temporary:
                root, binary = self.make_tree(temporary, stale=False)
                extra = root / relative
                extra.parent.mkdir(parents=True, exist_ok=True)
                extra.write_text("changed", encoding="utf-8")
                os.utime(extra, (3_000_000.0, 3_000_000.0))
                with (
                    mock.patch.object(self.qa, "ROOT", root),
                    mock.patch.object(self.qa, "BINARY", binary),
                ):
                    self.qa.write_build_identity()
                    self.assertEqual(self.qa.binary_freshness(strict=False).status, "SKIP")
                    strict = self.qa.binary_freshness(strict=True)
                self.assertEqual(strict.status, "FAIL")
                self.assertIn("older than product sources", strict.detail)

    def test_missing_binary_is_a_skip_for_no_build_and_a_failure_for_exports(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            missing = Path(temporary) / "target" / "release" / "inkling"
            with mock.patch.object(self.qa, "BINARY", missing):
                self.assertEqual(self.qa.binary_freshness(strict=False).status, "SKIP")
                self.assertEqual(self.qa.binary_freshness(strict=True).status, "FAIL")

    def test_exports_only_refuses_to_run_with_a_stale_binary(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            work = Path(temporary) / "qa-work"
            work.mkdir()
            build_result = self.qa.Result("PASS", "P0", "release binary")
            profile_result = self.qa.Result("PASS", "P0", "compiled release profile")
            stale = self.qa.Result(
                "FAIL", "P1", "release binary freshness", "binary is older"
            )
            with (
                contextlib.redirect_stdout(io.StringIO()),
                mock.patch.object(self.qa.tempfile, "mkdtemp", return_value=str(work)),
                mock.patch.object(self.qa, "build_release", return_value=(build_result, True)),
                mock.patch.object(self.qa, "compiled_profile_check", return_value=profile_result),
                mock.patch.object(self.qa, "binary_freshness", return_value=stale) as freshness,
                mock.patch.object(self.qa, "static_checks", return_value=[]),
                mock.patch.object(self.qa, "cli_export_checks") as exports,
                mock.patch.object(self.qa, "mermaid_cli_checks") as mermaid,
                mock.patch.object(sys, "argv", [str(SCRIPT), "--exports-only"]),
            ):
                self.assertEqual(self.qa.main(), 1)

            freshness.assert_called_once_with(strict=True)
            exports.assert_not_called()
            mermaid.assert_not_called()


class QuickPerfModeTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.qa = load_qa_module()

    def test_quick_perf_skips_release_graph_and_removes_work_directory(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            work = Path(temporary) / "qa-work"
            work.mkdir()
            pass_result = [self.qa.Result("PASS", "P0", "offscreen")]
            with (
                contextlib.redirect_stdout(io.StringIO()),
                mock.patch.object(self.qa.tempfile, "mkdtemp", return_value=str(work)),
                mock.patch.object(self.qa, "build_release") as build,
                mock.patch.object(self.qa, "static_checks", return_value=[]),
                mock.patch.object(self.qa, "fixture_checks", return_value=[]),
                mock.patch.object(self.qa, "table_checks", return_value=[]),
                mock.patch.object(self.qa, "syntax_checks", return_value=[]),
                mock.patch.object(self.qa, "workspace_checks", return_value=[]),
                mock.patch.object(self.qa, "editor_perf_checks", return_value=pass_result) as editor,
                mock.patch.object(self.qa, "parity_audit", return_value=[]),
                mock.patch.object(self.qa, "write_findings"),
                mock.patch.object(sys, "argv", [str(SCRIPT), "--quick", "--perf"]),
            ):
                self.assertEqual(self.qa.main(), 0)

            build.assert_not_called()
            editor.assert_called_once()
            self.assertFalse(work.exists())

    def test_default_perf_still_builds_the_product_release_binary(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            work = Path(temporary) / "qa-work"
            work.mkdir()
            build_result = self.qa.Result("PASS", "P0", "release binary")
            with (
                contextlib.redirect_stdout(io.StringIO()),
                mock.patch.object(self.qa.tempfile, "mkdtemp", return_value=str(work)),
                mock.patch.object(self.qa, "build_release", return_value=(build_result, True)) as build,
                mock.patch.object(self.qa, "binary_freshness", return_value=build_result),
                mock.patch.object(self.qa, "static_checks", return_value=[]),
                mock.patch.object(self.qa, "fixture_checks", return_value=[]),
                mock.patch.object(self.qa, "table_checks", return_value=[]),
                mock.patch.object(self.qa, "syntax_checks", return_value=[]),
                mock.patch.object(self.qa, "workspace_checks", return_value=[]),
                mock.patch.object(self.qa, "cli_export_checks", return_value=[]),
                mock.patch.object(self.qa, "mermaid_cli_checks", return_value=[]),
                mock.patch.object(self.qa, "editor_perf_checks", return_value=[]) as editor,
                mock.patch.object(self.qa, "parity_audit", return_value=[]),
                mock.patch.object(self.qa, "write_findings"),
                mock.patch.object(sys, "argv", [str(SCRIPT), "--perf"]),
            ):
                self.assertEqual(self.qa.main(), 0)

            build.assert_called_once()
            editor.assert_called_once()




class HarnessLockPinningTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.qa = load_qa_module()

    @staticmethod
    def manifest(directory: Path) -> Path:
        manifest = directory / "Cargo.toml"
        manifest.write_text(
            '[package]\nname = "fixture-editor"\nversion = "0.1.0+qa.fixture"\nedition = "2024"\n\n[dependencies]\n',
            encoding="utf-8",
        )
        return manifest

    def test_root_seed_metadata_uses_reviewed_pins_and_records_digests(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            manifest = self.manifest(Path(temporary))
            metadata = subprocess.CompletedProcess(["cargo", "metadata"], 0, stdout="")
            locked = subprocess.CompletedProcess(["cargo", "metadata"], 0, stdout="")
            with mock.patch.object(self.qa, "run", side_effect=[metadata, locked]) as run:
                proc, note = self.qa.generate_harness_lockfile(manifest, timeout=7)

            self.assertEqual(proc.returncode, 0)
            self.assertIn("state=seeded-root-metadata", note)
            self.assertIn("sha256=", note)
            self.assertIn("root_sha256=", note)
            self.assertIn("registry_packages=", note)
            self.assertIn("host=", note)
            self.assertIn("generation=offline", note)
            self.assertIn("network_fallback=none", note)
            self.assertEqual(run.call_count, 2)
            self.assertTrue(all("--offline" in call.args[0] for call in run.call_args_list))
            self.assertTrue(all("--filter-platform" in call.args[0] for call in run.call_args_list))

    def test_seed_metadata_retries_online_after_yanked_resolution_failure(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            manifest = self.manifest(Path(temporary))
            offline = subprocess.CompletedProcess(
                ["cargo", "metadata", "--offline"],
                101,
                stdout=(
                    "error: failed to select a version for the requirement `serde = \"^1.0\"` "
                    "(locked to 1.0.230)\ncandidate versions found which didn't match: 1.0.229\n"
                    "location searched: `ustc` index (which is replacing registry `crates-io`)\n"
                ),
            )
            online = subprocess.CompletedProcess(["cargo", "metadata"], 0, stdout="{}")
            with mock.patch.object(
                self.qa, "run", side_effect=[offline, online, online]
            ) as run:
                proc, note = self.qa.generate_harness_lockfile(manifest, timeout=7)
            self.assertEqual(proc.returncode, 0)
            self.assertIn("state=seeded-root-metadata", note)
            self.assertIn("generation=online-from-root-seed", note)
            self.assertIn("network_fallback=lock-seed-online", note)
            self.assertEqual(run.call_count, 3)
            self.assertIn("--offline", run.call_args_list[0].args[0])
            self.assertNotIn("--offline", run.call_args_list[1].args[0])
            self.assertIn("--filter-platform", run.call_args_list[1].args[0])
            self.assertIn("--offline", run.call_args_list[2].args[0])
            self.assertIn("--locked", run.call_args_list[2].args[0])

    def test_seed_metadata_failure_after_online_retry_fails(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            manifest = self.manifest(Path(temporary))
            failure = subprocess.CompletedProcess(
                ["cargo", "metadata", "--offline"],
                101,
                stdout="error: no matching package named `base64` found\n",
            )
            with mock.patch.object(self.qa, "run", return_value=failure) as run:
                proc, note = self.qa.generate_harness_lockfile(manifest, timeout=7)

            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("state=FAIL", note)
            self.assertIn("reason=root-lock-seed-metadata-failed", note)
            self.assertIn("generation=online-from-root-seed", note)
            self.assertIn("network_fallback=lock-seed-online", note)
            self.assertEqual(run.call_count, 2)
            self.assertIn("--offline", run.call_args_list[0].args[0])
            self.assertNotIn("--offline", run.call_args_list[1].args[0])

    def test_locked_metadata_failure_retries_online_once(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            manifest = self.manifest(Path(temporary))
            metadata = subprocess.CompletedProcess(["cargo", "metadata"], 0, stdout="")
            failure = subprocess.CompletedProcess(
                ["cargo", "metadata", "--locked", "--offline"],
                101,
                stdout="error: duplicate package name\n",
            )
            with mock.patch.object(
                self.qa, "run", side_effect=[metadata, failure, failure]
            ) as run:
                proc, note = self.qa.generate_harness_lockfile(manifest, timeout=7)

            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("reason=root-lock-locked-metadata-failed", note)
            self.assertIn("network_fallback=lock-seed-online", note)
            self.assertEqual(run.call_count, 3)
            self.assertIn("--offline", run.call_args_list[1].args[0])
            self.assertNotIn("--offline", run.call_args_list[2].args[0])
            self.assertIn("--locked", run.call_args_list[2].args[0])

    def test_locked_metadata_offline_failure_recovers_online(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            manifest = self.manifest(Path(temporary))
            metadata = subprocess.CompletedProcess(["cargo", "metadata"], 0, stdout="")
            failure = subprocess.CompletedProcess(
                ["cargo", "metadata", "--locked", "--offline"],
                101,
                stdout="error: failed to select a version for the requirement `serde`\n",
            )
            with mock.patch.object(
                self.qa, "run", side_effect=[metadata, failure, metadata]
            ) as run:
                proc, note = self.qa.generate_harness_lockfile(manifest, timeout=7)

            self.assertEqual(proc.returncode, 0)
            self.assertIn("state=seeded-root-metadata", note)
            self.assertIn("generation=offline", note)
            self.assertIn("network_fallback=lock-seed-online", note)
            self.assertEqual(run.call_count, 3)

    def test_generated_drift_rejected_after_locked_metadata(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            manifest = self.manifest(directory)
            lock = directory / "Cargo.lock"

            validated = subprocess.CompletedProcess(["cargo", "metadata"], 0, stdout="")
            calls = 0

            def run_metadata(*args, **kwargs) -> subprocess.CompletedProcess[str]:
                nonlocal calls
                calls += 1
                if calls == 1:
                    altered = (self.qa.ROOT / "Cargo.lock").read_text(encoding="utf-8").replace(
                        'name = "async-task"\nversion = "4.7.1"',
                        'name = "async-task"\nversion = "5.0.0"',
                        1,
                    )
                    lock.write_text(altered, encoding="utf-8")
                return validated

            with mock.patch.object(self.qa, "run", side_effect=run_metadata) as run:
                proc, note = self.qa.generate_harness_lockfile(manifest, timeout=7)

            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("reason=root-lock-graph-mismatch", note)
            self.assertIn("async-task", proc.stdout)
            self.assertIn("network_fallback=none", note)
            self.assertEqual(run.call_count, 2)

    def test_generated_checksum_drift_is_rejected_after_locked_metadata(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            manifest = self.manifest(directory)
            lock = directory / "Cargo.lock"
            validated = subprocess.CompletedProcess(["cargo", "metadata"], 0, stdout="")
            calls = 0

            def run_metadata(*args, **kwargs) -> subprocess.CompletedProcess[str]:
                nonlocal calls
                calls += 1
                if calls == 1:
                    altered = (self.qa.ROOT / "Cargo.lock").read_text(encoding="utf-8").replace(
                        'checksum = "8b75356056920673b02621b35afd0f7dda9306d03c79a30f5c56c44cf256e3de"',
                        'checksum = "0000000000000000000000000000000000000000000000000000000000000000"',
                        1,
                    )
                    lock.write_text(altered, encoding="utf-8")
                return validated

            with mock.patch.object(self.qa, "run", side_effect=run_metadata) as run:
                proc, note = self.qa.generate_harness_lockfile(manifest, timeout=7)

            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("reason=root-lock-graph-mismatch", note)
            self.assertIn("async-task", proc.stdout)
            self.assertIn("network_fallback=none", note)
            self.assertEqual(run.call_count, 2)

    def test_editor_results_carry_lock_note_into_findings_detail(self) -> None:
        note = "editor harness lock state=seeded-root-metadata; sha256=abc; network_fallback=none"
        with tempfile.TemporaryDirectory() as temporary:
            crate = Path(temporary) / "editor-harness"
            crate.mkdir()
            (crate / "Cargo.toml").write_text("[package]\nname = \"fixture\"\n", encoding="utf-8")
            completed = subprocess.CompletedProcess(["cargo", "test"], 0, stdout="")
            with (
                mock.patch.object(self.qa, "prepare_editor_harness", return_value=(crate, note)),
                mock.patch.object(self.qa, "cargo_run", return_value=(completed, "")),
            ):
                results = self.qa.editor_perf_checks(Path(temporary), timeout=7)

        self.assertEqual(len(results), 2)
        self.assertTrue(all(note in result.detail for result in results))


class EditorCargoStatusSeparationTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.qa = load_qa_module()

    def results(
        self,
        behavior: subprocess.CompletedProcess[str],
        perf: subprocess.CompletedProcess[str],
        *,
        acceptance_problem: str = "",
        performance_problem: str = "",
        prepare_note: str = "",
    ) -> tuple[list[object], mock.Mock]:
        with tempfile.TemporaryDirectory() as temporary:
            work = Path(temporary)
            crate = work / "editor-harness"
            crate.mkdir()
            (crate / "Cargo.toml").write_text(
                '[package]\nname = "editor"\nversion = "0.1.0"\n', encoding="utf-8"
            )
            with (
                mock.patch.object(
                    self.qa, "prepare_editor_harness", return_value=(crate, prepare_note)
                ),
                mock.patch.object(
                    self.qa, "cargo_run", side_effect=[(behavior, ""), (perf, "")]
                ) as cargo,
                mock.patch.object(
                    self.qa,
                    "offscreen_acceptance_problem",
                    return_value=acceptance_problem,
                ),
                mock.patch.object(self.qa, "perf_problem", return_value=performance_problem),
            ):
                results = self.qa.editor_perf_checks(work, timeout=7)
        self.assertEqual(len(results), 2)
        return results, cargo

    def test_behavior_pass_and_rich_perf_failure_keep_separate_statuses(self) -> None:
        behavior = subprocess.CompletedProcess(["cargo", "test"], 0, stdout="behavior ok\n")
        perf = subprocess.CompletedProcess(["cargo", "test"], 101, stdout="perf ceiling failed\n")
        results, cargo = self.results(
            behavior,
            perf,
            performance_problem="structural cold max exceeded",
        )

        self.assertEqual(results[0].status, "PASS")
        self.assertEqual(results[1].status, "FAIL")
        for result in results:
            self.assertIn("behavior_cargo status=PASS exit=0", result.detail)
            self.assertIn("rich_perf_cargo status=FAIL exit=101", result.detail)
        self.assertIn("50,001-row", results[0].detail)
        self.assertIn("structural cold max exceeded", results[1].detail)

        behavior_args = cargo.call_args_list[0].args[0]
        perf_args = cargo.call_args_list[1].args[0]
        self.assertIn("native_table", behavior_args)
        self.assertIn("task_click", behavior_args)
        self.assertNotIn("rich_perf", behavior_args)
        self.assertIn("rich_perf", perf_args)
        self.assertNotIn("native_table", perf_args)
        self.assertNotIn("task_click", perf_args)
        behavior_manifest = behavior_args[behavior_args.index("--manifest-path") + 1]
        perf_manifest = perf_args[perf_args.index("--manifest-path") + 1]
        self.assertEqual(behavior_manifest, perf_manifest)

    def test_behavior_cargo_failure_remains_a_hard_fail(self) -> None:
        behavior = subprocess.CompletedProcess(["cargo", "test"], 101, stdout="behavior failed\n")
        perf = subprocess.CompletedProcess(["cargo", "test"], 0, stdout="perf passed\n")
        results, _cargo = self.results(behavior, perf)

        self.assertEqual(results[0].status, "FAIL")
        self.assertEqual(results[1].status, "PASS")
        self.assertIn("behavior_cargo status=FAIL exit=101", results[0].detail)
        self.assertIn("rich_perf_cargo status=PASS exit=0", results[1].detail)

    def test_rich_perf_timeout_is_fail_while_behavior_can_pass(self) -> None:
        behavior = subprocess.CompletedProcess(["cargo", "test"], 0, stdout="behavior ok\n")
        perf = subprocess.CompletedProcess(["cargo", "test"], 124, stdout="TIMEOUT after 7s\n")
        results, _cargo = self.results(behavior, perf)

        self.assertEqual(results[0].status, "PASS")
        self.assertEqual(results[1].status, "FAIL")
        self.assertIn("TIMEOUT after 7s", results[1].detail)
        self.assertTrue(any(result.status == "FAIL" for result in results))

    def test_behavior_evidence_failure_does_not_use_rich_perf_exit_as_substitute(self) -> None:
        behavior = subprocess.CompletedProcess(["cargo", "test"], 0, stdout="behavior ok\n")
        perf = subprocess.CompletedProcess(["cargo", "test"], 0, stdout="perf passed\n")
        results, _cargo = self.results(
            behavior,
            perf,
            acceptance_problem="required offscreen test did not pass",
        )

        self.assertEqual(results[0].status, "FAIL")
        self.assertEqual(results[1].status, "PASS")
        self.assertIn("required offscreen test did not pass", results[0].detail)

    def test_rich_perf_failure_after_behavior_pass_still_fails_the_ci_run(self) -> None:
        behavior = subprocess.CompletedProcess(["cargo", "test"], 0, stdout="behavior ok\n")
        perf = subprocess.CompletedProcess(["cargo", "test"], 101, stdout="perf failed\n")
        with tempfile.TemporaryDirectory() as temporary:
            work = Path(temporary) / "qa-work"
            work.mkdir()
            crate = work / "editor-harness"
            crate.mkdir()
            (crate / "Cargo.toml").write_text(
                '[package]\nname = "editor"\nversion = "0.1.0"\n', encoding="utf-8"
            )
            with (
                contextlib.redirect_stdout(io.StringIO()),
                mock.patch.object(self.qa.tempfile, "mkdtemp", return_value=str(work)),
                mock.patch.object(self.qa, "static_checks", return_value=[]),
                mock.patch.object(self.qa, "fixture_checks", return_value=[]),
                mock.patch.object(self.qa, "table_checks", return_value=[]),
                mock.patch.object(self.qa, "syntax_checks", return_value=[]),
                mock.patch.object(self.qa, "workspace_checks", return_value=[]),
                mock.patch.object(self.qa, "prepare_editor_harness", return_value=(crate, "")),
                mock.patch.object(
                    self.qa, "cargo_run", side_effect=[(behavior, ""), (perf, "")]
                ),
                mock.patch.object(self.qa, "offscreen_acceptance_problem", return_value=""),
                mock.patch.object(
                    self.qa, "perf_problem", return_value="structural cold max exceeded"
                ),
                mock.patch.object(self.qa, "parity_audit", return_value=[]),
                mock.patch.object(self.qa, "write_findings"),
                mock.patch.object(
                    sys, "argv", [str(SCRIPT), "--quick", "--perf", "--perf-timeout", "7"]
                ),
            ):
                self.assertEqual(self.qa.main(), 1)



class RootPinnedFixtureLockTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.qa = load_qa_module()

    @staticmethod
    def crate(directory: Path) -> Path:
        crate = directory / "fixture"
        crate.mkdir()
        (crate / "Cargo.toml").write_text(
            '[package]\nname = "fixture-table"\nversion = "0.1.0"\n'
            'edition = "2024"\n\n[workspace]\n',
            encoding="utf-8",
        )
        return crate

    def test_fixture_seed_keeps_root_bitflags_and_passes_locked_metadata(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            crate = self.crate(Path(temporary))
            generated = subprocess.CompletedProcess(["cargo", "metadata"], 0, stdout="{}")
            metadata = subprocess.CompletedProcess(["cargo", "metadata"], 0, stdout="{}")
            with mock.patch.object(self.qa, "run", side_effect=[generated, metadata]) as run:
                proc, note = self.qa.prepare_root_pinned_harness_lock(crate, timeout=7)

            self.assertEqual(proc.returncode, 0)
            self.assertIn("state=root-pinned", note)
            self.assertIn("2.13.2", note)
            self.assertIn("metadata_offline=pass", note)
            self.assertIn("generation=offline", note)
            self.assertIn("network_fallback=build-only", note)
            self.assertEqual(run.call_count, 2)
            self.assertIn("--offline", run.call_args_list[0].args[0])
            self.assertNotIn("--locked", run.call_args_list[0].args[0])
            self.assertIn("--format-version", run.call_args_list[0].args[0])
            self.assertIn("--locked", run.call_args_list[1].args[0])
            self.assertIn("--offline", run.call_args_list[1].args[0])

    def test_generated_fixture_drift_fails_before_metadata_or_network(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            crate = self.crate(Path(temporary))
            lock = crate / "Cargo.lock"

            def generate(*args, **kwargs) -> subprocess.CompletedProcess[str]:
                altered = lock.read_text(encoding="utf-8").replace(
                    "checksum = \"3ded4057c258ba199e2d26386d3af3780957ecaee6c4ef4041c6b4b8b97c0b06\"",
                    "checksum = \"0000000000000000000000000000000000000000000000000000000000000000\"",
                    1,
                )
                lock.write_text(altered, encoding="utf-8")
                return subprocess.CompletedProcess(args[0], 0, stdout="")

            with mock.patch.object(self.qa, "run", side_effect=generate) as run:
                proc, note = self.qa.prepare_root_pinned_harness_lock(crate, timeout=7)

            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("reason=root-lock-graph-mismatch", note)
            self.assertIn("bitflags", proc.stdout)
            self.assertIn("network_fallback=none", note)
            self.assertEqual(run.call_count, 1)

    def test_offline_resolution_failure_retries_online_with_same_args(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            crate = self.crate(Path(temporary))
            yanked = subprocess.CompletedProcess(
                ["cargo", "metadata", "--offline", "--format-version", "1"],
                101,
                stdout=(
                    "error: failed to select a version for the requirement `serde = \"^1.0\"` "
                    "(locked to 1.0.230)\ncandidate versions found which didn't match: 1.0.229\n"
                ),
            )
            generated = subprocess.CompletedProcess(
                ["cargo", "metadata", "--format-version", "1"], 0, stdout="{}"
            )
            metadata = subprocess.CompletedProcess(["cargo", "metadata"], 0, stdout="{}")
            with mock.patch.object(
                self.qa, "run", side_effect=[yanked, generated, metadata]
            ) as run:
                proc, note = self.qa.prepare_root_pinned_harness_lock(crate, timeout=7)

            self.assertEqual(proc.returncode, 0)
            self.assertIn("state=root-pinned", note)
            self.assertIn("generation=online-from-root-seed", note)
            self.assertIn("metadata_offline=pass", note)
            self.assertIn("network_fallback=lock-seed-online, build-only", note)
            self.assertEqual(run.call_count, 3)
            offline_args = run.call_args_list[0].args[0]
            online_args = run.call_args_list[1].args[0]
            self.assertIn("--offline", offline_args)
            self.assertNotIn("--offline", online_args)
            self.assertEqual(
                [argument for argument in offline_args if argument != "--offline"],
                online_args,
            )

    def test_locked_metadata_failure_recovers_online_and_keeps_root_pins(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            crate = self.crate(Path(temporary))
            generated = subprocess.CompletedProcess(["cargo", "metadata"], 0, stdout="{}")
            locked_offline_failure = subprocess.CompletedProcess(
                ["cargo", "metadata", "--locked", "--offline"],
                101,
                stdout="error: failed to select a version for the requirement `serde`\n",
            )
            locked_online = subprocess.CompletedProcess(["cargo", "metadata"], 0, stdout="{}")
            with mock.patch.object(
                self.qa,
                "run",
                side_effect=[generated, locked_offline_failure, locked_online],
            ) as run:
                proc, note = self.qa.prepare_root_pinned_harness_lock(crate, timeout=7)

            self.assertEqual(proc.returncode, 0)
            self.assertIn("generation=offline", note)
            self.assertIn("metadata_offline=online-retry", note)
            self.assertIn("network_fallback=lock-seed-online, build-only", note)
            self.assertEqual(run.call_count, 3)
            self.assertIn("--locked", run.call_args_list[2].args[0])
            self.assertNotIn("--offline", run.call_args_list[2].args[0])

    def test_cold_cache_falls_back_after_seed_and_defers_metadata_proof(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            crate = self.crate(Path(temporary))
            cache_miss = subprocess.CompletedProcess(
                ["cargo", "metadata", "--offline", "--format-version", "1"],
                101,
                stdout="error: failed to download `bitflags v2.13.2`\nattempting to make an HTTP request\n",
            )
            generated = subprocess.CompletedProcess(
                ["cargo", "metadata", "--format-version", "1"], 0, stdout="{}"
            )
            metadata_miss = subprocess.CompletedProcess(
                ["cargo", "metadata", "--locked", "--offline"],
                101,
                stdout="error: failed to download `bitflags v2.13.2`\nattempting to make an HTTP request\n",
            )
            with mock.patch.object(
                self.qa, "run", side_effect=[cache_miss, generated, metadata_miss, metadata_miss]
            ) as run:
                proc, note = self.qa.prepare_root_pinned_harness_lock(crate, timeout=7)

            self.assertEqual(proc.returncode, 0)
            self.assertIn("generation=online-from-root-seed", note)
            self.assertIn("metadata_offline=deferred-to-build-cache", note)
            self.assertIn("network_fallback=lock-seed-online, build-only", note)
            self.assertEqual(run.call_count, 4)
            self.assertIn("--offline", run.call_args_list[0].args[0])
            self.assertIn("--format-version", run.call_args_list[0].args[0])
            self.assertNotIn("--offline", run.call_args_list[1].args[0])
            self.assertIn("--format-version", run.call_args_list[1].args[0])
            self.assertIn("--locked", run.call_args_list[2].args[0])
            self.assertIn("--offline", run.call_args_list[2].args[0])
            self.assertIn("--locked", run.call_args_list[3].args[0])
            self.assertNotIn("--offline", run.call_args_list[3].args[0])

    def test_table_and_workspace_carry_fixture_lock_provenance(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            work = Path(temporary)
            lock_note = (
                "harness lock state=root-pinned; bitflags=1.3.2,2.13.2; "
                "metadata_offline=pass; network_fallback=build-only"
            )
            completed = subprocess.CompletedProcess(["cargo", "test"], 0, stdout="")
            lock_done = subprocess.CompletedProcess(["cargo"], 0, stdout="")
            with (
                mock.patch.object(
                    self.qa, "prepare_root_pinned_harness_lock", return_value=(lock_done, lock_note)
                ) as prepare,
                mock.patch.object(self.qa, "cargo_run", return_value=(completed, "")),
            ):
                tables = self.qa.table_checks(work / "tables", timeout=7)

            self.assertEqual(tables[0].status, "PASS")
            self.assertIn(lock_note, tables[0].detail)
            self.assertEqual(prepare.call_args.args[0].name, "table-harness")

            workspace_output = "\n".join(
                f"test workspace::tests::{name} ... ok"
                for name in self.qa.WORKSPACE_CAPABILITY_TESTS
            )
            workspace_output += (
                f"\ntest result: ok. {len(self.qa.WORKSPACE_CAPABILITY_TESTS)} passed; "
                "0 failed\n"
            )
            workspace_done = subprocess.CompletedProcess(
                ["cargo", "test"], 0, stdout=workspace_output
            )
            with (
                mock.patch.object(
                    self.qa, "prepare_root_pinned_harness_lock", return_value=(lock_done, lock_note)
                ) as prepare,
                mock.patch.object(self.qa, "cargo_run", return_value=(workspace_done, "")),
            ):
                workspace = self.qa.workspace_checks(work / "workspace", timeout=7)

            self.assertEqual(workspace[0].status, "PASS")
            self.assertIn(lock_note, workspace[0].detail)
            self.assertEqual(prepare.call_args.args[0].name, "workspace-harness")


class TableLockRetryTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.qa = load_qa_module()

    @staticmethod
    def lock_timeout() -> subprocess.CompletedProcess[str]:
        return subprocess.CompletedProcess(
            ["cargo", "test"],
            124,
            stdout="Blocking waiting for file lock on build directory\nTIMEOUT after 7s\n",
        )

    def run_table(
        self, cargo_results: list[tuple[subprocess.CompletedProcess[str], str]]
    ) -> tuple[list[object], mock.Mock, mock.Mock]:
        with tempfile.TemporaryDirectory() as temporary:
            work = Path(temporary)
            lock_done = subprocess.CompletedProcess(["cargo"], 0, stdout="")
            with (
                mock.patch.object(
                    self.qa,
                    "prepare_root_pinned_harness_lock",
                    return_value=(lock_done, "harness lock state=root-pinned"),
                ),
                mock.patch.object(self.qa, "cargo_run", side_effect=cargo_results) as cargo,
                mock.patch.object(self.qa.time, "sleep") as sleep,
            ):
                results = self.qa.table_checks(work / "tables", timeout=7)
        return results, cargo, sleep

    def test_lock_wait_retries_until_acceptance_runs(self) -> None:
        success = subprocess.CompletedProcess(["cargo", "test"], 0, stdout="test result: ok\n")
        results, cargo, sleep = self.run_table([(self.lock_timeout(), ""), (success, "")])

        self.assertEqual(len(results), 1)
        self.assertEqual(results[0].status, "PASS")
        self.assertEqual(results[0].priority, "P0")
        self.assertIn("cargo target lock released after 2 attempts", results[0].detail)
        self.assertEqual(cargo.call_count, 2)
        sleep.assert_called_once_with(self.qa.TABLE_LOCK_RETRY_DELAY_SECONDS)

    def test_exhausted_lock_retries_fail_instead_of_skipping(self) -> None:
        results, cargo, sleep = self.run_table(
            [(self.lock_timeout(), "")] * self.qa.TABLE_LOCK_ATTEMPTS
        )

        self.assertEqual(len(results), 1)
        self.assertEqual(results[0].status, "FAIL")
        self.assertEqual(results[0].priority, "P0")
        self.assertIn(
            f"stayed busy after {self.qa.TABLE_LOCK_ATTEMPTS} attempts",
            results[0].detail,
        )
        self.assertIn("cannot be treated as a pass", results[0].detail)
        self.assertEqual(cargo.call_count, self.qa.TABLE_LOCK_ATTEMPTS)
        self.assertEqual(sleep.call_count, self.qa.TABLE_LOCK_ATTEMPTS - 1)

    def test_exhausted_table_lock_makes_main_exit_nonzero(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            work = Path(temporary) / "qa-work"
            work.mkdir()
            lock_done = subprocess.CompletedProcess(["cargo"], 0, stdout="")
            timeout = self.lock_timeout()
            with (
                contextlib.redirect_stdout(io.StringIO()),
                mock.patch.object(self.qa.tempfile, "mkdtemp", return_value=str(work)),
                mock.patch.object(self.qa, "static_checks", return_value=[]),
                mock.patch.object(self.qa, "fixture_checks", return_value=[]),
                mock.patch.object(
                    self.qa, "pure_table_source", return_value=("// table source\n", "")
                ),
                mock.patch.object(
                    self.qa,
                    "prepare_root_pinned_harness_lock",
                    return_value=(lock_done, ""),
                ),
                mock.patch.object(self.qa, "cargo_run", return_value=(timeout, "")),
                mock.patch.object(self.qa.time, "sleep"),
                mock.patch.object(self.qa, "syntax_checks", return_value=[]),
                mock.patch.object(self.qa, "workspace_checks", return_value=[]),
                mock.patch.object(self.qa, "parity_audit", return_value=[]),
                mock.patch.object(self.qa, "write_findings"),
                mock.patch.object(sys, "argv", [str(SCRIPT), "--quick"]),
            ):
                self.assertEqual(self.qa.main(), 1)

    def test_table_skip_is_converted_to_a_hard_fail(self) -> None:
        results = self.qa.enforce_table_acceptance(
            [self.qa.Result("SKIP", "P1", self.qa.TABLE_ACCEPTANCE, "lock busy")]
        )
        self.assertEqual(results[0].status, "FAIL")
        self.assertEqual(results[0].priority, "P0")
        self.assertIn("table acceptance was skipped: lock busy", results[0].detail)


class PerfLockTimeoutTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.qa = load_qa_module()

    def test_perf_lock_timeout_returns_failing_results(self) -> None:
        output = "Blocking waiting for file lock on build directory\nTIMEOUT after 7s\n"
        timeout = subprocess.CompletedProcess(["cargo"], 124, stdout=output)
        with tempfile.TemporaryDirectory() as temporary:
            work = Path(temporary)
            crate = work / "editor-harness"
            crate.mkdir()
            (crate / "Cargo.toml").write_text("[package]\nname = \"editor\"\n", encoding="utf-8")
            with (
                mock.patch.object(self.qa, "prepare_editor_harness", return_value=(crate, "")),
                mock.patch.object(self.qa, "cargo_run", return_value=(timeout, "")),
            ):
                results = self.qa.editor_perf_checks(work, timeout=7)

        self.assertEqual(len(results), 2)
        self.assertTrue(all(result.status == "FAIL" for result in results))
        self.assertTrue(all(result.priority == "P0" for result in results))
        self.assertIn("TIMEOUT after 7s", results[0].detail)

    def test_explicit_perf_timeout_fails_the_ci_run(self) -> None:
        timeout = subprocess.CompletedProcess(
            ["cargo"], 124, stdout="Blocking waiting for file lock on build directory\n"
        )
        with tempfile.TemporaryDirectory() as temporary:
            work = Path(temporary) / "qa-work"
            work.mkdir()
            crate = work / "editor-harness"
            crate.mkdir()
            (crate / "Cargo.toml").write_text("[package]\nname = \"editor\"\n", encoding="utf-8")
            with (
                contextlib.redirect_stdout(io.StringIO()),
                mock.patch.object(self.qa.tempfile, "mkdtemp", return_value=str(work)),
                mock.patch.object(self.qa, "static_checks", return_value=[]),
                mock.patch.object(self.qa, "fixture_checks", return_value=[]),
                mock.patch.object(self.qa, "table_checks", return_value=[]),
                mock.patch.object(self.qa, "syntax_checks", return_value=[]),
                mock.patch.object(self.qa, "workspace_checks", return_value=[]),
                mock.patch.object(self.qa, "prepare_editor_harness", return_value=(crate, "")),
                mock.patch.object(
                    self.qa,
                    "cargo_run",
                    return_value=(timeout, ""),
                ),
                mock.patch.object(self.qa, "parity_audit", return_value=[]),
                mock.patch.object(self.qa, "write_findings"),
                mock.patch.object(sys, "argv", [str(SCRIPT), "--quick", "--perf", "--perf-timeout", "7"]),
            ):
                self.assertEqual(self.qa.main(), 1)


if __name__ == "__main__":
    unittest.main()
