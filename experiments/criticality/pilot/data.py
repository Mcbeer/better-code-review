"""Labelled file-diff cases, grouped by PR or change family, and diff helpers."""

from __future__ import annotations

import difflib
import re
import subprocess
from dataclasses import dataclass
from pathlib import Path

import yaml

LABELS = ("critical", "routine")
SPLITS = ("train", "heldout")
CASES_FILE = Path(__file__).resolve().parent.parent / "data" / "cases.yaml"


@dataclass(frozen=True)
class Case:
    id: str
    group: str
    split: str
    source: str
    label: str
    path: str
    diff: str

    @property
    def critical(self) -> bool:
        return self.label == "critical"


def load_cases(path: Path = CASES_FILE) -> list[Case]:
    with open(path, encoding="utf-8") as f:
        raw = yaml.safe_load(f)
    cases: list[Case] = []
    for group in raw["groups"]:
        if group["split"] not in SPLITS:
            raise ValueError(f"group {group['id']}: bad split {group['split']!r}")
        for item in group["cases"]:
            if item["label"] not in LABELS:
                raise ValueError(f"case {item['id']}: bad label {item['label']!r}")
            path_ = item.get("path") or item["git"]["path"]
            if "git" in item:
                diff = git_file_diff(item["git"]["commit"], path_)
            else:
                diff = synth_diff(path_, item.get("before", ""), item["after"])
            cases.append(
                Case(
                    id=item["id"],
                    group=group["id"],
                    split=group["split"],
                    source=group["source"],
                    label=item["label"],
                    path=path_,
                    diff=diff,
                )
            )
    check_split(cases)
    return cases


def check_split(cases: list[Case]) -> None:
    """Fail on leakage: duplicate ids, or a group, file path or identical change in both splits."""
    ids = [c.id for c in cases]
    if len(ids) != len(set(ids)):
        raise ValueError("duplicate case ids")
    group_splits: dict[str, set[str]] = {}
    for c in cases:
        group_splits.setdefault(c.group, set()).add(c.split)
    crossing = sorted(g for g, s in group_splits.items() if len(s) > 1)
    if crossing:
        raise ValueError(f"groups in both splits: {crossing}")
    paths = {s: {c.path for c in cases if c.split == s} for s in SPLITS}
    shared = sorted(paths["train"] & paths["heldout"])
    if shared:
        raise ValueError(f"file paths in both splits: {shared}")
    bodies = {s: {_changed_lines(c.diff) for c in cases if c.split == s} for s in SPLITS}
    if bodies["train"] & bodies["heldout"]:
        raise ValueError("identical change in train and heldout")
    for s in SPLITS:
        labels = {c.label for c in cases if c.split == s}
        if labels != set(LABELS):
            raise ValueError(f"split {s} needs both labels, has {sorted(labels)}")


def _changed_lines(diff: str) -> str:
    """`-`/`+` lines inside hunks, split on LF only (also ones that look like headers)."""
    from .select import _walk  # local import: select imports this module

    return "\n".join(line for kind, line in _walk(diff) if kind == "edit")


def synth_diff(path: str, before: str, after: str) -> str:
    """Git-style unified diff with correct hunk headers."""
    new = not before
    lines = difflib.unified_diff(
        before.splitlines(keepends=True),
        after.splitlines(keepends=True),
        fromfile="/dev/null" if new else f"a/{path}",
        tofile=f"b/{path}",
        n=3,
    )
    header = f"diff --git a/{path} b/{path}\n" + ("new file mode 100644\n" if new else "")
    return header + "".join(lines)


def git_file_diff(commit: str, path: str) -> str:
    root = subprocess.run(
        ["git", "rev-parse", "--show-toplevel"],
        cwd=Path(__file__).parent, check=True, capture_output=True, text=True,
    ).stdout.strip()
    out = subprocess.run(
        # Pin every option a user's git config could change.
        ["git", "-c", "diff.suppressBlankEmpty=false", "show", "--format=", "--no-color",
         "--no-ext-diff", "--no-textconv", "-U3", "--inter-hunk-context=0",
         "--diff-algorithm=myers", "--src-prefix=a/", "--dst-prefix=b/", commit, "--", path],
        cwd=root, check=True, capture_output=True, text=True,
    ).stdout
    if not out.strip():
        raise ValueError(f"empty diff for {commit}:{path}")
    return out


_HUNK = re.compile(r"^@@ -\d+(?:,(\d+))? \+\d+(?:,(\d+))? @@")


def lf_lines(text: str, keepends: bool = False) -> list[str]:
    """Split on LF only, as Git does. CR, U+2028 and other line breaks stay in the line."""
    lines = text.split("\n")
    tail = lines.pop()  # "" when the text ends with LF
    out = [line + "\n" for line in lines] if keepends else lines
    if tail:
        out.append(tail)
    return out


def split_files(diff: str) -> list[tuple[str, str]]:
    """Split a unified diff into (path, file diff) pairs.

    Hunk bodies are skipped by their header line counts, so a removed `-- x` or an
    added `++ x` line (`--- x`, `+++ x`) never starts a new file.
    """
    lines = lf_lines(diff, keepends=True)
    git_style = any(line.startswith("diff --git ") for line in lines)
    starts: list[int] = []
    old_left = new_left = 0
    for i, line in enumerate(lines):
        if old_left > 0 or new_left > 0:
            tag = line[:1]
            if tag == "-":
                old_left -= 1
                continue
            if tag == "+":
                new_left -= 1
                continue
            if tag in (" ", "\n", "\r"):
                old_left, new_left = old_left - 1, new_left - 1
                continue
            if tag == "\\":
                continue
            old_left = new_left = 0  # malformed hunk: fall back to header detection
        hunk = _HUNK.match(line)
        if hunk:
            old_left = int(hunk.group(1) or 1)
            new_left = int(hunk.group(2) or 1)
        elif git_style:
            if line.startswith("diff --git "):
                starts.append(i)
        elif line.startswith("--- ") and i + 1 < len(lines) and lines[i + 1].startswith("+++ "):
            starts.append(i)
    files = []
    for k, start in enumerate(starts):
        end = starts[k + 1] if k + 1 < len(starts) else len(lines)
        chunk = "".join(lines[start:end])
        files.append((_file_path(chunk), chunk))
    return files


def _file_path(file_diff: str) -> str:
    old = new = None
    lines = lf_lines(file_diff)
    for line in lines:
        if line.startswith("@@"):
            break
        if line.startswith("--- ") and old is None:
            old = _header_path(line[4:])
        elif line.startswith("+++ ") and new is None:
            new = _header_path(line[4:])
            break
    if new and new != "/dev/null":
        return new.removeprefix("b/")
    if old and old != "/dev/null":
        return old.removeprefix("a/")
    head = lines[0].removesuffix("\r")  # Git quotes a CR in a name, so a raw one is a line end
    if not head.startswith("diff --git "):
        return "unknown"
    rest = head[len("diff --git "):]
    if rest.endswith('"') and ' "b/' in rest:
        return _unquote(rest[rest.rfind(' "b/') + 1:])[0].removeprefix("b/")
    return rest.rsplit(" b/", 1)[-1]


def _header_path(raw: str) -> str:
    """Path of a `---`/`+++` line: Git C-quoting decoded, `diff -u` timestamp dropped."""
    raw = raw.rstrip("\r\n")
    if raw.startswith('"'):
        return _unquote(raw)[0]
    # Git ends the name with a tab when it holds a space; trailing spaces are part of it.
    return raw.split("\t", 1)[0]


_ESCAPES = {"a": 7, "b": 8, "t": 9, "n": 10, "v": 11, "f": 12, "r": 13, '"': 34, "\\": 92}


def _unquote(text: str) -> tuple[str, str]:
    """Decode a Git C-quoted string at the start of `text`; return (value, rest)."""
    out = bytearray()
    i = 1
    while i < len(text) and text[i] != '"':
        ch = text[i]
        if ch == "\\" and i + 1 < len(text):
            nxt = text[i + 1]
            if nxt in "01234567":
                out.append(int(text[i + 1:i + 4], 8) & 0xFF)
                i += 4
                continue
            out.append(_ESCAPES.get(nxt, ord(nxt)))
            i += 2
            continue
        out += ch.encode()
        i += 1
    return out.decode("utf-8", "replace"), text[i + 1:]
