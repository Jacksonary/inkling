"""Load a ``scripts/*.py`` checker as an importable module.

Every QA test used to repeat the same ``spec_from_file_location`` dance. The
scripts have hyphenated filenames, so a normal import cannot reach them.
"""

from __future__ import annotations

import importlib.util
import sys
from pathlib import Path
from types import ModuleType


def load_module(
    name: str,
    path: Path,
    *,
    add_script_dir: bool = False,
) -> ModuleType:
    """Execute ``path`` as module ``name`` and register it in ``sys.modules``.

    ``add_script_dir`` temporarily puts the script's directory on ``sys.path``
    for checkers that import sibling modules by their bare name (for example
    ``prepare-release.py`` imports ``release_gitee``). The directory is removed
    again afterwards so unrelated tests do not inherit the path entry.
    """

    script_dir = str(path.parent)
    inserted = False
    if add_script_dir:
        sys.path.insert(0, script_dir)
        inserted = True
    try:
        spec = importlib.util.spec_from_file_location(name, path)
        if spec is None or spec.loader is None:
            raise ImportError(f"cannot load {path} as module {name!r}")
        module = importlib.util.module_from_spec(spec)
        sys.modules[name] = module
        spec.loader.exec_module(module)
        return module
    finally:
        if inserted:
            sys.path.remove(script_dir)
