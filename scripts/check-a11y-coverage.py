#!/usr/bin/env python3
"""Report CI accessibility coverage.

The gate has two test classes:

* ``REQUIRED_TESTS`` are pure-Node production-property tests. They build the
  same status-bar/menu-bar accessibility values the renderer uses, without an
  AccessKit adapter, so every named result must actually be ``ok``. Missing,
  renamed, ignored, or failed required tests make the gate exit 1.
* ``REAL_TREE_TESTS`` exercise a live AccessKit tree. The GPUI test platform
  does not activate an adapter on hosted runners, so these tests print
  ``skipped: real AccessKit tree unavailable ...`` and return. They are run
  with ``--nocapture`` for an explicit coverage record and reported as
  ``real_tree_percent``; a 0/3 adapter-less run is informational and must not
  make CI permanently red. A live tree remains a manual screen-reader
  acceptance item.

This checker consumes the concatenated ``--nocapture`` transcript of the Debug
test binary. It attributes skip markers to the real-tree test whose transcript
contains them, reports duplicate/unattributed markers, and requires every
required pure-Node test to pass.

It also reports explicit ``font.rs`` platform-font skips from a separate
``--font-log`` transcript. Those tests return early when the host has no usable
CJK face; the ordinary filtered Debug run hides the markers, so CI captures a
separate ``--nocapture rendering::font::`` transcript and names every skip in
the job log and step summary. A font test that actually fails, or a transcript
with zero matching tests, always fails the gate. Explicit skips, ``#[ignore]``d
tests, and configured tests missing from the transcript are warnings by default
because hosted runner images are not guaranteed a CJK face;
``--fail-on-font-skip`` turns them into failures on a host that declares one
(the Linux watcher/safety-gates legs install ``fonts-noto-cjk`` and
``fontconfig``, so they pass the flag).
"""

from __future__ import annotations

import argparse
import os
import re
import sys
from pathlib import Path

SKIP_MARKER = "skipped: real AccessKit tree unavailable"

# Shared production-property tests that do not need a platform adapter. Keep
# these names in sync with the source; a removed or renamed test is a gate
# failure rather than a silent loss of coverage.
#
# Coverage boundary (R9-CI4): these tests project the production element
# builders (``status_value_element``, ``apply_status_root_attrs``, and the menu
# bar active-descendant helpers), so REQUIRED 4/4 proves the builders publish
# the Role/label/value data the renderer is supposed to use, and the shared
# render-input derivations return the same arguments. It does *not* prove that
# ``Render`` passes the same ``App`` state snapshot into that builder, because
# the builder extraction itself is an app-owner change (R9-AX2/R9-CI4). Do not
# treat a green 4/4 as a wire-level Render assertion until that linkage test
# lands.
REQUIRED_TESTS = (
    "app::status_bar::tests::status_bar_root_role_and_summary_are_shared_with_the_render",
    "app::status_bar::tests::status_values_expose_live_numbers_to_assistive_technology",
    "app::tests::menu_bar_active_descendant_helper_walks_a_synthetic_tree",
    "app::tests::menu_bar_top_level_keyboard_focus_claims_active_descendant",
)

# Adapter-dependent end-to-end tests. These are informational: the hosted test
# platform cannot activate AccessKit, so 0/3 coverage is expected.
REAL_TREE_TESTS = (
    "app::tests::status_bar_exposes_a_status_role_and_label_when_an_a11y_tree_is_available",
    "app::tests::status_bar_is_not_a_tab_stop_and_fits_a_narrow_window",
    "app::tests::menu_bar_a11y_active_descendant_is_a_menu_bar_descendant",
)

TEST_LINE = re.compile(r"^\s*test (?P<name>\S+) \.\.\.(?P<suffix>.*)$")
RUNNING_LINE = re.compile(r"(?m)^\s*running \d+ tests?\b")
ANSI_ESCAPE = re.compile(r"\x1b\[[0-9;]*m")
RESULT_TOKENS = {"ok", "FAILED", "ignored"}
SKIPPED_TEXT = re.compile(r"\bskipped\s*:")

# Every `#[test]` in ``src/rendering/font.rs``. Tests that can return early
# with an explicit skip marker still go through ``parse_font_skips``; the
# non-skipping logic tests are included so a renamed or deleted font test is
# missing from the transcript instead of silently losing coverage. Keep in sync
# with the source; the QA suite cross-checks both lists.
FONT_TESTS = (
    "rendering::font::tests::discovers_and_measures_local_font",
    "rendering::font::tests::prepare_releases_the_original_font_bytes_after_subsetting",
    "rendering::font::tests::cjk_required_predicate_includes_punctuation_but_not_ascii_or_fullwidth",
    "rendering::font::tests::cjk_required_covers_compatibility_enclosed_and_jamo_blocks",
    "rendering::font::tests::explicit_font_fallback_notice_only_fires_for_explicit_fonts_with_gaps",
    "rendering::font::tests::halfwidth_katakana_is_required_without_steering_the_primary_face",
    "rendering::font::tests::base_candidates_list_platform_cjk_faces",
    "rendering::font::tests::macos_candidates_are_real_files_or_explicitly_skipped",
    "rendering::font::tests::base_candidates_keep_platform_order_without_cjk_preference",
    "rendering::font::tests::base_candidates_put_latin_first_for_english_and_cjk_first_otherwise",
    "rendering::font::tests::linux_candidate_order_puts_fixed_latin_ahead_without_cjk_preference",
    "rendering::font::tests::latin_face_is_returned_for_fallback_without_han_glyphs",
    "rendering::font::tests::choose_best_prefers_a_face_that_covers_every_required_glyph",
    "rendering::font::tests::choose_best_keeps_the_face_missing_the_fewest_glyphs",
    "rendering::font::tests::fallback_faces_cover_everyday_cjk_when_a_font_is_installed",
    "rendering::font::tests::fallback_skips_the_primary_and_faces_that_contribute_nothing",
    "rendering::font::tests::fontconfig_finds_a_font_in_a_configured_nonstandard_directory",
)
# Some font tests are compiled only on a subset of platforms (``cfg(...)`` in
# ``font.rs``), so their absence from a transcript is expected rather than lost
# coverage. Every other configured font test must appear on every platform.
FONT_TEST_PLATFORMS = {
    "rendering::font::tests::base_candidates_list_platform_cjk_faces": frozenset(
        {"macos", "windows"}
    ),
    "rendering::font::tests::macos_candidates_are_real_files_or_explicitly_skipped": (
        frozenset({"macos"})
    ),
    # `#[cfg(any(target_os = "macos", target_os = "windows"))]`.
    "rendering::font::tests::base_candidates_keep_platform_order_without_cjk_preference": (
        frozenset({"macos", "windows"})
    ),
    # `#[cfg(all(unix, not(target_os = "macos")))]`; this checker's non-macOS
    # Unix platform maps to the "linux" name.
    "rendering::font::tests::base_candidates_put_latin_first_for_english_and_cjk_first_otherwise": (
        frozenset({"linux"})
    ),
    "rendering::font::tests::linux_candidate_order_puts_fixed_latin_ahead_without_cjk_preference": (
        frozenset({"linux"})
    ),
    # The fontconfig test is gated by `#[cfg(unix)]`, so it compiles on macOS
    # and Linux but not on Windows.
    "rendering::font::tests::fontconfig_finds_a_font_in_a_configured_nonstandard_directory": (
        frozenset({"macos", "linux"})
    ),
}
FONT_TESTS_EVERY_PLATFORM = frozenset({"macos", "linux", "windows"})
FONT_SKIP_LINE = re.compile(r"skipping (?P<name>[A-Za-z0-9_:]+): (?P<reason>[^\r\n]*)")
TEST_PREFIX = re.compile(r"^\s*test (?P<name>[A-Za-z0-9_:]+) \.\.\.")


def current_font_platform() -> str:
    """Map ``sys.platform`` to the names used by ``FONT_TEST_PLATFORMS``."""

    if sys.platform == "darwin":
        return "macos"
    if sys.platform.startswith("win"):
        return "windows"
    return "linux"


def expected_font_tests(platform: str | None = None) -> tuple[str, ...]:
    """Return the font tests that must appear in a transcript on ``platform``."""

    platform = platform or current_font_platform()
    return tuple(
        name
        for name in FONT_TESTS
        if platform in FONT_TEST_PLATFORMS.get(name, FONT_TESTS_EVERY_PLATFORM)
    )


def libtest_named_results(output: str) -> dict[str, str]:
    """Extract libtest results from a captured or interleaved transcript.

    With ``--nocapture`` a test's stderr can appear between the ``test NAME
    ...`` prefix and the ``ok`` result token, so track a pending name as well
    as the ordinary same-line form.
    """

    results: dict[str, str] = {}
    pending: str | None = None
    for raw_line in output.splitlines():
        line = ANSI_ESCAPE.sub("", raw_line)
        match = TEST_LINE.match(line)
        if match is not None:
            name = match.group("name")
            status = match.group("suffix").strip()
            if status in RESULT_TOKENS:
                results[name] = status
                pending = None
            else:
                pending = name
            continue
        if pending is not None and line.strip() in RESULT_TOKENS:
            results[pending] = line.strip()
            pending = None
    return results


def read_log(path: str) -> str:
    if path == "-":
        return sys.stdin.read()
    return Path(path).read_text(encoding="utf-8", errors="replace")


def skipped_named_tests(
    output: str, candidates: tuple[str, ...] | set[str]
) -> tuple[set[str], int, int]:
    """Attribute skip markers to the candidate test whose transcript contains them.

    The CI step runs each test in its own ``cargo test --exact`` invocation and
    appends the transcript. Global marker counting conflates duplicate output
    from one test with skips in different tests. Split at each ``running N
    test(s)`` banner, then attribute a chunk's markers to the single candidate
    test named in that chunk. This tolerates stderr arriving before or after
    the libtest ``test NAME ...`` line. Transcripts without banners fall back
    to a line-oriented parser.

    Returns ``(skipped test names, total marker count, unattributed count)``.
    """

    candidates = set(candidates)
    total = output.count(SKIP_MARKER)
    skipped: set[str] = set()
    unattributed = 0
    chunks = RUNNING_LINE.split(output) if RUNNING_LINE.search(output) else []
    if chunks:
        for chunk in chunks:
            marker_count = chunk.count(SKIP_MARKER)
            if not marker_count:
                continue
            names = {
                match.group("name")
                for line in chunk.splitlines()
                if (match := TEST_LINE.match(ANSI_ESCAPE.sub("", line)))
                and match.group("name") in candidates
            }
            if len(names) == 1:
                skipped.update(names)
            else:
                unattributed += marker_count
        return skipped, total, unattributed

    current: str | None = None
    for raw_line in output.splitlines():
        line = ANSI_ESCAPE.sub("", raw_line)
        marker_count = raw_line.count(SKIP_MARKER)
        match = TEST_LINE.match(line)
        if match is not None:
            name = match.group("name")
            current = name if name in candidates else None
            continue
        if line.startswith("test result:") or RUNNING_LINE.match(line):
            current = None
        if marker_count:
            if current is None:
                unattributed += marker_count
            else:
                skipped.add(current)
    return skipped, total, unattributed


def _chunk_reports_skip(chunk: str) -> bool:
    """True when a transcript chunk contains an explicit skip statement."""

    cleaned = ANSI_ESCAPE.sub("", chunk)
    if SKIP_MARKER in cleaned:
        return True
    return any(
        SKIPPED_TEXT.search(line) for line in cleaned.splitlines()
    )


def skipped_required_tests(
    output: str, candidates: tuple[str, ...] | set[str]
) -> tuple[set[str], int]:
    """Attribute skip markers/``skipped:`` text to required test transcripts.

    Required pure-Node tests must actually execute their assertions. A test
    that returns early after printing a skip marker still makes libtest report
    ``ok``, so the result token alone cannot gate the step. Returns
    ``(skipped test names, unattributed skip chunks)``.
    """

    candidates = set(candidates)
    skipped: set[str] = set()
    unattributed = 0
    chunks = RUNNING_LINE.split(output) if RUNNING_LINE.search(output) else []
    if chunks:
        for chunk in chunks:
            if not _chunk_reports_skip(chunk):
                continue
            names = {
                match.group("name")
                for line in ANSI_ESCAPE.sub("", chunk).splitlines()
                if (match := TEST_LINE.match(line))
                and match.group("name") in candidates
            }
            if len(names) == 1:
                skipped.update(names)
            elif len(names) > 1:
                # Only an ambiguous chunk that names required tests is
                # unattributed; chunks naming no required test belong to the
                # informational real-tree/font transcripts.
                unattributed += 1
        return skipped, unattributed

    current: str | None = None
    for raw_line in output.splitlines():
        line = ANSI_ESCAPE.sub("", raw_line)
        match = TEST_LINE.match(line)
        if match is not None:
            name = match.group("name")
            current = name if name in candidates else None
            if current is not None and _chunk_reports_skip(line):
                skipped.add(current)
            continue
        if line.startswith("test result:") or RUNNING_LINE.match(line):
            current = None
            continue
        if current is not None and _chunk_reports_skip(line):
            skipped.add(current)
    return skipped, unattributed


def parse_font_skips(output: str) -> tuple[dict[str, list[str]], int]:
    """Return ``(skip reasons per configured test, unattributed)``.

    With ``--nocapture`` a skip marker can share the ``test NAME ...`` prefix
    line or arrive on its own line before the libtest result token. Skip
    markers are only meaningful alongside a libtest result; they never count a
    test as run on their own.
    """

    known = set(FONT_TESTS)
    short_names = {
        qualified.rsplit("::", 1)[-1]: qualified for qualified in FONT_TESTS
    }
    skips: dict[str, list[str]] = {}
    unattributed = 0
    pending: str | None = None
    for raw_line in output.splitlines():
        line = ANSI_ESCAPE.sub("", raw_line)
        prefix = TEST_PREFIX.match(line)
        if prefix is not None:
            pending = prefix.group("name")
        match = FONT_SKIP_LINE.search(line)
        if match is None:
            if line.strip() in RESULT_TOKENS:
                pending = None
            continue
        name = match.group("name")
        if name in known:
            owner = name
        elif name in short_names:
            owner = short_names[name]
        elif pending in known:
            owner = pending
        else:
            unattributed += 1
            continue
        skips.setdefault(owner, []).append(match.group("reason").strip())
    return skips, unattributed


def parse_font_results(output: str) -> tuple[dict[str, str], dict[str, list[str]], int]:
    """Return ``(libtest results for configured font tests, skips, unattributed)``.

    Only real libtest result tokens count. A ``#[ignore]``d test is recorded as
    ``ignored`` rather than ``ok`` so it can never be reported as coverage.
    """

    known = set(FONT_TESTS)
    results = {
        name: status
        for name, status in libtest_named_results(output).items()
        if name in known
    }
    skips, unattributed = parse_font_skips(output)
    return results, skips, unattributed


def _font_summary(
    summary_path: str | None, detail: str, extra: list[str] | None = None
) -> None:
    if not summary_path:
        return
    with open(summary_path, "a", encoding="utf-8") as summary:
        summary.write("### PDF font coverage\n\n")
        summary.write(f"- {detail}\n")
        for line in extra or ():
            summary.write(f"- {line}\n")


def font_report(
    output: str,
    stream=None,
    summary_path: str | None = None,
    fail_on_skip: bool = False,
    platform: str | None = None,
) -> int:
    """Report ``font.rs`` coverage without hiding failures or silent skips.

    Hard failures: a configured font test reports ``FAILED``, or the transcript
    contains no configured font test at all (a renamed filter or module must not
    look like a clean run). Skipped/ignored/missing tests are warnings by
    default and failures under ``fail_on_skip`` because only a runner that
    declares a CJK face may treat their absence as a regression.
    """

    if stream is None:
        stream = sys.stdout
    results, skips, unattributed = parse_font_results(output)
    expected = expected_font_tests(platform)
    ok_tests = [name for name in expected if results.get(name) == "ok"]
    failed = [name for name in expected if results.get(name) == "FAILED"]
    ignored = [name for name in expected if results.get(name) == "ignored"]
    missing = [name for name in expected if name not in results]
    marker_count = sum(len(reasons) for reasons in skips.values())

    if not results:
        # A filter matching nothing would otherwise look identical to a clean
        # run. This is always a broken gate, on every host.
        detail = (
            "the font transcript ran 0 configured font tests; the "
            "`rendering::font::` filter or test names changed"
        )
        print(
            "FONT_COVERAGE status=NO_TESTS tests_ran=0 skip_markers=0",
            file=stream,
        )
        print(f"::error title=PDF font coverage:: {detail}", file=stream)
        _font_summary(summary_path, detail)
        return 1

    if failed:
        detail = f"{len(failed)} font test(s) failed"
        print(
            "FONT_COVERAGE status=FAIL "
            f"tests_ran={len(ok_tests)} failed={len(failed)} "
            f"ignored={len(ignored)} missing={len(missing)} "
            f"skip_markers={marker_count}",
            file=stream,
        )
        for name in failed:
            print(f"     FAILED font test: {name}", file=stream)
        print(f"::error title=PDF font coverage:: {detail}", file=stream)
        _font_summary(
            summary_path,
            f"{detail}; the font coverage gate cannot pass on a failed test",
            [f"`{name}`: FAILED" for name in failed],
        )
        return 1

    if not ignored and not missing and marker_count == 0 and unattributed == 0:
        print(
            "FONT_COVERAGE status=OK "
            f"tests_ran={len(ok_tests)} skip_markers=0",
            file=stream,
        )
        return 0

    print(
        "FONT_COVERAGE status=SKIPPED "
        f"tests_ran={len(ok_tests)} skip_markers={marker_count} "
        f"skipped_tests={len(skips)} ignored={len(ignored)} "
        f"missing={len(missing)} unattributed={unattributed}",
        file=stream,
    )
    for name in FONT_TESTS:
        for reason in skips.get(name, ()):
            print(f"     {name}: {reason}", file=stream)
    for name in ignored:
        print(f"     ignored font test did not run: {name}", file=stream)
    for name in missing:
        print(f"     configured font test is missing: {name}", file=stream)
    if unattributed:
        print(
            f"     {unattributed} skipping marker(s) did not name a known font test",
            file=stream,
        )
    detail = (
        f"{marker_count} explicit font test skip(s) across {len(skips)} test(s), "
        f"{len(ignored)} ignored, {len(missing)} missing, "
        f"{unattributed} unattributed marker(s); these tests did not exercise "
        "real CJK font discovery on this host. A hard in-source candidate "
        "assertion remains the TODO; this warning makes the gap observable."
    )
    if fail_on_skip:
        detail += " Failing the gate because this runner declares a CJK face."
    print(f"::warning title=PDF font coverage:: {detail}", file=stream)
    _font_summary(
        summary_path,
        detail,
        [f"`{name}`: {reason}" for name in FONT_TESTS for reason in skips.get(name, ())]
        + [f"`{name}`: ignored" for name in ignored]
        + [f"`{name}`: missing from transcript" for name in missing],
    )
    return 1 if fail_on_skip else 0



def report(
    log_path: str,
    stream=None,
    summary_path: str | None = None,
    font_log_path: str | None = None,
    fail_on_font_skip: bool = False,
    font_platform: str | None = None,
) -> int:
    if stream is None:
        stream = sys.stdout
    output = read_log(log_path)
    font_output = read_log(font_log_path) if font_log_path else None
    results = libtest_named_results(output)
    required_missing = [
        name for name in REQUIRED_TESTS if results.get(name) != "ok"
    ]
    skipped_required, required_unattributed = skipped_required_tests(
        output, REQUIRED_TESTS
    )
    required_skipped = [
        name for name in REQUIRED_TESTS if name in skipped_required
    ]

    if required_missing or required_skipped or required_unattributed:
        print(
            "A11Y_TREE_COVERAGE status=FAIL "
            f"required={len(REQUIRED_TESTS)} "
            f"missing_or_failed={len(required_missing)} "
            f"skipped={len(required_skipped)}",
            file=stream,
        )
        for name in required_missing:
            print(
                f"     required pure-Node test did not pass: {name} "
                f"(result={results.get(name, 'missing')})",
                file=stream,
            )
        for name in required_skipped:
            print(
                f"     required pure-Node test reported a skip: {name} "
                "(a skip marker cannot satisfy the required gate)",
                file=stream,
            )
        if required_unattributed:
            print(
                "     required pure-Node transcript contains "
                f"{required_unattributed} unattributed skip chunk(s)",
                file=stream,
            )
        return 1

    skipped_real, skip_markers, unattributed = skipped_named_tests(
        output, REAL_TREE_TESTS
    )
    real_tree_missing = [
        name for name in REAL_TREE_TESTS if results.get(name) != "ok"
    ]
    exercised = sum(
        1
        for name in REAL_TREE_TESTS
        if results.get(name) == "ok" and name not in skipped_real
    )
    percent = round(100.0 * exercised / len(REAL_TREE_TESTS), 1)

    print(
        "A11Y_TREE_COVERAGE status=OK "
        f"required={len(REQUIRED_TESTS)} passed={len(REQUIRED_TESTS)} "
        f"real_tree_exercised={exercised} real_tree_percent={percent} "
        f"skipped_real_tree={len(skipped_real)} skip_markers={skip_markers}",
        file=stream,
    )
    for name in REQUIRED_TESTS:
        print(
            f"     {name}: ok; shared production accessibility property",
            file=stream,
        )
    for name in REAL_TREE_TESTS:
        if results.get(name) != "ok":
            note = f"informational; result={results.get(name, 'missing')}"
        elif name in skipped_real:
            note = "informational; real-tree adapter unavailable (explicit skip)"
        else:
            note = "informational; real-tree assertions executed"
        print(f"     {name}: {note}", file=stream)

    needs_warning = (
        exercised < len(REAL_TREE_TESTS)
        or skip_markers > len(REAL_TREE_TESTS)
        or unattributed > 0
    )
    if needs_warning:
        message = (
            f"AccessKit real-tree coverage is {exercised}/{len(REAL_TREE_TESTS)} "
            f"({percent}%): {len(skipped_real)} skipped, "
            f"{len(real_tree_missing)} missing/failed, "
            f"{skip_markers} skip markers ({unattributed} unattributed). "
            "This is an informational record, not a passing real-tree "
            "assertion; the required pure-Node property tests above are the "
            "blocking gate."
        )
        print(f"::warning title=AccessKit real-tree coverage:: {message}", file=stream)
        if summary_path:
            with open(summary_path, "a", encoding="utf-8") as summary:
                summary.write("### AccessKit real-tree coverage\n\n")
                summary.write(f"- {message}\n")
                summary.write(
                    "- The blocking gate is the required pure-Node production "
                    "property tests; a missing, renamed, ignored, or failing "
                    "one exits 1. Adapter-dependent real-tree skips are "
                    "informational, and a live tree remains a manual "
                    "screen-reader acceptance item.\n"
                )
    font_status = 0
    if font_output is not None:
        font_status = font_report(
            font_output,
            stream=stream,
            summary_path=summary_path,
            fail_on_skip=fail_on_font_skip,
            platform=font_platform,
        )
    return font_status


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "log",
        help="cargo test --nocapture transcript path, or - for stdin",
    )
    parser.add_argument(
        "--font-log",
        help=(
            "separate `cargo test --nocapture rendering::font::` transcript; "
            "explicit font skips are named in the output and step summary"
        ),
    )
    parser.add_argument(
        "--fail-on-font-skip",
        action="store_true",
        help=(
            "exit 1 when --font-log recorded an explicit skip, an #[ignore]d "
            "font test, or a configured font test missing from the transcript"
        ),
    )
    parser.add_argument(
        "--font-platform",
        choices=("auto", "macos", "linux", "windows"),
        default="auto",
        help=(
            "host platform whose configured font tests must appear in "
            "--font-log; auto uses sys.platform"
        ),
    )
    args = parser.parse_args(argv)
    return report(
        args.log,
        summary_path=os.environ.get("GITHUB_STEP_SUMMARY"),
        font_log_path=args.font_log,
        fail_on_font_skip=args.fail_on_font_skip,
        font_platform=None if args.font_platform == "auto" else args.font_platform,
    )


if __name__ == "__main__":
    raise SystemExit(main())
