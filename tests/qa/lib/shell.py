"""Shared shell-line scanners for the workflow tests.

The two callers need slightly different escaping rules, so this module offers
two explicitly named variants instead of one function with an opaque flag:

``shell_code_for_silent_failure``
    Drops a backslash and the character it escapes. Used when scanning for
    silent failures: the escaped character is data, not an executed operator.

``shell_code_for_structure``
    Keeps the escaped pair. Used when matching shell structure such as
    ``for test_name in \\`` where the backslash is part of the line shape.
"""

from __future__ import annotations

SHELL_WORD_SEPARATORS = frozenset(" \t\n;&|()<>")


def starts_shell_comment(output: list[str]) -> bool:
    """True when a ``#`` at this position begins a shell comment.

    POSIX starts a comment when ``#`` occurs at the beginning of a word, not
    only after whitespace. ``;#``, ``&&#``, and ``|#`` therefore begin
    comments, while ``$#`` and ``foo#bar`` are ordinary word text.
    """

    return not output or output[-1] in SHELL_WORD_SEPARATORS


def _shell_code(line: str, *, keep_escaped_pair: bool) -> str:
    output: list[str] = []
    quote: str | None = None
    index = 0
    while index < len(line):
        char = line[index]
        if quote is not None:
            if char == "\\" and quote == '"':
                index += 2
                continue
            if char == quote:
                output.append(char)
                quote = None
            index += 1
            continue
        if char in {"'", '"'}:
            quote = char
            output.append(char)
            index += 1
            continue
        if char == "\\":
            if index + 1 < len(line):
                if keep_escaped_pair:
                    output.append(char)
                    output.append(line[index + 1])
                index += 2
                continue
            if keep_escaped_pair:
                output.append(char)
            index += 1
            continue
        if char == "#" and starts_shell_comment(output):
            break
        output.append(char)
        index += 1
    return "".join(output)


def shell_code_for_silent_failure(line: str) -> str:
    """Blank quoted text and escaped characters for silent-failure scanning.

    Shell text that only appears inside a quoted echo/printf argument, or in a
    comment, is not an executed silent-failure form and must not be reported.
    The opening and closing quote characters are kept as word markers: POSIX
    starts a comment only when ``#`` begins a word, so ``"x"#note`` is part of
    the same word and the following ``|| true`` must stay visible.
    """

    return _shell_code(line, keep_escaped_pair=False)


def shell_code_for_structure(line: str) -> str:
    """Strip shell quotes and comments for structural matching.

    A commented-out loop body must not classify a required a11y loop as the
    informational real-tree loop (or vice versa). Shell comments start at `#`
    when it begins a word, including directly after `;`, `&&`, and `|`. A
    backslash and the character after it are kept: line-continuation markers
    are part of the structural text.
    """

    return _shell_code(line, keep_escaped_pair=True)
