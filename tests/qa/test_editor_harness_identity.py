from __future__ import annotations

import importlib.util
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "check-full-integration.py"
MANIFEST = """[package]
name = "inkling-qa-editor"
version = "0.1.0"
edition = "2024"
publish = false

[workspace]

[dependencies]
gpui = "0.1"
"""


def load_qa_module():
    spec = importlib.util.spec_from_file_location("inkling_qa_integration_identity", SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


class EditorHarnessIdentityTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.qa = load_qa_module()

    @staticmethod
    def crate(parent: Path, name: str) -> Path:
        crate = parent / name
        (crate / "src").mkdir(parents=True)
        (crate / "tests").mkdir()
        (crate / "Cargo.toml").write_text(MANIFEST, encoding="utf-8")
        (crate / "src" / "lib.rs").write_text("pub mod editor;\n", encoding="utf-8")
        (crate / "tests" / "probe.rs").write_text("use inkling_qa_editor::editor;\n", encoding="utf-8")
        return crate

    def test_identity_tracks_contents_and_keeps_the_library_import(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            parent = Path(temporary)
            first = self.crate(parent, "first")
            second = self.crate(parent, "second")
            package = self.qa.set_editor_harness_identity(first)
            self.assertEqual(self.qa.set_editor_harness_identity(second), package)

            third = self.crate(parent, "third")
            (third / "tests" / "probe.rs").write_text("// changed test content\n", encoding="utf-8")
            changed = self.qa.set_editor_harness_identity(third)
            self.assertNotEqual(changed, package)

            manifest = self.qa.tomllib.loads((third / "Cargo.toml").read_text(encoding="utf-8"))
            self.assertEqual(manifest["package"]["name"], changed)
            self.assertEqual(manifest["lib"], {"name": "inkling_qa_editor", "path": "src/lib.rs"})


if __name__ == "__main__":
    unittest.main()
