"""Offline tests for the blind paired experiment. No models, no network."""

from __future__ import annotations

import json
import re
import shutil
import socket
import stat
import subprocess
import sys
from pathlib import Path

import pytest

from pilot import blind
from pilot.select import changed_lines_first

FILE = (
    "diff --git a/src/a.py b/src/a.py\nindex 111..222 100644\n--- a/src/a.py\n+++ b/src/a.py\n"
    "@@ -1,4 +1,4 @@\n keep 1\n--- removed dashes\n+++ added pluses\n keep 2\n"
    "@@ -10,2 +10,2 @@\n ctx\n-old\n+new\n\\ No newline at end of file\n"
)
SECOND = "diff --git a/b.txt b/b.txt\n--- a/b.txt\n+++ b/b.txt\n@@ -1 +1 @@\n-x\n+y\n"
MODE_ONLY = "diff --git a/run.sh b/run.sh\nold mode 100644\nnew mode 100755\n"


def test_changed_lines_first_keeps_path_hunks_and_edits_only():
    assert changed_lines_first(FILE) == (
        "--- a/src/a.py\n+++ b/src/a.py\n@@ -1,4 +1,4 @@\n--- removed dashes\n+++ added pluses\n"
        "@@ -10,2 +10,2 @@\n-old\n+new\n"
    )


def test_prepare_writes_private_anonymous_files(tmp_path):
    work = tmp_path / "w"
    result = blind.prepare(work, [("secret-pr-17.diff", FILE + SECOND + MODE_ONLY)])
    assert result == {"items": 2, "sources": 1, "skipped_files": 1}
    assert stat.S_IMODE(work.stat().st_mode) == 0o700
    for f in work.iterdir():
        assert stat.S_IMODE(f.stat().st_mode) == 0o600
    items = blind._read_jsonl(work / blind.ITEMS)
    ids = [i["id"] for i in items]
    assert ids == sorted(ids) and all(re.fullmatch(r"item-[0-9a-f]{8}", i) for i in ids)
    sheet = (work / blind.SHEET).read_text()
    for public in (blind.ITEMS, blind.SHEET, blind.TEMPLATE):
        assert "secret-pr-17" not in (work / public).read_text()
    assert "secret-pr-17.diff" in (work / blind.KEY).read_text()
    assert all(i in sheet for i in ids)
    assert not re.search(r"score|p\(A\)|tier|High", sheet.split('id="items">')[1])
    with pytest.raises(blind.BlindError):
        blind.prepare(work, [("x", SECOND)])  # never overwrite a prepared run


def test_collect_keeps_one_line_edit_that_looks_like_headers():
    # `-- old` -> `++ new` renders as `--- old` / `+++ new` inside the hunk.
    diff = "--- a/n.md\n+++ b/n.md\n@@ -1 +1 @@\n--- old\n+++ new\n"
    items, _, skipped = blind.collect([("s", diff)])
    assert (len(items), skipped) == (1, 0)
    assert blind.collect([("s", MODE_ONLY)])[2] == 1


def test_sheet_embeds_hostile_diff_safely(tmp_path):
    hostile = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+</script><img src=x onerror=alert(1)>\n"
    blind.prepare(tmp_path / "w", [("s", hostile)])
    sheet = (tmp_path / "w" / blind.SHEET).read_text()
    payload = sheet.split('id="items">')[1].split("</script>")[0]
    assert "<" not in payload
    assert json.loads(payload)[0]["diff"] == hostile
    assert "default-src 'none'" in sheet


class _Fake:
    def __init__(self, name):
        self.name, self.seen = name, []

    def score(self, path, text):
        self.seen.append(text)
        return float(text.count(" ")), {"tokens": len(text), "truncated": False, "chunks": 1}

    def high(self, score):
        return score >= 3


def test_run_items_pairs_variants_on_one_arm_and_rust_on_original():
    items = [{"id": "item-1", "diff": FILE}]
    rust, model = _Fake("rust"), _Fake("unixcoder")
    rows = blind.run_items(items, [(rust, ["baseline"]), (model, ["baseline", "selection"])])
    assert rust.seen == [FILE]
    assert model.seen == [FILE, changed_lines_first(FILE)]
    assert set(rows[0]["unixcoder"]) == {"baseline", "selection"}
    assert set(rows[0]["rust"]) == {"baseline"}
    assert all("ms" in cell for cell in rows[0]["unixcoder"].values())


def _rows():
    def c(high, score):
        return {"score": score, "high": high, "ms": 1.0, "tokens": 9, "truncated": False, "chunks": 1}

    return [
        {"id": "a", "rust": {"baseline": c(True, 1)},
         "unixcoder": {"baseline": c(True, .9), "selection": c(True, .8)}},
        {"id": "b", "rust": {"baseline": c(False, 0)},
         "unixcoder": {"baseline": c(True, .7), "selection": c(False, .2)}},
        {"id": "c", "rust": {"baseline": {"error": "CalledProcessError", "ms": 1.0}},
         "unixcoder": {"baseline": c(False, .1), "selection": c(False, .1)}},
    ]


def test_summary_reports_no_accuracy():
    s = blind.summary(_rows())
    text = json.dumps(s)
    for word in ("recall", "precision", "auroc", "false_high", "label"):
        assert word not in text
    assert s["coverage"]["rust.baseline"] == {"scored": 2, "errors": 1}
    assert s["flips"]["unixcoder"] == {"to_high": 0, "from_high": 1}
    assert s["disagreements"]["rust.baseline vs unixcoder.baseline"] == {"compared": 2, "differ": 1}
    assert s["length"]["unixcoder.selection"]["truncated"] == 0
    assert all(k not in text for k in ('"a"', '"b"', '"c"'))


def test_score_joins_by_id_and_skips_unsure(tmp_path):
    labels = tmp_path / "labels.csv"
    labels.write_text('id,label,note\nb,routine,"x, y"\na,critical,\nc,unsure,\n')
    got = blind.read_labels(labels, {"a", "b", "c"})
    out = blind.score(_rows(), got)
    assert out["labels"] == {"critical": 1, "routine": 1, "unsure": 1, "missing": 0}
    u = out["arms"]["unixcoder.selection"]
    assert (u["tp"], u["fp"], u["n"]) == (1, 0, 2)
    assert out["paired"]["unixcoder"] == {"n": 2, "only_baseline_right": 0, "only_selection_right": 1}
    labels.write_text("id,label,note\nzzz,critical,\n")
    with pytest.raises(blind.BlindError):
        blind.read_labels(labels, {"a"})


# --- redacted CLI errors -----------------------------------------------------

SECRET = "SECRET-7f3a"


def _cli(capsys, *argv) -> str:
    with pytest.raises(SystemExit) as exc:
        blind.main(list(argv))
    assert exc.value.code == 2
    out, err = capsys.readouterr()
    assert out == "" and err.startswith("blind: ")
    assert SECRET not in err and "Traceback" not in err
    return err


@pytest.fixture
def scored(tmp_path):
    work = tmp_path / SECRET
    blind.private_dir(work)
    blind._write(work / blind.OUTPUTS, blind._jsonl(_rows()))
    return work


def test_cli_errors_do_not_echo_private_text(capsys, tmp_path, scored):
    _cli(capsys, "prepare", "--workdir", str(tmp_path / "w"), "--diff", str(tmp_path / f"{SECRET}.diff"))
    _cli(capsys, "summary", "--workdir", str(scored), f"--{SECRET}")
    labels = tmp_path / "labels.csv"
    labels.write_text(f"id,label,note\na,{SECRET},\n")
    assert "unknown label" in _cli(capsys, "score", "--workdir", str(scored), "--labels", str(labels))
    labels.write_text(f"id,label,note\n{SECRET},critical,\n")
    _cli(capsys, "score", "--workdir", str(scored), "--labels", str(labels))
    labels.write_bytes(b"id,label,note\na,\xff\xfe" + SECRET.encode() + b",\n")
    _cli(capsys, "score", "--workdir", str(scored), "--labels", str(labels))
    labels.write_text(f"wrong,{SECRET}\nx,y\n")
    _cli(capsys, "score", "--workdir", str(scored), "--labels", str(tmp_path / f"{SECRET}.csv"))
    _cli(capsys, "score", "--workdir", str(scored), "--labels", str(labels))
    (scored / blind.OUTPUTS).write_text(f"{{{SECRET}\n")
    assert "malformed input" in _cli(capsys, "summary", "--workdir", str(scored))


# --- network isolation -------------------------------------------------------


def _net(tmp_path, route="", route6=""):
    net = tmp_path / "net"
    net.mkdir(parents=True)
    (net / "route").write_text("Iface\tDestination\tGateway\n" + route)
    (net / "ipv6_route").write_text(route6)
    return net


def test_network_isolated_needs_loopback_only_and_no_routes(tmp_path):
    lo = lambda: [(1, "lo")]  # noqa: E731
    assert blind.network_isolated(_net(tmp_path), lo)
    reject_on_lo = "0" * 32 + " 00 " + "0" * 32 + " 00 " + "0" * 32 + " ffffffff 1 0 00200200 lo\n"
    assert blind.network_isolated(_net(tmp_path / "r", route6=reject_on_lo), lo)
    assert not blind.network_isolated(_net(tmp_path / "a"), lambda: [(1, "lo"), (2, "eth0")])
    assert not blind.network_isolated(_net(tmp_path / "b", route="eth0\t00000000\t0101A8C0\n"), lo)
    assert not blind.network_isolated(_net(tmp_path / "c", route6="fe80 64 eth0\n"), lo)
    assert not blind.network_isolated(tmp_path / "missing", lo)


def test_run_fails_closed_without_isolation(capsys, monkeypatch, scored):
    (scored / blind.OUTPUTS).unlink()
    monkeypatch.setattr(blind, "network_isolated", lambda: False)
    err = _cli(capsys, "run", "--workdir", str(scored), "--artifacts", str(scored))
    assert "network is not isolated" in err
    assert not (scored / blind.OUTPUTS).exists()


def _unshare(code: str) -> subprocess.CompletedProcess:
    cmd = ["unshare", "--user", "--map-root-user", "--net", "--", sys.executable, "-c", code]
    return subprocess.run(cmd, cwd=Path(blind.__file__).parents[1], capture_output=True, text=True)


@pytest.mark.skipif(shutil.which("unshare") is None or _unshare("pass").returncode != 0,
                    reason="unprivileged network namespaces not available")
def test_namespace_is_isolated_and_child_cannot_connect():
    assert _unshare("from pilot.blind import network_isolated as n; print(n())").stdout.strip() == "True"
    child = (
        "import subprocess, sys; sys.exit(subprocess.run([sys.executable, '-c', "
        "'import socket; socket.create_connection((\"192.0.2.1\", 9), timeout=2)']).returncode)"
    )
    assert _unshare(child).returncode != 0  # TEST-NET-1 address: unreachable, no traffic


def test_deny_network_blocks_connections(monkeypatch):
    # Restore the real functions after the test.
    monkeypatch.setattr(socket.socket, "connect", socket.socket.connect)
    monkeypatch.setattr(socket.socket, "connect_ex", socket.socket.connect_ex)
    monkeypatch.setattr(socket, "create_connection", socket.create_connection)
    monkeypatch.setattr(socket, "getaddrinfo", socket.getaddrinfo)
    blind.deny_network()
    with pytest.raises(OSError, match="network disabled"):
        socket.create_connection(("127.0.0.1", 9))
    with pytest.raises(OSError, match="network disabled"):
        socket.socket().connect(("127.0.0.1", 9))
