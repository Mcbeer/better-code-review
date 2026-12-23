"""Offline tests for the reviewer feedback collector. Synthetic responses only."""

from __future__ import annotations

import json
import subprocess

import pytest

from pilot import feedback

HEAD, OLD = "a" * 40, "b" * 40


def _body(head=HEAD, shown="hold", human="would_approve", reason=None):
    lines = [feedback.MARKER, f"head: {head}", f"shown: {shown}", f"human: {human}"]
    return "\n".join(lines + ([f"reason: {reason}"] if reason is not None else []))


def _c(id_, body, user=1, assoc="MEMBER", kind="User"):
    return {"id": id_, "body": body, "author_association": assoc,
            "user": {"id": user, "login": f"person{user}", "type": kind}}


def _api(comments, head=HEAD, *later_heads):
    calls, heads = [], [head, *later_heads]

    def api(path):
        calls.append(path)
        if path.startswith("repos/o/r/pulls/7"):
            return {"head": {"sha": heads.pop(0) if len(heads) > 1 else heads[0]}}
        page = int(path.rsplit("page=", 1)[1])
        size = feedback.PER_PAGE
        return comments[(page - 1) * size: page * size]

    api.calls = calls
    return api


def test_parse_is_strict():
    assert feedback.parse(_body(reason="tests\x1b[31m ok"))["reason"] == "tests[31m ok"
    assert feedback.parse(_body().replace("\n", "\r\n"))["human"] == "would_approve"
    assert feedback.parse(_body(head="c" * 64))["head"] == "c" * 64  # SHA-256 Git
    for bad in [_body(head="a" * 12), _body(head="a" * 41), _body(head="a" * 63),
                _body(head="a" * 65), _body(head="A" * 40), _body(shown="unsure"), _body(human="yes"),
                _body() + "\nhuman: hold", _body() + "\nnote: x", "hi\n" + _body(),
                "$(rm -rf /)", ""]:
        assert feedback.parse(bad) is None, bad


def test_agreeing_trusted_responses_on_current_head():
    api = _api([_c(1, _body(reason="small change")), _c(2, _body(), user=2, assoc="OWNER")])
    rec = feedback.collect("o/r", 7, HEAD, api)
    assert rec == {"repo": "o/r", "pr": 7, "head_sha": HEAD, "status": "ok",
                   "shown": "hold", "human": "would_approve",
                   "responses": 2, "stale": 0, "ignored": 0}
    assert "person" not in json.dumps(rec) and "small change" not in json.dumps(rec)
    rec = feedback.collect("o/r", 7, HEAD, api, include_reasons=True)
    assert rec["reasons"] == ["small change"]
    assert all(not p.startswith("repos/o/r/pulls/7/") for p in api.calls)


def test_bots_untrusted_and_other_text_are_ignored():
    api = _api([_c(1, _body(), kind="Bot", assoc="OWNER"), _c(2, _body(), user=2, assoc="NONE"),
                _c(3, "LGTM"), _c(4, _body(human="hold"), user=4, assoc="CONTRIBUTOR")])
    rec = feedback.collect("o/r", 7, HEAD, api)
    assert (rec["status"], rec["ignored"], rec["human"]) == ("missing", 3, None)


def test_stale_and_conflicting_are_conservative():
    stale = feedback.collect("o/r", 7, HEAD, _api([_c(1, _body(head=OLD))]))
    assert (stale["status"], stale["stale"], stale["human"]) == ("stale", 1, None)
    conflict = [_c(1, _body()), _c(2, _body(human="hold"), user=2)]
    rec = feedback.collect("o/r", 7, HEAD, _api(conflict))
    assert (rec["status"], rec["human"], rec["responses"]) == ("conflicting", None, 2)
    # A person's newer response replaces their older one.
    rec = feedback.collect("o/r", 7, HEAD, _api([_c(2, _body(human="hold")), _c(1, _body())]))
    assert (rec["status"], rec["human"], rec["responses"]) == ("ok", "hold", 1)


def test_pr_head_must_match():
    rec = feedback.collect("o/r", 7, HEAD, _api([_c(1, _body())], head=OLD))
    assert (rec["status"], rec["human"], rec["responses"]) == ("stale_head", None, 0)


def test_push_while_reading_comments_invalidates_the_result():
    api = _api([_c(1, _body())], HEAD, OLD)  # head moves after the comments are read
    rec = feedback.collect("o/r", 7, HEAD, api)
    assert (rec["status"], rec["human"], rec["responses"]) == ("stale_head", None, 0)
    assert [p.split("?")[0].rsplit("/", 1)[1] for p in api.calls] == ["7", "comments", "7"]


def test_sha256_head():
    head = "d" * 64
    rec = feedback.collect("o/r", 7, head, _api([_c(1, _body(head=head))], head))
    assert (rec["status"], rec["responses"]) == ("ok", 1)


def test_paginates_all_comments():
    filler = [_c(i, "chat") for i in range(1, feedback.PER_PAGE + 1)]
    api = _api(filler + [_c(500, _body())])
    assert feedback.collect("o/r", 7, HEAD, api)["status"] == "ok"
    assert sum("page=" in p for p in api.calls) == 2


@pytest.mark.parametrize("args", [("o/r; rm", 7, HEAD), ("o/r", 0, HEAD), ("o/r", 7, "A" * 40),
                                  ("o/r", 7, "a" * 39), ("o/r", 7, "a" * 50), ("o/r", 7, "a" * 65)])
def test_rejects_bad_inputs(args):
    with pytest.raises(ValueError):
        feedback.collect(*args, api=_api([]))


@pytest.mark.parametrize("repo", ["./r", "../r", "o/.", "o/..", ".../r", "o/..."])
def test_rejects_dot_only_repo_parts_before_any_request(repo):
    def api(path):
        raise AssertionError(f"unexpected request {path}")

    with pytest.raises(ValueError):
        feedback.collect(repo, 7, HEAD, api)
    assert feedback._REPO.fullmatch("o.x/.r") and feedback._REPO.fullmatch("o/r..")


def test_cli_reports_errors_without_output(capsys, monkeypatch):
    monkeypatch.setattr(feedback, "gh_api", lambda path: {"head": None} if "pulls" in path else [{}])
    assert feedback.main(["--repo", "o/r", "--pr", "7", "--head", HEAD]) == 0
    assert json.loads(capsys.readouterr().out)["status"] == "stale_head"
    pages = {"pulls": {"head": {"sha": HEAD}}, "comments": [_c(1, _body(reason="why"))]}
    monkeypatch.setattr(feedback, "gh_api", lambda path: pages["comments" if "page=" in path else "pulls"])
    assert feedback.main(["--repo", "o/r", "--pr", "7", "--head", HEAD]) == 0
    assert "reasons" not in json.loads(capsys.readouterr().out)
    assert feedback.main(["--repo", "o/r", "--pr", "7", "--head", HEAD, "--include-reasons"]) == 0
    out = capsys.readouterr().out
    assert out.endswith("}\n") and out.count("\n") == 1  # one JSONL record
    assert json.loads(out)["reasons"] == ["why"]
    assert feedback.main(["--repo", "bad", "--pr", "7", "--head", HEAD]) == 1
    assert capsys.readouterr().out == ""


@pytest.mark.parametrize("fail, message", [
    (subprocess.TimeoutExpired(["gh"], 30, output="SECRET-out", stderr="SECRET-err"),
     "error: gh api GET timed out after 30s\n"),
    (FileNotFoundError(2, "No such file", "gh"), "error: cannot run gh\n"),
])
def test_gh_timeout_or_missing_exits_cleanly(capsys, monkeypatch, fail, message):
    def run(args, **kw):
        assert kw["timeout"] == feedback.GH_TIMEOUT_S
        raise fail

    monkeypatch.setattr(feedback.subprocess, "run", run)
    assert feedback.main(["--repo", "o/r", "--pr", "7", "--head", HEAD]) == 1
    out = capsys.readouterr()
    assert (out.out, out.err) == ("", message)


def _serve(monkeypatch, pull, comments):
    monkeypatch.setattr(feedback, "gh_api", lambda path: comments if "page=" in path else pull)


GOOD_PULL = {"head": {"sha": HEAD}}
BAD = [
    (GOOD_PULL, [{**_c(1, _body()), "body": 5}]),
    (GOOD_PULL, [{**_c(1, _body()), "body": ["SECRET"]}]),
    (GOOD_PULL, [{**_c(1, _body()), "user": "SECRET"}]),
    *[(GOOD_PULL, [{**_c(1, _body()), "body": v}]) for v in (0, False, [])],  # falsey, not absent
    *[(GOOD_PULL, [{**_c(1, _body()), "user": v}]) for v in (0, False, [], "")],
    ({"head": "SECRET"}, []),
    ({"head": ["SECRET"]}, []),
    *[({"head": v}, []) for v in (0, False, [], "")],
    *[(GOOD_PULL, [_c(i, _body())]) for i in (None, True, 0, -1, "1")],  # comment id
    *[(GOOD_PULL, [_c(1, _body(), user=u)]) for u in (None, True, 0, "1")],  # vote author id
    (GOOD_PULL, ["SECRET"]),
]


@pytest.mark.parametrize("pull, comments", BAD)
def test_malformed_api_data_exits_cleanly(capsys, monkeypatch, pull, comments):
    _serve(monkeypatch, pull, comments)
    assert feedback.main(["--repo", "o/r", "--pr", "7", "--head", HEAD, "--include-reasons"]) == 1
    out = capsys.readouterr()
    assert (out.out, out.err) == ("", "error: unexpected API response\n")


def test_deleted_or_untrusted_users_stay_ignored(capsys, monkeypatch):
    deleted = {"id": 2, "body": _body(), "author_association": "MEMBER", "user": None}
    _serve(monkeypatch, GOOD_PULL, [deleted, _c(3, _body(), user=None, assoc="NONE")])
    assert feedback.main(["--repo", "o/r", "--pr", "7", "--head", HEAD]) == 0
    rec = json.loads(capsys.readouterr().out)
    assert (rec["status"], rec["responses"], rec["ignored"]) == ("missing", 0, 2)
