from __future__ import annotations

import os
import re
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

from lib.checker import load_module
from lib.shell import shell_code_for_silent_failure as _shell_code
from lib.shell import starts_shell_comment as _starts_shell_comment

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github" / "workflows" / "native-build.yml"
WORKFLOWS = ROOT / ".github" / "workflows"
SCRIPT = ROOT / "scripts" / "check-full-integration.py"
ACTION_LINE = re.compile(
    r"^\s*(?:-\s*)?uses:\s*(?P<ref>\S+)(?:\s+#\s*(?P<version>\S+))?\s*$",
    re.MULTILINE,
)
REVIEWED_ACTIONS = {
    "actions/checkout": ("11bd71901bbe5b1630ceea73d27597364c9af683", "v4.2.2"),
    "actions/setup-python": ("a26af69be951a213d495a4c3e4e4022e16d87065", "v5.6.0"),
    "actions/upload-artifact": ("ea165f8d65b6e75b540449e92b4886f43607fa02", "v4.6.2"),
    "actions/download-artifact": ("d3f86a106a0bac45b974a628896c90dbdf5c8093", "v4.3.0"),
    "taiki-e/install-action": ("18101caa61cb89118e2ee749786f33c6d1f8a8cb", "v2.90.9"),
    "EmbarkStudios/cargo-deny-action": (
        "bb119f768ea239e765aeaef5769558d4f21213aa",
        "v2.1.5",
    ),
}


def load_qa_module():
    return load_module("inkling_qa_integration_static", SCRIPT)


def job_block(workflow: str, name: str) -> str:
    """Return one two-space-indented YAML job without requiring PyYAML."""
    start = re.search(rf"(?m)^  {re.escape(name)}:\s*$", workflow)
    if start is None:
        raise AssertionError(f"workflow job {name!r} was not found")
    end = re.search(r"(?m)^  [A-Za-z0-9_-]+:\s*$", workflow[start.end() :])
    stop = start.end() + end.start() if end is not None else len(workflow)
    return workflow[start.start() : stop]


def job_needs(block: str) -> set[str]:
    """Parse a job's dependency edge from either scalar, inline, or block form."""
    match = re.search(r"(?m)^    needs:\s*(.*)$", block)
    if match is None:
        return set()
    value = match.group(1).strip()
    if value.startswith("["):
        return {
            item.strip().strip("'\"")
            for item in value.strip("[]").split(",")
            if item.strip()
        }
    if value:
        return {value.strip("'\"")}
    tail = block[match.end() :]
    next_key = re.search(r"(?m)^    \S", tail)
    if next_key is not None:
        tail = tail[: next_key.start()]
    return {
        item.strip().strip("'\"")
        for item in re.findall(r"(?m)^      -\s*(\S+)\s*$", tail)
    }


def step_block(block: str, name: str) -> str:
    """Return one six-space-indented workflow step by its name."""
    start = re.search(rf"(?m)^      - name: {re.escape(name)}\s*$", block)
    if start is None:
        raise AssertionError(f"workflow step {name!r} was not found")
    end = re.search(r"(?m)^      - (?:name|uses):", block[start.end() :])
    stop = start.end() + end.start() if end is not None else len(block)
    return block[start.start() : stop]


RECORD_IDENTITY_STEP = "Record the release binary build identity"
RECORD_IDENTITY_COMMAND = (
    "python3 scripts/check-full-integration.py --record-build-identity"
)
BUILD_COMMAND = "cargo build --release --locked --bin inkling"
EXPORTS_ONLY_COMMAND = (
    "python3 scripts/check-full-integration.py --exports-only --no-build"
)
# Every (workflow, job, build step, exports step) path that produces export
# evidence from a prebuilt release binary. `--exports-only` is a strict CI
# gate: it fails when the binary has no build identity matching the checked-out
# commit and source manifest, so each of these paths must record that identity.
EXPORTS_FRESHNESS_SITES = (
    (
        "native-build.yml",
        "package",
        "Build the single release binary",
        "Verify full CLI export suite",
    ),
    (
        "native-release.yml",
        "package",
        "Test release and build the binary to distribute",
        "Exercise packaged export formats",
    ),
)


def step_run_commands(step: str) -> list[str]:
    """Return the shell lines a step actually executes.

    Only commands under a ``run:`` key are considered, and shell/YAML comments
    are stripped line by line. A commented-out command therefore cannot satisfy
    the build-identity or exports gate.
    """

    commands: list[str] = []
    for _, _, script in extract_run_scripts(step):
        for line in script.splitlines():
            code = _shell_code(line).strip()
            if code:
                commands.append(code)
    return commands


STEP_KEY_LINE = re.compile(r"^ {8}(?P<key>[A-Za-z0-9_-]+):(?P<rest>.*)$")


def _shell_command_code(line: str) -> str:
    """Strip shell comments while preserving quoted arguments.

    Unlike ``_shell_code`` (which removes quoted text for silent-failure
    scanning), this keeps the full command an operator would execute, so a
    required gate can be matched inside a quoted argument or grep pattern.
    """

    output: list[str] = []
    quote: str | None = None
    index = 0
    while index < len(line):
        char = line[index]
        if quote is not None:
            output.append(char)
            if char == "\\" and quote == '"' and index + 1 < len(line):
                output.append(line[index + 1])
                index += 2
                continue
            if char == quote:
                quote = None
            index += 1
            continue
        if char in {"'", '"'}:
            quote = char
            output.append(char)
            index += 1
            continue
        if char == "\\" and index + 1 < len(line):
            output.append(char)
            output.append(line[index + 1])
            index += 2
            continue
        if char == "#" and _starts_shell_comment(output):
            break
        output.append(char)
        index += 1
    return "".join(output)


def _arithmetic_end(text: str, start: int) -> int:
    """Return the offset just after the ``))`` closing arithmetic at ``start``.

    ``start`` is just after ``$((`` or ``((``. Shell arithmetic uses ``<<`` as
    a left shift, which must not be mistaken for a heredoc start.
    """

    depth = 2  # the two opening parentheses are already consumed
    index = start
    quote: str | None = None
    while index < len(text):
        character = text[index]
        if quote is not None:
            if character == "\\" and quote == '"':
                index += 2
                continue
            if character == quote:
                quote = None
            index += 1
            continue
        if character in {"'", '"'}:
            quote = character
            index += 1
            continue
        if character == "\\":
            index += 2
            continue
        if character == "(":
            depth += 1
        elif character == ")":
            depth -= 1
            if depth == 0:
                return index + 1
        index += 1
    return -1


def _heredoc_at(
    command: str, index: int
) -> tuple[str, bool, int] | None:
    """Return ``(delimiter, strips_tabs, end)`` for a heredoc at ``index``.

    ``<<<`` here-strings and a second/third ``<`` inside ``<<<`` are rejected;
    callers can advance past the full operator safely.
    """

    if command[index : index + 3] == "<<<":
        return None
    if index > 0 and command[index - 1] == "<":
        return None
    if command[index : index + 2] != "<<":
        return None
    cursor = index + 2
    strips_tabs = False
    if cursor < len(command) and command[cursor] == "-":
        strips_tabs = True
        cursor += 1
    while cursor < len(command) and command[cursor] in {" ", "\t"}:
        cursor += 1
    if cursor >= len(command):
        return None
    if command[cursor] in {"'", '"'}:
        delimiter_quote = command[cursor]
        closing = command.find(delimiter_quote, cursor + 1)
        if closing < 0:
            return None
        return command[cursor + 1 : closing], strips_tabs, closing + 1
    match = re.match(r"[A-Za-z0-9_]+", command[cursor:])
    if match is None:
        return None
    return match.group(0), strips_tabs, cursor + match.end()


def _heredoc_start(command: str) -> tuple[str, bool] | None:
    """Return ``(delimiter, strips_tabs)`` when ``command`` opens a heredoc.

    A here-string (``<<<``) is not a heredoc, and ``<<`` inside single or
    double quotes is literal text. The old regex search matched the second and
    third ``<`` of ``<<<`` (producing a phantom heredoc) and quoted ``<<``,
    which silently swallowed the following commands as data.
    """

    index = 0
    quote: str | None = None
    while index < len(command):
        character = command[index]
        if quote is not None:
            if character == "\\" and quote == '"':
                index += 2
                continue
            if character == quote:
                quote = None
            index += 1
            continue
        if character in {"'", '"'}:
            quote = character
            index += 1
            continue
        if character == "\\":
            index += 2
            continue
        if command.startswith("$((", index):
            end = _arithmetic_end(command, index + len("$(("))
            if end < 0:
                return None
            index = end
            continue
        if command.startswith("((", index):
            end = _arithmetic_end(command, index + len("(("))
            if end < 0:
                return None
            index = end
            continue
        if character == "<":
            heredoc = _heredoc_at(command, index)
            if heredoc is not None:
                delimiter, strips_tabs, _end = heredoc
                return delimiter, strips_tabs
        index += 1
    return None


def executed_commands(block: str) -> list[tuple[int, str]]:
    """Return ``(workflow line index, logical command)`` for executed lines.

    Only ``run:`` script bodies are inspected and shell comments are removed,
    so commenting out a required command cannot satisfy a gate. Trailing
    backslash continuations are joined into one logical command, and heredoc
    bodies are skipped because their contents are data, not commands.
    """

    commands: list[tuple[int, str]] = []
    for start, end, script in extract_run_scripts(block):
        block_scalar = end > start + 1
        pending = ""
        pending_line = start
        heredoc: tuple[str, bool] | None = None
        for offset, raw in enumerate(script.splitlines()):
            line_index = start + 1 + offset if block_scalar else start
            if heredoc is not None:
                delimiter, strips_tabs = heredoc
                candidate = raw.lstrip("\t") if strips_tabs else raw
                if candidate == delimiter:
                    heredoc = None
                continue
            code = _shell_command_code(raw).strip()
            if not code:
                continue
            if pending:
                pending = f"{pending} {code}"
            else:
                pending = code
                pending_line = line_index
            if pending.endswith("\\"):
                pending = pending[:-1].rstrip()
                continue
            if OPERATOR_CONTINUATION.search(pending):
                # A line ending in &&/||/| continues on the next physical
                # line; joining keeps `false &&` / `cargo ... ||` from being
                # treated as two independent commands.
                continue
            commands.append((pending_line, pending))
            heredoc = _heredoc_start(pending)
            pending = ""
            pending_line = start
        if pending:
            commands.append((pending_line, pending))
    return commands


def command_text(block: str) -> list[str]:
    return [command for _, command in executed_commands(block)]


def command_positions(block: str, fragment: str) -> list[int]:
    return [
        line
        for line, command in executed_commands(block)
        if fragment in command
    ]


ASSIGNMENT = re.compile(
    r"(?P<name>[A-Za-z_][A-Za-z0-9_]*)="
    r"(?:\"(?P<double>[^\"]*)\"|'(?P<single>[^']*)'|(?P<bare>[^\s]*))"
)
VARIABLE = re.compile(
    r"\$\{(?P<braced>[A-Za-z_][A-Za-z0-9_]*)\}|\$(?P<plain>[A-Za-z_][A-Za-z0-9_]*)"
)
COMMAND_SUBSTITUTION = re.compile(r"\$\(([^()]*)\)|`([^`]*)`", re.DOTALL)


def _shell_word_end(text: str) -> int:
    """Return the end offset of the first shell word in ``text``.

    Quotes and ``$(...)`` command substitutions are respected, so an
    assignment such as ``output="$([ cond ] && cargo test ...)"`` is one word
    even though it contains spaces and nested quotes. A naive
    ``[^"]*`` regex split at the first inner quote and produced a bogus
    "invoked" fragment that could vouch for an unreachable cargo command.
    """

    index = 0
    state = "code"
    substitution_depth = 0
    while index < len(text):
        character = text[index]
        if state == "single":
            if character == "'":
                state = "code"
            index += 1
            continue
        if state == "double":
            if character == "\\":
                index += 2
                continue
            if character == "(" and text[index - 1 : index] == "$":
                substitution_depth += 1
                index += 1
                continue
            if character == ")" and substitution_depth:
                substitution_depth -= 1
                index += 1
                continue
            if character == '"':
                state = "code"
            index += 1
            continue
        if character in {"'", '"'}:
            state = "double" if character == '"' else "single"
            index += 1
            continue
        if character == "\\":
            index += 2
            continue
        if character == "(" and text[index - 1 : index] == "$":
            substitution_depth += 1
            index += 1
            continue
        if character == ")" and substitution_depth:
            substitution_depth -= 1
            index += 1
            continue
        if character.isspace() and substitution_depth == 0:
            break
        index += 1
    return index


def _unquote_shell_word(raw: str) -> str:
    if len(raw) >= 2 and raw[0] == raw[-1] and raw[0] in {"'", '"'}:
        return raw[1:-1]
    return raw


def _command_assignments(command: str) -> tuple[dict[str, str], str]:
    """Split leading ``NAME=value`` prefixes from the executed command.

    Values are parsed as shell words (quotes and command substitutions are
    kept together) rather than with a quote-unaware regex; see
    ``_shell_word_end`` for the reachability bug this prevents.
    """

    values: dict[str, str] = {}
    rest = command.strip()
    while True:
        body = rest
        if body.startswith("export "):
            body = body[len("export ") :].lstrip()
        match = re.match(
            r"(?P<name>[A-Za-z_][A-Za-z0-9_]*)=", body
        )
        if match is None:
            break
        value_start = match.end()
        value_end = value_start + _shell_word_end(body[value_start:])
        values[match.group("name")] = _unquote_shell_word(
            body[value_start:value_end]
        )
        rest = body[value_end:].lstrip()
    return values, rest


def _expand_command(command: str, values: dict[str, str]) -> str:
    def replace(match: re.Match[str]) -> str:
        name = match.group("braced") or match.group("plain")
        return values.get(name, match.group(0))

    return VARIABLE.sub(replace, command)


def _matching_backtick(text: str, start: int) -> int:
    """Return the index of the backtick closing the one before ``start``."""

    index = start
    while index < len(text):
        character = text[index]
        if character == "\\":
            index += 2
            continue
        if character == "`":
            return index
        index += 1
    return -1


def _shell_keyword_at(text: str, index: int, keyword: str) -> bool:
    """True when ``keyword`` is a whole shell word at a command position."""

    if not text.startswith(keyword, index):
        return False
    before = text[index - 1] if index > 0 else " "
    after_index = index + len(keyword)
    after = text[after_index] if after_index < len(text) else " "
    if before.isalnum() or before == "_":
        return False
    if after.isalnum() or after == "_":
        return False
    preceding = text[:index].rstrip(" \t")
    # `)` starts a command after a case pattern (`a) case ...`); without it,
    # a nested case was invisible and its `esac` popped the outer case early.
    return not preceding or preceding[-1] in ";&|({\n)"


def _matching_paren(text: str, start: int) -> int:
    """Return the index of ``)`` matching an outer ``$(``.

    ``start`` is the offset just after ``$(``. Nested command substitutions,
    backticks, quoted text, ``case`` pattern terminators, and heredoc data are
    tracked so an inner ``)`` does not truncate the body. This matters because
    the truncated tail (for example ``; cargo audit || true``) would otherwise
    escape both the substitution scan and the main scan that blanks
    double-quoted text.
    """

    depth = 1
    index = start
    state = "code"
    case_stack: list[str] = []
    heredoc: tuple[str, bool] | None = None
    heredoc_body = False
    while index < len(text):
        if heredoc_body:
            line_end = text.find("\n", index)
            if line_end < 0:
                line = text[index:]
                index = len(text)
            else:
                line = text[index:line_end]
                index = line_end + 1
            assert heredoc is not None
            delimiter, strips_tabs = heredoc
            candidate = line.lstrip("\t") if strips_tabs else line
            if candidate == delimiter:
                heredoc_body = False
                heredoc = None
            continue
        character = text[index]
        following = text[index + 1] if index + 1 < len(text) else ""
        if state == "single":
            if character == "'":
                state = "code"
            index += 1
            continue
        if state == "double":
            if character == "\\":
                index += 2
                continue
            if character == '"':
                state = "code"
                index += 1
                continue
            if character == "`":
                closing = _matching_backtick(text, index + 1)
                if closing < 0:
                    return -1
                index = closing + 1
                continue
            if character == "$" and following == "(":
                closing = _matching_paren(text, index + 2)
                if closing < 0:
                    return -1
                index = closing + 1
                continue
            index += 1
            continue
        if character in {"'", '"'}:
            state = "double" if character == '"' else "single"
            index += 1
            continue
        if character == "\\":
            index += 2
            continue
        if heredoc is not None and character == "\n":
            # The heredoc body starts after this newline; scan it as data
            # until a line equal to the delimiter.
            heredoc_body = True
            index += 1
            continue
        if character == "<":
            heredoc_at = _heredoc_at(text, index)
            if heredoc_at is not None:
                delimiter, strips_tabs, end = heredoc_at
                heredoc = (delimiter, strips_tabs)
                index = end
                continue
        if text.startswith("$((", index):
            end = _arithmetic_end(text, index + len("$(("))
            if end < 0:
                return -1
            index = end
            continue
        if text.startswith("((", index):
            end = _arithmetic_end(text, index + len("(("))
            if end < 0:
                return -1
            index = end
            continue
        if _shell_keyword_at(text, index, "case"):
            case_stack.append("case")
            index += len("case")
            continue
        if _shell_keyword_at(text, index, "esac"):
            if case_stack:
                case_stack.pop()
            index += len("esac")
            continue
        if character == "`":
            closing = _matching_backtick(text, index + 1)
            if closing < 0:
                return -1
            index = closing + 1
            continue
        if character == "$" and following == "(":
            closing = _matching_paren(text, index + 2)
            if closing < 0:
                return -1
            index = closing + 1
            continue
        if character == "(":
            if not case_stack:
                depth += 1
            index += 1
            continue
        if character == ")":
            if not case_stack:
                depth -= 1
                if depth == 0:
                    return index
            index += 1
            continue
        index += 1
    return -1


def _command_substitutions_with_context(
    text: str,
) -> list[tuple[str, bool]]:
    """Return ``(body, inside_double_quotes)`` for executed substitutions.

    Both ``$(...)`` and backtick substitutions execute even inside double
    quotes; single-quoted forms are literal text and are skipped. The context
    flag lets the silent-failure scan inspect substitutions that ``_shell_code``
    had to blank while leaving an unquoted substitution in the main scan.
    """

    substitutions: list[tuple[str, bool]] = []
    index = 0
    state = "code"
    while index < len(text):
        character = text[index]
        following = text[index + 1] if index + 1 < len(text) else ""
        if state == "single":
            if character == "'":
                state = "code"
            index += 1
            continue
        if state == "double":
            if character == "\\":
                index += 2
                continue
            if character == '"':
                state = "code"
                index += 1
                continue
        elif character == "'":
            state = "single"
            index += 1
            continue
        elif character == '"':
            state = "double"
            index += 1
            continue
        if character == "$" and following == "(":
            closing = _matching_paren(text, index + 2)
            if closing < 0:
                break
            substitutions.append(
                (text[index + 2 : closing], state == "double")
            )
            index = closing + 1
            continue
        if character == "`":
            closing = _matching_backtick(text, index + 1)
            if closing < 0:
                break
            substitutions.append(
                (text[index + 1 : closing], state == "double")
            )
            index = closing + 1
            continue
        index += 1
    return substitutions


def _command_substitutions(text: str) -> list[str]:
    """Return executed ``$(...)``/backtick substitutions outside single quotes.

    Shell treats both forms as literal text inside single quotes, so an echoed
    ``echo '$(cargo test ...)'`` must not be reported as an executed command.
    Double-quoted substitutions still execute and stay visible.
    """

    return [
        body for body, _inside_double_quotes in _command_substitutions_with_context(text)
    ]


def _documentation_echo(candidate: str) -> bool:
    """True when ``candidate`` only prints a gate instead of running it."""

    stripped = candidate.strip()
    return bool(re.match(r"^(?:echo|printf)\b", stripped)) and not SHELL_SEPARATOR.search(
        stripped
    )


def _executed_candidates(command: str, values: dict[str, str]) -> list[str]:
    """Return the shell commands ``command`` actually executes.

    Command substitutions are inspected because ``output="$(cargo test ...)"``
    runs the substituted command even though the logical line starts with an
    assignment. A plain assignment whose value is only *printed* later is not an
    invocation. ``values`` is updated in place so simple ``NAME=value``
    indirection keeps working across logical lines.
    """

    assignments, invoked = _command_assignments(command)
    for name, value in assignments.items():
        # A command substitution is itself executed, but its captured *output*
        # must not be re-expanded later: ``if ! printf ... "$output"`` is not a
        # second cargo invocation merely because the capture printed one.
        if (
            COMMAND_SUBSTITUTION.search(value) is None
            and "$(" not in value
            and "`" not in value
        ):
            values[name] = value
    candidates = list(_command_substitutions(command))
    if invoked:
        candidates.append(invoked)
    return [_expand_command(candidate, values) for candidate in candidates]


def command_runs(block: str, fragment: str) -> bool:
    """True when a non-echo command actually invokes ``fragment``.

    A placeholder such as ``echo "cargo audit"`` is documentation, not a gate.
    Pipelines are kept because ``printf ... | grep`` is an executed check.
    Simple ``NAME=value`` indirection is resolved (including command
    substitutions such as ``output="$(cargo test ...)"``); a plain assignment
    is not itself an invocation, so documenting a gate in a variable and
    echoing it cannot satisfy the check.
    """

    values: dict[str, str] = {}
    for command in command_text(block):
        for candidate in _executed_candidates(command, values):
            if fragment in candidate and not _documentation_echo(candidate):
                return True
    return False


def _attribute_end(text: str, opening: int) -> int | None:
    """Return the index just past the ``]`` matching ``text[opening]``."""

    depth = 0
    index = opening
    while index < len(text):
        char = text[index]
        if char == '"':
            index += 1
            while index < len(text):
                if text[index] == "\\":
                    index += 2
                    continue
                if text[index] == '"':
                    index += 1
                    break
                index += 1
            continue
        if char == "[":
            depth += 1
        elif char == "]":
            depth -= 1
            if depth == 0:
                return index + 1
        index += 1
    return None


def _same_line_attributes(prefix: str) -> list[str]:
    """Return attributes written on the same line before an item.

    `#[cfg(any())] mod wrapper {` compiles the whole module out just like the
    multi-line form, so the gate parser must read attributes preceding the item
    on its own line instead of only walking previous lines.
    """

    attributes: list[str] = []
    rest = prefix.strip()
    while rest.startswith("#["):
        end = _attribute_end(rest, 1)
        if end is None:
            return []
        attributes.append(rest[:end])
        rest = rest[end:].strip()
    if re.fullmatch(r"pub(?:\([^)]*\))?", rest):
        rest = ""
    return attributes if not rest else []


def _line_comment_start(line: str) -> int:
    """Return the index of a shell/Rust ``//`` comment outside strings."""

    quote: str | None = None
    index = 0
    while index < len(line):
        char = line[index]
        if quote is not None:
            if char == "\\" and quote == '"':
                index += 2
                continue
            if char == quote:
                quote = None
            index += 1
            continue
        if char in {"'", '"'}:
            quote = char
            index += 1
            continue
        if char == "/" and index + 1 < len(line) and line[index + 1] == "/":
            return index
        index += 1
    return -1


def _strip_trailing_trivia(text: str) -> str:
    """Remove blank lines, line comments, and block comments from the tail."""

    while True:
        text = text.rstrip()
        if not text:
            return text
        if text.endswith("*/"):
            start = text.rfind("/*")
            if start >= 0:
                text = text[:start]
                continue
            return text
        line_start = text.rfind("\n") + 1
        line = text[line_start:]
        comment = _line_comment_start(line)
        if comment >= 0:
            text = text[:line_start] + line[:comment]
            continue
        return text


def _attribute_at_end(text: str) -> tuple[int, str] | None:
    """Return ``(start, attribute)`` when ``text`` ends with an attribute.

    The attribute may span several lines. Trailing line/block comments must be
    removed first so ``#[cfg(any())] // keep it out`` is still recognized.
    """

    stripped = text.rstrip()
    if not stripped.endswith("]"):
        return None
    for match in re.finditer(r"#\[", stripped):
        end = _attribute_end(stripped, match.start() + 1)
        if end == len(stripped):
            return match.start(), stripped[match.start() :]
    return None


def attributes_before(source: str, position: int) -> list[str]:
    """Return the attribute lines immediately preceding ``position``.

    Blank lines and comments are skipped, but any other code line stops the
    walk so an attribute attached to a neighbouring item cannot satisfy a gate.
    Attributes on the item's own line (for example
    ``#[cfg(any())] mod wrapper {``) are included as well. Attributes may span
    multiple lines and may carry a trailing ``//`` comment.
    """

    line_start = source.rfind("\n", 0, position) + 1
    same_line = _same_line_attributes(source[line_start:position])
    attributes: list[str] = []
    prefix = source[:line_start]
    while True:
        prefix = _strip_trailing_trivia(prefix)
        if not prefix:
            break
        parsed = _attribute_at_end(prefix)
        if parsed is None:
            break
        start, attribute = parsed
        attributes.append(attribute)
        prefix = prefix[:start]
    attributes.reverse()
    attributes.extend(same_line)
    return attributes


CFG_ATTRIBUTE = re.compile(r"^#\[\s*cfg\b")


def _compact_attribute(attribute: str) -> str:
    """Normalize whitespace so a multi-line attribute compares by tokens."""

    return re.sub(r"\s+", "", attribute)


def rust_item_attributes(
    source: str, pattern: re.Pattern[str]
) -> tuple[re.Match[str], list[str]] | None:
    """Return the item match and the attributes attached to it.

    Attributes are read line by line immediately before the item, allowing
    blank lines and comments between them. Reaching any other code line stops
    the walk, so an attribute attached to a neighbouring item cannot satisfy
    a gate.
    """

    match = pattern.search(source)
    if match is None:
        return None
    return match, attributes_before(source, match.start())


def matching_brace(source: str, opening: int) -> int | None:
    """Return the index of the ``}`` matching ``source[opening]``.

    Strings, character literals, and comments are skipped so braces in a
    fixture cannot widen a module's span.
    """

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
                    return index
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
        else:  # pragma: no cover - defensive
            return None
    return None


def rust_inline_modules(source: str) -> list[tuple[str, int, int, int]]:
    """Return ``(name, declaration_start, body_start, body_end)`` for each
    inline ``mod name { ... }`` block.

    Out-of-line declarations (``mod name;``) carry no enclosing body and are
    validated separately by ``rust_module_gate_problems``.
    """

    pattern = re.compile(
        r"(?m)^[ \t]*(?:#\[[^\n]*?\]\s*)*"
        r"(?:pub(?:\([^)]*\))?\s+)?(?P<mod>mod)\s+"
        r"([A-Za-z_][A-Za-z0-9_]*)\s*\{"
    )
    modules: list[tuple[str, int, int, int]] = []
    for match in pattern.finditer(source):
        body_start = match.end()
        body_end = matching_brace(source, body_start - 1)
        if body_end is None:
            continue
        modules.append(
            (match.group(2), match.start("mod"), body_start, body_end)
        )
    return modules


def enclosing_module_gate_problems(
    source: str,
    position: int,
    *,
    allowed_cfg: frozenset[str] = frozenset(),
) -> list[str]:
    """Reject cfg gates on modules that enclose ``position``.

    An item can carry the right ``#[test]``/``#[ignore]`` attributes and still
    be compiled out by an outer ``#[cfg(any())] mod wrapper { ... }``. Checking
    only the item's own attributes misses that bypass, so walk every enclosing
    inline module and reject a cfg other than an explicitly allowed one.
    """

    problems: list[str] = []
    allowed = {_compact_attribute(attribute) for attribute in allowed_cfg}
    for name, declaration_start, body_start, body_end in rust_inline_modules(source):
        if not body_start <= position < body_end:
            continue
        for attribute in attributes_before(source, declaration_start):
            if CFG_ATTRIBUTE.match(attribute) and _compact_attribute(attribute) not in allowed:
                problems.append(f"enclosing module {name} is gated by {attribute}")
    return problems



def required_ignored_test_problems(
    source: str, function: str, ignore_reason: str
) -> list[str]:
    """Validate a release-safe meta-test's discovery attributes.

    The test must be `#[test]` and carry exactly one matching `#[ignore]`, with
    no `#[cfg(...)]` attribute that could compile it out. Attribute order does
    not matter, but every attribute must stay adjacent to the function.
    """

    pattern = re.compile(
        rf"(?m)^[ \t]*(?:pub(?:\([^)]*\))?\s+)?fn\s+{re.escape(function)}\s*\("
    )
    parsed = rust_item_attributes(source, pattern)
    if parsed is None:
        return [f"required ignored test is missing: {function}"]
    match, attributes = parsed
    problems: list[str] = []
    if attributes.count("#[test]") != 1:
        problems.append(f"{function} must carry exactly one #[test] attribute")
    ignores = [attribute for attribute in attributes if attribute.startswith("#[ignore")]
    if len(ignores) != 1:
        problems.append(f"{function} must carry exactly one #[ignore] attribute")
    elif ignore_reason not in ignores[0]:
        problems.append(f"{function} #[ignore] reason is not {ignore_reason!r}")
    if any(CFG_ATTRIBUTE.match(attribute) for attribute in attributes):
        problems.append(f"{function} is gated by #[cfg(...)] and may not compile")
    # The legitimate test module carries `#[cfg(test)]`; any other cfg on an
    # enclosing module would compile the required test out.
    problems.extend(
        enclosing_module_gate_problems(
            source,
            match.start(),
            allowed_cfg=frozenset({"#[cfg(test)]"}),
        )
    )
    return problems


def rust_module_gate_problems(
    source: str,
    module: str,
    *,
    allowed_cfg: frozenset[str] = frozenset(),
) -> list[str]:
    """Reject module declarations gated by a cfg other than an allowed one."""

    pattern = re.compile(
        rf"(?m)^[ \t]*(?:#\[[^\n]*?\]\s*)*"
        rf"(?:pub(?:\([^)]*\))?\s+)?(?P<mod>mod)\s+{re.escape(module)}\b"
    )
    match = pattern.search(source)
    if match is None:
        return [f"required module is missing: {module}"]
    attributes = attributes_before(source, match.start("mod"))
    allowed = {_compact_attribute(attribute) for attribute in allowed_cfg}
    rejected = [
        attribute
        for attribute in attributes
        if CFG_ATTRIBUTE.match(attribute)
        and _compact_attribute(attribute) not in allowed
    ]
    problems = [
        f"module {module} is gated by {attribute}" for attribute in rejected
    ]
    problems.extend(
        enclosing_module_gate_problems(
            source,
            match.start("mod"),
            allowed_cfg=allowed_cfg,
        )
    )
    return problems



def step_field(step: str, key: str) -> str | None:
    """Return one scalar field at the step's key indentation.

    YAML comment lines do not match because the key must start immediately
    after the eight-space step-key indent. A trailing scalar comment is
    stripped, so ``if: runner.os == 'macOS'  # note`` still compares exactly.
    """

    for line in step.splitlines():
        match = STEP_KEY_LINE.match(line)
        if match is None or match.group("key") != key:
            continue
        value = match.group("rest").strip()
        if key != "run" and " #" in value:
            value = value.split(" #", 1)[0].rstrip()
        return value
    return None


def exports_freshness_problems(
    workflow: str, job: str, build_step: str, exports_step: str
) -> list[str]:
    """Check build -> record-build-identity -> exports-only ordering.

    The exports-only gate rejects a missing or mismatched build identity, so a
    workflow that skips the record step would fail on every push. Returning
    problems instead of asserting keeps the negative fixtures testable.
    """

    block = job_block(workflow, job)
    try:
        build = step_block(block, build_step)
    except AssertionError:
        return [f"build step is missing: {build_step}"]
    try:
        record = step_block(block, RECORD_IDENTITY_STEP)
    except AssertionError:
        return ["record-build-identity step is missing"]
    try:
        exports = step_block(block, exports_step)
    except AssertionError:
        return [f"exports step is missing: {exports_step}"]

    problems: list[str] = []
    if not any(BUILD_COMMAND in command for command in step_run_commands(build)):
        problems.append("build step does not run cargo build")
    if not any(
        RECORD_IDENTITY_COMMAND in command
        for command in step_run_commands(record)
    ):
        problems.append("record step does not run --record-build-identity")
    if step_field(record, "if") != "runner.os == 'macOS'":
        problems.append("record step is not limited to the macOS export job")
    if not any(
        EXPORTS_ONLY_COMMAND in command
        for command in step_run_commands(exports)
    ):
        problems.append("exports step does not run --exports-only --no-build")
    build_at = block.index(build)
    record_at = block.index(record)
    exports_at = block.index(exports)
    if not build_at < record_at < exports_at:
        problems.append(
            "expected build < record-build-identity < exports-only order"
        )
    return problems


def a11y_gate_propagation_problems(step: str) -> list[str]:
    """Static checks for the a11y step's failure-status propagation.

    The pure-Node required tests and the coverage checker must propagate a
    failure, while the adapter-dependent real-tree tests stay informational.
    Shell comments are stripped first so a commented-out ``|| status=$?`` or
    ``exit "$status"`` cannot keep the gate green.
    """

    code = "\n".join(_shell_command_code(line) for line in step.splitlines())
    problems: list[str] = []
    if "check-a11y-coverage.py" not in code:
        problems.append("coverage checker is missing")
    if not re.search(
        r"check-a11y-coverage\.py[^\n]*\|\|\s*status=\$\?", code
    ):
        problems.append("coverage checker exit status is not captured")
    if not re.search(r"cargo test[^\n]*\|\|\s*status=\$\?", code):
        problems.append("required pure-Node cargo test status is not captured")
    if not re.search(r"cargo test[^\n]*\|\|\s*true", code):
        problems.append("real-tree tests are not isolated as informational")
    if 'exit "$status"' not in code:
        problems.append("captured status is not returned with exit")
    for name in A11Y_REQUIRED_TESTS:
        if name not in code:
            problems.append(f"required pure-Node test is missing: {name}")
    for name in A11Y_REAL_TREE_TESTS:
        if name not in code:
            problems.append(f"informational real-tree test is missing: {name}")
    return problems


WATCHER_TEST = (
    "app::workspace_watch::tests::real_watcher_reports_create_write_and_delete"
)
PERF_TEST = "editor::blocks::tests::large_document_index_performance"
PERF_BUDGET_STEP = "Run serial release timing budgets"
# Every `#[test]` under `src/**/*.rs` that samples a `timing_budget`. The
# strict threshold is reachable only under `RUST_TEST_THREADS=1`; the workflows
# must run every name below in a dedicated serial release step. QA recursively
# re-derives this set from the Rust sources, so a new budget test fails until it
# is added here and to both workflow loops. Test names are qualified with the
# file's module path plus `::tests`, the layout every current source uses.
PERF_BUDGET_TESTS = (
    "editor::tests::deferred_inline_edit_keeps_a_following_enter_off_the_full_parser",
    "editor::tests::deferred_enter_on_list_and_folded_heading_paths_keeps_the_root",
    "editor::tests::clean_list_and_heading_enter_also_defer_the_full_parser",
    "editor::tests::native_inline_marker_typing_on_a_large_rich_document_does_not_reparse",
    "editor::tests::source_typing_outside_a_fold_does_not_rebuild_the_visible_map",
    "editor::tests::deferred_large_structural_marker_edit_keeps_the_root_cheap",
    "editor::tests::large_fenced_code_enter_defers_the_full_parser",
    "editor::tests::large_equal_line_multiline_replacement_defers_the_parser",
    "editor::tests::large_newline_deletion_and_multiline_paste_defer_the_parser",
    "editor::tests::select_all_keeps_the_precise_window_bounded_on_a_large_document",
    "editor::native_blocks::tests::scroll_refinement_does_not_rebuild_an_eighty_thousand_row_layout",
)
PERF_CEILING_EXPRESSION = (
    "Duration::from_secs(if mebibyte == 1 { 2 } else { 4 })"
)
_QA_INTEGRATION_MODULE = None


def _qa_integration():
    global _QA_INTEGRATION_MODULE
    if _QA_INTEGRATION_MODULE is None:
        _QA_INTEGRATION_MODULE = load_qa_module()
    return _QA_INTEGRATION_MODULE


def _rust_code_only(source: str) -> str:
    """Blank out Rust comments and string/char literals, keeping line breaks.

    The performance ceiling gate must read executable code only: a comment or
    an assertion message that merely spells a duration is not a ceiling.
    """

    output: list[str] = []
    index = 0
    state = "code"
    block_depth = 0
    while index < len(source):
        char = source[index]
        following = source[index + 1] if index + 1 < len(source) else ""
        if state == "code":
            if char == "/" and following == "/":
                state = "line-comment"
                output.append(" ")
                index += 2
                continue
            if char == "/" and following == "*":
                state = "block-comment"
                block_depth = 1
                output.append(" ")
                index += 2
                continue
            if char == '"':
                state = "string"
                output.append(" ")
                index += 1
                continue
            if char == "'":
                if following == "\\":
                    end = index + 2
                    while end < len(source) and source[end] not in "'\n":
                        end += 1
                    if end < len(source) and source[end] == "'":
                        output.append(" ")
                        index = end + 1
                        continue
                elif index + 2 < len(source) and source[index + 2] == "'":
                    output.append(" ")
                    index += 3
                    continue
                output.append(char)
                index += 1
                continue
            output.append(char)
            index += 1
        elif state == "line-comment":
            if char == "\n":
                state = "code"
                output.append(char)
            else:
                output.append(" ")
            index += 1
        elif state == "block-comment":
            if char == "/" and following == "*":
                block_depth += 1
                output.append("  ")
                index += 2
                continue
            if char == "*" and following == "/":
                block_depth -= 1
                output.append("  ")
                index += 2
                if block_depth == 0:
                    state = "code"
                continue
            output.append("\n" if char == "\n" else " ")
            index += 1
        else:  # string
            if char == "\\":
                output.append("  ")
                index += 2
                continue
            output.append("\n" if char == "\n" else " ")
            if char == '"':
                state = "code"
            index += 1
    return "".join(output)


def performance_ceiling_problems(source: str) -> list[str]:
    """Check the large-document smoke's own release ceiling expression."""

    body = _qa_integration().rust_function_body(
        source, "fn large_document_index_performance("
    )
    if body is None:
        return ["the large-document performance smoke is missing"]
    code = _rust_code_only(body)
    problems: list[str] = []
    if "Duration::from_secs(15)" in code:
        problems.append("the smoke still carries the Debug-era 15 s ceiling")
    if PERF_CEILING_EXPRESSION not in code:
        problems.append("the release ceiling expression is missing from the smoke")
    return problems


STEP_DISABLED_CONDITION = re.compile(
    r"(?m)^ {8}if:\s*(?P<condition>.+?)\s*$"
)
# The serial timing step in native-release is intentionally macOS-only. Any
# other `if:` can silently skip the step while every budget degrades to the
# parallel fallback, so only this reviewed condition is accepted.
SAFE_SERIAL_STEP_CONDITIONS = frozenset(
    {"runner.os == 'macOS'", 'runner.os == "macOS"'}
)


def serial_step_condition_problems(step: str) -> list[str]:
    """Reject any unreviewed ``if:`` condition on the serial timing step."""

    problems: list[str] = []
    for match in STEP_DISABLED_CONDITION.finditer(step):
        condition = re.sub(r"\s+", " ", match.group("condition").strip())
        if condition in SAFE_SERIAL_STEP_CONDITIONS:
            continue
        problems.append(
            f"serial timing step has a suspicious `if: {condition}` condition"
        )
    return problems
FOR_LOOP_START = re.compile(
    r"^for\s+(?P<variable>[A-Za-z_][A-Za-z0-9_]*)\s+in\s+(?P<items>.*?)\s*;\s*do$"
)
SERIAL_CARGO = "cargo test --release --locked --bin inkling"


def shell_for_loops(
    commands: list[str],
) -> list[tuple[str, list[str], list[str]]]:
    """Return ``(variable, items, body)`` for each ``for ... in ...; do`` loop.

    ``commands`` are logical lines with comments already removed, so a
    commented-out loop header or body cannot satisfy a gate.
    """

    loops: list[tuple[str, list[str], list[str]]] = []
    index = 0
    while index < len(commands):
        start = FOR_LOOP_START.match(commands[index].strip())
        if start is None:
            index += 1
            continue
        body: list[str] = []
        depth = 1
        cursor = index + 1
        while cursor < len(commands):
            line = commands[cursor].strip()
            if FOR_LOOP_START.match(line):
                depth += 1
            elif line == "done":
                depth -= 1
                if depth == 0:
                    break
            body.append(line)
            cursor += 1
        loops.append(
            (start.group("variable"), start.group("items").split(), body)
        )
        index = cursor + 1
    return loops


def _cargo_release_test(candidate: str) -> bool:
    """True when a shell command segment actually runs the release tests.

    Quoted text is kept inside one segment, so ``echo "cargo test ..."`` is
    rejected: the first word is ``echo``, not cargo. Splitting is quote-aware;
    a quote-unaware split would accept an echoed command that merely spells the
    release invocation.
    """

    for _operator, segment in _split_shell_segments(candidate):
        segment = SHELL_PREFIX.sub("", segment.strip()).strip()
        while True:
            assignment = ASSIGNMENT.match(segment)
            if assignment is None:
                break
            segment = segment[assignment.end() :].lstrip()
        if re.match(r"cargo\s+test\b", segment) and SERIAL_CARGO in segment:
            return True
    return False


def _split_shell_segments(command: str) -> list[tuple[str | None, str]]:
    """Split a shell line on ``&&``/``||``/``;``/``|``/background ``&``.

    Each result is ``(operator_before, segment)``; the first operator is
    ``None``. Single- and double-quoted separators stay inside the segment, as
    do redirection ampersands such as ``2>&1`` and ``&>file``.
    """

    segments: list[tuple[str | None, str]] = []
    buffer: list[str] = []
    operator: str | None = None
    state = "code"
    index = 0
    while index < len(command):
        character = command[index]
        if state == "single":
            buffer.append(character)
            if character == "'":
                state = "code"
            index += 1
            continue
        if state == "double":
            buffer.append(character)
            if character == "\\" and index + 1 < len(command):
                buffer.append(command[index + 1])
                index += 2
                continue
            if character == '"':
                state = "code"
            index += 1
            continue
        if character in {"'", '"'}:
            state = "double" if character == '"' else "single"
            buffer.append(character)
            index += 1
            continue
        pair = command[index : index + 2]
        if pair in {"&&", "||"}:
            segments.append((operator, "".join(buffer)))
            operator = pair
            buffer = []
            index += 2
            continue
        if character == "&" and not (
            (index > 0 and command[index - 1] in "<>")
            or (index + 1 < len(command) and command[index + 1] == ">")
        ):
            # A bare `&` backgrounds the preceding command list. Redirection
            # spellings (`2>&1`, `>&2`, `&>file`) are not separators and must
            # stay inside the segment so an invocation is still recognized.
            segments.append((operator, "".join(buffer)))
            operator = "&"
            buffer = []
            index += 1
            continue
        if character in {";", "|"}:
            segments.append((operator, "".join(buffer)))
            operator = character
            buffer = []
            index += 1
            continue
        buffer.append(character)
        index += 1
    segments.append((operator, "".join(buffer)))
    return segments


_PREFIX_KEYWORD = re.compile(r"^(?:then|do|else|elif|if|while|until)\s+")


def _shell_word_negations(segment: str) -> tuple[str, int]:
    """Return ``(command, negations)`` for a shell segment.

    Shell keywords and leading ``NAME=value`` assignments are removed while
    leading ``!`` operators are counted. ``! false`` is a constant success and
    ``! true`` a constant failure; keeping the negation count separate is what
    lets reachability reject ``! false || cargo test`` (the right-hand side
    never runs).
    """

    stripped = segment.strip()
    negations = 0
    while True:
        keyword = _PREFIX_KEYWORD.match(stripped)
        if keyword is not None:
            stripped = stripped[keyword.end() :].lstrip()
            continue
        if stripped.startswith("!") and (
            len(stripped) == 1 or stripped[1].isspace()
        ):
            negations += 1
            stripped = stripped[1:].lstrip()
            continue
        assignment = ASSIGNMENT.match(stripped)
        if assignment is not None:
            stripped = stripped[assignment.end() :].lstrip()
            continue
        break
    return stripped, negations


_COMMAND_WRAPPER = re.compile(r"^(?:command|builtin)\s+")
_WRAPPER_OPTION = re.compile(r"^(?:-p\s+|--\s+)")


def _strip_shell_command_wrapper(text: str) -> str:
    """Remove leading ``command``/``builtin`` wrappers and their options.

    ``command -p false`` and ``builtin false`` execute the same builtin as
    ``false``; reachability and trap scans must look through the wrapper.
    """

    stripped = text.strip()
    while True:
        match = _COMMAND_WRAPPER.match(stripped)
        if match is None:
            return stripped
        stripped = stripped[match.end() :].lstrip()
        while True:
            option = _WRAPPER_OPTION.match(stripped)
            if option is None:
                break
            stripped = stripped[option.end() :].lstrip()


def _statically_false(segment: str) -> bool:
    """True when a shell segment is a constant failure (``false``, ``! true``)."""

    stripped, negations = _shell_word_negations(segment)
    stripped = _strip_shell_constant_wrappers(stripped)
    constant_true = (
        re.fullmatch(r"(?:true|:|/bin/true|/usr/bin/true)", stripped)
        is not None
    )
    constant_false = (
        re.fullmatch(r"(?:false|/bin/false|/usr/bin/false)", stripped)
        is not None
    )
    if constant_false:
        return negations % 2 == 0
    if constant_true:
        return negations % 2 == 1
    return False


def _statically_true(segment: str) -> bool:
    """True when a shell segment is a constant success (``true``, ``! false``)."""

    stripped, negations = _shell_word_negations(segment)
    stripped = _strip_shell_constant_wrappers(stripped)
    constant_true = (
        re.fullmatch(r"(?:true|:|/bin/true|/usr/bin/true)", stripped)
        is not None
    )
    constant_false = (
        re.fullmatch(r"(?:false|/bin/false|/usr/bin/false)", stripped)
        is not None
    )
    if constant_true:
        return negations % 2 == 0
    if constant_false:
        return negations % 2 == 1
    return False


def _backgrounded_segments(
    segments: list[tuple[str | None, str]],
) -> set[int]:
    """Return indexes of segments backgrounded by a bare ``&``.

    ``cargo test ... &`` returns immediately and its exit status cannot gate a
    CI step, so it must never satisfy the serial timing loop. A background ``&``
    captures the whole current command list, including a pipeline that precedes
    it (``cargo test | tee log &``).
    """

    backgrounded: set[int] = set()
    list_start = 0
    for index, (operator, _segment) in enumerate(segments):
        if operator not in {";", "&"}:
            continue
        if operator == "&":
            backgrounded.update(range(list_start, index))
        list_start = index
    return backgrounded


def _reachable_segments(command: str) -> list[str]:
    """Return only the shell segments that can actually execute.

    ``false && cargo test ...`` and ``! false || cargo test ...`` never run the
    right-hand side, so a candidate found there must not satisfy an
    executed-command gate. A segment after an unconditional ``exit``/``return``
    on the same logical line is unreachable too, and a bare ``&`` backgrounds
    the command list so its status cannot gate the step.
    """

    segments = _split_shell_segments(command)
    backgrounded = _backgrounded_segments(segments)
    reachable: list[str] = []
    previous: str | None = None
    terminated = False
    for index, (operator, segment) in enumerate(segments):
        if terminated:
            break
        if operator is None:
            executes = True
        elif operator == "&&":
            executes = not _statically_false(previous or "") and not _is_shell_condition(
                previous or ""
            )
        elif operator == "||":
            executes = not _statically_true(previous or "")
        else:
            executes = True
        if index in backgrounded:
            executes = False
        if executes:
            reachable.append(segment)
            if _terminates_shell(segment):
                terminated = True
        previous = segment
    return reachable


def _reachable_segment_text(command: str) -> str:
    """Return only the shell segments that can actually execute."""

    return "\n".join(_reachable_segments(command))


def _reachable_invocation(candidate: str, reachable: str) -> bool:
    """True when the candidate's cargo segment sits in a reachable segment.

    The candidate is also checked for internal reachability: a command
    substitution such as ``output="$(false && cargo test ...)"`` is executed,
    but the cargo segment inside it is not. Exact segment membership (rather
    than substring containment) keeps a cargo invocation from vouching for an
    unreachable copy of itself elsewhere on the same line.
    """

    candidate_reachable = {
        segment.strip() for segment in _reachable_segments(candidate)
    }
    for _, segment in _split_shell_segments(candidate):
        text = segment.strip()
        if (
            text
            and _cargo_release_test(text)
            and text in candidate_reachable
            and text in reachable
        ):
            return True
    return False


_BLOCK_OPENER = re.compile(
    r"^(?:function\s+[A-Za-z_][A-Za-z0-9_]*|[A-Za-z_][A-Za-z0-9_]*\s*\(\s*\))\s*\{"
)
_BLOCK_IF = re.compile(r"(?:^|[;&|]\s*)if\b")
_BLOCK_LOOP = re.compile(r"(?:^|[;&|]\s*)(?:while|until|for|select)\b")
_BLOCK_CASE = re.compile(r"(?:^|[;&|]\s*)case\b")
_BLOCK_GROUP = re.compile(r"(?:^|[;&|]\s*)\{\s*(?:$|[;&|])")
_BLOCK_CLOSE_IF = re.compile(r"(?:^|[;&|]\s*)fi(?=\s|;|$|[|&])")
_BLOCK_CLOSE_LOOP = re.compile(r"(?:^|[;&|]\s*)done(?=\s|;|$|[|&])")
_BLOCK_CLOSE_CASE = re.compile(r"(?:^|[;&|]\s*)esac(?=\s|;|$|[|&])")
_BLOCK_CLOSE_GROUP = re.compile(r"(?:^|[;&|]\s*)\}(?=\s|;|$|[|&])")
_SHELL_CONDITION = re.compile(r"^(?:\[\[?|test)(?:\s|$)")
_TERMINATING_COMMAND = re.compile(r"^(?:exit|return)\b")


def _block_opener_kind(line: str) -> str | None:
    stripped = line.strip()
    if _BLOCK_OPENER.match(stripped):
        return "brace"
    if _BLOCK_IF.search(stripped):
        return "if"
    if _BLOCK_LOOP.search(stripped):
        return "loop"
    if _BLOCK_CASE.search(stripped):
        return "case"
    if _BLOCK_GROUP.search(stripped):
        return "brace"
    return None


def _is_shell_condition(segment: str) -> bool:
    """True for a ``[ ... ]``/``test ...`` guard segment.

    ``[ -n "$x" ] && cargo test ...`` only runs the test when the condition
    holds, so the invocation cannot by itself satisfy an executed-command gate.
    """

    stripped = SHELL_PREFIX.sub("", segment.strip()).strip()
    while True:
        assignment = ASSIGNMENT.match(stripped)
        if assignment is None:
            break
        stripped = stripped[assignment.end() :].lstrip()
    return bool(_SHELL_CONDITION.match(stripped))


def _unwrap_shell_braces(text: str) -> str:
    """Remove ``{ ...; }`` wrappers (which run in the current shell)."""

    stripped = text.strip()
    while True:
        changed = False
        if stripped.startswith("{") and stripped.endswith("}"):
            stripped = stripped[1:-1].strip()
            changed = True
        if stripped.endswith(";"):
            stripped = stripped[:-1].strip()
            changed = True
        if not changed:
            return stripped


def _trap_action_exits_success(action: str) -> bool:
    """True only when the trap's final top-level command is ``exit 0``.

    Bash preserves the shell's pre-trap exit status when an EXIT trap merely
    runs cleanup or a constant like ``true``, so ``trap 'rm -f f; true' EXIT``
    is not a silent success. An explicit ``exit 0`` masks the status;
    ``{ exit 0; }`` runs in the current shell and counts, while ``(exit 0)``
    is a subshell and does not.
    """

    text = _unwrap_shell_braces(action)
    commands: list[str] = []
    for _operator, segment in _split_shell_segments(text):
        command = _strip_shell_command_wrapper(
            _shell_word_negations(segment)[0]
        )
        if not command:
            continue
        commands.append(command)
    if not commands:
        return False
    return re.fullmatch(r"exit\s+0", commands[-1]) is not None


def _first_shell_argument(text: str) -> tuple[str | None, str]:
    """Return the first shell word and the remaining arguments.

    Adjacent quoted fragments are concatenated the way the shell does
    (``"bash -l"'-c'`` is one word), which matters for ``bash -c``/``eval``
    payload extraction.
    """

    text = text.lstrip()
    if not text:
        return None, ""
    buffer: list[str] = []
    index = 0
    while index < len(text):
        character = text[index]
        if character.isspace():
            break
        if character == "'":
            closing = text.find("'", index + 1)
            if closing < 0:
                buffer.append(text[index + 1 :])
                index = len(text)
                break
            buffer.append(text[index + 1 : closing])
            index = closing + 1
            continue
        if character == '"':
            index += 1
            while index < len(text) and text[index] != '"':
                if text[index] == "\\" and index + 1 < len(text):
                    buffer.append(text[index + 1])
                    index += 2
                    continue
                buffer.append(text[index])
                index += 1
            if index < len(text):
                index += 1
            continue
        if character == "\\" and index + 1 < len(text):
            buffer.append(text[index + 1])
            index += 2
            continue
        buffer.append(character)
        index += 1
    return "".join(buffer), text[index:]


_GROUP_OPENERS = re.compile(r"^(?:[{(]\s*)+")


def _strip_shell_group_openers(text: str) -> str:
    """Drop leading ``{``/``(`` group openers so their body is inspected.

    Both forms can contain a ``set +e`` or a ``trap`` whose effect is observed
    by the command's exit status; a subshell's own exit status is what the
    parent step decides on, so ignoring the opener would hide the bypass.
    """

    return _GROUP_OPENERS.sub("", text)


_TRAILING_REDIRECTION = re.compile(
    r"(?:\s*(?:\d*)(?:>>?|<<<?|<>|>&|<&)\s*\S*|\s*&>>?\s*\S*)+$"
)


def _strip_trailing_redirections(text: str) -> str:
    """Remove redirections such as ``>/dev/null`` and ``2>&1`` from a word."""

    stripped = text
    while True:
        updated = _TRAILING_REDIRECTION.sub("", stripped).rstrip()
        if updated == stripped:
            return stripped
        stripped = updated


def _strip_shell_constant_wrappers(text: str) -> str:
    """Normalize a constant-command segment before matching true/false.

    Strips group/subshell wrappers, ``env``/``command`` wrappers, and trailing
    redirections so ``(false)``, ``env false``, and ``false >/dev/null`` are all
    recognized as constant failures.
    """

    stripped = text.strip()
    for _attempt in range(8):
        previous = stripped
        stripped = _strip_shell_group_openers(stripped)
        stripped = stripped.rstrip()
        while stripped and stripped[-1] in ")}":
            stripped = stripped[:-1].rstrip()
        if stripped.endswith(";"):
            stripped = stripped[:-1].rstrip()
        stripped = _strip_shell_command_wrapper(stripped)
        stripped = _strip_env_wrapper(stripped)
        stripped = _strip_trailing_redirections(stripped).strip()
        if stripped == previous:
            return stripped
    return stripped


def _strip_env_wrapper(text: str) -> str:
    """Return the command after an ``env`` wrapper and its options.

    Handles ``env -i``, ``env -u NAME``, ``env --``, ``env -S 'cmd args'``,
    absolute ``env`` paths, and leading ``NAME=value`` assignments.
    """

    stripped = text.strip()
    word, rest = _first_shell_argument(stripped)
    if word not in {"env", "/usr/bin/env", "/bin/env"}:
        return stripped
    remaining = rest.lstrip()
    while True:
        word, remainder = _first_shell_argument(remaining)
        if word is None:
            return ""
        if word == "--":
            remaining = remainder.lstrip()
            continue
        if word.startswith("-") and word != "-":
            if word in {"-u", "-C"}:
                _argument, remainder = _first_shell_argument(
                    remainder.lstrip()
                )
                remaining = remainder.lstrip()
                continue
            if word == "-S":
                command, _rest = _first_shell_argument(remainder.lstrip())
                return command or ""
            remaining = remainder.lstrip()
            continue
        if re.match(r"^[A-Za-z_][A-Za-z0-9_]*=", word):
            remaining = remainder.lstrip()
            continue
        return remaining


def _resolve_shell_payload(
    payload: str | None, values: dict[str, str] | None
) -> str | None:
    """Resolve a simple ``$name``/``${name}`` eval argument from assignments."""

    if payload is None or not values:
        return payload
    match = re.fullmatch(
        r"\$\{?([A-Za-z_][A-Za-z0-9_]*)\}?", payload.strip()
    )
    if match is None:
        return payload
    return values.get(match.group(1), payload)


_SHELL_OPTIONS_WITH_ARGUMENT = frozenset(
    {"-o", "+o", "-O", "+O", "--rcfile", "--init-file"}
)


def _nested_shell_payload(
    command: str, values: dict[str, str] | None = None
) -> str | None:
    """Return the script passed to ``bash -c``/``sh -c``/``eval``, if any.

    An ``env`` wrapper is removed first, shell options may appear between the
    shell name and ``-c`` (``bash -l -c``, ``bash --noprofile -c``), options
    that take a separate argument (``-o pipefail``, ``-O extglob``,
    ``--rcfile file``) are skipped with their argument, and a simple variable
    payload such as ``eval "$script"`` is resolved from the assignments
    collected for the current script.
    """

    stripped = _strip_env_wrapper(command)
    word, rest = _first_shell_argument(stripped)
    if word is None:
        return None
    if word in {"bash", "sh", "zsh", "dash", "ksh"}:
        remaining = rest
        while True:
            argument, remainder = _first_shell_argument(remaining)
            if argument is None:
                return None
            if argument.startswith(("-", "+")) and argument != "-":
                if argument in _SHELL_OPTIONS_WITH_ARGUMENT:
                    _value, remainder = _first_shell_argument(remainder)
                    remaining = remainder
                    continue
                if not argument.startswith("--") and "c" in argument[1:]:
                    script, _rest = _first_shell_argument(remainder)
                    return _resolve_shell_payload(script, values)
                remaining = remainder
                continue
            return None
    if word == "eval":
        script, _rest = _first_shell_argument(rest)
        return _resolve_shell_payload(script, values)
    return None


def _trap_exit_success(
    command: str, depth: int = 0, values: dict[str, str] | None = None
) -> bool:
    """True when a command installs a ``trap`` that exits successfully on EXIT.

    ``trap 'exit 0' EXIT`` makes the step report success even when a later
    command (such as the serial timing invocation) fails, so both the silent
    failure scan and the timing reachability scan must reject it. The scanner
    looks through ``command``/``builtin`` wrappers and recursively inspects the
    script arguments of ``bash -c``/``sh -c``/``eval``. Cleanup traps that end
    in ``true``/a cleanup command preserve the real exit status and are not
    reported.
    """

    if depth > 8:
        return False
    for _operator, segment in _split_shell_segments(command):
        stripped = _strip_shell_group_openers(
            _shell_word_negations(segment)[0]
        )
        stripped = _strip_shell_group_openers(
            _strip_shell_command_wrapper(stripped)
        )
        match = re.match(r"trap\s+(?P<args>.*)$", stripped, re.DOTALL)
        if match is None:
            payload = _nested_shell_payload(stripped, values)
            if payload is not None and _trap_exit_success(
                payload, depth + 1, values
            ):
                return True
            continue
        args = match.group("args").strip()
        if args.startswith("--"):
            args = args[2:].lstrip()
        action, remaining = _first_shell_argument(args)
        if action is None:
            continue
        signals = {
            signal.strip("'\"").upper()
            for signal in remaining.split()
        }
        if not (signals & {"EXIT", "SIGEXIT", "0"}):
            continue
        if _trap_action_exits_success(action):
            return True
    return False


def _terminates_shell(command: str) -> bool:
    """True when any executed segment is an ``exit``/``return``.

    A conditional guard such as ``[ -n "$x" ] && exit 0`` still terminates
    when the guard passes, so it is treated as unreachable for a following
    invocation. This is deliberately conservative: rejecting a valid but
    contrived workflow is safer than accepting an early exit. A background
    ``exit 0 &`` does not terminate the parent shell and is ignored, and a
    ``trap ... EXIT`` that exits successfully is treated as terminating
    because it can mask every later failure.
    """

    segments = _split_shell_segments(command)
    backgrounded = _backgrounded_segments(segments)
    for index, (_operator, segment) in enumerate(segments):
        if index in backgrounded:
            continue
        stripped = _strip_shell_command_wrapper(
            _shell_word_negations(segment)[0]
        )
        if stripped.startswith("\\"):
            # `\exit 0` disables alias expansion but still runs the exit
            # builtin and terminates the shell.
            stripped = stripped[1:].lstrip()
        if _TERMINATING_COMMAND.match(stripped):
            return True
        if _trap_exit_success(stripped):
            return True
    return False


def _direct_shell_statements(commands: list[str]) -> list[tuple[str, bool]]:
    """Annotate each logical line with whether it is a direct loop-body statement.

    An invocation nested in a function body, ``if``, ``while``/``until``/``for``,
    ``case``/``esac``, or ``{ ...; }`` group is not a direct statement and
    cannot satisfy the serial timing gate even if it is syntactically spelled
    like one. Statements after an unconditional ``exit``/``return`` are
    unreachable because the loop body has already terminated.
    """

    annotated: list[tuple[str, bool]] = []
    stack: list[str] = []
    terminated = False
    for command in commands:
        line = command.strip()
        closers: list[str] = []
        if _BLOCK_CLOSE_IF.search(line):
            closers.append("if")
        if _BLOCK_CLOSE_LOOP.search(line):
            closers.append("loop")
        if _BLOCK_CLOSE_CASE.search(line):
            closers.append("case")
        if _BLOCK_CLOSE_GROUP.search(line):
            closers.append("brace")
        opener = _block_opener_kind(line)
        direct = not stack and opener is None and not closers and not terminated
        annotated.append((command, direct))
        for kind in closers:
            if kind in stack:
                while stack and stack.pop() != kind:
                    pass
        if opener is not None and not closers:
            stack.append(opener)
        elif not stack and _terminates_shell(command):
            # `fi; exit 0`, `esac; exit 0`, and `done; exit 0` close a block
            # and terminate the shell on the same physical line. Checking the
            # emptied stack (instead of `direct`) prevents the parser from
            # treating a following invocation as reachable.
            terminated = True
    return annotated


def _release_test_invocations(
    commands: list[str],
) -> list[tuple[str, str]]:
    """Return ``(candidate, logical command)`` for reachable release-test runs.

    Only direct loop-body statements count: a definition that is never called,
    a nested function body, and the right-hand side of ``false &&`` are all
    unreachable even when they spell a valid cargo command. ``echo``/``printf``
    placeholders are excluded, and command substitutions such as
    ``output="$(...)"`` are inspected because they really execute.
    """

    values: dict[str, str] = {}
    invocations: list[tuple[str, str]] = []
    for command, direct in _direct_shell_statements(commands):
        if not direct:
            continue
        reachable = _reachable_segment_text(command)
        for candidate in _executed_candidates(command, values):
            if _cargo_release_test(candidate) and _reachable_invocation(
                candidate, reachable
            ):
                invocations.append((candidate, command))
    return invocations


def _serial_env_prefix(text: str) -> bool:
    """True when a cargo test invocation carries ``RUST_TEST_THREADS=1``.

    The variable must be one of the leading environment assignments of the
    invocation itself, not merely a substring of an echoed or quoted argument.
    """

    for _operator, segment in _split_shell_segments(text):
        stripped = SHELL_PREFIX.sub("", segment.strip()).strip()
        if stripped.startswith("env "):
            stripped = stripped[len("env ") :].lstrip()
        values, invoked = _command_assignments(stripped)
        if re.match(r"cargo\s+test\b", invoked) and values.get(
            "RUST_TEST_THREADS"
        ) == "1":
            return True
    return False


def _is_serial_release_invocation(candidate: str, command: str) -> bool:
    """True when the invocation forces one test thread.

    ``RUST_TEST_THREADS=1`` is an environment assignment prefix on the logical
    line (or inside the command substitution); a bare substring in an echoed
    argument does not set the environment.
    """

    return (
        _serial_env_prefix(command)
        or _serial_env_prefix(candidate)
        or "--test-threads=1" in candidate
    )


def _uses_loop_variable_as_filter(candidate: str, variable: str) -> bool:
    """True when ``$variable`` is passed to libtest after cargo's ``--``."""

    match = re.search(r"\bcargo\s+test\b", candidate)
    if match is None:
        return False
    tail = candidate[match.end() :]
    separator = re.search(r"(?:^|\s)--(?:\s|$)", tail)
    if separator is None:
        return False
    arguments = tail[separator.end() :]
    return (
        re.search(
            rf"\$\{{?\s*{re.escape(variable)}\s*\}}?(?![A-Za-z0-9_])",
            arguments,
        )
        is not None
    )


def serial_timing_budget_problems(block: str) -> list[str]:
    """Require one serial release invocation for every strict timing-budget test.

    ``PERF_BUDGET_TESTS`` names every ``#[test]`` under ``src/`` that samples
    ``timing_budget``; the QA cross-check below re-derives that set from the
    Rust sources so the list cannot silently drift. The step must also remain
    enabled, and the cargo invocation, the serial environment, ``--exact``, and
    the loop variable used as the libtest filter must all live in the same
    ``for test_name in ...; do ... done`` body. An echoed or printed command
    does not execute the test and is rejected.
    """

    try:
        step = step_block(block, PERF_BUDGET_STEP)
    except AssertionError:
        return [f"serial timing step is missing: {PERF_BUDGET_STEP}"]
    problems: list[str] = []
    problems.extend(serial_step_condition_problems(step))
    commands = command_text(step)
    trap_values: dict[str, str] = {}
    for command in commands:
        assignments, _invoked = _command_assignments(command)
        for name, value in assignments.items():
            if "$(" not in value and "`" not in value:
                trap_values[name] = value
        if _trap_exit_success(command, values=trap_values):
            problems.append(
                "serial timing step installs a `trap ... EXIT` that exits "
                "successfully and can mask a failing timing invocation"
            )
    loops = shell_for_loops(commands)
    loop_names: set[str] = set()
    for variable, items, body in loops:
        loop_names.update(items)
        invocations = _release_test_invocations(body)
        if not invocations:
            problems.append(
                "serial timing loop does not actually run the release test binary"
            )
        for candidate, command in invocations:
            if not _is_serial_release_invocation(candidate, command):
                problems.append(
                    "a release timing invocation is not serial; timing_budget "
                    "stays at its parallel fallback"
                )
            if "--exact" not in candidate:
                problems.append("serial timing invocations must use --exact")
            if not _uses_loop_variable_as_filter(candidate, variable):
                problems.append(
                    f"serial timing invocation does not filter on ${variable}"
                )
    if not loops:
        # Keep the manifest diagnostics useful when the loop itself is absent;
        # the assertions below still reject the missing test names.
        invocations = _release_test_invocations(commands)
        if not invocations:
            problems.append(
                "serial timing step does not run the release test binary"
            )
        for candidate, command in invocations:
            if not _is_serial_release_invocation(candidate, command):
                problems.append(
                    "a release timing invocation is not serial; timing_budget "
                    "stays at its parallel fallback"
                )
            if "--exact" not in candidate:
                problems.append("serial timing invocations must use --exact")
    for name in PERF_BUDGET_TESTS:
        if name not in loop_names:
            problems.append(f"serial timing step does not run {name}")
    return problems


def timing_budget_test_names(source: str, module: str) -> tuple[set[str], list[int]]:
    """Return tests that sample ``timing_budget`` and any unowned call lines.

    Each call site is attributed to the innermost enclosing ``#[test] fn`` and
    prefixed with ``module`` (for example ``editor::tests``). ``source`` is a
    single Rust file; calls outside a ``#[test] fn`` are returned as line
    numbers so a budget sampled from a helper cannot bypass the serial step.
    ``pub``/``async``/``unsafe``/``const`` qualifiers are accepted because a
    qualified test still runs under the same name.
    """

    code = _rust_code_only(source)
    test_spans: list[tuple[int, int, str]] = []
    for match in re.finditer(
        r"#\[test\]\s*(?:#\[[^\]]*\]\s*)*"
        r"(?:pub(?:\s*\([^)]*\))?\s+)?"
        r"(?:(?:async|unsafe|const)\s+)*"
        r"fn\s+([A-Za-z0-9_]+)\s*\(",
        code,
    ):
        name = match.group(1)
        opening = code.find("{", match.end())
        if opening < 0:
            continue
        depth = 0
        closing = opening
        for closing in range(opening, len(code)):
            if code[closing] == "{":
                depth += 1
            elif code[closing] == "}":
                depth -= 1
                if depth == 0:
                    break
        test_spans.append((match.start(), closing, name))

    names: set[str] = set()
    unowned: list[int] = []
    for match in re.finditer(r"\btiming_budget\s*\(", code):
        line_start = code.rfind("\n", 0, match.start()) + 1
        if re.search(r"\bfn\s+$", code[line_start : match.start()]):
            continue  # the helper definition itself
        enclosing = [
            span for span in test_spans if span[0] < match.start() < span[1]
        ]
        if not enclosing:
            unowned.append(code.count("\n", 0, match.start()) + 1)
            continue
        innermost = max(enclosing, key=lambda span: span[0])
        names.add(f"{module}::{innermost[2]}")
    return names, unowned


def timing_budget_coverage_problems(source: str, module: str) -> list[str]:
    """Return manifest drift for one Rust file's ``timing_budget`` call sites."""

    names, unowned = timing_budget_test_names(source, module)
    problems = [
        f"timing_budget call on line {line} is outside a #[test] fn"
        for line in unowned
    ]
    for name in sorted(names - set(PERF_BUDGET_TESTS)):
        problems.append(
            f"timing-budget test is missing from PERF_BUDGET_TESTS: {name}"
        )
    return problems


def timing_budget_manifest_scan(source_root: Path) -> tuple[set[str], list[str]]:
    """Recursively scan every ``.rs`` file under ``source_root`` for budgets.

    Returns the discovered fully-qualified test names and any drift problems.
    The recursive walk is the point: a budget test added under any module path
    must be found, not only the two files that currently sample it.
    """

    discovered: set[str] = set()
    problems: list[str] = []
    for path in sorted(source_root.rglob("*.rs")):
        relative = path.relative_to(source_root)
        module = rust_test_module(relative)
        source = path.read_text(encoding="utf-8")
        problems.extend(
            f"{relative}: {problem}"
            for problem in timing_budget_coverage_problems(source, module)
        )
        names, _ = timing_budget_test_names(source, module)
        discovered |= names
    return discovered, problems


def _rust_comment_free(source: str) -> str:
    """Blank Rust comments while preserving string literals and line breaks.

    Unlike ``_rust_code_only`` this keeps the contents of ``"..."`` literals,
    because the timing-budget guard must read the exact environment-variable
    names. Comments are still removed so a commented-out condition cannot
    satisfy the assertion, and positions stay aligned with the source.
    """

    output: list[str] = []
    index = 0
    state = "code"
    block_depth = 0
    while index < len(source):
        character = source[index]
        following = source[index + 1] if index + 1 < len(source) else ""
        if state == "code":
            if character == "/" and following == "/":
                state = "line-comment"
                output.append("  ")
                index += 2
                continue
            if character == "/" and following == "*":
                state = "block-comment"
                block_depth = 1
                output.append("  ")
                index += 2
                continue
            if character == '"':
                state = "string"
                output.append(character)
                index += 1
                continue
            output.append(character)
            index += 1
        elif state == "line-comment":
            output.append("\n" if character == "\n" else " ")
            if character == "\n":
                state = "code"
            index += 1
        elif state == "block-comment":
            if character == "/" and following == "*":
                block_depth += 1
                output.append("  ")
                index += 2
                continue
            if character == "*" and following == "/":
                block_depth -= 1
                output.append("  ")
                index += 2
                if block_depth == 0:
                    state = "code"
                continue
            output.append("\n" if character == "\n" else " ")
            index += 1
        else:  # string literal
            output.append(character)
            index += 1
            if character == "\\" and index < len(source):
                output.append(source[index])
                index += 1
            elif character == '"':
                state = "code"
    return "".join(output)


def _rust_function_body(source: str, name: str) -> str | None:
    """Return the body of ``fn name(...)`` using comment-free brace matching.

    ``_rust_comment_free`` blanks comments but preserves length exactly (unlike
    ``_rust_code_only``, which collapses char literals and would shift every
    following offset). Guarding comments keeps a commented-out definition from
    matching; the helper bodies checked here contain no braces inside literals.
    """

    shape = _rust_comment_free(source)
    match = re.search(rf"\bfn\s+{re.escape(name)}\s*\(", shape)
    if match is None:
        return None
    opening = shape.find("{", match.end())
    if opening < 0:
        return None
    depth = 0
    for closing in range(opening, len(shape)):
        if shape[closing] == "{":
            depth += 1
        elif shape[closing] == "}":
            depth -= 1
            if depth == 0:
                return shape[opening + 1 : closing]
    return None


def _rust_let_initializer(body: str, name: str) -> str | None:
    """Return the initializer expression of ``let [mut] name = ...;``."""

    match = re.search(
        rf"\blet\s+(?:mut\s+)?{re.escape(name)}\s*=\s*", body
    )
    if match is None:
        return None
    start = match.end()
    depth = 0
    index = start
    in_string = False
    while index < len(body):
        character = body[index]
        if in_string:
            if character == "\\":
                index += 2
                continue
            if character == '"':
                in_string = False
            index += 1
            continue
        if character == '"':
            in_string = True
        elif character in "([{":
            depth += 1
        elif character in ")]}":
            depth -= 1
        elif character == ";" and depth == 0:
            return body[start:index]
        index += 1
    return None


_SERIAL_BUDGET_CONDITION = re.compile(
    r'std::env::var\("RUST_TEST_THREADS"\)'
    r"\.is_ok_and\(\|(?P<value>[A-Za-z_][A-Za-z0-9_]*)\|"
    r'(?P=value)\.trim\(\)=="1"\)'
    r"\|\|std::env::args\(\)\.any\(\|(?P<arg>[A-Za-z_][A-Za-z0-9_]*)\|"
    r'(?P=arg)=="--test-threads=1"\)'
)


def timing_budget_strict_problems(source: str) -> list[str]:
    """Guard the Rust helper that decides when a timing budget is strict.

    A wrong condition makes CI stay green while every strict budget silently
    degrades to the wide parallel fallback. The check is structural (parsed
    function body and ``let`` initializers, comments removed) rather than a
    whole-file substring, so a commented-out condition cannot satisfy it.
    """

    body = _rust_function_body(source, "timing_budget")
    if body is None:
        return ["the timing_budget helper is missing"]
    problems: list[str] = []

    compact = lambda text: re.sub(r"\s+", "", text)
    serial = _rust_let_initializer(body, "serial")
    if serial is None:
        problems.append("timing_budget has no `let serial = ...` binding")
    elif _SERIAL_BUDGET_CONDITION.fullmatch(compact(serial)) is None:
        problems.append(
            "timing_budget `serial` must require "
            'RUST_TEST_THREADS == "1" or --test-threads=1'
        )

    strict = _rust_let_initializer(body, "strict")
    if strict is None:
        problems.append("timing_budget has no `let strict = ...` binding")
    elif compact(strict) != "!cfg!(debug_assertions)&&serial":
        problems.append(
            "timing_budget `strict` must be "
            "`!cfg!(debug_assertions) && serial`"
        )

    millis = _rust_let_initializer(body, "millis")
    millis_match = None
    if millis is not None:
        millis_match = re.fullmatch(
            r"ifstrict\{strict_ms\}else\{(?P<fallback>.+)\}",
            compact(millis),
        )
    if millis_match is None:
        problems.append(
            "timing_budget must select `if strict { strict_ms } else { ... }`"
        )
    else:
        fallback = millis_match.group("fallback")
        if (
            re.fullmatch(
                r"\(?strict_ms\.saturating_mul\(4\)\)?\.max\(200\)",
                fallback,
            )
            is None
        ):
            problems.append(
                "the non-strict fallback must be exactly "
                "(strict_ms.saturating_mul(4)).max(200); extra scaling would "
                "silently widen the budget"
            )

    if re.search(
        r"\b(?:std::time::)?Duration::from_millis\(millis\)", body
    ) is None:
        problems.append("timing_budget must return Duration::from_millis(millis)")
    return problems


def rust_test_module(relative: Path) -> str:
    """Qualify tests in a ``src/`` file by its module path plus ``::tests``.

    Crate roots (``main.rs``/``lib.rs``) put unit tests at the crate root, so
    their prefix is just ``tests``. A test declared outside the file's child
    ``tests`` module would still be reported as drift instead of passing
    silently, which is the failure mode this manifest scan exists to catch.
    """

    parts = list(relative.with_suffix("").parts)
    if parts and parts[-1] == "mod":
        parts.pop()
    if parts in (["main"], ["lib"]):
        return "tests"
    return "::".join((*parts, "tests"))


A11Y_STEP = "Record a11y production-property and real-tree coverage"
STEP_NAME_LINE = re.compile(r"^(?P<indent>\s*)-\s*name:\s*(?P<name>.*?)\s*$")
STEP_HEADER_LINE = re.compile(r"^ {6}- (?:name|uses|run|shell|with|env|if|timeout-minutes):")
# Every step that may contain a deliberate `|| true`. Only the a11y record
# step is allowed, and only for its informational real-tree test loop; the
# checker's required loop and `exit "$status"` must still propagate failures.
SILENT_FAILURE_POLICY = {
    "native-build.yml": {A11Y_STEP: 1},
    "native-release.yml": {A11Y_STEP: 1},
    "security.yml": {},
}

# Workflows may use either YAML extension. Both must be scanned; a workflow
# silently renamed to `.yaml` would otherwise bypass every gate below.
WORKFLOW_SUFFIXES = frozenset({".yml", ".yaml"})

RUN_KEY = re.compile(r"^(?P<indent>[ ]*)(?:-\s+)?run:\s*(?P<rest>.*)$")
BLOCK_SCALARS = frozenset({"|", "|-", "|+", ">", ">-", ">+"})
CONTINUE_ON_ERROR = re.compile(r"^[ ]*(?:-\s+)?continue-on-error\s*:")
ALLOW_WARNINGS = re.compile(r"--allow-warnings\b")
# `|| RHS` is a silent success when the executed right-hand side is constant
# success. Accept the literal spellings plus the group/subshell/``command``
# wrappers that are equivalent: `|| { true; }`, `|| (true)`, `|| command true`,
# and `|| /bin/true` all report success no matter what the left side did.
_SILENT_TRUE_COMMAND = r"(?:/bin/true|/usr/bin/true|true)"
_SILENT_ENV = r"(?:/usr/bin/env|/bin/env|env)"
_SILENT_ENV_OPTIONS = r"(?:(?:-i|-u\s+\S+|--)\s+)*"
_SILENT_TRUE_ATOM = (
    rf"(?:{_SILENT_TRUE_COMMAND}"
    rf"|command\s+(?:(?:-p|--)\s+)*{_SILENT_TRUE_COMMAND}"
    rf"|builtin\s+{_SILENT_TRUE_COMMAND}"
    rf"|{_SILENT_ENV}\s+{_SILENT_ENV_OPTIONS}{_SILENT_TRUE_COMMAND})"
)
_SILENT_REDIRECT = (
    r"(?:\s*(?:\d*)(?:>>?|<<<?|<>|>&|<&)\s*\S*|\s*&>>?\s*\S*)?"
)
_SILENT_TRUE_FORM = (
    rf"(?:{_SILENT_TRUE_ATOM}"
    rf"|\(\s*{_SILENT_TRUE_ATOM}\s*\)"
    rf"|\{{\s*{_SILENT_TRUE_ATOM}\s*;?\s*\}})"
    + _SILENT_REDIRECT
)
SILENT_TRUE = re.compile(
    r"\|\|\s*" + _SILENT_TRUE_FORM + r"(?=\s|;|\||&|\)|\}|$)"
)
_SILENT_COLON_FORM = (
    r"(?::|\(\s*:\s*\)|\{\s*:\s*;?\s*\})" + _SILENT_REDIRECT
)
COLON_COMMAND = re.compile(
    r"\|\|\s*" + _SILENT_COLON_FORM + r"(?=\s|;|\||&|\)|\}|$)"
)
_SILENT_EXIT_FORM = (
    r"(?:exit\s+0|command\s+(?:(?:-p|--)\s+)*exit\s+0"
    r"|\(\s*(?:exit\s+0|command\s+exit\s+0)\s*\)"
    r"|\{\s*(?:exit\s+0|command\s+exit\s+0)\s*;?\s*\})"
    + _SILENT_REDIRECT
)
EXIT_ZERO = re.compile(
    r"\|\|\s*" + _SILENT_EXIT_FORM + r"(?=\s|;|\||&|\)|\}|$)"
)
SHELL_SEPARATOR = re.compile(r"&&|\|\||;|(?<!\|)\|(?!\|)")
# Here-documents: `<<EOF`, `<<'EOF'`, `<<"EOF"`, and the tab-stripping `<<-`.
# Here-strings (`<<<`) do not match because the delimiter must start with a
# word character or a quote.
HEREDOC = re.compile(
    r"<<(?P<strip>-?)\s*(?:'(?P<single>[^']+)'|\"(?P<double>[^\"]+)\"|(?P<plain>[A-Za-z0-9_]+))"
)
SHELL_PREFIX = re.compile(r"^(?:(?:then|do|else|elif|if|while|until|!)\s+)*")
SET_COMMAND = re.compile(r"^set\s+(?P<args>.*)$")
SET_DISABLED_OPTIONS = frozenset({"errexit", "pipefail"})


def workflow_files(directory: Path = WORKFLOWS) -> list[Path]:
    """Return every workflow file, scanning both `.yml` and `.yaml`."""

    return sorted(
        path
        for path in (*directory.glob("*.yml"), *directory.glob("*.yaml"))
        if path.is_file()
    )


def workflow_names(directory: Path = WORKFLOWS) -> set[str]:
    """List workflow names independently of the collector, for cross-checks."""

    return {
        path.name
        for path in directory.iterdir()
        if path.is_file() and path.suffix in WORKFLOW_SUFFIXES
    }


def action_pin_problems(workflow: str) -> list[str]:
    """Reject remote actions that are not pinned to a reviewed commit SHA."""

    problems: list[str] = []
    matches = list(ACTION_LINE.finditer(workflow))
    if not matches:
        problems.append("workflow has no uses: entries")
    for match in matches:
        ref = match.group("ref")
        if ref.startswith("./"):
            continue
        if re.fullmatch(
            r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_./-]+)?@[0-9a-f]{40}",
            ref,
        ) is None:
            problems.append(
                f"remote action is not pinned to a full commit SHA: {ref}"
            )
            continue
        version = match.group("version")
        if version is None:
            problems.append(
                f"remote action is not pinned to a reviewed release: {ref}"
            )
        elif re.fullmatch(r"v\d+(?:\.\d+){0,2}", version) is None:
            problems.append(
                f"remote action release comment is not a version: {ref} #{version}"
            )
    return problems


def _dedent_block(lines: list[str]) -> str:
    indents = [len(line) - len(line.lstrip(" ")) for line in lines if line.strip()]
    if not indents:
        return ""
    strip = min(indents)
    return "\n".join(line[strip:] if line.strip() else "" for line in lines)


def extract_run_scripts(workflow: str) -> list[tuple[int, int, str]]:
    """Return ``(start, end, script)`` for every ``run:`` key.

    A small line-based parser is enough for these workflows and avoids a
    PyYAML dependency, but it still separates shell scripts from YAML keys and
    comments instead of regex-scanning the whole document. ``end`` is
    exclusive. Both literal/folded block scalars and inline commands are
    supported.
    """

    lines = workflow.splitlines()
    blocks: list[tuple[int, int, str]] = []
    index = 0
    while index < len(lines):
        match = RUN_KEY.match(lines[index])
        if match is None:
            index += 1
            continue
        rest = match.group("rest").strip()
        indicator = rest.split("#", 1)[0].strip() if rest[:1] in {"|", ">"} else rest
        if indicator in BLOCK_SCALARS:
            base_indent = len(match.group("indent"))
            body: list[str] = []
            cursor = index + 1
            while cursor < len(lines):
                raw = lines[cursor]
                if not raw.strip():
                    body.append("")
                    cursor += 1
                    continue
                if len(raw) - len(raw.lstrip(" ")) <= base_indent:
                    break
                body.append(raw)
                cursor += 1
            blocks.append((index, cursor, _dedent_block(body)))
            index = cursor
        else:
            blocks.append((index, index + 1, rest))
            index += 1
    return blocks


def _step_spans(workflow: str) -> list[tuple[str, int, int]]:
    """Return ``(name, start, end)`` for each named workflow step."""

    lines = workflow.splitlines()
    spans: list[tuple[str, int, int]] = []
    current: tuple[str, int] | None = None
    for index, line in enumerate(lines):
        match = STEP_NAME_LINE.match(line)
        if match is not None and len(match.group("indent")) == 6:
            if current is not None:
                spans.append((current[0], current[1], index))
            current = (match.group("name").strip("'\""), index)
            continue
        if current is not None and (
            re.match(r"^ {0,4}\S", line) or STEP_HEADER_LINE.match(line)
        ):
            spans.append((current[0], current[1], index))
            current = None
    if current is not None:
        spans.append((current[0], current[1], len(lines)))
    return spans


def _step_for_line(line_index: int, spans: list[tuple[str, int, int]]) -> str | None:
    for name, start, end in spans:
        if start <= line_index < end:
            return name
    return None


def step_start(block: str, name: str) -> int:
    """Return a named step's first workflow line from parsed step spans."""
    for step_name, start, _ in _step_spans(block):
        if step_name == name:
            return start
    raise AssertionError(f"workflow step {name!r} was not found")


def step_gate_order_problems(
    block: str, *, resolve_step: str, gates: tuple[str, ...]
) -> list[str]:
    """Require every gate command to execute before the resolve step.

    ``command_positions`` and ``step_start`` both return workflow line indexes,
    so the comparison uses one coordinate system. Mixing a character offset
    with a line number made the old assertion pass for any ordering.
    """

    try:
        resolve_at = step_start(block, resolve_step)
    except AssertionError:
        return [f"resolve step is missing: {resolve_step}"]
    problems: list[str] = []
    for fragment in gates:
        positions = command_positions(block, fragment)
        if not positions:
            problems.append(f"gate is not executed: {fragment}")
        elif positions[0] >= resolve_at:
            problems.append(f"gate must run before {resolve_step}: {fragment}")
    return problems


def _quoted_substitution_forms(
    raw_code: str,
) -> tuple[list[str], bool, bool]:
    """Find silent-failure forms hidden inside double-quoted substitutions.

    ``_shell_code`` blanks the contents of double-quoted strings so that an
    echoed literal such as ``echo "cargo audit || true"`` is not reported. A
    ``$(...)`` inside those quotes still executes, so its body must be scanned
    separately. Returns ``(|| true hits, || :, || exit 0)``; nested quoted
    substitutions are followed with the same rules.
    """

    true_hits: list[str] = []
    colon = False
    exit_zero = False
    for body, inside_double_quotes in _command_substitutions_with_context(
        raw_code
    ):
        if not inside_double_quotes:
            # Unquoted substitutions are still visible in ``_shell_code``.
            continue
        code = _shell_code(body)
        true_hits.extend(SILENT_TRUE.findall(code))
        colon = colon or COLON_COMMAND.search(code) is not None
        exit_zero = exit_zero or EXIT_ZERO.search(code) is not None
        nested_hits, nested_colon, nested_exit = _quoted_substitution_forms(body)
        true_hits.extend(nested_hits)
        colon = colon or nested_colon
        exit_zero = exit_zero or nested_exit
    return true_hits, colon, exit_zero


OPERATOR_CONTINUATION = re.compile(r"(?:&&|\|\||(?<![\\|])\|)$")


def _logical_script_lines(script: str) -> list[str]:
    """Join continued shell commands into one logical line per command.

    Both a trailing backslash and a trailing ``&&``/``||``/``|`` continue the
    command onto the next physical line; without the latter, ``cargo audit ||``
    followed by ``true`` on the next line would hide a silent failure. Here-
    document bodies are data, not commands, so they are passed through
    unchanged and never joined, and comments are stripped before looking for
    the continuation operator.
    """

    lines: list[str] = []
    pending = ""
    heredoc: tuple[str, bool] | None = None
    for raw in script.splitlines():
        if heredoc is not None:
            lines.append(raw)
            delimiter, strips_tabs = heredoc
            candidate = raw.lstrip("\t") if strips_tabs else raw
            if candidate == delimiter:
                heredoc = None
            continue
        if pending:
            raw = pending + raw
            pending = ""
        code = _shell_command_code(raw)
        heredoc = _heredoc_start(code)
        if heredoc is not None:
            lines.append(raw)
            continue
        trimmed_code = code.rstrip()
        trailing_backslashes = len(trimmed_code) - len(trimmed_code.rstrip("\\"))
        if trailing_backslashes % 2 == 1 and raw.endswith("\\"):
            pending = raw[:-1]
            continue
        if OPERATOR_CONTINUATION.search(trimmed_code):
            # Keep the comment-stripped text, not ``raw``: a trailing
            # ``|| # note`` would otherwise hide the right-hand side when the
            # joined line is later scanned.
            pending = code.rstrip() + " "
            continue
        lines.append(raw)
    if pending:
        lines.append(pending)
    return lines


def _set_disable_labels(code: str) -> set[str]:
    """Return the errexit/pipefail forms a shell line switches off."""

    labels: set[str] = set()
    for segment in SHELL_SEPARATOR.split(code):
        segment = _strip_shell_group_openers(
            SHELL_PREFIX.sub("", segment.strip())
        )
        match = SET_COMMAND.match(segment)
        if match is None:
            continue
        tokens = match.group("args").split()
        position = 0
        while position < len(tokens):
            token = tokens[position]
            if token == "+o" and position + 1 < len(tokens):
                option = tokens[position + 1]
                if option in SET_DISABLED_OPTIONS:
                    labels.add(f"set +o {option}")
                position += 2
                continue
            if token.startswith("+") and not token.startswith("+o"):
                flags = token[1:]
                if "e" in flags:
                    labels.add("set +e")
                if (
                    "o" in flags
                    and position + 1 < len(tokens)
                    and tokens[position + 1] in SET_DISABLED_OPTIONS
                ):
                    labels.add(f"set +o {tokens[position + 1]}")
            position += 1
    return labels


def silent_failure_problems(
    workflow: str, allowed: dict[str, int]
) -> list[str]:
    """Reject silent failures outside explicitly whitelisted informational steps.

    Only ``run:`` scripts are inspected, so a comment or an ``echo`` argument
    that merely spells a silent-failure form is not a false positive. YAML keys
    such as ``continue-on-error`` are read from the document outside those
    scripts. ``allowed`` maps a step name to the exact number of permitted
    ``|| true`` occurrences; an unregistered workflow or step defaults to zero,
    so a new workflow is denied by default. All other silent-failure forms are
    rejected unconditionally.
    """

    lines = workflow.splitlines()
    scripts = extract_run_scripts(workflow)
    script_lines = {
        index
        for start, end, _ in scripts
        for index in range(start, end)
    }

    problems: list[str] = []
    for index, line in enumerate(lines):
        if index in script_lines:
            continue
        if CONTINUE_ON_ERROR.match(line):
            problems.append("workflow uses continue-on-error")

    spans = _step_spans(workflow)
    unconditional: set[str] = set()
    seen: dict[str, int] = {}
    for start, _end, script in scripts:
        step = _step_for_line(start, spans)
        heredoc: tuple[str, bool] | None = None
        values: dict[str, str] = {}
        for raw_line in _logical_script_lines(script):
            if heredoc is not None:
                delimiter, strips_tabs = heredoc
                candidate = raw_line.lstrip("\t") if strips_tabs else raw_line
                if candidate == delimiter:
                    heredoc = None
                continue
            code = _shell_code(raw_line)
            raw_code = _shell_command_code(raw_line)
            heredoc = _heredoc_start(raw_code)
            assignments, _invoked = _command_assignments(raw_code)
            for name, value in assignments.items():
                if "$(" not in value and "`" not in value:
                    values[name] = value
            if ALLOW_WARNINGS.search(code):
                unconditional.add("--allow-warnings")
            unconditional.update(_set_disable_labels(code))
            if COLON_COMMAND.search(code):
                unconditional.add("|| :")
            if EXIT_ZERO.search(code):
                unconditional.add("|| exit 0")
            if _trap_exit_success(raw_code, values=values):
                unconditional.add("trap ... EXIT that exits successfully")
            (
                quoted_true,
                quoted_colon,
                quoted_exit_zero,
            ) = _quoted_substitution_forms(raw_code)
            if quoted_colon:
                unconditional.add("|| :")
            if quoted_exit_zero:
                unconditional.add("|| exit 0")
            hits = SILENT_TRUE.findall(code) + quoted_true
            if not hits:
                continue
            if step is None:
                problems.append(
                    f"|| true outside any named step: {raw_line.strip()}"
                )
                continue
            seen[step] = seen.get(step, 0) + len(hits)

    problems.extend(f"workflow uses {label}" for label in sorted(unconditional))
    for step, count in seen.items():
        expected = allowed.get(step)
        if expected is None:
            problems.append(f"|| true in unapproved step: {step}")
        elif count != expected:
            problems.append(
                f"|| true appears {count} times in {step}; expected {expected}"
            )
    return problems


WINDOWS_DEBUG_TEST_STEP = "Run a Windows Debug headless UI subset"
WINDOWS_DEBUG_TESTS = (
    "app::tests::status_bar_pixels_follow_document_and_focus_mode",
    "app::tests::menu_bar_opens_closes_and_dismisses_on_outside_click",
    "app::tests::menu_bar_width_changes_relocate_or_close_by_stable_id",
    "app::tests::menu_bar_top_level_keyboard_focus_claims_active_descendant",
    "app::tests::tab_a11y_semantics_cover_role_selection_and_labels_without_an_adapter",
    "editor_offscreen::editor_click_blink::source_blank_click_focuses_and_seats_the_end",
    "editor_offscreen::editor_click_blink::native_rich_blank_click_focuses_and_seats_the_end",
    "editor_offscreen::editor_scrollbar::source_scrollbar_track_is_passive_and_preserves_selection",
    "editor_offscreen::editor_scrollbar::native_rich_scrollbar_track_is_passive_and_preserves_selection",
    "editor_offscreen::editor_scrollbar::text_outside_the_hot_zone_still_positions_the_caret",
)
A11Y_REQUIRED_TESTS = (
    "app::status_bar::tests::status_bar_root_role_and_summary_are_shared_with_the_render",
    "app::status_bar::tests::status_values_expose_live_numbers_to_assistive_technology",
    "app::tests::menu_bar_active_descendant_helper_walks_a_synthetic_tree",
    "app::tests::menu_bar_top_level_keyboard_focus_claims_active_descendant",
)
A11Y_REAL_TREE_TESTS = (
    "app::tests::status_bar_exposes_a_status_role_and_label_when_an_a11y_tree_is_available",
    "app::tests::status_bar_is_not_a_tab_stop_and_fits_a_narrow_window",
    "app::tests::menu_bar_a11y_active_descendant_is_a_menu_bar_descendant",
)


class NativeBuildWorkflowTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.workflow = WORKFLOW.read_text(encoding="utf-8")

    def test_locked_three_platform_release_graph_is_preserved(self) -> None:
        package = job_block(self.workflow, "package")
        for required in (
            "name: package-${{ matrix.name }}",
            "name: macos-arm64",
            "os: macos-15",
            "platform: macos",
            "name: linux-x86_64",
            "os: ubuntu-22.04",
            "platform: linux",
            "name: windows-x64",
            "os: windows-2022",
            "platform: windows",
            "Linux Xvfb window smoke",
            "actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02 # v4.6.2",
            "Optional macOS desktop smoke",
            "Optional Windows desktop smoke",
        ):
            with self.subTest(required=required):
                self.assertIn(required, package)

        commands = command_text(package)
        for required_command in (
            "cargo test --release --locked",
            "python3 scripts/check-full-integration.py --exports-only --no-build",
            "scripts/bundle-macos.sh --skip-build",
            "scripts/bundle-linux.sh --skip-build",
            "scripts/bundle-windows.ps1 -SkipBuild",
            "scripts/check-ci-package.py",
            "--archive ${{ matrix.archive }}",
            '--source-revision "${INKLING_SOURCE_REVISION}"',
            "--evidence-dir target/evidence",
            "--smoke-only",
        ):
            with self.subTest(required_command=required_command):
                self.assertTrue(
                    any(required_command in command for command in commands),
                    f"executed run scripts do not contain {required_command!r}: {commands}",
                )

        self.assertEqual(
            command_text(package).count("cargo test --release --locked"), 1
        )
        # Locate the build by parsing the step and its executed commands. A
        # commented-out `cargo build` must not satisfy the gate, and ordering
        # must come from the parsed step bodies rather than name substrings.
        build = step_block(package, "Build the single release binary")
        exports = step_block(package, "Verify full CLI export suite")
        package_macos = step_block(package, "Package macOS arm64 app")
        verify = step_block(
            package, "Verify archive, native metadata, and headless CLI exports"
        )
        xvfb = step_block(package, "Linux Xvfb window smoke")
        upload = step_block(package, "Upload verified CI package")
        macos_smoke = step_block(package, "Optional macOS desktop smoke")
        windows_smoke = step_block(package, "Optional Windows desktop smoke")
        smoke_evidence = step_block(
            package, "Upload optional desktop smoke evidence"
        )
        self.assertIn(BUILD_COMMAND, step_run_commands(build))
        self.assertEqual(
            [command for command in step_run_commands(build) if BUILD_COMMAND in command],
            [BUILD_COMMAND],
        )
        positions = [
            package.index(step)
            for step in (
                build,
                exports,
                package_macos,
                verify,
                xvfb,
                upload,
                macos_smoke,
                windows_smoke,
                smoke_evidence,
            )
        ]
        self.assertEqual(positions, sorted(positions), "workflow step order changed")

    def test_all_packages_record_the_same_checkout_and_upload_evidence(self) -> None:
        package = job_block(self.workflow, "package")
        self.assertIn(
            "uses: actions/setup-python@a26af69be951a213d495a4c3e4e4022e16d87065 # v5.6.0",
            package,
        )
        self.assertIn("python-version: '3.12'", package)
        self.assertIn("INKLING_SOURCE_REVISION: ${{ github.sha }}", self.workflow)
        self.assertIn(
            "INKLING_BUILD_ID: ${{ github.run_id }}-${{ github.run_attempt }}",
            self.workflow,
        )
        self.assertTrue(
            any('--source-revision "${INKLING_SOURCE_REVISION}"' in command for command in command_text(package))
        )
        self.assertTrue(
            any("--evidence-dir target/evidence" in command for command in command_text(package))
        )
        self.assertIn("INKLING_PYTHON: ${{ matrix.python }}", package)
        upload = package[package.index("Upload verified CI package") :]
        self.assertIn("target/evidence/*", upload)
        self.assertIn(
            "name: inkling-${{ matrix.name }}-${{ github.run_attempt }}", upload
        )
        # v4 artifacts are immutable by name; a retried attempt must not collide
        # with the previous upload.
        self.assertIn(
            "name: inkling-${{ matrix.name }}-desktop-evidence-${{ github.run_attempt }}",
            package,
        )
        self.assertNotIn("continue-on-error", package)

    def test_macos_qa_pins_python_and_real_39_subprocess(self) -> None:
        offscreen = job_block(self.workflow, "debug-offscreen")
        self.assertIn(
            "uses: actions/setup-python@a26af69be951a213d495a4c3e4e4022e16d87065 # v5.6.0",
            offscreen,
        )
        self.assertIn("python-version: '3.12'", offscreen)
        self.assertIn("INKLING_PYTHON39: /usr/bin/python3", offscreen)

    def test_windows_packager_requires_powershell_7(self) -> None:
        powershell = (ROOT / "scripts" / "bundle-windows.ps1").read_text(encoding="utf-8")
        checker = (ROOT / "scripts" / "check-ci-package.py").read_text(encoding="utf-8")
        self.assertIn("#Requires -Version 7.0", powershell)
        self.assertIn("pwsh -NoProfile -File scripts/bundle-windows.ps1", powershell)
        self.assertNotIn("powershell -NoProfile -File scripts/bundle-windows.ps1", powershell)
        self.assertIn('"pwsh",', checker)
        self.assertNotIn('"powershell.exe",', checker)

    def test_macos_export_suite_reuses_the_single_release_binary(self) -> None:
        package = job_block(self.workflow, "package")
        step = step_block(package, "Verify full CLI export suite")
        self.assertTrue(
            any("--exports-only --no-build" in command for command in command_text(step))
        )
        self.assertEqual(step_field(step, "if"), "runner.os == 'macOS'")
        commands = command_text(step)
        self.assertFalse(any("cargo build" in command for command in commands))
        self.assertFalse(any("cargo test" in command for command in commands))

    def test_linux_package_installs_pdf_extraction_tools(self) -> None:
        package = job_block(self.workflow, "package")
        self.assertTrue(
            any("poppler-utils" in command for command in command_text(package))
        )
        install_positions = command_positions(package, "poppler-utils")
        test_positions = command_positions(package, "cargo test --release --locked")
        self.assertTrue(install_positions, "poppler install command is missing")
        self.assertTrue(test_positions, "release test command is missing")
        self.assertLess(install_positions[0], test_positions[0])

    def test_format_and_scoped_clippy_are_a_real_linux_gate(self) -> None:
        package = job_block(self.workflow, "package")
        self.assertIn("if: runner.os == 'Linux'", package)
        commands = command_text(package)
        fmt_positions = command_positions(package, "cargo fmt --all --check")
        clippy_commands = [
            command for command in commands if command.startswith("cargo clippy")
        ]
        test_positions = command_positions(package, "cargo test --release --locked")
        self.assertTrue(fmt_positions, "cargo fmt gate is not executed")
        self.assertEqual(len(clippy_commands), 1, "cargo clippy gate must run once")
        self.assertTrue(test_positions, "release test command is missing")
        clippy_position = next(
            line
            for line, command in executed_commands(package)
            if command.startswith("cargo clippy")
        )
        self.assertLess(fmt_positions[0], clippy_position)
        self.assertLess(clippy_position, test_positions[0])
        self.assertEqual(
            clippy_commands[0].split(),
            [
                "cargo",
                "clippy",
                "--locked",
                "--all-targets",
                "--all-features",
                "--",
                "-D",
                "warnings",
                "-D",
                "clippy::correctness",
                "-D",
                "clippy::suspicious",
                "-D",
                "clippy::style",
                "-D",
                "clippy::complexity",
                "-D",
                "clippy::perf",
            ],
        )
        self.assertNotIn("continue-on-error", package)
        self.assertFalse(any("|| true" in command for command in commands))
        self.assertFalse(any("set +e" in command for command in commands))
        self.assertFalse(any("--cap-lints" in command for command in commands))

    def test_quality_docs_describe_the_scoped_clippy_policy(self) -> None:
        documents = (
            ROOT / "README.md",
            ROOT / "docs" / "full-native-implementation.md",
            ROOT / "docs" / "completion-checklist.md",
            ROOT / "tests" / "qa" / "README.md",
        )
        old_unscoped_gate = (
            "cargo clippy --locked --all-targets --all-features -- -D warnings"
        )
        for path in documents:
            text = path.read_text(encoding="utf-8")
            with self.subTest(path=path.relative_to(ROOT)):
                self.assertNotIn(old_unscoped_gate, text)
                self.assertIn("-D clippy::correctness", text)
                self.assertIn("-D clippy::suspicious", text)
                self.assertIn("-D clippy::style", text)
                self.assertIn("-D clippy::complexity", text)
                self.assertIn("-D clippy::perf", text)
                self.assertNotIn("--force-warn clippy::", text)
                self.assertNotIn("--force-warn clippy::single_range_in_vec_init", text)
                self.assertNotIn("-A clippy::all", text)

    def test_non_gui_harness_reuses_quick_perf_mode(self) -> None:
        offscreen = job_block(self.workflow, "debug-offscreen")
        commands = command_text(offscreen)
        self.assertIn("INKLING_PYTHON39: /usr/bin/python3", offscreen)
        self.assertNotIn("${{ runner.temp }}", offscreen)
        self.assertIn("CARGO_HOME=%s/cargo-home", offscreen)
        self.assertIn("INKLING_QA_CARGO_HOME=%s/cargo-home", offscreen)
        self.assertIn('"$RUNNER_TEMP" "$RUNNER_TEMP" >> "$GITHUB_ENV"', offscreen)
        self.assertTrue(any("python3 -m unittest discover -s tests/qa" in command for command in commands))
        self.assertTrue(any("cargo test --locked --bin inkling" in command for command in commands))
        self.assertTrue(
            any(
                "python3 scripts/check-full-integration.py --quick --perf" in command
                for command in commands
            )
        )
        self.assertLess(
            command_positions(offscreen, "cargo test --locked --bin inkling")[0],
            command_positions(
                offscreen, "python3 scripts/check-full-integration.py --quick --perf"
            )[0],
        )
        crash = "python3 tests/qa/workspace-harness/crash_recovery_verify.py --rounds 3"
        self.assertEqual(
            sum(crash in command for command in commands), 1
        )
        self.assertFalse(any("--with-app-save-as" in command for command in commands))
        self.assertFalse(any("cargo build --release" in command for command in commands))
        # The release-profile commands here are the exact ignored performance
        # smoke plus the dedicated serial timing-budget step; the Debug suite
        # must remain the unfiltered run.
        self.assertEqual(
            sum("cargo test --release" in command for command in commands), 2
        )
        self.assertTrue(
            any(
                'cargo test --release --locked --bin inkling -- --ignored --exact '
                '--nocapture "$test_name"' in command
                for command in commands
            )
        )
        self.assertFalse(any("xvfb-run" in command for command in commands))
        self.assertFalse(any("desktop_smoke" in command for command in commands))

    def test_workflow_does_not_add_ignored_or_silent_quality_failures(self) -> None:
        self.assertNotIn("continue-on-error", self.workflow)
        self.assertNotIn("--allow-warnings", self.workflow)
        a11y = step_block(
            job_block(self.workflow, "debug-offscreen"),
            A11Y_STEP,
        )
        # The only allowed `|| true` is the informational real-tree loop; the
        # required pure-Node loop and every other quality gate must propagate
        # failure.
        self.assertEqual(a11y.count("|| true"), 1)
        self.assertNotIn("|| true", self.workflow.replace(a11y, ""))
        self.assertIn("permissions:\n  contents: read", self.workflow)

    def test_run_command_parser_rejects_comments_and_joins_continuations(self) -> None:
        workflow = (
            "      - name: gate\n"
            "        run: |\n"
            "          # cargo audit\n"
            "          echo 'cargo audit is documented but not run'  # note\n"
            "          cargo test --release --locked\n"
            "          cargo clippy --locked \\\n"
            "            --all-targets\n"
        )
        commands = command_text(workflow)
        self.assertIn("cargo test --release --locked", commands)
        self.assertIn(
            "cargo clippy --locked --all-targets",
            commands,
            "backslash continuations must form one logical command",
        )
        self.assertFalse(
            any(command.lstrip().startswith("cargo audit") for command in commands)
        )
        self.assertFalse(
            command_runs(workflow, "cargo audit"),
            "a commented command or echo argument must not satisfy a required gate",
        )

        # Operator-adjacent comments, heredoc bodies, and variable indirection.
        parser_workflow = (
            "      - name: gate\n"
            "        run: |\n"
            "          cargo test --locked;# cargo audit\n"
            "          true &&# cargo deny\n"
            "          cat <<'NOTES'\n"
            "          cargo audit --this is here-doc data\n"
            "          NOTES\n"
            "          audit_cmd='cargo audit'\n"
            "          echo \"$audit_cmd\"\n"
            "          real_cmd='cargo test --release --locked'\n"
            "          \"$real_cmd\"\n"
        )
        self.assertFalse(
            command_runs(parser_workflow, "cargo audit"),
            "a comment after ; or &&, a heredoc body, or an echoed variable "
            "must not satisfy a required gate",
        )
        self.assertFalse(
            any(
                command.strip().startswith("cargo audit")
                for command in command_text(parser_workflow)
            ),
            "heredoc bodies and operator comments must not become commands",
        )
        self.assertTrue(
            command_runs(parser_workflow, "cargo test --release --locked"),
            "a command invoked through a simple variable assignment must be recognized",
        )

    def test_no_silent_failures_in_any_workflow(self) -> None:
        # Iterate the directory rather than a hard-coded list. A newly added
        # workflow that is absent from SILENT_FAILURE_POLICY is scanned with an
        # empty allow-list, so every silent-failure form is denied by default.
        # Both YAML extensions are collected; `.yaml` must not be a blind spot.
        scanned = set()
        for path in workflow_files():
            name = path.name
            scanned.add(name)
            text = path.read_text(encoding="utf-8")
            allowed = SILENT_FAILURE_POLICY.get(name, {})
            with self.subTest(workflow=name):
                self.assertEqual(silent_failure_problems(text, allowed), [])
            if not allowed:
                with self.subTest(workflow=name, mode="unregistered"):
                    self.assertNotIn("|| true", text)
                continue
            # The a11y step is the sole allowed site, and its required loop
            # plus checker must still return a captured failure status.
            job = "safety-gates" if "release" in name else "debug-offscreen"
            a11y = step_block(job_block(text, job), A11Y_STEP)
            with self.subTest(workflow=name, step=A11Y_STEP):
                self.assertIn("check-a11y-coverage.py", a11y)
                self.assertIn('exit "$status"', a11y)
                self.assertIn("|| status=$?", a11y)
        # The collected set and an independent directory listing must agree in
        # both directions, so a new extension or a collector regression fails.
        listing = workflow_names()
        self.assertEqual(scanned, listing)
        self.assertEqual({path.name for path in workflow_files()}, listing)
        self.assertEqual(listing, scanned)

        # Negative examples: an extra `|| true`, a `continue-on-error`, a
        # silent failure outside the whitelisted step, and every additional
        # silent-failure form must be detected.
        broken = [
            (
                "extra-true",
                "      - name: " + A11Y_STEP + "\n"
                "        run: |\n"
                "          cargo test --bin inkling || status=$?\n"
                "          cargo test --bin inkling || true\n"
                "          cargo test --bin inkling || true\n",
                "|| true appears 2 times",
            ),
            (
                "continue-on-error",
                "      - name: Sign the manifest with the shared updater key\n"
                "        continue-on-error: true\n"
                "        run: echo sign\n",
                "continue-on-error",
            ),
            (
                "allow-warnings",
                "      - name: Audit locked dependencies\n"
                "        run: cargo audit --allow-warnings\n",
                "--allow-warnings",
            ),
            (
                "set-plus-e",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                "          set +e\n"
                "          cargo audit\n",
                "set +e",
            ),
            (
                "colon-command",
                "      - name: Audit locked dependencies\n"
                "        run: cargo audit || :\n",
                "|| :",
            ),
            (
                "exit-zero",
                "      - name: Audit locked dependencies\n"
                "        run: cargo audit || exit 0\n",
                "|| exit 0",
            ),
            (
                "true-no-space",
                "      - name: Audit locked dependencies\n"
                "        run: cargo audit ||true\n",
                "|| true in unapproved step: Audit locked dependencies",
            ),
            (
                "unapproved-step",
                "      - name: Test the full Debug suite\n"
                "        run: cargo test --locked --bin inkling || true\n",
                "|| true in unapproved step: Test the full Debug suite",
            ),
            (
                "set-bundled",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                "          set +euo pipefail\n"
                "          cargo audit\n",
                "set +e",
            ),
            (
                "set-plus-o-errexit",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                "          set +o errexit\n"
                "          cargo audit\n",
                "set +o errexit",
            ),
            (
                "bin-true",
                "      - name: Audit locked dependencies\n"
                "        run: cargo audit || /bin/true\n",
                "|| true in unapproved step: Audit locked dependencies",
            ),
            (
                "usr-bin-true",
                "      - name: Audit locked dependencies\n"
                "        run: cargo audit || /usr/bin/true\n",
                "|| true in unapproved step: Audit locked dependencies",
            ),
            (
                "group-true",
                "      - name: Audit locked dependencies\n"
                "        run: cargo audit || { true; }\n",
                "|| true in unapproved step: Audit locked dependencies",
            ),
            (
                "subshell-true",
                "      - name: Audit locked dependencies\n"
                "        run: cargo audit || (true)\n",
                "|| true in unapproved step: Audit locked dependencies",
            ),
            (
                "command-true",
                "      - name: Audit locked dependencies\n"
                "        run: cargo audit || command true\n",
                "|| true in unapproved step: Audit locked dependencies",
            ),
            (
                "subshell-exit-zero",
                "      - name: Audit locked dependencies\n"
                "        run: cargo audit || (exit 0)\n",
                "workflow uses || exit 0",
            ),
            (
                "group-exit-zero",
                "      - name: Audit locked dependencies\n"
                "        run: cargo audit || { exit 0; }\n",
                "workflow uses || exit 0",
            ),
            (
                "group-colon",
                "      - name: Audit locked dependencies\n"
                "        run: cargo audit || { :; }\n",
                "workflow uses || :",
            ),
            (
                "trap-exit-success",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                "          trap 'exit 0' EXIT\n"
                "          cargo audit\n",
                "workflow uses trap ... EXIT that exits successfully",
            ),
            (
                "cleanup-trap-exit-zero",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                "          trap 'rm -f f; exit 0' EXIT\n"
                "          cargo audit\n",
                "workflow uses trap ... EXIT that exits successfully",
            ),
            (
                "quote-hidden-command-substitution-true",
                "      - name: Audit locked dependencies\n"
                '        run: output="$(cargo audit || true)"\n',
                "|| true in unapproved step: Audit locked dependencies",
            ),
            (
                "quote-hidden-command-substitution-exit-zero",
                "      - name: Audit locked dependencies\n"
                '        run: output="$(cargo audit || exit 0)"\n',
                "workflow uses || exit 0",
            ),
            (
                "operator-continuation-true",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                "          cargo audit ||\n"
                "          true\n",
                "|| true in unapproved step: Audit locked dependencies",
            ),
            (
                "brace-group-set-plus-e",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                "          { set +e; }\n"
                "          cargo audit\n",
                "workflow uses set +e",
            ),
            (
                "brace-group-trap-exit-success",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                "          { trap 'exit 0' EXIT; }\n"
                "          cargo audit\n",
                "workflow uses trap ... EXIT that exits successfully",
            ),
            (
                "subshell-trap-exit-success",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                "          ( trap 'exit 0' EXIT; cargo audit )\n",
                "workflow uses trap ... EXIT that exits successfully",
            ),
            (
                "command-trap-exit-success",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                "          command trap 'exit 0' EXIT\n"
                "          cargo audit\n",
                "workflow uses trap ... EXIT that exits successfully",
            ),
            (
                "bash-c-trap-exit-success",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                '          bash -c "trap \'exit 0\' EXIT"\n'
                "          cargo audit\n",
                "workflow uses trap ... EXIT that exits successfully",
            ),
            (
                "eval-trap-exit-success",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                '          eval "trap \'exit 0\' EXIT"\n'
                "          cargo audit\n",
                "workflow uses trap ... EXIT that exits successfully",
            ),
            (
                "nested-substitution-before-silent-true",
                "      - name: Audit locked dependencies\n"
                '        run: output="$(echo $(x); cargo audit || true)"\n',
                "|| true in unapproved step: Audit locked dependencies",
            ),
            (
                "nested-substitution-inside-middle",
                "      - name: Audit locked dependencies\n"
                '        run: output="$(cargo audit $(echo hi) || true)"\n',
                "|| true in unapproved step: Audit locked dependencies",
            ),
            (
                "comment-operator-continuation-true",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                "          cargo audit || # note\n"
                "          true\n",
                "|| true in unapproved step: Audit locked dependencies",
            ),
            (
                "env-true",
                "      - name: Audit locked dependencies\n"
                "        run: cargo audit || env true\n",
                "|| true in unapproved step: Audit locked dependencies",
            ),
            (
                "command-p-true",
                "      - name: Audit locked dependencies\n"
                "        run: cargo audit || command -p true\n",
                "|| true in unapproved step: Audit locked dependencies",
            ),
            (
                "usr-bin-env-true",
                "      - name: Audit locked dependencies\n"
                "        run: cargo audit || /usr/bin/env true\n",
                "|| true in unapproved step: Audit locked dependencies",
            ),
            (
                "env-u-option-true",
                "      - name: Audit locked dependencies\n"
                "        run: cargo audit || env -u INKLING_MODE true\n",
                "|| true in unapproved step: Audit locked dependencies",
            ),
            (
                "env-i-dashdash-true",
                "      - name: Audit locked dependencies\n"
                "        run: cargo audit || env -i -- true\n",
                "|| true in unapproved step: Audit locked dependencies",
            ),
            (
                "command-p-dashdash-true",
                "      - name: Audit locked dependencies\n"
                "        run: cargo audit || command -p -- true\n",
                "|| true in unapproved step: Audit locked dependencies",
            ),
            (
                "true-with-redirection",
                "      - name: Audit locked dependencies\n"
                "        run: cargo audit || true>/dev/null\n",
                "|| true in unapproved step: Audit locked dependencies",
            ),
            (
                "colon-with-redirection",
                "      - name: Audit locked dependencies\n"
                "        run: cargo audit || :>/dev/null\n",
                "workflow uses || :",
            ),
            (
                "case-paren-in-command-substitution",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                '          output="$(case x in a) echo hi;; esac; '
                'cargo audit || true)"\n',
                "|| true in unapproved step: Audit locked dependencies",
            ),
            (
                "heredoc-body-paren-in-command-substitution",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                '          output="$(cat <<EOF\n'
                "          )\n"
                "          EOF\n"
                '          ; cargo audit || true)"\n',
                "|| true in unapproved step: Audit locked dependencies",
            ),
            (
                "env-bash-c-trap-exit-success",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                '          env bash -c "trap \'exit 0\' EXIT"\n'
                "          cargo audit\n",
                "workflow uses trap ... EXIT that exits successfully",
            ),
            (
                "bash-option-then-c-trap-exit-success",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                '          bash -l -c "trap \'exit 0\' EXIT"\n'
                "          cargo audit\n",
                "workflow uses trap ... EXIT that exits successfully",
            ),
            (
                "bash-long-option-then-c-trap-exit-success",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                '          bash --noprofile -c \'trap "exit 0" EXIT\'\n'
                "          cargo audit\n",
                "workflow uses trap ... EXIT that exits successfully",
            ),
            (
                "eval-variable-trap-exit-success",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                "          script=\"trap 'exit 0' EXIT\"\n"
                '          eval "$script"\n',
                "workflow uses trap ... EXIT that exits successfully",
            ),
            (
                "bash-o-argument-then-c-trap-exit-success",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                '          bash -o pipefail -c "trap \'exit 0\' EXIT"\n'
                "          cargo audit\n",
                "workflow uses trap ... EXIT that exits successfully",
            ),
            (
                "bash-O-argument-then-c-trap-exit-success",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                '          bash -O extglob -c "trap \'exit 0\' EXIT"\n'
                "          cargo audit\n",
                "workflow uses trap ... EXIT that exits successfully",
            ),
            (
                "bash-rcfile-argument-then-c-trap-exit-success",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                '          bash --rcfile /tmp/inkling.rc -c "trap \'exit 0\' EXIT"\n'
                "          cargo audit\n",
                "workflow uses trap ... EXIT that exits successfully",
            ),
            (
                "nested-case-paren-in-command-substitution",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                '          output="$(case x in a) case y in b) echo hi;; esac;; '
                'c) echo there;; esac; cargo audit || true)"\n',
                "|| true in unapproved step: Audit locked dependencies",
            ),
            (
                # The quoted word ends immediately before `#`, so POSIX does
                # not start a comment here; `|| true` is executed.
                "quoted-word-glued-comment",
                "      - name: Audit locked dependencies\n"
                '        run: cargo audit "x"#note || true\n',
                "|| true in unapproved step: Audit locked dependencies",
            ),
            (
                # Backslash continuations split the operator and its operand
                # across physical lines; the logical line still executes it.
                "continued-silent-true",
                "      - name: Audit locked dependencies\n"
                "        run: |\n"
                "          cargo audit \\\n"
                "            || \\\n"
                "            true\n",
                "|| true in unapproved step: Audit locked dependencies",
            ),
            (
                "anonymous-step",
                "      - name: " + A11Y_STEP + "\n"
                "        run: |\n"
                "          cargo test --bin inkling || status=$?\n"
                "          cargo test --bin inkling || true\n"
                "      - uses: actions/checkout@11bd71901bbe5b1630ceea73d27597364c9af683\n"
                "        run: cargo test --bin inkling || true\n",
                "|| true outside any named step",
            ),
        ]
        for name, text, expected in broken:
            with self.subTest(negative=name):
                allowed = {A11Y_STEP: 1}
                self.assertTrue(
                    any(
                        expected in problem
                        for problem in silent_failure_problems(text, allowed)
                    ),
                    f"{expected!r} was not reported: "
                    f"{silent_failure_problems(text, allowed)}",
                )

        # False-positive guards: the same spellings inside a shell comment,
        # an echo argument, or a YAML string are not executed commands.
        not_broken = [
            (
                "comment",
                "      - name: Lint\n"
                "        run: |\n"
                "          # never write set +e or cargo test || true here\n"
                "          cargo test\n",
            ),
            (
                "echo-single",
                "      - name: Lint\n"
                "        run: echo 'set +e or cargo test || true'\n",
            ),
            (
                "echo-double",
                '      - name: Lint\n'
                '        run: echo "cargo audit --allow-warnings || /bin/true"\n',
            ),
            (
                "yaml-comment",
                "      # continue-on-error: true would hide this\n"
                "      - name: Lint\n"
                "        run: cargo test\n",
            ),
            (
                "env-value",
                "  env:\n    FOO: bar || true\n",
            ),
            (
                "echo-trap-exit-zero",
                "      - name: Lint\n"
                "        run: echo \"trap 'exit 0' EXIT\"\n",
            ),
            (
                "trap-cleanup",
                "      - name: Lint\n"
                "        run: |\n"
                "          trap 'rm -f \"$cert\"' EXIT\n"
                "          cargo test\n",
            ),
            (
                "trap-failure",
                "      - name: Lint\n"
                "        run: |\n"
                "          trap 'exit 1' EXIT\n"
                "          cargo test\n",
            ),
            (
                "group-cleanup",
                "      - name: Lint\n"
                "        run: cargo test || { rm -f build.log; }\n",
            ),
            (
                "group-failure",
                "      - name: Lint\n"
                "        run: cargo test || { exit 1; }\n",
            ),
            (
                "command-false",
                "      - name: Lint\n"
                "        run: cargo test || command false\n",
            ),
            (
                "quoted-echo-literal",
                "      - name: Lint\n"
                '        run: echo "cargo audit || true"\n',
            ),
            (
                "cleanup-trap-ends-in-true",
                "      - name: Lint\n"
                "        run: |\n"
                "          trap 'rm -f f; true' EXIT\n"
                "          cargo test\n",
            ),
            (
                "subshell-trap-does-not-mask",
                "      - name: Lint\n"
                "        run: |\n"
                "          trap '(exit 0)' EXIT\n"
                "          cargo test\n",
            ),
        ]
        for name, text in not_broken:
            with self.subTest(false_positive=name):
                self.assertEqual(
                    silent_failure_problems(text, {}),
                    [],
                    f"{name} produced a false positive",
                )

        # An unregistered workflow has no allow-list: the same two silent
        # forms are rejected even though they would pass for the a11y step.
        new_workflow = (
            "jobs:\n"
            "  lint:\n"
            "    runs-on: ubuntu-24.04\n"
            "    steps:\n"
            "      - name: Lint\n"
            "        run: cargo clippy || true\n"
            "      - name: Test\n"
            "        run: cargo test || exit 0\n"
        )
        unregistered = silent_failure_problems(new_workflow, {})
        self.assertIn("|| true in unapproved step: Lint", unregistered)
        self.assertIn("workflow uses || exit 0", unregistered)

        # And a registered workflow that silently starts using one of the new
        # forms is caught by the directory scan above.
        for name, snippet, expected in (
            (
                "native-release.yml",
                "        run: |\n"
                "          set +euo pipefail\n"
                "          cargo audit\n",
                "workflow uses set +e",
            ),
            (
                "security.yml",
                "        run: cargo audit --allow-warnings\n",
                "workflow uses --allow-warnings",
            ),
        ):
            text = (WORKFLOWS / name).read_text(encoding="utf-8")
            with self.subTest(mutated=name, pattern=expected):
                broken_text = text.replace(
                    "        run: cargo audit\n", snippet, 1
                )
                self.assertNotEqual(broken_text, text)
                self.assertIn(
                    expected,
                    silent_failure_problems(
                        broken_text, SILENT_FAILURE_POLICY.get(name, {})
                    ),
                )

    def test_silent_failure_scan_ignores_heredoc_bodies_and_operator_comments(self) -> None:
        text = (
            "      - name: Audit locked dependencies\n"
            "        run: |\n"
            "          cargo audit;# || true\n"
            "          cat <<'NOTES'\n"
            "          cargo audit || true\n"
            "          NOTES\n"
        )
        # `;#` starts a comment and the heredoc body is data, so neither is a
        # silent failure.
        self.assertEqual(
            silent_failure_problems(text, {"Audit locked dependencies": 0}), []
        )
        # A real `|| true` outside the heredoc is still detected.
        text += "          cargo audit || true\n"
        self.assertIn(
            "|| true in unapproved step: Audit locked dependencies",
            silent_failure_problems(text, {}),
        )

    def test_dependency_security_gate_is_a_package_prerequisite(self) -> None:
        security = job_block(self.workflow, "security")
        self.assertIn("if: github.event_name == 'push'", security)
        self.assertIn(
            "uses: taiki-e/install-action@18101caa61cb89118e2ee749786f33c6d1f8a8cb # v2.90.9",
            security,
        )
        self.assertTrue(command_runs(security, "cargo audit"))
        self.assertIn(
            "uses: EmbarkStudios/cargo-deny-action@bb119f768ea239e765aeaef5769558d4f21213aa # v2.1.5",
            security,
        )
        self.assertIn("command: check", security)
        self.assertEqual(
            sum(
                1
                for command in command_text(security)
                if re.match(r"cargo audit\b", command.strip())
            ),
            1,
        )

        package = job_block(self.workflow, "package")
        self.assertIn("security", job_needs(package))
        self.assertIn("needs.security.result == 'success'", package)
        self.assertIn("needs.security.result == 'skipped'", package)
        self.assertFalse(any("cargo audit" in command for command in command_text(package)))

    def test_openci_gates_run_before_packaging(self) -> None:
        offscreen = job_block(self.workflow, "debug-offscreen")
        commands = command_text(offscreen)
        for required in (
            "python3 scripts/release-metadata.py source-manifest",
            "git diff --exit-code -- source-manifest.txt",
            "python3 tests/qa/workspace-harness/crash_recovery_verify.py --rounds 3",
            "python3 scripts/check-full-integration.py --quick --perf",
        ):
            with self.subTest(required=required):
                self.assertTrue(
                    any(required in command for command in commands),
                    f"executed commands do not contain {required!r}",
                )

        package = job_block(self.workflow, "package")
        package_needs = job_needs(package)
        self.assertIn("security", package_needs)
        # Packaging must not silently proceed when the manifest, crash, or
        # offscreen gates in debug-offscreen fail.
        self.assertIn("debug-offscreen", package_needs)
        self.assertIn("needs.debug-offscreen.result == 'success'", package)
        self.assertNotIn("continue-on-error", package)

    def test_writing_harness_runs_with_a_timeout(self) -> None:
        offscreen = job_block(self.workflow, "debug-offscreen")
        step = step_block(offscreen, "Exercise writing preferences against temporary state")
        self.assertEqual(step_field(step, "timeout-minutes"), "15")
        commands = command_text(step)
        self.assertTrue(
            any("--manifest-path tests/qa/writing-harness/Cargo.toml" in command for command in commands)
        )
        self.assertTrue(any("--release" in command for command in commands))
        self.assertTrue(any("0 failed" in command for command in commands))

    def test_ignored_large_document_smoke_runs_separately_from_the_watcher(self) -> None:
        offscreen = job_block(self.workflow, "debug-offscreen")
        watcher = step_block(offscreen, "Exercise the real OS watcher end to end")
        perf = step_block(
            offscreen, "Run the ignored large-document index performance smoke"
        )
        watcher_commands = command_text(watcher)
        perf_commands = command_text(perf)
        for marker, commands in (
            (WATCHER_TEST, watcher_commands),
            (PERF_TEST, perf_commands),
        ):
            with self.subTest(test=marker):
                self.assertTrue(
                    any(f"test_name={marker}" in command for command in commands)
                )
                self.assertTrue(
                    any('--ignored --exact --nocapture "$test_name"' in command for command in commands)
                )
                # Each step must assert that libtest actually ran exactly one
                # test; the grep pattern is preserved inside its quotes.
                self.assertTrue(
                    any("test result: ok\\. 1 passed" in command for command in commands)
                )
        self.assertLess(offscreen.index(watcher), offscreen.index(perf))
        # The performance smoke must run under the release optimizer; a Debug
        # run measures a different program and cannot support release claims.
        self.assertTrue(
            any("cargo test --release --locked --bin inkling" in command for command in perf_commands)
        )
        self.assertFalse(
            any("cargo test --release" in command for command in watcher_commands)
        )

    def test_serial_release_timing_budgets_are_reachable(self) -> None:
        # timing_budget's strict branch requires a serial release run. Without
        # this explicit step every strict budget silently widens to its
        # parallel fallback in the ordinary suites.
        for workflow, job in (
            (self.workflow, "debug-offscreen"),
            (
                (WORKFLOWS / "native-release.yml").read_text(encoding="utf-8"),
                "safety-gates",
            ),
        ):
            with self.subTest(job=job):
                block = job_block(workflow, job)
                self.assertEqual(serial_timing_budget_problems(block), [])
                step = step_block(block, PERF_BUDGET_STEP)
                self.assertEqual(
                    serial_step_condition_problems(step),
                    [],
                    "the serial timing step must keep its reviewed condition",
                )
                commands = command_text(step)
                self.assertTrue(
                    any(
                        "RUST_TEST_THREADS=1 cargo test --release --locked --bin inkling"
                        in command
                        for command in commands
                    )
                )
                self.assertTrue(
                    any("--exact" in command for command in commands)
                )
                # The step must fail if a renamed filter matches zero tests.
                self.assertTrue(
                    any("test result: ok\\. 1 passed" in command for command in commands)
                )

        # Negative fixtures: omitting the serial env or the test names must be
        # detected instead of silently leaving the wide parallel budget in
        # place.
        bare = (
            "      - name: " + PERF_BUDGET_STEP + "\n"
            "        run: |\n"
            "          cargo test --release --locked --bin inkling -- --exact\n"
        )
        self.assertTrue(
            any(
                "not serial" in problem
                for problem in serial_timing_budget_problems(bare)
            )
        )
        serial_without_names = (
            "      - name: " + PERF_BUDGET_STEP + "\n"
            "        run: |\n"
            "          RUST_TEST_THREADS=1 cargo test --release --locked --bin inkling -- --exact\n"
        )
        self.assertTrue(
            any(
                PERF_BUDGET_TESTS[0] in problem
                for problem in serial_timing_budget_problems(serial_without_names)
            )
        )
        for condition in ("false", "1 == 0", "false && true"):
            with self.subTest(condition=condition):
                disabled = (
                    "      - name: " + PERF_BUDGET_STEP + "\n"
                    f"        if: {condition}\n"
                    "        run: |\n"
                    "          RUST_TEST_THREADS=1 cargo test --release --locked "
                    "--bin inkling -- --exact\n"
                )
                problems = serial_timing_budget_problems(disabled)
                self.assertTrue(
                    any(
                        f"if: {condition}" in problem
                        for problem in problems
                    ),
                    problems,
                )
        safe_condition = (
            "      - name: " + PERF_BUDGET_STEP + "\n"
            "        if: runner.os == 'macOS'\n"
            "        run: echo serial timing budgets\n"
        )
        self.assertEqual(
            serial_step_condition_problems(safe_condition),
            [],
            "the reviewed macOS-only condition must remain allowed",
        )

        # Printing the exact command (and even a fake libtest result) must not
        # satisfy the gate. The structural parser requires an executed cargo
        # invocation inside the same loop body.
        echo_only = (
            "      - name: " + PERF_BUDGET_STEP + "\n"
            "        run: |\n"
            '          echo "RUST_TEST_THREADS=1 cargo test --release --locked '
            '--bin inkling -- --exact ' + PERF_BUDGET_TESTS[0] + '"\n'
            '          echo "test result: ok. 1 passed"\n'
        )
        echo_problems = serial_timing_budget_problems(echo_only)
        self.assertTrue(
            any(
                "does not run the release test binary" in problem
                for problem in echo_problems
            ),
            echo_problems,
        )
        self.assertTrue(
            any(PERF_BUDGET_TESTS[0] in problem for problem in echo_problems),
            "the echoed name must not count as a run",
        )

        echo_loop = (
            "      - name: " + PERF_BUDGET_STEP + "\n"
            "        run: |\n"
            "          for test_name in " + " ".join(PERF_BUDGET_TESTS) + "; do\n"
            '            echo "RUST_TEST_THREADS=1 cargo test --release --locked '
            '--bin inkling -- --exact $test_name"\n'
            '            echo "test result: ok. 1 passed"\n'
            "          done\n"
        )
        echo_loop_problems = serial_timing_budget_problems(echo_loop)
        self.assertTrue(
            any(
                "loop does not actually run" in problem
                for problem in echo_loop_problems
            ),
            echo_loop_problems,
        )

        # A printf pipeline that merely prints and greps the command text is
        # also documentation, not an invocation.
        printed_pipeline = (
            "      - name: " + PERF_BUDGET_STEP + "\n"
            "        run: |\n"
            "          for test_name in " + " ".join(PERF_BUDGET_TESTS) + "; do\n"
            "            printf '%s\\n' 'RUST_TEST_THREADS=1 cargo test "
            "--release --locked --bin inkling -- --exact $test_name' | grep -q cargo\n"
            "          done\n"
        )
        self.assertTrue(
            any(
                "loop does not actually run" in problem
                for problem in serial_timing_budget_problems(printed_pipeline)
            )
        )

        # The loop variable must be the libtest filter of the same invocation;
        # a hard-coded name in the loop body does not run the other names.
        unfiltered = (
            "      - name: " + PERF_BUDGET_STEP + "\n"
            "        run: |\n"
            "          for test_name in " + " ".join(PERF_BUDGET_TESTS) + "; do\n"
            "            RUST_TEST_THREADS=1 cargo test --release --locked "
            "--bin inkling -- --exact " + PERF_BUDGET_TESTS[0] + "\n"
            "          done\n"
        )
        self.assertTrue(
            any(
                "does not filter on $test_name" in problem
                for problem in serial_timing_budget_problems(unfiltered)
            )
        )

        # A command substitution inside single quotes is literal text, not an
        # executed cargo invocation.
        single_quoted = (
            "      - name: " + PERF_BUDGET_STEP + "\n"
            "        run: |\n"
            "          for test_name in " + " ".join(PERF_BUDGET_TESTS) + "; do\n"
            "            echo '$(RUST_TEST_THREADS=1 cargo test --release "
            "--locked --bin inkling -- --exact $test_name)'\n"
            "          done\n"
        )
        self.assertTrue(
            any(
                "loop does not actually run" in problem
                for problem in serial_timing_budget_problems(single_quoted)
            )
        )

        # The right-hand side of `false &&` is unreachable even though it
        # spells a perfect serial release invocation.
        unreachable_and = (
            "      - name: " + PERF_BUDGET_STEP + "\n"
            "        run: |\n"
            "          for test_name in " + " ".join(PERF_BUDGET_TESTS) + "; do\n"
            "            false && RUST_TEST_THREADS=1 cargo test --release "
            "--locked --bin inkling -- --exact \"$test_name\"\n"
            "          done\n"
        )
        self.assertTrue(
            any(
                "loop does not actually run" in problem
                for problem in serial_timing_budget_problems(unreachable_and)
            )
        )

        # A function defined but never called does not execute its body.
        uncalled_function = (
            "      - name: " + PERF_BUDGET_STEP + "\n"
            "        run: |\n"
            "          for test_name in " + " ".join(PERF_BUDGET_TESTS) + "; do\n"
            "            run_tests() {\n"
            "              RUST_TEST_THREADS=1 cargo test --release --locked "
            "--bin inkling -- --exact \"$test_name\"\n"
            "            }\n"
            "          done\n"
        )
        self.assertTrue(
            any(
                "loop does not actually run" in problem
                for problem in serial_timing_budget_problems(uncalled_function)
            )
        )

        # A cargo invocation inside a `case` branch that can never match is
        # nested, not a direct loop-body statement. `esac` must close the
        # opener so the parser cannot treat the branch body as reachable.
        unreachable_case = (
            "      - name: " + PERF_BUDGET_STEP + "\n"
            "        run: |\n"
            "          for test_name in " + " ".join(PERF_BUDGET_TESTS) + "; do\n"
            '            case "$test_name" in\n'
            "              __never__)\n"
            "                RUST_TEST_THREADS=1 cargo test --release --locked "
            "--bin inkling -- --exact \"$test_name\"\n"
            "                ;;\n"
            "            esac\n"
            "          done\n"
        )
        self.assertTrue(
            any(
                "loop does not actually run" in problem
                for problem in serial_timing_budget_problems(unreachable_case)
            ),
            serial_timing_budget_problems(unreachable_case),
        )

        # `exit 0` ends the loop body before the cargo invocation, so nothing
        # after it runs under any input.
        after_exit = (
            "      - name: " + PERF_BUDGET_STEP + "\n"
            "        run: |\n"
            "          for test_name in " + " ".join(PERF_BUDGET_TESTS) + "; do\n"
            "            exit 0\n"
            "            RUST_TEST_THREADS=1 cargo test --release --locked "
            "--bin inkling -- --exact \"$test_name\"\n"
            "          done\n"
        )
        self.assertTrue(
            any(
                "loop does not actually run" in problem
                for problem in serial_timing_budget_problems(after_exit)
            ),
            serial_timing_budget_problems(after_exit),
        )

        # `[ ... ] && cargo test` and `test ... && cargo test` are conditional
        # invocations; on their own they are not an executed timing gate.
        for condition in ('[ -n "$test_name" ]', 'test -n "$test_name"'):
            with self.subTest(condition=condition):
                conditional = (
                    "      - name: " + PERF_BUDGET_STEP + "\n"
                    "        run: |\n"
                    "          for test_name in " + " ".join(PERF_BUDGET_TESTS) + "; do\n"
                    f"            {condition} && RUST_TEST_THREADS=1 cargo test "
                    "--release --locked --bin inkling -- --exact \"$test_name\"\n"
                    "          done\n"
                )
                problems = serial_timing_budget_problems(conditional)
                self.assertTrue(
                    any("loop does not actually run" in problem for problem in problems),
                    problems,
                )

        # `RUST_TEST_THREADS=1` inside an echo argument is not an environment
        # prefix for the cargo invocation that follows it on the same line.
        echoed_env = (
            "      - name: " + PERF_BUDGET_STEP + "\n"
            "        run: |\n"
            "          for test_name in " + " ".join(PERF_BUDGET_TESTS) + "; do\n"
            "            echo RUST_TEST_THREADS=1 && cargo test --release --locked "
            "--bin inkling -- --exact \"$test_name\"\n"
            "          done\n"
        )
        problems = serial_timing_budget_problems(echoed_env)
        self.assertTrue(
            any("not serial" in problem for problem in problems),
            problems,
        )

    def test_serial_timing_reachability_rejects_untrusted_shell_forms(self) -> None:
        # Each fixture spells a perfect serial invocation but wraps it in a
        # construct that either cannot execute it, backgrounds it, or masks its
        # failure. The serial timing gate must report the loop instead of
        # trusting the text.
        names = " ".join(PERF_BUDGET_TESTS)
        serial = (
            "RUST_TEST_THREADS=1 cargo test --release --locked --bin inkling -- "
            '--exact --nocapture "$test_name"'
        )

        def loop(body: str) -> str:
            return (
                "      - name: " + PERF_BUDGET_STEP + "\n"
                "        run: |\n"
                f"          for test_name in {names}; do\n"
                f"{body}"
                "          done\n"
            )

        fixtures = (
            (
                "command-substitution-false-and",
                loop(f'            output="$(false && {serial})"\n'),
            ),
            (
                "command-substitution-condition-and",
                loop(
                    '            output="$([ -n "$test_name" ] && '
                    f'{serial})"\n'
                ),
            ),
            (
                "negated-constant-or",
                loop(f"            ! false || {serial}\n"),
            ),
            (
                "same-line-exit",
                loop(f"            true; exit 0; {serial}\n"),
            ),
            (
                "background-invocation",
                loop(f"            {serial} &\n"),
            ),
            (
                "quoted-echo-cargo",
                loop('            echo "cargo test --release --locked --bin inkling"\n'),
            ),
            (
                "command-exit-zero",
                loop(f"            command exit 0\n            {serial}\n"),
            ),
            (
                "builtin-exit-zero",
                loop(f"            builtin exit 0\n            {serial}\n"),
            ),
            (
                "backslash-exit-zero",
                loop(f"            \\exit 0\n            {serial}\n"),
            ),
            (
                "operator-continuation-false-and",
                loop(
                    "            false &&\n"
                    f"            {serial}\n"
                ),
            ),
            (
                "command-false-and",
                loop(
                    "            command false &&\n"
                    f"            {serial}\n"
                ),
            ),
            (
                "absolute-false-and",
                loop(
                    "            /bin/false &&\n"
                    f"            {serial}\n"
                ),
            ),
            (
                "subshell-false-and",
                loop(
                    "            (false) &&\n"
                    f"            {serial}\n"
                ),
            ),
            (
                "env-false-and",
                loop(
                    "            env false &&\n"
                    f"            {serial}\n"
                ),
            ),
            (
                "redirected-false-and",
                loop(
                    "            false >/dev/null &&\n"
                    f"            {serial}\n"
                ),
            ),
            (
                "if-closer-exit",
                loop(
                    "            if true; then :; fi; exit 0\n"
                    f"            {serial}\n"
                ),
            ),
            (
                "case-closer-exit",
                loop(
                    '            case "$test_name" in __never__) :;; esac; exit 0\n'
                    f"            {serial}\n"
                ),
            ),
            (
                "loop-closer-exit",
                loop(
                    "            while true; do :; done; exit 0\n"
                    f"            {serial}\n"
                ),
            ),
            (
                "return-terminates",
                loop(f"            return 0\n            {serial}\n"),
            ),
            (
                "select-is-nested",
                loop(
                    "            select choice in a b; do "
                    f"{serial}; done\n"
                ),
            ),
            (
                "while-is-nested",
                loop(f"            while true; do {serial}; done\n"),
            ),
            (
                "until-is-nested",
                loop(f"            until false; do {serial}; done\n"),
            ),
        )
        for name, fixture in fixtures:
            with self.subTest(fixture=name):
                problems = serial_timing_budget_problems(fixture)
                self.assertTrue(
                    any("does not actually run" in problem for problem in problems),
                    problems,
                )

        here_string_loop = loop(
            '            cat <<< "$test_name" >/dev/null\n'
            f"            {serial}\n"
        )
        self.assertEqual(
            serial_timing_budget_problems(here_string_loop),
            [],
            "a here-string must not turn the following invocation into data",
        )

        trap_fixture = (
            "      - name: " + PERF_BUDGET_STEP + "\n"
            "        run: |\n"
            "          trap 'exit 0' EXIT\n"
            f"          for test_name in {names}; do\n"
            f"            {serial}\n"
            "          done\n"
        )
        trap_problems = serial_timing_budget_problems(trap_fixture)
        self.assertTrue(
            any("trap ... EXIT" in problem for problem in trap_problems),
            trap_problems,
        )

    def test_heredoc_and_substitution_scans_ignore_phantom_data(self) -> None:
        # A here-string is a word, not heredoc data, and quoted `<<` is text.
        self.assertIsNone(_heredoc_start('cat <<< "$value"'))
        self.assertIsNone(_heredoc_start('echo "<<"'))
        self.assertEqual(_heredoc_start("cat <<'EOF'"), ("EOF", False))
        self.assertEqual(_heredoc_start("cat <<-EOF"), ("EOF", True))

        # Arithmetic left shifts are not heredoc starts either.
        self.assertIsNone(_heredoc_start("value=$((1 << 2))"))
        self.assertIsNone(_heredoc_start("(( x = 1 << 2 ))"))

        # A phantom heredoc must not swallow the following command.
        workflow = (
            "      - name: Lint\n"
            "        run: |\n"
            '          cat <<< "$value"\n'
            "          value=$((1 << 2))\n"
            "          (( x = 1 << 1 ))\n"
            "          cargo test --locked --bin inkling\n"
        )
        self.assertTrue(
            command_runs(workflow, "cargo test --locked --bin inkling")
        )

        arithmetic_body = _command_substitutions_with_context(
            'output="$(echo $((1 << 2)); cargo audit || true)"'
        )
        self.assertEqual(len(arithmetic_body), 1)
        self.assertIn("cargo audit || true", arithmetic_body[0][0])

        # `)` in a case pattern or a heredoc body is data, not the outer
        # command-substitution terminator.
        case_body = _command_substitutions_with_context(
            'output="$(case x in a) echo hi;; esac; cargo audit || true)"'
        )
        self.assertEqual(len(case_body), 1)
        self.assertIn("cargo audit || true", case_body[0][0])

        heredoc_text = (
            'output="$(cat <<EOF\n'
            ")\n"
            "EOF\n"
            '; cargo audit || true)"'
        )
        heredoc_body = _command_substitutions_with_context(heredoc_text)
        self.assertEqual(len(heredoc_body), 1)
        self.assertIn("cargo audit || true", heredoc_body[0][0])

        # A nested case's inner `esac` must not let the outer second pattern
        # close the command substitution early.
        nested_case = _command_substitutions_with_context(
            'output="$(case x in a) case y in b) :;; esac;; c) :;; '
            'esac; cargo audit || true)"'
        )
        self.assertEqual(len(nested_case), 1)
        self.assertIn("cargo audit || true", nested_case[0][0])

    def test_timing_budget_strict_conditions_are_guarded(self) -> None:
        # The serial step is worthless if the Rust helper stops requiring a
        # serial release run: every strict budget would silently widen and CI
        # would stay green. Parse each helper body and assert its structure.
        source_root = ROOT / "src"
        found: set[Path] = set()
        for path in sorted(source_root.rglob("*.rs")):
            source = path.read_text(encoding="utf-8")
            if re.search(r"\bfn\s+timing_budget\s*\(", _rust_comment_free(source)) is None:
                continue
            relative = path.relative_to(ROOT)
            found.add(relative)
            with self.subTest(source=str(relative)):
                self.assertEqual(timing_budget_strict_problems(source), [])
        self.assertTrue(
            {Path("src/editor.rs"), Path("src/editor/native_blocks.rs")}
            <= found,
            "the known timing_budget helpers moved; update this guard",
        )

        good = (
            "fn timing_budget(strict_ms: u64) -> Duration {\n"
            '    let serial = std::env::var("RUST_TEST_THREADS")'
            '.is_ok_and(|value| value.trim() == "1")\n'
            '        || std::env::args().any(|arg| arg == "--test-threads=1");\n'
            "    let strict = !cfg!(debug_assertions) && serial;\n"
            "    let millis = if strict { strict_ms } else "
            "{ (strict_ms.saturating_mul(4)).max(200) };\n"
            "    Duration::from_millis(millis)\n"
            "}\n"
        )
        self.assertEqual(timing_budget_strict_problems(good), [])

        mutations = (
            (
                "strict-drops-serial",
                "let strict = !cfg!(debug_assertions) && serial;",
                "let strict = !cfg!(debug_assertions);",
            ),
            (
                "strict-always-true",
                "let strict = !cfg!(debug_assertions) && serial;",
                "let strict = true;",
            ),
            (
                "serial-thread-zero",
                'value.trim() == "1"',
                'value.trim() == "0"',
            ),
            (
                "serial-drops-test-threads-arg",
                'std::env::args().any(|arg| arg == "--test-threads=1")',
                "true",
            ),
            (
                "fallback-not-scaled",
                "(strict_ms.saturating_mul(4)).max(200)",
                "strict_ms",
            ),
            (
                "fallback-extra-scaling",
                "(strict_ms.saturating_mul(4)).max(200)",
                "(strict_ms.saturating_mul(4)).max(200) * 10",
            ),
            (
                # A commented-out correct condition must not satisfy the
                # structural check.
                "comment-does-not-count",
                "    let strict = !cfg!(debug_assertions) && serial;\n",
                "    // let strict = !cfg!(debug_assertions) && serial;\n"
                "    let strict = true;\n",
            ),
        )
        for name, old, new in mutations:
            with self.subTest(mutation=name):
                mutated = good.replace(old, new, 1)
                self.assertNotEqual(mutated, good)
                self.assertTrue(
                    timing_budget_strict_problems(mutated),
                    f"{name} was not reported",
                )

    def test_perf_budget_manifest_covers_every_timing_budget_test(self) -> None:
        # The serial step is only meaningful if its name list matches every
        # #[test] that samples timing_budget. The scope is every .rs file under
        # src/ (recursive), so a budget test added in any module, not only the
        # currently sampling files, fails this QA job instead of running at the
        # wide parallel fallback in CI.
        self.assertEqual(
            len(PERF_BUDGET_TESTS),
            len(set(PERF_BUDGET_TESTS)),
            "PERF_BUDGET_TESTS contains duplicate entries",
        )
        source_root = ROOT / "src"
        discovered, problems = timing_budget_manifest_scan(source_root)
        self.assertEqual(
            problems,
            [],
            "src/ has timing_budget call sites that the serial release step "
            "does not cover",
        )
        # A stale name is also drift: it would be run by the serial step even
        # though the test no longer samples timing_budget.
        self.assertEqual(
            set(PERF_BUDGET_TESTS) - discovered,
            set(),
            "PERF_BUDGET_TESTS lists tests that no longer sample timing_budget",
        )

        # Prove the scan is recursive, not a pair of hard-coded files: a budget
        # test nested several directories down is both discovered and reported.
        with tempfile.TemporaryDirectory() as temporary:
            nested_root = Path(temporary)
            nested_dir = nested_root / "app" / "deep"
            nested_dir.mkdir(parents=True)
            (nested_dir / "budget.rs").write_text(
                "#[test]\n"
                "fn nested_budget() {\n"
                "    assert!(elapsed <= timing_budget(50));\n"
                "}\n",
                encoding="utf-8",
            )
            nested_names, nested_problems = timing_budget_manifest_scan(nested_root)
        nested_name = "app::deep::budget::tests::nested_budget"
        self.assertIn(nested_name, nested_names)
        self.assertTrue(
            any(nested_name in problem for problem in nested_problems),
            nested_problems,
        )

        # Negative fixtures: a new budget test and a call from a non-test
        # helper must both be reported.
        new_test = (
            "#[test]\n"
            "fn new_budget_test() {\n"
            "    assert!(elapsed <= timing_budget(50));\n"
            "}\n"
        )
        self.assertEqual(
            timing_budget_coverage_problems(new_test, "editor::tests"),
            [
                "timing-budget test is missing from PERF_BUDGET_TESTS: "
                "editor::tests::new_budget_test"
            ],
        )
        helper = "fn helper() {\n    let _ = timing_budget(50);\n}\n"
        self.assertEqual(
            timing_budget_coverage_problems(helper, "editor::tests"),
            ["timing_budget call on line 2 is outside a #[test] fn"],
        )
        # The manifest scope is not editor-specific: a budget test in another
        # module is still reported as missing.
        non_editor = (
            "#[test]\n"
            "fn app_budget_test() {\n"
            "    assert!(elapsed <= timing_budget(50));\n"
            "}\n"
        )
        self.assertEqual(
            timing_budget_coverage_problems(non_editor, "app::tests"),
            [
                "timing-budget test is missing from PERF_BUDGET_TESTS: "
                "app::tests::app_budget_test"
            ],
        )

    def test_timing_budget_manifest_accepts_qualified_test_functions(self) -> None:
        # A `#[test]` may carry visibility or function qualifiers; the scan
        # must still attribute its timing_budget call so the serial manifest
        # cannot silently omit it.
        for qualifier in (
            "pub ",
            "pub(crate) ",
            "async ",
            "unsafe ",
            "const ",
            "pub async ",
            "pub(crate) const unsafe ",
        ):
            with self.subTest(qualifier=qualifier):
                source = (
                    "#[test]\n"
                    f"{qualifier}fn qualified_budget() {{\n"
                    "    assert!(elapsed <= timing_budget(50));\n"
                    "}\n"
                )
                names, unowned = timing_budget_test_names(source, "reader::tests")
                self.assertEqual(unowned, [])
                self.assertEqual(names, {"reader::tests::qualified_budget"})

    def test_real_os_watcher_e2e_requires_one_matching_test(self) -> None:
        offscreen = job_block(self.workflow, "debug-offscreen")
        watcher = step_block(offscreen, "Exercise the real OS watcher end to end")
        commands = command_text(watcher)
        self.assertIn("runs-on: macos-15", offscreen)
        self.assertTrue(any(f"test_name={WATCHER_TEST}" in command for command in commands))
        self.assertTrue(any("--ignored --exact --nocapture" in command for command in commands))
        self.assertTrue(
            any("test result: ok\\. 1 passed" in command for command in commands)
        )
        package = job_block(self.workflow, "package")
        self.assertFalse(any("--ignored" in command for command in command_text(package)))

    def test_real_os_watcher_e2e_covers_linux_and_windows(self) -> None:
        watcher = job_block(self.workflow, "watcher-e2e")
        commands = command_text(watcher)
        self.assertIn("os: ubuntu-22.04", watcher)
        self.assertIn("os: windows-2022", watcher)
        self.assertTrue(any(f"test_name={WATCHER_TEST}" in command for command in commands))
        self.assertTrue(any("--ignored --exact --nocapture" in command for command in commands))
        self.assertTrue(
            any("test result: ok\\. 1 passed" in command for command in commands)
        )
        self.assertIn("if: runner.os == 'Linux'", watcher)

    def test_manual_dispatch_without_mirror_only_fails_explicitly(self) -> None:
        release = (WORKFLOWS / "native-release.yml").read_text(encoding="utf-8")
        # A workflow_dispatch with mirror_only=false cannot run validate,
        # safety-gates, package, sign, publish, or mirror-gitee. Without an
        # explicit failing job the whole run would report success while doing
        # nothing, so the dispatch form must be unambiguous.
        reject = job_block(release, "reject-unsupported-dispatch")
        self.assertIn("github.event_name == 'workflow_dispatch'", reject)
        self.assertIn("!inputs.mirror_only", reject)
        # A dispatch from a non-default branch with mirror_only=true also
        # leaves every downstream guard false, so reject that too.
        self.assertIn("github.ref_type != 'tag'", reject)
        self.assertIn("default_branch", reject)
        # A fork (or a renamed repository) also fails every downstream `if`.
        self.assertIn("github.repository != 'Jacksonary/inkling'", reject)
        self.assertIn("exit 1", reject)
        self.assertIn("mirror_only=true", reject)
        validate = job_block(release, "validate")
        self.assertIn("inputs.mirror_only", validate)
        # The rejecting job runs for the ambiguous dispatch, so the run turns
        # red instead of skipping every job.
        self.assertLess(
            release.index("reject-unsupported-dispatch"),
            release.index("validate:"),
        )

        # A mirror-only dispatch without GITEE_TOKEN would skip every mirror
        # step and still report success. That must fail explicitly.
        mirror = job_block(release, "mirror-gitee")
        token = step_block(mirror, "Check for the optional Gitee token")
        self.assertIn("GITEE_TOKEN", token)
        self.assertIn("GITHUB_EVENT_NAME", token)
        self.assertIn("workflow_dispatch", token)
        self.assertIn("exit 1", token)

    def test_partial_rerun_hint_precedes_artifact_downloads(self) -> None:
        release = (WORKFLOWS / "native-release.yml").read_text(encoding="utf-8")
        # Artifact names contain run_attempt, so a job-level rerun of sign or
        # publish cannot download artifacts from the earlier attempt. The hint
        # must be visible before download-artifact fails, not only in a later
        # stage that never runs.
        for job, download_step in (
            ("sign", "Download all three verified packages"),
            ("publish", "Download this attempt's signed assets"),
        ):
            with self.subTest(job=job):
                block = job_block(release, job)
                hint = step_block(block, "Explain partial-rerun artifact names")
                self.assertIn("Re-run all jobs", hint)
                download = step_block(block, download_step)
                self.assertLess(
                    block.index(hint),
                    block.index(download),
                    "the rerun hint must run before download-artifact",
                )

    def test_tag_release_validate_runs_dependency_and_manifest_gates(self) -> None:
        release = (WORKFLOWS / "native-release.yml").read_text(encoding="utf-8")
        validate = job_block(release, "validate")
        commands = command_text(validate)
        self.assertIn("if: github.event_name == 'push'", validate)
        self.assertTrue(any("cargo audit" in command for command in commands))
        self.assertIn(
            "uses: EmbarkStudios/cargo-deny-action@bb119f768ea239e765aeaef5769558d4f21213aa # v2.1.5",
            validate,
        )
        self.assertIn("command: check", validate)
        for required in (
            "python3 scripts/release-metadata.py source-manifest",
            "git diff --exit-code -- source-manifest.txt",
        ):
            with self.subTest(required=required):
                self.assertTrue(any(required in command for command in commands))
        gates = (
            "cargo audit",
            "python3 scripts/release-metadata.py source-manifest",
        )
        self.assertEqual(
            step_gate_order_problems(
                validate,
                resolve_step="Resolve the release tag",
                gates=gates,
            ),
            [],
        )

        # Negative: moving either gate after Resolve must be reported. The
        # previous character-offset/line-number mix was always true, so this
        # fixture is what proves the invariant is actually enforced.
        resolve = step_block(validate, "Resolve the release tag")
        for name, gate in (
            ("audit", step_block(validate, "Audit locked dependencies")),
            (
                "manifest",
                step_block(
                    validate, "Verify the committed source manifest is current"
                ),
            ),
        ):
            with self.subTest(moved=name):
                reordered = validate.replace(gate, "", 1)
                self.assertNotEqual(reordered, validate)
                reordered = reordered.replace(resolve, resolve + gate, 1)
                problems = step_gate_order_problems(
                    reordered,
                    resolve_step="Resolve the release tag",
                    gates=gates,
                )
                self.assertTrue(
                    any("must run before" in problem for problem in problems),
                    f"moving {name} after Resolve was not reported: {problems}",
                )

    def test_watcher_e2e_matrix_blocks_every_native_build_package(self) -> None:
        watcher = job_block(self.workflow, "watcher-e2e")
        self.assertIn("os: ubuntu-22.04", watcher)
        self.assertIn("os: windows-2022", watcher)
        self.assertIn("fail-fast: false", watcher)

        # The Windows leg also runs the headless Debug subset; otherwise the
        # debug-gated pixel/geometry/a11y and TestAppContext editor tests never
        # execute on Windows.
        windows_debug = step_block(watcher, WINDOWS_DEBUG_TEST_STEP)
        commands = command_text(windows_debug)
        self.assertIn("if: runner.os == 'Windows'", windows_debug)
        self.assertEqual(step_field(windows_debug, "timeout-minutes"), "20")
        self.assertTrue(
            any('--exact --nocapture "$test_name"' in command for command in commands)
        )
        self.assertTrue(
            any("test result: ok\\. 1 passed" in command for command in commands)
        )
        self.assertTrue(any('exit "$status"' in command for command in commands))
        for name in WINDOWS_DEBUG_TESTS:
            self.assertTrue(
                any(name in command for command in commands),
                f"Windows debug subset does not execute {name}",
            )
        self.assertEqual(
            sum(1 for name, _, _ in _step_spans(watcher) if name == WINDOWS_DEBUG_TEST_STEP),
            1,
        )

        package = job_block(self.workflow, "package")
        package_needs = job_needs(package)
        self.assertIn("watcher-e2e", package_needs)
        self.assertIn("needs.watcher-e2e.result == 'success'", package)
        self.assertNotIn("continue-on-error", package)

    def test_tag_release_package_requires_safety_gates(self) -> None:
        release = (WORKFLOWS / "native-release.yml").read_text(encoding="utf-8")
        gates = job_block(release, "safety-gates")
        self.assertIn("needs: validate", gates)
        self.assertIn("if: github.event_name == 'push'", gates)
        self.assertIn("os: macos-15", gates)
        self.assertIn("os: ubuntu-22.04", gates)
        # Windows ReadDirectoryChangesW must be driven on its native runner by
        # the tag path, not only by the separate native-build workflow.
        self.assertIn("os: windows-2022", gates)
        commands = command_text(gates)
        self.assertTrue(any(f"test_name={WATCHER_TEST}" in command for command in commands))
        self.assertTrue(any("--ignored --exact --nocapture" in command for command in commands))
        self.assertTrue(
            any("test result: ok\\. 1 passed" in command for command in commands)
        )

        # Crash recovery must exercise the atomic-write window, not only the
        # completed-write round. Accept a future increase but reject `1`.
        rounds = [
            int(value)
            for command in commands
            for value in re.findall(
                r"crash_recovery_verify\.py --rounds (\d+)", command
            )
        ]
        self.assertTrue(rounds, "safety-gates does not run the crash verifier")
        self.assertGreaterEqual(min(rounds), 3)
        self.assertIn("if: runner.os != 'Windows'", gates)

        # The release package jobs only run the release suite; repeat the full
        # Debug suite on both Unix runners and the two opt-in
        # data-safety/performance probes here.
        debug_step = step_block(gates, "Test the full Debug suite")
        self.assertTrue(
            any("cargo test --locked --bin inkling" in command for command in command_text(debug_step))
        )
        self.assertIn("if: runner.os != 'Windows'", debug_step)
        self.assertNotIn("if: runner.os == 'macOS'", debug_step)

        # Windows skips the full unfiltered suite, but the tag path still runs
        # the headless Debug subset before signing.
        windows_debug = step_block(gates, WINDOWS_DEBUG_TEST_STEP)
        windows_commands = command_text(windows_debug)
        self.assertIn("if: runner.os == 'Windows'", windows_debug)
        self.assertEqual(step_field(windows_debug, "timeout-minutes"), "20")
        self.assertTrue(
            any('--exact --nocapture "$test_name"' in command for command in windows_commands)
        )
        self.assertTrue(
            any("test result: ok\\. 1 passed" in command for command in windows_commands)
        )
        self.assertTrue(any('exit "$status"' in command for command in windows_commands))
        for name in WINDOWS_DEBUG_TESTS:
            self.assertTrue(
                any(name in command for command in windows_commands),
                f"Windows debug subset does not execute {name}",
            )
        self.assertEqual(
            sum(1 for name, _, _ in _step_spans(gates) if name == WINDOWS_DEBUG_TEST_STEP),
            1,
        )
        self.assertTrue(
            any(
                'python3 scripts/check-a11y-coverage.py "$log"' in command
                for command in commands
            )
        )
        self.assertTrue(
            any(
                "--manifest-path tests/qa/writing-harness/Cargo.toml" in command
                for command in commands
            )
        )
        self.assertTrue(any(f"test_name={PERF_TEST}" in command for command in commands))
        self.assertTrue(
            any("cargo test --release --locked --bin inkling" in command for command in commands)
        )
        self.assertTrue(
            any(
                "python3 scripts/check-full-integration.py --quick --perf" in command
                for command in commands
            )
        )

        # The tag safety-gates job compiles the same cold graph as
        # native-build's 90-minute debug-offscreen job, so 75 minutes is too
        # tight to let a tag publish.
        self.assertIn("timeout-minutes: 90", gates)
        self.assertNotIn("timeout-minutes: 75", gates)

        # check-full-integration.py forces an isolated CARGO_HOME and its
        # editor harness resolves metadata offline. Both variables must point
        # at the shared runner cache before the first cargo test.
        cache_step = step_block(gates, "Set the shared Cargo cache directory")
        self.assertIn(
            "CARGO_HOME=%s/cargo-home\\nINKLING_QA_CARGO_HOME=%s/cargo-home",
            cache_step,
        )
        cache_position = step_start(gates, "Set the shared Cargo cache directory")
        self.assertLess(
            cache_position,
            step_start(gates, "Exercise the real OS watcher end to end"),
        )
        self.assertLess(
            cache_position,
            step_start(gates, "Test the full Debug suite"),
        )
        self.assertLess(
            cache_position,
            command_positions(
                gates, "python3 scripts/check-full-integration.py --quick --perf"
            )[0],
        )

        package = job_block(release, "package")
        package_needs = job_needs(package)
        self.assertIn("validate", package_needs)
        # Signing and publication must wait for the crash/watcher/harness gates.
        self.assertIn("safety-gates", package_needs)


    def test_debug_suite_records_observable_a11y_coverage(self) -> None:
        offscreen = job_block(self.workflow, "debug-offscreen")
        offscreen_commands = command_text(offscreen)
        self.assertTrue(
            any('--exact --nocapture "$test_name"' in command for command in offscreen_commands)
        )
        self.assertTrue(
            any(
                'python3 scripts/check-a11y-coverage.py "$log"' in command
                for command in offscreen_commands
            )
        )
        self.assertFalse(any("--require-real-tree" in command for command in offscreen_commands))
        for name in (*A11Y_REQUIRED_TESTS, *A11Y_REAL_TREE_TESTS):
            self.assertTrue(
                any(name in command for command in offscreen_commands),
                f"debug suite does not execute {name}",
            )
        release = (WORKFLOWS / "native-release.yml").read_text(encoding="utf-8")
        gates = job_block(release, "safety-gates")
        gate_commands = command_text(gates)
        self.assertTrue(
            any('--exact --nocapture "$test_name"' in command for command in gate_commands)
        )
        self.assertTrue(
            any(
                'python3 scripts/check-a11y-coverage.py "$log"' in command
                for command in gate_commands
            )
        )
        self.assertFalse(any("--require-real-tree" in command for command in gate_commands))
        for name in (*A11Y_REQUIRED_TESTS, *A11Y_REAL_TREE_TESTS):
            self.assertTrue(
                any(name in command for command in gate_commands),
                f"safety-gates does not execute {name}",
            )
        # The old claim that release test binaries lack GPUI selectors is
        # false: editor_offscreen is cfg(test) and compiles in both profiles.
        self.assertNotIn("compiled out of the release test binary", self.workflow)

    def test_declared_font_runner_fails_on_font_skip(self) -> None:
        # The Linux watcher/safety-gates legs install fonts-noto-cjk and
        # fontconfig, so they declare a usable CJK face. They reuse the Debug
        # test binary (which contains the debug-gated required a11y test) and
        # must run the font transcript with --fail-on-font-skip; a skip there
        # is a regression, not a hosted-image limitation.
        release = (WORKFLOWS / "native-release.yml").read_text(encoding="utf-8")
        for workflow, job_name in (
            (self.workflow, "watcher-e2e"),
            (release, "safety-gates"),
        ):
            job = job_block(workflow, job_name)
            with self.subTest(job=job_name):
                self.assertTrue(
                    any("fonts-noto-cjk" in command for command in command_text(job))
                )
                self.assertTrue(
                    any("fontconfig" in command for command in command_text(job))
                )
                step = step_block(
                    job, "Record PDF font coverage with the installed CJK face"
                )
                commands = command_text(step)
                self.assertEqual(step_field(step, "if"), "runner.os == 'Linux'")
                self.assertTrue(
                    any(
                        "cargo test --locked --bin inkling -- --nocapture rendering::font::"
                        in command
                        for command in commands
                    )
                )
                self.assertTrue(
                    any("python3 scripts/check-a11y-coverage.py" in command for command in commands)
                )
                self.assertTrue(any("--font-log" in command for command in commands))
                self.assertTrue(any("--fail-on-font-skip" in command for command in commands))
                self.assertTrue(any("--font-platform linux" in command for command in commands))
                self.assertTrue(any('exit "$status"' in command for command in commands))
                for name in A11Y_REQUIRED_TESTS:
                    self.assertTrue(
                        any(name in command for command in commands),
                        f"font step does not execute {name}",
                    )
                self.assertFalse(any("|| true" in command for command in commands))

    def test_a11y_coverage_step_propagates_required_failures_only(self) -> None:
        release = (WORKFLOWS / "native-release.yml").read_text(encoding="utf-8")
        steps = {
            "native-build": step_block(
                job_block(self.workflow, "debug-offscreen"),
                "Record a11y production-property and real-tree coverage",
            ),
            "native-release": step_block(
                job_block(release, "safety-gates"),
                "Record a11y production-property and real-tree coverage",
            ),
        }
        for workflow, step in steps.items():
            with self.subTest(workflow=workflow):
                self.assertEqual(a11y_gate_propagation_problems(step), [])
                self.assertNotIn("--require-real-tree", step)

        # Negative examples: each broken propagation pattern must be detected
        # so this meta-test cannot silently rot with the workflow.
        broken = [
            (
                "missing-capture",
                "python3 scripts/check-a11y-coverage.py \"$log\"\n",
                "coverage checker exit status is not captured",
            ),
            (
                "missing-exit",
                "cargo test --bin inkling || status=$?\n"
                "cargo test --bin inkling || true\n"
                "python3 scripts/check-a11y-coverage.py \"$log\" || status=$?\n",
                "captured status is not returned with exit",
            ),
            (
                "real-tree-not-informational",
                "cargo test --bin inkling || status=$?\n"
                "python3 scripts/check-a11y-coverage.py \"$log\" || status=$?\n"
                'exit "$status"\n',
                "real-tree tests are not isolated as informational",
            ),
            (
                "commented-propagation",
                "cargo test --bin inkling -- --exact "
                + A11Y_REQUIRED_TESTS[0]
                + "\n"
                "python3 scripts/check-a11y-coverage.py \"$log\"\n"
                "# cargo test --bin inkling || status=$?\n"
                "# cargo test --bin inkling || true\n"
                "# python3 scripts/check-a11y-coverage.py \"$log\" || status=$?\n"
                '# exit "$status"\n',
                "coverage checker exit status is not captured",
            ),
        ]
        for name, step, expected in broken:
            with self.subTest(negative=name):
                self.assertIn(expected, a11y_gate_propagation_problems(step))

    def test_tag_release_runs_the_python_39_release_script_floor(self) -> None:
        release = (WORKFLOWS / "native-release.yml").read_text(encoding="utf-8")
        validate = job_block(release, "validate")
        # validate must not inherit the runner's python3; pin 3.12 and install
        # a real 3.9 for test_python39_* instead of silently skipping it.
        self.assertIn(
            "uses: actions/setup-python@a26af69be951a213d495a4c3e4e4022e16d87065 # v5.6.0",
            validate,
        )
        self.assertIn("python-version: '3.12'", validate)
        self.assertIn("python-version: '3.9'", validate)
        self.assertIn("id: python39", validate)
        self.assertIn(
            "INKLING_PYTHON39: ${{ steps.python39.outputs.python-path }}",
            validate,
        )
        self.assertTrue(
            any(
                "python3 -m unittest discover -s tests/qa" in command
                for command in command_text(validate)
            )
        )

        # The macOS safety-gates leg repeats the whole QA suite with the system
        # 3.9 interpreter, so a tag cannot publish a 3.10+ syntax regression.
        gates = job_block(release, "safety-gates")
        self.assertIn("if: runner.os == 'macOS'", gates)
        self.assertIn("INKLING_PYTHON39: /usr/bin/python3", gates)
        self.assertTrue(
            any(
                "python3 -m unittest discover -s tests/qa" in command
                for command in command_text(gates)
            )
        )

    def test_debug_offscreen_timeout_covers_cold_release_compiles(self) -> None:
        offscreen = job_block(self.workflow, "debug-offscreen")
        self.assertIn("timeout-minutes: 90", offscreen)
        self.assertNotIn("timeout-minutes: 60", offscreen)

    def test_exports_only_step_builds_before_freshness_gate(self) -> None:
        package = job_block(self.workflow, "package")
        build = step_block(package, "Build the single release binary")
        record = step_block(package, RECORD_IDENTITY_STEP)
        exports = step_block(package, "Verify full CLI export suite")
        self.assertIn(BUILD_COMMAND, step_run_commands(build))
        self.assertLess(package.index(build), package.index(record))
        self.assertLess(package.index(record), package.index(exports))

        # The tag path must keep the same ordering; it already recorded the
        # identity before this gate became strict.
        release = (WORKFLOWS / "native-release.yml").read_text(encoding="utf-8")
        release_package = job_block(release, "package")
        release_build = step_block(
            release_package, "Test release and build the binary to distribute"
        )
        release_record = step_block(release_package, RECORD_IDENTITY_STEP)
        release_exports = step_block(
            release_package, "Exercise packaged export formats"
        )
        self.assertIn(BUILD_COMMAND, step_run_commands(release_build))
        self.assertLess(
            release_package.index(release_build),
            release_package.index(release_record),
        )
        self.assertLess(
            release_package.index(release_record),
            release_package.index(release_exports),
        )

    def test_exports_only_requires_a_recorded_build_identity(self) -> None:
        workflows = {
            "native-build.yml": self.workflow,
            "native-release.yml": (
                WORKFLOWS / "native-release.yml"
            ).read_text(encoding="utf-8"),
        }
        for name, job, build_step, exports_step in EXPORTS_FRESHNESS_SITES:
            with self.subTest(workflow=name):
                self.assertEqual(
                    exports_freshness_problems(
                        workflows[name], job, build_step, exports_step
                    ),
                    [],
                )

        # Negative: deleting the record step must be reported. Without it the
        # strict exports-only gate fails on every push/PR because the build
        # identity is missing.
        build_step = "Build the single release binary"
        exports_step = "Verify full CLI export suite"
        deleted = self.workflow.replace(
            step_block(self.workflow, RECORD_IDENTITY_STEP), "", 1
        )
        self.assertNotEqual(deleted, self.workflow)
        self.assertIn(
            "record-build-identity step is missing",
            exports_freshness_problems(
                deleted, "package", build_step, exports_step
            ),
        )

        # Negative: a commented-out `cargo build` must be reported even though
        # the step and the command text are still present.
        disabled_build = self.workflow.replace(
            "        run: cargo build --release --locked --bin inkling",
            "        run: |\n"
            "          # cargo build --release --locked --bin inkling\n"
            "          true",
            1,
        )
        self.assertNotEqual(disabled_build, self.workflow)
        self.assertIn(
            "build step does not run cargo build",
            exports_freshness_problems(
                disabled_build, "package", build_step, exports_step
            ),
        )

        # Negative: moving the record step after the exports gate must also be
        # reported; a recorded identity only helps if it exists before the
        # freshness check runs.
        record = step_block(self.workflow, RECORD_IDENTITY_STEP)
        exports = step_block(deleted, exports_step)
        reordered = deleted.replace(exports, exports + record, 1)
        self.assertIn(
            "expected build < record-build-identity < exports-only order",
            exports_freshness_problems(
                reordered, "package", build_step, exports_step
            ),
        )

        # Negative: commenting out the command (or the `if` guard) must not
        # satisfy the structured step parser. A pure substring check used to
        # accept both of these disabled forms.
        inactive = self.workflow.replace(
            "        run: python3 scripts/check-full-integration.py --record-build-identity",
            "        run: |\n"
            "          # python3 scripts/check-full-integration.py --record-build-identity\n"
            "          true",
            1,
        )
        self.assertNotEqual(inactive, self.workflow)
        self.assertIn(
            "record step does not run --record-build-identity",
            exports_freshness_problems(
                inactive, "package", build_step, exports_step
            ),
        )
        unguarded = self.workflow.replace(
            "        if: runner.os == 'macOS'\n"
            "        shell: bash\n"
            "        run: python3 scripts/check-full-integration.py --record-build-identity",
            "        # if: runner.os == 'macOS'\n"
            "        shell: bash\n"
            "        run: python3 scripts/check-full-integration.py --record-build-identity",
            1,
        )
        self.assertNotEqual(unguarded, self.workflow)
        self.assertIn(
            "record step is not limited to the macOS export job",
            exports_freshness_problems(
                unguarded, "package", build_step, exports_step
            ),
        )


class IgnoredTestSourceTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.qa = load_qa_module()

    def test_watcher_and_performance_tests_remain_present_and_ignored(self) -> None:
        watcher = (ROOT / "src" / "app" / "workspace_watch.rs").read_text(encoding="utf-8")
        self.assertEqual(
            required_ignored_test_problems(
                watcher,
                "real_watcher_reports_create_write_and_delete",
                "requires OS filesystem notifications",
            ),
            [],
        )
        # The test module itself must stay discoverable. `#[cfg(test)]` is the
        # legitimate gate; any other cfg could compile the required test out.
        self.assertEqual(
            rust_module_gate_problems(
                watcher,
                "tests",
                allowed_cfg=frozenset({"#[cfg(test)]"}),
            ),
            [],
        )
        self.assertEqual(
            rust_module_gate_problems(
                (ROOT / "src" / "app.rs").read_text(encoding="utf-8"),
                "workspace_watch",
            ),
            [],
        )

        # The helper uses the test-only path; it must not carry #[ignore], or
        # libtest would report it as a skipped test instead of a helper.
        helper_pattern = re.compile(
            r"(?m)^[ \t]*(?:pub(?:\([^)]*\))?\s+)?fn\s+wait_for_dirty\s*\("
        )
        parsed_helper = rust_item_attributes(watcher, helper_pattern)
        self.assertIsNotNone(parsed_helper, "wait_for_dirty helper is missing")
        helper_attributes = parsed_helper[1]
        self.assertFalse(
            any(
                attribute == "#[test]" or attribute.startswith("#[ignore")
                for attribute in helper_attributes
            ),
            "the watcher helper must not be collected as an ignored test",
        )

        blocks = (ROOT / "src" / "editor" / "blocks.rs").read_text(encoding="utf-8")
        self.assertEqual(
            required_ignored_test_problems(
                blocks,
                "large_document_index_performance",
                "release performance smoke test",
            ),
            [],
        )
        self.assertEqual(
            rust_module_gate_problems(
                blocks,
                "tests",
                allowed_cfg=frozenset({"#[cfg(test)]"}),
            ),
            [],
        )
        self.assertEqual(
            rust_module_gate_problems(
                (ROOT / "src" / "editor.rs").read_text(encoding="utf-8"),
                "blocks",
            ),
            [],
        )
        # The smoke is a release-performance gate; do not let the old 15 s
        # debug-era ceiling silently return. Parse only the smoke's own body so
        # comments or helper functions elsewhere in blocks.rs cannot satisfy
        # (or fail) this check.
        self.assertEqual(performance_ceiling_problems(blocks), [])
        # Negative fixtures: a stale ceiling in the body, and a comment that
        # spells the release expression while the code uses another ceiling.
        self.assertIn(
            "Debug-era 15 s ceiling",
            performance_ceiling_problems(
                "fn large_document_index_performance() {\n"
                "    let ceiling = Duration::from_secs(15);\n"
                "}\n"
            )[0],
        )
        self.assertTrue(
            performance_ceiling_problems(
                "fn large_document_index_performance() {\n"
                "    // Duration::from_secs(if mebibyte == 1 { 2 } else { 4 })\n"
                "    let ceiling = Duration::from_secs(15);\n"
                "}\n"
            )
        )
        # The accepted expression only in a comment outside the function does
        # not satisfy the gate.
        self.assertEqual(
            performance_ceiling_problems(
                "// Duration::from_secs(15)\n"
                "fn large_document_index_performance() {\n"
                "    let ceiling = Duration::from_secs(if mebibyte == 1 { 2 } else { 4 });\n"
                "}\n"
            ),
            [],
        )

    def test_ignored_test_meta_parser_rejects_discovery_bypasses(self) -> None:
        base = '#[test]\n#[ignore = "requires OS filesystem notifications"]\nfn required() {}\n'
        self.assertEqual(
            required_ignored_test_problems(
                base, "required", "requires OS filesystem notifications"
            ),
            [],
        )
        # Attribute order is semantically irrelevant; the parser accepts both
        # orders but still requires both attributes.
        reordered = (
            '#[ignore = "requires OS filesystem notifications"]\n'
            "#[test]\nfn required() {}\n"
        )
        self.assertEqual(
            required_ignored_test_problems(
                reordered, "required", "requires OS filesystem notifications"
            ),
            [],
        )
        for name, source, expected in (
            (
                "cfg-any-before-test",
                '#[cfg(any())]\n#[test]\n#[ignore = "requires OS filesystem notifications"]\n'
                "fn required() {}\n",
                "gated",
            ),
            (
                "cfg-any-after-test",
                '#[test]\n#[ignore = "requires OS filesystem notifications"]\n'
                "#[cfg(any())]\nfn required() {}\n",
                "gated",
            ),
            (
                "missing-ignore",
                "#[test]\nfn required() {}\n",
                "exactly one #[ignore]",
            ),
            (
                "attribute-on-neighbour",
                '#[test]\n#[ignore = "requires OS filesystem notifications"]\n'
                "fn other() {}\nfn required() {}\n",
                "exactly one #[ignore]",
            ),
        ):
            with self.subTest(variant=name):
                problems = required_ignored_test_problems(
                    source, "required", "requires OS filesystem notifications"
                )
                self.assertTrue(
                    any(expected in problem for problem in problems),
                    f"{expected!r} not found in {problems}",
                )

        self.assertEqual(
            rust_module_gate_problems(
                "#[cfg(test)]\nmod tests {}\n",
                "tests",
                allowed_cfg=frozenset({"#[cfg(test)]"}),
            ),
            [],
        )
        self.assertTrue(
            rust_module_gate_problems(
                "#[cfg(any())]\nmod tests {}\n",
                "tests",
                allowed_cfg=frozenset({"#[cfg(test)]"}),
            )
        )
        self.assertTrue(
            rust_module_gate_problems(
                '#[cfg(not(target_os = "linux"))]\nmod blocks;\n',
                "blocks",
            )
        )

        # A required item can be compiled out by an enclosing module even when
        # its own attributes are valid. Parse the whole module chain, not only
        # the item declaration.
        wrapped_test = (
            "#[cfg(any())]\n"
            "mod wrapper {\n"
            "    #[test]\n"
            '    #[ignore = "requires OS filesystem notifications"]\n'
            "    fn required() {}\n"
            "}\n"
        )
        self.assertTrue(
            any(
                "enclosing module wrapper is gated" in problem
                for problem in required_ignored_test_problems(
                    wrapped_test,
                    "required",
                    "requires OS filesystem notifications",
                )
            )
        )
        wrapped_module = (
            "#[cfg(any())]\n"
            "mod wrapper {\n"
            "    #[cfg(test)]\n"
            "    mod tests {}\n"
            "}\n"
        )
        self.assertTrue(
            any(
                "enclosing module wrapper is gated" in problem
                for problem in rust_module_gate_problems(
                    wrapped_module,
                    "tests",
                    allowed_cfg=frozenset({"#[cfg(test)]"}),
                )
            )
        )
        # Attributes on the same line as the module declaration gate the module
        # just as effectively; a line-based attribute walk must not miss them.
        same_line_wrapped_test = (
            "#[cfg(any())] mod wrapper {\n"
            "    #[test]\n"
            '    #[ignore = "requires OS filesystem notifications"]\n'
            "    fn required() {}\n"
            "}\n"
        )
        self.assertTrue(
            any(
                "enclosing module wrapper is gated" in problem
                for problem in required_ignored_test_problems(
                    same_line_wrapped_test,
                    "required",
                    "requires OS filesystem notifications",
                )
            )
        )
        self.assertTrue(
            any(
                "gated by #[cfg(any())]" in problem
                for problem in rust_module_gate_problems(
                    "#[cfg(any())] mod tests {}\n",
                    "tests",
                    allowed_cfg=frozenset({"#[cfg(test)]"}),
                )
            )
        )
        self.assertEqual(
            rust_module_gate_problems(
                "#[cfg(test)] mod tests {}\n",
                "tests",
                allowed_cfg=frozenset({"#[cfg(test)]"}),
            ),
            [],
        )

        # A trailing line comment must not hide the cfg gate, and a multi-line
        # attribute must still count as an attribute rather than as an
        # unrecognized code line.
        for name, source in (
            (
                "trailing-comment",
                "#[cfg(any())] // keep the module compiled out\n"
                "#[test]\n"
                '#[ignore = "requires OS filesystem notifications"]\n'
                "fn required() {}\n",
            ),
            (
                "multiline",
                "#[cfg(\n    any()\n)]\n"
                "#[test]\n"
                '#[ignore = "requires OS filesystem notifications"]\n'
                "fn required() {}\n",
            ),
        ):
            with self.subTest(attribute=name):
                self.assertTrue(
                    any(
                        "gated" in problem
                        for problem in required_ignored_test_problems(
                            source,
                            "required",
                            "requires OS filesystem notifications",
                        )
                    )
                )
        for name, source in (
            (
                "trailing-comment",
                "#[cfg(any())] // keep the module compiled out\n"
                "mod tests {}\n",
            ),
            (
                "multiline",
                "#[cfg(\n    any()\n)]\nmod tests {}\n",
            ),
        ):
            with self.subTest(module_gate=name):
                self.assertTrue(
                    any(
                        "gated by #[cfg" in problem
                        for problem in rust_module_gate_problems(
                            source,
                            "tests",
                            allowed_cfg=frozenset({"#[cfg(test)]"}),
                        )
                    )
                )
        # The allowed `#[cfg(test)]` still passes when it carries a comment or
        # spans lines: gate detection must not reject the legitimate form.
        for source in (
            "#[cfg(test)] // legitimate test-only module\nmod tests {}\n",
            "#[cfg(\n    test\n)]\nmod tests {}\n",
        ):
            with self.subTest(allowed_cfg=source):
                self.assertEqual(
                    rust_module_gate_problems(
                        source,
                        "tests",
                        allowed_cfg=frozenset({"#[cfg(test)]"}),
                    ),
                    [],
                )
        # The legitimate `#[cfg(test)]` test module must still satisfy both
        # gates when no other module gates it.
        self.assertEqual(
            required_ignored_test_problems(
                "#[cfg(test)]\nmod tests {\n"
                "    #[test]\n"
                '    #[ignore = "requires OS filesystem notifications"]\n'
                "    fn required() {}\n"
                "}\n",
                "required",
                "requires OS filesystem notifications",
            ),
            [],
        )

    def test_debug_only_menu_copy_keeps_release_executable_selection_assertions(self) -> None:
        source = (ROOT / "src" / "editor" / "input_tests.rs").read_text(encoding="utf-8")
        release_name = "fn n8_native_copy_selection_preserves_source_and_projected_list_numbers("
        menu_name = "fn n8_native_menu_copy_recovers_parsed_prefixes_and_projected_list_numbers("
        self.assertIn(release_name, source)
        self.assertIn(menu_name, source)
        release_start = source.index("#[test]\n" + release_name)
        release_end = source.index("#[test]", release_start + 1)
        release_body = source[release_start:release_end]
        self.assertNotIn("#[cfg(debug_assertions)]", release_body)
        self.assertIn("assert_selection(", release_body)
        menu_start = source.index(menu_name)
        menu_body = self.qa.rust_function_body(source, menu_name)
        self.assertIsNotNone(menu_body, "the menu-copy test body must be balanced")
        self.assertIn("#[cfg(debug_assertions)]", source[menu_start - 80 : menu_start])
        self.assertIn("n8_prose_menu(", menu_body)

    def test_menu_copy_call_is_scoped_to_its_own_function(self) -> None:
        # A call in a later function must not satisfy the menu-copy assertion.
        fixture = (
            "fn n8_native_menu_copy_recovers_parsed_prefixes_and_projected_list_numbers() {\n"
            "    other();\n"
            "}\n"
            "fn n8_native_copy_selection_preserves_source_and_projected_list_numbers() {\n"
            "    n8_prose_menu(&view, cx, 0);\n"
            "}\n"
        )
        body = self.qa.rust_function_body(
            fixture,
            "fn n8_native_menu_copy_recovers_parsed_prefixes_and_projected_list_numbers(",
        )
        self.assertIsNotNone(body)
        self.assertNotIn("n8_prose_menu(", body)


class WorkflowActionPinTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.workflows = {
            path.name: path.read_text(encoding="utf-8")
            for path in workflow_files()
        }

    def test_every_workflow_is_scanned(self) -> None:
        for name in ("native-build.yml", "native-release.yml", "security.yml"):
            with self.subTest(workflow=name):
                self.assertIn(name, self.workflows)
        # Both directions: the collector must see every file on disk, and the
        # directory listing must not contain a file the collector missed.
        listing = workflow_names()
        self.assertEqual(set(self.workflows), listing)
        self.assertEqual(
            {path.name for path in workflow_files()}, listing
        )
        self.assertEqual(listing, set(self.workflows))

    def test_security_workflow_uses_supported_audit_arguments(self) -> None:
        security = self.workflows["security.yml"]
        self.assertIn("run: cargo audit", security)
        self.assertNotIn("cargo audit --locked", security)

    def test_every_remote_action_is_pinned_to_a_full_commit_sha(self) -> None:
        seen = set()
        for name, text in self.workflows.items():
            with self.subTest(workflow=name):
                self.assertEqual(action_pin_problems(text), [])
            for match in ACTION_LINE.finditer(text):
                ref = match.group("ref")
                if not ref.startswith("./"):
                    seen.add(ref.split("@", 1)[0])
        self.assertLessEqual(set(REVIEWED_ACTIONS), seen)

    def test_reviewed_actions_keep_their_exact_pins_across_workflows(self) -> None:
        for name, text in self.workflows.items():
            for match in ACTION_LINE.finditer(text):
                ref = match.group("ref")
                action = ref.split("@", 1)[0]
                if action not in REVIEWED_ACTIONS:
                    continue
                sha, version = REVIEWED_ACTIONS[action]
                with self.subTest(workflow=name, action=action):
                    self.assertEqual(ref, f"{action}@{sha}")
                    self.assertEqual(match.group("version"), version)

    def test_dependabot_tracks_cargo_and_github_actions(self) -> None:
        config = (ROOT / ".github" / "dependabot.yml").read_text(encoding="utf-8")
        self.assertIn("package-ecosystem: cargo", config)
        self.assertIn("package-ecosystem: github-actions", config)
        self.assertEqual(config.count("interval: weekly"), 2)


class WorkflowDiscoveryTests(unittest.TestCase):
    def test_yaml_extension_is_collected_and_guarded(self) -> None:
        # A workflow renamed to `.yaml` must not silently bypass the silent
        # failure or action-pin gates. Use a disposable directory so the
        # fixture cannot pollute the real workflow tree.
        fixture_yaml = (
            "name: broken\n"
            "on: push\n"
            "jobs:\n"
            "  lint:\n"
            "    runs-on: ubuntu-24.04\n"
            "    steps:\n"
            "      - name: Lint\n"
            "        run: |\n"
            "          cargo clippy || true\n"
            "      - uses: actions/checkout@v4\n"
        )
        with tempfile.TemporaryDirectory() as raw:
            directory = Path(raw)
            (directory / "ci.yml").write_text(
                "name: ci\non: push\njobs:\n  lint:\n"
                "    runs-on: ubuntu-24.04\n    steps:\n"
                "      - name: Lint\n        run: cargo fmt --check\n",
                encoding="utf-8",
            )
            (directory / "release.yaml").write_text(fixture_yaml, encoding="utf-8")
            (directory / "notes.txt").write_text(
                "run: cargo test || true\n", encoding="utf-8"
            )

            collected = {path.name for path in workflow_files(directory)}
            listing = workflow_names(directory)
            self.assertEqual(collected, {"ci.yml", "release.yaml"})
            self.assertEqual(collected, listing)
            self.assertEqual(listing, collected)

            self.assertIn(
                "|| true in unapproved step: Lint",
                silent_failure_problems(fixture_yaml, {}),
            )
            pin_problems = action_pin_problems(fixture_yaml)
            self.assertTrue(pin_problems)
            self.assertTrue(
                any("not pinned to a full commit SHA" in problem for problem in pin_problems)
            )


class StaticFunctionBodyTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.qa = load_qa_module()

    def test_selection_range_body_stops_at_its_own_closing_brace(self) -> None:
        source = (ROOT / "src" / "editor.rs").read_text(encoding="utf-8")
        body = self.qa.rust_function_body(source, "fn selection_range(")
        self.assertIsNotNone(body)
        self.assertIn("active_source_range()", body)
        self.assertNotIn("navigation_selection", body)

    def test_rust_function_body_ignores_strings_comments_and_nested_blocks(self) -> None:
        fixture = (
            "fn sample() {\n"
            '    let literal = "}";\n'
            "    // } comment brace\n"
            "    /* } block brace */\n"
            "    if true { call(); }\n"
            "}\n"
            "fn after() {}\n"
        )
        body = self.qa.rust_function_body(fixture, "fn sample(")
        self.assertIsNotNone(body)
        self.assertIn("if true", body)
        self.assertNotIn("fn after", body)
        self.assertIsNone(self.qa.rust_function_body(fixture, "fn missing("))
        self.assertIsNone(self.qa.rust_function_body("fn broken() { if true {", "fn broken("))


def load_crash_verify_module():
    path = ROOT / "tests" / "qa" / "workspace-harness" / "crash_recovery_verify.py"
    return load_module("inkling_crash_recovery_verify", path)


class CrashRecoveryIsolatedEnvTests(unittest.TestCase):
    """The child sandbox must keep a usable Rust toolchain and crate cache."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.verify = load_crash_verify_module()

    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.base = Path(self.temporary.name)
        self.root = self.base / "sandbox"

    def tearDown(self) -> None:
        self.temporary.cleanup()

    def test_missing_toolchain_homes_fall_back_to_the_original_home(self) -> None:
        # A GitHub Linux runner exports neither RUSTUP_HOME nor CARGO_HOME.
        # Overriding HOME alone would leave rustup searching the disposable
        # sandbox for toolchains, so both must be derived from the original,
        # pre-override HOME.
        fake_home = self.base / "fake-home"
        (fake_home / ".rustup").mkdir(parents=True)
        (fake_home / ".cargo").mkdir()
        with mock.patch.dict(os.environ, {"HOME": str(fake_home)}, clear=True):
            env = self.verify.isolated_env(self.root)
        self.assertEqual(env["HOME"], str(self.root / "home"))
        self.assertEqual(env["RUSTUP_HOME"], str(fake_home / ".rustup"))
        self.assertEqual(env["CARGO_HOME"], str(fake_home / ".cargo"))

    def test_configured_toolchain_homes_are_preserved(self) -> None:
        fake_home = self.base / "fake-home"
        fake_home.mkdir()
        configured = {
            "HOME": str(fake_home),
            "RUSTUP_HOME": str(self.base / "custom-rustup"),
            "CARGO_HOME": str(self.base / "custom-cargo"),
        }
        with mock.patch.dict(os.environ, configured, clear=True):
            env = self.verify.isolated_env(self.root)
        self.assertEqual(env["RUSTUP_HOME"], configured["RUSTUP_HOME"])
        self.assertEqual(env["CARGO_HOME"], configured["CARGO_HOME"])
        # HOME itself is still isolated to the round's disposable directory.
        self.assertEqual(env["HOME"], str(self.root / "home"))

    def test_absent_original_toolchain_directories_stay_unset(self) -> None:
        # A missing original ~/.rustup or ~/.cargo must not be turned into a
        # bogus RUSTUP_HOME/CARGO_HOME: rustup reports the same misleading
        # "no default toolchain" error for a nonexistent home.
        fake_home = self.base / "fake-home"
        fake_home.mkdir()
        with mock.patch.dict(os.environ, {"HOME": str(fake_home)}, clear=True):
            env = self.verify.isolated_env(self.root)
        self.assertNotIn("RUSTUP_HOME", env)
        self.assertNotIn("CARGO_HOME", env)


@unittest.skipUnless(
    sys.platform.startswith(("darwin", "linux")),
    "the verifier relies on POSIX SIGKILL",
)
class CrashRecoveryInPlaceConfirmationTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.verify = load_crash_verify_module()

    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.root = Path(self.temporary.name)
        self.state = self.root / "state"
        self.state.mkdir()
        self.target = self.state / self.verify.RECOVERY_FILE
        self.target.write_bytes(b"old!")
        self.old_size = self.target.stat().st_size
        self.old_identity = self.verify.stat_identity(self.target)
        self.ready = self.root / "write.ready"
        self.done = self.root / "write.done"
        self.nonce = f"test-{time.time_ns()}"
        self.child = subprocess.Popen(
            [sys.executable, "-c", "import time; time.sleep(60)"],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )
        self.ready.write_text(
            f"protocol={self.verify.DRAFT_FIXTURE_NONCE}\n"
            f"pid={self.child.pid}\n"
            f"nonce={self.nonce}\n"
            "bytes=100\n"
            "phase=pre-write\n",
            encoding="utf-8",
        )

    def tearDown(self) -> None:
        if self.child.poll() is None:
            self.child.kill()
            self.child.wait(timeout=10)
        if self.child.stdout is not None:
            self.child.stdout.close()
        self.temporary.cleanup()

    def _kill(self) -> str:
        return self.verify.kill_during_write(
            self.child,
            self.ready,
            self.done,
            self.state,
            self.old_size,
            self.nonce,
            5.0,
            old_identity=self.old_identity,
            wait_for_completion=False,
        )

    def test_stable_target_with_a_late_done_marker_is_not_an_in_place_write(self) -> None:
        # Atomic rename: a temporary file is moved onto the target (changing
        # its inode), the target stays stable, and the child publishes `done`
        # shortly afterwards. The verifier must wait for that marker instead
        # of killing on the stable size.
        def publish() -> None:
            time.sleep(0.15)
            replacement = self.root / "replacement.tmp"
            replacement.write_bytes(b"new-content")
            os.replace(replacement, self.target)
            time.sleep(0.15)
            self.done.write_text("phase=write-complete\n", encoding="utf-8")

        worker = threading.Thread(target=publish)
        worker.start()
        try:
            phase = self._kill()
        finally:
            worker.join(timeout=5)
        self.assertEqual(phase, "write-complete")
        self.assertEqual(self.child.returncode, -self.verify.signal.SIGKILL)

    def test_a_target_that_keeps_changing_is_an_in_place_write(self) -> None:
        stop = threading.Event()

        def rewrite() -> None:
            size = self.old_size
            while not stop.is_set():
                size += 1
                self.target.write_bytes(b"x" * size)
                time.sleep(0.002)

        worker = threading.Thread(target=rewrite)
        worker.start()
        try:
            phase = self._kill()
        finally:
            stop.set()
            worker.join(timeout=5)
        self.assertEqual(phase, "in-place-target-write")
        self.assertEqual(self.child.returncode, -self.verify.signal.SIGKILL)

    def test_a_single_truncate_then_write_is_an_in_place_write(self) -> None:
        # A degraded `fs::write`-style implementation keeps the target's inode,
        # truncates it to zero, writes the new bytes, and only then publishes
        # `done`. A size change that preserves the inode is deterministic
        # in-place evidence, so the late marker must not turn it into a
        # success.
        observed = threading.Condition()
        stop = threading.Event()
        seen: list[tuple[int, int, int, int]] = []
        original_stat_identity = self.verify.stat_identity

        def recording_stat_identity(path: Path) -> tuple[int, int, int, int]:
            identity = original_stat_identity(path)
            with observed:
                seen.append(identity)
                observed.notify_all()
            return identity

        def publish() -> None:
            # Same inode: `write_bytes` truncates the existing file to zero,
            # then writes the new content.
            self.target.write_bytes(b"new-content")
            # Let the verifier observe the changed target before `done`
            # exists, so this exercises the inode evidence instead of the
            # completion short-circuit.
            with observed:
                observed.wait_for(
                    lambda: stop.is_set() or bool(seen),
                    timeout=5,
                )
            self.done.write_text("phase=write-complete\n", encoding="utf-8")

        self.verify.stat_identity = recording_stat_identity
        worker = threading.Thread(target=publish)
        worker.start()
        try:
            phase = self._kill()
        finally:
            with observed:
                stop.set()
                observed.notify_all()
            worker.join(timeout=5)
            self.verify.stat_identity = original_stat_identity
        self.assertEqual(phase, "in-place-target-write")
        self.assertEqual(self.child.returncode, -self.verify.signal.SIGKILL)

    def test_a_completed_in_place_rewrite_is_still_an_in_place_write(self) -> None:
        # A degraded implementation rewrites the target repeatedly, finishes,
        # and only then publishes `done`. The inode surviving the rewrite is
        # deterministic in-place evidence, so the late marker must not excuse
        # it.
        observed = threading.Condition()
        stop = threading.Event()
        seen: list[tuple[int, int, int, int]] = []
        original_stat_identity = self.verify.stat_identity

        def recording_stat_identity(path: Path) -> tuple[int, int, int, int]:
            identity = original_stat_identity(path)
            with observed:
                seen.append(identity)
                observed.notify_all()
            return identity

        def grow(size: int) -> None:
            with self.target.open("r+b") as handle:
                handle.write(b"x" * size)
                handle.flush()

        def wait_until_observed(size: int, count: int = 1) -> None:
            with observed:
                observed.wait_for(
                    lambda: stop.is_set()
                    or sum(1 for identity in seen if identity[0] == size) >= count,
                    timeout=5,
                )

        def publish() -> None:
            grow(5)
            wait_until_observed(5)
            grow(7)
            wait_until_observed(7)
            grow(9)
            wait_until_observed(9)
            grow(11)
            # Wait for a second observation of the final state so the
            # verifier has finished counting the third change before the
            # marker appears.
            wait_until_observed(11, 2)
            self.done.write_text("phase=write-complete\n", encoding="utf-8")

        self.verify.stat_identity = recording_stat_identity
        worker = threading.Thread(target=publish)
        worker.start()
        try:
            phase = self._kill()
        finally:
            with observed:
                stop.set()
                observed.notify_all()
            worker.join(timeout=5)
            self.verify.stat_identity = original_stat_identity
        self.assertEqual(phase, "in-place-target-write")
        self.assertEqual(self.child.returncode, -self.verify.signal.SIGKILL)


if __name__ == "__main__":
    unittest.main()
