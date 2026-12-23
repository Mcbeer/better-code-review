"""Pre-specified diff selection for the paired experiment. Fixed before any evaluation.

`changed_lines_first` keeps, for one file diff:
- the `--- ` / `+++ ` path lines,
- every `@@` hunk header (hunk boundaries stay visible),
- every original `-` and `+` line, unchanged and in order.
It drops unchanged context lines, `\\ No newline at end of file` markers and Git
metadata (`diff --git`, `index`, mode, rename and similarity lines).
"""

from __future__ import annotations

import re

from .data import lf_lines

_HUNK = re.compile(r"^@@ -\d+(?:,(\d+))? \+\d+(?:,(\d+))? @@")


def changed_lines_first(file_diff: str) -> str:
    kept = [line for _, line in _walk(file_diff)]
    return "\n".join(kept) + "\n" if kept else ""


def count_edits(file_diff: str) -> int:
    """`-`/`+` lines inside hunks, also ones that look like `---`/`+++` headers."""
    return sum(kind == "edit" for kind, _ in _walk(file_diff))


def _walk(file_diff: str):
    """Yield (kind, line) for kept lines; kind is `path`, `hunk` or `edit`."""
    old_left = new_left = 0
    for line in lf_lines(file_diff):
        if old_left > 0 or new_left > 0:
            tag = line[:1]
            if tag == "-":
                old_left -= 1
                yield "edit", line
                continue
            if tag == "+":
                new_left -= 1
                yield "edit", line
                continue
            if tag in (" ", "", "\r"):  # "\r": empty context line of a CRLF diff
                old_left, new_left = old_left - 1, new_left - 1
                continue
            if tag == "\\":
                continue
            old_left = new_left = 0
        hunk = _HUNK.match(line)
        if hunk:
            old_left = int(hunk.group(1) or 1)
            new_left = int(hunk.group(2) or 1)
            yield "hunk", line
        elif line.startswith(("--- ", "+++ ")):
            yield "path", line
