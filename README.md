# better-code-review

Risk-first code review reports for pull requests and local diffs.

## How it works

1. **Pass 1 — Risk & Cost**: Scores every changed file and hunk using static signals (diff size, control-flow complexity, public API changes, fan-in, security patterns, and `CODEOWNERS`).
2. **Pass 2 — Test Proof**: Maps LCOV, Go coverprofile, or Cobertura XML coverage reports onto changed hunks to highlight untested lines.
3. **Pass 3 — Opt-in LLM Summary**: Optionally adds a structured reviewer summary via OpenAI, Anthropic, Gemini, or a custom OpenAI-compatible gateway.

### Risk tiers

Medium starts at 20 points, High at 50. Sensitive paths (CI/CD, migrations, auth, infra, dependency manifests) are soft signals: alone they give Medium, also when several path rules match one file. Only hard signals force High: deleted guards, and GitHub workflow write permissions or `pull_request_target` triggers that are new in a hunk and sit at the top level or in a job under a visible top-level `jobs:`. Narrowing `write-all` is not a new grant. Library users can add a `CriticalityClassifier` (`Scorer::with_classifier`); it adds at most 25 advisory points per file and is never hard. The CLI uses none.

## GitHub Action (one step)

```yaml
name: Code Review
on: [pull_request]
jobs:
  review:
    runs-on: ubuntu-latest
    permissions:
      contents: read
      pull-requests: write
    steps:
      - uses: Mcbeer/better-code-review@v0.1.0
```

The action needs no checkout. It downloads the Linux x64 release binary of the same version, checks it against the release `SHA256SUMS.txt`, checks out the PR history into `.better-code-review-pr`, and posts or updates one PR comment with the default token. It skips non-`pull_request` events, fork PRs and `dependabot[bot]` PRs, and does not comment when the PR is closed or its head has moved. It uses no models, no secrets and never approves; inherited `BCR_LLM_*` settings are cleared. Optional `with: coverage-file: <workspace-relative path>` adds a coverage report made by earlier steps of the same job. Make that report from the exact PR head (`ref: ${{ github.event.pull_request.head.sha }}` in your checkout), not the default merge commit, or its line numbers can be wrong.

A composite action cannot set job concurrency. To stop two runs for one PR at the same time, add this to the job:

```yaml
    concurrency:
      group: better-code-review-${{ github.event.pull_request.number }}
      cancel-in-progress: true
```

## GitHub Actions (reusable workflow)

Add `.github/workflows/review.yml` to any repository:

```yaml
name: Code Review
on: [pull_request]
jobs:
  review:
    uses: Mcbeer/better-code-review/.github/workflows/reusable-review.yml@<40-char-commit-sha>
    permissions:
      contents: read
      pull-requests: write
    with:
      version: v0.1.0
```

- **Optional coverage**: Run your test job first (`needs: [test]`), upload an artifact, and pass `coverage-artifact` and `coverage-file` in `with:`.
- **Optional LLM summary**: Pass `llm-provider`, `llm-model` (and optionally `llm-endpoint`, `llm-auth`) via repository/environment `vars.*`, and pass `llm-api-key: ${{ secrets.BCR_LLM_API_KEY }}` under `secrets:`.
- **Optional Laya advisory (experimental, off by default)**: A separate reusable workflow, `.github/workflows/laya-advisory.yml`, called from its own caller workflow with `tool-sha: <same full commit ID as in uses:, 40 or 64 hex>`. It runs the pinned local Laya model on the changed files and uploads two artifacts for 7 days: uncalibrated advisory predictions and a blind human feedback sheet. It never changes the report, risk scores or gates, posts no comment and uses no secrets. Do not make it a required check. See `experiments/criticality/README.md` ("Advisory PR stage").
- **Security & supply-chain**: Fork PRs and `dependabot[bot]` PRs are skipped automatically. Callers passing `llm-api-key` should pin the reusable workflow to a full 40-char commit SHA and either verify that immutable GitHub Releases are enabled on the publisher's repository (`release-repo`) or pin the tarball digest via `with: sha256`.

## Release binaries

Tagged releases (`v*.*.*`) publish:
- Statically linked Linux musl binaries (`x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`).
- macOS Apple Silicon binaries (`aarch64-apple-darwin`, dynamically linked against standard macOS system libraries).

## Local CLI usage

```sh
# Review current branch against main
better-code-review --range main...HEAD

# Include coverage and JSON output
better-code-review --range main...HEAD --coverage lcov.info --format json

# Pipe a diff from stdin
git diff main...HEAD | better-code-review

# Dry-run review decision (JSON): would_approve or hold, with reasons
better-code-review --range main...HEAD --coverage lcov.info --format decision --ci passed
```

The dry-run decision is opt-in and read-only. It never approves, merges or
writes to GitHub, and it makes no LLM calls (LLM settings are ignored). It
holds for human review on failed, pending or unknown CI (no `--ci`), an empty
diff, a binary or deleted file, a file without hunks (header-, mode- or
rename-only), a hunk without `+` or `-` lines, any hard signal (file or hunk)
and any file whose test proof is not `verified`. Without test proof, only docs
(`.md`, `.rst`, `.adoc`) and test files in Rust, TypeScript, JavaScript, Python
or Go are exempt. Other files hold, also cosmetic-only source (comments can be
directives such as `//go:build`), scripts, config, manifests, lockfiles and
unknown types. A risk tier alone does not hold; the exit
status stays 0. Matching tests without coverage are not proof, so without
`--coverage` changed production code always holds. A mode change together
with content edits is not visible to the decision.

Trusted policy flags (CLI only, never read from the PR) change the coverage
rule and add protected paths. They cannot override CI, hard signals, unusable
input or missing coverage:

- `--min-coverage <1-100>` (default 80): each production file needs at least
  this share of changed executable lines covered, as an exact ratio (2 of 3 is
  66.7%, below 67). Missing coverage, zero measured lines and matching tests
  alone never pass. A floor above 80 can hold a `verified` file
  (`coverage_below_floor`). A floor below 80 relaxes the default: a `partial`
  file that meets it passes, with a `coverage_floor_met` reason. Hold and pass
  details give the covered lines and the floor. Risk scores and proof statuses
  do not change.
- `--protected-path <PATH>` (repeat): a repository-relative file or directory.
  A file that is it, or is inside it, holds as `protected_path`; for a rename,
  the old path counts too. Matching uses whole path parts after `.` and empty
  parts are removed (`./docs/a.md` matches `docs`; `src/auth` does not match
  `src/authz.rs`).
