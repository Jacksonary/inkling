from __future__ import annotations

import importlib.util
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "check-full-integration.py"


def load_qa_module():
    spec = importlib.util.spec_from_file_location("inkling_qa_integration", SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


class ManifestAuditTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.qa = load_qa_module()

    def test_multiline_mermaid_features_are_read_structurally(self) -> None:
        cargo = """
[dependencies]
merman = { version = "0.11", default-features = false, features = [
    "svg",
    "diagram-flowchart",
    "diagram-class",
] }
"""
        manifest, error = self.qa.parse_manifest(cargo)
        self.assertEqual(error, "")
        features = self.qa.dependency_features(manifest, "merman")
        self.assertEqual(
            self.qa.diagram_features(features),
            {"flowchart", "class"},
        )

    def test_repository_manifest_declares_the_expected_mermaid_families(self) -> None:
        manifest, error = self.qa.parse_manifest((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
        self.assertEqual(error, "")
        diagrams = self.qa.diagram_features(self.qa.dependency_features(manifest, "merman"))
        self.assertTrue(
            {
                "flowchart",
                "sequence",
                "class",
                "state",
                "er",
                "gantt",
                "pie",
                "mindmap",
                "git-graph",
                "timeline",
                "quadrant-chart",
                "xychart",
                "journey",
                "sankey",
                "block",
                "packet",
            }.issubset(diagrams)
        )

    def test_cli_fixtures_cover_every_expected_mermaid_family(self) -> None:
        expected = {
            "flowchart",
            "sequence",
            "class",
            "state",
            "er",
            "gantt",
            "pie",
            "mindmap",
            "git-graph",
            "timeline",
            "quadrant-chart",
            "xychart",
            "journey",
            "sankey",
            "block",
            "packet",
        }
        self.assertEqual(set(self.qa.MERMAID_FAMILIES), expected)
        self.assertEqual(len(self.qa.MERMAID_CASES), len(expected))
        self.assertEqual(
            len({family for family, _, _ in self.qa.MERMAID_CASES}),
            len(self.qa.MERMAID_CASES),
        )
        self.assertTrue(all(source.strip() for _, source, _ in self.qa.MERMAID_CASES))
        self.assertTrue(all(marker for _, _, marker in self.qa.MERMAID_CASES))

    def test_rgb_structure_rejects_truncated_pdf_images(self) -> None:
        with self.assertRaises(ValueError):
            self.qa.rgb_image_structure(2, 2, b"\xff" * 11)
        structure = self.qa.rgb_image_structure(
            2,
            2,
            b"\xff\xff\xff" + b"\x00\x00\x00" + b"\xff\xff\xff" + b"\x00\x00\x00",
        )
        self.assertEqual(structure["sampled"], 4)
        self.assertAlmostEqual(structure["nonwhite_ratio"], 0.5)
        self.assertEqual(structure["colors"], 2)

    def test_mermaid_svg_text_helper_handles_nested_tspans(self) -> None:
        payload = (
            b'<svg><text><tspan>Long</tspan><tspan> history</tspan></text></svg>'
        )
        self.assertEqual(self.qa.svg_text_content(payload), "Long history")

    def test_smoke_marker_requires_each_named_capability(self) -> None:
        marker = (
            "Inkling: tri-view source-line continuity, real Reader layout/frame retention, "
            "document switches, cross-view selection/undo, folds, exact mode fallback, "
            "atomic save, recovery state, workspace scan/search passed; "
            "no global recovery writes"
        )
        self.assertEqual(self.qa.smoke_success_marker(marker), marker)
        for required, replacement in (
            ("tri-view", "source"),
            ("Reader", "Preview"),
            ("undo", "redo"),
            ("recovery state", "session state"),
            ("save", "write"),
            ("scan/search", "search"),
        ):
            with self.subTest(required=required):
                self.assertIsNone(
                    self.qa.smoke_success_marker(marker.replace(required, replacement))
                )
        self.assertIsNone(self.qa.smoke_success_marker("ok"))

    def test_workspace_probe_requires_write_and_restore_runtime_tests(self) -> None:
        names = set(self.qa.WORKSPACE_CAPABILITY_TESTS)
        self.assertIn("file_actions_are_no_clobber_and_move_reversibly", names)
        self.assertIn("session_restore_round_trip", names)
        self.assertIn("multi_document_recovery_is_atomic", names)
        self.assertNotIn("pub fn write_draft", names)
        self.assertNotIn("pub fn restore_trash", names)

    def test_zero_gap_report_is_explicitly_scope_limited(self) -> None:
        original_findings = self.qa.FINDINGS
        try:
            with tempfile.TemporaryDirectory() as directory:
                findings = Path(directory) / "qa-findings.md"
                self.qa.FINDINGS = findings
                results = [
                    self.qa.Result(
                        "PASS",
                        "P0",
                        self.qa.WORKSPACE_CAPABILITY,
                        "runtime filesystem tests passed",
                    )
                ]
                self.qa.write_findings(results, [], SimpleNamespace())
                report = findings.read_text(encoding="utf-8")

                failed = results + [
                    self.qa.Result("FAIL", "P0", "synthetic regression", "must not be confirmed")
                ]
                self.qa.write_findings(failed, [], SimpleNamespace())
                failed_report = findings.read_text(encoding="utf-8")
        finally:
            self.qa.FINDINGS = original_findings
        self.assertIn("zero monitored gaps", report)
        self.assertIn("Windows/Linux", report)
        self.assertIn("产品范围之外", report)
        self.assertIn("当前平台", report)
        self.assertIn("人工交互", report)
        self.assertIn("不能解读为功能已完成", failed_report)

    def test_malformed_manifest_is_reported_instead_of_guessed(self) -> None:
        manifest, error = self.qa.parse_manifest('[dependencies]\nmerman = { features = [')
        self.assertIsNone(manifest)
        self.assertIn("not valid TOML", error)


class HarnessDependencyTests(unittest.TestCase):
    def test_offscreen_harnesses_mirror_the_product_macos_graph(self) -> None:
        product = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
        product_macos = product["target"]['cfg(target_os = "macos")']["dependencies"]
        for harness in ("editor-harness", "table-harness", "workspace-harness"):
            path = ROOT / "tests" / "qa" / harness / "Cargo.toml"
            manifest = tomllib.loads(path.read_text(encoding="utf-8"))
            self.assertEqual(manifest["target"]["cfg(target_os = \"macos\")"]["dependencies"], product_macos)

    def test_table_and_workspace_locks_resolve_the_macos_dependencies(self) -> None:
        for harness in ("table-harness", "workspace-harness"):
            lock = tomllib.loads((ROOT / "tests" / "qa" / harness / "Cargo.lock").read_text(encoding="utf-8"))
            packages = {package["name"] for package in lock["package"]}
            self.assertIn("objc2", packages)
            self.assertIn("objc2-foundation", packages)
            self.assertIn("block2", packages)



if __name__ == "__main__":
    unittest.main()
