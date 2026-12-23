"""Held-out metrics. `critical` is the positive class; a positive prediction is "High"."""

from __future__ import annotations

import math
from typing import Sequence


def confusion(labels: Sequence[bool], preds: Sequence[bool]) -> dict[str, int]:
    if len(labels) != len(preds):
        raise ValueError("labels and preds differ in length")
    pairs = list(zip(labels, preds))
    return {
        "tp": sum(y and p for y, p in pairs),
        "fn": sum(y and not p for y, p in pairs),
        "fp": sum(p and not y for y, p in pairs),
        "tn": sum(not y and not p for y, p in pairs),
    }


def summarize(labels: Sequence[bool], preds: Sequence[bool], scores: Sequence[float]) -> dict:
    c = confusion(labels, preds)
    pos, neg = c["tp"] + c["fn"], c["fp"] + c["tn"]
    flagged = c["tp"] + c["fp"]
    return {
        **c,
        "n": pos + neg,
        "recall": c["tp"] / pos if pos else None,
        "false_high_rate": c["fp"] / neg if neg else None,
        "precision": c["tp"] / flagged if flagged else None,
        "auroc": auroc(labels, scores),
    }


def auroc(labels: Sequence[bool], scores: Sequence[float]) -> float | None:
    """Probability that a random critical case outscores a random routine one (ties count half)."""
    pos = [s for y, s in zip(labels, scores) if y]
    neg = [s for y, s in zip(labels, scores) if not y]
    if not pos or not neg:
        return None
    wins = sum((p > n) + 0.5 * (p == n) for p in pos for n in neg)
    return wins / (len(pos) * len(neg))


def pick_threshold(labels: Sequence[bool], scores: Sequence[float]) -> float:
    """Threshold with the best Youden J (recall - false High rate). Call it on train data only.

    Candidates: flag none, midpoints in ascending order, flag all. The first best J wins,
    so a tie at J = 0 flags none.
    """
    values = sorted(set(scores))
    midpoints = [(a + b) / 2 for a, b in zip(values, values[1:])]
    candidates = [math.nextafter(values[-1], math.inf), *midpoints, values[0]]
    best, best_j = candidates[0], float("-inf")
    for t in candidates:
        s = summarize(labels, [x >= t for x in scores], scores)
        j = (s["recall"] or 0.0) - (s["false_high_rate"] or 0.0)
        if j > best_j:
            best, best_j = t, j
    return best
