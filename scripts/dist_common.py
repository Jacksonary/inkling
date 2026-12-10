#!/usr/bin/env python3
"""Shared, dependency-free helpers for Inkling distribution gates.

Everything in this module is deliberately deterministic: file ordering, JSON
serialisation, source-manifest scope, and the disclosure/package layouts. The
packagers, the disclosure generator, the package-metadata writer, and
``check-ci-package.py`` all import or mirror these definitions so a mismatch is
a gate failure rather than a documentation claim.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import stat
import tempfile
import time
from pathlib import Path, PurePosixPath

# 1980-01-01T00:00:00Z. It is the earliest timestamp a ZIP entry can carry and
# is used as the fixed default when SOURCE_DATE_EPOCH is not supplied.
SOURCE_DATE_EPOCH_DEFAULT = 315_532_800

COMPILED_PROFILE_RE = re.compile(
    rb"INKLING_COMPILED_PROFILE_V1;profile=([A-Za-z0-9_-]+)"
    rb";opt_level=([A-Za-z0-9._-]+);debug=([A-Za-z]+)"
)

DISCLOSURE_FILES = ("THIRD_PARTY_NOTICES.txt", "sbom.spdx.json")

# Official, unmodified Apache License 2.0 texts. Both are accepted as the
# authoritative project license: the apache.org distribution and the SPDX
# license-list copy. Comparing the SHA-256 of the normalized LICENSE text is
# stronger than a substring check and fails closed on edited license text.
APACHE_2_0_OFFICIAL_SHA256 = {
    "apache.org": "cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30",
    "spdx": "074e6e32c86a4c0ef8b3ed25b721ca23aca83df277cd88106ef7177c354615ff",
}
APACHE_2_0_ACCEPTED_SHA256 = frozenset(APACHE_2_0_OFFICIAL_SHA256.values())

# Byte-exact SHA-256 of the canonical texts checked into scripts/license-texts
# (SPDX license-list-data v3.27.0). The digest pins the checkout of each
# canonical text; simple project licenses are compared by a position-aware body
# comparison (see license_text_matches_canonical) rather than by the whole file.
# Only a leading copyright/notice block or the canonical MIT copyright
# placeholder may differ; the license wording itself must match as a word
# sequence (so re-wrapping is allowed, but extra or missing words are not).
# SOURCES.json records the upstream provenance, and tests cross-check both
# against this constant.
CANONICAL_LICENSE_TEXTS_DIR = Path(__file__).resolve().parent / "license-texts"
CANONICAL_LICENSE_SHA256 = {
    "MIT": "b05785f9f18e6716bab63424b11454513b9943a222595b70411009202fc592b5",
    "Apache-2.0": "074e6e32c86a4c0ef8b3ed25b721ca23aca83df277cd88106ef7177c354615ff",
    "LGPL-2.1-or-later": "5749785c8bdefafcb5d798270ed0a967036fe2ca63dcedade1627565dfef81d2",
    "MPL-2.0": "66a3107d5ad6a058aab753eaac2047ccb2ed0e39465dd0fe5844da3e300d5172",
    "Zlib": "bfb1112d49db5b1daecdfef24bd7e2f3ea0bafb33aa67aa0ab51e2bf8407c03d",
}

# Known SPDX identifiers are compared case-insensitively and returned in their
# canonical spelling so Apache-2.0 detection cannot be bypassed by casing.
KNOWN_SPDX_LICENSE_IDS = {
    "apache-2.0": "Apache-2.0",
    "mit": "MIT",
    "mpl-2.0": "MPL-2.0",
    "zlib": "Zlib",
    "lgpl-2.1": "LGPL-2.1",
    "lgpl-2.1-or-later": "LGPL-2.1-or-later",
    "llvm-exception": "LLVM-exception",
}

SPDX_OPERATORS = frozenset({"AND", "OR", "WITH"})
_SPDX_TOKEN_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9.+-]*")
_SPDX_COMPOUND_RE = re.compile(r"\b(?:AND|OR|WITH)\b")

# Used when an expression has more than one token but no recognized SPDX
# operator (for example "MIT, Zlib", "MIT Zlib", or "MIT XOR Zlib"). Treating it
# as a plain simple identifier would silently skip text verification, so it is
# reported explicitly instead.
UNPARSED_LICENSE_NOTE = (
    "expression could not be parsed; license texts not independently verified"
)


class ProjectLicenseError(Exception):
    """A declared project license is not backed by its authoritative text."""

# Directory, relative to the archive root, that carries the disclosure files.
# PACKAGE_METADATA.json lives in the same directory for every platform.
DISCLOSURE_DIRS = {
    "linux": "share/doc/inkling",
    "macos": "Contents/Resources",
    "windows": "",
}

SOURCE_MANIFEST_FILES = (
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "build.rs",
    "LICENSE",
    "NOTICE",
    "scripts/bundle-linux.sh",
    "scripts/bundle-macos.sh",
    "scripts/bundle-windows.ps1",
    "scripts/dist_common.py",
    "scripts/generate-third-party-notices.py",
    "scripts/deterministic-archive.py",
    "scripts/release_semver.py",
    "scripts/write-package-metadata.py",
)
SOURCE_MANIFEST_DIRS = ("src", "assets", "scripts/license-texts")
SOURCE_MANIFEST_SKIP_DIRS = {".git", "target", "__pycache__", ".DS_Store"}


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def normalize_spdx_token(token: str) -> str:
    """Normalize one SPDX token for comparison.

    Strips surrounding parentheses/brackets and a trailing ``+``, then maps
    known identifiers case-insensitively to their canonical spelling. Unknown
    tokens are returned unchanged apart from the stripping so a note can still
    name them.
    """
    text = (token or "").strip().strip("()[]")
    text = text.rstrip("+")
    if not text:
        return token.strip("()[]")
    return KNOWN_SPDX_LICENSE_IDS.get(text.casefold(), text)


def spdx_license_tokens(expression: str) -> list[str]:
    """Return normalized license identifiers in an SPDX expression, no operators."""
    return [
        normalize_spdx_token(token)
        for token in _SPDX_TOKEN_RE.findall(expression or "")
        if token not in SPDX_OPERATORS
    ]


def spdx_expression_operators(expression: str) -> frozenset[str]:
    """Return the AND/OR/WITH operators present in an SPDX expression."""
    return frozenset(re.findall(r"\b(?:AND|OR|WITH)\b", expression or ""))


def spdx_expression_is_compound(expression: str) -> bool:
    """True when the expression combines licenses with OR/AND/WITH or ``/``."""
    text = expression or ""
    if "/" in text:
        return True
    return spdx_expression_operators(text) != frozenset()


def _compound_license_note(
    expression: str, tokens: list[str], *, apache_verified: bool
) -> str:
    """Describe a compound expression and name the license texts not verified."""
    operators = spdx_expression_operators(expression)
    has_slash = "/" in (expression or "")
    relation_parts: list[str] = []
    if "AND" in operators and ("OR" in operators or has_slash):
        relation_parts.append(
            "mixes AND and OR/slash: every AND branch applies and OR/slash lists alternatives"
        )
    elif "AND" in operators:
        relation_parts.append("uses AND: all listed licenses apply")
    elif "OR" in operators or has_slash:
        if "OR" in operators and has_slash:
            relation_parts.append(
                "uses OR and slash: the listed licenses are alternatives"
            )
        elif "OR" in operators:
            relation_parts.append("uses OR: the listed licenses are alternatives")
        else:
            relation_parts.append(
                "uses a slash: the listed licenses are alternatives"
            )
    if "WITH" in operators:
        relation_parts.append("uses WITH: an SPDX exception modifies a license")
    relation = "; ".join(relation_parts) or "combines several SPDX terms"

    verified = {"Apache-2.0"} if apache_verified else set()
    unverified: list[str] = []
    for token in tokens:
        if token not in verified and token not in unverified:
            unverified.append(token)

    if apache_verified:
        note = (
            f"Project license is a compound SPDX expression ({relation}); LICENSE "
            "contains the official Apache License 2.0 text and is the "
            "project-wide declaration."
        )
    else:
        note = (
            f"Project license is a compound SPDX expression ({relation}); LICENSE "
            "is the project-wide declaration and does not reproduce the full text "
            "of every listed license."
        )
    if unverified:
        note += " Unverified license texts: " + ", ".join(unverified) + "."
    return note


def _unparsed_license_note(expression: str, tokens: list[str]) -> str:
    """Describe an expression with several tokens but no recognized operator."""
    note = (
        f"License expression {expression!r} has multiple terms but no "
        f"recognized AND/OR/WITH operator: {UNPARSED_LICENSE_NOTE}."
    )
    if tokens:
        note += " Unrecognized terms: " + ", ".join(tokens) + "."
    return note


def normalized_license_text(data: bytes) -> bytes:
    """Normalize CRLF line endings to LF before hashing a license text."""
    return data.replace(b"\r\n", b"\n")


def strip_utf8_bom(data: bytes) -> bytes:
    """Drop a leading UTF-8 BOM; used before the empty-text check."""
    return data[3:] if data.startswith(b"\xef\xbb\xbf") else data


# Attribution lines are the only tolerated difference from the canonical
# wording, and only in two positions: the contiguous notice block at the very
# top, and the canonical MIT copyright placeholder. Their syntax is strict so
# that extra license terms cannot ride along on a line that merely starts with
# "Copyright", "All rights reserved", or "SPDX-License-Identifier".
_ATTRIBUTION_HEAD_RE = re.compile(
    r"^(?:copyright\b|all rights reserved\b|spdx-license-identifier\b)",
    re.IGNORECASE,
)

# "All rights reserved." must be the whole line (case-insensitive; per-line
# whitespace is already collapsed and stripped).
_ALL_RIGHTS_RESERVED_RE = re.compile(r"^all rights reserved\.$", re.IGNORECASE)

# "SPDX-License-Identifier: <known-id>" must be the whole line; anything after
# the identifier makes it invalid.
_SPDX_NOTICE_RE = re.compile(
    r"^spdx-license-identifier:\s*([A-Za-z0-9][A-Za-z0-9.+-]*)$",
    re.IGNORECASE,
)

# Copyright + optional "(c)"/"©" + year or year range + a non-empty holder.
_COPYRIGHT_ATTRIBUTION_RE = re.compile(
    r"^copyright\s+(?:(?:\(c\)|©)\s*)?"
    r"(?P<year>\d{4}(?:\s*[-–—]\s*\d{4})?)\s+(?P<holder>.+)$",
    re.IGNORECASE,
)

# A holder name (inline or on a continuation line) may only contain these
# characters; clause punctuation such as ":" and ";" is excluded.
_HOLDER_TEXT_RE = re.compile(r"^[\w .,&'()/–—-]+$", re.UNICODE)

# A clause sentence begins with a period followed by whitespace and more text.
# A single trailing period ("Acme Inc.") is allowed.
_CLAUSE_AFTER_PERIOD_RE = re.compile(r"\.\s+\S")

# At most this many holder continuation lines may follow a Copyright line.
MAX_HOLDER_CONTINUATION_LINES = 5

# The exact placeholder line in the canonical MIT text; a project substitutes
# its real copyright line(s) at this position.
_MIT_PLACEHOLDER_RE = re.compile(
    r"^copyright\s+\(c\)\s+<year>\s+<copyright\s+holders>$",
    re.IGNORECASE,
)

# Common, semantically identical MIT headings. Only the heading line is
# normalized; the rest of the body is compared as a word sequence.
_MIT_TITLE_VARIANTS = frozenset(
    {
        "mit license",
        "the mit license",
        "mit license (mit)",
        "the mit license (mit)",
    }
)
_MIT_TITLE_CANONICAL = "MIT License"

# NOTICE is the single source of truth for copyright holders. For the simple
# non-Apache licenses, every Copyright line in LICENSE must match one
# Copyright line in the repository root NOTICE, so the holder is no longer
# free text that the LICENSE alone can introduce.
#
# The comparison is deliberately forgiving about the conventional variations
# only: case, whitespace, an optional "(c)"/"(C)"/"©", and comma/hyphen/dash
# year separators. The holder itself must match word for word.
_COPYRIGHT_HEAD_RE = re.compile(r"^copyright\b", re.IGNORECASE)
_COPYRIGHT_LINE_RE = re.compile(
    r"^copyright\s+(?:(?:\(c\)|©)\s*)?"
    r"(?P<years>\d{4}(?:\s*(?:[-–—,]|and)\s*\d{4})*),?"
    r"\s+(?P<holder>.+)$",
    re.IGNORECASE,
)


def _normalize_copyright_line(line: str) -> str | None:
    """Return a comparable key for a Copyright line, or ``None`` if unusable.

    Normalization folds case and whitespace, drops an optional ``(c)``/``©``,
    and canonicalizes year separators (comma, en/em dash, ``and``) to ``-`` so
    that ``Copyright (C) 1991, 1999 Acme`` and ``Copyright 1991-1999 Acme``
    compare equal. An optional comma after the year list is ignored. The holder
    text is copied verbatim (after whitespace folding), so extra, missing, or
    reworded holder words never match.
    """
    collapsed = re.sub(r"\s+", " ", line).strip().casefold()
    match = _COPYRIGHT_LINE_RE.match(collapsed)
    if match is None:
        return None
    years = re.sub(r"\s+", "", match.group("years"))
    years = re.sub(r"[,–—]|and", "-", years)
    holder = re.sub(r"\s+", " ", match.group("holder")).strip()
    if not holder:
        return None
    return f"{years} {holder}"


def _declared_copyright_lines(
    root: Path, error=ProjectLicenseError
) -> frozenset[str]:
    """Collect the Copyright lines declared in the repository root NOTICE.

    Non-Apache simple licenses must anchor their copyright holders here. A
    missing NOTICE, or one without a single Copyright line, is a hard failure.
    Only lines that parse as ``Copyright <year(s)> <holder>`` enter the
    allow-list; any other Copyright line simply cannot be matched by LICENSE.
    """
    notice_path = Path(root) / "NOTICE"
    try:
        data = notice_path.read_bytes()
    except OSError as exc:
        raise error(
            f"{notice_path} is missing or unreadable. A non-Apache simple "
            "license must declare its copyright holders in the repository "
            "root NOTICE so every LICENSE Copyright line can be verified "
            "against it."
        ) from exc
    lines = _license_lines(data)
    if not any(_COPYRIGHT_HEAD_RE.match(line) for line in lines):
        raise error(
            f"{notice_path} must contain at least one Copyright line for a "
            "non-Apache simple license."
        )
    return frozenset(
        key
        for key in (_normalize_copyright_line(line) for line in lines)
        if key is not None
    )


def _license_lines(data: bytes) -> list[str]:
    """Split a license text into non-empty lines with collapsed whitespace."""
    text = strip_utf8_bom(normalized_license_text(data)).decode(
        "utf-8", "replace"
    )
    normalized = (re.sub(r"\s+", " ", line).strip() for line in text.splitlines())
    return [line for line in normalized if line]


def _is_notice_like(line: str) -> bool:
    """True when the line claims to be a copyright/notice attribution line."""
    return _ATTRIBUTION_HEAD_RE.match(line) is not None


def _is_strict_holder(text: str) -> bool:
    """Validate a holder name: no clauses, no ':'/';', no extra sentences."""
    text = text.strip()
    if not text:
        return False
    if ":" in text or ";" in text:
        return False
    if _CLAUSE_AFTER_PERIOD_RE.search(text):
        return False
    return _HOLDER_TEXT_RE.match(text) is not None


def _is_copyright_attribution(line: str) -> bool:
    match = _COPYRIGHT_ATTRIBUTION_RE.match(line)
    return bool(match) and _is_strict_holder(match.group("holder"))


def _is_allowed_copyright_line(
    line: str, allowed: frozenset[str] | None
) -> bool:
    """True when a Copyright line may appear in a tolerated attribution region.

    Without an allow-list (only used for callers that do not anchor to
    NOTICE) the historical strict syntax applies. With an allow-list, the
    line must normalize to a Copyright line declared in NOTICE, which keeps
    the holder text exact while permitting the conventional NOTICE spellings
    (comma-separated years, ``Acme, Inc.``, e-mail addresses, quotes, ...).
    """
    if allowed is None:
        return _is_copyright_attribution(line)
    key = _normalize_copyright_line(line)
    return key is not None and key in allowed


def _is_all_rights_reserved(line: str) -> bool:
    return _ALL_RIGHTS_RESERVED_RE.match(line) is not None


def _is_spdx_attribution(line: str) -> bool:
    match = _SPDX_NOTICE_RE.match(line)
    return bool(match) and match.group(1).casefold() in KNOWN_SPDX_LICENSE_IDS


def _is_holder_continuation(line: str) -> bool:
    """True when a line may continue the holder name of a Copyright line."""
    if _is_notice_like(line):
        return False
    return _is_strict_holder(line)


def _attribution_unit_ends(
    lines: list[str],
    position: int,
    allowed_copyright_lines: frozenset[str] | None = None,
) -> list[int]:
    """End positions after consuming one valid attribution unit.

    Without an allow-list, a Copyright line may be followed by up to
    ``MAX_HOLDER_CONTINUATION_LINES`` holder continuation lines, so each
    possible continuation count yields an end position. The caller backtracks
    over them, which keeps a canonical body line from being swallowed as a
    holder when the two readings are ambiguous.

    With an allow-list the holder is bound to NOTICE, so a Copyright line is
    exactly one line and continuation lines are not consumed at all: each
    holder must be its own Copyright line in both LICENSE and NOTICE.
    """
    if position >= len(lines):
        return []
    line = lines[position]
    if _is_all_rights_reserved(line) or _is_spdx_attribution(line):
        return [position + 1]
    if not _is_allowed_copyright_line(line, allowed_copyright_lines):
        return []
    ends = [position + 1]
    if allowed_copyright_lines is not None:
        return ends
    end = position + 1
    while (
        len(ends) <= MAX_HOLDER_CONTINUATION_LINES
        and end < len(lines)
        and _is_holder_continuation(lines[end])
    ):
        end += 1
        ends.append(end)
    return ends


def _attribution_body_starts(
    lines: list[str],
    start: int,
    allowed_copyright_lines: frozenset[str] | None = None,
) -> set[int]:
    """All positions reachable after a run of valid attribution units."""
    starts: set[int] = set()
    pending = [start]
    visited: set[int] = set()
    while pending:
        position = pending.pop()
        if position in visited:
            continue
        visited.add(position)
        starts.add(position)
        for end in _attribution_unit_ends(
            lines, position, allowed_copyright_lines
        ):
            pending.append(end)
    return starts


def _token_sequence(lines: list[str]) -> list[str]:
    """Flatten lines into a whitespace-delimited word sequence."""
    tokens: list[str] = []
    for line in lines:
        tokens.extend(line.split())
    return tokens


def license_text_matches_canonical(
    data: bytes,
    canonical: bytes,
    license_id: str,
    allowed_copyright_lines: frozenset[str] | None = None,
) -> bool:
    """Compare a candidate LICENSE with a pinned canonical text, by position.

    Allowed differences are deliberately narrow:

    * a contiguous copyright/notice block at the very top, before the first
      canonical line, made only of attribution lines: ``Copyright <year[s]>
      <holder>``, the exact line ``All rights reserved.``, or the exact line
      ``SPDX-License-Identifier: <known-id>``;
    * the canonical MIT placeholder ``Copyright (c) <year> <copyright holders>``
      replaced in place by such an attribution block;
    * a handful of equivalent MIT title spellings.

    When ``allowed_copyright_lines`` is provided (the normal path for the
    simple non-Apache licenses), every Copyright line in those regions must
    normalize to a Copyright line declared in the repository root NOTICE. The
    holder is therefore bound to NOTICE instead of being free text: an extra or
    reworded holder, or any clause appended to it, is not consumed and fails.
    Holder continuation lines are not accepted in this mode, because NOTICE
    must declare each holder on its own Copyright line.

    The remaining body is compared as a whitespace-delimited word sequence, so
    the same wording re-wrapped over different lines still matches. Extra or
    missing words, rewritten wording, and attribution-like lines anywhere else
    fail closed.
    """
    candidate = _license_lines(data)
    expected = _license_lines(canonical)

    has_placeholder = license_id == "MIT" and any(
        _MIT_PLACEHOLDER_RE.match(line) for line in expected
    )
    expected_tokens = _token_sequence(
        [
            line
            for line in expected
            if not (license_id == "MIT" and _MIT_PLACEHOLDER_RE.match(line))
        ]
    )

    # The notice block may only be consumed when the canonical text itself does
    # not start with an attribution-like line (then it is wording and must
    # match). A candidate whose body would start with an unconsumed
    # attribution-like line is rejected outright rather than compared.
    if expected and not _is_notice_like(expected[0]):
        body_starts = sorted(
            _attribution_body_starts(candidate, 0, allowed_copyright_lines)
        )
    else:
        body_starts = [0]

    for start in body_starts:
        if start < len(candidate) and _is_notice_like(candidate[start]):
            continue
        body = candidate[start:]
        if license_id == "MIT" and body and body[0].casefold() in _MIT_TITLE_VARIANTS:
            body = [_MIT_TITLE_CANONICAL] + body[1:]

        if has_placeholder:
            if len(body) < 2:
                continue
            if _MIT_PLACEHOLDER_RE.match(body[1]):
                # The canonical placeholder was left untouched.
                if _token_sequence(body[:1] + body[2:]) == expected_tokens:
                    return True
                continue
            # Real attribution lines replace the placeholder, and the first one
            # must be a Copyright line (the placeholder itself is a copyright
            # slot, not a general notice slot).
            if not _is_allowed_copyright_line(body[1], allowed_copyright_lines):
                continue
            for end in (
                _attribution_body_starts(body, 1, allowed_copyright_lines) - {1}
            ):
                if end < len(body) and _is_notice_like(body[end]):
                    continue
                if _token_sequence(body[:1] + body[end:]) == expected_tokens:
                    return True
            continue

        if _token_sequence(body) == expected_tokens:
            return True
    return False


def canonical_license_text(license_id: str, error=ProjectLicenseError) -> bytes:
    """Load and verify a pinned canonical text from scripts/license-texts."""
    path = CANONICAL_LICENSE_TEXTS_DIR / f"{license_id}.txt"
    try:
        data = path.read_bytes()
    except OSError as exc:
        raise error(
            f"canonical {license_id} license text is missing or unreadable: "
            f"{path} ({exc})."
        ) from exc
    expected = CANONICAL_LICENSE_SHA256.get(license_id)
    digest = sha256_bytes(data)
    if expected is None or digest != expected:
        raise error(
            f"canonical {license_id} license text at {path} has SHA-256 {digest}; "
            f"expected {expected}."
        )
    return data


def _validate_license_file(root: Path, value: str, error) -> None:
    text = value.strip()
    normalized = text.replace("\\", "/")
    if (
        text.startswith(("/", "\\"))
        or re.match(r"^[A-Za-z]:", text) is not None
        or PurePosixPath(normalized).is_absolute()
    ):
        raise error(
            f"Cargo.toml license-file={value!r} must be a relative path inside "
            "the repository root."
        )
    parts = PurePosixPath(normalized).parts
    if ".." in parts:
        raise error(
            f"Cargo.toml license-file={value!r} must not contain '..' path "
            "components."
        )
    path = root.joinpath(*parts)
    try:
        resolved = path.resolve()
        resolved.relative_to(root.resolve())
    except (OSError, ValueError) as exc:
        raise error(
            f"Cargo.toml license-file={value!r} resolves outside the repository root."
        ) from exc
    if not resolved.is_file():
        raise error(
            f"Cargo.toml license-file={value!r} is not a regular file: {resolved}."
        )
    try:
        data = resolved.read_bytes()
    except OSError as exc:
        raise error(
            f"Cargo.toml license-file={value!r} is unreadable: {resolved} ({exc})."
        ) from exc
    if not strip_utf8_bom(data).strip():
        raise error(f"Cargo.toml license-file={value!r} is empty: {resolved}.")


def validate_project_license(
    root: Path,
    project_license: str,
    license_file: str = "",
    error=ProjectLicenseError,
) -> str:
    """Validate the root LICENSE and an optional Cargo.toml ``license-file``.

    Tokens are normalized before matching: a trailing ``+`` is dropped,
    parentheses are stripped, and known SPDX identifiers are compared
    case-insensitively. A declared Apache-2.0 token (in any of those spellings)
    requires the exact official text (SHA-256 of the CRLF-normalized bytes).
    Other simple identifiers with a checked-in canonical text use a
    position-aware comparison: a leading copyright/notice block and the MIT
    copyright placeholder may differ, but the remaining wording must match as
    a word sequence (re-wrapping is allowed, extra/missing words are not).
    For those licenses the repository root NOTICE must exist and declare at
    least one Copyright line; every Copyright line in the tolerated regions
    must match a NOTICE line after normalization (case, whitespace, optional
    ``(c)``/``©``, and year separators only), so holders are not free text.
    Apache-2.0 is unaffected and still uses the whole-file hash.
    Unknown simple identifiers return a note saying their
    text was not independently verified. Compound expressions only require the
    project-wide declaration and return a note naming the license texts that
    were not verified. An expression with several tokens but no recognized
    operator is reported as unparsed rather than silently accepted.
    """
    root = Path(root)
    if license_file:
        _validate_license_file(root, license_file, error)
    if not project_license or project_license == "NOASSERTION":
        return ""

    tokens = spdx_license_tokens(project_license)
    compound = spdx_expression_is_compound(project_license)
    license_path = root / "LICENSE"
    try:
        data = license_path.read_bytes()
    except OSError as exc:
        raise error(
            f"Cargo.toml declares license = {project_license!r} but "
            f"{license_path} is missing or unreadable. Add the authoritative "
            "license text at the repository root as LICENSE, or correct the "
            "Cargo.toml declaration."
        ) from exc
    if not strip_utf8_bom(data).strip():
        raise error(
            f"{license_path} is empty; the declared project license "
            f"{project_license!r} requires its authoritative license text."
        )

    if "Apache-2.0" in tokens:
        digest = sha256_bytes(normalized_license_text(data))
        if digest not in APACHE_2_0_ACCEPTED_SHA256:
            accepted = ", ".join(sorted(APACHE_2_0_ACCEPTED_SHA256))
            raise error(
                f"{license_path} does not match an accepted official Apache "
                f"License 2.0 text (SHA-256 {digest}; expected one of: "
                f"{accepted}). The declared project license "
                f"{project_license!r} requires the unmodified official text."
            )
        if compound:
            return _compound_license_note(
                project_license, tokens, apache_verified=True
            )
        if len(tokens) > 1:
            return _unparsed_license_note(project_license, tokens)
        return ""

    if compound:
        return _compound_license_note(
            project_license, tokens, apache_verified=False
        )

    if len(tokens) > 1:
        return _unparsed_license_note(project_license, tokens)

    if len(tokens) == 1:
        token = tokens[0]
        if token in CANONICAL_LICENSE_SHA256 and token != "Apache-2.0":
            canonical = canonical_license_text(token, error)
            declared_copyright = _declared_copyright_lines(root, error)
            if not license_text_matches_canonical(
                data, canonical, token, declared_copyright
            ):
                raise error(
                    f"{license_path} does not match the canonical {token} "
                    "license text. The declared project license "
                    f"{project_license!r} requires the unmodified license "
                    "wording; only a leading copyright/notice block or the MIT "
                    "copyright placeholder may differ, and every Copyright "
                    "line there must match a Copyright line in NOTICE."
                )
            return ""
        return (
            f"License id {token} is not in canonical set; its text is not "
            "independently verified."
        )
    return ""


def canonical_json_bytes(value: object) -> bytes:
    """UTF-8 JSON with sorted keys and no insignificant whitespace."""
    text = json.dumps(
        value,
        ensure_ascii=False,
        sort_keys=True,
        separators=(",", ":"),
        allow_nan=False,
    )
    return text.encode("utf-8") + b"\n"


def _atomic_write_bytes(path: Path, data: bytes) -> None:
    """Replace ``path`` atomically so a failed write keeps the old file."""

    path.parent.mkdir(parents=True, exist_ok=True)
    descriptor, temporary = tempfile.mkstemp(
        dir=path.parent, prefix=f".{path.name}.", suffix=".tmp"
    )
    temporary_path = Path(temporary)
    try:
        with os.fdopen(descriptor, "wb") as target:
            target.write(data)
        os.chmod(temporary_path, 0o644)
        os.replace(temporary_path, path)
    except BaseException:
        temporary_path.unlink(missing_ok=True)
        raise


def write_canonical_json(path: Path, value: object) -> None:
    _atomic_write_bytes(path, canonical_json_bytes(value))


def source_date_epoch(value: int | str | None = None) -> int:
    if value is None:
        value = os.environ.get("SOURCE_DATE_EPOCH")
    if value is None or (isinstance(value, str) and not value.strip()):
        return SOURCE_DATE_EPOCH_DEFAULT
    try:
        epoch = int(str(value).strip())
    except ValueError as error:
        raise ValueError(f"SOURCE_DATE_EPOCH is not an integer: {value!r}") from error
    if epoch < 0:
        raise ValueError(f"SOURCE_DATE_EPOCH must not be negative: {epoch}")
    return epoch


def generated_at(epoch: int) -> str:
    """UTC RFC3339 timestamp with a trailing Z, independent of the host TZ."""
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(epoch))


def archive_sidecar_path(archive: Path) -> Path:
    return archive.with_name(archive.name + ".sha256")


def sidecar_text(digest: str, archive_name: str) -> str:
    return f"{digest}  {archive_name}\n"


def write_archive_sidecar(archive: Path, digest: str) -> Path:
    sidecar = archive_sidecar_path(archive)
    _atomic_write_bytes(sidecar, sidecar_text(digest, archive.name).encode("ascii"))
    return sidecar


def read_archive_sidecar(archive: Path) -> tuple[str, str]:
    sidecar = archive_sidecar_path(archive)
    try:
        line = sidecar.read_text(encoding="ascii").strip()
    except OSError as error:
        raise ValueError(f"archive checksum sidecar is missing or unreadable: {sidecar} ({error})") from error
    match = re.fullmatch(r"([0-9a-fA-F]{64})[ \t]+(\S+)", line)
    if match is None:
        raise ValueError(f"archive checksum sidecar is malformed: {sidecar}")
    digest, name = match.group(1).lower(), match.group(2)
    if name != archive.name:
        raise ValueError(
            f"archive checksum sidecar names {name!r}, expected {archive.name!r}"
        )
    return digest, name


def _iter_manifest_paths(root: Path) -> list[Path]:
    paths: list[Path] = []
    for relative in SOURCE_MANIFEST_FILES:
        path = root / relative
        if path.is_file():
            paths.append(path)
    for directory in SOURCE_MANIFEST_DIRS:
        base = root / directory
        if not base.is_dir():
            continue
        for dirpath, dirnames, filenames in os.walk(base):
            dirnames[:] = sorted(
                name for name in dirnames if name not in SOURCE_MANIFEST_SKIP_DIRS
            )
            for name in sorted(filenames):
                if name in SOURCE_MANIFEST_SKIP_DIRS:
                    continue
                path = Path(dirpath) / name
                if path.is_file() and not path.is_symlink():
                    paths.append(path)
    return sorted(set(paths), key=lambda item: item.relative_to(root).as_posix())


def source_manifest(root: Path) -> dict[str, object]:
    root = root.resolve()
    files = []
    for path in _iter_manifest_paths(root):
        relative = path.relative_to(root).as_posix()
        files.append(
            {
                "path": relative,
                "sha256": sha256_file(path),
                "size": path.stat().st_size,
            }
        )
    return {"schema": "inkling-source-manifest/v1", "files": files}


def source_manifest_sha256(root: Path) -> str:
    return sha256_bytes(canonical_json_bytes(source_manifest(root)))


def compiled_profile_markers(binary: Path) -> set[str]:
    markers: set[str] = set()
    carry = b""
    with binary.open("rb") as source:
        while chunk := source.read(1024 * 1024):
            data = carry + chunk
            for match in COMPILED_PROFILE_RE.finditer(data):
                markers.add(match.group(0).decode("ascii"))
            carry = data[-256:]
    return markers


def normalize_mode(mode: int, *, directory: bool) -> int:
    if directory:
        return 0o755
    if mode & 0o111:
        return 0o755
    return 0o644


def normalized_members(source: Path, prefix: str) -> list[tuple[str, Path | None, int]]:
    """Return sorted (archive-name, path-or-None-for-dir, normalized-mode)."""
    source = source.resolve()
    if not prefix or "/" in prefix or "\\" in prefix or prefix in (".", ".."):
        raise ValueError(f"invalid archive prefix: {prefix!r}")
    members: list[tuple[str, Path | None, int]] = [(prefix, None, 0o755)]
    for dirpath, dirnames, filenames in os.walk(source):
        dirnames[:] = sorted(name for name in dirnames if name not in SOURCE_MANIFEST_SKIP_DIRS)
        relative_dir = Path(dirpath).relative_to(source)
        for name in dirnames:
            path = Path(dirpath) / name
            relative = (relative_dir / name).as_posix()
            members.append((f"{prefix}/{relative}", None, 0o755))
        for name in sorted(filenames):
            if name in SOURCE_MANIFEST_SKIP_DIRS:
                continue
            path = Path(dirpath) / name
            if path.is_symlink():
                raise ValueError(f"refusing to archive symlink: {path}")
            relative = (relative_dir / name).as_posix()
            mode = normalize_mode(stat.S_IMODE(path.stat().st_mode), directory=False)
            members.append((f"{prefix}/{relative}", path, mode))
    return sorted(members, key=lambda item: item[0])


def _relative_member_path(group_root: str, group_name: str, member: str) -> str:
    """Join archive layout parts with POSIX separators, dropping empty parts."""
    parts = [part for part in (group_root, group_name, member) if part]
    return str(PurePosixPath(*parts))


def disclosure_member_path(platform: str, filename: str) -> str:
    directory = DISCLOSURE_DIRS[platform]
    return _relative_member_path("", directory, filename)


def package_metadata_path(platform: str) -> str:
    return disclosure_member_path(platform, "PACKAGE_METADATA.json")
