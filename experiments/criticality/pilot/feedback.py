"""Read-only collector of explicit PR-level reviewer feedback on the dry-run decision.

A trusted person posts one PR comment in this exact form (reason is optional):

    bcr-feedback v1
    head: <full lowercase head SHA: 40 hex (SHA-1) or 64 hex (SHA-256)>
    shown: would_approve | hold
    human: would_approve | hold | unsure
    reason: <one line>

`python -m pilot.feedback --repo o/r --pr 7 --head <sha>` reads the PR and its
comments with `gh api` GET requests only and prints one JSON record for offline
replay. Comment text is only parsed as data. Merges, reactions and file labels
are never feedback. Output holds no author names, comment bodies or patches,
and no reason text unless `--include-reasons` is given.
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from typing import Callable

MARKER = "bcr-feedback v1"
SHOWN = ("would_approve", "hold")
HUMAN = ("would_approve", "hold", "unsure")
TRUSTED = ("OWNER", "MEMBER", "COLLABORATOR")
KEYS = ("head", "shown", "human", "reason")
PER_PAGE, MAX_PAGES, MAX_REASON = 100, 50, 200
GH_TIMEOUT_S = 30  # per request
_REPO = re.compile(r"(?!\.+/)[A-Za-z0-9_.-]+/(?!\.+$)[A-Za-z0-9_.-]+")  # no `.`/`..` parts
_SHA = re.compile(r"[0-9a-f]{40}|[0-9a-f]{64}")  # SHA-1 or SHA-256 object names

Api = Callable[[str], object]


def gh_api(path: str) -> object:
    """One `gh api` GET request. Arguments go to `gh` directly, never to a shell."""
    try:
        out = subprocess.run(["gh", "api", "-X", "GET", path], capture_output=True,
                             text=True, timeout=GH_TIMEOUT_S)
    except subprocess.TimeoutExpired:
        raise RuntimeError(f"gh api GET timed out after {GH_TIMEOUT_S}s") from None
    except OSError:  # gh missing or not executable
        raise RuntimeError("cannot run gh") from None
    if out.returncode != 0:
        raise RuntimeError(f"gh api GET failed with exit {out.returncode}")
    return json.loads(out.stdout)


def parse(body: str) -> dict[str, str] | None:
    """Fields of a feedback comment, or None if the comment is not exactly valid."""
    lines = [line.rstrip("\r") for line in body.strip().split("\n")]
    if lines[0] != MARKER:
        return None
    fields: dict[str, str] = {}
    for line in lines[1:]:
        key, sep, value = line.partition(":")
        key, value = key.strip(), value.strip()
        if not sep or key not in KEYS or key in fields:
            return None
        fields[key] = value
    if not _SHA.fullmatch(fields.get("head", "")):
        return None
    if fields.get("shown") not in SHOWN or fields.get("human") not in HUMAN:
        return None
    reason = "".join(c for c in fields.get("reason", "") if c.isprintable())
    fields["reason"] = reason[:MAX_REASON]
    return fields


def _comments(api: Api, repo: str, pr: int) -> list[dict]:
    comments: list[dict] = []
    for page in range(1, MAX_PAGES + 1):
        batch = api(f"repos/{repo}/issues/{pr}/comments?per_page={PER_PAGE}&page={page}")
        if not isinstance(batch, list):
            raise RuntimeError("unexpected comments response")
        comments += batch
        if len(batch) < PER_PAGE:
            return comments
    raise RuntimeError("too many comments; refusing a partial result")


def _positive_id(v: object) -> bool:
    return type(v) is int and v > 0  # not bool, not null


def _trusted(c: dict) -> bool:
    user = c.get("user") or {}
    return user.get("type") == "User" and c.get("author_association") in TRUSTED


def _head_is(api: Api, repo: str, pr: int, head: str) -> bool:
    pull = api(f"repos/{repo}/pulls/{pr}")
    pr_head = pull.get("head") if isinstance(pull, dict) else None
    if pr_head is None:  # missing or null: not this head
        return False
    if not isinstance(pr_head, dict):  # also false, 0, [] or ""
        raise TypeError("unexpected PR head")  # main prints a fixed message
    return pr_head.get("sha") == head


def collect(repo: str, pr: int, head: str, api: Api | None = None,
            include_reasons: bool = False) -> dict:
    api = api or gh_api
    if not _REPO.fullmatch(repo) or pr < 1 or not _SHA.fullmatch(head):
        raise ValueError("need --repo owner/name, --pr > 0 and a full lowercase head SHA")
    record = {"repo": repo, "pr": pr, "head_sha": head, "status": "stale_head",
              "shown": None, "human": None, "responses": 0, "stale": 0, "ignored": 0}
    if include_reasons:
        record["reasons"] = []
    if not _head_is(api, repo, pr, head):
        return record
    comments = _comments(api, repo, pr)
    if not _head_is(api, repo, pr, head):  # a push during the read invalidates it
        return record
    record["status"] = "missing"
    latest: dict[int, dict[str, str]] = {}  # most recently created valid response per person
    if not all(isinstance(c, dict) and _positive_id(c.get("id")) for c in comments):
        raise TypeError("unexpected comment id")  # main prints a fixed message
    for c in sorted(comments, key=lambda c: c["id"]):
        body, user = c.get("body"), c.get("user")
        body = "" if body is None else body  # only missing or null means absent
        user = {} if user is None else user
        if not isinstance(body, str) or not isinstance(user, dict):
            raise TypeError("unexpected comment")
        fields = parse(body)
        if fields is None:
            continue  # not feedback
        if not _trusted(c):
            record["ignored"] += 1
        elif fields["head"] != head:
            record["stale"] += 1
        elif not _positive_id(user.get("id")):
            raise TypeError("unexpected comment author")
        else:
            latest[user["id"]] = fields
    responses = list(latest.values())
    record["responses"] = len(responses)
    if not responses:
        record["status"] = "stale" if record["stale"] else "missing"
        return record
    if len({(r["shown"], r["human"]) for r in responses}) > 1:
        record["status"] = "conflicting"
        return record
    record.update(status="ok", shown=responses[0]["shown"], human=responses[0]["human"])
    if include_reasons:
        record["reasons"] = sorted({r["reason"] for r in responses if r["reason"]})
    return record


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(prog="pilot.feedback", description=__doc__.split("\n")[0])
    ap.add_argument("--repo", required=True)
    ap.add_argument("--pr", required=True, type=int)
    ap.add_argument("--head", required=True)
    ap.add_argument("--include-reasons", action="store_true",
                    help="also output reason text (arbitrary PR comment text)")
    args = ap.parse_args(argv)
    try:
        record = collect(args.repo, args.pr, args.head, include_reasons=args.include_reasons)
    except (ValueError, RuntimeError) as e:  # JSONDecodeError is a ValueError
        print(f"error: {e}", file=sys.stderr)
        return 1
    except (KeyError, TypeError):
        print("error: unexpected API response", file=sys.stderr)
        return 1
    print(json.dumps(record))  # one line (ASCII escapes), so `>>` builds JSONL
    return 0


if __name__ == "__main__":
    sys.exit(main())
