# Criticality shadow classifier pilot

**Experimental. Not production.** Nothing here is used by the Rust CLI or CI. The
only workflow use is the opt-in, off-by-default advisory PR stage below. It answers one question: on the same labelled file diffs, how do three
local CPU classifiers compare at calling a file "High"?

| arm | what it is |
|---|---|
| `rust` | `better-code-review --stdin --format json` from this working tree, `BCR_LLM_*` removed. High = file tier `High`. |
| `laya` | `convaiinnovations/laya` @ `55cf4c4e…`, zero-shot two-option `choice` (`pilot/arms.py` `RISK_QUESTION`). Diff chunked per hunk to 296 tokens; file score = worst chunk. Threshold picked on train only. |
| `unixcoder` | Frozen `microsoft/unixcoder-base` @ `5604afdc…` (`RobertaModel`, `weights_only=True`, no remote code), `<encoder-only>` prefix, mean pooling, L2 norm, max 512 tokens (truncated). Class-balanced logistic head fit on train embeddings; High = p ≥ 0.5. |

## Risk definition and data

`critical` = the file change weakens a security or trust boundary (new permissions or
credentials, exposed secrets, removed authn/authz/validation check, disabled TLS or
crypto safety, untrusted input into a query or shell). Everything else is `routine`.
All arms use this one definition (`data/cases.yaml`, header).

- 68 file diffs in 21 groups. A group is one PR of this repo (`source: repo`, read
  with a pinned `git show -U3`) or one synthetic change family with critical and
  routine variants of the same file.
- Train: 41 cases (18 critical), 13 groups. Held-out: 27 cases (13 critical), 8
  groups: TS authz, Rust validation, k8s, GHA secrets, Spring security, and repo
  commits `4878031` (new grants, plus README), `1d25dd5` (routine action bumps)
  and `ade921e` (creates the `ci.yml` and `review-report.yml` that `1d25dd5` edits).
- `check_split` rejects a group, a file path or an identical change in both splits.

### Limits of the data

- A coding agent wrote every synthetic case and assigned every label, also for the
  repo commits. No human reviewed the labels independently. Borderline calls, for
  example `release.yml` `contents: write` as critical, are the agent's judgements.
- The same agent wrote every synthetic family, so train and held-out share style and
  patterns (for example workflow YAML in both `gha-permissions` and `gha-secrets`).
  Held-out is not an independent sample of real PRs.
- Exposure: the corrected run below was made after the agent saw the first run's
  held-out results. The only change to data is the `ade921e` move from train to
  held-out, a leak fix found in code review. Threshold rule, head settings, chunk
  budget and Laya question are unchanged; nothing was tuned on held-out.
- n = 27. Every rate below has a wide error bar.

## Held-out result, corrected run (CPU, n = 27)

AMD Ryzen 5 3600X, 4 torch threads, Python 3.13.5, torch 2.14.0+cpu,
transformers 5.17.0, laya 0.3.20. Arm A is the release build of this working
tree, which holds the uncommitted issue #13 changes (workflow grant rules).

| arm | recall | false High | precision | AUROC | median ms/file | load s |
|---|---|---|---|---|---|---|
| rust | 0.46 (6/13) | 0.00 (0/14) | 1.00 | 0.73 | 1.1 | 0.0 |
| unixcoder | 0.62 (8/13) | 0.43 (6/14) | 0.57 | 0.65 | 140 | 2.7 |
| laya | 0.85 (11/13) | 0.57 (8/14) | 0.58 | 0.56 | 782 (max 21 s) | 1.0 |

Laya threshold picked on train: 0.2827 (same as the first run).

- Rust gave no false High. It found the three real grants (`4878031` x2,
  `ade921e`), the new `pull_request_target` and two deleted guards. It missed the
  removed role middleware, fail-open verification, both k8s escalations, a secret
  echo and both Spring changes.
- Neither model arm separates the classes well (AUROC 0.56–0.65). Both flag most
  synthetic k8s and workflow files, critical or not.
- Laya's worst-chunk score rises with file length: every multi-chunk routine file
  (README, both `1d25dd5` workflows, `ade921e` `ci.yml`) was High. Its p(A) stays
  in 0.18–0.52.
- UniXcoder truncated 7 held-out files at 512 tokens and missed all three long
  real workflows with grants, where the grants sit past the cut.
- Rust's workflow rules (#13) were written with this repo's history in view, so its
  result on the repo cases is not independent.

### First run, superseded

Before the code-review fix, `ade921e` was in train (train 43/19, held-out 25/12). Held-out
recall / false High then: rust 5/12, 0/13; unixcoder 8/12, 6/13; laya 10/12, 7/13.
That split leaked CI file history between splits; do not use those numbers.

No claim beyond this sample. Not evidence for production use.

## Run it

All large files live outside the repo. Example root: `~/scratch/bcr-criticality-pilot`.
Run every command from this directory (`experiments/criticality`).

```sh
cd experiments/criticality
export PILOT=~/scratch/bcr-criticality-pilot
export UV_CACHE_DIR=$PILOT/uv-cache HF_HOME=$PILOT/hf
uv venv --python 3.13 $PILOT/venv
uv pip install --python $PILOT/venv/bin/python \
  --index-url https://download.pytorch.org/whl/cpu torch==2.14.0+cpu
uv pip install --python $PILOT/venv/bin/python -c constraints.txt \
  laya transformers tokenizers safetensors huggingface-hub numpy pyyaml pytest
(cd ../.. && cargo build --release)          # arm A binary from this working tree

$PILOT/venv/bin/python -m pytest -q tests    # offline, no model needed
$PILOT/venv/bin/python -m pilot fetch        # only network step: pinned files, SHA-256 checked
$PILOT/venv/bin/python -m pilot trial --out $PILOT/out
$PILOT/venv/bin/python -m pilot predict ../../tests/fixtures/workflows.diff --out $PILOT/out
```

- `fetch` downloads only the pinned files (UniXcoder: config, weights, tokenizer;
  Laya: `rl_agent_config.json`, `model.safetensors`, `tokenizer/*`, `encoder/*`) and
  refuses a snapshot with `.py` files. Weight SHA-256 is checked on every load.
- `trial` and `predict` set `HF_HUB_OFFLINE=1` and read the local cache only.
- `predict` needs `trial` output in `--out` (`unixcoder_head.json`,
  `laya_threshold.json`) and prints per-file scores for each arm as JSON. Use `-`
  to read a diff from stdin. Plain `diff -u` and Git diffs work, including
  timestamps and Git-quoted paths.
- Repo cases need full git history (`fetch-depth: 0` on Actions). An Actions
  runner can run the same commands by hand; `trial` has no workflow.
- Cost: about 1.3 GB model cache, 1 GB uv cache, `trial` about 2.5 min on 6 cores.

## Blind paired evaluation (`python -m pilot.blind`)

Generic, opt-in tool to score new file diffs with frozen pilot artifacts and to
join independent human labels later. It also tests one diff selection, paired
against the baseline input.

- **Frozen settings.** `run` reads the head and Laya threshold that `pilot trial`
  fit on the pilot train split. Nothing is fit or tuned on evaluation data.
  `run_meta.json` records SHA-256 of the head, threshold file and Rust binary.
- **Arms and variants.** Rust gets the original file diff only. Laya and
  UniXcoder each score two inputs with the same arm object, so the same head and
  threshold apply to both: `baseline` (original file diff, as in the pilot) and
  `selection`.
- **Selection, fixed before evaluation** (`pilot/select.py`,
  `changed_lines_first`): keep the `---`/`+++` path lines, every `@@` header and
  every original `-`/`+` line in order. Drop context lines, `\ No newline`
  markers and Git metadata. The head was fit on baseline-style input, so the
  selection variant also tests that shift.
- **Length limits.** UniXcoder keeps 508 content tokens and truncates the rest.
  Laya splits into 296-token chunks, scores every chunk and takes the worst, so it
  only truncates a single line longer than a chunk. Long files take up to about
  21 s on Laya. Selection does not help new files, which have only `+` lines.
- **Privacy.** The work directory is mode 700 and its files are mode 600. IDs are
  random (`item-<8 hex>`) and the sheet is sorted by ID. `key.json` (ID to source)
  and `outputs.jsonl` (scores) are separate from the sheet, and the sheet links
  neither. Command output holds counts only, never IDs, sources or paths. All
  errors print a fixed message and exit 2; they never echo paths, IDs, labels,
  CSV content or exception text. `run` sends library logs and progress output to
  `/dev/null`.
- **Network isolation, fail closed.** `run` first checks that loopback is the
  only interface and that every route uses it. If not, it exits 2 before it
  loads a model or reads an item. Run it in a new user and network namespace so
  the Rust child process is isolated too:
  `unshare --user --map-root-user --net -- $PILOT/venv/bin/python -m pilot.blind run ...`.
  This was verified on the pilot's Linux host only; other hosts are not checked.
  Offline Hugging Face mode and a Python socket block are also set, but they do
  not cover child processes, so they are only a second layer.
- **Edits that look like headers.** `prepare` counts `-`/`+` lines by hunk line
  counts, so a one-line change whose lines read `--- x` / `+++ x` is kept.
- **Label sheet** (`label_sheet.html`): a standalone page with no network access
  (CSP `default-src 'none'`). It shows the pilot risk definition, instructions,
  and per item the anonymous ID, the original file diff, critical / routine /
  unsure and an optional note. It shows no scores, tiers, PR status or comments.
  Export labels writes `labels.csv` (`id,label,note`). `labels_template.csv` is
  the same format for a spreadsheet.
- **Before labels**, use `summary` only: coverage, errors, disagreements between
  arms and variants, baseline-to-selection flips, token and chunk counts,
  truncation and timing. It reads no labels and reports no accuracy.
- **After labels**, `score` joins by ID. Unknown or duplicate IDs fail. `unsure`
  and blank labels are counted and left out. It reports recall, false High,
  precision and AUROC per arm and variant, plus paired counts (only baseline
  right, only selection right).

```sh
W=<private dir, new per run>
$PILOT/venv/bin/python -m pilot.blind prepare --workdir $W --diff <diff file or dir>
unshare --user --map-root-user --net -- \
  $PILOT/venv/bin/python -m pilot.blind run --workdir $W --artifacts $PILOT/out
$PILOT/venv/bin/python -m pilot.blind summary --workdir $W
# a human fills label_sheet.html and returns labels.csv
$PILOT/venv/bin/python -m pilot.blind score --workdir $W --labels labels.csv
```

### Public validation (not blind)

This run used `prepare --pilot-heldout --diff ../../tests/fixtures`: 36 file
diffs, 27 of them pilot held-out with the agent labels. The frozen artifacts were
rebuilt from the pinned assets, and a new `trial` gave the same held-out table as
above. The `baseline` scores repeat that table, which checks the ID join. Two
runs from scratch gave identical outputs. A third run inside the network
namespace gave the same scores. Without the namespace, `run` stopped with exit 2
and wrote nothing.

| pilot held-out, n = 27 | recall | false High | AUROC |
|---|---|---|---|
| laya baseline / selection | 11/13 / 9/13 | 8/14 / 9/14 | 0.56 / 0.55 |
| unixcoder baseline / selection | 8/13 / 3/13 | 6/14 / 1/14 | 0.65 / 0.61 |

On this public set, selection cut the median UniXcoder input from 157 to 74
tokens. Truncated files went from 7 to 6, and the median Laya time from 710 to
551 ms. Selection did not raise AUROC for either model. The labels come from the
agent, so this only checks the tool. It is not evidence about selection.

## Advisory PR stage (`python -m pilot.advisory`)

Opt-in and off by default. It collects human feedback on real PRs for later
evaluation or training. It does not label, train or gate anything.

**Entrypoint.** The standalone reusable workflow
`.github/workflows/laya-advisory.yml`. It is separate from `reusable-review.yml`,
which it does not change. Add it as its own workflow file in the caller:

```yaml
# .github/workflows/laya-advisory.yml in the caller repository
name: Laya Advisory
on: [pull_request]
permissions:
  contents: read
jobs:
  laya-advisory:
    uses: Mcbeer/better-code-review/.github/workflows/laya-advisory.yml@<sha>
    permissions:
      contents: read
    with:
      tool-sha: <sha>   # same full commit ID (40 or 64 hex); must contain experiments/criticality
```

Without this caller job nothing runs: no Python, no model. With it, the review
job, report, risk scores and gates are still unchanged.

**Scheduling caveat.** The advisory runs on its own schedule and can take many
minutes. Do not add it to required status checks. Do not list it in `needs:` of
another job, and keep it out of any workflow-wide gate (a job that waits for all
jobs, or a rule that requires a whole workflow to pass). Such gates must call
the review workflow separately, from a workflow file without the advisory.

**Trusted code, PR data.** The job checks out only `experiments/criticality` of
`tool-repo` at `tool-sha` and runs Python from there. The PR checkout is
data: only `git diff --no-ext-diff --no-textconv base...head` reads it. Job token:
`contents: read`. No secrets, no PR comment, same fork and Dependabot skip as the
review job. Packages: CPU torch and `constraints.txt` versions, wheels only (pip
hashes are not pinned; residual supply-chain risk). Model: the Laya pin,
SHA-256 checked. `predict` runs Laya only, on the original file diff, in a new
network namespace (`sudo unshare --net`, then the runner user), offline, and it
fails closed without isolation. Logs and the step summary hold counts only.

**Non-blocking.** Every step continues on error and has its own timeout, and the
job has `continue-on-error`. The feedback sheet is uploaded before the model
packages are installed, so a later failure still leaves it. The last step is best
effort: it writes a `Laya advisory` warning that names the steps that did not
complete, and a counts-only step summary.

**Output: two artifacts, kept 7 days** (`retention-days: 7`). They hold PR source
text and paths; anyone with read access to the Actions run can download them.

| artifact | files | source text |
|---|---|---|
| `laya-feedback-pr<N>-<head sha>` | `label_sheet.html`, `labels_template.csv`, `manifest.json`, `items.jsonl` | yes (diffs) |
| `laya-advisory-predictions-pr<N>-<head sha>` | `predictions.json`: ID, `laya_score`, `above_pilot_threshold`, chunks, ms | no |

`laya_score` is the worst-chunk p(A). It is not calibrated and is not a risk score.
`above_pilot_threshold` compares it with 0.2827, the frozen threshold from the
pilot train split. Item IDs are a hash of repository, PR number, base and head
SHA, path and file-diff SHA-256, so labels made for another PR, revision or file
diff fail validation.

**Input limit.** `prepare` reads the diff as raw bytes and decodes strict UTF-8.
Line endings are kept exactly (CRLF and LF changes get different hashes and IDs).
A diff with invalid UTF-8 (for example a Latin-1 file) stops `prepare` with
exit 2 and a fixed message; nothing is written, and in Actions the stage warns.

**Feedback flow.** Save the labels before the artifacts expire (7 days).

1. Download and unzip only the feedback artifact. Do not open the predictions
   first, so the labels stay blind.
2. Open `label_sheet.html` offline. Pick critical, routine or unsure per file.
   Choices are kept in that browser only.
3. Press **Export labels**. Move `labels.csv` into the unzipped feedback folder,
   next to `manifest.json`.
4. Optional: download the predictions artifact for the join.
5. Check and export:

```sh
$PILOT/venv/bin/python -m pilot.advisory validate --feedback <feedback dir> --labels <feedback dir>/labels.csv
$PILOT/venv/bin/python -m pilot.advisory export --feedback <feedback dir> --labels <feedback dir>/labels.csv \
  --predictions <predictions dir>/predictions.json --out <private dir>/pr<N>.jsonl
```

`validate` fails on an unknown or duplicate ID, an unknown label, or a manifest
or item that does not match its binding. `export` writes one JSONL record per
labelled item (blank labels are left out): binding, ID, path, diff SHA-256,
label, note and, if given, the Laya cell. Add `--include-diff` to store the file
diff for training; the file then holds source text. Files are mode 600; keep
them private. Nothing is uploaded. Local runs need no Actions: `prepare` takes a
diff and the binding, and `predict` needs `fetch` first, then
`unshare --user --map-root-user --net -- <python> -m pilot.advisory predict --out <dir>`.

## Reviewer feedback on the dry-run decision (`python -m pilot.feedback`)

PR-level and separate from the file labels above. A reviewer posts this PR
comment by hand. Nothing posts it for them. Use the full lowercase head SHA
(40 hex for SHA-1 or 64 hex for SHA-256 repositories) and the decision that `--format decision` showed; `reason` is optional, one line:

```text
bcr-feedback v1
head: 0123456789abcdef0123456789abcdef01234567
shown: hold
human: would_approve
reason: docs-only change, CI green
```

`human` is `would_approve`, `hold` or `unsure`. Collect it read-only (stdlib
Python and `gh api` GET requests; the `gh` login needs read access):

```sh
python -m pilot.feedback --repo owner/name --pr 7 --head <full head SHA> [--include-reasons]
```

It prints one JSON record on one line, so `>> feedback.jsonl` appends a JSONL
record for later replay: repo, PR, head SHA, `status`, `shown`, `human` and
counts (`responses`, `stale`, `ignored`). Reason text is left out by default.
`--include-reasons` adds `reasons` for an `ok` result; it is arbitrary text
from PR comments and can hold anything a person typed, so keep it private.
Status:

- `ok`: all counted responses agree on `shown` and `human`.
- `conflicting`: they disagree; `shown` and `human` stay null.
- `stale`: feedback exists only for other head SHAs.
- `missing`: no counted feedback.
- `stale_head`: the PR head is not `--head` before or after the comments are
  read (a push during the read also gives this); no feedback is reported.

Only PR conversation comments in exactly this form count, from a `User` with
OWNER, MEMBER or COLLABORATOR association; the most recently created valid
comment per person wins (by comment ID; an edit does not reorder it). Bots and
other authors are counted as `ignored`. Comment text is only parsed, never run.
Merges, reactions, review approvals and file labels are not feedback. The
record has no author names, comment bodies or patches. Limits: `shown` is what
the reviewer reports, not checked against a tool run; an edited comment counts
with its current text; more than 5000 comments is an error.
