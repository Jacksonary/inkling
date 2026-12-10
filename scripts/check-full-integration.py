#!/usr/bin/env python3
"""Headless release acceptance for Inkling.

The runner uses only repository sources plus disposable temporary directories.
It never needs `target/full` scratch crates, never touches INKLING_DATA_DIR,
and never writes into an application workspace.

The default run builds the release binary, runs source invariants, the
full-demo fixture check, the pure table probe, the production workspace's
filesystem capability tests, and the actual CLI HTML/PDF export path into a
temporary directory. It exports all 16 manifest Mermaid families separately,
requiring embedded native SVG in HTML and structured RGB raster images in PDF
with no raw fallback. It inspects HTML safety and local assets, then checks PDF
pages, selectable text, code token colors, embedded fonts, and images with a
built-in parser. Poppler is used as an independent cross-check when installed.

`--quick` skips the product release binary and its CLI exports. It still runs
the table, syntax, and workspace harnesses. Combining it with `--perf` runs the
disposable offscreen editor, task, large-table, and performance harness without
running the product release build or packaging graph. The disposable editor
harness lock is seeded from the reviewed root pins; offline resolution is
preferred, and a single online retry of the same command keeps every root pin
when the local index is stale or incomplete:

  python3 scripts/check-full-integration.py --quick --perf

Optional probes:
  --exports-only
           verify the full CLI HTML/PDF/Mermaid export suite against the
           existing release binary; implies --no-build, fails if that binary
           is missing or older than the product sources, and skips fixture,
           harness, performance, parity, and GUI probes
  --perf   run the release-profile disposable GPUI editor/performance harness
  --smoke  run the real `inkling --smoke-test` GUI self-check
  --all    both of the above

Known, agreed MarkText parity gaps are reported as GAP instead of failing the
run; use --strict-parity to fail on them. The findings report is rewritten at
`target/parity/qa-findings.md`.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import html as html_lib
import json
import os
import platform
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import time
import tomllib
import zlib
from dataclasses import dataclass, field
from pathlib import Path
from typing import Iterable

sys.path.insert(0, str(Path(__file__).resolve().parent))

from dist_common import source_manifest_sha256  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent
TESTS = ROOT / "tests" / "qa"
EDITOR_HARNESS = TESTS / "editor-harness"
TABLE_HARNESS = TESTS / "table-harness"
RENDERING_HARNESS = TESTS / "rendering-harness"
WORKSPACE_HARNESS = TESTS / "workspace-harness"
FINDINGS = ROOT / "target" / "parity" / "qa-findings.md"
CARGO_HOME = Path(os.environ.get("INKLING_QA_CARGO_HOME", ROOT / "target" / "cargo-home"))


def resolve_cargo_target(
    environ: dict[str, str] | None = None, root: Path | None = None
) -> Path:
    """Resolve the Cargo target directory this run must inspect.

    Priority is deliberate: the QA-specific override wins, then the standard
    ``CARGO_TARGET_DIR`` a developer or CI may have configured, then
    ``<root>/target``. A relative value is resolved against the repository
    root, which is also the working directory passed to every Cargo command.
    """

    environ = os.environ if environ is None else environ
    root = ROOT if root is None else root
    configured = environ.get("INKLING_QA_CARGO_TARGET")
    if configured is None:
        configured = environ.get("CARGO_TARGET_DIR")
    path = Path(configured).expanduser() if configured else Path("target")
    return path if path.is_absolute() else root / path


CARGO_TARGET = resolve_cargo_target()


def resolve_cargo_binary(
    environ: dict[str, str] | None = None, root: Path | None = None
) -> Path:
    """Resolve the release executable Cargo produces for this environment.

    Cargo writes a cross-compiled artifact under ``<target-dir>/<triple>/
    release`` when ``CARGO_BUILD_TARGET`` is set. The three bundle scripts use
    the same layout, so the exports-only freshness gate and identity recorder
    must inspect the binary that was actually built instead of the host
    ``release`` path.
    """

    environ = os.environ if environ is None else environ
    target = resolve_cargo_target(environ, root)
    build_target = environ.get("CARGO_BUILD_TARGET", "").strip()
    if build_target:
        target = target / build_target
    return target / "release" / ("inkling.exe" if os.name == "nt" else "inkling")


BINARY = resolve_cargo_binary()
BUILD_IDENTITY_SUFFIX = ".build-identity.json"
BUILD_IDENTITY_SCHEMA = "inkling-build-identity/v1"
COMPILED_PROFILE_RE = re.compile(
    rb"INKLING_COMPILED_PROFILE_V1;profile=([A-Za-z0-9_-]+)"
    rb";opt_level=([A-Za-z0-9._-]+);debug=([A-Za-z]+)"
)

STATUSES = ("PASS", "FAIL", "SKIP", "GAP")
PRIORITIES = {"P0": 0, "P1": 1, "P2": 2}

HTML_SAFE_INLINE = "HTML renders balanced safe inline markup"
HTML_SAFE_ANCHOR = "HTML preserves an isolated safe anchor"
HTML_RAW_BLOCK = "HTML safe raw block probe"
HTML_DISABLED = "HTML export respects the document's raw HTML setting"
HTML_MERMAID = "HTML renders Mermaid fences as native SVG data"
MERMAID_CLI_PREFIX = "CLI Mermaid family export: "
MERMAID_CLI_SUMMARY = "CLI Mermaid family export"
WORKSPACE_CAPABILITY = "workspace filesystem write/restore capabilities"
OFFSCREEN_ACCEPTANCE = "offscreen GPUI editor and 50,000-row table acceptance"

# These sources mirror the production graphics tests. Keeping them here makes
# the acceptance run exercise the same representative syntax through the real
# CLI instead of treating manifest feature names as delivery evidence.
MERMAID_CASES: tuple[tuple[str, str, str], ...] = (
    ("flowchart", "flowchart TD\n  A[Start] --> B{Wide?}\n  B -->|yes| C[Ship]", "Wide?"),
    ("sequence", "sequenceDiagram\n  A->>B: Ping", "Ping"),
    (
        "class",
        "classDiagram\nclass Note {\n +String title\n +save()\n}\nNote <|-- Draft",
        "Draft",
    ),
    ("state", "stateDiagram-v2\n[*] --> Draft\nDraft --> Saved\nSaved --> [*]", "Saved"),
    ("er", "erDiagram\nNOTE ||--o{ TAG : has\nNOTE { string title }", "TAG"),
    (
        "gantt",
        "gantt\n  title Offline schedule\n  dateFormat YYYY-MM-DD\n"
        "  section Render\n  Native :active, a1, 2026-01-01, 2d\n"
        "  PDF :a2, after a1, 3d",
        "Offline schedule",
    ),
    ("pie", 'pie title Pets\n  "Dogs": 386\n  "Cats": 85\n  "Rats": 15', "Pets"),
    (
        "mindmap",
        "mindmap\n  root((mindmap))\n    Origins\n      Long history\n"
        "    Research\n      Effectiveness",
        "Origins",
    ),
    (
        "git-graph",
        'gitGraph\n  commit id: "A"\n  branch develop\n  checkout develop\n'
        '  commit id: "B"\n  checkout main\n  merge develop',
        "develop",
    ),
    ("timeline", "timeline\n  title Release history\n  2023 : Launch\n  2024 : Growth", "Release history"),
    (
        "quadrant-chart",
        "quadrantChart\n  title Reach and engagement\n  x-axis Low --> High\n"
        "  y-axis Low --> High\n  quadrant-1 Expand\n  quadrant-2 Promote\n"
        "  quadrant-3 Re-evaluate\n  quadrant-4 Improve\n  Campaign A: [0.3, 0.6]",
        "Reach and engagement",
    ),
    (
        "xychart",
        'xychart-beta\n  title Sales\n  x-axis [jan, feb, mar]\n'
        '  y-axis "Revenue" 0 --> 100\n  bar [20, 50, 80]\n  line [30, 60, 90]',
        "Sales",
    ),
    (
        "journey",
        "journey\n  title My working day\n  section Work\n    Wake up: 5: Me\n    Write code: 4: Me",
        "My working day",
    ),
    ("sankey", "sankey-beta\n\nSource,Target,10\nA,B,5", "Source 10"),
    ("block", 'block-beta\n  columns 2\n  a["Start"] b["Render"]\n  a --> b', "Render"),
    ("packet", 'packet-beta\n  0-7: "Source"\n  8-15: "Destination"', "Destination"),
)
MERMAID_FAMILIES = tuple(family for family, _, _ in MERMAID_CASES)
PDF_SYNTAX_COLORS = "PDF exported code uses syntax token colors"
SYNTAX_LEXER_PROBE = "syntax lexer source probe"
ANSI_ESCAPE_RE = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")


@dataclass
class Result:
    status: str
    priority: str
    name: str
    detail: str = ""
    metrics: list[str] = field(default_factory=list)

    def __post_init__(self) -> None:
        assert self.status in STATUSES, self.status


def read_source(relative: str) -> str:
    return (ROOT / relative).read_text(encoding="utf-8")


def rust_function_body(source: str, signature: str) -> str | None:
    """Return a Rust function body by matching the outer braces.

    ``signature`` ends at the opening parenthesis, for example
    ``"fn selection_range("``. Braces inside strings, char literals, and
    comments are ignored so a future refactor cannot silently widen the slice.
    Returns ``None`` when the signature is absent or the braces do not balance.
    """
    start = source.find(signature)
    if start < 0:
        return None
    opening = source.find("{", start + len(signature))
    if opening < 0:
        return None
    depth = 0
    index = opening
    state = "code"
    block_depth = 0
    while index < len(source):
        char = source[index]
        following = source[index + 1] if index + 1 < len(source) else ""
        if state == "code":
            if char == "/" and following == "/":
                state = "line-comment"
                index += 2
                continue
            if char == "/" and following == "*":
                state = "block-comment"
                block_depth = 1
                index += 2
                continue
            if char == '"':
                state = "string"
                index += 1
                continue
            if char == "'":
                # Only treat an apostrophe as a char literal when it closes
                # soon; otherwise it is a lifetime or loop label.
                if following == "\\":
                    end = index + 2
                    while end < len(source) and source[end] not in "'\n":
                        end += 1
                    if end < len(source) and source[end] == "'":
                        index = end + 1
                        continue
                elif index + 2 < len(source) and source[index + 2] == "'":
                    index += 3
                    continue
                index += 1
                continue
            if char == "{":
                depth += 1
            elif char == "}":
                depth -= 1
                if depth == 0:
                    return source[opening + 1 : index]
            index += 1
        elif state == "line-comment":
            if char == "\n":
                state = "code"
            index += 1
        elif state == "block-comment":
            if char == "/" and following == "*":
                block_depth += 1
                index += 2
                continue
            if char == "*" and following == "/":
                block_depth -= 1
                index += 2
                if block_depth == 0:
                    state = "code"
                continue
            index += 1
        elif state == "string":
            if char == "\\":
                index += 2
                continue
            if char == '"':
                state = "code"
            index += 1
        else:  # pragma: no cover - defensive; the state machine is closed above
            return None
    return None


def parse_manifest(cargo: str) -> tuple[dict[str, object] | None, str]:
    """Parse Cargo.toml as TOML so multiline arrays are read structurally."""
    try:
        manifest = tomllib.loads(cargo)
    except tomllib.TOMLDecodeError as error:
        return None, f"Cargo.toml is not valid TOML: {error}"
    if not isinstance(manifest, dict):
        return None, "Cargo.toml did not parse to a table"
    return manifest, ""


def dependency_features(manifest: dict[str, object] | None, package: str) -> set[str]:
    if manifest is None:
        return set()
    dependencies = manifest.get("dependencies")
    if not isinstance(dependencies, dict):
        return set()
    spec = dependencies.get(package)
    if not isinstance(spec, dict):
        return set()
    features = spec.get("features")
    if not isinstance(features, list):
        return set()
    return {feature for feature in features if isinstance(feature, str)}


def diagram_features(features: Iterable[str]) -> set[str]:
    return {
        match.group(1)
        for feature in features
        if (match := re.fullmatch(r"diagram-([a-z0-9-]+)", feature))
    }


def run(
    cmd: list[str],
    *,
    cwd: Path = ROOT,
    env: dict[str, str] | None = None,
    timeout: int | float | None = None,
) -> subprocess.CompletedProcess[str]:
    merged = os.environ.copy()
    merged["CARGO_HOME"] = str(CARGO_HOME)
    if env:
        merged.update(env)
    try:
        return subprocess.run(
            cmd,
            cwd=cwd,
            env=merged,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            timeout=timeout,
        )
    except subprocess.TimeoutExpired as error:
        output = error.stdout or ""
        if isinstance(output, bytes):
            output = output.decode("utf-8", "replace")
        return subprocess.CompletedProcess(
            cmd,
            124,
            stdout=output + f"\nTIMEOUT after {timeout}s\n",
        )


def last_lines(text: str, count: int) -> str:
    lines = [line for line in text.strip().splitlines() if line.strip()]
    return "\n".join(lines[-count:])


def strip_ansi(text: str) -> str:
    return ANSI_ESCAPE_RE.sub("", text)


CARGO_CACHE_MISS_MARKERS = (
    "no matching package",
    "failed to download",
    "attempting to make an HTTP request",
    "perhaps a crate was updated",
    "because it is offline",
    "failed to load source",
)


def cargo_cache_missed(output: str) -> bool:
    return any(marker in output for marker in CARGO_CACHE_MISS_MARKERS)


def cargo_args(args: list[str], *, locked: bool, offline: bool) -> list[str]:
    """Insert repeatability flags before Cargo's `--` test-runner separator."""
    command = list(args)
    flags: list[str] = []
    if locked and "--locked" not in command:
        flags.append("--locked")
    if offline and "--offline" not in command:
        flags.append("--offline")
    if "--" in command:
        separator = command.index("--")
        command[separator:separator] = flags
    else:
        command.extend(flags)
    return command


def cargo_run(
    args: list[str],
    *,
    timeout: int | float | None = None,
    network_fallback: bool = True,
    target_dir: Path | None = None,
    locked: bool = True,
) -> tuple[subprocess.CompletedProcess[str], str]:
    """Run Cargo with its lockfile offline first, retrying an incomplete cache."""
    env = {"CARGO_TARGET_DIR": str(target_dir or CARGO_TARGET)}
    offline_args = cargo_args(args, locked=locked, offline=True)
    proc = run(["cargo", *offline_args], env=env, timeout=timeout)
    note = ""
    if proc.returncode != 0 and network_fallback and cargo_cache_missed(proc.stdout):
        retry = run(
            ["cargo", *cargo_args(args, locked=locked, offline=False)],
            env=env,
            timeout=timeout,
        )
        if retry.returncode == 0:
            return retry, "offline cache was incomplete; built with network access"
        return retry, "offline cache was incomplete; network retry also failed"
    return proc, note


def _lock_registry_pins(path: Path) -> dict[tuple[str, str], tuple[str, str]]:
    """Return registry package identity -> (source, checksum) from a lockfile."""
    lock = tomllib.loads(path.read_text(encoding="utf-8"))
    packages = lock.get("package")
    if not isinstance(packages, list):
        raise ValueError(f"{path} has no package array")
    pins: dict[tuple[str, str], tuple[str, str]] = {}
    for package in packages:
        if not isinstance(package, dict):
            raise ValueError(f"{path} has a malformed package entry")
        source = package.get("source")
        if not isinstance(source, str):
            continue
        name = package.get("name")
        version = package.get("version")
        checksum = package.get("checksum")
        if not all(isinstance(value, str) for value in (name, version, checksum)):
            raise ValueError(f"{path} has an incomplete registry package entry")
        key = (name, version)
        if key in pins:
            raise ValueError(f"{path} contains duplicate registry package {name} {version}")
        pins[key] = (source, checksum)
    return pins


def root_lock_pin_problem(harness_lock: Path) -> str:
    """Require every registry package in a harness lock to match the root lock."""
    try:
        harness = _lock_registry_pins(harness_lock)
        root = _lock_registry_pins(ROOT / "Cargo.lock")
    except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError, ValueError) as error:
        return f"could not compare lock graphs: {error}"
    mismatches: list[str] = []
    for (name, version), pin in sorted(harness.items()):
        root_pin = root.get((name, version))
        if root_pin != pin:
            found = "missing" if root_pin is None else f"{root_pin[1][:12]}@{version}"
            mismatches.append(f"{name}: {found}, harness={pin[1][:12]}@{version}")
    return "; ".join(mismatches)


def prepare_root_pinned_harness_lock(
    crate: Path,
    *,
    timeout: int | float | None,
) -> tuple[subprocess.CompletedProcess[str], str]:
    """Seed a standalone fixture lock from the reviewed root lock.

    Table and workspace fixtures are independent Cargo packages, so their top
    package entry differs from `inkling`. Their registry package graph is still
    a subset of the reviewed root graph: seed the root lock, resolve against it,
    then reject every package version/checksum that is absent from or differs
    from the root graph. The actual harness build keeps its existing online
    fallback; only lock selection is pinned here.

    Resolution deliberately uses `cargo metadata` rather than
    `cargo generate-lockfile`: the latter re-resolves the whole graph and
    rejects yanked releases such as `serde_core 1.0.229`, although a yanked
    version stays valid while it is already pinned in the lock. Without
    `--locked`, `cargo metadata` preserves the copied root pins (yanked ones
    included) and only adds the fixture package entries and dependencies
    missing from the root graph.

    Any offline failure retries once with the same arguments minus `--offline`:
    a stale or partially mirrored sparse index can reject a pinned version for
    reasons that do not appear in Cargo's error text, so matching cache-miss
    wording would silently turn a recoverable run into a failure.
    """
    manifest = crate / "Cargo.toml"
    lock = crate / "Cargo.lock"
    root_lock = ROOT / "Cargo.lock"
    shutil.copy2(root_lock, lock)
    env = {"CARGO_TARGET_DIR": str(CARGO_TARGET)}
    offline_args = [
        "cargo",
        "metadata",
        "--manifest-path",
        str(manifest),
        "--offline",
        "--format-version",
        "1",
    ]
    generated = run(offline_args, env=env, timeout=timeout)
    generation = "offline"
    seed_online = False
    if generated.returncode != 0:
        # Preserve normal online CI when the sparse index is stale or not
        # cached. The root lock is already present, so this fallback resolves
        # from reviewed pins instead of selecting arbitrary latest versions.
        seed_online = True
        generated = run(
            [argument for argument in offline_args if argument != "--offline"],
            env=env,
            timeout=timeout,
        )
        generation = "online-from-root-seed"
    if generated.returncode != 0:
        note = (
            "harness lock state=FAIL; reason=root-lock-seed-generation-failed; "
            f"generation={generation}; "
            f"network_fallback={'lock-seed-online' if seed_online else 'none'}"
        )
        return generated, note

    problem = root_lock_pin_problem(lock)
    if problem:
        failure = subprocess.CompletedProcess(
            generated.args,
            101,
            stdout=f"root-lock graph mismatch after seed: {problem}\n",
        )
        return failure, (
            "harness lock state=FAIL; reason=root-lock-graph-mismatch; "
            f"generation={generation}; "
            f"network_fallback={'lock-seed-online' if seed_online else 'none'}; {problem}"
        )

    offline_metadata_args = [
        "cargo",
        "metadata",
        "--manifest-path",
        str(manifest),
        "--locked",
        "--offline",
        "--format-version",
        "1",
    ]
    metadata = run(offline_metadata_args, env=env, timeout=timeout)
    metadata_state = "pass"
    metadata_online = False
    if metadata.returncode != 0:
        # An online seed can leave the local index (and the lock it produced)
        # valid while a strictly offline re-read still fails; retry the locked
        # proof once without `--offline` before declaring the lock unusable.
        metadata_online = True
        metadata = run(
            [argument for argument in offline_metadata_args if argument != "--offline"],
            env=env,
            timeout=timeout,
        )
        if metadata.returncode == 0:
            metadata_state = "online-retry"
    if metadata.returncode != 0 and cargo_cache_missed(metadata.stdout):
        # Lock identity is already proven by the exact root-pin comparison.
        # A cold source cache is handled by cargo_run's existing build fallback.
        metadata_state = "deferred-to-build-cache"
    elif metadata.returncode != 0:
        note = (
            "harness lock state=FAIL; reason=metadata-locked-offline-failed; "
            f"generation={generation}; "
            f"network_fallback={'lock-seed-online' if metadata_online else 'none'}\n"
            + last_lines(metadata.stdout, 12)
        )
        return metadata, note

    harness_pins = _lock_registry_pins(lock)
    bitflags = sorted(version for (name, version) in harness_pins if name == "bitflags")
    lock_sha = hashlib.sha256(lock.read_bytes()).hexdigest()
    root_sha = hashlib.sha256(root_lock.read_bytes()).hexdigest()
    note = (
        "harness lock state=root-pinned; "
        f"sha256={lock_sha}; root_sha256={root_sha}; "
        f"shared_registry_packages={len(harness_pins)}; "
        f"bitflags={','.join(bitflags)}; metadata_offline={metadata_state}; "
        f"generation={generation}; network_fallback="
        + ("lock-seed-online, build-only" if seed_online or metadata_online else "build-only")
    )
    return generated, note


# ---------------------------------------------------------------------------
# Static integration invariants
# ---------------------------------------------------------------------------


def qa_assets_avoid_target_full() -> Result:
    offenders: list[str] = []
    owned = [Path(__file__).resolve()]
    owned.extend(path for path in TESTS.rglob("*") if path.is_file() and path.suffix in {".rs", ".toml", ".py", ".md"})
    for path in owned:
        try:
            text = path.read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            continue
        if re.search(r'target/full/(?:qa-|render-|editor-)', text):
            offenders.append(str(path.relative_to(ROOT)))
    return Result(
        "PASS" if not offenders else "FAIL",
        "P0",
        "QA assets are self-contained",
        "does not require target/full scratch sources" if not offenders else "references target/full: " + ", ".join(offenders),
    )


def static_checks() -> list[Result]:
    cargo = read_source("Cargo.toml")
    results: list[Result] = [qa_assets_avoid_target_full()]

    dependency_block = cargo.split("[dependencies]", 1)[-1]
    webview = re.findall(
        r"(?mi)^\s*(tauri|wry|tauri-build|webkit2gtk|webview2)\s*=",
        dependency_block,
    )
    results.append(
        Result(
            "PASS" if not webview else "FAIL",
            "P0",
            "release package has no WebView dependency",
            "no WebView or Tauri package dependency in the root manifest"
            if not webview
            else "unexpected dependency: " + ", ".join(webview),
        )
    )

    manifest, manifest_error = parse_manifest(cargo)
    diagram_names = sorted(diagram_features(dependency_features(manifest, "merman")))
    missing_families = sorted(set(MERMAID_FAMILIES) - set(diagram_names))
    extra_families = sorted(set(diagram_names) - set(MERMAID_FAMILIES))
    manifest_ok = manifest is not None and not missing_families and not extra_families
    if manifest is None:
        manifest_detail = manifest_error
    elif not diagram_names:
        manifest_detail = "merman dependency has no diagram-* features"
    elif missing_families:
        manifest_detail = "missing manifest families: " + ", ".join(missing_families)
    elif extra_families:
        manifest_detail = "manifest families without CLI fixtures: " + ", ".join(extra_families)
    else:
        manifest_detail = "all 16 structured TOML features have fixtures: " + ", ".join(diagram_names)
    results.append(
        Result(
            "PASS" if manifest_ok else "FAIL",
            "P1",
            "root manifest Mermaid families match CLI coverage",
            manifest_detail,
        )
    )

    # Root and CLI behavior checks are listed in tests/qa/README.md. Native Rich
    # edits the same exact source buffer as Source, so selection_range must
    # resolve through active_source_range(). Parse the exact function body by
    # matching braces instead of slicing up to the next function, which kept
    # the check fragile if that neighbor was renamed, removed, or reordered.
    editor_source = read_source("src/editor.rs")
    selection_fn = rust_function_body(editor_source, "fn selection_range(")
    selection_source = (
        selection_fn is not None
        and "active_source_range()" in selection_fn
        and "navigation_selection" not in selection_fn
    )
    if selection_fn is None:
        selection_detail = "could not parse the selection_range function body"
    elif selection_source:
        selection_detail = "selection_range resolves through active_source_range()"
    else:
        selection_detail = "selection_range no longer resolves through active_source_range()"
    results.append(
        Result(
            "PASS" if selection_source else "FAIL",
            "P0",
            "Rich selection maps to the active source range (static)",
            selection_detail,
        )
    )

    return results


# ---------------------------------------------------------------------------
# Fixture integrity and pure table model
# ---------------------------------------------------------------------------


def fixture_checks(timeout: int) -> list[Result]:
    script = ROOT / "scripts" / "check-full-native.py"
    proc = run([sys.executable, str(script)], timeout=timeout)
    detail = proc.stdout.strip().splitlines()
    return [
        Result(
            "PASS" if proc.returncode == 0 else "FAIL",
            "P0",
            "full-demo fixture integrity",
            detail[0] if proc.returncode == 0 and detail else last_lines(proc.stdout, 12),
        )
    ]


def pure_table_source() -> tuple[str | None, str]:
    source = read_source("src/tables.rs")
    source, native = re.subn(
        r'#\[path = "tables/native\.rs"\]\s*\nmod native;\s*\n',
        "",
        source,
    )
    source, exports = re.subn(
        r'(?:#\[allow\(unused_imports\)\]\s*\n)?pub use native::\{[^}]*\};\s*\n',
        "",
        source,
    )
    if native != 1 or exports != 1:
        return None, "src/tables.rs layout changed; could not isolate the pure table model"
    return source, ""


TABLE_ACCEPTANCE = "pure table source patches"
TABLE_LOCK_ATTEMPTS = 3
TABLE_LOCK_RETRY_DELAY_SECONDS = 15.0


def cargo_lock_busy(proc: subprocess.CompletedProcess[str]) -> bool:
    return proc.returncode == 124 and "Blocking waiting for file lock" in proc.stdout


def enforce_table_acceptance(results: list[Result]) -> list[Result]:
    """Table acceptance is a hard gate: a SKIP must never read as a pass."""
    enforced: list[Result] = []
    for result in results:
        if result.name == TABLE_ACCEPTANCE and result.status == "SKIP":
            enforced.append(
                Result(
                    "FAIL",
                    "P0",
                    TABLE_ACCEPTANCE,
                    f"table acceptance was skipped: {result.detail}".strip(),
                )
            )
        else:
            enforced.append(result)
    return enforced


def table_checks(work: Path, timeout: int) -> list[Result]:
    source, error = pure_table_source()
    if source is None:
        return [Result("FAIL", "P0", "pure table source patches", error)]

    crate = work / "table-harness"
    (crate / "src").mkdir(parents=True)
    (crate / "tests").mkdir(parents=True)
    shutil.copy2(TABLE_HARNESS / "Cargo.toml", crate / "Cargo.toml")
    shutil.copy2(TABLE_HARNESS / "src" / "lib.rs", crate / "src" / "lib.rs")
    shutil.copy2(ROOT / "src" / "i18n.rs", crate / "src" / "i18n.rs")
    shutil.copy2(TABLE_HARNESS / "tests" / "acceptance.rs", crate / "tests" / "acceptance.rs")
    (crate / "src" / "tables.rs").write_text(source, encoding="utf-8")

    lock_proc, lock_note = prepare_root_pinned_harness_lock(crate, timeout=timeout)
    if lock_proc.returncode != 0:
        return [
            Result(
                "FAIL",
                "P0",
                "pure table source patches",
                last_lines(lock_proc.stdout, 16) + f"\n{lock_note}",
            )
        ]

    command = [
        "test",
        "--release",
        "--manifest-path",
        str(crate / "Cargo.toml"),
        "--test",
        "acceptance",
        "--no-fail-fast",
    ]
    attempts = 0
    while True:
        attempts += 1
        proc, note = cargo_run(command, timeout=timeout, target_dir=work / "table-target")
        if not cargo_lock_busy(proc) or attempts >= TABLE_LOCK_ATTEMPTS:
            break
        time.sleep(TABLE_LOCK_RETRY_DELAY_SECONDS)
    if cargo_lock_busy(proc):
        return [
            Result(
                "FAIL",
                "P0",
                TABLE_ACCEPTANCE,
                f"Cargo target lock stayed busy after {attempts} attempts; table "
                "acceptance did not run and cannot be treated as a pass.\n"
                + last_lines(proc.stdout, 16),
            )
        ]
    detail = "table source probes passed" if proc.returncode == 0 else last_lines(proc.stdout, 16)
    if attempts > 1:
        detail += f"\ncargo target lock released after {attempts} attempts"
    detail += f"\n{lock_note}"
    if note:
        detail += f"\n{note}"
    return [Result("PASS" if proc.returncode == 0 else "FAIL", "P0", TABLE_ACCEPTANCE, detail)]


def syntax_checks(work: Path, timeout: int) -> list[Result]:
    """Compile the production lexer in a disposable target directory.

    This is deliberately labelled as a source-level lexer probe. The exported
    HTML and PDF checks separately verify that the rendered documents receive
    styled token output with the original code text intact.
    """
    if not (RENDERING_HARNESS / "Cargo.toml").is_file():
        return [Result("FAIL", "P1", SYNTAX_LEXER_PROBE, "rendering harness template is missing")]
    proc, note = cargo_run(
        [
            "test",
            "--release",
            "--manifest-path",
            str(RENDERING_HARNESS / "Cargo.toml"),
            "--test",
            "syntax",
            "--no-fail-fast",
        ],
        timeout=timeout,
        target_dir=work / "rendering-target",
    )
    detail = "Rust fences produce keyword/title/number/string classes with bounded spans"
    if proc.returncode != 0:
        detail = last_lines(proc.stdout, 16)
    if note:
        detail += f"\n{note}"
    return [
        Result(
            "PASS" if proc.returncode == 0 else "FAIL",
            "P1",
            SYNTAX_LEXER_PROBE,
            detail,
        )
    ]


WORKSPACE_CAPABILITY_TESTS = (
    "scan_is_stable_bounded_and_excludes_hidden_symlinks_and_unsupported_files",
    "scans_hide_imported_assets_beside_markdown_notes",
    "search_reports_one_based_lines_bom_crlf_and_respects_limit",
    "file_actions_are_no_clobber_and_move_reversibly",
    "multi_document_recovery_is_atomic",
    "session_restore_round_trip",
    "preferences_are_atomic_typed_and_separate_from_session",
)


def workspace_checks(work: Path, timeout: int) -> list[Result]:
    """Run the production workspace module against real temporary filesystems.

    Source symbols alone do not show that writes are no-clobber or that
    session/recovery state survives a round trip. The
    production module's runtime tests do, and this probe requires the named
    capability tests to appear as passing test cases.
    """
    if not (WORKSPACE_HARNESS / "Cargo.toml").is_file():
        return [Result("FAIL", "P1", WORKSPACE_CAPABILITY, "workspace harness template is missing")]
    workspace_source = ROOT / "src" / "workspace.rs"
    if not workspace_source.is_file():
        return [Result("FAIL", "P1", WORKSPACE_CAPABILITY, "src/workspace.rs is missing")]
    crate = work / "workspace-harness"
    shutil.copytree(
        WORKSPACE_HARNESS,
        crate,
        ignore=shutil.ignore_patterns("target"),
    )
    shutil.copy2(workspace_source, crate / "src" / "workspace.rs")
    for module in ("assets.rs", "document.rs", "durability.rs", "i18n.rs"):
        shutil.copy2(ROOT / "src" / module, crate / "src" / module)
    shutil.copytree(ROOT / "src" / "workspace", crate / "src" / "workspace")
    shutil.copytree(ROOT / "src" / "platform", crate / "src" / "platform")
    lock_proc, lock_note = prepare_root_pinned_harness_lock(crate, timeout=timeout)
    if lock_proc.returncode != 0:
        return [
            Result(
                "FAIL",
                "P1",
                WORKSPACE_CAPABILITY,
                last_lines(lock_proc.stdout, 16) + f"\n{lock_note}",
            )
        ]
    proc, note = cargo_run(
        [
            "test",
            "--manifest-path",
            str(crate / "Cargo.toml"),
            "--lib",
            "--no-fail-fast",
            "--",
            "--test-threads=1",
        ],
        timeout=timeout,
        target_dir=work / "workspace-target",
    )
    test_output = strip_ansi(proc.stdout)
    missing = [name for name in WORKSPACE_CAPABILITY_TESTS if f"workspace::tests::{name} ... ok" not in test_output]
    count_match = re.search(r"test result: ok\. (\d+) passed;", test_output)
    passed_count = int(count_match.group(1)) if count_match else 0
    ok = proc.returncode == 0 and not missing and passed_count >= len(WORKSPACE_CAPABILITY_TESTS)
    if ok:
        detail = (
            f"{passed_count} temporary-filesystem tests passed; verified scan/search, no-clobber "
            "create/move, session/preferences, and multi-document recovery"
        )
    elif proc.returncode != 0:
        detail = last_lines(proc.stdout, 20)
    elif missing:
        detail = "capability tests did not pass: " + ", ".join(missing)
    else:
        detail = last_lines(proc.stdout, 20)
    if note:
        detail += f"\n{note}"
    detail += f"\n{lock_note}"
    return [Result("PASS" if ok else "FAIL", "P1", WORKSPACE_CAPABILITY, detail)]


# ---------------------------------------------------------------------------
# CLI HTML/PDF export and PDF inspection
# ---------------------------------------------------------------------------


def png_chunk(kind: bytes, payload: bytes) -> bytes:
    return (
        struct.pack(">I", len(payload))
        + kind
        + payload
        + struct.pack(">I", zlib.crc32(kind + payload) & 0xFFFFFFFF)
    )


def make_png(path: Path, width: int, height: int, rgb: tuple[int, int, int]) -> None:
    rows = b"".join(b"\x00" + bytes(rgb) * width for _ in range(height))
    data = (
        b"\x89PNG\r\n\x1a\n"
        + png_chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
        + png_chunk(b"IDAT", zlib.compress(rows))
        + png_chunk(b"IEND", b"")
    )
    path.write_bytes(data)


def make_svg(path: Path) -> None:
    path.write_text(
        '<svg xmlns="http://www.w3.org/2000/svg" width="24" height="12" viewBox="0 0 24 12">'
        '<rect width="24" height="12" fill="#148c64"/></svg>\n',
        encoding="utf-8",
    )


def create_cli_fixture(work: Path) -> Path:
    source_dir = work / "source"
    assets = source_dir / "assets"
    (work / "output").mkdir(parents=True)
    assets.mkdir(parents=True)
    make_png(assets / "mark.png", 7, 5, (20, 140, 100))
    make_svg(assets / "mark.svg")
    long = "分页验证中文段落 with selectable Latin text. " * 90
    markdown = f"""# 导出验收

相对图片 ![mark](assets/mark.png)

相对 SVG ![svg](assets/mark.svg)

远程图片 ![remote](https://example.invalid/x.png)

[危险](javascript:alert(1))

<script>alert(2)</script>

安全内联 <strong>粗体</strong> 和 <em>斜体</em>，<del>删除</del>，<a href="https://example.com/safe" title="safe">安全链接</a>。

<a id="qa-anchor"></a>

[跳转到锚点](#qa-anchor)

<div data-inkling-probe="drop-me">块级<strong>原文</strong></div>

## 行内和块公式

行内 $x^2$ 与块级：

$$x^2 + y^2 = z^2$$

## 图表

```mermaid
flowchart LR
  A[开始] --> B[结束]
```

```mermaid
sequenceDiagram
  A->>B: Ping
```

## 代码

```rust
fn main() {{
    let answer = 42;
    println!("answer = {{answer}}");
}}
```

## 表格

| 名称 | 值 |
| --- | ---: |
| 中文 | 42 |

- [ ] 待办
- [x] 完成

脚注引用[^note]。

[^note]: 脚注文本。

## 分页

{long}

{long}
"""
    note = source_dir / "note.md"
    note.write_text(markdown, encoding="utf-8")
    return note


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def parse_info(text: str) -> dict[str, str]:
    info: dict[str, str] = {}
    for line in text.splitlines():
        if ":" in line:
            key, value = line.split(":", 1)
            info[key.strip()] = value.strip()
    return info


def pdf_objects(data: bytes) -> dict[int, bytes]:
    objects: dict[int, bytes] = {}
    for match in re.finditer(rb"(?m)^(\d+) 0 obj\b(.*?)\bendobj\s*$", data, re.S):
        objects[int(match.group(1))] = match.group(2)
    return objects


def pdf_stream(body: bytes) -> bytes | None:
    index = body.find(b"stream")
    if index < 0:
        return None
    index += len(b"stream")
    if body[index : index + 2] == b"\r\n":
        index += 2
    elif body[index : index + 1] in (b"\n", b"\r"):
        index += 1
    end = body.find(b"endstream", index)
    if end < 0:
        return None
    raw = body[index:end]
    if b"/FlateDecode" in body[:index]:
        try:
            return zlib.decompress(raw)
        except zlib.error:
            return None
    return raw


def pdf_cmap(cmap_bytes: bytes) -> dict[int, str]:
    text = cmap_bytes.decode("latin1")
    mapping: dict[int, str] = {}
    for block in re.findall(r"beginbfchar(.*?)endbfchar", text, re.S):
        for source, destination in re.findall(r"<([0-9A-Fa-f]+)>\s*<([0-9A-Fa-f]+)>", block):
            mapping[int(source, 16)] = bytes.fromhex(destination).decode("utf-16-be", "ignore")
    for block in re.findall(r"beginbfrange(.*?)endbfrange", text, re.S):
        for start, end, destination in re.findall(
            r"<([0-9A-Fa-f]+)>\s*<([0-9A-Fa-f]+)>\s*<([0-9A-Fa-f]+)>",
            block,
        ):
            first, last, base = int(start, 16), int(end, 16), int(destination, 16)
            for glyph in range(first, last + 1):
                mapping[glyph] = chr(base + glyph - first)
    return mapping


def pdf_content_strings(content: bytes) -> list[bytes]:
    strings: list[bytes] = []
    index = 0
    length = len(content)
    escapes = {
        0x6E: 10,
        0x72: 13,
        0x74: 9,
        0x62: 8,
        0x66: 12,
        0x28: 40,
        0x29: 41,
        0x5C: 92,
    }
    while index < length:
        byte = content[index]
        if byte == 0x28:  # (
            index += 1
            buffer = bytearray()
            depth = 1
            while index < length:
                byte = content[index]
                index += 1
                if byte == 0x5C:
                    if index >= length:
                        break
                    escaped = content[index]
                    index += 1
                    if escaped in escapes:
                        buffer.append(escapes[escaped])
                    elif 0x30 <= escaped <= 0x37:
                        digits = bytearray([escaped])
                        while (
                            index < length
                            and len(digits) < 3
                            and 0x30 <= content[index] <= 0x37
                        ):
                            digits.append(content[index])
                            index += 1
                        buffer.append(int(digits, 8) & 0xFF)
                    elif escaped in (10, 13):
                        if escaped == 13 and index < length and content[index] == 10:
                            index += 1
                    else:
                        buffer.append(escaped)
                elif byte == 0x28:
                    depth += 1
                    buffer.append(byte)
                elif byte == 0x29:
                    depth -= 1
                    if depth == 0:
                        break
                    buffer.append(byte)
                else:
                    buffer.append(byte)
            strings.append(bytes(buffer))
        elif byte == 0x3C and index + 1 < length and content[index + 1] != 0x3C:  # <hex>
            end = content.find(b">", index + 1)
            if end < 0:
                break
            raw = bytes(byte for byte in content[index + 1 : end] if chr(byte) in "0123456789abcdefABCDEF")
            if raw and len(raw) % 2 == 0:
                try:
                    strings.append(bytes.fromhex(raw.decode("ascii")))
                except ValueError:
                    pass
            index = end + 1
        else:
            index += 1
    return strings


def decode_pdf_glyphs(strings: Iterable[bytes], mapping: dict[int, str]) -> str:
    pieces: list[str] = []
    for value in strings:
        if len(value) < 2:
            continue
        decoded = "".join(
            mapping.get((value[index] << 8) | value[index + 1], "")
            for index in range(0, len(value) - 1, 2)
        )
        if decoded:
            pieces.append(decoded)
    return "\n".join(pieces)


def pdf_unicode_map(objects: dict[int, bytes]) -> dict[int, str]:
    mapping: dict[int, str] = {}
    for body in objects.values():
        if b"/ToUnicode" in body or b"begincmap" in body:
            stream = pdf_stream(body)
            if stream and b"begincmap" in stream:
                mapping = pdf_cmap(stream)
                break
    return mapping


def pdf_text(data: bytes, objects: dict[int, bytes]) -> str:
    mapping = pdf_unicode_map(objects)
    if not mapping:
        return ""
    pieces: list[str] = []
    for body in objects.values():
        if not re.search(rb"/Type\s*/Page(?![sA-Za-z])", body):
            continue
        refs = re.findall(rb"/Contents\s+(\d+) 0 R", body)
        if refs:
            arrays = re.findall(rb"/Contents\s*\[(.*?)\]", body, re.S)
            for array in arrays:
                refs.extend(re.findall(rb"(\d+) 0 R", array))
        for ref in refs:
            content = pdf_stream(objects.get(int(ref), b""))
            if content:
                pieces.append(decode_pdf_glyphs(pdf_content_strings(content), mapping))
    return "\n".join(piece for piece in pieces if piece)


def pdf_page_content(objects: dict[int, bytes]) -> list[bytes]:
    streams: list[bytes] = []
    for body in objects.values():
        if not re.search(rb"/Type\s*/Page(?![sA-Za-z])", body):
            continue
        refs = re.findall(rb"/Contents\s+(\d+) 0 R", body)
        for array in re.findall(rb"/Contents\s*\[(.*?)\]", body, re.S):
            refs.extend(re.findall(rb"(\d+) 0 R", array))
        for ref in refs:
            content = pdf_stream(objects.get(int(ref), b""))
            if content:
                streams.append(content)
    return streams


def pdf_text_color_runs(objects: dict[int, bytes]) -> list[tuple[tuple[float, float, float], str]]:
    """Return shown text runs paired with the device RGB color in force."""
    mapping = pdf_unicode_map(objects)
    if not mapping:
        return []
    runs: list[tuple[tuple[float, float, float], str]] = []
    rgb = re.compile(r"([0-9.]+)\s+([0-9.]+)\s+([0-9.]+)\s+rg")
    for content in pdf_page_content(objects):
        color: tuple[float, float, float] | None = None
        for line in content.decode("latin1").splitlines():
            color_match = rgb.fullmatch(line.strip())
            if color_match:
                color = tuple(float(value) for value in color_match.groups())
                continue
            if color is None or not line.strip().endswith("Tj"):
                continue
            strings = pdf_content_strings(line.encode("latin1"))
            text = "".join(decode_pdf_glyphs([value], mapping) for value in strings)
            if text:
                runs.append((color, text))
    return runs


def pdf_syntax_color_check(objects: dict[int, bytes]) -> Result:
    """Prove code text in the exported PDF carries token-specific fill colors."""
    expected = {
        "keyword": (0x943F73, {"fn", "let"}),
        "function": (0x2D609E, {"main"}),
        "builtin": (0x245F9B, {"println"}),
        "number": (0x9A521E, {"42"}),
        "string": (0x39734A, {'"answer = {answer}"'}),
    }
    runs = pdf_text_color_runs(objects)

    def close(actual: tuple[float, float, float], red: int, green: int, blue: int) -> bool:
        wanted = (red / 255.0, green / 255.0, blue / 255.0)
        return all(abs(left - right) <= 0.002 for left, right in zip(actual, wanted, strict=True))

    matched: list[str] = []
    missed: list[str] = []
    for name, (packed, texts) in expected.items():
        red, green, blue = (packed >> 16) & 0xFF, (packed >> 8) & 0xFF, packed & 0xFF
        if any(text in texts and close(color, red, green, blue) for color, text in runs):
            matched.append(name)
        else:
            missed.append(name)
    return Result(
        "PASS" if not missed else "FAIL",
        "P1",
        PDF_SYNTAX_COLORS,
        f"colored_text_runs={len(runs)}, matched={','.join(matched) or 'none'}"
        + (f", missing={','.join(missed)}" if missed else ""),
    )


def pdf_images(objects: dict[int, bytes]) -> list[dict[str, object]]:
    images: list[dict[str, object]] = []
    for object_id, body in objects.items():
        if not re.search(rb"/Subtype\s*/Image\b", body):
            continue
        width = re.search(rb"/Width\s+(\d+)", body)
        height = re.search(rb"/Height\s+(\d+)", body)
        image: dict[str, object] = {
            "object": object_id,
            "width": int(width.group(1)) if width else 0,
            "height": int(height.group(1)) if height else 0,
            "first_rgb": None,
        }
        if b"/ColorSpace /DeviceRGB" in body or b"/ColorSpace/DeviceRGB" in body:
            raw = pdf_stream(body)
            if raw and len(raw) >= 3:
                image["first_rgb"] = tuple(raw[:3])
        images.append(image)
    return images


def pdf_smask_reference(body: bytes) -> int | None:
    match = re.search(rb"/SMask\s+(\d+)\s+\d+\s+R\b", body)
    return int(match.group(1)) if match else None


def pdf_image_alpha(
    objects: dict[int, bytes],
    body: bytes,
    width: int,
    height: int,
) -> bytes | None:
    """Decode the DeviceGray /SMask that carries an image's alpha channel."""
    mask_id = pdf_smask_reference(body)
    if mask_id is None:
        return None
    mask_body = objects.get(mask_id)
    if mask_body is None:
        raise ValueError(f"/SMask {mask_id} 0 R does not resolve to an object")
    if not re.search(rb"/Subtype\s*/Image\b", mask_body):
        raise ValueError(f"/SMask {mask_id} 0 R is not an image XObject")
    if not re.search(rb"/ColorSpace\s*/DeviceGray\b", mask_body):
        raise ValueError(f"/SMask {mask_id} 0 R is not DeviceGray")
    alpha = pdf_stream(mask_body)
    if alpha is None:
        raise ValueError(f"/SMask {mask_id} 0 R has no decodable stream")
    expected = width * height
    if len(alpha) != expected:
        raise ValueError(f"alpha length {len(alpha)} does not match {width}x{height}")
    return alpha


def composite_rgb_on_white(rgb: bytes, alpha: bytes) -> bytes:
    """Composite DeviceRGB bytes over white using a DeviceGray alpha mask.

    Transparent pixels carry RGB=(0, 0, 0) in the export, so the raw raster
    looks black even though the rendered background is white. The PDF viewer
    applies ``c = m*c + (1-m)*255``; the probe must do the same before judging
    the visible image structure.
    """
    if len(alpha) * 3 != len(rgb):
        raise ValueError(f"alpha length {len(alpha)} does not match RGB length {len(rgb)}")
    composited = bytearray(len(rgb))
    for pixel_index, mask in enumerate(alpha):
        base = pixel_index * 3
        for channel in range(3):
            color = rgb[base + channel]
            composited[base + channel] = (mask * color + (255 - mask) * 255 + 127) // 255
    return bytes(composited)


def pdf_rgb_image_data(objects: dict[int, bytes]) -> list[dict[str, object]]:
    """Return base DeviceRGB image XObjects and their decoded pixel buffers.

    Each DeviceRGB image may reference a separate DeviceGray /SMask holding the
    alpha channel. The mask is decoded alongside the RGB stream so the caller
    can composite the visible image. Gray mask objects are not returned as base
    images; one base image per Mermaid fence proves the PDF's visible raster.
    """
    images: list[dict[str, object]] = []
    for object_id, body in objects.items():
        if not re.search(rb"/Subtype\s*/Image\b", body):
            continue
        if not re.search(rb"/ColorSpace\s*/DeviceRGB\b", body):
            continue
        width_match = re.search(rb"/Width\s+(\d+)", body)
        height_match = re.search(rb"/Height\s+(\d+)", body)
        if not width_match or not height_match:
            continue
        width, height = int(width_match.group(1)), int(height_match.group(1))
        rgb = pdf_stream(body)
        if rgb is None:
            continue
        alpha = pdf_image_alpha(objects, body, width, height)
        images.append(
            {
                "object": object_id,
                "width": width,
                "height": height,
                "rgb": rgb,
                "alpha": alpha,
            }
        )
    return images


def rgb_image_structure(
    width: int,
    height: int,
    rgb: bytes,
    alpha: bytes | None = None,
) -> dict[str, object]:
    expected = width * height * 3
    if width <= 0 or height <= 0 or len(rgb) != expected:
        raise ValueError(f"RGB length {len(rgb)} does not match {width}x{height}x3")
    if alpha is not None:
        rgb = composite_rgb_on_white(rgb, alpha)
    sampled = min(width * height, 12_000)
    step = max(1, width * height // sampled)
    colors: set[bytes] = set()
    nonwhite = 0
    checked = 0
    for pixel_index in range(0, width * height, step):
        pixel = rgb[pixel_index * 3 : pixel_index * 3 + 3]
        checked += 1
        if pixel != b"\xff\xff\xff":
            nonwhite += 1
        colors.add(pixel)
    return {
        "sampled": checked,
        "nonwhite_ratio": nonwhite / checked if checked else 0.0,
        "colors": len(colors),
    }


def svg_text_content(payload: bytes) -> str:
    text = payload.decode("utf-8", "replace")
    pieces = re.findall(r"<text\b[^>]*>(.*?)</text>", text, re.S)
    cleaned = [
        " ".join(html_lib.unescape(re.sub(r"<[^>]+>", " ", piece)).split())
        for piece in pieces
    ]
    return " ".join(piece for piece in cleaned if piece)


def pdf_builtin_checks(pdf: Path) -> list[Result]:
    data = pdf.read_bytes()
    objects = pdf_objects(data)
    page_count = len(re.findall(rb"/Type\s*/Page(?![sA-Za-z])", data))
    media = [
        (float(match.group(1)), float(match.group(2)))
        for match in re.finditer(rb"/MediaBox\s*\[\s*0\s+0\s+([0-9.]+)\s+([0-9.]+)\s*\]", data)
    ]
    a4 = len(media) >= page_count and all(
        abs(width - 595.28) <= 1.5 and abs(height - 841.89) <= 1.5 for width, height in media
    )
    results = [
        Result(
            "PASS" if data.startswith(b"%PDF-") and page_count >= 2 and a4 else "FAIL",
            "P0",
            "PDF page tree and A4 pagination",
            f"pages={page_count}, mediaboxes={len(media)}, A4={a4}, bytes={len(data)}",
        )
    ]

    text = pdf_text(data, objects)
    title = "导出验收" in text
    repeated = text.count("分页验证中文段落") >= 2
    results.append(
        Result(
            "PASS" if title and repeated else "FAIL",
            "P0",
            "PDF selectable Unicode text",
            f"title={title}, repeated_paragraph={repeated}, extracted_chars={len(text)}",
        )
    )
    results.append(pdf_syntax_color_check(objects))

    embedded = bool(re.search(rb"/FontFile[23]?\b", data)) and b"/ToUnicode" in data
    results.append(
        Result(
            "PASS" if embedded else "FAIL",
            "P0",
            "PDF embedded Unicode font",
            "FontFile + ToUnicode present" if embedded else "embedded font or ToUnicode CMap missing",
        )
    )

    images = pdf_images(objects)
    mark = [
        image
        for image in images
        if image["width"] == 7 and image["height"] == 5 and image["first_rgb"] == (20, 140, 100)
    ]
    results.append(
        Result(
            "PASS" if len(images) >= 2 and mark else "FAIL",
            "P0",
            "PDF embeds the relative local image",
            f"image_objects={len(images)}, mark_7x5_rgb={'yes' if mark else 'no'}",
        )
    )
    return results


def poppler_checks(pdf: Path, work: Path) -> list[Result]:
    required = ("pdfinfo", "pdftotext", "pdffonts", "pdfimages")
    missing = [tool for tool in required if shutil.which(tool) is None]
    if missing:
        return [
            Result(
                "SKIP",
                "P1",
                "Poppler independent PDF cross-check",
                "missing " + ", ".join(missing) + "; built-in PDF structure checks were still run",
            )
        ]
    results: list[Result] = []
    info = run(["pdfinfo", str(pdf)])
    parsed = parse_info(info.stdout) if info.returncode == 0 else {}
    pages = int(parsed.get("Pages", "0") or 0)
    size = parsed.get("Page size", "")
    results.append(
        Result(
            "PASS" if info.returncode == 0 and pages >= 2 and "595.28 x 841.89" in size else "FAIL",
            "P0",
            "pdfinfo page count and A4 size",
            f"pages={pages}, size={size!r}, title={parsed.get('Title', '')!r}",
        )
    )
    text = run(["pdftotext", "-enc", "UTF-8", str(pdf), "-"])
    plain = text.stdout if text.returncode == 0 else ""
    results.append(
        Result(
            "PASS" if "导出验收" in plain and plain.count("分页验证中文段落") >= 2 else "FAIL",
            "P0",
            "pdftotext extracts Chinese and repeated text",
            f"title={'导出验收' in plain}, repeated={plain.count('分页验证中文段落')}, chars={len(plain)}",
        )
    )
    fonts = run(["pdffonts", str(pdf)])
    results.append(
        Result(
            "PASS" if fonts.returncode == 0 and re.search(r"\byes\b", fonts.stdout) else "FAIL",
            "P0",
            "pdffonts reports an embedded font",
            last_lines(fonts.stdout, 3),
        )
    )
    images = run(["pdfimages", "-list", str(pdf)])
    rows = [line for line in images.stdout.splitlines() if re.match(r"\s*\d+\s+\d+\s+", line)]
    results.append(
        Result(
            "PASS" if images.returncode == 0 and rows else "FAIL",
            "P0",
            "pdfimages lists embedded images",
            f"image_rows={len(rows)}",
        )
    )

    if shutil.which("pdftoppm") and importlib_util_find_spec("PIL") is not None:
        render_dir = work / "rendered-pages"
        render_dir.mkdir()
        rendered = run(
            [
                "pdftoppm",
                "-f",
                "1",
                "-l",
                str(min(pages, 2)),
                "-png",
                "-r",
                "72",
                str(pdf),
                str(render_dir / "page"),
            ]
        )
        pages_out = sorted(render_dir.glob("page-*.png"))
        nonblank = True
        dimensions: list[str] = []
        try:
            from PIL import Image
        except Exception:
            Image = None
        for page in pages_out:
            if Image is not None:
                with Image.open(page) as image:
                    dimensions.append(f"{image.width}x{image.height}")
                    extrema = image.convert("L").getextrema()
                    nonblank &= extrema[0] != extrema[1]
        results.append(
            Result(
                "PASS" if rendered.returncode == 0 and pages_out and nonblank else "FAIL",
                "P1",
                "PDF rasterizes to visible pages",
                f"pages={','.join(dimensions) or len(pages_out)}",
            )
        )
    else:
        results.append(
            Result(
                "SKIP",
                "P2",
                "PDF rasterizes to visible pages",
                "pdftoppm or Pillow is unavailable",
            )
        )
    return results


def importlib_util_find_spec(name: str):
    import importlib.util

    return importlib.util.find_spec(name)


def png_chunks(data: bytes) -> tuple[dict[str, bytes], bytes]:
    if not data.startswith(b"\x89PNG\r\n\x1a\n"):
        raise ValueError("not a PNG")
    chunks: dict[str, bytes] = {}
    idat = bytearray()
    offset = 8
    while offset + 12 <= len(data):
        length = struct.unpack(">I", data[offset : offset + 4])[0]
        kind = data[offset + 4 : offset + 8]
        end = offset + 8 + length
        if end + 4 > len(data):
            raise ValueError("truncated PNG chunk")
        payload = data[offset + 8 : end]
        chunks.setdefault(kind.decode("latin1"), payload)
        if kind == b"IHDR":
            chunks["IHDR"] = payload
        elif kind == b"IDAT":
            idat.extend(payload)
        elif kind == b"IEND":
            break
        offset = end + 4
    if "IHDR" not in chunks or not idat:
        raise ValueError("PNG has no IHDR/IDAT")
    return chunks, bytes(idat)


def decode_png_rgba(data: bytes) -> tuple[int, int, bytes]:
    """Decode the small 8-bit, non-interlaced PNGs used by the QA fixture.

    Pillow is optional, so the acceptance runner validates the two exact data
    images with a local decoder. The implementation intentionally accepts only
    the formats emitted by `make_png` and the SVG rasterizer.
    """
    chunks, compressed = png_chunks(data)
    width, height, depth, color_type, compression, filtering, interlace = struct.unpack(
        ">IIBBBBB", chunks["IHDR"]
    )
    if depth != 8 or compression != 0 or filtering != 0 or interlace != 0:
        raise ValueError(f"unsupported PNG layout {width}x{height} depth={depth} interlace={interlace}")
    channels = {0: 1, 2: 3, 6: 4}.get(color_type)
    if channels is None:
        raise ValueError(f"unsupported PNG color type {color_type}")
    try:
        raw = zlib.decompress(compressed)
    except zlib.error as error:
        raise ValueError(f"invalid PNG deflate stream: {error}") from error
    stride = width * channels
    expected = height * (stride + 1)
    if len(raw) != expected:
        raise ValueError(f"PNG scanline size {len(raw)} != {expected}")
    prior = bytearray(stride)
    pixels = bytearray(width * height * 4)
    offset = 0
    out_offset = 0
    for _ in range(height):
        filter_type = raw[offset]
        offset += 1
        row = bytearray(raw[offset : offset + stride])
        offset += stride
        for index in range(stride):
            left = row[index - channels] if index >= channels else 0
            above = prior[index]
            upper_left = prior[index - channels] if index >= channels else 0
            if filter_type == 1:
                predictor = left
            elif filter_type == 2:
                predictor = above
            elif filter_type == 3:
                predictor = (left + above) // 2
            elif filter_type == 4:
                estimate = left + above - upper_left
                left_distance = abs(estimate - left)
                above_distance = abs(estimate - above)
                upper_left_distance = abs(estimate - upper_left)
                predictor = (
                    left
                    if left_distance <= above_distance and left_distance <= upper_left_distance
                    else above
                    if above_distance <= upper_left_distance
                    else upper_left
                )
            elif filter_type == 0:
                predictor = 0
            else:
                raise ValueError(f"unsupported PNG filter {filter_type}")
            row[index] = (row[index] + predictor) & 0xFF
        prior = row
        for x in range(width):
            source = x * channels
            alpha = row[source + 3] if channels == 4 else 255
            pixels[out_offset : out_offset + 4] = bytes(
                (
                    row[source] if channels != 0 else row[source],
                    row[source + 1] if channels >= 2 else row[source],
                    row[source + 2] if channels >= 3 else row[source],
                    alpha,
                )
            )
            out_offset += 4
    return width, height, bytes(pixels)


def image_attributes(markup: str) -> dict[str, str]:
    return {
        name: value
        for name, value in re.findall(r'(\w+)="([^"]*)"', markup)
    }


def data_uri_bytes(source: str) -> tuple[str, bytes] | None:
    match = re.fullmatch(r"data:([^;,]+);base64,(.*)", source, re.S)
    if not match:
        return None
    try:
        return match.group(1).lower(), base64.b64decode(match.group(2), validate=True)
    except ValueError:
        return None


def html_image_records(rendered: str) -> list[dict[str, str]]:
    records: list[dict[str, str]] = []
    for match in re.finditer(
        r'<span class="([^"]+)">(?:<picture><source\s+[^>]+>)?'
        r'<img\s+([^>]+)>(?:</picture>)?</span>',
        rendered,
    ):
        attributes = image_attributes(match.group(2))
        if "src" in attributes:
            attributes["wrapper_class"] = match.group(1)
            records.append(attributes)
    for match in re.finditer(r"<img\s+([^>]+)>", rendered):
        attributes = image_attributes(match.group(1))
        if "src" in attributes and not any(
            existing["src"] == attributes["src"] for existing in records
        ):
            attributes["wrapper_class"] = ""
            records.append(attributes)
    return records


def html_checks(html: Path) -> list[Result]:
    rendered = html.read_text(encoding="utf-8")
    lowered = rendered.lower()
    records = html_image_records(rendered)
    local_sources = [record["src"] for record in records if not record["src"].startswith("data:")]
    resolved = [html.parent / source for source in local_sources]
    existing = [path for path in resolved if path.is_file()]
    unsafe = [token for token in ("<script", "javascript:", "example.invalid") if token in lowered]
    results = [
        Result(
            "PASS" if "导出验收" in rendered and "分页验证中文段落" in rendered else "FAIL",
            "P0",
            "HTML contains the exported document text",
            f"bytes={len(rendered.encode('utf-8'))}, title={'导出验收' in rendered}",
        ),
        Result(
            "PASS" if not unsafe else "FAIL",
            "P0",
            "HTML removes active and remote content",
            "no script/javascript/remote-image output" if not unsafe else "found " + ", ".join(unsafe),
        ),
    ]

    inline_tags = {
        "<strong>粗体</strong>": "<strong>粗体</strong>" in rendered,
        "<em>斜体</em>": "<em>斜体</em>" in rendered,
        "<del>删除</del>": "<del>删除</del>" in rendered,
        'href="https://example.com/safe"': 'href="https://example.com/safe"' in rendered,
    }
    inline_ok = all(inline_tags.values())
    results.append(
        Result(
            "PASS" if inline_ok else "FAIL",
            "P1",
            HTML_SAFE_INLINE,
            "strong/em/del/safe anchor href rendered as structure"
            if inline_ok
            else "missing structural output: "
            + ", ".join(name for name, present in inline_tags.items() if not present),
        )
    )

    anchor_target = 'id="qa-anchor"' in rendered
    anchor_link = 'href="#qa-anchor"' in rendered
    results.append(
        Result(
            "PASS" if anchor_target and anchor_link else "FAIL",
            "P1",
            HTML_SAFE_ANCHOR,
            f"target={anchor_target}, in-document link={anchor_link}",
        )
    )

    block_content = "块级<strong>原文</strong>"
    raw_block = (
        any(f"<{tag}>{block_content}</{tag}>" in rendered for tag in ("p", "div"))
        and "data-inkling-probe" not in rendered
    )
    results.append(
        Result(
            "PASS" if raw_block else "SKIP",
            "P2",
            HTML_RAW_BLOCK,
            "a balanced div becomes a semantic block; nested bold is retained and the raw attribute is removed"
            if raw_block
            else "raw div block is still escaped; no broader block HTML is claimed",
        )
    )

    expected_target = "../source/assets/mark.png"
    local_error = ""
    mark_record = next((record for record in records if record.get("alt") == "mark"), None)
    mark_pixels_ok = False
    mark_size = ""
    if len(local_sources) != 1 or local_sources[0] != expected_target:
        local_error = f"sources={local_sources!r}, expected exactly {expected_target!r}"
    elif len(existing) != 1:
        local_error = f"target {expected_target!r} did not resolve from {html.parent}"
    elif mark_record is None:
        local_error = "mark image record is missing"
    else:
        try:
            width, height, pixels = decode_png_rgba(existing[0].read_bytes())
            mark_size = f"{width}x{height}"
            expected_pixel = bytes((20, 140, 100, 255))
            mark_pixels_ok = (
                width == 7
                and height == 5
                and pixels == expected_pixel * (width * height)
            )
            if not mark_pixels_ok:
                local_error = f"mark.png is {mark_size}, expected uniform 7x5 #148c64"
        except (OSError, ValueError) as error:
            local_error = f"mark.png could not be decoded: {error}"
    results.append(
        Result(
            "PASS" if not local_error else "FAIL",
            "P0",
            "HTML keeps the exact local PNG file target",
            f"target={expected_target!r}, resolvable={len(existing)}, size={mark_size}, "
            f"uniform_148c64={mark_pixels_ok}"
            if not local_error
            else local_error,
        )
    )

    svg_record = next((record for record in records if record.get("alt") == "svg"), None)
    svg_detail = "local SVG image record is missing"
    svg_ok = False
    if svg_record is not None:
        decoded = data_uri_bytes(svg_record["src"])
        if decoded is None:
            svg_detail = "local SVG was not a base64 data URI"
        else:
            mime, payload = decoded
            try:
                width, height, pixels = decode_png_rgba(payload)
                expected_pixel = bytes((20, 140, 100, 255))
                svg_ok = (
                    mime == "image/png"
                    and width == 48
                    and height == 24
                    and pixels == expected_pixel * (width * height)
                )
                svg_detail = (
                    f"mime={mime}, size={width}x{height}, uniform_148c64={svg_ok}"
                    if svg_ok
                    else f"mime={mime}, size={width}x{height}, expected uniform 48x24 #148c64"
                )
            except ValueError as error:
                svg_detail = f"embedded SVG PNG could not be decoded: {error}"
    results.append(
        Result(
            "PASS" if svg_ok else "FAIL",
            "P0",
            "HTML embeds the local SVG as a PNG data image",
            svg_detail,
        )
    )

    wrapped = html_image_records(rendered)
    math_inline = [
        record for record in wrapped
        if record.get("wrapper_class") == "math-inline" and record.get("src", "").startswith("data:image/svg+xml")
    ]
    math_block = [
        record for record in wrapped
        if record.get("wrapper_class") == "math" and record.get("src", "").startswith("data:image/svg+xml")
    ]
    mermaid_images = [
        record for record in wrapped
        if record.get("wrapper_class") == "mermaid" and record.get("src", "").startswith("data:image/svg+xml")
    ]
    math_payloads: list[bytes] = []
    mermaid_payloads: list[bytes] = []
    for record in math_inline + math_block:
        decoded = data_uri_bytes(record["src"])
        if decoded:
            math_payloads.append(decoded[1])
    for record in mermaid_images:
        decoded = data_uri_bytes(record["src"])
        if decoded:
            mermaid_payloads.append(decoded[1])
    math_ok = (
        len(math_inline) == 1
        and len(math_block) == 1
        and math_inline[0].get("alt") == "x^2"
        and math_block[0].get("alt") == "x^2 + y^2 = z^2"
        and len(math_payloads) == 2
        and all(payload.startswith(b"<svg") and b'id="merman"' not in payload for payload in math_payloads)
    )
    mermaid_ok = (
        len(mermaid_images) == 2
        and len(mermaid_payloads) == 2
        and mermaid_payloads[0] != mermaid_payloads[1]
        and all(payload.startswith(b"<svg") and b'id="merman"' in payload for payload in mermaid_payloads)
    )
    results.append(
        Result(
            "PASS" if math_ok else "FAIL",
            "P1",
            "HTML renders formula fences as native SVG data",
            f"inline_math={len(math_inline)}, block_math={len(math_block)}, "
            f"math_svg_labeled={math_ok}",
        )
    )
    results.append(
        Result(
            "PASS" if mermaid_ok else "FAIL",
            "P1",
            HTML_MERMAID,
            f"mermaid={len(mermaid_images)}, distinct_svg={len(set(mermaid_payloads))}, "
            f"mermaid_svg_labeled={mermaid_ok}",
        )
    )

    code_markup = re.search(r'<pre><code class="([^"]*language-rust[^"]*)">(.*?)</code></pre>', rendered, re.S)
    highlighted = (
        code_markup is not None
        and len(re.findall(r'<span class="hljs-[a-z_]+">', code_markup.group(2))) >= 3
        and "fn" in code_markup.group(2)
        and "42" in code_markup.group(2)
        and "{answer}" in code_markup.group(2)
    )
    results.append(
        Result(
            "PASS" if highlighted else "FAIL",
            "P1",
            "HTML highlights fenced code without changing it",
            "Rust code has hljs spans and preserves fn/42/{answer}"
            if highlighted
            else "missing language-rust block, hljs spans, or exact fenced-code text",
        )
    )
    return results


def cli_export_checks(work: Path, timeout: int) -> list[Result]:
    if not BINARY.is_file():
        return [Result("FAIL", "P0", "release CLI HTML/PDF export", f"binary not found: {BINARY}")]
    source = create_cli_fixture(work)
    output = work / "output"
    html = output / "note.html"
    pdf = output / "note.pdf"
    data_dir = work / "cli-data"
    data_dir.mkdir()
    env = {"INKLING_DATA_DIR": str(data_dir)}
    results: list[Result] = []

    for kind, destination in (("html", html), ("pdf", pdf)):
        proc = run(
            [str(BINARY), f"--export-{kind}", str(source), str(destination)],
            env=env,
            timeout=timeout,
        )
        if proc.returncode != 0 or not destination.is_file():
            results.append(
                Result(
                    "FAIL",
                    "P0",
                    f"CLI exports {kind.upper()}",
                    last_lines(proc.stdout, 20) or f"exit={proc.returncode}, missing output",
                )
            )
        else:
            results.append(
                Result(
                    "PASS",
                    "P0",
                    f"CLI exports {kind.upper()} to a temporary path",
                    f"bytes={destination.stat().st_size}, output={destination.name}",
                )
            )

    if html.is_file():
        results.extend(html_checks(html))
    literal_source = source.with_name("literal-html.md")
    literal_source.write_text(
        "---\nrender_html: false\n---\n\n"
        "<div>Literal <strong>HTML</strong></div>\n\n"
        "Markdown **still works**.\n",
        encoding="utf-8",
    )
    literal_html = output / "literal-html.html"
    literal_export = run(
        [str(BINARY), "--export-html", str(literal_source), str(literal_html)],
        env=env,
        timeout=timeout,
    )
    literal_output = literal_html.read_text(encoding="utf-8") if literal_html.is_file() else ""
    literal_ok = (
        literal_export.returncode == 0
        and "&lt;div&gt;Literal &lt;strong&gt;HTML&lt;/strong&gt;&lt;/div&gt;" in literal_output
        and "<strong>still works</strong>" in literal_output
        and "<strong>HTML</strong>" not in literal_output
    )
    results.append(
        Result(
            "PASS" if literal_ok else "FAIL",
            "P1",
            HTML_DISABLED,
            "render_html: false keeps the raw div as literal text and leaves Markdown formatting active"
            if literal_ok else last_lines(literal_export.stdout, 12) or "literal HTML or Markdown structure did not match",
        )
    )
    if pdf.is_file():
        results.extend(pdf_builtin_checks(pdf))
        results.extend(poppler_checks(pdf, work))

    for kind, destination in (("html", html), ("pdf", pdf)):
        if not destination.is_file():
            continue
        before = sha256(destination)
        proc = run(
            [str(BINARY), f"--export-{kind}", str(source), str(destination)],
            env=env,
            timeout=timeout,
        )
        unchanged = destination.is_file() and before == sha256(destination)
        refused = proc.returncode == 2 and unchanged
        results.append(
            Result(
                "PASS" if refused else "FAIL",
                "P0",
                f"CLI {kind.upper()} no-overwrite guard",
                f"exit={proc.returncode}, unchanged={unchanged}"
                if refused
                else last_lines(proc.stdout, 12) or f"exit={proc.returncode}, unchanged={unchanged}",
            )
        )

    plain_source = source.with_name("literal-text.txt")
    plain_source.write_text("# This is plain text.\n", encoding="utf-8")
    for kind in ("html", "pdf"):
        destination = output / f"plain-text.{kind}"
        proc = run(
            [str(BINARY), f"--export-{kind}", str(plain_source), str(destination)],
            env=env,
            timeout=timeout,
        )
        refused = proc.returncode == 2 and not destination.exists()
        results.append(
            Result(
                "PASS" if refused else "FAIL",
                "P1",
                f"CLI {kind.upper()} rejects plain text",
                "No output created" if refused else f"exit={proc.returncode}, output={destination.exists()}",
            )
        )

    leftovers = sorted(str(path.relative_to(data_dir)) for path in data_dir.rglob("*"))
    results.append(
        Result(
            "PASS" if not leftovers else "FAIL",
            "P0",
            "CLI export does not touch INKLING_DATA_DIR",
            "data directory remained empty" if not leftovers else "unexpected files: " + ", ".join(leftovers),
        )
    )
    return results


def mermaid_cli_checks(work: Path, timeout: int) -> list[Result]:
    """Export every manifest Mermaid family through the real release CLI.

    Each family gets an isolated input/output directory. HTML must contain one
    embedded Mermaid SVG with native text and no fallback markup. PDF must
    contain one nonblank RGB raster XObject derived from the renderer's PNG
    output, and neither format may reproduce the raw Mermaid source as a
    fallback.
    """
    if not BINARY.is_file():
        return [Result("FAIL", "P1", MERMAID_CLI_SUMMARY, f"binary not found: {BINARY}")]
    root = work / "mermaid-cli"
    data_dir = root / "data"
    data_dir.mkdir(parents=True)
    env = {"INKLING_DATA_DIR": str(data_dir)}
    results: list[Result] = []
    html_digests: list[str] = []
    pdf_digests: list[str] = []

    for family, source, marker in MERMAID_CASES:
        directory = root / family
        directory.mkdir()
        markdown = directory / "input.md"
        html = directory / "diagram.html"
        pdf = directory / "diagram.pdf"
        markdown.write_text(
            f"# Mermaid {family}\n\n```mermaid\n{source}\n```\n",
            encoding="utf-8",
        )
        metrics: list[str] = []
        problems: list[str] = []

        for kind, destination in (("html", html), ("pdf", pdf)):
            proc = run(
                [str(BINARY), f"--export-{kind}", str(markdown), str(destination)],
                env=env,
                timeout=timeout,
            )
            if proc.returncode != 0 or not destination.is_file():
                problems.append(
                    f"{kind.upper()} export failed: "
                    + (last_lines(proc.stdout, 10) or f"exit={proc.returncode}, missing output")
                )

        if html.is_file():
            rendered = html.read_text(encoding="utf-8")
            records = [
                record
                for record in html_image_records(rendered)
                if record.get("wrapper_class") == "mermaid"
            ]
            if "render-fallback" in rendered:
                problems.append("HTML used render-fallback")
            if len(records) != 1:
                problems.append(f"HTML Mermaid image count={len(records)}, expected 1")
            else:
                record = records[0]
                decoded = data_uri_bytes(record.get("src", ""))
                if decoded is None or decoded[0] != "image/svg+xml":
                    problems.append("HTML Mermaid image is not embedded SVG data")
                else:
                    payload = decoded[1]
                    text = payload.decode("utf-8", "replace")
                    text_content = svg_text_content(payload)
                    shape_nodes = sum(
                        text.count(f"<{name}")
                        for name in ("path", "rect", "circle", "ellipse", "line", "polygon", "polyline")
                    )
                    alt = html_lib.unescape(record.get("alt", "")).strip()
                    if alt != source.strip():
                        problems.append("HTML Mermaid alt no longer identifies the exact fixture source")
                    if not payload.startswith(b"<svg") or b'id="merman"' not in payload:
                        problems.append("HTML SVG lacks the Merman root/id")
                    if payload.count(b"<text") == 0:
                        problems.append("HTML SVG has no native text")
                    if marker not in text_content:
                        problems.append(f"HTML SVG text is missing marker {marker!r}")
                    if shape_nodes == 0:
                        problems.append("HTML SVG has no visible drawing primitives")
                    if any(token in text for token in ("<script", "javascript:", "https://")):
                        problems.append("HTML SVG contains active or remote content")
                    html_digests.append(hashlib.sha256(payload).hexdigest())
                    metrics.append(f"html_svg={len(payload)}B/text={payload.count(b'<text')}/shapes={shape_nodes}")

        if pdf.is_file():
            data = pdf.read_bytes()
            objects = pdf_objects(data)
            try:
                images = pdf_rgb_image_data(objects)
            except ValueError as error:
                problems.append(f"PDF raster image is malformed: {error}")
                images = []
            if len(images) != 1:
                problems.append(f"PDF RGB image count={len(images)}, expected 1")
            else:
                image = images[0]
                width, height, rgb = int(image["width"]), int(image["height"]), bytes(image["rgb"])
                alpha = image["alpha"]
                try:
                    structure = rgb_image_structure(
                        width,
                        height,
                        rgb,
                        None if alpha is None else bytes(alpha),
                    )
                except ValueError as error:
                    problems.append(f"PDF raster image is malformed: {error}")
                else:
                    ratio = float(structure["nonwhite_ratio"])
                    colors = int(structure["colors"])
                    if width < 64 or height < 40:
                        problems.append(f"PDF raster image is unexpectedly small: {width}x{height}")
                    if not 0.01 <= ratio <= 0.99 or colors < 8:
                        problems.append(
                            f"PDF raster image is not visually structured: "
                            f"nonwhite={ratio:.1%}, colors={colors}"
                        )
                    metrics.append(
                        f"pdf_png_rgb={width}x{height}/nonwhite={ratio:.1%}/colors={colors}"
                    )
                pdf_digests.append(hashlib.sha256(rgb).hexdigest())
            pdf_text_normalized = " ".join(pdf_text(data, objects).split())
            source_normalized = " ".join(source.split())
            if source_normalized and source_normalized in pdf_text_normalized:
                problems.append("PDF reproduced the raw Mermaid source as fallback text")
            if "```" in pdf_text_normalized:
                problems.append("PDF contains a raw fenced-code fallback")
            metrics.append(f"pdf={len(data)}B")

        results.append(
            Result(
                "PASS" if not problems else "FAIL",
                "P1",
                MERMAID_CLI_PREFIX + family,
                "; ".join(problems) if problems else "; ".join(metrics),
                metrics=metrics if problems else [],
            )
        )

    distinct = len(set(html_digests)) == len(MERMAID_CASES) and len(set(pdf_digests)) == len(MERMAID_CASES)
    results.append(
        Result(
            "PASS" if distinct else "FAIL",
            "P1",
            "Mermaid family CLI outputs are distinct",
            f"html_svg_distinct={len(set(html_digests))}/{len(MERMAID_CASES)}, "
            f"pdf_raster_distinct={len(set(pdf_digests))}/{len(MERMAID_CASES)}",
        )
    )
    leftovers = sorted(str(path.relative_to(data_dir)) for path in data_dir.rglob("*"))
    results.append(
        Result(
            "PASS" if not leftovers else "FAIL",
            "P1",
            "Mermaid family export does not touch INKLING_DATA_DIR",
            "data directory remained empty" if not leftovers else "unexpected files: " + ", ".join(leftovers),
        )
    )
    return results


# ---------------------------------------------------------------------------
# GPUI source/Rich performance and GUI smoke
# ---------------------------------------------------------------------------


EDITOR_HARNESS_PACKAGE = "inkling-qa-editor"
EDITOR_HARNESS_LIB = "inkling_qa_editor"


def editor_harness_source_digest(crate: Path) -> str:
    """Hash the exact generated crate sources that affect its test binary."""
    digest = hashlib.sha256()
    for path in sorted(crate.rglob("*")):
        if not path.is_file() or path.name == "Cargo.lock":
            continue
        if "target" in path.relative_to(crate).parts:
            continue
        relative = path.relative_to(crate).as_posix().encode("utf-8")
        contents = path.read_bytes()
        digest.update(len(relative).to_bytes(8, "big"))
        digest.update(relative)
        digest.update(len(contents).to_bytes(8, "big"))
        digest.update(contents)
    return digest.hexdigest()


def set_editor_harness_identity(crate: Path) -> str:
    """Give a generated harness a Cargo identity derived from its contents.

    Cargo would otherwise reuse the fixed-name package's cached test output
    when the disposable source directory changes. The lib target keeps the
    stable import name used by the Rust probes, while the package name and
    version identify the exact source snapshot.
    """
    manifest_path = crate / "Cargo.toml"
    manifest = manifest_path.read_text(encoding="utf-8")
    digest = editor_harness_source_digest(crate)
    package_name = f"{EDITOR_HARNESS_PACKAGE}-{digest[:32]}"
    manifest, names = re.subn(
        rf'(?m)^name = "{re.escape(EDITOR_HARNESS_PACKAGE)}"$',
        f'name = "{package_name}"',
        manifest,
    )
    manifest, versions = re.subn(
        r'(?m)^version = "0\.1\.0"$',
        f'version = "0.1.0+qa.{digest[:32]}"',
        manifest,
    )
    if names != 1 or versions != 1 or "\n[dependencies]\n" not in f"\n{manifest}\n":
        raise ValueError("editor harness Cargo.toml layout changed")
    if not re.search(r"(?m)^\[lib\]$", manifest):
        manifest = manifest.replace(
            "\n[dependencies]\n",
            f'\n[lib]\nname = "{EDITOR_HARNESS_LIB}"\npath = "src/lib.rs"\n\n[dependencies]\n',
            1,
        )
    parsed = tomllib.loads(manifest)
    package = parsed.get("package", {})
    library = parsed.get("lib", {})
    if (
        package.get("name") != package_name
        or package.get("version") != f"0.1.0+qa.{digest[:32]}"
        or library.get("name") != EDITOR_HARNESS_LIB
        or library.get("path") != "src/lib.rs"
    ):
        raise ValueError("editor harness Cargo.toml identity is malformed")
    manifest_path.write_text(manifest, encoding="utf-8")
    return package_name


def editor_lock_note(state: str, lock: Path, detail: str = "") -> str:
    parts = [f"editor harness lock state={state}"]
    if lock.is_file():
        parts.append(f"sha256={hashlib.sha256(lock.read_bytes()).hexdigest()}")
    root = ROOT / "Cargo.lock"
    if root.is_file():
        parts.append(f"root_sha256={hashlib.sha256(root.read_bytes()).hexdigest()}")
    if detail:
        parts.append(detail)
    return "; ".join(parts)


def cargo_host_platform() -> str | None:
    override = os.environ.get("INKLING_QA_HOST_TRIPLE", "").strip()
    if override:
        return override
    machine = platform.machine().lower()
    system = platform.system()
    if system == "Darwin":
        return "aarch64-apple-darwin" if machine in {"arm64", "aarch64"} else "x86_64-apple-darwin"
    if system == "Linux":
        return "aarch64-unknown-linux-gnu" if machine in {"arm64", "aarch64"} else "x86_64-unknown-linux-gnu"
    if system == "Windows":
        return "aarch64-pc-windows-msvc" if machine in {"arm64", "aarch64"} else "x86_64-pc-windows-msvc"
    return None


def generate_harness_lockfile(
    manifest: Path,
    *,
    timeout: int | float | None,
) -> tuple[subprocess.CompletedProcess[str], str]:
    """Seed root lock, let Cargo offline narrow it to the editor harness graph."""
    env = {"CARGO_TARGET_DIR": str(CARGO_TARGET)}
    lock = manifest.parent / "Cargo.lock"
    root_lock = ROOT / "Cargo.lock"
    if not root_lock.is_file():
        return subprocess.CompletedProcess(
            ["cargo"], 1, stdout="reviewed root Cargo.lock is missing\n"
        ), editor_lock_note(
            "FAIL", lock, "reason=root-lock-missing; network_fallback=none"
        )
    host = cargo_host_platform()
    if host is None:
        return subprocess.CompletedProcess(
            ["cargo"], 1, stdout=f"unsupported host platform: {platform.system()}\n"
        ), editor_lock_note(
            "FAIL", lock, "reason=host-platform-unknown; network_fallback=none"
        )

    shutil.copy2(root_lock, lock)
    seed_args = [
        "cargo",
        "metadata",
        "--manifest-path",
        str(manifest),
        "--offline",
        "--format-version",
        "1",
        "--filter-platform",
        host,
    ]
    seeded = run(seed_args, env=env, timeout=timeout)
    generation = "offline"
    seed_online = False
    if seeded.returncode != 0:
        # A stale sparse index can reject a version the root lock pins (for
        # example a yanked-only mirror entry) without saying so in cache-miss
        # wording. The root lock is already copied, so an online resolution
        # still honors every reviewed pin instead of choosing new versions.
        seed_online = True
        seeded = run(
            [argument for argument in seed_args if argument != "--offline"],
            env=env,
            timeout=timeout,
        )
        generation = "online-from-root-seed"
    if seeded.returncode != 0:
        return seeded, editor_lock_note(
            "FAIL",
            lock,
            f"reason=root-lock-seed-metadata-failed; host={host}; "
            f"generation={generation}; "
            f"network_fallback={'lock-seed-online' if seed_online else 'none'}",
        )

    validate_args = [
        "cargo",
        "metadata",
        "--manifest-path",
        str(manifest),
        "--offline",
        "--locked",
        "--format-version",
        "1",
        "--filter-platform",
        host,
        "--no-deps",
    ]
    validated = run(validate_args, env=env, timeout=timeout)
    validation_online = False
    if validated.returncode != 0:
        # The lock identity is fixed by the exact root-pin comparison above, so
        # retry the locked proof once without `--offline` before failing.
        validation_online = True
        validated = run(
            [argument for argument in validate_args if argument != "--offline"],
            env=env,
            timeout=timeout,
        )
    if validated.returncode != 0:
        return validated, editor_lock_note(
            "FAIL",
            lock,
            f"reason=root-lock-locked-metadata-failed; host={host}; "
            f"generation={generation}; "
            f"network_fallback={'lock-seed-online' if seed_online or validation_online else 'none'}",
        )
    mismatch = root_lock_pin_problem(lock)
    if mismatch:
        failure = subprocess.CompletedProcess(
            validated.args, 1, stdout=(validated.stdout or "") + "\n" + mismatch + "\n"
        )
        return failure, editor_lock_note(
            "FAIL",
            lock,
            f"reason=root-lock-graph-mismatch; host={host}; generation={generation}; "
            f"network_fallback={'lock-seed-online' if seed_online or validation_online else 'none'}; "
            f"{mismatch}",
        )
    try:
        package_count = len(_lock_registry_pins(lock))
    except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError, ValueError):
        package_count = 0
    return validated, editor_lock_note(
        "seeded-root-metadata",
        lock,
        f"host={host}; registry_packages={package_count}; graph=root-reviewed; "
        f"generation={generation}; "
        f"network_fallback={'lock-seed-online' if seed_online or validation_online else 'none'}",
    )


def prepare_editor_harness(
    work: Path,
    *,
    timeout: int | float | None,
) -> tuple[Path | None, str]:
    """Copy the editor module tree into a disposable crate.

    `src/editor.rs` owns sibling modules, so including it from a fixed path in
    the repository is brittle. A disposable crate lets `mod blocks;` resolve to
    `src/editor/blocks.rs` exactly as it does in the product package.
    """
    if not (EDITOR_HARNESS / "Cargo.toml").is_file():
        return None, "editor harness template is missing"
    tables, error = pure_table_source()
    if tables is None:
        return None, error
    crate = work / "editor-harness"
    if crate.exists():
        shutil.rmtree(crate)
    shutil.copytree(
        EDITOR_HARNESS,
        crate,
        ignore=shutil.ignore_patterns("target", "Cargo.lock"),
    )
    (crate / "src").mkdir(exist_ok=True)
    (crate / "src" / "tables.rs").write_text(tables, encoding="utf-8")
    shutil.copy2(ROOT / "src" / "editor.rs", crate / "src" / "editor.rs")
    for module in (
        "assets.rs",
        "diagnostics.rs",
        "document.rs",
        "durability.rs",
        "i18n.rs",
        "media.rs",
        "media_remote.rs",
    ):
        shutil.copy2(ROOT / "src" / module, crate / "src" / module)
    shutil.copytree(ROOT / "src" / "rendering", crate / "src" / "rendering")
    shutil.copytree(ROOT / "src" / "platform", crate / "src" / "platform")
    editor_dir = ROOT / "src" / "editor"
    if editor_dir.is_dir():
        shutil.copytree(editor_dir, crate / "src" / "editor")
    editor_source = read_source("src/editor.rs")
    for module in sorted(set(re.findall(r"(?m)^\s*mod\s+([A-Za-z_][A-Za-z0-9_]*);", editor_source))):
        if (crate / "src" / f"{module}.rs").is_file() or (crate / "src" / module).is_dir():
            continue
        for candidate in (ROOT / "src" / f"{module}.rs", ROOT / "src" / "editor" / f"{module}.rs"):
            if candidate.is_file():
                destination = crate / "src" / f"{module}.rs"
                if candidate.parent.name == "editor":
                    destination = crate / "src" / "editor" / f"{module}.rs"
                    destination.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(candidate, destination)
                break
    try:
        set_editor_harness_identity(crate)
    except (OSError, ValueError) as error:
        return None, f"editor harness identity could not be prepared: {error}"
    lockfile, note = generate_harness_lockfile(crate / "Cargo.toml", timeout=timeout)
    if lockfile.returncode != 0:
        detail = last_lines(lockfile.stdout, 16)
        if note:
            detail += f"\n{note}"
        return None, f"editor harness lockfile could not be generated: {detail}"
    return crate, note


PERF_EXPECTATIONS = {
    "rich_small_native": ("小型 Native Rich 键入性能", 33.0),
    "rich_dense_mixed_100KiB": ("100 KiB 密集混合 Rich 键入性能", 33.0),
    "rich_prose_80KiB": ("80 KiB 典型散文 Rich 键入性能", 33.0),
    "rich_native_1MiB": ("1 MiB Native Rich 键入性能", 50.0),
    "rich_native_5MiB": ("5 MiB Native Rich 普通键入性能", 50.0),
    "source_10MiB": ("10 MiB Source 键入性能", 80.0),
}
PERF_SURFACES = {
    "rich_small_native": {"native"},
    "rich_dense_mixed_100KiB": {"native"},
    "rich_prose_80KiB": {"native"},
    "rich_native_1MiB": {"native"},
    "rich_native_5MiB": {"native"},
    "source_10MiB": {"source"},
}
PERF_BYTE_RANGES = {
    "rich_small_native": (1, 2 << 10),
    "rich_dense_mixed_100KiB": (95 << 10, 102 << 10),
    "rich_prose_80KiB": (80_000, 81_000),
    "rich_native_1MiB": (1 << 20, 1 << 21),
    "rich_native_5MiB": (5 << 20, (5 << 20) + 512),
    "source_10MiB": (10 << 20, 11 << 20),
}
# The 5 MiB probe separately accounts for the first ATX-demoting keystroke and
# the steady-state keystrokes that follow it. Both are product targets.
PERF_FIRST_KEY_EXPECTATIONS = {
    "rich_native_5MiB": ("5 MiB Native Rich 首键性能", 50.0),
}
# Product targets above are reported as GAP, not FAIL, because hosted runners
# are noisy. A gross regression must still fail, so the 5 MiB class also has
# deliberately wide hard ceilings. Local baselines are about 23 ms first_key
# and 3 ms edit p95; these ceilings are 10-100x that baseline and match the
# hard assertions in tests/qa/editor-harness/tests/rich_perf.rs.
PERF_REGRESSION_CEILINGS = {
    "rich_native_5MiB": {
        "first_key_ms": 500.0,
        "edit_p95_ms": 300.0,
    },
}
# The structural-newline class is a first-class product target with the
# stricter r6-local cold/warm p50/p95/max ceilings of 30/75/120 ms. It must
# also prove the local-rebase path per sample: unchanged committed parser root,
# no new parser run, and every sample taking the local rebase. Any miss is a
# hard CI failure, never a report-only GAP. Candidate-r4's single 50 ms ceiling
# is intentionally not defined here so the two budgets cannot disagree.
#
# Comparisons are inclusive here (`value > ceiling` fails) and must stay in
# lockstep with the `<=` assertions in tests/qa/editor-harness/tests/rich_perf.rs:
# a sample exactly at a ceiling passes in both layers.
PERF_STRUCTURAL_EDIT_CEILINGS_MS = {
    "p50": 30.0,
    "p95": 75.0,
    "max": 120.0,
}
PERF_STRUCTURAL_EDIT_SAMPLES = 48
PERF_COMMON_REQUIRED_FIELDS = (
    "open_p50_ms",
    "open_p95_ms",
    "open_max_ms",
    "open_samples",
    "open_kind",
    "edit_p50_ms",
    "edit_p95_ms",
    "edit_max_ms",
    "edit_samples",
    "rss_kib",
    "rss_scope",
    "rss_source",
    "platform",
)
PERF_FIVE_MIB_REQUIRED_FIELDS = PERF_COMMON_REQUIRED_FIELDS + (
    "first_heading_demotion_ms",
    "first_key_ms",
    "first_key_budget_ms",
    "edit_kind",
    "edit_target_p50_ms",
    "edit_target_p95_ms",
    "heading_demotion_first_ms",
    "heading_demotion_p50_ms",
    "heading_demotion_p95_ms",
    "heading_demotion_max_ms",
    "heading_demotion_samples",
    "heading_demotion_kind",
    "heading_reset_excluded",
    "structural_edit_p50_ms",
    "structural_edit_p95_ms",
    "structural_edit_max_ms",
    "structural_edit_samples",
    "structural_edit_distribution",
    "structural_edit_p50_budget_ms",
    "structural_edit_p95_budget_ms",
    "structural_edit_max_budget_ms",
    "structural_cold_p95_ne_max",
    "structural_warm_p95_ne_max",
    "structural_edit_bytes",
    "structural_edit_kind",
    "structural_edit_path",
    "structural_edit_fidelity",
    "structural_ui_parser_runs",
    "structural_ui_overlapping_parser_runs",
    "structural_background_parser_runs",
    "structural_semantic_parser_runs",
    "structural_semantic_overlapping_parser_runs",
    "structural_semantic_build_sync",
    "structural_parser_runs_before",
    "structural_parser_runs_after",
    "structural_local_rebases",
    "structural_root_preserved",
    "structural_cold_successes",
    "structural_warm_successes",
    "structural_cold_parser_runs",
    "structural_warm_parser_runs",
    "structural_cold_overlapping_parser_runs",
    "structural_warm_overlapping_parser_runs",
    "structural_cold_layout_rebases",
    "structural_warm_layout_rebases",
    "structural_cold_isolated",
    "structural_cold_first_ms",
    "structural_cold_p50_ms",
    "structural_cold_p95_ms",
    "structural_cold_max_ms",
    "structural_cold_samples",
    "structural_warm_first_ms",
    "structural_warm_p50_ms",
    "structural_warm_p95_ms",
    "structural_warm_max_ms",
    "structural_warm_samples",
    "structural_p95_ne_max",
)
PERF_REQUIRED_FIELDS = {
    probe: PERF_COMMON_REQUIRED_FIELDS for probe in PERF_EXPECTATIONS
}
PERF_REQUIRED_FIELDS["rich_native_5MiB"] = PERF_FIVE_MIB_REQUIRED_FIELDS
PERF_FIXED_FIELDS = {
    "rich_native_5MiB": {
        "edit_kind": "normal_after_demotion",
        "heading_demotion_kind": "rotated_isolated_atx",
        "heading_reset_excluded": "true",
        "structural_edit_bytes": "1",
        "structural_edit_kind": "paragraph_newline",
        "structural_edit_distribution": "warm",
        "structural_edit_path": "paragraph_leading_blank_local_rebase",
        "structural_edit_fidelity": "exact",
        "structural_edit_p50_budget_ms": "30.0",
        "structural_edit_p95_budget_ms": "75.0",
        "structural_edit_max_budget_ms": "120.0",
        "structural_ui_parser_runs": "0",
        "structural_ui_overlapping_parser_runs": "0",
        "structural_background_parser_runs": "1",
        "structural_semantic_parser_runs": "1",
        "structural_semantic_overlapping_parser_runs": "0",
        "structural_semantic_build_sync": "true",
        "structural_root_preserved": "true",
        "structural_cold_isolated": "true",
    },
}

OFFSCREEN_REQUIRED_TESTS = (
    "native_table_click_navigation_escape_and_undo_are_source_exact",
    "native_large_table_scrolls_near_end_and_edits_one_cell_with_exact_bytes",
    "native_task_checkbox_click_is_precise_and_one_undo_unit",
    "native_rich_keeps_the_source_selection_used_by_wrap_commands",
    "reversed_selection_survives_modes_and_rich_uses_native",
    "native_wrap_selection_survives_entering_source_without_a_frame_flush",
    "native_scroll_restore_uses_wrapped_rows_after_layout",
    "large_native_rich_keeps_exact_selection",
    "source_ten_mib_typing_is_exact_and_interactive",
    "native_rich_one_mib_typing_is_exact_and_interactive",
    "rich_small_native_typing_is_exact_and_interactive",
    "rich_dense_mixed_typing_is_exact_and_interactive",
    "rich_prose_typing_is_exact_on_the_editor_selected_surface",
    "cross_surface_undo_uses_one_document_history",
    "native_leading_blank_newline_keeps_history_ime_fold_and_rich_on_one_parse",
    "native_leading_blank_newline_preserves_crlf_selection_scroll_and_history",
    "native_leading_blank_removal_rejects_nonblank_unowned_lines",
    "native_blank_removal_rejects_unique_paragraph_separator",
    "structural_newline_before_non_paragraph_roots_falls_back_exactly",
)


def parse_perf_metrics(metrics: list[str]) -> dict[str, dict[str, str]]:
    parsed: dict[str, dict[str, str]] = {}
    for line in metrics:
        parts = line.split()
        if len(parts) < 2 or parts[0] != "PERF":
            continue
        values: dict[str, str] = {}
        for part in parts[2:]:
            if "=" in part:
                key, raw = part.split("=", 1)
                values[key] = raw
        parsed[parts[1]] = values
    return parsed


def marker_fields(line: str) -> dict[str, str]:
    values: dict[str, str] = {}
    for part in line.split()[1:]:
        if "=" in part:
            key, raw = part.split("=", 1)
            values[key] = raw
    return values


def libtest_named_results(output: str) -> dict[str, str]:
    """Extract libtest results from either captured or interleaved transcripts.

    ``--show-output`` prints the canonical ``test NAME ... ok`` line and places
    test stdout in a later section. ``--nocapture`` can put that stdout on the
    same line as ``test NAME ...`` and write the result token on a later line.
    Return both shapes so the acceptance gate sees the real Cargo transcript.
    """
    results: dict[str, str] = {}
    pending: str | None = None
    for line in strip_ansi(output).splitlines():
        match = re.match(r"^\s*test (?P<name>\S+) \.\.\.(?P<suffix>.*)$", line)
        if match:
            name = match.group("name")
            suffix = match.group("suffix")
            status = suffix.strip()
            if status in {"ok", "FAILED", "ignored"}:
                results[name] = status
                pending = None
            else:
                pending = name
            continue
        if pending is not None and line.strip() in {"ok", "FAILED", "ignored"}:
            results[pending] = line.strip()
            pending = None
    return results


def offscreen_acceptance_problem(output: str) -> str:
    """Require the named non-GUI editor/table tests and their exactness markers."""
    output = strip_ansi(output)
    problems: list[str] = []
    named_results = libtest_named_results(output)
    missing = [
        name
        for name in OFFSCREEN_REQUIRED_TESTS
        if named_results.get(name) != "ok"
    ]
    if missing:
        problems.append("required offscreen tests did not pass: " + ", ".join(missing))

    small_rows = [
        marker_fields(line)
        for line in output.splitlines()
        if line.strip().startswith("NATIVE_TABLE ")
    ]
    if not small_rows:
        problems.append("the 121-row Native table probe did not report NATIVE_TABLE")
    else:
        row = small_rows[-1]
        if row.get("rows") != "121" or row.get("surface") != "native" or row.get("fidelity") != "exact":
            problems.append("the 121-row Native table probe did not prove exact Native editing")

    large_rows = [
        marker_fields(line)
        for line in output.splitlines()
        if line.strip().startswith("NATIVE_TABLE_LARGE ")
    ]
    if not large_rows:
        problems.append("the 50,000-row Native table probe did not report NATIVE_TABLE_LARGE")
    else:
        row = large_rows[-1]
        try:
            row_count = int(row.get("rows", "0"))
            byte_count = int(row.get("bytes", "0"))
        except ValueError:
            row_count = 0
            byte_count = 0
        if row.get("surface") != "native" or row.get("fidelity") != "exact":
            problems.append("the 50,000-row Native table probe lost exact source fidelity")
        if row_count != 50_001:
            problems.append(f"the large table probe reported rows={row_count}, expected 50001")
        if not ((4 << 20) <= byte_count <= (7 << 20)):
            problems.append(f"the large table probe reported bytes={byte_count}, expected about 5 MiB")
        if row.get("painted_rows") != "bounded":
            problems.append("the large table probe did not prove that painting is viewport-bounded")
        for field in ("scroll_ms", "edit_ms", "undo_ms"):
            if field not in row:
                problems.append(f"the large table probe did not report {field}")
    return "; ".join(problems)


def perf_problem(parsed: dict[str, dict[str, str]]) -> str:
    import math

    problems: list[str] = []
    for probe, (_, budget) in PERF_EXPECTATIONS.items():
        values = parsed.get(probe)
        if values is None:
            problems.append(f"{probe} did not report PERF metrics")
            continue
        if values.get("fidelity") != "exact":
            problems.append(f"{probe} did not prove exact text fidelity")
        if values.get("surface") not in PERF_SURFACES[probe]:
            problems.append(
                f"{probe} reported surface={values.get('surface')!r}; "
                f"allowed {sorted(PERF_SURFACES[probe])}"
            )
        try:
            byte_count = int(values["bytes"])
        except (KeyError, ValueError):
            problems.append(f"{probe} did not report its sample size")
        else:
            low, high = PERF_BYTE_RANGES[probe]
            if not low <= byte_count <= high:
                problems.append(
                    f"{probe} reported bytes={byte_count}, expected {low}..{high}"
                )

        for field in PERF_REQUIRED_FIELDS[probe]:
            if field not in values:
                problems.append(f"{probe} did not report {field}")
        if values.get("open_kind") != "warm_reopen":
            problems.append(
                f"{probe} reported open_kind={values.get('open_kind')!r}; "
                "expected 'warm_reopen'"
            )
        for field, expected in PERF_FIXED_FIELDS.get(probe, {}).items():
            if field in values and values[field] != expected:
                problems.append(
                    f"{probe} reported {field}={values[field]!r}, expected {expected!r}"
                )

        numeric: dict[str, float] = {}
        for field, raw in values.items():
            if field == "rss_kib" and raw == "unavailable":
                continue
            if not field.endswith(("_ms", "_samples", "_bytes", "_kib")):
                continue
            try:
                number = float(raw)
            except ValueError:
                problems.append(f"{probe} has a non-numeric {field}={raw!r}")
                continue
            if not math.isfinite(number):
                problems.append(f"{probe} has a non-finite {field}={raw!r}")
                continue
            if number < 0:
                problems.append(f"{probe} has a negative {field}={raw!r}")
                continue
            if field.endswith(("_samples", "_bytes")) and not number.is_integer():
                problems.append(f"{probe} has a non-integer {field}={raw!r}")
                continue
            if field.endswith("_samples") and number <= 0:
                problems.append(f"{probe} has a non-positive {field}={raw!r}")
                continue
            numeric[field] = number

        for field, ceiling in PERF_REGRESSION_CEILINGS.get(probe, {}).items():
            value = numeric.get(field)
            if value is not None and value > ceiling:
                problems.append(
                    f"{probe} {field}={value:g} ms exceeds the "
                    f"{ceiling:g} ms regression ceiling"
                )

        try:
            p95_value = float(values["edit_p95_ms"])
        except (KeyError, ValueError):
            problems.append(f"{probe} has incomplete p95 or budget metrics")
            continue
        if not math.isfinite(p95_value):
            problems.append(f"{probe} has a non-finite p95={values['edit_p95_ms']!r}")
            continue
        if "budget_ms" in values:
            try:
                reported_budget = float(values["budget_ms"])
            except ValueError:
                problems.append(f"{probe} has incomplete p95 or budget metrics")
                continue
            if not math.isfinite(reported_budget):
                problems.append(
                    f"{probe} has a non-finite budget_ms={values['budget_ms']!r}"
                )
            elif abs(reported_budget - budget) > 0.01:
                problems.append(
                    f"{probe} reported budget_ms={reported_budget:g}, expected {budget:g}"
                )
        else:
            problems.append(f"{probe} has incomplete p95 or budget metrics")
        if p95_value < 0 or p95_value > 60_000:
            problems.append(f"{probe} has an implausible p95={p95_value:g}")

        # Validate each reported distribution has the expected ordering. This
        # catches stale/changed reporters without turning a slow sample into a
        # scheduler-sensitive Rust panic.
        for prefix in ("open", "edit", "heading_demotion", "structural_edit"):
            fields = (f"{prefix}_p50_ms", f"{prefix}_p95_ms", f"{prefix}_max_ms")
            if all(field in numeric for field in fields):
                p50, p95, maximum = (numeric[field] for field in fields)
                if not p50 <= p95 <= maximum:
                    problems.append(
                        f"{probe} reported {prefix} p50/p95/max out of order: "
                        f"{p50:g}/{p95:g}/{maximum:g}"
                    )

        if probe == "rich_native_5MiB":
            for prefix in ("structural_cold", "structural_warm"):
                fields = (
                    f"{prefix}_p50_ms",
                    f"{prefix}_p95_ms",
                    f"{prefix}_max_ms",
                    f"{prefix}_samples",
                )
                try:
                    p50, p95_value, maximum, samples = (
                        float(values[field]) for field in fields
                    )
                except (KeyError, ValueError):
                    problems.append(f"{probe} has incomplete {prefix} timing")
                    continue
                if samples < 40 or not samples.is_integer():
                    problems.append(
                        f"{probe} reported {prefix}_samples={samples:g}; expected at least 40"
                    )
                if not p50 <= p95_value <= maximum:
                    problems.append(
                        f"{probe} reported {prefix} p50/p95/max out of order: "
                        f"{p50:g}/{p95_value:g}/{maximum:g}"
                    )
                if maximum > PERF_STRUCTURAL_EDIT_CEILINGS_MS["max"]:
                    problems.append(
                        f"{probe} {prefix} edit+draw max={maximum:g} ms exceeds "
                        f"{PERF_STRUCTURAL_EDIT_CEILINGS_MS['max']:g} ms"
                    )
                if p50 > PERF_STRUCTURAL_EDIT_CEILINGS_MS["p50"]:
                    problems.append(
                        f"{probe} {prefix} edit+draw p50={p50:g} ms exceeds "
                        f"{PERF_STRUCTURAL_EDIT_CEILINGS_MS['p50']:g} ms"
                    )
                if p95_value > PERF_STRUCTURAL_EDIT_CEILINGS_MS["p95"]:
                    problems.append(
                        f"{probe} {prefix} edit+draw p95={p95_value:g} ms exceeds "
                        f"{PERF_STRUCTURAL_EDIT_CEILINGS_MS['p95']:g} ms"
                    )
            edit_fields = (
                "structural_edit_p50_ms",
                "structural_edit_p95_ms",
                "structural_edit_max_ms",
                "structural_edit_samples",
            )
            try:
                edit_p50, edit_p95, edit_max, edit_samples = (
                    float(values[field]) for field in edit_fields
                )
            except (KeyError, ValueError):
                problems.append(f"{probe} has incomplete structural edit timing")
            else:
                if edit_samples < 40 or not edit_samples.is_integer():
                    problems.append(
                        f"{probe} reported structural_edit_samples={edit_samples:g}; "
                        "expected at least 40"
                    )
                if not edit_p50 <= edit_p95 <= edit_max:
                    problems.append(
                        f"{probe} reported structural edit p50/p95/max out of order: "
                        f"{edit_p50:g}/{edit_p95:g}/{edit_max:g}"
                    )
                if edit_max > PERF_STRUCTURAL_EDIT_CEILINGS_MS["max"]:
                    problems.append(
                        f"{probe} structural edit+draw max={edit_max:g} ms exceeds "
                        f"{PERF_STRUCTURAL_EDIT_CEILINGS_MS['max']:g} ms"
                    )
                if edit_p50 > PERF_STRUCTURAL_EDIT_CEILINGS_MS["p50"]:
                    problems.append(
                        f"{probe} structural edit+draw p50={edit_p50:g} ms exceeds "
                        f"{PERF_STRUCTURAL_EDIT_CEILINGS_MS['p50']:g} ms"
                    )
                if edit_p95 > PERF_STRUCTURAL_EDIT_CEILINGS_MS["p95"]:
                    problems.append(
                        f"{probe} structural edit+draw p95={edit_p95:g} ms exceeds "
                        f"{PERF_STRUCTURAL_EDIT_CEILINGS_MS['p95']:g} ms"
                    )
            try:
                ui_parsers = int(values["structural_ui_parser_runs"])
                ui_overlaps = int(values["structural_ui_overlapping_parser_runs"])
                background_parsers = int(values["structural_background_parser_runs"])
                semantic_parsers = int(values["structural_semantic_parser_runs"])
                semantic_overlaps = int(
                    values["structural_semantic_overlapping_parser_runs"]
                )
                cold_successes = int(values["structural_cold_successes"])
                warm_successes = int(values["structural_warm_successes"])
                cold_parsers = int(values["structural_cold_parser_runs"])
                warm_parsers = int(values["structural_warm_parser_runs"])
                cold_overlaps = int(
                    values["structural_cold_overlapping_parser_runs"]
                )
                warm_overlaps = int(
                    values["structural_warm_overlapping_parser_runs"]
                )
            except (KeyError, ValueError):
                problems.append(f"{probe} has invalid structural parser counters")
            else:
                if ui_parsers != 0:
                    problems.append(
                        f"{probe} structural UI parser runs={ui_parsers}; expected 0"
                    )
                if ui_overlaps != 0:
                    problems.append(
                        f"{probe} structural UI overlapping parser runs={ui_overlaps}; "
                        "expected 0"
                    )
                if not 0 <= background_parsers <= 1:
                    problems.append(
                        f"{probe} structural background parser runs={background_parsers}; "
                        "expected at most 1"
                    )
                if semantic_parsers != background_parsers:
                    problems.append(
                        f"{probe} semantic parser runs={semantic_parsers} do not match "
                        f"background counter={background_parsers}"
                    )
                if semantic_overlaps != 0:
                    problems.append(
                        f"{probe} semantic overlapping parser runs={semantic_overlaps}; "
                        "expected 0"
                    )
                if cold_parsers != 0 or warm_parsers != 0:
                    problems.append(
                        f"{probe} structural parser deltas cold/warm="
                        f"{cold_parsers}/{warm_parsers}; expected 0/0"
                    )
                if cold_overlaps != 0 or warm_overlaps != 0:
                    problems.append(
                        f"{probe} structural overlapping parser deltas cold/warm="
                        f"{cold_overlaps}/{warm_overlaps}; expected 0/0"
                    )
                if ui_parsers != cold_parsers + warm_parsers:
                    problems.append(
                        f"{probe} structural UI parser total does not match cold+warm deltas"
                    )
                if ui_overlaps != cold_overlaps + warm_overlaps:
                    problems.append(
                        f"{probe} structural UI overlap total does not match cold+warm deltas"
                    )

                for group, successes in (
                    ("cold", cold_successes),
                    ("warm", warm_successes),
                ):
                    samples = numeric.get(f"structural_{group}_samples")
                    if samples is not None and successes != int(samples) + 1:
                        problems.append(
                            f"{probe} structural {group} successes={successes}; "
                            f"expected first sample plus {int(samples)} measured samples"
                        )
                    raw = values.get(f"structural_{group}_layout_rebases", "")
                    try:
                        hits_raw, total_raw = raw.split("/", 1)
                        hits, total = int(hits_raw), int(total_raw)
                    except ValueError:
                        problems.append(
                            f"{probe} has invalid structural {group} layout rebases={raw!r}"
                        )
                    else:
                        if total != successes:
                            problems.append(
                                f"{probe} structural {group} layout rebase denominator="
                                f"{total}; expected {successes} successful samples"
                            )
                        if not 0 <= hits <= total:
                            problems.append(
                                f"{probe} structural {group} layout rebases={hits}/{total}; "
                                "hit count is outside the sample range"
                            )

                expected_local = f"{cold_successes}/{warm_successes}"
                if values.get("structural_local_rebases") != expected_local:
                    problems.append(
                        f"{probe} structural_local_rebases="
                        f"{values.get('structural_local_rebases')!r}; expected "
                        f"{expected_local!r}"
                    )

            sample_count = numeric.get("edit_samples")
            if sample_count is not None and sample_count < 40:
                problems.append(
                    f"{probe} reported only {sample_count:g} steady samples; expected at least 40"
                )
            demotion_count = numeric.get("heading_demotion_samples")
            if demotion_count is not None and demotion_count < 2:
                problems.append(
                    f"{probe} reported only {demotion_count:g} repeated "
                    "demotions; expected at least 2"
                )
            first_key = numeric.get("first_key_ms")
            first_demotion = numeric.get("first_heading_demotion_ms")
            if (
                first_key is not None
                and first_demotion is not None
                and abs(first_key - first_demotion) > 0.011
            ):
                problems.append(
                    f"{probe} first_key_ms={first_key:g} does not match "
                    f"first_heading_demotion_ms={first_demotion:g}"
                )
            first_budget = numeric.get("first_key_budget_ms")
            expected_first_budget = PERF_FIRST_KEY_EXPECTATIONS[probe][1]
            if (
                first_budget is not None
                and abs(first_budget - expected_first_budget) > 0.01
            ):
                problems.append(
                    f"{probe} reported first_key_budget_ms={first_budget:g}, "
                    f"expected {expected_first_budget:g}"
                )

        if probe == "rich_native_5MiB":
            structural_samples = numeric.get("structural_edit_samples")
            if (
                structural_samples is not None
                and structural_samples != PERF_STRUCTURAL_EDIT_SAMPLES
            ):
                problems.append(
                    f"{probe} reported {structural_samples:g} structural "
                    f"edits; expected exactly {PERF_STRUCTURAL_EDIT_SAMPLES}"
                )
            for group in ("cold", "warm"):
                samples = numeric.get(f"structural_{group}_samples")
                if (
                    samples is not None
                    and samples != PERF_STRUCTURAL_EDIT_SAMPLES
                ):
                    problems.append(
                        f"{probe} reported structural_{group}_samples={samples:g}; "
                        f"expected exactly {PERF_STRUCTURAL_EDIT_SAMPLES}"
                    )
            if values.get("structural_root_preserved") != "true":
                problems.append(
                    f"{probe} structural_root_preserved="
                    f"{values.get('structural_root_preserved')!r}; expected 'true'"
                )
            parser_before = values.get("structural_parser_runs_before")
            parser_after = values.get("structural_parser_runs_after")
            if parser_before is not None and parser_after is not None:
                try:
                    before_count = int(parser_before)
                    after_count = int(parser_after)
                except ValueError:
                    problems.append(
                        f"{probe} reported non-integer structural parser runs "
                        f"{parser_before!r}/{parser_after!r}"
                    )
                else:
                    if before_count != after_count:
                        problems.append(
                            f"{probe} ran the parser during a structural local "
                            f"rebase ({before_count} -> {after_count})"
                        )

        rss = values.get("rss_kib")
        if values.get("rss_scope") != "process":
            problems.append(
                f"{probe} reported rss_scope={values.get('rss_scope')!r}; expected 'process'"
            )
        rss_source = values.get("rss_source")
        perf_platform = values.get("platform")
        if rss == "unavailable":
            if rss_source != "unavailable":
                problems.append(
                    f"{probe} reported unavailable RSS from rss_source={rss_source!r}"
                )
        elif rss is not None:
            if rss_source not in {"procfs", "ps"}:
                problems.append(
                    f"{probe} reported numeric RSS without a procfs/ps source: {rss_source!r}"
                )
            elif perf_platform == "windows":
                problems.append(
                    f"{probe} reported numeric RSS on Windows; "
                    "the Windows probe reports unavailable"
                )
            elif rss_source == "procfs" and perf_platform != "linux":
                problems.append(
                    f"{probe} reported procfs RSS on platform={perf_platform!r}"
                )
            elif rss_source == "ps" and perf_platform != "macos":
                problems.append(
                    f"{probe} reported ps RSS on platform={perf_platform!r}"
                )
            try:
                rss_value = int(rss)
            except (TypeError, ValueError):
                problems.append(f"{probe} reported invalid process RSS={rss!r}")
            else:
                if rss_value <= 0:
                    problems.append(
                        f"{probe} reported non-positive process RSS={rss_value} KiB"
                    )
    return "; ".join(problems)


def performance_gaps(metrics: list[str]) -> list[Result]:
    import math

    parsed = parse_perf_metrics(metrics)
    gaps: list[Result] = []
    for probe, (title, budget) in PERF_EXPECTATIONS.items():
        values = parsed.get(probe)
        if not values:
            continue
        try:
            p95 = float(values["edit_p95_ms"])
            load = float(values.get("load_mode_ms", values.get("load_ms", "0")))
        except (KeyError, ValueError):
            continue
        if not math.isfinite(p95) or p95 <= budget:
            continue
        surface = values.get("surface", "unknown")
        surface_label = {
            "zorite": "Zorite",
            "native": "Native",
            "source": "Source",
        }.get(surface, surface)
        gaps.append(
            Result(
                "GAP",
                "P1",
                title,
                f"实际表面 {surface_label}，产品目标 p95 ≤ {budget:g} ms；"
                f"本轮实测 p50={values.get('edit_p50_ms', '?')} ms，"
                f"p95={p95:.2f} ms，max={values.get('edit_max_ms', '?')} ms，"
                f"载入/切模式={load:.1f} ms，文本保真=exact，"
                f"样本 {values.get('bytes', '?')} 字节。",
            )
        )

    for probe, (title, budget) in PERF_FIRST_KEY_EXPECTATIONS.items():
        values = parsed.get(probe)
        if not values:
            continue
        try:
            first_key = float(values["first_key_ms"])
            load = float(values.get("load_mode_ms", values.get("load_ms", "0")))
        except (KeyError, ValueError):
            continue
        if not math.isfinite(first_key) or first_key <= budget:
            continue
        surface = values.get("surface", "unknown")
        surface_label = {
            "zorite": "Zorite",
            "native": "Native",
            "source": "Source",
        }.get(surface, surface)
        gaps.append(
            Result(
                "GAP",
                "P1",
                title,
                f"实际表面 {surface_label}，首键目标 ≤ {budget:g} ms；"
                f"本轮实测 first_key={first_key:.2f} ms，"
                f"载入/切模式={load:.1f} ms，文本保真=exact，"
                f"样本 {values.get('bytes', '?')} 字节。",
            )
        )
    return gaps


def editor_perf_checks(work: Path, timeout: int) -> list[Result]:
    crate, preparation_note = prepare_editor_harness(work, timeout=timeout)
    if crate is None:
        return [
            Result("FAIL", "P0", OFFSCREEN_ACCEPTANCE, preparation_note),
            Result(
                "FAIL",
                "P0",
                "source and Rich GPUI performance",
                preparation_note,
            ),
        ]

    behavior_targets = ("native_table", "task_click")
    behavior_proc, behavior_note = cargo_run(
        [
            "test",
            "--release",
            "--manifest-path",
            str(crate / "Cargo.toml"),
            *[flag for target in behavior_targets for flag in ("--test", target)],
            "--no-fail-fast",
            "--",
            "--show-output",
            "--test-threads=1",
        ],
        timeout=timeout,
    )
    if behavior_proc.returncode == 124:
        detail = last_lines(behavior_proc.stdout, 30) or "the behavior targets timed out without output"
        detail += (
            "\nbehavior_cargo status=FAIL exit=124 targets=native_table,task_click"
            "\nrich_perf_cargo status=NOT_RUN exit=n/a target=rich_perf"
        )
        if preparation_note:
            detail += "\n" + preparation_note
        return [
            Result("FAIL", "P0", OFFSCREEN_ACCEPTANCE, detail),
            Result("FAIL", "P0", "source and Rich GPUI performance", detail),
        ]

    perf_proc, perf_note = cargo_run(
        [
            "test",
            "--release",
            "--manifest-path",
            str(crate / "Cargo.toml"),
            "--test",
            "rich_perf",
            "--no-fail-fast",
            "--",
            "--show-output",
            "--test-threads=1",
        ],
        timeout=timeout,
    )
    behavior_status = "PASS" if behavior_proc.returncode == 0 else "FAIL"
    perf_status = "PASS" if perf_proc.returncode == 0 else "FAIL"
    cargo_status = (
        f"behavior_cargo status={behavior_status} exit={behavior_proc.returncode} "
        "targets=native_table,task_click; "
        f"rich_perf_cargo status={perf_status} exit={perf_proc.returncode} target=rich_perf"
    )
    notes = "\n".join(
        value
        for value in (preparation_note, behavior_note, perf_note)
        if value
    )
    plain_stdout = strip_ansi(perf_proc.stdout)
    metrics = [
        "PERF " + line.split("PERF ", 1)[1].strip()
        for line in plain_stdout.splitlines()
        if "PERF " in line
    ]
    parsed = parse_perf_metrics(metrics)
    problem = perf_problem(parsed)
    acceptance_problem = offscreen_acceptance_problem(
        behavior_proc.stdout + "\n" + perf_proc.stdout
    )

    behavior_detail = ""
    if behavior_proc.returncode != 0:
        behavior_detail = last_lines(behavior_proc.stdout, 30)
    if acceptance_problem:
        behavior_detail = "\n".join(
            value for value in (behavior_detail, acceptance_problem) if value
        )
    if perf_proc.returncode != 0:
        rich_failure = last_lines(perf_proc.stdout, 30)
        behavior_detail = "\n".join(
            value for value in (behavior_detail, rich_failure) if value
        )
    behavior_detail = "\n".join(
        value for value in (behavior_detail, cargo_status, notes) if value
    )

    perf_detail = last_lines(perf_proc.stdout, 30) if perf_proc.returncode != 0 else ""
    if problem:
        perf_detail = "\n".join(
            value for value in (perf_detail, problem) if value
        )
    perf_detail = "\n".join(
        value for value in (perf_detail, cargo_status, notes) if value
    )

    acceptance_detail = "121-row and 50,001-row Native tables, tasks, editor modes, and cross-surface undo passed"
    if acceptance_problem or behavior_proc.returncode != 0:
        acceptance_detail = behavior_detail
    else:
        acceptance_detail = "\n".join(
            value for value in (acceptance_detail, cargo_status, notes) if value
        )
    results = [
        Result(
            "PASS" if behavior_proc.returncode == 0 and not acceptance_problem else "FAIL",
            "P0",
            OFFSCREEN_ACCEPTANCE,
            acceptance_detail,
        ),
        Result(
            "PASS" if perf_proc.returncode == 0 and not problem else "FAIL",
            "P0",
            "source and Rich GPUI performance",
            perf_detail,
            metrics=metrics,
        )
    ]
    results.extend(performance_gaps(metrics))
    return results


def smoke_success_marker(output: str) -> str | None:
    """Return the self-check success marker containing every required capability."""
    required = ("tri-view", "reader", "undo", "recovery state", "save", "scan/search")
    for line in output.splitlines():
        marker = line.strip()
        folded = marker.casefold()
        if (
            folded.startswith("inkling:")
            and " passed; no global recovery writes" in folded
            and all(capability in folded for capability in required)
        ):
            return marker
    return None


def smoke_check(work: Path, timeout: int) -> list[Result]:
    if not BINARY.is_file():
        return [Result("FAIL", "P0", "GUI smoke test", f"binary not found: {BINARY}")]
    data_dir = work / "smoke-data"
    data_dir.mkdir()
    cwd = work / "smoke-cwd"
    cwd.mkdir()
    proc = run(
        [str(BINARY), "--smoke-test"],
        cwd=cwd,
        env={"INKLING_DATA_DIR": str(data_dir)},
        timeout=timeout,
    )
    output = proc.stdout
    capability = smoke_success_marker(output)
    if proc.returncode == 0 and capability is not None:
        return [
            Result(
                "PASS",
                "P0",
                "GUI smoke test",
                "real window self-check exercised tri-view, Reader, undo, recovery, save, scan",
            )
        ]
    if proc.returncode == 0:
        return [
            Result(
                "FAIL",
                "P0",
                "GUI smoke test",
                "window exited successfully without the complete capability marker\n"
                + last_lines(output, 8),
            )
        ]
    gui_markers = (
        "NSPasteboard",
        "Connection invalid",
        "WindowServer",
        "hiservices",
        "Failed to open display",
        "Unable to initialize",
        "wayland",
        "x11",
        "/dev/dri",
    )
    if proc.returncode != 124 and any(marker.lower() in output.lower() for marker in gui_markers):
        return [
            Result(
                "SKIP",
                "P0",
                "GUI smoke test",
                "no usable GUI session in this invocation; run --smoke from the logged-in desktop\n"
                + last_lines(output, 8),
            )
        ]
    return [
        Result(
            "FAIL",
            "P0",
            "GUI smoke test",
            last_lines(output, 24) or f"exit={proc.returncode}",
        )
    ]


# ---------------------------------------------------------------------------
# Parity audit and report
# ---------------------------------------------------------------------------


def display_diagram(name: str) -> str:
    return {
        "git-graph": "gitGraph",
        "quadrant-chart": "quadrantChart",
        "xychart": "xychart-beta",
    }.get(name, name)


def parity_audit(
    results: list[Result] | None = None, metrics: list[str] | None = None
) -> list[Result]:
    app = read_source("src/app.rs")
    editor = read_source("src/editor.rs")
    pdf = read_source("src/rendering/pdf.rs")
    html = read_source("src/rendering/html.rs")
    assets = read_source("src/assets.rs")
    cargo = read_source("Cargo.toml")
    rich_policy = (
        read_source("src/editor/rich_policy.rs")
        if (ROOT / "src/editor/rich_policy.rs").is_file()
        else ""
    )
    native_blocks = (
        read_source("src/editor/native_blocks.rs")
        if (ROOT / "src/editor/native_blocks.rs").is_file()
        else ""
    )
    delivery = read_source("docs/full-native-implementation.md")
    gaps: list[Result] = []
    manifest, manifest_error = parse_manifest(cargo)

    perf_result = next(
        (result for result in (results or []) if result.name == "source and Rich GPUI performance"),
        None,
    )
    parsed_perf = parse_perf_metrics(metrics or [])
    native_one_mib = parsed_perf.get("rich_native_1MiB", {})
    native_rich_proven = (
        perf_result is not None
        and perf_result.status == "PASS"
        and native_one_mib.get("surface") == "native"
        and native_one_mib.get("fidelity") == "exact"
        and int(native_one_mib.get("bytes", "0") or 0) >= 1 << 20
    )
    perf_ran = perf_result is not None and perf_result.status in {"PASS", "FAIL"}
    if perf_ran and not native_rich_proven:
        gaps.append(
            Result(
                "GAP",
                "P1",
                "1 MiB 文档的完整原地富编辑",
                "未取得 1 MiB 文档在 Rich 模式使用 Native 表面、精确文本保真的运行证据；"
                "仅存在 RichSurface::Native 符号或尺寸门槛不算交付。",
            )
        )

    # The exact-edit helper in rich_policy is useful API, but it is not proof
    # that a checkbox click reaches it. Require a host consumer outside that
    # module before treating task toggling as delivered.
    task_consumer = re.search(
        r"(TaskEvent|TaskPatch|ToggleTask|set_task_checked|toggle_task_marker_(?:at|in_line)\s*\()",
        app + editor + native_blocks,
    )
    insert_task = 'prefix_selection("- [ ] "' in app
    task_helper = "fn toggle_task_marker_at" in rich_policy
    if insert_task and not task_consumer:
        helper_note = (
            "rich_policy 已有精确切换 helper，但宿主没有点击/命令消费者；"
            if task_helper
            else ""
        )
        gaps.append(
            Result(
                "GAP",
                "P1",
                "可点击勾选的任务框",
                '产品范围要求“可点击勾选任务”；当前命令只插入 "- [ ] " 文本。'
                + helper_note
                + "仅凭 helper 或类型符号不能算作可点击交付。",
            )
        )

    import_extensions = re.search(
        r"\[\s*\"png\"\s*,\s*\"jpg\"\s*,\s*\"jpeg\"\s*,\s*\"gif\"[^\]]*\]",
        assets,
        re.S,
    )
    imported = (
        set(re.findall(r'"([a-z0-9]+)"', import_extensions.group(0)))
        if import_extensions
        else set()
    )
    enabled = dependency_features(manifest, "image")
    aliases = {"jpg": "jpeg", "tif": "tiff"}
    unsupported = sorted(
        extension
        for extension in imported
        if extension not in {"svg"} and aliases.get(extension, extension) not in enabled
    )
    if manifest is not None and unsupported:
        gaps.append(
            Result(
                "GAP",
                "P2",
                "AVIF 导入后的预览/PDF 解码",
                "本地导入接受 " + ", ".join(unsupported) + "，但根 manifest 的 image 解码 features 只有 "
                + ", ".join(sorted(enabled)) + "；SVG 另由 resvg 处理。",
            )
        )

    diagrams = sorted(diagram_features(dependency_features(manifest, "merman")))
    missing_diagrams = sorted(set(MERMAID_FAMILIES) - set(diagrams))
    family_results = {
        result.name.removeprefix(MERMAID_CLI_PREFIX): result
        for result in (results or [])
        if result.name.startswith(MERMAID_CLI_PREFIX)
    }
    missing_family_evidence = [
        family for family in MERMAID_FAMILIES if family not in family_results
    ]
    failed_family_evidence = [
        family
        for family in MERMAID_FAMILIES
        if family in family_results and family_results[family].status != "PASS"
    ]
    if manifest is None:
        gaps.append(
            Result(
                "GAP",
                "P2",
                "根 manifest 的功能特性无法结构化核对",
                manifest_error + "；因此 Mermaid 图类型与图片解码特性在本次结果中未获源码级证明。",
            )
        )
    elif missing_diagrams:
        gaps.append(
            Result(
                "GAP",
                "P2",
                "Mermaid 图类型覆盖",
                "产品范围要求 Mermaid；当前根 manifest 结构启用 " + ", ".join(diagrams)
                + "；缺失的 "
                + ", ".join(display_diagram(name) for name in missing_diagrams)
                + " 未启用，会走渲染失败回退。",
            )
        )
    elif missing_family_evidence:
        gaps.append(
            Result(
                "GAP",
                "P2",
                "Mermaid 逐类 CLI 导出的运行证据",
                "根 manifest 结构启用了 " + str(len(MERMAID_FAMILIES))
                + " 类 Mermaid，但本轮缺少以下图类型的真实 HTML/PDF CLI 证据："
                + ", ".join(display_diagram(name) for name in missing_family_evidence)
                + "。仅凭 feature 名称或产品单元测试不能证明它们已交付。",
            )
        )
    elif failed_family_evidence:
        # The individual FAIL rows carry the diagnostics; do not turn the same
        # runtime failure into a separate product-gap claim.
        pass

    render_mod = read_source("src/rendering/mod.rs")
    safe_inline = next(
        (result for result in (results or []) if result.name == HTML_SAFE_INLINE),
        None,
    )
    safe_anchor = next(
        (result for result in (results or []) if result.name == HTML_SAFE_ANCHOR),
        None,
    )
    raw_block = next(
        (result for result in (results or []) if result.name == HTML_RAW_BLOCK),
        None,
    )
    inline_and_anchor_verified = (
        safe_inline is not None
        and safe_inline.status == "PASS"
        and safe_anchor is not None
        and safe_anchor.status == "PASS"
    )
    if inline_and_anchor_verified:
        html_evidence = (
            "本轮真实 HTML 导出已验证 balanced strong/em/del 内联、安全 href 与 isolated anchor。"
        )
    elif "sanitize_events" in render_mod and "isolated_anchor" in render_mod:
        html_evidence = (
            "源码包含平衡内联 sanitizer 和 isolated anchor 路径，但本轮没有取得真实导出证据。"
        )
    else:
        html_evidence = "未确认 balanced 内联或 isolated anchor 的导出路径。"
    html_disabled = next((result for result in (results or []) if result.name == HTML_DISABLED), None)
    if not (
        inline_and_anchor_verified
        and raw_block is not None and raw_block.status == "PASS"
        and html_disabled is not None and html_disabled.status == "PASS"
    ):
        gaps.append(
            Result(
                "GAP",
                "P2",
                "安全的可选 HTML 渲染",
                html_evidence + "尚未取得安全 HTML 块和文档开关都正常工作的真实导出证据。",
            )
        )

    syntax_probe = next(
        (
            result
            for result in (results or [])
            if result.name == SYNTAX_LEXER_PROBE
        ),
        None,
    )
    syntax_source = (
        read_source("src/rendering/syntax.rs")
        if (ROOT / "src/rendering/syntax.rs").is_file()
        else ""
    )
    syntax_wired = (
        "render_highlighted_code(text" in html
        and "styled_code_lines(" in pdf
        and "pub(crate) fn highlight" in syntax_source
    )
    pdf_syntax = next(
        (result for result in (results or []) if result.name == PDF_SYNTAX_COLORS),
        None,
    )
    if not syntax_wired:
        gaps.append(
            Result(
                "GAP",
                "P2",
                "HTML/PDF 导出中的代码语法高亮",
                "HTML/PDF 共用高亮器未同时接入两种导出；只按语言写 class 或存在 "
                "helper 符号不代表代码已着色。",
            )
        )
    elif pdf_syntax is None:
        gaps.append(
            Result(
                "GAP",
                "P2",
                "PDF 导出中的代码着色运行证据",
                "源码显示 HTML/PDF 接入共用高亮器，但本轮没有真实 PDF 导出；"
                "lexer 单测不能证明 PDF 内容流实际写入了 token 颜色。",
            )
        )
    elif syntax_probe is not None and syntax_probe.status == "FAIL":
        # The regular FAIL row already carries the diagnostic; do not duplicate
        # it as a product gap merely because a source probe regressed.
        pass

    fold_api = "pub fn toggle_heading_fold" in editor
    fold_command = "Command::ToggleHeadingFold =>" in app
    if fold_api and not fold_command:
        gaps.append(
            Result(
                "GAP",
                "P2",
                "标题/大纲折叠入口",
                "Editor 已提供 toggle_heading_fold，但 app 命令表未找到 ToggleHeadingFold 的分发入口。",
            )
        )

    if "TaskEvent" not in app and "drag" not in app.lower() and "handle_file_drop" not in app:
        gaps.append(
            Result(
                "GAP",
                "P2",
                "拖入文件或图片",
                "产品范围包含拖入；当前 app.rs 未找到文件拖放处理入口。",
            )
        )
    return gaps


def markdown_table(rows: list[list[str]]) -> str:
    if not rows:
        return ""
    width = len(rows[0])
    lines = ["| " + " | ".join(rows[0]) + " |", "| " + " | ".join(["---"] * width) + " |"]
    for row in rows[1:]:
        padded = row + [""] * (width - len(row))
        lines.append("| " + " | ".join(cell.replace("|", "\\|") for cell in padded[:width]) + " |")
    return "\n".join(lines)


def write_findings(results: list[Result], gaps: list[Result], args: argparse.Namespace) -> None:
    FINDINGS.parent.mkdir(parents=True, exist_ok=True)
    now = time.strftime("%Y-%m-%d %H:%M:%S %Z")
    counts = {status: sum(1 for result in results if result.status == status) for status in STATUSES}
    lines = [
        "# Inkling MarkText 对标 QA 发现",
        "",
        f"生成时间：{now}",
        "",
        f"- 平台：{platform.platform()} / {platform.machine()}",
        f"- 发布二进制：`{BINARY}`",
        f"- 工作目录：调用方内核临时目录（`--keep` 可保留）",
        f"- 本次结果：PASS {counts['PASS']}，FAIL {counts['FAIL']}，SKIP {counts['SKIP']}，GAP {counts['GAP']}",
        "- 独立 CI 门禁：[根套件和打包 CLI 的行为覆盖](../../tests/qa/README.md)。这些结果不计入本次脚本报告。",
        "",
        "> **范围声明：** `GAP 0` 仅表示零个受监测缺口（zero monitored gaps），"
        "对应本报告列出的当前平台、当前二进制和本次已执行探针。它不表示全部承诺功能、"
        "Windows/Linux 实机、打印机/输入法/读屏或人工交互均已通过，不能作为跨平台完整交付结论。",
        "",
    ]
    build = next((result for result in results if result.name == "release binary"), None)
    freshness = next((result for result in results if result.name == "release binary freshness"), None)
    if build and build.status == "FAIL":
        lines += [
            "> **构建阻塞：** 当前源码未能构建 release binary；依赖二进制的 CLI 探针未通过。",
            "",
        ]
    elif freshness and freshness.status == "SKIP":
        lines += [
            "> **二进制提示：** CLI 结果来自一个早于当前源码的已有 release binary；"
            "发布前必须去掉 `--no-build` 重新构建并重跑。",
            "",
        ]
    lines += [
        "## 本次自动验收（当前平台、已执行探针）",
        "",
    ]
    rows = [["状态", "优先级", "检查", "证据"]]
    for result in results:
        if result.status == "GAP":
            continue
        evidence_parts: list[str] = []
        if result.detail.strip():
            evidence_parts.append(result.detail.replace("\n", "<br>"))
        evidence_parts.extend(result.metrics)
        rows.append([result.status, result.priority, result.name, "<br>".join(evidence_parts)])
    lines.append(markdown_table(rows))
    lines.append("")

    lines += [
        "## 已确认、仍缺失的 MarkText 功能",
        "",
        "这些项目同时出现在已约定的 [完整产品范围](../../docs/product-scope-and-desktop-architecture.md)"
        " 中，并在当前源码或本轮验收里有直接证据；它们不计作本次 QA 崩溃，但也不应在发布说明中宣称已交付。",
        "",
    ]
    if gaps:
        gap_rows = [["功能", "优先级", "当前证据"]]
        for gap in gaps:
            gap_rows.append([gap.name, gap.priority, gap.detail.replace("\n", "<br>")])
        lines.append(markdown_table(gap_rows))
    elif counts["FAIL"]:
        lines.append(
            f"本轮未登记新的产品 GAP，但存在 {counts['FAIL']} 个 FAIL；相关能力未通过确认，"
            "不能解读为功能已完成。请先修复 FAIL 行，再以新的自动验收结果更新报告。"
        )
    else:
        lines.append(
            "在当前平台、当前二进制和本轮已执行的自动探针范围内，未检测到已约定的缺失项。"
            "这是“零个受监测缺口”的结论；产品范围之外的平台、未运行的可选探针及人工交互仍需单独验收。"
            "如产品范围新增条目，请同步扩展 `parity_audit()` 与对应能力探针。"
        )
    lines.append("")

    workspace_result = next(
        (result for result in results if result.name == WORKSPACE_CAPABILITY),
        None,
    )
    family_results = [
        result for result in results if result.name.startswith(MERMAID_CLI_PREFIX)
    ]
    lines += [
        "## 证据类型与验收边界",
        "",
        markdown_table(
            [
                ["能力", "本轮证据", "结论边界"],
                [
                    "Mermaid 16 类导出",
                    (
                        f"{sum(result.status == 'PASS' for result in family_results)}/{len(MERMAID_CASES)} 类"
                        "通过真实 release CLI 的 HTML SVG 与 PDF RGB 图像结构检查"
                        if family_results
                        else "本轮未执行逐类 CLI 导出"
                    ),
                    "仅代表当前平台、当前二进制及这些固定夹具；不替代全部 Mermaid 语法或浏览器输出一致性。",
                ],
                [
                    "Workspace、写入与恢复",
                    (
                        workspace_result.detail
                        if workspace_result is not None and workspace_result.status == "PASS"
                        else "本轮未取得通过证据"
                    ),
                    "临时文件系统能力测试；真实 GUI 拖放、系统回收站策略和跨平台行为另需实机验收。",
                ],
                [
                    "离屏编辑器与大表",
                    (
                        "121 行与 50,001 行 Native 表、任务框、模式切换和跨表面撤销已通过离屏 GPUI 探针"
                        if any(
                            result.name == OFFSCREEN_ACCEPTANCE and result.status == "PASS"
                            for result in results
                        )
                        else "本轮未取得通过证据"
                    ),
                    "使用 GPUI TestAppContext；不证明真实窗口、输入法候选窗、读屏或目标硬件帧时序。",
                ],
                [
                    "窗口与交互",
                    (
                        "已执行真实窗口自检"
                        if any(result.name == "GUI smoke test" and result.status == "PASS" for result in results)
                        else "未在当前调用执行或未通过"
                    ),
                    "窗口自检覆盖关键状态路径，不覆盖真实打印机、输入法候选窗、读屏和完整人工走查。",
                ],
            ]
        ),
        "",
    ]

    lines += [
        "## 产品范围明确延后，不列入当前缺失",
        "",
        "- PicGo 等第三方图片上传、PlantUML/Vega 等额外图形后端。",
        "- 便携模式、深度自定义主题和多目录根；MarkText 开发版的拖拽移动按轻墨自身需要另排。",
        "- Windows、Linux 的真实 GUI、输入法和读屏验收；本轮单平台结果不能替代三端真机。",
        "",
        "## 尚未由本轮自动验证",
        "",
    ]
    unverified: list[str] = []
    smoke_result = next((result for result in results if result.name == "GUI smoke test"), None)
    perf_result = next(
        (result for result in results if result.name == "source and Rich GPUI performance"),
        None,
    )
    if smoke_result is None or smoke_result.status != "PASS":
        unverified.append(
            "真实窗口自检本次未通过或未运行（`--smoke`）；必须在已登录桌面上由 root 运行。"
        )
    if perf_result is None or perf_result.status != "PASS":
        unverified.append("Source/Rich 性能探针本次未运行或失败（`--perf`）。")
    mermaid_family_results = [
        result for result in results if result.name.startswith(MERMAID_CLI_PREFIX)
    ]
    mermaid_family_passes = sum(result.status == "PASS" for result in mermaid_family_results)
    if mermaid_family_passes != len(MERMAID_CASES):
        unverified.append(
            "真实 CLI 的 Mermaid 逐类导出本次仅取得 "
            f"{mermaid_family_passes}/{len(MERMAID_CASES)} 类通过证据。"
        )
    pdf_syntax_result = next((result for result in results if result.name == PDF_SYNTAX_COLORS), None)
    if pdf_syntax_result is None or pdf_syntax_result.status != "PASS":
        unverified.append("真实 PDF 内容流中的代码 token 颜色本次未取得通过证据。")
    html_block_result = next((result for result in results if result.name == HTML_RAW_BLOCK), None)
    if html_block_result is None or html_block_result.status != "PASS":
        unverified.append("窄块级 raw HTML（如 div）未通过真实导出验证；内联与锚点证据单独列出。")
    unverified.extend(
        [
            "真实打印机、系统打印对话框、真实中文输入法候选窗和读屏语义。",
            "Windows x64、Linux x86_64 的运行时、图形后端和安装包。",
        ]
    )
    lines += [f"- {item}" for item in unverified]
    lines += [
        "",
        "## 复现",
        "",
        "```sh",
        "python3 scripts/check-full-integration.py              # 静态 + CLI HTML/PDF",
        "python3 scripts/check-full-integration.py --quick --perf # 离屏编辑器、大表与性能探针",
        "python3 scripts/check-full-integration.py --perf       # 另跑 Source/Rich GPUI 性能",
        "python3 scripts/check-full-integration.py --smoke      # 另跑真实窗口自检",
        "python3 scripts/check-full-integration.py --all        # 以上全部（--full 同义）",
        "```",
        "",
        "QA 读取仓库源码与 `examples/full-demo`，不依赖 `target/full` 的临时 crate。"
        "HTML/PDF 输出、合成夹具和 GPUI 测试都在临时目录中生成。"
        "标准 CI 记录 p95 并将产品目标缺口列为 GAP；共享 runner 上只有宽松回归上限会直接失败，"
        "`--strict-parity` 才把 p95 目标转为硬门禁。",
        "",
    ]
    temporary = FINDINGS.with_suffix(FINDINGS.suffix + ".tmp")
    temporary.write_text("\n".join(lines), encoding="utf-8")
    os.replace(temporary, FINDINGS)


# ---------------------------------------------------------------------------
# Entry point
# ---------------------------------------------------------------------------


def compiled_profile_check() -> Result:
    """Require the executable itself to carry a release-profile marker.

    Keep this scan aligned with scripts/check-ci-package.py. Exports-only mode
    must not treat a Debug binary copied to target/release as release evidence.
    """
    if not BINARY.is_file():
        return Result("FAIL", "P0", "compiled release profile", f"binary is missing: {BINARY}")
    profiles: set[str] = set()
    carry = b""
    try:
        with BINARY.open("rb") as source:
            while chunk := source.read(1024 * 1024):
                data = carry + chunk
                profiles.update(
                    match.group(0).decode("ascii")
                    for match in COMPILED_PROFILE_RE.finditer(data)
                )
                carry = data[-256:]
    except OSError as error:
        return Result("FAIL", "P0", "compiled release profile", f"could not read binary: {error}")
    if not profiles:
        return Result(
            "FAIL",
            "P0",
            "compiled release profile",
            "no compiled profile marker; rebuild with the current build.rs and src/main.rs",
        )
    if len(profiles) > 1:
        return Result(
            "FAIL",
            "P0",
            "compiled release profile",
            "conflicting markers: " + ", ".join(sorted(profiles)),
        )
    marker = next(iter(profiles))
    match = COMPILED_PROFILE_RE.fullmatch(marker.encode("ascii"))
    assert match is not None
    profile = match.group(1).decode("ascii")
    opt_level = match.group(2).decode("ascii")
    debug = match.group(3).decode("ascii")
    if profile != "release":
        return Result(
            "FAIL",
            "P0",
            "compiled release profile",
            f"binary reports profile={profile!r}, expected 'release'",
        )
    if opt_level in {"0", "none"}:
        return Result(
            "FAIL",
            "P0",
            "compiled release profile",
            f"profile=release has opt_level={opt_level!r}; not an optimized release artifact",
        )
    return Result(
        "PASS",
        "P0",
        "compiled release profile",
        f"profile=release, opt_level={opt_level}, debug={debug}",
    )


def build_identity_path(binary: Path | None = None) -> Path:
    binary = BINARY if binary is None else binary
    return binary.with_name(binary.name + BUILD_IDENTITY_SUFFIX)


def source_commit(root: Path | None = None) -> str:
    root = ROOT if root is None else root
    try:
        proc = subprocess.run(
            ["git", "rev-parse", "HEAD"],
            cwd=root,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            timeout=10,
        )
    except (OSError, subprocess.SubprocessError):
        return "unversioned"
    commit = proc.stdout.strip()
    return commit if proc.returncode == 0 and commit else "unversioned"


# Examples embedded by non-test code and therefore part of the release binary.
# This is a whitelist, not a directory scan: `examples/full-demo` and its
# README/assets are test fixtures read only by `#[cfg(test)]` modules, and an
# untracked-but-really-built file must still be hashed.
EXAMPLES_BUILD_INPUTS = ("examples/trial.md",)


def examples_build_paths(root: Path | None = None) -> list[Path]:
    """Return the explicit example files that participate in a release build.

    The previous implementation used ``git ls-files -- examples`` and therefore
    hashed test-only fixtures that are tracked but never compiled into the
    release binary. It also skipped a real ``include_str!`` input when that
    file happened to be untracked while another example was tracked. The
    allowlist names the build inputs directly.
    """

    root = ROOT if root is None else root
    return [
        root / relative
        for relative in EXAMPLES_BUILD_INPUTS
        if (root / relative).is_file() and not (root / relative).is_symlink()
    ]


def examples_sha256(root: Path | None = None) -> str:
    """Digest the examples that Cargo actually builds into the release binary.

    A filesystem walk also hashes untracked scratch files and test-only
    fixtures, so a stray local file could make a correct release binary look
    stale. Only the explicit ``EXAMPLES_BUILD_INPUTS`` allowlist of non-test
    `include_str!` inputs is hashed; the git index is not consulted.
    """

    root = ROOT if root is None else root
    digest = hashlib.sha256()
    for path in examples_build_paths(root):
        relative = path.relative_to(root).as_posix()
        digest.update(relative.encode("utf-8"))
        digest.update(b"\0")
        digest.update(hashlib.sha256(path.read_bytes()).digest())
    return digest.hexdigest()


def current_build_identity(root: Path | None = None) -> dict[str, str]:
    """Identity of the source tree that a release binary must have been built from."""
    root = ROOT if root is None else root
    return {
        "schema": BUILD_IDENTITY_SCHEMA,
        "commit": source_commit(root),
        "source_manifest_sha256": source_manifest_sha256(root),
        "examples_sha256": examples_sha256(root),
    }


def write_build_identity(
    binary: Path | None = None, root: Path | None = None
) -> Path:
    """Record the build identity beside a freshly built binary."""
    path = build_identity_path(binary)
    identity = current_build_identity(root)
    path.write_text(
        json.dumps(identity, ensure_ascii=False, sort_keys=True) + "\n",
        encoding="utf-8",
    )
    return path


def read_build_identity(path: Path) -> dict[str, str] | None:
    try:
        value = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return None
    except (OSError, ValueError):
        return None
    return value if isinstance(value, dict) else None


def binary_freshness(*, strict: bool = False) -> Result:
    """Compare the release binary with the product sources.

    A bare ``--no-build`` run may intentionally reuse an artifact and only
    skips with a loud detail. ``--exports-only`` is a CI export gate, so a
    missing or stale binary is a failure there: export evidence must never be
    produced from an artifact older than the checked-out sources. Timestamps
    alone cannot identify the sources a binary was built from, so a recorded
    build identity (commit, source-manifest digest, and examples digest) must
    also match.
    """

    if not BINARY.is_file():
        return Result(
            "FAIL" if strict else "SKIP",
            "P1",
            "release binary freshness",
            "binary is missing; exports-only requires a freshly built release binary"
            if strict
            else "binary is missing",
        )
    # Build-affecting inputs, not only Rust modules: build.rs emits the
    # compiled-profile marker, assets are embedded through include_bytes/
    # include_str, and src/rendering/html.css is included as a string. Missing
    # entries are skipped so fixtures and partial checkouts still work.
    inputs = [
        ROOT / "Cargo.toml",
        ROOT / "Cargo.lock",
        ROOT / "build.rs",
        ROOT / "rust-toolchain.toml",
    ]
    for directory in ("src", "assets"):
        base = ROOT / directory
        if base.is_dir():
            inputs.extend(path for path in base.rglob("*") if path.is_file())
    # Only tracked/embedded example files are build inputs. A stray untracked
    # file under examples/ must not make a correct binary look stale.
    inputs.extend(examples_build_paths(ROOT))
    newest = max(
        [BINARY.stat().st_mtime]
        + [path.stat().st_mtime for path in inputs if path.is_file()]
    )
    fresh = BINARY.stat().st_mtime + 1.0 >= newest
    if not fresh:
        detail = (
            "binary is older than product sources; exports-only refuses to "
            "produce export evidence from a stale artifact"
            if strict
            else "binary is older than product sources; rebuild without --no-build before trusting export results"
        )
        return Result("FAIL" if strict else "SKIP", "P1", "release binary freshness", detail)

    identity_path = build_identity_path(BINARY)
    recorded = read_build_identity(identity_path)
    expected = current_build_identity(ROOT)
    if recorded is None:
        detail = (
            f"build identity is missing at {identity_path}; record it immediately "
            "after building the release binary"
        )
        return Result("FAIL" if strict else "SKIP", "P1", "release binary freshness", detail)
    if recorded != expected:
        detail = (
            "binary build identity does not match the checked-out sources "
            f"(recorded commit={recorded.get('commit')!r}, "
            f"source={recorded.get('source_manifest_sha256')!r}, "
            f"examples={recorded.get('examples_sha256')!r}; "
            f"current commit={expected['commit']!r}, "
            f"source={expected['source_manifest_sha256']!r}, "
            f"examples={expected['examples_sha256']!r})"
        )
        return Result("FAIL" if strict else "SKIP", "P1", "release binary freshness", detail)

    detail = (
        "binary is at least as new as Cargo.toml, Cargo.lock, build.rs, "
        "rust-toolchain.toml, and src/, assets/, examples/ inputs and its "
        f"build identity matches commit {expected['commit']}"
    )
    return Result("PASS", "P1", "release binary freshness", detail)


def build_release(args: argparse.Namespace) -> tuple[Result, bool]:
    if args.no_build:
        if BINARY.is_file():
            return (
                Result(
                    "PASS",
                    "P0",
                    "release binary",
                    f"reused existing {BINARY} (--no-build)",
                ),
                True,
            )
        return (
            Result("FAIL", "P0", "release binary", f"--no-build was requested but {BINARY} is missing"),
            False,
        )
    proc, note = cargo_run(
        ["build", "--release", "--locked", "--bin", "inkling"],
        timeout=args.build_timeout,
    )
    detail = "release binary built" if proc.returncode == 0 else last_lines(proc.stdout, 30)
    if proc.returncode == 0:
        try:
            identity_path = write_build_identity(BINARY, ROOT)
            detail += f"\nbuild identity recorded at {identity_path}"
        except OSError as error:
            detail += f"\nbuild identity record failed: {error}"
    if note:
        detail += f"\n{note}"
    return (
        Result("PASS" if proc.returncode == 0 else "FAIL", "P0", "release binary", detail),
        proc.returncode == 0,
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument(
        "--quick",
        action="store_true",
        help="skip the product release build and CLI exports; still run table, syntax, and workspace harnesses",
    )
    parser.add_argument(
        "--ui",
        "--perf",
        dest="perf",
        action="store_true",
        help="run the disposable offscreen GPUI editor, table, and performance probes",
    )
    parser.add_argument("--smoke", action="store_true", help="run the real GUI window self-check")
    parser.add_argument("--all", "--full", dest="all", action="store_true", help="run --perf and --smoke")
    parser.add_argument("--strict-parity", action="store_true", help="treat known parity gaps as failures")
    parser.add_argument("--no-build", action="store_true", help="use the existing release binary")
    parser.add_argument(
        "--record-build-identity",
        action="store_true",
        help=(
            "record the current commit and source-manifest digest beside the "
            "release binary, then exit; run it immediately after CI builds the "
            "binary so --exports-only can prove which sources it came from"
        ),
    )
    parser.add_argument(
        "--exports-only",
        action="store_true",
        help=(
            "check the full CLI HTML/PDF/Mermaid export suite against the existing "
            "release binary; implies --no-build, fails on a missing or stale "
            "binary, and skips fixture, harness, performance, parity, and GUI probes"
        ),
    )
    parser.add_argument("--keep", action="store_true", help="keep temporary exports and harness artifacts")
    parser.add_argument("--build-timeout", type=int, default=1800, help="release build timeout in seconds")
    parser.add_argument("--timeout", type=int, default=180, help="single CLI probe timeout in seconds")
    parser.add_argument("--harness-timeout", type=int, default=900, help="table and workspace harness timeout in seconds")
    parser.add_argument("--perf-timeout", type=int, default=1200, help="GPUI performance probe timeout in seconds")
    parser.add_argument("--smoke-timeout", type=int, default=180, help="GUI smoke timeout in seconds")
    args = parser.parse_args()
    if args.record_build_identity:
        if (
            args.exports_only
            or args.quick
            or args.perf
            or args.smoke
            or args.all
            or args.no_build
        ):
            parser.error("--record-build-identity cannot be combined with other modes")
        if not BINARY.is_file():
            print(f"FAIL release binary is missing at {BINARY}", file=sys.stderr)
            return 1
        try:
            path = write_build_identity(BINARY, ROOT)
        except (OSError, ValueError) as error:
            print(f"FAIL could not record build identity: {error}", file=sys.stderr)
            return 1
        print(f"Recorded build identity at {path}")
        return 0
    if args.all:
        args.perf = True
        args.smoke = True
    if args.exports_only:
        if args.quick:
            parser.error("--exports-only cannot be combined with --quick")
        if args.perf or args.smoke:
            parser.error("--exports-only cannot be combined with --perf/--ui or --smoke")
        # The CI release job already built the single optimized binary. This
        # mode must never create a second product build.
        args.no_build = True

    work = Path(tempfile.mkdtemp(prefix="inkling-qa-"))
    results: list[Result] = []
    binary_ok = False
    cli_ran = False
    try:
        if args.quick:
            results.append(Result("SKIP", "P0", "release binary", "skipped by --quick"))
        else:
            build, binary_ok = build_release(args)
            results.append(build)
            if args.exports_only:
                profile = compiled_profile_check()
                results.append(profile)
                binary_ok = binary_ok and profile.status == "PASS"
            freshness = binary_freshness(strict=args.exports_only)
            results.append(freshness)
            if args.exports_only:
                # Exports-only is a release evidence gate: a stale artifact
                # must stop the export probes instead of producing green
                # output for sources that were never compiled.
                binary_ok = binary_ok and freshness.status == "PASS"

        results.extend(static_checks())

        if args.exports_only:
            if binary_ok:
                results.extend(cli_export_checks(work, args.timeout))
                results.extend(mermaid_cli_checks(work, args.timeout))
                cli_ran = True
            else:
                results.append(Result("FAIL", "P0", "release CLI HTML/PDF export", "release binary is unavailable or not verified"))
                results.append(Result("FAIL", "P1", MERMAID_CLI_SUMMARY, "release binary is unavailable or not verified"))
            gaps: list[Result] = []
        else:
            results.extend(fixture_checks(args.timeout))
            results.extend(enforce_table_acceptance(table_checks(work, args.harness_timeout)))
            results.extend(syntax_checks(work, args.harness_timeout))
            results.extend(workspace_checks(work, args.harness_timeout))

            if args.quick:
                results.append(Result("SKIP", "P0", "release CLI HTML/PDF export", "skipped by --quick"))
                results.append(Result("SKIP", "P1", MERMAID_CLI_SUMMARY, "skipped by --quick"))
            elif binary_ok:
                results.extend(cli_export_checks(work, args.timeout))
                results.extend(mermaid_cli_checks(work, args.timeout))
                cli_ran = True
            else:
                results.append(Result("FAIL", "P0", "release CLI HTML/PDF export", "release binary build failed"))
                results.append(Result("FAIL", "P1", MERMAID_CLI_SUMMARY, "release binary build failed"))

            if args.perf:
                # The editor harness copies production sources into a disposable
                # crate. It does not execute the product binary, so --quick --perf
                # must not require a release build or an existing CLI artifact.
                results.extend(editor_perf_checks(work, args.perf_timeout))
            else:
                results.append(Result("SKIP", "P1", "source and Rich GPUI performance", "run with --perf or --ui"))

            if args.smoke:
                results.extend(smoke_check(work, args.smoke_timeout))
            else:
                results.append(Result("SKIP", "P1", "GUI smoke test", "run with --smoke from a logged-in desktop session"))

            perf_metrics = next(
                (
                    result.metrics
                    for result in results
                    if result.name == "source and Rich GPUI performance"
                ),
                [],
            )
            gaps = parity_audit(results, perf_metrics)
            results.extend(gaps)
            write_findings(results, gaps, args)

        results.sort(
            key=lambda result: (
                STATUSES.index(result.status),
                PRIORITIES.get(result.priority, 9),
                result.name,
            )
        )
        counts = {status: sum(1 for result in results if result.status == status) for status in STATUSES}
        failed = counts["FAIL"] > 0 or (args.strict_parity and counts["GAP"] > 0)

        for result in results:
            print(f"{result.status:<4} {result.priority} {result.name}")
            detail = result.detail.strip()
            if detail and (result.status != "PASS" or result.priority == "P0"):
                for line in detail.splitlines():
                    print(f"     {line}")
            for metric in result.metrics:
                print(f"     {metric}")

        print()
        if args.exports_only:
            print(
                f"{counts['PASS']} passed, {counts['FAIL']} failed, "
                f"{counts['SKIP']} skipped; exports-only, parity audit not run; "
                f"artifacts: {work}"
            )
            print("fixture, harness, performance, parity, and GUI probes were not run in exports-only mode")
        else:
            print(
                f"{counts['PASS']} passed, {counts['FAIL']} failed, "
                f"{counts['SKIP']} skipped, {counts['GAP']} parity gaps; artifacts: {work}"
            )
            print(f"findings: {FINDINGS.relative_to(ROOT)}")
        if cli_ran:
            print("CLI HTML/PDF probes used the real release binary and temporary outputs.")
        elif not args.quick:
            print("CLI HTML/PDF probes were not run because the release binary was unavailable.")
        if not args.exports_only:
            if not args.perf:
                print("source/Rich performance skipped; run with --perf or --ui")
            if not args.smoke:
                print("GUI smoke skipped; run with --smoke from a logged-in desktop")
        return 1 if failed else 0
    finally:
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)
        else:
            print(f"kept artifacts: {work}")


if __name__ == "__main__":
    raise SystemExit(main())
