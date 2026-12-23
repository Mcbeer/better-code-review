"""Offline tests for the opt-in Laya advisory stage. No models, no network."""

from __future__ import annotations

import json
import os
import re
import stat
from pathlib import Path

import pytest

from pilot import advisory, blind
from pilot.data import split_files

A = "diff --git a/src/auth.py b/src/auth.py\n--- a/src/auth.py\n+++ b/src/auth.py\n@@ -1,2 +1,2 @@\n ctx\n-check()\n+pass\n"
B = "diff --git a/README.md b/README.md\n--- a/README.md\n+++ b/README.md\n@@ -1 +1 @@\n-old doc\n+new doc\n"
MODE_ONLY = "diff --git a/run.sh b/run.sh\nold mode 100644\nnew mode 100755\n"
DIFF = A + B + MODE_ONLY
SECRET = "SECRET-7f3a"


def _bind(head="b" * 40, pr=7):
    return advisory.make_binding("octo/repo", pr, "a" * 40, head)


class _FakeLaya:
    name = "laya"
    budget = 272

    def __init__(self):
        self.seen = []

    def score(self, path, text):
        self.seen.append((path, text))
        if "README" in path:
            return 0.1, {"chunks": 1}
        return 0.9, {"chunks": 2}

    def high(self, score):
        return score >= advisory.PILOT_THRESHOLD


def _labels(path, rows):
    path.write_text("id,label,note\n" + "".join(f'{i},{l},"{n}"\n' for i, l, n in rows))
    return path


def test_prepare_writes_private_blind_feedback_bound_to_revision(tmp_path):
    out = tmp_path / "o"
    assert advisory.prepare(out, DIFF, _bind()) == {"items": 2, "skipped_files": 1}
    fb = out / advisory.FEEDBACK
    for f in fb.iterdir():
        assert stat.S_IMODE(f.stat().st_mode) == 0o600
    assert stat.S_IMODE(fb.stat().st_mode) == 0o700
    manifest, items = advisory.load_feedback(fb)
    ids = [e["id"] for e in manifest["items"]]
    assert ids == sorted(ids) and all(re.fullmatch(r"item-[0-9a-f]{16}", i) for i in ids)
    assert manifest["binding"]["head_sha"] == "b" * 40
    sheet = (fb / blind.SHEET).read_text()
    payload = sheet.split('id="items">')[1]
    assert not re.search(r"score|threshold|laya|High", payload)
    assert "default-src 'none'" in sheet
    assert not (out / advisory.PREDICTIONS).exists()
    with pytest.raises(blind.BlindError):
        advisory.prepare(out, DIFF, _bind())  # never overwrite


def test_ids_change_with_revision_and_file_diff():
    base = advisory.item_id(_bind(), "x", "d")
    assert base == advisory.item_id(_bind(), "x", "d")
    assert base != advisory.item_id(_bind(head="c" * 40), "x", "d")
    assert base != advisory.item_id(_bind(pr=8), "x", "d")
    assert base != advisory.item_id(_bind(), "x", "e")
    assert base != advisory.item_id(_bind(), "y", "d")


@pytest.mark.parametrize("args", [
    ("octo", 1, "a" * 40, "b" * 40),
    ("octo/../x", 1, "a" * 40, "b" * 40),
    ("octo/repo", 0, "a" * 40, "b" * 40),
    ("octo/repo", 1, "main", "b" * 40),
    ("octo/repo", 1, "a" * 40, "B" * 40),
])
def test_binding_rejects_bad_values(args):
    with pytest.raises(blind.BlindError):
        advisory.make_binding(*args)


def test_predict_is_separate_advisory_and_uncalibrated(tmp_path):
    out = tmp_path / "o"
    advisory.prepare(out, DIFF, _bind())
    fake = _FakeLaya()
    assert advisory.predict(out, lambda: fake) == {"items": 2, "errors": 0}
    assert sorted(p for p, _ in fake.seen) == ["README.md", "src/auth.py"]
    assert {t for _, t in fake.seen} == {A, B}  # original file diff, no selection
    pred = json.loads((out / advisory.PREDICTIONS / advisory.PREDICTIONS_FILE).read_text())
    assert pred["advisory"] is True and pred["calibrated"] is False
    assert pred["binding"] == _bind()
    assert pred["pilot_threshold"] == advisory.PILOT_THRESHOLD
    text = json.dumps(pred)
    assert "check()" not in text and "README" not in text and "auth" not in text  # no source, no paths
    assert sorted(p["above_pilot_threshold"] for p in pred["items"]) == [False, True]
    with pytest.raises(blind.BlindError):
        advisory.predict(out, lambda: fake)


def test_feedback_roundtrip_validate_and_export(tmp_path):
    out = tmp_path / "o"
    advisory.prepare(out, DIFF, _bind())
    advisory.predict(out, _FakeLaya)
    fb = out / advisory.FEEDBACK
    manifest, _ = advisory.load_feedback(fb)
    by_path = {e["path"]: e["id"] for e in manifest["items"]}
    labels = _labels(tmp_path / "labels.csv",
                     [(by_path["src/auth.py"], "critical", "removes check, ok"),
                      (by_path["README.md"], "", "")])
    assert advisory.validate(fb, labels) == {
        "items": 2, "head_sha": "b" * 40, "critical": 1, "routine": 0, "unsure": 0, "missing": 1}
    pred = out / advisory.PREDICTIONS / advisory.PREDICTIONS_FILE
    dest = tmp_path / "export" / "feedback.jsonl"
    assert advisory.export(fb, labels, dest, pred) == {"records": 1, "with_predictions": 1}
    assert stat.S_IMODE(dest.stat().st_mode) == 0o600
    (rec,) = blind._read_jsonl(dest)
    assert rec["label"] == "critical" and rec["label_source"] == "human"
    assert rec["note"] == "removes check, ok"
    assert (rec["repository"], rec["pr_number"], rec["head_sha"]) == ("octo/repo", 7, "b" * 40)
    assert rec["path"] == "src/auth.py" and rec["laya"]["above_pilot_threshold"] is True
    assert "diff" not in rec
    with pytest.raises(blind.BlindError):
        advisory.export(fb, labels, dest)  # never overwrite
    with_diff = tmp_path / "with-diff.jsonl"
    advisory.export(fb, labels, with_diff, include_diff=True)
    assert blind._read_jsonl(with_diff)[0]["diff"] == A


@pytest.fixture
def umask_022():
    old = os.umask(0o022)
    yield
    os.umask(old)


def _labelled(tmp_path):
    out = tmp_path / "o"
    advisory.prepare(out, DIFF, _bind())
    manifest, _ = advisory.load_feedback(out / advisory.FEEDBACK)
    labels = _labels(tmp_path / "labels.csv", [(manifest["items"][0]["id"], "critical", "n")])
    return out / advisory.FEEDBACK, labels


def test_export_is_private_from_creation(tmp_path, monkeypatch, umask_022):
    fb, labels = _labelled(tmp_path)
    os.umask(0o022)  # prepare sets 077 for the process
    calls, real_open = [], os.open

    def spy(path, flags, mode=0o777, *a, **k):
        calls.append((Path(path).name, flags, mode))
        return real_open(path, flags, mode, *a, **k)

    monkeypatch.setattr(os, "open", spy)
    shared = tmp_path / "shared"
    shared.mkdir(mode=0o755)
    dest = shared / "new" / "deeper" / "feedback.jsonl"
    advisory.export(fb, labels, dest, include_diff=True)
    (name, flags, mode), = [c for c in calls if c[0] == "feedback.jsonl"]
    assert mode == 0o600 and flags & os.O_EXCL and flags & os.O_NOFOLLOW and flags & os.O_CREAT
    assert stat.S_IMODE(dest.stat().st_mode) == 0o600
    for new_dir in (shared / "new", shared / "new" / "deeper"):
        assert stat.S_IMODE(new_dir.stat().st_mode) == 0o700
    assert stat.S_IMODE(shared.stat().st_mode) == 0o755  # existing parent untouched


def test_export_refuses_existing_file_and_symlinks(tmp_path, umask_022):
    fb, labels = _labelled(tmp_path)
    existing = tmp_path / "existing.jsonl"
    existing.write_text("keep")
    with pytest.raises(blind.BlindError, match="already exists"):
        advisory.export(fb, labels, existing)
    assert existing.read_text() == "keep"
    target = tmp_path / "target.txt"
    target.write_text("keep")
    link = tmp_path / "link.jsonl"
    link.symlink_to(target)
    with pytest.raises(blind.BlindError, match="already exists"):
        advisory.export(fb, labels, link)
    assert target.read_text() == "keep"
    dangling = tmp_path / "dangling.jsonl"
    dangling.symlink_to(tmp_path / "missing.txt")
    with pytest.raises(blind.BlindError, match="already exists"):
        advisory.export(fb, labels, dangling)
    assert not (tmp_path / "missing.txt").exists()


def test_shared_write_keeps_overwrite_but_never_follows_symlink(tmp_path, umask_022):
    f = tmp_path / "f"
    f.write_text("old")
    f.chmod(0o644)
    blind._write(f, "new")
    assert f.read_text() == "new" and stat.S_IMODE(f.stat().st_mode) == 0o600
    target = tmp_path / "t"
    target.write_text("keep")
    (tmp_path / "l").symlink_to(target)
    with pytest.raises(OSError):
        blind._write(tmp_path / "l", "x")
    assert target.read_text() == "keep"


def test_labels_from_another_revision_fail(tmp_path):
    old, new = tmp_path / "old", tmp_path / "new"
    advisory.prepare(old, DIFF, _bind(head="c" * 40))
    advisory.prepare(new, DIFF, _bind())
    old_manifest, _ = advisory.load_feedback(old / advisory.FEEDBACK)
    labels = _labels(tmp_path / "l.csv", [(old_manifest["items"][0]["id"], "routine", "")])
    assert advisory.validate(old / advisory.FEEDBACK, labels)["routine"] == 1
    with pytest.raises(blind.BlindError):
        advisory.validate(new / advisory.FEEDBACK, labels)
    advisory.predict(old, _FakeLaya)
    new_labels = _labels(tmp_path / "n.csv", [])
    with pytest.raises(blind.BlindError):  # predictions of another revision
        advisory.export(new / advisory.FEEDBACK, new_labels, tmp_path / "x.jsonl",
                        old / advisory.PREDICTIONS / advisory.PREDICTIONS_FILE)


def test_tampered_manifest_or_items_fail(tmp_path):
    out = tmp_path / "o"
    advisory.prepare(out, DIFF, _bind())
    fb = out / advisory.FEEDBACK
    manifest = json.loads((fb / advisory.MANIFEST).read_text())
    manifest["binding"]["head_sha"] = "c" * 40
    (fb / advisory.MANIFEST).write_text(json.dumps(manifest))
    with pytest.raises(blind.BlindError):
        advisory.load_feedback(fb)
    out2 = tmp_path / "o2"
    advisory.prepare(out2, DIFF, _bind())
    items = (out2 / advisory.FEEDBACK / blind.ITEMS).read_text()
    (out2 / advisory.FEEDBACK / blind.ITEMS).write_text(items.replace("+pass", "+pass2"))
    with pytest.raises(blind.BlindError):
        advisory.load_feedback(out2 / advisory.FEEDBACK)


def _cli(capsys, *argv) -> str:
    with pytest.raises(SystemExit) as exc:
        advisory.main(list(argv))
    assert exc.value.code == 2
    out, err = capsys.readouterr()
    assert out == "" and err.startswith("advisory: ")
    assert SECRET not in err and "Traceback" not in err
    return err


def test_cli_counts_only_and_redacted_errors(capsys, tmp_path):
    diff = tmp_path / "pr.diff"
    diff.write_text(A.replace("check()", SECRET))
    out = tmp_path / "o"
    advisory.main(["prepare", "--out", str(out), "--diff", str(diff), "--repository", "octo/repo",
                   "--pr", "3", "--base-sha", "a" * 40, "--head-sha", "b" * 40])
    printed = capsys.readouterr().out
    assert json.loads(printed) == {"items": 1, "skipped_files": 0}
    assert SECRET not in printed and "item-" not in printed
    _cli(capsys, "prepare", "--out", str(tmp_path / "p"), "--diff", str(tmp_path / f"{SECRET}.diff"),
         "--repository", "o/r", "--pr", "1", "--base-sha", "a" * 40, "--head-sha", "b" * 40)
    _cli(capsys, "prepare", "--out", str(tmp_path / "p"), "--diff", str(diff), "--repository", SECRET,
         "--pr", "1", "--base-sha", "a" * 40, "--head-sha", "b" * 40)
    labels = _labels(tmp_path / "l.csv", [(SECRET, "critical", "")])
    _cli(capsys, "validate", "--feedback", str(out / advisory.FEEDBACK), "--labels", str(labels))


def _prepare_cli(out, diff_file, capsys):
    advisory.main(["prepare", "--out", str(out), "--diff", str(diff_file), "--repository", "octo/repo",
                   "--pr", "3", "--base-sha", "a" * 40, "--head-sha", "b" * 40])
    capsys.readouterr()
    return advisory.load_feedback(out / advisory.FEEDBACK)


def test_cli_keeps_exact_bytes_lf_and_crlf_differ(capsys, tmp_path):
    lf, crlf = tmp_path / "lf.diff", tmp_path / "crlf.diff"
    lf.write_bytes(A.encode())
    crlf.write_bytes(A.replace("\n", "\r\n").encode())
    m_lf, items_lf = _prepare_cli(tmp_path / "o-lf", lf, capsys)
    m_crlf, items_crlf = _prepare_cli(tmp_path / "o-crlf", crlf, capsys)
    assert items_lf[0]["diff"] == A
    assert items_crlf[0]["diff"].encode() == crlf.read_bytes()  # CRLF kept through split and storage
    assert m_lf["items"][0]["path"] == m_crlf["items"][0]["path"] == "src/auth.py"
    assert m_lf["items"][0]["diff_sha256"] != m_crlf["items"][0]["diff_sha256"]
    assert m_lf["items"][0]["id"] != m_crlf["items"][0]["id"]
    fb = tmp_path / "o-crlf" / advisory.FEEDBACK
    labels = _labels(tmp_path / "l.csv", [(m_crlf["items"][0]["id"], "routine", "")])
    assert advisory.validate(fb, labels)["routine"] == 1
    with pytest.raises(blind.BlindError):  # CRLF labels do not fit the LF revision
        advisory.validate(tmp_path / "o-lf" / advisory.FEEDBACK, labels)
    dest = tmp_path / "crlf.jsonl"
    advisory.export(fb, labels, dest, include_diff=True)
    (rec,) = blind._read_jsonl(dest)
    assert rec["diff"].encode() == crlf.read_bytes()


def test_embedded_cr_and_u2028_round_trip_through_jsonl(capsys, tmp_path):
    fixture = Path(__file__).parent / "fixtures" / "embedded-breaks.diff"
    out = tmp_path / "o"
    manifest, items = _prepare_cli(out, fixture, capsys)
    assert sorted(e["path"] for e in manifest["items"]) == ["cr.txt", "ls.txt", "name\u2028sep.txt"]
    assert "".join(sorted(i["diff"] for i in items)) == "".join(
        sorted(d for _, d in split_files(fixture.read_bytes().decode())))
    fb = out / advisory.FEEDBACK
    labels = _labels(tmp_path / "l.csv", [(e["id"], "routine", "") for e in manifest["items"]])
    dest = tmp_path / "x.jsonl"
    advisory.export(fb, labels, dest, include_diff=True)
    assert {r["diff"] for r in blind._read_jsonl(dest)} == {i["diff"] for i in items}
    for f in (fb / blind.ITEMS, fb / advisory.MANIFEST, dest):
        raw = f.read_bytes()
        assert b"\r" not in raw and "\u2028".encode() not in raw  # escaped in JSON


def test_cli_rejects_invalid_utf8_without_echo(capsys, tmp_path):
    bad = tmp_path / "bad.diff"
    bad.write_bytes(A.encode() + b"+\xff\xfe" + SECRET.encode() + b"\n")
    out = tmp_path / "o"
    err = _cli(capsys, "prepare", "--out", str(out), "--diff", str(bad), "--repository", "octo/repo",
               "--pr", "3", "--base-sha", "a" * 40, "--head-sha", "b" * 40)
    assert "not valid UTF-8" in err
    assert not out.exists()


def test_predict_cli_fails_closed_without_isolation(capsys, monkeypatch, tmp_path):
    out = tmp_path / "o"
    advisory.prepare(out, DIFF, _bind())
    monkeypatch.setattr(blind, "network_isolated", lambda: False)
    assert "network is not isolated" in _cli(capsys, "predict", "--out", str(out))
    assert not (out / advisory.PREDICTIONS).exists()
