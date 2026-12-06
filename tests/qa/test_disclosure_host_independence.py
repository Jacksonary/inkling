"""Exercise Cargo's host-conditioned build graph without compiling crates."""

from __future__ import annotations

import os
import runpy
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
GENERATOR = runpy.run_path(str(ROOT / "scripts/generate-third-party-notices.py"))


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


if __name__ == "__main__":
    unittest.main()
