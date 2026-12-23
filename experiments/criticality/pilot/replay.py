"""Offline replay: baseline vs candidate decision policy on a frozen review set.

Each case runs through the trusted local Rust CLI (`--stdin --format decision`)
twice: with default policy and with the candidate flags. No policy logic lives
here. Input is local JSONL only; there is no network and no repository lookup.
Output holds fingerprints, settings, decisions and reason codes, never diffs.

Cases (one JSON object per line):
  {"repo": "o/r", "pr": 7, "head_sha": "<40 or 64 hex>", "ci": "passed" | "failed"
   | "pending" | null, "diff": "<unified diff>", "lcov": "<optional LCOV text>"}
Feedback (optional): records of `python -m pilot.feedback`, joined on the exact
(repo, pr, head_sha). Only `status: ok` with `human` would_approve or hold is a
label; merges are never labels.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import subprocess
import sys
import tempfile
from pathlib import Path

DEFAULT_BIN = Path(__file__).resolve().parents[3] / "target" / "release" / "better-code-review"
_REPO = re.compile(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+")
_SHA = re.compile(r"[0-9a-f]{40}|[0-9a-f]{64}")
CI = ("passed", "failed", "pending", None)
DECIDE_TIMEOUT_S = 60  # per CLI run
OUTCOMES = {("would_approve", "would_approve"): "correct_approvals",
            ("would_approve", "hold"): "incorrect_approvals",
            ("hold", "hold"): "correct_holds", ("hold", "would_approve"): "unnecessary_holds"}


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def policy_flags(min_coverage: int | None, protected: list[str]) -> list[str]:
    """Candidate flags as argv items. Values are data, never a shell string."""
    if min_coverage is not None and not 1 <= min_coverage <= 100:
        raise ValueError("--min-coverage must be 1-100")
    parts = [p.removeprefix("./").rstrip("/").split("/") for p in protected]
    if any(not p or p.startswith(("-", "/")) for p in protected) or any(
            c in ("", ".", "..") for ps in parts for c in ps):
        raise ValueError("--protected-path must be a repository-relative path")
    flags = ["--min-coverage", str(min_coverage)] if min_coverage is not None else []
    for p in protected:
        flags += ["--protected-path", p]
    return flags


def _key(rec: dict) -> tuple[str, int, str]:
    repo, pr, head = rec.get("repo"), rec.get("pr"), rec.get("head_sha")
    if not (isinstance(repo, str) and _REPO.fullmatch(repo) and type(pr) is int and pr > 0
            and isinstance(head, str) and _SHA.fullmatch(head)):
        raise ValueError("each record needs repo owner/name, pr > 0 and a full head_sha")
    return repo, pr, head


def load(path: Path, check) -> tuple[dict[tuple, dict], str]:
    """JSONL records keyed by exact revision, and the SHA-256 of the same bytes.

    A duplicate identity is an error."""
    data = path.read_bytes()
    out: dict[tuple, dict] = {}
    for n, line in enumerate(data.decode("utf-8").split("\n"), 1):
        if not line.strip():
            continue
        rec = json.loads(line)
        if not isinstance(rec, dict):
            raise ValueError(f"{path.name} line {n}: not a JSON object")
        key = _key(rec)
        check(rec)
        if key in out:
            raise ValueError(f"{path.name} line {n}: duplicate repo/pr/head_sha")
        out[key] = rec
    return out, sha256(data)


def _check_case(rec: dict) -> None:
    if "ci" not in rec or rec["ci"] not in CI or not isinstance(rec.get("diff"), str):
        raise ValueError("each case needs ci (passed/failed/pending/null) and diff text")
    if not isinstance(rec.get("lcov", ""), str):
        raise ValueError("lcov must be text")


def decide(binary: Path, case: dict, flags: list[str]) -> dict:
    args = [str(binary), "--stdin", "--format", "decision", *flags]
    if case["ci"]:
        args += ["--ci", case["ci"]]
    with tempfile.TemporaryDirectory() as tmp:
        if case.get("lcov"):
            cov = Path(tmp) / "lcov.info"
            cov.write_text(case["lcov"], encoding="utf-8")
            args += ["--coverage", str(cov)]
        try:
            out = subprocess.run(args, input=case["diff"].encode("utf-8"), capture_output=True,
                                 env={"LC_ALL": "C"}, cwd=tmp, timeout=DECIDE_TIMEOUT_S)
        except subprocess.TimeoutExpired:
            raise RuntimeError(f"decision CLI timed out after {DECIDE_TIMEOUT_S}s") from None
    if out.returncode != 0:
        raise RuntimeError(f"decision CLI failed with exit {out.returncode}")
    # Anything unexpected fails the whole run; it never counts as an outcome.
    try:
        d = json.loads(out.stdout)
    except ValueError:
        d = None
    reasons = d.get("reasons") if isinstance(d, dict) else None
    if not (isinstance(reasons, list) and reasons and d.get("dry_run") is True
            and d.get("decision") in ("would_approve", "hold")
            and all(isinstance(r, dict) and isinstance(r.get("code"), str) and r["code"]
                    for r in reasons)):
        raise RuntimeError("unsupported decision CLI response")
    return {"decision": d["decision"], "codes": [r["code"] for r in reasons]}


def _label(fb: dict | None) -> str:
    if fb is None or fb.get("status") in ("missing", "stale", "stale_head"):
        return "missing"
    if fb.get("status") == "conflicting":
        return "conflicting"
    if fb.get("status") == "ok" and fb.get("human") in ("would_approve", "hold"):
        return fb["human"]
    return "unsure"


def replay(binary: Path, cases_path: Path, flags: list[str],
           feedback_path: Path | None = None) -> dict:
    cases, cases_sha = load(cases_path, _check_case)
    feedback, feedback_sha = load(feedback_path, lambda r: None) if feedback_path else ({}, None)
    exe = binary.read_bytes()  # read once; both policies run exactly these bytes
    with tempfile.TemporaryDirectory() as tmp:  # mode 700, removed afterwards
        snapshot = Path(tmp).resolve() / "better-code-review"
        snapshot.write_bytes(exe)
        snapshot.chmod(0o700)
        return _replay(snapshot, sha256(exe), cases, cases_sha, feedback, feedback_sha, flags)


def _replay(binary: Path, binary_sha: str, cases: dict, cases_sha: str, feedback: dict,
            feedback_sha: str | None, flags: list[str]) -> dict:
    tally = {"correct_approvals": 0, "incorrect_approvals": 0,
             "correct_holds": 0, "unnecessary_holds": 0}
    result = {
        "binary_sha256": binary_sha,
        "input": {"cases_sha256": cases_sha, "cases": len(cases),
                  "feedback_sha256": feedback_sha,
                  "unmatched_feedback": len(feedback.keys() - cases.keys())},
        "baseline": {"flags": []}, "candidate": {"flags": flags},
        "changed": [], "labels": {"baseline": dict(tally), "candidate": dict(tally)},
        "unlabelled": {"missing": 0, "unsure": 0, "conflicting": 0},
    }
    for key in sorted(cases):
        runs = {"baseline": decide(binary, cases[key], []),
                "candidate": decide(binary, cases[key], flags)}
        if runs["baseline"] != runs["candidate"]:
            result["changed"].append({"repo": key[0], "pr": key[1], "head_sha": key[2], **runs})
        label = _label(feedback.get(key))
        if label in result["unlabelled"]:
            result["unlabelled"][label] += 1
            continue
        for side, run in runs.items():
            result["labels"][side][OUTCOMES[(run["decision"], label)]] += 1
    return result


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(prog="pilot.replay", description=__doc__.split("\n")[0])
    ap.add_argument("--cases", type=Path, required=True)
    ap.add_argument("--feedback", type=Path)
    ap.add_argument("--bcr-bin", type=Path, default=DEFAULT_BIN)
    ap.add_argument("--min-coverage", type=int)
    ap.add_argument("--protected-path", action="append", default=[])
    args = ap.parse_args(argv)
    try:
        flags = policy_flags(args.min_coverage, args.protected_path)
        print(json.dumps(replay(args.bcr_bin, args.cases, flags, args.feedback), indent=2))
    except (OSError, ValueError, RuntimeError, KeyError) as e:
        print(f"error: {type(e).__name__}: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
