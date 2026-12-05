#!/usr/bin/env python3
"""Check the offline full-native Markdown fixture without starting GPUI.

This verifies fixture integrity and syntax coverage. It deliberately does not
claim that the application renders math, Mermaid, images, or footnotes.
"""

from __future__ import annotations

import argparse
import re
import sys
import xml.etree.ElementTree as ET
from pathlib import Path
from urllib.parse import unquote, urlsplit

BOM = b"\xef\xbb\xbf"
MAX_BYTES = 256 * 1024
MAX_LINES = 1_500
NOTE_PATHS = (
    "home.zh-en.md",
    "notes/reference-and-anchors.md",
    "notes/nested/search-and-move.md",
)
SEARCH_MARKER = "SEARCH-MARKER-NESTED-INKLING-42"
FENCE_RE = re.compile(r"^( {0,3})(`{3,}|~{3,})(.*)$")
LINK_RE = re.compile(r"!?\[[^\]]*\]\(([^)\s]+)(?:\s+[\"'][^)]*[\"'])?\)")
ID_RE = re.compile(r"\bid=[\"']([A-Za-z][A-Za-z0-9_-]*)[\"']")
FOOTNOTE_DEF_RE = re.compile(r"^\[\^([^\]]+)\]:", re.MULTILINE)
FOOTNOTE_REF_RE = re.compile(r"\[\^([^\]]+)\]")
INLINE_MATH_RE = re.compile(r"(?<!\$)\$(?!\$)[^$\n]+(?<!\$)\$(?!\$)")
MERMAID_RE = re.compile(r"^```mermaid\s*\n(.*?)^```\s*$", re.MULTILINE | re.DOTALL)


class FixtureError(Exception):
    pass


def fail(message: str) -> None:
    raise FixtureError(message)


def read_markdown(path: Path) -> tuple[str, bool]:
    raw = path.read_bytes()
    if len(raw) > MAX_BYTES:
        fail(f"{path}: {len(raw)} bytes exceeds the {MAX_BYTES}-byte rich-view bound")
    has_bom = raw.startswith(BOM)
    payload = raw[len(BOM):] if has_bom else raw
    try:
        text = payload.decode("utf-8")
    except UnicodeDecodeError as error:
        fail(f"{path}: not UTF-8: {error}")
    if "\0" in text:
        fail(f"{path}: contains NUL")
    if "\r" in text:
        fail(f"{path}: fixture uses plain LF newlines")
    lines = text.count("\n") + bool(text)
    if lines > MAX_LINES:
        fail(f"{path}: {lines} lines exceeds the {MAX_LINES}-line rich-view bound")
    return text, has_bom


def masked_code(text: str) -> str:
    """Blank fenced code while preserving line positions."""
    result: list[str] = []
    fence_char: str | None = None
    fence_len = 0
    for line in text.splitlines(keepends=True):
        match = FENCE_RE.match(line.rstrip("\n"))
        if fence_char is None and match:
            fence_char, fence_len = match.group(2)[0], len(match.group(2))
            result.append(" " * len(line.rstrip("\n")) + ("\n" if line.endswith("\n") else ""))
            continue
        if fence_char is not None:
            if match and match.group(2)[0] == fence_char and len(match.group(2)) >= fence_len and not match.group(3).strip():
                fence_char = None
                fence_len = 0
            result.append(" " * len(line.rstrip("\n")) + ("\n" if line.endswith("\n") else ""))
            continue
        result.append(line)
    return "".join(result)


def front_matter(text: str, path: Path) -> str:
    if not text.startswith("---\n"):
        fail(f"{path}: missing YAML front matter")
    end = text.find("\n---\n", 4)
    if end < 0:
        fail(f"{path}: unterminated YAML front matter")
    block = text[4:end]
    mandatory = ("title:", "fixture: full-native")
    for marker in mandatory:
        if marker not in block:
            fail(f"{path}: front matter lacks {marker!r}")
    return block


def validate_mermaid(text: str, path: Path) -> tuple[str, ...]:
    blocks = [block for block in MERMAID_RE.findall(text)]
    if len(blocks) < 2:
        fail(f"{path}: expected two Mermaid source blocks")
    kinds = tuple(
        "flowchart" if "flowchart" in block else "sequence"
        for block in blocks
    )
    if "flowchart" not in kinds or "sequence" not in kinds:
        fail(f"{path}: Mermaid must include a flowchart and a sequence diagram")
    return kinds


def validate_math(text: str, path: Path) -> int:
    if not INLINE_MATH_RE.search(text):
        fail(f"{path}: missing inline dollar math")
    delimiters = [line.strip() for line in text.splitlines()]
    if delimiters.count("$$") < 2:
        fail(f"{path}: missing a double-dollar block-math pair")
    first = delimiters.index("$$")
    second = delimiters.index("$$", first + 1)
    if not any(line.strip() for line in delimiters[first + 1:second]):
        fail(f"{path}: block math is empty")
    return delimiters.count("$$") // 2


def validate_table_escapes(text: str, path: Path) -> None:
    if not any("|" in line and r"\|" in line for line in text.splitlines()):
        fail(f"{path}: table lacks an escaped pipe cell")
    if not any("|" in line and r"\\" in line for line in text.splitlines()):
        fail(f"{path}: table lacks a backslash sample")


def validate_footnotes(text: str, path: Path) -> int:
    visible = masked_code(text)
    definitions = set(FOOTNOTE_DEF_RE.findall(visible))
    references = set(FOOTNOTE_REF_RE.findall(visible)) - definitions
    if not definitions:
        fail(f"{path}: missing footnote definitions")
    missing = sorted(references - definitions)
    if missing:
        fail(f"{path}: footnote references without definitions: {', '.join(missing)}")
    return len(definitions)


def link_targets(text: str, path: Path) -> list[str]:
    targets = [match.group(1) for match in LINK_RE.finditer(text)]
    for target in targets:
        if target.lower().startswith(("javascript:", "data:", "file:")):
            fail(f"{path}: unsafe link target {target!r}")
    return targets


def anchors(text: str, path: Path) -> set[str]:
    return set(ID_RE.findall(masked_code(text)))


def validate_links(path: Path, text: str, anchor_cache: dict[Path, set[str]]) -> int:
    checked = 0
    for target in link_targets(text, path):
        parsed = urlsplit(target)
        if parsed.scheme or parsed.netloc:
            fail(f"{path}: fixture links must stay local: {target!r}")
        local = unquote(parsed.path)
        destination = (path.parent / local).resolve() if local else path.resolve()
        if not destination.is_file():
            fail(f"{path}: local target does not exist: {target!r} -> {destination}")
        checked += 1
        if parsed.fragment:
            if destination.suffix.lower() != ".md":
                fail(f"{path}: fragment points at a non-note: {target!r}")
            if destination not in anchor_cache:
                target_text, _ = read_markdown(destination)
                anchor_cache[destination] = anchors(target_text, destination)
            if parsed.fragment not in anchor_cache[destination]:
                fail(f"{path}: missing explicit anchor #{parsed.fragment} in {destination}")
    return checked


def validate_images(path: Path, text: str) -> int:
    count = 0
    for match in re.finditer(r"!\[[^\]]*\]\(([^)\s]+)", text):
        target = match.group(1)
        parsed = urlsplit(target)
        if parsed.scheme or parsed.netloc:
            fail(f"{path}: local image required, found {target!r}")
        destination = (path.parent / unquote(parsed.path)).resolve()
        if not destination.is_file():
            fail(f"{path}: missing image {target!r}")
        suffix = destination.suffix.lower()
        if suffix == ".png" and destination.read_bytes()[:8] != b"\x89PNG\r\n\x1a\n":
            fail(f"{path}: invalid PNG asset {destination}")
        if suffix == ".svg":
            try:
                root = ET.parse(destination).getroot()
            except ET.ParseError as error:
                fail(f"{path}: invalid SVG {destination}: {error}")
            if not root.tag.endswith("svg"):
                fail(f"{path}: SVG root is not <svg>: {destination}")
            for node in root.iter():
                if node.tag.endswith("script"):
                    fail(f"{destination}: SVG must not contain script")
                if any(attribute.lower().startswith("on") for attribute in node.attrib):
                    fail(f"{destination}: SVG must not contain event handlers")
                for value in node.attrib.values():
                    if re.search(r"(?:https?:)?//", value):
                        fail(f"{destination}: SVG contains an external reference")
        count += 1
    return count


def check(demo: Path) -> tuple[dict[str, str], dict[str, set[str]]]:
    demo = demo.resolve()
    if not demo.is_dir():
        fail(f"fixture directory does not exist: {demo}")

    markdown_paths = sorted(demo.rglob("*.md"))
    if len(markdown_paths) < 3:
        fail("fixture needs the README, two notes, and a nested note")
    if not (demo / "notes" / "nested").is_dir():
        fail("missing nested notes directory")

    texts: dict[str, str] = {}
    boms: list[str] = []
    for path in markdown_paths:
        text, has_bom = read_markdown(path)
        relative = path.relative_to(demo).as_posix()
        texts[relative] = text
        if has_bom:
            boms.append(relative)

    for relative in NOTE_PATHS:
        if relative not in texts:
            fail(f"missing note: {relative}")
        front_matter(texts[relative], demo / relative)

    if boms != ["notes/reference-and-anchors.md"]:
        fail(f"expected only the reference note to carry a UTF-8 BOM, found {boms}")

    all_notes = "\n".join(texts[relative] for relative in NOTE_PATHS)
    if not re.search(r"^> #{2,4} ", all_notes, re.MULTILINE):
        fail("missing a heading nested inside a quote")
    if not re.search(r"^> > ", all_notes, re.MULTILINE):
        fail("missing a doubly nested quote")
    if not re.search(r"^\s+- \[x\] ", all_notes, re.MULTILINE):
        fail("missing a completed nested task")
    if not re.search(r"^\s+- \[ \] ", all_notes, re.MULTILINE):
        fail("missing an incomplete nested task")
    if not re.search(r"^#{2,4} ", all_notes, re.MULTILINE):
        fail("missing nested headings")

    home = texts["home.zh-en.md"]
    validate_table_escapes(home, demo / "home.zh-en.md")
    math_blocks = validate_math(home, demo / "home.zh-en.md")
    mermaid_kinds = validate_mermaid(home, demo / "home.zh-en.md")
    fence_languages = {
        match.group(1)
        for line in all_notes.splitlines()
        if (match := re.match(r"^```([A-Za-z0-9_+-]+)\s*$", line))
    }
    for language in ("rust", "python", "bash", "json", "text"):
        if language not in fence_languages:
            fail(f"missing {language!r} code fence")

    footnote_count = sum(
        validate_footnotes(texts[relative], demo / relative)
        for relative in NOTE_PATHS
    )
    nested = texts["notes/nested/search-and-move.md"]
    if SEARCH_MARKER not in nested:
        fail(f"nested search note lacks {SEARCH_MARKER}")
    if "move-test: true" not in nested:
        fail("nested search/move note lacks its move-test marker")

    anchor_cache = {
        path: anchors(texts[path.relative_to(demo).as_posix()], path)
        for path in markdown_paths
    }
    link_count = sum(
        validate_links(demo / relative, text, anchor_cache)
        for relative, text in texts.items()
    )
    image_count = sum(validate_images(demo / relative, text) for relative, text in texts.items())

    for asset in ("assets/inkling-mark.png", "assets/inkling-mark.svg"):
        if not (demo / asset).is_file():
            fail(f"missing asset: {asset}")

    largest_relative = max(texts, key=lambda relative: (demo / relative).stat().st_size)
    largest_bytes = (demo / largest_relative).stat().st_size
    largest_lines = texts[largest_relative].count("\n") + bool(texts[largest_relative])
    return {
        "markdown": str(len(texts)),
        "notes": str(len(NOTE_PATHS)),
        "bom": str(len(boms)),
        "anchors": str(sum(len(items) for items in anchor_cache.values())),
        "links": str(link_count),
        "images": str(image_count),
        "footnotes": str(footnote_count),
        "math_blocks": str(math_blocks),
        "mermaid": "+".join(mermaid_kinds),
        "largest_bytes": str(largest_bytes),
        "largest_lines": str(largest_lines),
    }, anchor_cache


def main() -> int:
    default_demo = Path(__file__).resolve().parent.parent / "examples" / "full-demo"
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--demo-root", type=Path, default=default_demo, help="fixture directory")
    args = parser.parse_args()
    try:
        summary, _ = check(args.demo_root)
    except FixtureError as error:
        print(f"FAIL fixture QA: {error}", file=sys.stderr)
        return 1

    print("OK full-native fixture static checks")
    print("  " + ", ".join(f"{key}={value}" for key, value in summary.items()))
    print("  This checks Markdown/assets only; no GPUI rendering or save path was exercised.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
