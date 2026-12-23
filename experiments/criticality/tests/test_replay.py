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
    assert out["input"]["unmatched_feedback"] == 0
    text = json.dumps(out)
    assert "a();" not in text and "SF:" not in text and "guide.md" not in text


@needs_bin
def test_same_policy_changes_nothing():
    out = replay.replay(replay.DEFAULT_BIN, CASES, [], None)
    assert out["changed"] == [] and out["unlabelled"]["missing"] == 5


def test_policy_flags_are_data():
    assert replay.policy_flags(None, []) == []
    assert replay.policy_flags(None, ["./docs/"]) == ["--protected-path", "./docs/"]
    for bad in [(0, []), (101, []), (None, ["--ci"]), (None, [""]), (None, ["/etc"]),
                (None, ["a/../b"]), (None, [".."]), (None, ["./"]), (None, ["a//b"])]:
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
    body = json.dumps({"dry_run": True, "decision": decision, "reasons": [{"code": "x"}]})
    path.write_text(f"#!/bin/sh\nprintf '%s' '{body}'\n")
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


def test_non_object_rows_are_rejected(tmp_path):
    for row in ["[1]", '"x"', "null", "3"]:
        (tmp_path / "r.jsonl").write_text(row + "\n")
        with pytest.raises(ValueError, match="not a JSON object"):
            replay.load(tmp_path / "r.jsonl", replay._check_case)


def test_timeout_fails_the_run(tmp_path, monkeypatch):
    def run(args, **kw):
        assert kw["timeout"] == replay.DECIDE_TIMEOUT_S
        raise replay.subprocess.TimeoutExpired(args, kw["timeout"], output=b"SECRET")

    monkeypatch.setattr(replay.subprocess, "run", run)
    with pytest.raises(RuntimeError, match="^decision CLI timed out after 60s$"):
        replay.replay(_fake_bin(tmp_path / "bcr", "hold"), _write(tmp_path, "c.jsonl", [CASE]), [])


GOOD = {"dry_run": True, "decision": "would_approve", "reasons": [{"code": "no_blockers"}]}


def test_supported_cli_response_counts(tmp_path):
    fake = tmp_path / "bcr"
    fake.write_text(f"#!/bin/sh\nprintf '%s' '{json.dumps(GOOD)}'\n")
    fake.chmod(0o700)
    run = replay.decide(fake, CASE, [])
    assert run == {"decision": "would_approve", "codes": ["no_blockers"]}


@pytest.mark.parametrize("stdout", [json.dumps(r) for r in [
    {**GOOD, "reasons": ""}, {**GOOD, "reasons": []}, {**GOOD, "reasons": None},
    {**GOOD, "reasons": [{"code": ""}]}, {**GOOD, "reasons": [{"code": 1}]},
    {**GOOD, "reasons": ["no_blockers"]}, {**GOOD, "reasons": [{}]},
    {**GOOD, "dry_run": False}, {k: v for k, v in GOOD.items() if k != "dry_run"},
    {**GOOD, "decision": "approve"}, [GOOD],
]] + ["not json", ""])
def test_unsupported_cli_response_fails_the_run(tmp_path, stdout):
    fake = tmp_path / "bcr"
    fake.write_text(f"#!/bin/sh\nprintf '%s' '{stdout}'\n")
    fake.chmod(0o700)
    with pytest.raises(RuntimeError, match="^unsupported decision CLI response$"):
        replay.replay(fake, _write(tmp_path, "c.jsonl", [CASE]), [])


def test_unmatched_feedback_is_counted_apart(tmp_path):
    fb = {"repo": "o/r", "pr": 1, "head_sha": "a" * 40, "status": "ok", "human": "hold"}
    other = {**fb, "head_sha": "b" * 40}  # another revision: no case to join
    out = replay.replay(_fake_bin(tmp_path / "bcr", "hold"), _write(tmp_path, "c.jsonl", [CASE]),
                        [], _write(tmp_path, "f.jsonl", [fb, other]))
    assert out["input"]["unmatched_feedback"] == 1
    assert out["labels"]["baseline"]["correct_holds"] == 1 and out["unlabelled"]["missing"] == 0
