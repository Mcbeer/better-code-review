"""Blind paired evaluation: prepare -> run -> summary -> (human labels) -> score.

All files live in a private work directory (mode 700, files 600). Labellers see only
`label_sheet.html`: anonymous IDs, file diffs and instructions. Model outputs go to
`outputs.jsonl`; `key.json` maps IDs to sources. Neither is linked from the sheet.
Before labels exist, `summary` reports coverage, disagreements, truncation and timing
only. `score` joins human labels by ID.

Command output never contains item IDs, sources, paths, labels or exception text.
`run` refuses to start unless the process sits in an isolated network namespace.
"""

from __future__ import annotations

import argparse
import contextlib
import csv
import json
import os
import secrets
import socket
import statistics
import subprocess
import sys
import time
from importlib.metadata import version
from io import StringIO
from itertools import combinations
from pathlib import Path
from typing import Callable, Iterable, Sequence

from . import assets
from .data import split_files
from .metrics import summarize
from .select import changed_lines_first, count_edits
from .sheet import render_sheet

ITEMS, KEY, SHEET, TEMPLATE = "items.jsonl", "key.json", "label_sheet.html", "labels_template.csv"
OUTPUTS, META, PUBLIC_LABELS = "outputs.jsonl", "run_meta.json", "labels_public.csv"
LABEL_VALUES = ("critical", "routine", "unsure")
SELECTION = "changed_lines_first"
UNIXCODER_CONTENT_TOKENS = 508  # 512 minus <s>, <encoder-only>, </s>, </s>
ISOLATED_RUN = "unshare --user --map-root-user --net -- <python> -m pilot.blind run ..."


class BlindError(Exception):
    """An error whose message is a fixed text, safe to print."""


# --- private storage ---------------------------------------------------------


def private_dir(path: Path) -> Path:
    os.umask(0o077)
    path.mkdir(mode=0o700, parents=True, exist_ok=True)
    path.chmod(0o700)
    return path


def _write(path: Path, text: str, exclusive: bool = False) -> None:
    """Write a mode-600 file. It is private from creation, never follows a symlink at
    `path`, and with `exclusive` fails (FileExistsError) if `path` exists."""
    flags = os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW | (os.O_EXCL if exclusive else os.O_TRUNC)
    fd = os.open(path, flags, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as f:
        os.fchmod(fd, 0o600)  # an existing file may have had another mode
        f.write(text)


def _read_jsonl(path: Path) -> list[dict]:
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines() if line]


def _jsonl(rows: Iterable[dict]) -> str:
    return "".join(json.dumps(r, sort_keys=True) + "\n" for r in rows)


# --- prepare -----------------------------------------------------------------


def collect(sources: Sequence[tuple[str, str]]) -> tuple[list[dict], dict, int]:
    """Split sources into file items with fresh random IDs, sorted by ID.

    File diffs without `+`/`-` lines in a hunk (binary, mode-only, pure rename) are
    skipped.
    """
    items, key, skipped = [], {}, 0
    for source, diff in sources:
        for path, file_diff in split_files(diff):
            if not count_edits(file_diff):
                skipped += 1
                continue
            item_id = _new_id(key)
            key[item_id] = {"source": source, "path": path}
            items.append({"id": item_id, "diff": file_diff})
    items.sort(key=lambda i: i["id"])
    return items, dict(sorted(key.items())), skipped


def _new_id(taken: dict) -> str:
    while True:
        item_id = f"item-{secrets.token_hex(4)}"
        if item_id not in taken:
            return item_id


def prepare(workdir: Path, sources: Sequence[tuple[str, str]],
            public_labels: dict[str, str] | None = None) -> dict:
    private_dir(workdir)
    if (workdir / ITEMS).exists():
        raise BlindError("work directory already prepared; use a new one")
    items, key, skipped = collect(sources)
    if not items:
        raise BlindError("no file diffs with changed lines")
    _write(workdir / ITEMS, _jsonl(items))
    _write(workdir / KEY, json.dumps(key, indent=2))
    _write(workdir / SHEET, render_sheet(items))
    _write(workdir / TEMPLATE, _labels_csv((i["id"], "", "") for i in items))
    if public_labels is not None:
        rows = ((i, public_labels[k["source"]], "public pilot label")
                for i, k in key.items() if k["source"] in public_labels)
        _write(workdir / PUBLIC_LABELS, _labels_csv(rows))
    return {"items": len(items), "sources": len({s for s, _ in sources}), "skipped_files": skipped}


def _labels_csv(rows: Iterable[tuple[str, str, str]]) -> str:
    out = [["id", "label", "note"], *([a, b, c] for a, b, c in rows)]
    buf = StringIO()
    csv.writer(buf, lineterminator="\n").writerows(out)
    return buf.getvalue()


def read_sources(paths: Sequence[Path]) -> list[tuple[str, str]]:
    files: list[Path] = []
    for p in paths:
        files += sorted(q for q in p.iterdir() if q.suffix in (".diff", ".patch")) if p.is_dir() else [p]
    return [(f.name, f.read_text(encoding="utf-8", errors="replace")) for f in files]


# --- run ---------------------------------------------------------------------

Transform = Callable[[str], str]
VARIANTS: dict[str, Transform] = {"baseline": lambda d: d, "selection": changed_lines_first}


def run_items(items: Sequence[dict], arms: Sequence[tuple[object, Sequence[str]]]) -> list[dict]:
    """Score items. One arm object serves all its variants, so they share head and threshold."""
    rows = []
    for item in items:
        row: dict = {"id": item["id"]}
        for arm, variants in arms:
            row[arm.name] = {}
            for variant in variants:
                text = VARIANTS[variant](item["diff"])
                t = time.perf_counter()
                try:
                    score, info = arm.score(_item_path(item["diff"]), text)
                    cell = {"score": score, "high": arm.high(score), **info}
                except (subprocess.CalledProcessError, ValueError, KeyError) as err:
                    cell = {"error": type(err).__name__}
                cell["ms"] = round((time.perf_counter() - t) * 1000, 1)
                row[arm.name][variant] = cell
        rows.append(row)
    return rows


def _item_path(file_diff: str) -> str:
    return split_files(file_diff)[0][0]


def network_isolated(net: Path = Path("/proc/net"), ifnames=socket.if_nameindex) -> bool:
    """True only if loopback is the sole interface and every IPv4/IPv6 route uses it.

    That holds in a fresh network namespace (`unshare --net`), whose only routes are
    IPv6 reject entries on `lo`. Any doubt is False.
    """
    try:
        names = {name for _, name in ifnames()}
        v4 = [l.split()[0] for l in (net / "route").read_text().splitlines()[1:] if l.strip()]
        v6 = [l.split()[-1] for l in (net / "ipv6_route").read_text().splitlines() if l.strip()]
    except (OSError, IndexError):
        return False
    return names <= {"lo"} and all(iface == "lo" for iface in v4 + v6)


def deny_network() -> None:
    """Make socket connections in this process fail. Defence in depth only: it does not
    cover child processes, so `run` also requires `network_isolated()`."""

    def blocked(*_args, **_kwargs):
        raise OSError("network disabled during blind evaluation")

    socket.socket.connect = blocked
    socket.socket.connect_ex = blocked
    socket.create_connection = blocked
    socket.getaddrinfo = blocked


def _sha256(path: Path) -> str:
    return assets.sha256_file(path)


@contextlib.contextmanager
def _quiet():
    """Send fd 1 and 2 to /dev/null: library logs and progress bars may hold paths."""
    sys.stdout.flush()
    sys.stderr.flush()
    saved = os.dup(1), os.dup(2)
    null = os.open(os.devnull, os.O_WRONLY)
    try:
        os.dup2(null, 1)
        os.dup2(null, 2)
        yield
    finally:
        sys.stdout.flush()
        sys.stderr.flush()
        os.dup2(saved[0], 1)
        os.dup2(saved[1], 2)
        for fd in (*saved, null):
            os.close(fd)


def run(workdir: Path, artifacts: Path, bcr_bin: Path) -> dict:
    if not network_isolated():
        raise BlindError(f"network is not isolated; nothing was scored. Run: {ISOLATED_RUN}")
    if (workdir / OUTPUTS).exists():
        raise BlindError("outputs already exist; use a new work directory")
    if not bcr_bin.is_file():
        raise BlindError("Rust binary not found; run `cargo build --release`")
    assets.go_offline()
    deny_network()
    with _quiet():
        return _run(workdir, artifacts, bcr_bin)


def _run(workdir: Path, artifacts: Path, bcr_bin: Path) -> dict:
    from .arms import LayaArm, LinearHead, RustArm, UnixcoderArm, UnixcoderEmbedder
    from .cli import HEAD_FILE, LAYA_FILE

    items = _read_jsonl(workdir / ITEMS)
    threshold = json.loads((artifacts / LAYA_FILE).read_text())["threshold"]
    head = LinearHead.load(artifacts / HEAD_FILE)
    laya = LayaArm(assets.local_dir(assets.LAYA), threshold=threshold)
    arms = [
        (RustArm(bcr_bin), ["baseline"]),  # Rust sees the original diff only
        (laya, list(VARIANTS)),
        (UnixcoderArm(UnixcoderEmbedder(assets.local_dir(assets.UNIXCODER)), head), list(VARIANTS)),
    ]
    rows = run_items(items, arms)
    _write(workdir / OUTPUTS, _jsonl(rows))
    meta = {
        "items": len(rows),
        "selection": SELECTION,
        "rust_binary_sha256": _sha256(bcr_bin),
        "unixcoder_head_sha256": _sha256(artifacts / HEAD_FILE),
        "laya_threshold": threshold,
        "laya_threshold_sha256": _sha256(artifacts / LAYA_FILE),
        "laya_chunk_budget_tokens": laya.budget,
        "unixcoder_content_token_limit": UNIXCODER_CONTENT_TOKENS,
        "unixcoder_model": f"{assets.UNIXCODER.repo}@{assets.UNIXCODER.revision}",
        "laya_model": f"{assets.LAYA.repo}@{assets.LAYA.revision}",
        **{p: version(p) for p in ("torch", "transformers", "laya", "numpy")},
    }
    _write(workdir / META, json.dumps(meta, indent=2))
    return meta


# --- summary (no labels) -----------------------------------------------------


def _columns(rows: Sequence[dict]) -> list[tuple[str, str]]:
    return sorted({(arm, v) for r in rows for arm, cells in r.items() if arm != "id" for v in cells})


def summary(rows: Sequence[dict]) -> dict:
    """Coverage, disagreements, truncation and timing. Never accuracy; reads no labels."""
    cols = _columns(rows)
    name = lambda c: f"{c[0]}.{c[1]}"  # noqa: E731
    cell = lambda r, c: r.get(c[0], {}).get(c[1], {})  # noqa: E731
    ok = lambda r, c: "high" in cell(r, c)  # noqa: E731
    out: dict = {"items": len(rows), "coverage": {}, "timing": {}, "disagreements": {}, "flips": {}}
    for c in cols:
        scored = [r for r in rows if ok(r, c)]
        out["coverage"][name(c)] = {"scored": len(scored), "errors": len(rows) - len(scored)}
        ms = [cell(r, c)["ms"] for r in rows if "ms" in cell(r, c)]
        if ms:
            out["timing"][name(c)] = {
                "median_ms": round(statistics.median(ms), 1),
                "max_ms": round(max(ms), 1),
                "total_s": round(sum(ms) / 1000, 2),
            }
    for a, b in combinations(cols, 2):
        both = [r for r in rows if ok(r, a) and ok(r, b)]
        out["disagreements"][f"{name(a)} vs {name(b)}"] = {
            "compared": len(both),
            "differ": sum(cell(r, a)["high"] != cell(r, b)["high"] for r in both),
        }
    for arm in sorted({c[0] for c in cols}):
        base, sel = (arm, "baseline"), (arm, "selection")
        if sel not in cols:
            continue
        both = [r for r in rows if ok(r, base) and ok(r, sel)]
        out["flips"][arm] = {
            "to_high": sum(not cell(r, base)["high"] and cell(r, sel)["high"] for r in both),
            "from_high": sum(cell(r, base)["high"] and not cell(r, sel)["high"] for r in both),
        }
    out["length"] = _length(rows, cell, ok)
    return out


def _length(rows, cell, ok) -> dict:
    out = {}
    for variant in VARIANTS:
        col = ("unixcoder", variant)
        tokens = [cell(r, col)["tokens"] for r in rows if ok(r, col)]
        if tokens:
            out[f"unixcoder.{variant}"] = {
                "limit_content_tokens": UNIXCODER_CONTENT_TOKENS,
                "median_tokens": statistics.median(tokens),
                "max_tokens": max(tokens),
                "truncated": sum(cell(r, col)["truncated"] for r in rows if ok(r, col)),
            }
        col = ("laya", variant)
        chunks = [cell(r, col)["chunks"] for r in rows if ok(r, col)]
        if chunks:
            out[f"laya.{variant}"] = {
                "multi_chunk": sum(c > 1 for c in chunks),
                "max_chunks": max(chunks),
            }
    return out


# --- score (after human labels) ----------------------------------------------


def read_labels(path: Path, known: set[str]) -> dict[str, str]:
    labels: dict[str, str] = {}
    try:
        with open(path, newline="", encoding="utf-8") as f:
            rows = list(csv.DictReader(f))
    except (OSError, UnicodeError, csv.Error):
        raise BlindError("cannot read the labels file as UTF-8 CSV") from None
    for row in rows:
        if not isinstance(row.get("id"), str) or not isinstance(row.get("label"), str):
            raise BlindError("labels file needs `id` and `label` columns on every row")
        item_id, label = row["id"].strip(), row["label"].strip().lower()
        if item_id not in known:
            raise BlindError("labels file has an ID that is not in this run")
        if item_id in labels:
            raise BlindError("labels file has a duplicate ID")
        if label and label not in LABEL_VALUES:
            raise BlindError(f"labels file has an unknown label; use {', '.join(LABEL_VALUES)}")
        labels[item_id] = label
    return labels


def score(rows: Sequence[dict], labels: dict[str, str]) -> dict:
    counts = {v: sum(l == v for l in labels.values()) for v in LABEL_VALUES}
    counts["missing"] = len(rows) - sum(counts.values())
    judged = [r for r in rows if labels.get(r["id"]) in ("critical", "routine")]
    truth = {r["id"]: labels[r["id"]] == "critical" for r in judged}
    out: dict = {"labels": counts, "arms": {}, "paired": {}}
    for arm, variant in _columns(rows):
        rs = [r for r in judged if "high" in r[arm].get(variant, {})]
        if rs:
            out["arms"][f"{arm}.{variant}"] = summarize(
                [truth[r["id"]] for r in rs],
                [r[arm][variant]["high"] for r in rs],
                [r[arm][variant]["score"] for r in rs],
            )
    for arm in sorted({a for a, v in _columns(rows) if v == "selection"}):
        rs = [r for r in judged if "high" in r[arm]["baseline"] and "high" in r[arm]["selection"]]
        right = lambda r, v: r[arm][v]["high"] == truth[r["id"]]  # noqa: E731,B023
        out["paired"][arm] = {
            "n": len(rs),
            "only_baseline_right": sum(right(r, "baseline") and not right(r, "selection") for r in rs),
            "only_selection_right": sum(right(r, "selection") and not right(r, "baseline") for r in rs),
        }
    return out


# --- CLI ---------------------------------------------------------------------


class _SafeParser(argparse.ArgumentParser):
    """argparse errors can echo argument values; replace them with a fixed text."""

    def error(self, message: str):
        raise BlindError("invalid command line; see --help")


def _safe_message(err: BaseException) -> str:
    if isinstance(err, BlindError):
        return str(err)
    if isinstance(err, OSError):
        return "cannot read or write a file"
    if isinstance(err, (ValueError, KeyError, IndexError, TypeError)):
        return "malformed input"
    return "internal error"


def main(argv: Sequence[str] | None = None) -> None:
    """Errors print a fixed message and exit 2: no paths, IDs, labels or exception text."""
    try:
        result = _dispatch(argv)
    except SystemExit as err:
        if err.code is None or isinstance(err.code, int):
            raise  # --help and plain exits
        print("blind: stopped", file=sys.stderr)
        sys.exit(2)
    except Exception as err:  # noqa: BLE001 - every error must be redacted
        print(f"blind: {_safe_message(err)}", file=sys.stderr)
        sys.exit(2)
    print(json.dumps(result, indent=2))


def _dispatch(argv: Sequence[str] | None) -> dict:
    from .cli import DEFAULT_BIN

    parser = _SafeParser(prog="python -m pilot.blind")
    sub = parser.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("prepare", help="anonymise file diffs and write the label sheet")
    p.add_argument("--workdir", type=Path, required=True)
    p.add_argument("--diff", type=Path, action="append", default=[], help="diff file or directory")
    p.add_argument("--pilot-heldout", action="store_true", help="public pilot held-out cases")
    p = sub.add_parser("run", help="score items offline with frozen pilot artifacts")
    p.add_argument("--workdir", type=Path, required=True)
    p.add_argument("--artifacts", type=Path, required=True, help="`pilot trial --out` dir")
    p.add_argument("--bcr-bin", type=Path, default=DEFAULT_BIN)
    p = sub.add_parser("summary", help="aggregates without labels")
    p.add_argument("--workdir", type=Path, required=True)
    p = sub.add_parser("score", help="join human labels by ID")
    p.add_argument("--workdir", type=Path, required=True)
    p.add_argument("--labels", type=Path, required=True)
    args = parser.parse_args(argv)

    if args.cmd == "prepare":
        sources = read_sources(args.diff)
        public = None
        if args.pilot_heldout:
            from .data import load_cases

            cases = [c for c in load_cases() if c.split == "heldout"]
            sources += [(c.id, c.diff) for c in cases]
            public = {c.id: c.label for c in cases}
        return prepare(args.workdir, sources, public)
    if args.cmd == "run":
        return run(args.workdir, args.artifacts, args.bcr_bin)
    if args.cmd == "summary":
        return summary(_read_jsonl(args.workdir / OUTPUTS))
    rows = _read_jsonl(args.workdir / OUTPUTS)
    return score(rows, read_labels(args.labels, {r["id"] for r in rows}))


if __name__ == "__main__":
    main()
