from __future__ import annotations

import copy
import sys
import tempfile
import tomllib
import unittest
import zlib
from pathlib import Path
from types import SimpleNamespace

sys.path.insert(0, str(Path(__file__).resolve().parent))

from lib.checker import load_module

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "check-full-integration.py"


def load_qa_module():
    return load_module("inkling_qa_integration", SCRIPT)


def pdf_image_object(
    width: int,
    height: int,
    colorspace: bytes,
    pixels: bytes,
    *,
    smask: int | None = None,
    compress: bool = True,
) -> bytes:
    dictionary = (
        b"<< /Type /XObject /Subtype /Image /Width %d /Height %d "
        b"/ColorSpace /%s /BitsPerComponent 8 "
        % (width, height, colorspace)
    )
    if smask is not None:
        dictionary += b"/SMask %d 0 R " % smask
    dictionary += b"/Filter /FlateDecode "
    dictionary += b">>\n"
    payload = zlib.compress(pixels) if compress else pixels
    return dictionary + b"stream\n" + payload + b"\nendstream"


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

    def test_composite_rgb_on_white_matches_pdf_alpha_formula(self) -> None:
        rgb = bytes([0, 0, 0, 10, 20, 30, 200, 100, 50, 255, 255, 255])
        alpha = bytes([0, 128, 255, 255])
        composited = self.qa.composite_rgb_on_white(rgb, alpha)
        self.assertEqual(composited[:3], b"\xff\xff\xff")
        self.assertEqual(composited[3:6], bytes([132, 137, 142]))
        self.assertEqual(composited[6:9], b"\xc8\x64\x32")
        self.assertEqual(composited[9:12], b"\xff\xff\xff")
        with self.assertRaises(ValueError):
            self.qa.composite_rgb_on_white(rgb, b"\x00\x00")

    def test_rgb_structure_ignores_transparent_black_without_smask(self) -> None:
        rgb = b"\x00\x00\x00" * 4
        structure = self.qa.rgb_image_structure(2, 2, rgb)
        self.assertAlmostEqual(structure["nonwhite_ratio"], 1.0)
        self.assertEqual(structure["colors"], 1)

    def test_rgb_structure_composites_smask_over_white(self) -> None:
        rgb = b"\x00\x00\x00" * 4
        alpha = bytes([0, 255, 0, 255])
        structure = self.qa.rgb_image_structure(2, 2, rgb, alpha)
        self.assertAlmostEqual(structure["nonwhite_ratio"], 0.5)
        self.assertEqual(structure["colors"], 2)
        with self.assertRaises(ValueError):
            self.qa.rgb_image_structure(2, 2, rgb, b"\x00")

    def test_pdf_rgb_image_data_decodes_smask_and_keeps_raw_rgb(self) -> None:
        rgb = bytes([0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255])
        alpha = bytes([0, 255, 0, 255])
        objects = {
            1: pdf_image_object(2, 2, b"DeviceRGB", rgb, smask=2),
            2: pdf_image_object(2, 2, b"DeviceGray", alpha),
        }
        images = self.qa.pdf_rgb_image_data(objects)
        self.assertEqual(len(images), 1)
        self.assertEqual(images[0]["object"], 1)
        self.assertEqual(images[0]["rgb"], rgb)
        self.assertEqual(images[0]["alpha"], alpha)
        structure = self.qa.rgb_image_structure(2, 2, images[0]["rgb"], images[0]["alpha"])
        self.assertAlmostEqual(structure["nonwhite_ratio"], 0.5)
        self.assertEqual(structure["colors"], 3)

    def test_pdf_rgb_image_data_without_smask_keeps_legacy_path(self) -> None:
        rgb = b"\xff\xff\xff" + b"\x00\x00\x00" + b"\xff\xff\xff" + b"\x00\x00\x00"
        objects = {1: pdf_image_object(2, 2, b"DeviceRGB", rgb)}
        images = self.qa.pdf_rgb_image_data(objects)
        self.assertEqual(len(images), 1)
        self.assertIsNone(images[0]["alpha"])
        structure = self.qa.rgb_image_structure(2, 2, images[0]["rgb"], images[0]["alpha"])
        self.assertAlmostEqual(structure["nonwhite_ratio"], 0.5)
        self.assertEqual(structure["colors"], 2)

    def test_pdf_rgb_image_data_rejects_malformed_smask(self) -> None:
        objects = {
            1: pdf_image_object(2, 2, b"DeviceRGB", b"\x00\x00\x00" * 4, smask=2),
            2: pdf_image_object(2, 2, b"DeviceGray", b"\x00\x00\x00"),
        }
        with self.assertRaisesRegex(ValueError, "alpha length"):
            self.qa.pdf_rgb_image_data(objects)
        objects[2] = pdf_image_object(2, 2, b"DeviceRGB", b"\xff" * 4)
        with self.assertRaisesRegex(ValueError, "not DeviceGray"):
            self.qa.pdf_rgb_image_data(objects)

    def test_transparent_background_with_colored_figure_passes_structure_gate(self) -> None:
        width, height = 64, 40
        rgb = bytearray(width * height * 3)
        alpha = bytearray(width * height)
        palette = [
            (31, 119, 180),
            (255, 127, 14),
            (44, 160, 44),
            (214, 39, 40),
            (148, 103, 189),
            (140, 86, 75),
            (227, 119, 194),
            (127, 127, 127),
        ]
        for y in range(10, 30):
            for x in range(20, 44):
                pixel = y * width + x
                red, green, blue = palette[(x - 20) // 3]
                rgb[pixel * 3 : pixel * 3 + 3] = bytes([red, green, blue])
                alpha[pixel] = 255
        structure = self.qa.rgb_image_structure(width, height, bytes(rgb), bytes(alpha))
        ratio = float(structure["nonwhite_ratio"])
        self.assertGreaterEqual(ratio, 0.01)
        self.assertLessEqual(ratio, 0.99)
        self.assertGreaterEqual(int(structure["colors"]), 8)
        raw = self.qa.rgb_image_structure(width, height, bytes(rgb))
        self.assertGreaterEqual(float(raw["nonwhite_ratio"]), 0.99)
        self.assertEqual(int(raw["colors"]), 9)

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

    def test_workspace_harness_lock_covers_its_top_level_dependencies(self) -> None:
        harness = ROOT / "tests" / "qa" / "workspace-harness"
        manifest = tomllib.loads((harness / "Cargo.toml").read_text(encoding="utf-8"))
        lock = tomllib.loads((harness / "Cargo.lock").read_text(encoding="utf-8"))
        declared = set(manifest.get("dependencies", {}))
        for target in manifest.get("target", {}).values():
            declared.update(target.get("dependencies", {}))
        root_package = next(
            package
            for package in lock["package"]
            if package["name"] == manifest["package"]["name"]
        )
        # Cargo writes "name" or "name version" when several versions exist.
        locked = {entry.split()[0] for entry in root_package.get("dependencies", [])}
        self.assertLessEqual(
            declared,
            locked,
            f"harness Cargo.toml dependencies missing from Cargo.lock: {sorted(declared - locked)}",
        )

    def test_workspace_harness_lock_matches_the_root_resolution(self) -> None:
        harness_lock, root_lock = load_workspace_harness_locks()
        self.assertEqual(lock_drift(harness_lock, root_lock), [])

    def test_workspace_harness_lock_audit_detects_resolution_drift(self) -> None:
        harness_lock, root_lock = load_workspace_harness_locks()
        self.assertEqual(lock_drift(harness_lock, root_lock), [])

        version_drift = copy.deepcopy(harness_lock)
        registry_package = next(
            package for package in version_drift["package"] if "source" in package
        )
        registry_package["version"] = "0.0.0-version-drift"
        problems = lock_drift(version_drift, root_lock)
        self.assertTrue(
            any(registry_package["name"] in problem for problem in problems),
            problems,
        )

        checksum_drift = copy.deepcopy(harness_lock)
        checksum_package = next(
            package for package in checksum_drift["package"] if package.get("checksum")
        )
        checksum_package["checksum"] = "0" * 64
        problems = lock_drift(checksum_drift, root_lock)
        self.assertTrue(
            any(checksum_package["name"] in problem and "checksum" in problem for problem in problems),
            problems,
        )

        extra_package = copy.deepcopy(harness_lock)
        extra_package["package"].append(
            {
                "name": "made-up-drift",
                "version": "9.9.9",
                "source": "registry+https://github.com/rust-lang/crates.io-index",
                "checksum": "f" * 64,
            }
        )
        problems = lock_drift(extra_package, root_lock)
        self.assertTrue(any("made-up-drift" in problem for problem in problems), problems)


def load_workspace_harness_locks() -> tuple[dict, dict]:
    harness = ROOT / "tests" / "qa" / "workspace-harness"
    harness_lock = tomllib.loads((harness / "Cargo.lock").read_text(encoding="utf-8"))
    root_lock = tomllib.loads((ROOT / "Cargo.lock").read_text(encoding="utf-8"))
    return harness_lock, root_lock


def lock_drift(harness_lock: dict, root_lock: dict) -> list[str]:
    """Compare every resolved harness package with the root Cargo.lock.

    Name-only comparison cannot detect a harness pinning an older compatible
    version or a different registry checksum. Registry packages are matched by
    ``(name, version)`` and their checksum is compared whenever the root lock
    records one. The harness root itself has no ``source`` and is skipped.
    """
    root_packages = {
        (package["name"], package["version"]): package
        for package in root_lock.get("package", [])
    }
    problems: list[str] = []
    for package in harness_lock.get("package", []):
        if "source" not in package:
            continue
        key = (package["name"], package["version"])
        expected = root_packages.get(key)
        if expected is None:
            problems.append(
                f"{package['name']} {package['version']} is absent from the root Cargo.lock"
            )
            continue
        expected_checksum = expected.get("checksum")
        actual_checksum = package.get("checksum")
        if expected_checksum is not None and actual_checksum != expected_checksum:
            problems.append(
                f"{package['name']} {package['version']} checksum {actual_checksum!r} "
                f"does not match the root Cargo.lock checksum {expected_checksum!r}"
            )
        elif expected_checksum is None and actual_checksum is not None:
            problems.append(
                f"{package['name']} {package['version']} has a harness checksum but the "
                "root Cargo.lock records none"
            )
    return problems


if __name__ == "__main__":
    unittest.main()
