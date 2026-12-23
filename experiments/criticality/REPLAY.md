# Policy replay (`python -m pilot.replay`)

Compare a candidate dry-run decision policy with the defaults on a frozen set of
past reviews, offline, before you change a default. Each case runs through the
local Rust CLI twice (`--stdin --format decision`): once with no policy flags,
once with the candidate flags. The policy logic is the CLI's; replay only runs
it and counts. No network, no GitHub writes, no repository lookup.

## Input

Cases, one JSON object per line. Identity is the exact `(repo, pr, head_sha)`;
a duplicate is an error. `head_sha` is the full lowercase commit ID (40 or 64
hex). `lcov` is optional and becomes `--coverage`.

```json
{"repo": "o/r", "pr": 7, "head_sha": "<40 or 64 hex>", "ci": "passed", "diff": "<unified diff>", "lcov": "SF:src/a.rs\nDA:1,1\nend_of_record\n"}
```

`ci` is `passed`, `failed`, `pending` or `null` (unknown). Feedback is optional:
the JSONL records of `python -m pilot.feedback`, joined on the same exact
identity (duplicates are an error). Only `status: ok` with `human` set to
`would_approve` or `hold` is a label. `unsure` and other statuses are reported
as unlabelled (`missing`, `unsure`, `conflicting`). Merges are never labels.

## Run the synthetic example

From `experiments/criticality`, after `cargo build --release` in the repo root:

```sh
python -m pilot.replay --cases tests/fixtures/replay_cases.jsonl \
  --feedback tests/fixtures/replay_feedback.jsonl \
  --min-coverage 60 --protected-path docs
```

Candidate flags are `--min-coverage` and repeatable `--protected-path`; they go
to the CLI as separate arguments. `--bcr-bin` selects another binary (a
relative path is fine). Replay reads the binary and each JSONL file once,
hashes those exact bytes, and runs both policies from a private copy of the
binary in a temporary mode-700 directory that it removes afterwards. Every case
needs a `ci` key (`null` is allowed). `pilot.feedback` prints one line per run,
so `>> feedback.jsonl` builds the feedback file.

## Output

One JSON object: binary SHA-256, input SHA-256s, case count and
`unmatched_feedback` (feedback records with no case of the same revision), baseline and
candidate flags, `changed` (identity plus decision and reason codes on both
sides), label counts per side (`correct_approvals`, `incorrect_approvals`,
`correct_holds`, `unnecessary_holds`) and `unlabelled` counts. A CLI run that
fails, takes over 60 s or gives an unknown response stops the whole replay
with an error; it is never counted. It holds no
diffs, coverage, reason details or comment text. In the example, the
candidate holds a docs change a reviewer would approve, and approves a 2/3
covered change a reviewer held.

Keep real cases and feedback outside the repository; they hold source text.
Limits: the `shown` decision in feedback is not compared with the baseline, and
the CLI runs without `--repo`, so fan-in and CODEOWNERS detectors are off.
