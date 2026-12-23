"""Opt-in Laya advisory for one PR revision: fetch | prepare | predict | validate | export.

Advisory only. It never changes the Rust risk score, the review report or any gate.
The Laya score is the worst-chunk p(A) of the pilot question. It is not calibrated
and it is not a risk score. `above_pilot_threshold` compares it with the frozen
threshold that `pilot trial` picked on the 41 agent-labelled pilot train cases.

`prepare` writes the feedback set (blind label sheet, template, manifest, items).
`predict` writes predictions to a separate directory. Item IDs are a hash of the
exact PR revision (repository, PR, base and head SHA) and of the file diff, so
labels exported for another PR, revision or file diff fail validation.

Command output holds counts only, never IDs, paths, labels or source text.
"""

from __future__ import annotations

import hashlib
import json
import re
import sys
from importlib.metadata import version
from pathlib import Path
from typing import Callable, Sequence

from . import assets, blind
from .data import split_files
from .select import count_edits
from .sheet import render_sheet

SCHEMA = "bcr-laya-advisory/1"
FEEDBACK, PREDICTIONS = "feedback", "predictions"
MANIFEST, PREDICTIONS_FILE = "manifest.json", "predictions.json"
# Frozen: `pilot trial` on the pilot train split (README, "Laya threshold picked on train").
PILOT_THRESHOLD = 0.2827
NOT_CALIBRATED = (
    "Advisory only. Laya worst-chunk p(A) is not calibrated and is not a risk score. "
    "above_pilot_threshold uses the frozen pilot train threshold."
)

_REPO = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")
_SHA = re.compile(r"^(?:[0-9a-f]{40}|[0-9a-f]{64})$")


def _sha256(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def make_binding(repository: str, pr_number: int, base_sha: str, head_sha: str) -> dict:
    if not _REPO.match(repository) or ".." in repository:
        raise blind.BlindError("repository must be owner/name")
    if not isinstance(pr_number, int) or pr_number <= 0:
        raise blind.BlindError("PR number must be a positive integer")
    if not (_SHA.match(base_sha) and _SHA.match(head_sha)):
        raise blind.BlindError("base and head must be full lowercase commit SHAs")
    return {"repository": repository, "pr_number": pr_number, "base_sha": base_sha, "head_sha": head_sha}


def item_id(binding: dict, path: str, diff_sha256: str) -> str:
    """Stable for one PR revision and file diff; different for any other."""
    key = json.dumps([SCHEMA, binding["repository"], binding["pr_number"], binding["base_sha"],
                      binding["head_sha"], path, diff_sha256])
    return f"item-{_sha256(key)[:16]}"


# --- prepare (no model) ------------------------------------------------------


def prepare(out: Path, diff: str, binding: dict) -> dict:
    feedback = out / FEEDBACK
    if (feedback / MANIFEST).exists():
        raise blind.BlindError("output directory already prepared; use a new one")
    items, entries, skipped = [], [], 0
    for path, file_diff in split_files(diff):
        if not count_edits(file_diff):
            skipped += 1  # binary, mode-only or pure rename
            continue
        digest = _sha256(file_diff)
        entry = {"id": item_id(binding, path, digest), "path": path, "diff_sha256": digest}
        if any(e["id"] == entry["id"] for e in entries):
            raise blind.BlindError("diff holds the same file diff twice")
        entries.append(entry)
        items.append({"id": entry["id"], "diff": file_diff})
    if not items:
        raise blind.BlindError("no file diffs with changed lines")
    items.sort(key=lambda i: i["id"])
    entries.sort(key=lambda e: e["id"])
    manifest = {
        "schema": SCHEMA,
        "binding": binding,
        "pr_diff_sha256": _sha256(diff),
        "label_values": list(blind.LABEL_VALUES),
        "skipped_files": skipped,
        "items": entries,
    }
    blind.private_dir(out)
    blind.private_dir(feedback)
    blind._write(feedback / blind.ITEMS, blind._jsonl(items))
    blind._write(feedback / blind.SHEET, render_sheet(items))
    blind._write(feedback / blind.TEMPLATE, blind._labels_csv((i["id"], "", "") for i in items))
    blind._write(feedback / MANIFEST, json.dumps(manifest, indent=2))
    return {"items": len(items), "skipped_files": skipped}


def read_diff(path: Path) -> str:
    """Exact diff text: raw bytes, strict UTF-8, no newline translation (CRLF stays)."""
    try:
        return path.read_bytes().decode("utf-8")
    except UnicodeDecodeError:
        raise blind.BlindError("diff is not valid UTF-8; nothing was written") from None


def load_feedback(feedback: Path) -> tuple[dict, list[dict]]:
    """Manifest and items, with every ID and diff hash checked against the binding."""
    manifest = json.loads((feedback / MANIFEST).read_text(encoding="utf-8"))
    if manifest.get("schema") != SCHEMA:
        raise blind.BlindError("manifest is not a Laya advisory manifest")
    binding = make_binding(**manifest["binding"])
    items = blind._read_jsonl(feedback / blind.ITEMS)
    by_id = {e["id"]: e for e in manifest["items"]}
    if len(by_id) != len(manifest["items"]) or sorted(by_id) != sorted(i["id"] for i in items):
        raise blind.BlindError("manifest and items do not match")
    for item in items:
        entry = by_id[item["id"]]
        digest = _sha256(item["diff"])
        if digest != entry["diff_sha256"] or item_id(binding, entry["path"], digest) != item["id"]:
            raise blind.BlindError("an item is not bound to this PR revision and file diff")
    return manifest, items


# --- predict (offline, isolated) ---------------------------------------------


def _laya():
    from .arms import LayaArm

    return LayaArm(assets.local_dir(assets.LAYA), threshold=PILOT_THRESHOLD)


def predict(out: Path, make_arm: Callable[[], object] = _laya) -> dict:
    manifest, items = load_feedback(out / FEEDBACK)
    target = out / PREDICTIONS
    if (target / PREDICTIONS_FILE).exists():
        raise blind.BlindError("predictions already exist; use a new output directory")
    arm = make_arm()
    rows = blind.run_items(items, [(arm, ["baseline"])])
    preds = []
    for row in rows:
        cell = row[arm.name]["baseline"]
        if "high" in cell:
            preds.append({"id": row["id"], "laya_score": round(cell["score"], 4),
                          "above_pilot_threshold": cell["high"], "chunks": cell["chunks"],
                          "ms": cell["ms"]})
        else:
            preds.append({"id": row["id"], "error": cell["error"], "ms": cell["ms"]})
    result = {
        "schema": SCHEMA,
        "advisory": True,
        "calibrated": False,
        "note": NOT_CALIBRATED,
        "binding": manifest["binding"],
        "model": f"{assets.LAYA.repo}@{assets.LAYA.revision}",
        "pilot_threshold": PILOT_THRESHOLD,
        "chunk_budget_tokens": getattr(arm, "budget", None),
        "versions": _versions(),
        "items": preds,
    }
    blind.private_dir(target)
    blind._write(target / PREDICTIONS_FILE, json.dumps(result, indent=2))
    return {"items": len(preds), "errors": sum("error" in p for p in preds)}


def _versions() -> dict:
    out = {}
    for pkg in ("laya", "torch", "transformers"):
        try:
            out[pkg] = version(pkg)
        except Exception:  # noqa: BLE001 - versions are informative only
            out[pkg] = None
    return out


def run_predict(out: Path) -> dict:
    """`predict` with the pilot's fail-closed network isolation and quiet output."""
    if not blind.network_isolated():
        raise blind.BlindError("network is not isolated; nothing was scored. "
                               "Run in a new network namespace (unshare --net)")
    assets.go_offline()
    blind.deny_network()
    with blind._quiet():
        return predict(out)


# --- validate and export (offline, after human labels) -----------------------


def validate(feedback: Path, labels: Path) -> dict:
    manifest, _ = load_feedback(feedback)
    got = blind.read_labels(labels, {e["id"] for e in manifest["items"]})
    counts = {v: sum(l == v for l in got.values()) for v in blind.LABEL_VALUES}
    counts["missing"] = len(manifest["items"]) - sum(counts.values())
    return {"items": len(manifest["items"]), "head_sha": manifest["binding"]["head_sha"], **counts}


def _read_notes(labels: Path) -> dict[str, str]:
    import csv

    with open(labels, newline="", encoding="utf-8") as f:
        return {r["id"].strip(): (r.get("note") or "").strip() for r in csv.DictReader(f)}


def export(feedback: Path, labels: Path, out_file: Path, predictions: Path | None = None,
           include_diff: bool = False) -> dict:
    """Joined JSONL, one record per labelled item, bound to the PR revision and file diff."""
    if out_file.exists():
        raise blind.BlindError("export file already exists; choose a new path")
    manifest, items = load_feedback(feedback)
    got = blind.read_labels(labels, {e["id"] for e in manifest["items"]})
    notes = _read_notes(labels)
    preds: dict[str, dict] = {}
    if predictions is not None:
        p = json.loads(predictions.read_text(encoding="utf-8"))
        if p.get("schema") != SCHEMA or p.get("binding") != manifest["binding"]:
            raise blind.BlindError("predictions are for another PR revision")
        preds = {r["id"]: r for r in p["items"]}
        if not set(preds) <= {e["id"] for e in manifest["items"]}:
            raise blind.BlindError("predictions hold an ID that is not in the manifest")
    diffs = {i["id"]: i["diff"] for i in items}
    records = []
    for entry in manifest["items"]:
        label = got.get(entry["id"], "")
        if not label:
            continue
        rec = {"schema": SCHEMA, **manifest["binding"], "id": entry["id"], "path": entry["path"],
               "diff_sha256": entry["diff_sha256"], "label": label, "label_source": "human",
               "note": notes.get(entry["id"], "")}
        if entry["id"] in preds:
            rec["laya"] = {k: v for k, v in preds[entry["id"]].items() if k != "id"}
        if include_diff:
            rec["diff"] = diffs[entry["id"]]
        records.append(rec)
    _private_parents(out_file)
    try:
        blind._write(out_file, blind._jsonl(records), exclusive=True)
    except FileExistsError:  # also a symlink at out_file, dangling or not
        raise blind.BlindError("export file already exists; choose a new path") from None
    return {"records": len(records), "with_predictions": sum("laya" in r for r in records)}


def _private_parents(path: Path) -> None:
    """Create missing parent directories as mode 700; leave existing ones as they are."""
    missing = [p for p in (path.parent, *path.parent.parents) if not p.exists()]
    for parent in reversed(missing):
        try:
            parent.mkdir(mode=0o700)  # umask can only remove bits
        except FileExistsError:
            pass


# --- CLI ---------------------------------------------------------------------


def main(argv: Sequence[str] | None = None) -> None:
    """Errors print a fixed message and exit 2: no paths, IDs, labels or exception text."""
    try:
        result = _dispatch(argv)
    except SystemExit as err:
        if err.code is None or isinstance(err.code, int):
            raise
        print("advisory: stopped", file=sys.stderr)
        sys.exit(2)
    except Exception as err:  # noqa: BLE001 - every error must be redacted
        print(f"advisory: {blind._safe_message(err)}", file=sys.stderr)
        sys.exit(2)
    print(json.dumps(result, indent=2))


def _dispatch(argv: Sequence[str] | None) -> dict:
    parser = blind._SafeParser(prog="python -m pilot.advisory")
    sub = parser.add_subparsers(dest="cmd", required=True)
    sub.add_parser("fetch", help="download the pinned Laya files only (network)")
    p = sub.add_parser("prepare", help="feedback set for one PR revision (no model)")
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--diff", type=Path, required=True)
    p.add_argument("--repository", required=True)
    p.add_argument("--pr", type=int, required=True)
    p.add_argument("--base-sha", required=True)
    p.add_argument("--head-sha", required=True)
    p = sub.add_parser("predict", help="Laya scores, offline, in an isolated network namespace")
    p.add_argument("--out", type=Path, required=True)
    p = sub.add_parser("validate", help="check labels.csv against the feedback manifest")
    p.add_argument("--feedback", type=Path, required=True)
    p.add_argument("--labels", type=Path, required=True)
    p = sub.add_parser("export", help="join labels (and predictions) into JSONL")
    p.add_argument("--feedback", type=Path, required=True)
    p.add_argument("--labels", type=Path, required=True)
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--predictions", type=Path)
    p.add_argument("--include-diff", action="store_true", help="add the file diff (source text)")
    args = parser.parse_args(argv)

    if args.cmd == "fetch":
        assets.local_dir(assets.LAYA, download=True)
        return {"fetched": f"{assets.LAYA.repo}@{assets.LAYA.revision}"}
    if args.cmd == "prepare":
        binding = make_binding(args.repository, args.pr, args.base_sha, args.head_sha)
        return prepare(args.out, read_diff(args.diff), binding)
    if args.cmd == "predict":
        return run_predict(args.out)
    if args.cmd == "validate":
        return validate(args.feedback, args.labels)
    return export(args.feedback, args.labels, args.out, args.predictions, args.include_diff)


if __name__ == "__main__":
    main()
