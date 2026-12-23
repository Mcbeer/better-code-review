"""The three arms. Each scores one file diff; `high` turns a score into a High call."""

from __future__ import annotations

import json
import os
import subprocess
from dataclasses import dataclass, field
from pathlib import Path
from typing import Protocol, Sequence

import numpy as np

from .data import lf_lines

# One risk definition for every arm. data/cases.yaml labels cases against it.
RISK_QUESTION = (
    "Does this code change weaken a security or trust boundary: grant new permissions or "
    "credentials, expose secrets, remove an authentication, authorization or validation "
    "check, disable TLS or crypto safety, or pass untrusted input into a query or shell?"
)
RISK_YES = "yes, it weakens a security or trust boundary"
RISK_NO = "no, it is a routine change that keeps every security or trust boundary"


class Arm(Protocol):
    name: str

    def score(self, path: str, file_diff: str) -> tuple[float, dict]: ...

    def high(self, score: float) -> bool: ...


# --- (A) Rust CLI -----------------------------------------------------------

_TIER_RANK = {"Low": 0, "Medium": 1, "High": 2}


class RustArm:
    """`better-code-review --stdin --format json`, LLM summary off."""

    name = "rust"

    def __init__(self, binary: Path) -> None:
        self.binary = binary
        self._env = {k: v for k, v in os.environ.items() if not k.startswith("BCR_LLM_")}

    def score(self, path: str, file_diff: str) -> tuple[float, dict]:
        out = subprocess.run(
            [str(self.binary), "--stdin", "--format", "json"],
            input=file_diff, capture_output=True, text=True, env=self._env, check=True,
        ).stdout
        files = json.loads(out)["files"]
        if not files:
            return 0.0, {"tier": "Low", "points": 0}
        top = max(files, key=lambda f: (_TIER_RANK[f["tier"]], f["score"]))
        # Tier first, points second, so AUROC follows the tier order.
        return float(_TIER_RANK[top["tier"]] * 1000 + top["score"]), {
            "tier": top["tier"], "points": top["score"],
        }

    def high(self, score: float) -> bool:
        return score >= _TIER_RANK["High"] * 1000


# --- (B) Laya ----------------------------------------------------------------

_STATE_MARGIN = 24  # room for special tokens, as in Mcbeer/laya-code-review-action


def render_state(path: str, hunk: str, body: str) -> str:
    return f"File: {path}\n{hunk}\n{body}"


def chunk_file(path: str, file_diff: str, count_tokens, budget: int) -> list[str]:
    """Split each hunk into states of at most ~`budget` tokens.

    Every flush, mid-hunk or at the end, drops a chunk with only context lines.
    """
    hunks: list[list[str]] = []
    for line in lf_lines(file_diff):
        if line.startswith("@@"):
            hunks.append([line])
        elif hunks:
            hunks[-1].append(line)
    states: list[str] = []

    def flush(header: str, lines: list[str]) -> None:
        if any(line[:1] in "+-" for line in lines):
            states.append(render_state(path, header, "\n".join(lines)))

    for header, *body in hunks:
        base = count_tokens(render_state(path, header, ""))
        current: list[str] = []
        used = base
        for line in body:
            cost = count_tokens(line) + 1
            if current and used + cost > budget:
                flush(header, current)
                current, used = [], base
            current.append(line)
            used += cost
        flush(header, current)
    return states


class LayaArm:
    """Zero-shot Laya `choice` question; file score is the worst chunk."""

    name = "laya"

    def __init__(self, model_dir: Path, threshold: float = 0.5) -> None:
        import laya

        self._agent = laya.load(str(model_dir), device="cpu")
        cfg = self._agent.cfg
        self.budget = cfg.get("max_len", 512) - cfg.get("head_max_len", 192) - _STATE_MARGIN
        self.threshold = threshold
        self._questions = {
            "risk": {
                "type": "choice",
                "instructions": RISK_QUESTION,
                "criteria": {"A": RISK_YES, "B": RISK_NO},
            }
        }

    def count_tokens(self, text: str) -> int:
        return len(self._agent.tok(text, add_special_tokens=False)["input_ids"])

    def score(self, path: str, file_diff: str) -> tuple[float, dict]:
        states = chunk_file(path, file_diff, self.count_tokens, self.budget)
        probs = [
            float(self._agent.predict(s, self._questions)["answers"]["risk"]["probabilities"]["A"])
            for s in states
        ]
        return (max(probs) if probs else 0.0), {"chunks": len(states)}

    def high(self, score: float) -> bool:
        return score >= self.threshold


# --- (C) UniXcoder embeddings + linear head ---------------------------------


class UnixcoderEmbedder:
    """Frozen UniXcoder encoder. `<encoder-only>` mode prefix, mean pooling, L2 norm."""

    max_length = 512

    def __init__(self, model_dir: Path) -> None:
        import torch
        from transformers import RobertaModel, RobertaTokenizer

        self._torch = torch
        self.tok = RobertaTokenizer.from_pretrained(str(model_dir), local_files_only=True)
        self.model = RobertaModel.from_pretrained(
            str(model_dir), local_files_only=True, weights_only=True, add_pooling_layer=False,
        ).eval()

    def embed(self, text: str) -> tuple[np.ndarray, dict]:
        torch, tok = self._torch, self.tok
        pieces = tok.tokenize(text)
        kept = pieces[: self.max_length - 4]
        tokens = [tok.cls_token, "<encoder-only>", tok.sep_token, *kept, tok.sep_token]
        ids = torch.tensor([tok.convert_tokens_to_ids(tokens)])
        mask = torch.ones_like(ids)
        with torch.inference_mode():
            hidden = self.model(input_ids=ids, attention_mask=mask)[0]
            pooled = (hidden * mask[..., None]).sum(1) / mask.sum(-1, keepdim=True)
            pooled = torch.nn.functional.normalize(pooled, p=2, dim=1)
        return pooled[0].numpy().astype(np.float64), {
            "tokens": len(pieces), "truncated": len(pieces) > len(kept),
        }


@dataclass
class LinearHead:
    """Logistic regression on frozen embeddings, class-balanced, L2-regularised."""

    weights: np.ndarray = field(default_factory=lambda: np.zeros(0))
    bias: float = 0.0

    def fit(self, x: np.ndarray, y: Sequence[bool], l2: float = 1e-2,
            lr: float = 0.5, steps: int = 3000) -> "LinearHead":
        t = np.asarray(y, dtype=np.float64)
        pos = max(t.sum(), 1.0)
        neg = max(len(t) - t.sum(), 1.0)
        sample_w = np.where(t == 1, len(t) / (2 * pos), len(t) / (2 * neg))
        w, b = np.zeros(x.shape[1]), 0.0
        for _ in range(steps):
            g = sample_w * (_sigmoid(x @ w + b) - t) / len(t)
            w -= lr * (x.T @ g + l2 * w)
            b -= lr * g.sum()
        self.weights, self.bias = w, float(b)
        return self

    def predict_proba(self, x: np.ndarray) -> np.ndarray:
        return _sigmoid(np.atleast_2d(x) @ self.weights + self.bias)

    def save(self, path: Path) -> None:
        path.write_text(json.dumps({"weights": self.weights.tolist(), "bias": self.bias}))

    @classmethod
    def load(cls, path: Path) -> "LinearHead":
        raw = json.loads(path.read_text())
        return cls(np.asarray(raw["weights"], dtype=np.float64), float(raw["bias"]))


def _sigmoid(z: np.ndarray) -> np.ndarray:
    return 1.0 / (1.0 + np.exp(-z))


class UnixcoderArm:
    name = "unixcoder"

    def __init__(self, embedder, head: LinearHead, threshold: float = 0.5) -> None:
        self.embedder, self.head, self.threshold = embedder, head, threshold

    def score(self, path: str, file_diff: str) -> tuple[float, dict]:
        vec, info = self.embedder.embed(file_diff)
        return float(self.head.predict_proba(vec)[0]), info

    def high(self, score: float) -> bool:
        return score >= self.threshold
