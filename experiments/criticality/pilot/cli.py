"""`python -m pilot fetch | trial | predict`."""

from __future__ import annotations

import argparse
import json
import platform
import statistics
import sys
import time
from importlib.metadata import version
from pathlib import Path
from typing import Sequence

from . import assets
from .data import load_cases, split_files
from .metrics import pick_threshold, summarize

REPO_ROOT = Path(__file__).resolve().parents[3]
DEFAULT_BIN = REPO_ROOT / "target" / "release" / "better-code-review"
HEAD_FILE = "unixcoder_head.json"
LAYA_FILE = "laya_threshold.json"


def predict_diff(diff: str, arms: Sequence) -> list[dict]:
    """Score every file of a unified diff with every arm."""
    rows = []
    for path, file_diff in split_files(diff):
        row: dict = {"path": path}
        for arm in arms:
            score, info = arm.score(path, file_diff)
            row[arm.name] = {"score": round(score, 4), "high": arm.high(score), **info}
        rows.append(row)
    return rows


def _rust(binary: Path):
    from .arms import RustArm

    if not binary.exists():
        sys.exit(f"missing {binary}; run `cargo build --release` in {REPO_ROOT}")
    return RustArm(binary)


def _timed(arm, cases) -> tuple[list[tuple[float, dict]], list[float]]:
    out, ms = [], []
    for c in cases:
        t = time.perf_counter()
        out.append(arm.score(c.path, c.diff))
        ms.append((time.perf_counter() - t) * 1000)
    return out, ms


def _timing(ms: list[float], load_s: float) -> dict:
    return {
        "load_s": round(load_s, 2),
        "median_ms": round(statistics.median(ms), 1),
        "max_ms": round(max(ms), 1),
        "total_s": round(sum(ms) / 1000, 2),
    }


def trial(out: Path, binary: Path) -> dict:
    import numpy as np

    from .arms import LayaArm, LinearHead, UnixcoderArm, UnixcoderEmbedder

    cases = load_cases()
    train = [c for c in cases if c.split == "train"]
    test = [c for c in cases if c.split == "heldout"]
    y_train = [c.critical for c in train]
    y_test = [c.critical for c in test]
    results: dict = {"arms": {}, "cases": {c.id: {"split": c.split, "label": c.label} for c in cases}}

    def record(name, arm, scored, ms, load_s, extra):
        scores = [s for s, _ in scored]
        results["arms"][name] = {
            "heldout": summarize(y_test, [arm.high(s) for s in scores], scores),
            "timing": _timing(ms, load_s),
            **extra,
        }
        for c, (s, info) in zip(test, scored):
            results["cases"][c.id][name] = {"score": round(s, 4), "high": arm.high(s), **info}

    # (A) Rust CLI: fixed rules, nothing to fit.
    rust = _rust(binary)
    scored, ms = _timed(rust, test)
    record("rust", rust, scored, ms, 0.0, {"rule": "tier == High"})

    # (C) UniXcoder: fit the head on train embeddings only.
    t = time.perf_counter()
    embedder = UnixcoderEmbedder(assets.local_dir(assets.UNIXCODER))
    load_s = time.perf_counter() - t
    train_vecs = [embedder.embed(c.diff) for c in train]
    head = LinearHead().fit(np.stack([v for v, _ in train_vecs]), y_train)
    head.save(out / HEAD_FILE)
    unix = UnixcoderArm(embedder, head, threshold=0.5)
    scored, ms = _timed(unix, test)
    record("unixcoder", unix, scored, ms, load_s, {
        "rule": "p >= 0.5 (logistic head fit on train)",
        "truncated": {
            "train": sum(i["truncated"] for _, i in train_vecs),
            "heldout": sum(i["truncated"] for _, i in scored),
        },
    })

    # (B) Laya: zero-shot; threshold picked on train scores only.
    t = time.perf_counter()
    laya = LayaArm(assets.local_dir(assets.LAYA))
    load_s = time.perf_counter() - t
    train_scored = [laya.score(c.path, c.diff) for c in train]
    laya.threshold = pick_threshold(y_train, [s for s, _ in train_scored])
    (out / LAYA_FILE).write_text(json.dumps({"threshold": laya.threshold}))
    scored, ms = _timed(laya, test)
    record("laya", laya, scored, ms, load_s, {
        "rule": f"max chunk p(A) >= {laya.threshold:.4f} (picked on train)",
        "chunk_budget_tokens": laya.budget,
        "multi_chunk": {
            "train": sum(i["chunks"] > 1 for _, i in train_scored),
            "heldout": sum(i["chunks"] > 1 for _, i in scored),
        },
    })

    import torch

    results["sample"] = {
        "train": {"n": len(train), "critical": sum(y_train), "groups": len({c.group for c in train})},
        "heldout": {"n": len(test), "critical": sum(y_test), "groups": len({c.group for c in test})},
    }
    results["env"] = {
        "python": platform.python_version(),
        "machine": platform.machine(),
        "torch_threads": torch.get_num_threads(),
        **{p: version(p) for p in ("torch", "transformers", "laya", "numpy")},
    }
    (out / "results.json").write_text(json.dumps(results, indent=2))
    return results


def render(results: dict) -> str:
    lines = [
        "| arm | recall | false High | precision | AUROC | median ms/file | load s |",
        "|---|---|---|---|---|---|---|",
    ]
    fmt = lambda v: "n/a" if v is None else f"{v:.2f}"  # noqa: E731
    for name, arm in results["arms"].items():
        h, t = arm["heldout"], arm["timing"]
        lines.append(
            f"| {name} | {fmt(h['recall'])} ({h['tp']}/{h['tp'] + h['fn']}) "
            f"| {fmt(h['false_high_rate'])} ({h['fp']}/{h['fp'] + h['tn']}) "
            f"| {fmt(h['precision'])} | {fmt(h['auroc'])} | {t['median_ms']} | {t['load_s']} |"
        )
    return "\n".join(lines)


def main(argv: Sequence[str] | None = None) -> None:
    parser = argparse.ArgumentParser(prog="python -m pilot")
    sub = parser.add_subparsers(dest="cmd", required=True)
    sub.add_parser("fetch", help="download the pinned model files (only network step)")
    p_trial = sub.add_parser("trial", help="fit on train, report on heldout")
    p_pred = sub.add_parser("predict", help="score each file of a unified diff")
    for p in (p_trial, p_pred):
        p.add_argument("--out", type=Path, default=Path("out"), help="head and results dir")
        p.add_argument("--bcr-bin", type=Path, default=DEFAULT_BIN)
    p_pred.add_argument("diff", help="diff file, or - for stdin")
    p_pred.add_argument("--arms", default="rust,laya,unixcoder")
    args = parser.parse_args(argv)

    if args.cmd == "fetch":
        assets.fetch()
        return
    assets.go_offline()
    if args.cmd == "trial":
        args.out.mkdir(parents=True, exist_ok=True)
        results = trial(args.out, args.bcr_bin)
        print(json.dumps(results["sample"]))
        print(render(results))
        print(f"details: {args.out / 'results.json'}")
        return

    diff = sys.stdin.read() if args.diff == "-" else Path(args.diff).read_text()
    arms = []
    names = args.arms.split(",")
    if "rust" in names:
        arms.append(_rust(args.bcr_bin))
    if "laya" in names:
        from .arms import LayaArm

        threshold = json.loads((args.out / LAYA_FILE).read_text())["threshold"]
        arms.append(LayaArm(assets.local_dir(assets.LAYA), threshold=threshold))
    if "unixcoder" in names:
        from .arms import LinearHead, UnixcoderArm, UnixcoderEmbedder

        head = LinearHead.load(args.out / HEAD_FILE)
        arms.append(UnixcoderArm(UnixcoderEmbedder(assets.local_dir(assets.UNIXCODER)), head))
    print(json.dumps(predict_diff(diff, arms), indent=2))
