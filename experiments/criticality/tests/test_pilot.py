"""Offline tests: no model download, no network."""

from __future__ import annotations

import dataclasses
from pathlib import Path

import numpy as np
import pytest

from pilot.arms import LinearHead, RustArm, UnixcoderArm, chunk_file
from pilot.cli import DEFAULT_BIN, predict_diff
from pilot.data import Case, check_split, git_file_diff, load_cases, split_files, synth_diff
from pilot.metrics import auroc, pick_threshold, summarize
from pilot.select import changed_lines_first, count_edits

# --- data split ---------------------------------------------------------------


def _case(id_, group, split, label, body):
    path = f"{split}.py"
    return Case(id_, group, split, "synthetic", label, path, synth_diff(path, "x = 0\n", body))


def _valid():
    return [
        _case("a", "g1", "train", "critical", "x = 1\n"),
        _case("b", "g1", "train", "routine", "x = 2\n"),
        _case("c", "g2", "heldout", "critical", "x = 3\n"),
        _case("d", "g2", "heldout", "routine", "x = 4\n"),
    ]


def test_shipped_cases_have_no_leakage():
    cases = load_cases()
    by_group: dict[str, set[str]] = {}
    for c in cases:
        by_group.setdefault(c.group, set()).add(c.split)
    assert all(len(s) == 1 for s in by_group.values())
    assert {c.split for c in cases} == {"train", "heldout"}
    assert any(c.source == "repo" and c.split == "heldout" for c in cases)
    train_paths = {c.path for c in cases if c.split == "train"}
    assert not train_paths & {c.path for c in cases if c.split == "heldout"}
    # ade921e creates the CI files that 1d25dd5 edits.
    ci_files = {".github/workflows/ci.yml", ".github/workflows/review-report.yml"}
    assert {c.split for c in cases if c.path in ci_files} == {"heldout"}


def test_check_split_rejects_shared_path():
    cases = _valid()
    cases[3] = dataclasses.replace(cases[3], path=cases[0].path)
    with pytest.raises(ValueError, match="file paths in both splits"):
        check_split(cases)


def test_git_file_diff_ignores_user_diff_config(monkeypatch):
    # Each setting changes at least one of these shipped diffs when not pinned.
    refs = [
        ("cb432de9a43a3b0b529cf8ee8e388f19d62987092beff8288d1843cb76989cfe", "src/llm/providers.rs"),
        ("1d25dd5bd19670da3d74b65d8771772026cdbca1df4a12bbf90172ea881702a7", ".github/workflows/ci.yml"),
        ("62d9d852ea6c308ae99c16c1ce25f53aaa78980d1f94b8f8c35d29c8a3555b98", "src/llm/providers.rs"),
    ]
    plain = {ref: git_file_diff(*ref) for ref in refs}
    settings = (
        ("diff.context", "0"),
        ("diff.noprefix", "true"),
        ("diff.interHunkContext", "20"),
        ("diff.suppressBlankEmpty", "true"),
    )
    for key, value in settings:
        monkeypatch.setenv("GIT_CONFIG_COUNT", "1")
        monkeypatch.setenv("GIT_CONFIG_KEY_0", key)
        monkeypatch.setenv("GIT_CONFIG_VALUE_0", value)
        for ref in refs:
            assert git_file_diff(*ref) == plain[ref], (key, ref)
    assert "\n--- a/src/llm/providers.rs\n" in plain[refs[0]]


def test_check_split_accepts_valid():
    check_split(_valid())


def test_check_split_rejects_group_in_both_splits():
    cases = _valid()
    cases[3] = dataclasses.replace(cases[3], group="g1")
    with pytest.raises(ValueError, match="both splits"):
        check_split(cases)


def test_check_split_rejects_same_change_in_both_splits():
    cases = _valid()
    cases[2] = dataclasses.replace(cases[2], diff=cases[0].diff)
    with pytest.raises(ValueError, match="identical change"):
        check_split(cases)


@pytest.mark.parametrize("brk", ["\r", "\u2028"])
def test_check_split_ignores_line_breaks_in_context(brk):
    cases = _valid()
    body = "@@ -1,2 +1,2 @@\n{}\n-x = 0\n+x = 1\n"
    cases[0] = dataclasses.replace(cases[0], diff=body.format(" ctx"))
    cases[2] = dataclasses.replace(cases[2], diff=body.format(f" c{brk}+tx"))
    with pytest.raises(ValueError, match="identical change"):
        check_split(cases)


def test_check_split_keeps_edits_that_look_like_headers():
    cases = _valid()
    cases[0] = dataclasses.replace(cases[0], diff=synth_diff("train.py", "-- a\n", "++ b\n"))
    cases[2] = dataclasses.replace(cases[2], diff=synth_diff("heldout.py", "-- a\n", "++ c\n"))
    check_split(cases)


def test_check_split_rejects_one_label_split():
    cases = _valid()
    cases[3] = dataclasses.replace(cases[3], label="critical")
    with pytest.raises(ValueError, match="both labels"):
        check_split(cases)


def test_synth_diff_new_file_header():
    diff = synth_diff("n.py", "", "a\nb\n")
    assert "new file mode 100644\n--- /dev/null\n+++ b/n.py\n@@ -0,0 +1,2 @@\n+a\n+b\n" in diff


# --- metrics -----------------------------------------------------------------


def test_summarize_counts_recall_and_false_high():
    s = summarize([True, True, False, False], [True, False, True, False], [0.9, 0.2, 0.8, 0.1])
    assert (s["tp"], s["fn"], s["fp"], s["tn"]) == (1, 1, 1, 1)
    assert s["recall"] == 0.5 and s["false_high_rate"] == 0.5 and s["precision"] == 0.5
    assert s["auroc"] == 0.75  # 3 of 4 critical/routine pairs ranked right


def test_auroc_ties_and_single_class():
    assert auroc([True, False], [0.5, 0.5]) == 0.5
    assert auroc([True, False], [0.9, 0.1]) == 1.0
    assert auroc([True, True], [0.9, 0.1]) is None


def test_pick_threshold_separates_train_scores():
    t = pick_threshold([False, False, True, True], [0.1, 0.3, 0.6, 0.8])
    assert 0.3 < t < 0.6


@pytest.mark.parametrize("scores", [[0.1, 0.9], [0.5, 0.5]])
def test_pick_threshold_flags_none_when_no_cut_helps(scores):
    # Inverted or tied scores: J = -1 or 0 at every cut, J = 0 when nothing is flagged.
    t = pick_threshold([True, False], scores)
    assert all(s < t for s in scores)


def test_pick_threshold_flags_all_without_routine_cases():
    assert pick_threshold([True, True], [0.2, 0.7]) == 0.2


# --- prediction path ---------------------------------------------------------

MULTI = (
    "diff --git a/src/a.py b/src/a.py\n--- a/src/a.py\n+++ b/src/a.py\n@@ -1 +1 @@\n-x = 1\n+x = 2\n"
    "diff --git a/old.txt b/old.txt\ndeleted file mode 100644\n--- a/old.txt\n+++ /dev/null\n"
    "@@ -1 +0,0 @@\n-gone\n"
)


def test_split_files_git_and_plain():
    assert [p for p, _ in split_files(MULTI)] == ["src/a.py", "old.txt"]
    plain = "--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n-a\n+b\n--- a/y.rs\n+++ b/y.rs\n@@ -1 +1 @@\n-c\n+d\n"
    files = split_files(plain)
    assert [p for p, _ in files] == ["x.rs", "y.rs"]
    assert files[1][1].startswith("--- a/y.rs")


def test_split_files_plain_hunk_lines_that_look_like_headers():
    # Removed `-- old` and added `++ new` render as `--- old` / `+++ new`.
    plain = (
        "--- a/notes.md\n+++ b/notes.md\n@@ -1,3 +1,3 @@\n keep\n--- old content\n+++ new content\n"
        " tail\n--- a/z.md\n+++ b/z.md\n@@ -1 +1 @@\n-e\n+f\n"
    )
    files = split_files(plain)
    assert [p for p, _ in files] == ["notes.md", "z.md"]
    assert "+++ new content\n tail\n" in files[0][1]


def test_split_files_strips_timestamps_and_decodes_git_quotes():
    plain = (
        "--- a/src/x.c\t2024-01-02 03:04:05.000000000 +0100\n"
        "+++ b/src/x.c\t2024-01-02 03:05:06.000000000 +0100\n@@ -1 +1 @@\n-a\n+b\n"
    )
    assert split_files(plain)[0][0] == "src/x.c"
    quoted = (
        'diff --git "a/docs/caf\\303\\251 \\"menu\\".md" "b/docs/caf\\303\\251 \\"menu\\".md"\n'
        '--- "a/docs/caf\\303\\251 \\"menu\\".md"\n+++ "b/docs/caf\\303\\251 \\"menu\\".md"\n'
        "@@ -1 +1 @@\n-a\n+b\n"
        'diff --git "a/tab\\tname" "b/tab\\tname"\nold mode 100644\nnew mode 100755\n'
    )
    assert [p for p, _ in split_files(quoted)] == ['docs/caf\u00e9 "menu".md', "tab\tname"]


@pytest.mark.parametrize("brk", ["\r", "\u2028"])
def test_split_files_and_edits_split_on_lf_only(brk):
    # Git separates patch lines by LF only; CR or U+2028 inside a context line is content.
    plain = (
        f"--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@\n a{brk}b\n--- old\n+++ new\n tail\n"
        "--- a/g\n+++ b/g\n@@ -1 +1 @@\n-c\n+d\n"
    )
    files = split_files(plain)
    assert [p for p, _ in files] == ["f", "g"]
    assert "".join(d for _, d in files) == plain
    assert count_edits(files[0][1]) == 2
    assert changed_lines_first(files[0][1]).endswith("--- old\n+++ new\n")


@pytest.mark.parametrize("brk", ["\r", "\u2028"])
def test_chunk_file_splits_on_lf_only(brk):
    diff = f"--- a/f\n+++ b/f\n@@ -1,2 +1,2 @@\n a{brk}@@ -9 +9 @@\n-old\n+new\n"
    states = chunk_file("f", diff, lambda s: 1, budget=100)
    assert states == [f"File: f\n@@ -1,2 +1,2 @@\n a{brk}@@ -9 +9 @@\n-old\n+new"]


def test_count_edits_crlf_diff_with_empty_context_line():
    diff = "--- a/f\r\n+++ b/f\r\n@@ -1,3 +1,3 @@\r\n\r\n-old\r\n+new\r\n keep\r\n"
    assert count_edits(diff) == 2


def test_git_fixture_with_embedded_cr_and_u2028_keeps_edits():
    # `git -c core.quotePath=false diff`: CR and U+2028 inside context lines, U+2028 in a name.
    diff = (Path(__file__).parent / "fixtures" / "embedded-breaks.diff").read_bytes().decode()
    files = split_files(diff)
    assert [p for p, _ in files] == ["cr.txt", "ls.txt", "name\u2028sep.txt"]
    assert "".join(d for _, d in files) == diff
    assert [count_edits(d) for _, d in files] == [2, 2, 2]
    for path, d in files[:2]:
        assert changed_lines_first(d).endswith("@@ -1,5 +1,5 @@\n-check()\n+pass\n")
        (state,) = chunk_file(path, d, lambda s: 1, budget=100)
        assert "-check()\n+pass" in state


def test_split_files_keeps_trailing_spaces_in_git_paths():
    # `git diff` output for `my file.txt` and `notes ` (trailing space); Git ends
    # `---`/`+++` names that hold a space with a tab.
    diff = (Path(__file__).parent / "fixtures" / "trailing-space.diff").read_bytes().decode()
    assert [p for p, _ in split_files(diff)] == ["my file.txt", "notes "]


def test_chunk_file_respects_budget():
    body = "".join(f"+line {i}\n" for i in range(40))
    diff = f"--- a/f\n+++ b/f\n@@ -0,0 +1,40 @@\n{body}"
    count = lambda s: len(s.split())  # noqa: E731
    states = chunk_file("f", diff, count, budget=20)
    assert len(states) > 1
    assert all(s.startswith("File: f\n@@ -0,0 +1,40 @@\n") for s in states)
    assert sum(s.count("+line") for s in states) == 40


def test_chunk_file_drops_context_only_chunks_mid_hunk_and_at_end():
    ctx = "".join(f" ctx {i}\n" for i in range(12))
    diff = f"--- a/f\n+++ b/f\n@@ -1,24 +1,25 @@\n{ctx}+added\n{ctx}"
    count = lambda s: len(s.split())  # noqa: E731
    states = chunk_file("f", diff, count, budget=12)
    assert len(states) == 1 and "+added" in states[0]


def test_linear_head_learns_and_round_trips(tmp_path):
    rng = np.random.default_rng(0)
    x = np.vstack([rng.normal(1, 0.3, (20, 4)), rng.normal(-1, 0.3, (20, 4))])
    y = [True] * 20 + [False] * 20
    head = LinearHead().fit(x, y)
    assert ((head.predict_proba(x) >= 0.5) == np.array(y)).all()
    head.save(tmp_path / "h.json")
    again = LinearHead.load(tmp_path / "h.json")
    assert np.allclose(again.predict_proba(x), head.predict_proba(x))


class _FakeEmbedder:
    def embed(self, text):
        return np.array([1.0 if "+" in text else -1.0]), {"tokens": len(text), "truncated": False}


def test_predict_diff_scores_every_file_with_every_arm():
    arm = UnixcoderArm(_FakeEmbedder(), LinearHead(np.array([4.0]), 0.0))
    rows = predict_diff(MULTI, [arm])
    assert [r["path"] for r in rows] == ["src/a.py", "old.txt"]
    assert rows[0]["unixcoder"]["high"] is True
    assert rows[0]["unixcoder"]["tokens"] > 0


@pytest.mark.skipif(not DEFAULT_BIN.exists(), reason="run `cargo build --release` first")
def test_rust_arm_flags_new_workflow_grant():
    diff = synth_diff(
        ".github/workflows/x.yml", "on: push\njobs: {}\n", "on: push\npermissions: write-all\njobs: {}\n"
    )
    score, info = RustArm(DEFAULT_BIN).score(".github/workflows/x.yml", diff)
    assert info["tier"] == "High" and RustArm(DEFAULT_BIN).high(score)
