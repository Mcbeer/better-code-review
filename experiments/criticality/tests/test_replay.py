"""Offline tests for policy replay. Synthetic fixtures only; no network."""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from pilot import replay

FIX = Path(__file__).parent / "fixtures"
CASES, FEEDBACK = FIX / "replay_cases.jsonl", FIX / "replay_feedback.jsonl"
needs_bin = pytest.mark.skipif(not replay.DEFAULT_BIN.exists(),
                               reason="run `cargo build --release` first")


@needs_bin
def test_end_to_end_synthetic_replay():
    flags = replay.policy_flags(60, ["docs"])
    out = replay.replay(replay.DEFAULT_BIN, CASES, flags, FEEDBACK)
    assert out["binary_sha256"] == replay.sha256(replay.DEFAULT_BIN.read_bytes())
    assert out["input"]["cases_sha256"] == replay.sha256(CASES.read_bytes())
    assert out["input"]["cases"] == 5
    assert out["candidate"]["flags"] == ["--min-coverage", "60", "--protected-path", "docs"]
    changed = {c["pr"]: (c["baseline"], c["candidate"]) for c in out["changed"]}
    assert changed[1][1] == {"decision": "hold", "codes": ["protected_path"]}
    assert changed[2] == ({"decision": "hold", "codes": ["insufficient_proof"]},
                          {"decision": "would_approve", "codes": ["no_blockers", "coverage_floor_met"]})
    assert changed[3][1]["codes"] == ["ci_failed", "protected_path"]
    assert set(changed) == {1, 2, 3}
    assert out["labels"]["baseline"] == {"correct_approvals": 1, "incorrect_approvals": 0,
                                         "correct_holds": 1, "unnecessary_holds": 0}
    assert out["labels"]["candidate"] == {"correct_approvals": 0, "incorrect_approvals": 1,
                                          "correct_holds": 0, "unnecessary_holds": 1}
    assert out["unlabelled"] == {"missing": 1, "unsure": 1, "conflicting": 1}
    text = json.dumps(out)
    assert "a();" not in text and "SF:" not in text and "guide.md" not in text


@needs_bin
def test_same_policy_changes_nothing():
    out = replay.replay(replay.DEFAULT_BIN, CASES, [], None)
    assert out["changed"] == [] and out["unlabelled"]["missing"] == 5


def test_policy_flags_are_data():
    assert replay.policy_flags(None, []) == []
    for bad in [(0, []), (101, []), (None, ["--ci"]), (None, [""])]:
        with pytest.raises(ValueError):
            replay.policy_flags(*bad)


def _write(tmp_path, name, recs):
    p = tmp_path / name
    p.write_text("".join(json.dumps(r) + "\n" for r in recs))
    return p


CASE = {"repo": "o/r", "pr": 1, "head_sha": "a" * 40, "ci": "passed", "diff": ""}


def test_rejects_duplicate_identities_and_bad_records(tmp_path):
    with pytest.raises(ValueError, match="duplicate"):
        replay.load(_write(tmp_path, "c.jsonl", [CASE, CASE]), replay._check_case)
    fb = {"repo": "o/r", "pr": 1, "head_sha": "a" * 40, "status": "ok", "human": "hold"}
    with pytest.raises(ValueError, match="duplicate"):
        replay.load(_write(tmp_path, "f.jsonl", [fb, fb]), lambda r: None)
    for bad in [{**CASE, "head_sha": "a" * 39}, {**CASE, "head_sha": "A" * 64},
                {**CASE, "pr": "1"}, {**CASE, "ci": "green"}, {**CASE, "diff": None},
                {k: v for k, v in CASE.items() if k != "ci"}]:
        with pytest.raises(ValueError):
            replay.load(_write(tmp_path, "b.jsonl", [bad]), replay._check_case)
    recs, digest = replay.load(_write(tmp_path, "n.jsonl", [{**CASE, "ci": None}]), replay._check_case)
    assert len(recs) == 1 and digest == replay.sha256((tmp_path / "n.jsonl").read_bytes())


def _fake_bin(path: Path, decision: str) -> Path:
    path.write_text(f"#!/bin/sh\nprintf '%s' '{{\"decision\": \"{decision}\", \"reasons\": []}}'\n")
    path.chmod(0o700)
    return path


def test_both_policies_run_the_fingerprinted_bytes(tmp_path, monkeypatch):
    original = _fake_bin(tmp_path / "bcr", "hold").read_bytes()
    cases = _write(tmp_path, "c.jsonl", [CASE])
    real_decide, seen = replay.decide, []

    def decide_then_swap(binary, case, flags):
        seen.append(binary)
        assert binary.parent.stat().st_mode & 0o777 == binary.stat().st_mode & 0o777 == 0o700
        _fake_bin(tmp_path / "bcr", "would_approve")  # path changes between decisions
        return real_decide(binary, case, flags)

    monkeypatch.setattr(replay, "decide", decide_then_swap)
    monkeypatch.chdir(tmp_path)  # a relative --bcr-bin still works
    out = replay.replay(Path("bcr"), cases, ["--min-coverage", "50"], None)
    assert out["binary_sha256"] == replay.sha256(original) and out["changed"] == []
    assert len(set(seen)) == 1 and seen[0].is_absolute() and not seen[0].exists()


def test_labels_need_explicit_ok_feedback():
    assert replay._label(None) == "missing"
    assert replay._label({"status": "stale_head"}) == "missing"
    assert replay._label({"status": "conflicting"}) == "conflicting"
    assert replay._label({"status": "ok", "human": "unsure"}) == "unsure"
    assert replay._label({"status": "merged", "human": "would_approve"}) == "unsure"
    assert replay._label({"status": "ok", "human": "hold"}) == "hold"


def test_cli_failure_is_an_error(tmp_path):
    cases = _write(tmp_path, "c.jsonl", [CASE])
    with pytest.raises(RuntimeError, match="exit 1"):
        replay.replay(Path("/bin/false"), cases, [], None)
