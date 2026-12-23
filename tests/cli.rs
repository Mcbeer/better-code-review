//! End-to-end tests: run the CLI binary on fixture diffs.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn run(args: &[&str], stdin: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_better-code-review"))
        .args(args)
        // Keep the developer's LLM settings out of the tests.
        .env_remove("BCR_LLM_PROVIDER")
        .env_remove("BCR_LLM_MODEL")
        .env_remove("BCR_LLM_ENDPOINT")
        .env_remove("BCR_LLM_API_KEY")
        .env_remove("BCR_LLM_AUTH")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start CLI");
    // A CLI that fails fast may exit before it reads stdin.
    let written = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    if let Err(e) = written {
        assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe, "{e}");
    }
    child.wait_with_output().unwrap()
}

fn stdout(args: &[&str], diff_fixture: &str) -> String {
    let diff = std::fs::read_to_string(fixture(diff_fixture)).unwrap();
    let out = run(args, &diff);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn tier_of<'a>(json: &'a Value, path: &str) -> &'a Value {
    let file = json["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == path)
        .unwrap_or_else(|| panic!("{path} missing"));
    &file["tier"]
}

#[test]
fn json_scores_mixed_diff() {
    let json: Value = serde_json::from_str(&stdout(&["--format", "json"], "mixed.diff")).unwrap();
    assert_eq!(json["summary"]["files"], 6);
    assert_eq!(tier_of(&json, "Cargo.toml"), "Medium");
    assert_eq!(tier_of(&json, "src/api.rs"), "High");
    assert_eq!(tier_of(&json, "src/handler.go"), "High");
    assert_eq!(tier_of(&json, "web/list.ts"), "Medium");
    assert_eq!(tier_of(&json, "app/format.py"), "Low");
    assert_eq!(tier_of(&json, "README.md"), "Low");
    assert_eq!(json["summary"]["high"], 2);
    assert_eq!(json["summary"]["medium"], 2);
    assert_eq!(json["summary"]["low"], 2);
}

#[test]
fn risk_and_cost_are_separate_axes() {
    let bump = ".github/workflows/deps.yml";
    let workflow = ".github/workflows/ci.yml";

    let json: Value =
        serde_json::from_str(&stdout(&["--format", "json"], "workflows.diff")).unwrap();
    let file = |path: &str| {
        json["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["path"] == path)
            .unwrap()
            .clone()
    };
    let (b, w) = (file(bump), file(workflow));
    // The bump is a soft CI path signal (Medium). The new workflow is High:
    // it grants `contents: write`. Review cost differs too.
    assert_eq!(b["tier"], "Medium");
    assert_eq!(w["tier"], "High");
    assert_eq!(b["cost"]["tier"], "Low");
    assert_eq!(w["cost"]["tier"], "High");
    assert!(b["cost"]["score"].as_u64().unwrap() <= 5, "{b}");
    assert_eq!(json["summary"]["high"], 1);
    assert_eq!(json["summary"]["medium"], 1);
    assert_eq!(json["summary"]["cost"]["high"], 1);
    assert_eq!(json["summary"]["cost"]["low"], 1);
    let total = b["cost"]["score"].as_u64().unwrap() + w["cost"]["score"].as_u64().unwrap();
    assert_eq!(json["summary"]["cost"]["total_score"], total);

    let md = stdout(&[], "workflows.diff");
    assert!(
        md.contains("**2 files** · Risk: High 1 · Medium 1 · Low 0 (total "),
        "{md}"
    );
    assert!(
        md.contains("· Cost: High 1 · Medium 0 · Low 1 (total "),
        "{md}"
    );
    assert!(
        md.contains(&format!(
            "- `{bump}` — Risk: Medium ({}) · Cost: Low ({}): CI/CD pipeline configuration: `{bump}`\n",
            b["score"], b["cost"]["score"]
        )),
        "{md}"
    );
    assert!(
        md.contains("new workflow write permission: `contents: write` **(hard rule)**"),
        "{md}"
    );
    assert!(
        md.contains(&format!(
            "#### `{workflow}` — Risk: High ({}) · Cost: High ({})\n",
            w["score"], w["cost"]["score"]
        )),
        "{md}"
    );
    assert!(md.contains("- Review cost: 52 changed lines"), "{md}");
    assert!(md.contains("new workflow items"), "{md}");
}

#[test]
fn json_output_is_deterministic() {
    let a = stdout(&["--stdin", "--format", "json"], "mixed.diff");
    let b = stdout(&["--stdin", "--format", "json"], "mixed.diff");
    assert_eq!(a, b);
}

#[test]
fn markdown_is_default_and_bucketed() {
    let md = stdout(&[], "mixed.diff");
    assert!(md.starts_with("## Change risk report"));
    let high = md.find("### High risk").unwrap();
    let medium = md.find("### Medium risk").unwrap();
    let low = md.find("<details>\n<summary>Low risk").unwrap();
    assert!(high < medium && medium < low);
    // High files show their reasons, with the hunks in a closed drawer.
    assert!(md.contains("deleted guard/check: `if err != nil`"));
    assert!(md.contains(
        "<details>\n<summary>Show diff (7 lines)</summary>\n\n```diff\n@@ -20,6 +20,3 @@"
    ));
    assert!(md.contains(
        "- `Cargo.toml` — Risk: Medium (30) · Cost: Low (1): dependency manifest: `Cargo.toml`\n"
    ));
    // Medium files are one summary line without a diff.
    assert!(md.contains(
        "- `web/list.ts` — Risk: Medium (25) · Cost: Low (4): altered control flow: for_in_statement"
    ));
    // Low files are collapsed.
    let details = &md[low..];
    assert!(details.contains(
        "`app/format.py` — Risk: Low (0) · Cost: Low (0): formatting/whitespace/comment-only change"
    ));
    assert!(details.contains("`README.md`"));
}

#[test]
fn repo_enables_fan_in_and_codeowners() {
    let repo = fixture("repo");
    let repo = repo.to_str().unwrap();
    let json: Value = serde_json::from_str(&stdout(
        &["--format", "json", "--repo", repo],
        "billing.diff",
    ))
    .unwrap();
    let file = &json["files"][0];
    let detectors: Vec<&str> = file["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["detector"].as_str().unwrap())
        .collect();
    assert_eq!(detectors, vec!["fan-in", "codeowners"]);
    assert_eq!(file["score"], 30);
    assert_eq!(file["tier"], "Medium");

    let without_repo: Value =
        serde_json::from_str(&stdout(&["--format", "json"], "billing.diff")).unwrap();
    assert_eq!(without_repo["files"][0]["tier"], "Low");
}

#[test]
fn empty_input_reports_no_changes() {
    let out = run(&["--stdin"], "");
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("No changes found."));
}

#[test]
fn dry_run_decision_holds_and_needs_explicit_format() {
    let d: Value = serde_json::from_str(&stdout(
        &["--format", "decision", "--ci", "passed"],
        "mixed.diff",
    ))
    .unwrap();
    assert_eq!(d["dry_run"], true);
    assert_eq!(d["decision"], "hold");
    assert_eq!(d["ci"], "passed");
    let reasons = d["reasons"].as_array().unwrap();
    assert!(reasons.iter().any(|r| r["code"] == "hard_signal"), "{d}");
    let out = run(&["--ci", "passed"], "");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--ci needs --format decision"));
}

#[test]
fn dry_run_policy_flags_are_checked() {
    let args = ["--format", "decision", "--protected-path", "./src/"];
    let d: Value = serde_json::from_str(&stdout(&args, "billing.diff")).unwrap();
    let reasons = d["reasons"].as_array().unwrap();
    assert!(reasons.iter().any(|r| r["code"] == "protected_path"), "{d}");
    for bad in [
        &["--format", "decision", "--min-coverage", "0"][..],
        &["--format", "decision", "--min-coverage", "101"],
        &["--format", "decision", "--protected-path", "../x"],
        &["--format", "decision", "--protected-path", "/etc"],
        &["--min-coverage", "90"],
    ] {
        assert!(!run(bad, "").status.success(), "{bad:?}");
    }
}

#[test]
fn dry_run_decision_ignores_incomplete_llm_settings() {
    let with_provider = |format: &str| {
        Command::new(env!("CARGO_BIN_EXE_better-code-review"))
            .args(["--format", format])
            .env("BCR_LLM_PROVIDER", "openai")
            .env_remove("BCR_LLM_MODEL")
            .stdin(std::fs::File::open(fixture("billing.diff")).unwrap())
            .output()
            .unwrap()
    };
    let out = with_provider("decision");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let d: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(d["decision"], "hold");
    // Other formats still check the LLM settings.
    assert!(!with_provider("json").status.success());
}

/// Run git in `dir` with an isolated config.
fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// An empty temporary Git repo.
fn empty_repo(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    git(&dir, &["init", "-q"]);
    dir
}

/// A temporary Git repo with two commits: the second changes `src/auth.rs`.
fn git_repo(name: &str) -> PathBuf {
    let dir = empty_repo(name);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("src/auth.rs"),
        "pub fn check() -> bool {\n    true\n}\n",
    )
    .unwrap();
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "one"]);
    std::fs::write(
        dir.join("src/auth.rs"),
        "pub fn check() -> bool {\n    false\n}\n",
    )
    .unwrap();
    git(&dir, &["commit", "-q", "-am", "two"]);
    dir
}

#[cfg(unix)]
#[test]
fn noprefix_config_keeps_mode_only_change_paths() {
    use std::os::unix::fs::PermissionsExt;
    let dir = empty_repo("range-noprefix");
    let workflow = dir.join(".github/workflows/ci.yml");
    std::fs::create_dir_all(workflow.parent().unwrap()).unwrap();
    std::fs::write(&workflow, "on: push\n").unwrap();
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "one"]);
    std::fs::set_permissions(&workflow, std::fs::Permissions::from_mode(0o755)).unwrap();
    git(
        &dir,
        &["-c", "core.fileMode=true", "commit", "-q", "-am", "mode"],
    );
    git(&dir, &["config", "diff.noprefix", "true"]);
    let out = run(
        &[
            "--range",
            "HEAD~1..HEAD",
            "--repo",
            dir.to_str().unwrap(),
            "--format",
            "json",
        ],
        "",
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["summary"]["files"], 1);
    assert_eq!(json["files"][0]["path"], ".github/workflows/ci.yml");
    assert_eq!(json["files"][0]["tier"], "Medium");
}

#[test]
fn surplus_hunk_lines_fail_with_message() {
    let out = run(
        &["--stdin"],
        "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-x\n+y\n+extra\n",
    );
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("invalid diff at line 6: hunk has more lines than its header declares"),
        "{err}"
    );
}

#[test]
fn range_runs_git_diff_in_repo() {
    let repo = git_repo("range-ok");
    let out = run(
        &[
            "--range",
            "HEAD~1..HEAD",
            "--repo",
            repo.to_str().unwrap(),
            "--format",
            "json",
        ],
        "",
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["summary"]["files"], 1);
    assert_eq!(json["files"][0]["path"], "src/auth.rs");
    // An auth path alone is a soft signal.
    assert_eq!(json["files"][0]["tier"], "Medium");
}

/// Tier and score of `.github/workflows/ci.yml` changed by `hunk`.
fn workflow_risk(hunk: &str) -> (String, u64) {
    let path = ".github/workflows/ci.yml";
    let diff = format!("--- a/{path}\n+++ b/{path}\n{hunk}");
    let out = run(&["--stdin", "--format", "json"], &diff);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    let file = &json["files"][0];
    (
        file["tier"].as_str().unwrap().to_string(),
        file["score"].as_u64().unwrap(),
    )
}

#[test]
fn workflow_dependency_bump_is_not_high_even_with_write_access_in_context() {
    let bump = workflow_risk(
        "@@ -4,3 +4,3 @@\n     steps:\n-      - uses: actions/checkout@v4\n+      - uses: actions/checkout@v5\n       - run: cargo audit\n",
    );
    assert_eq!(bump.0, "Medium");
    // Unchanged write access and trigger in the context do not raise the tier.
    let with_context = workflow_risk(
        "@@ -1,7 +1,7 @@\n on: pull_request_target\n permissions:\n   contents: write\n   pull-requests: write\n     steps:\n-      - uses: actions/checkout@v4\n+      - uses: actions/checkout@v5\n       - run: cargo audit\n",
    );
    assert_eq!(with_context, bump);
}

#[test]
fn new_workflow_write_grants_and_pull_request_target_are_high() {
    for added in [
        "  contents: write",
        "  pull-requests: write",
        "  pull_request_target:",
    ] {
        let parent = if added.contains("write") {
            "permissions:"
        } else {
            "on:"
        };
        let (tier, _) = workflow_risk(&format!(
            "@@ -1,2 +1,3 @@\n {parent}\n   x: read\n+{added}\n"
        ));
        assert_eq!(tier, "High", "{added}");
    }
}

#[test]
fn bad_revision_fails_with_git_message() {
    let repo = git_repo("range-bad-rev");
    let out = run(
        &[
            "--range",
            "no-such-rev..HEAD",
            "--repo",
            repo.to_str().unwrap(),
        ],
        "",
    );
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.starts_with("error: git diff no-such-rev..HEAD failed"),
        "{err}"
    );
}

#[test]
fn option_like_range_is_rejected_before_git_runs() {
    let repo = git_repo("range-option");
    let target = repo.join("injected.txt");
    for range in [
        "--stat".to_string(),
        format!("--output={}", target.display()),
    ] {
        let out = run(
            &[
                &format!("--range={range}"),
                "--repo",
                repo.to_str().unwrap(),
            ],
            "",
        );
        assert!(!out.status.success(), "{range}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("invalid range"), "{err}");
    }
    assert!(!target.exists(), "git option was injected");
}

#[test]
fn malformed_diff_fails_with_message() {
    let out = run(&["--stdin"], "--- a/x\n+++ b/x\n@@ -1,3 +1,3 @@\n a\n");
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("invalid diff at line 4: truncated hunk"),
        "{err}"
    );
}

#[test]
fn manifests_and_lockfiles_score_medium_without_hunks() {
    let mut diff = String::new();
    for manifest in ["go.mod", "Cargo.toml", "package.json"] {
        diff.push_str(&format!(
            "--- a/{manifest}\n+++ b/{manifest}\n@@ -1 +1 @@\n-old_dep = 1\n+new_dep = 2\n"
        ));
    }
    for lockfile in ["go.sum", "Cargo.lock", "package-lock.json"] {
        diff.push_str(&format!("--- a/{lockfile}\n+++ b/{lockfile}\n"));
        // Multiple large hunks must not push a lockfile into High risk.
        for hunk in 0..4 {
            let start = hunk * 50 + 1;
            diff.push_str(&format!("@@ -{start},0 +{start},40 @@\n"));
            for line in 0..40 {
                diff.push_str(&format!("+hash_{lockfile}_{hunk}_{line} h1:deadbeef=\n"));
            }
        }
    }

    let json_out = run(&["--stdin", "--format", "json"], &diff);
    assert!(
        json_out.status.success(),
        "{}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let json: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(json["summary"]["high"], 0);
    assert_eq!(json["summary"]["medium"], 6);
    assert_eq!(json["summary"]["low"], 0);
    for manifest in ["go.mod", "Cargo.toml", "package.json"] {
        assert_eq!(tier_of(&json, manifest), "Medium", "{manifest}");
    }
    for lockfile in ["go.sum", "Cargo.lock", "package-lock.json"] {
        assert_eq!(tier_of(&json, lockfile), "Medium", "{lockfile}");
    }

    let md_out = run(&["--stdin"], &diff);
    assert!(
        md_out.status.success(),
        "{}",
        String::from_utf8_lossy(&md_out.stderr)
    );
    let md = String::from_utf8(md_out.stdout).unwrap();
    assert!(!md.contains("### High risk"), "{md}");
    let med_section = &md[md.find("### Medium risk").unwrap()..];

    // Manifests are soft path signals: Medium, ranked above lockfiles.
    for manifest in ["go.mod", "Cargo.toml", "package.json"] {
        assert!(
            med_section.contains(&format!(
                "- `{manifest}` — Risk: Medium (30) · Cost: Low (1): dependency manifest:"
            )),
            "{manifest}:\n{med_section}"
        );
    }
    assert!(med_section.find("`package.json`") < med_section.find("`go.sum`"));

    // Lockfiles appear as one-line summaries in Medium without raw hash hunks.
    for lockfile in ["go.sum", "Cargo.lock", "package-lock.json"] {
        assert!(
            med_section.contains(&format!(
                "- `{lockfile}` — Risk: Medium (25) · Cost: Low (0): dependency lockfile:"
            )),
            "{lockfile}:\n{med_section}"
        );
    }
    assert!(!med_section.contains("```diff"), "{med_section}");
    assert!(
        !md.contains("h1:deadbeef="),
        "lockfile hashes leaked into markdown"
    );
}

#[test]
fn go_repo_scores_test_files_low_and_go_sum_medium() {
    let dir = empty_repo("go-noise-smoke");
    for sub in ["config", "telemetry", "cmd", "svc1", "svc2", "svc3"] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
    }
    std::fs::write(dir.join("go.mod"), "module example.com/app\n\ngo 1.22\n").unwrap();
    std::fs::write(dir.join("go.sum"), "example.com/dep v1.0.0 h1:aaa=\n").unwrap();
    std::fs::write(
        dir.join("config/env.go"),
        "package config\n\nfunc GetBool() bool {\n\treturn false\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("config/env_test.go"),
        "package config\n\nimport \"testing\"\n\nfunc TestGetBool(t *testing.T) {}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("telemetry/telemetry_test.go"),
        "package telemetry\n\nimport \"testing\"\n\nfunc TestSetup(t *testing.T) {}\n",
    )
    .unwrap();
    for (path, pkg) in [
        ("cmd/main.go", "main"),
        ("svc1/a.go", "svc1"),
        ("svc2/b.go", "svc2"),
        ("svc3/c.go", "svc3"),
    ] {
        std::fs::write(
            dir.join(path),
            format!(
                "package {pkg}\n\nimport \"example.com/app/config\"\n\nvar _ = config.GetBool\n"
            ),
        )
        .unwrap();
    }
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "initial"]);

    // Modify go.mod, go.sum, config/env_test.go, telemetry/telemetry_test.go.
    std::fs::write(
        dir.join("go.mod"),
        "module example.com/app\n\ngo 1.22\n\nrequire example.com/dep v1.1.0\n",
    )
    .unwrap();
    let mut sum = String::from("example.com/dep v1.1.0 h1:bbb=\n");
    for i in 0..80 {
        sum.push_str(&format!("example.com/transitive{i} v1.0.0 h1:ccc{i}=\n"));
    }
    std::fs::write(dir.join("go.sum"), sum).unwrap();
    std::fs::write(
        dir.join("config/env_test.go"),
        "package config\n\nimport \"testing\"\n\nfunc TestGetBool(t *testing.T) {\n\tif !GetBool() {\n\t\treturn\n\t}\n}\n\nfunc TestGetOptionalEnvBool(t *testing.T) {\n\tif GetBool() {\n\t\tt.Fatal(\"unexpected\")\n\t}\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("telemetry/telemetry_test.go"),
        "package telemetry\n\nimport \"testing\"\n\nfunc TestSetup(t *testing.T) {}\n\nfunc TestSetupDisabled(t *testing.T) {\n\tif false {\n\t\treturn\n\t}\n}\n",
    )
    .unwrap();
    git(&dir, &["commit", "-q", "-am", "update deps and tests"]);

    let out = run(
        &[
            "--range",
            "HEAD~1..HEAD",
            "--repo",
            dir.to_str().unwrap(),
            "--format",
            "json",
        ],
        "",
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(tier_of(&json, "go.mod"), "Medium");
    assert_eq!(tier_of(&json, "go.sum"), "Medium");
    assert_eq!(tier_of(&json, "config/env_test.go"), "Low");
    assert_eq!(tier_of(&json, "telemetry/telemetry_test.go"), "Low");
    assert_eq!(json["summary"]["high"], 0);
    assert_eq!(json["summary"]["medium"], 2);
    assert_eq!(json["summary"]["low"], 2);
}

fn proof_of<'a>(json: &'a Value, path: &str) -> &'a Value {
    &json["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == path)
        .unwrap_or_else(|| panic!("{path} missing"))["proof"]
}

#[test]
fn without_coverage_flags_untested_high_risk() {
    let json: Value = serde_json::from_str(&stdout(&["--format", "json"], "mixed.diff")).unwrap();
    let p = &json["summary"]["proof"];
    assert_eq!(p["untested"], 3);
    assert_eq!(p["not_applicable"], 3);
    assert_eq!(p["untested_high_risk"], 2);
    for path in ["Cargo.toml", "README.md", "app/format.py"] {
        assert_eq!(proof_of(&json, path)["status"], "not_applicable", "{path}");
    }
    assert_eq!(proof_of(&json, "src/api.rs")["untested_high_risk"], true);
    assert_eq!(proof_of(&json, "web/list.ts")["untested_high_risk"], false);

    let md = stdout(&[], "mixed.diff");
    assert!(
        md.contains("**⚠️ Untested High Risk: 2** — `src/api.rs`, `src/handler.go`\n"),
        "{md}"
    );
    assert!(
        md.contains(
            "- Test proof: UNTESTED — no coverage or matching tests **(untested high risk)**"
        ),
        "{md}"
    );
    assert!(
        md.contains("  - Test proof: UNTESTED — no coverage or matching tests\n"),
        "{md}"
    );
}

#[test]
fn lcov_coverage_proves_changed_lines() {
    let lcov = fixture("mixed.lcov");
    let lcov = lcov.to_str().unwrap();
    let json: Value = serde_json::from_str(&stdout(
        &["--format", "json", "--coverage", lcov],
        "mixed.diff",
    ))
    .unwrap();
    let api = proof_of(&json, "src/api.rs");
    assert_eq!(api["status"], "verified");
    assert_eq!(api["coverage"]["covered"], 1);
    assert_eq!(api["untested_high_risk"], false);
    let list = proof_of(&json, "web/list.ts");
    assert_eq!(list["status"], "untested");
    assert_eq!(list["coverage"]["missed_lines"], serde_json::json!([4]));
    assert_eq!(json["summary"]["proof"]["verified"], 1);
    assert_eq!(json["summary"]["proof"]["untested_high_risk"], 1);
    // Risk and cost do not change with coverage.
    let plain: Value = serde_json::from_str(&stdout(&["--format", "json"], "mixed.diff")).unwrap();
    for key in ["high", "medium", "low", "total_score", "cost"] {
        assert_eq!(json["summary"][key], plain["summary"][key], "{key}");
    }

    let md = stdout(&["--coverage", lcov], "mixed.diff");
    assert!(
        md.contains("- Test proof: Verified — 1/1 changed lines covered (100%)\n"),
        "{md}"
    );
    assert!(
        md.contains("  - Test proof: UNTESTED — 0/1 changed lines covered (0%); missed L4\n"),
        "{md}"
    );
    assert!(
        md.contains("**⚠️ Untested High Risk: 1** — `src/handler.go`\n"),
        "{md}"
    );
}

#[test]
fn bad_coverage_report_fails_with_message() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("bad-coverage");
    std::fs::create_dir_all(&dir).unwrap();
    let report = dir.join("cover.out");
    std::fs::write(&report, "mode: set\nbroken\n").unwrap();
    let out = run(
        &["--stdin", "--coverage", report.to_str().unwrap()],
        "--- a/a.go\n+++ b/a.go\n@@ -1 +1 @@\n-a\n+b\n",
    );
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("cover.out: line 2: malformed coverprofile line `broken`"),
        "{err}"
    );
}

#[test]
fn go_coverprofile_with_module_and_repo_tests() {
    let dir = empty_repo("go-proof");
    for sub in ["config", "svc"] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
    }
    std::fs::write(dir.join("go.mod"), "module example.com/app\n\ngo 1.22\n").unwrap();
    std::fs::write(
        dir.join("config/env.go"),
        "package config\n\nfunc GetBool() bool {\n\treturn false\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("config/env_test.go"),
        "package config\n\nimport \"testing\"\n\nfunc TestGetBool(t *testing.T) {}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("svc/b.go"),
        "package svc\n\nfunc B() int {\n\treturn 1\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("svc/b_test.go"),
        "package svc\n\nimport \"testing\"\n\nfunc TestB(t *testing.T) {}\n",
    )
    .unwrap();
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "initial"]);
    std::fs::write(
        dir.join("config/env.go"),
        "package config\n\nfunc GetBool() bool {\n\tif debug {\n\t\treturn true\n\t}\n\treturn false\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("config/env_test.go"),
        "package config\n\nimport \"testing\"\n\nfunc TestGetBool(t *testing.T) {}\n\nfunc TestGetBoolDebug(t *testing.T) {}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("svc/b.go"),
        "package svc\n\nfunc B() int {\n\treturn 2\n}\n",
    )
    .unwrap();
    git(&dir, &["commit", "-q", "-am", "debug"]);
    let profile = dir.join("cover.out");
    std::fs::write(
        &profile,
        "mode: set\nexample.com/app/config/env.go:3.21,4.11 1 1\nexample.com/app/config/env.go:4.11,6.3 1 0\nexample.com/app/config/env.go:7.2,7.14 1 1\n",
    )
    .unwrap();
    let args = |format: &'static str| {
        vec![
            "--range".to_string(),
            "HEAD~1..HEAD".to_string(),
            "--repo".to_string(),
            dir.to_str().unwrap().to_string(),
            "--coverage".to_string(),
            profile.to_str().unwrap().to_string(),
            "--format".to_string(),
            format.to_string(),
        ]
    };
    let run_args = |format| {
        let args = args(format);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = run(&args, "");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let json: Value = serde_json::from_str(&run_args("json")).unwrap();
    let env = proof_of(&json, "config/env.go");
    assert_eq!(env["status"], "partial");
    assert_eq!(env["coverage"]["covered"], 1);
    assert_eq!(env["coverage"]["uncovered"], 2);
    assert_eq!(env["coverage"]["missed_lines"], serde_json::json!([5, 6]));
    assert_eq!(env["changed_tests"][0]["path"], "config/env_test.go");
    assert_eq!(
        env["changed_tests"][0]["names"],
        serde_json::json!(["TestGetBoolDebug"])
    );
    assert_eq!(env["existing_tests"], serde_json::json!([]));
    let svc = proof_of(&json, "svc/b.go");
    assert_eq!(svc["status"], "existing_tests_only");
    assert_eq!(svc["existing_tests"], serde_json::json!(["svc/b_test.go"]));
    assert_eq!(
        proof_of(&json, "config/env_test.go")["status"],
        "not_applicable"
    );

    let md = run_args("markdown");
    assert!(
        md.contains("**Test proof:** Verified 0 · Partial 1 · Changed tests only 0 · Existing tests only 1 · Untested 0 · Not applicable 1\n"),
        "{md}"
    );
}

/// A mock OpenAI Responses server that answers `count` requests. Returns
/// the base URL and the received request lines.
fn mock_llm(count: usize) -> (String, std::thread::JoinHandle<Vec<String>>) {
    use std::io::{BufRead, BufReader, Read};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let answer = r#"{"overview": "Removes the error guard in the handler.", "changes": [{"area": "request handling", "summary": "errors from read() are no longer returned", "files": ["src/handler.go"], "lines": ["src/handler.go:L20-L22"]}], "review_focus": ["handler.go has no tests"]}"#;
    let body = serde_json::json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": answer}]}]}).to_string();
    let handle = std::thread::spawn(move || {
        let mut lines = Vec::new();
        for _ in 0..count {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let mut len = 0;
            loop {
                let mut h = String::new();
                reader.read_line(&mut h).unwrap();
                if h.trim().is_empty() {
                    break;
                }
                if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
            }
            let mut raw = vec![0; len];
            reader.read_exact(&mut raw).unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            lines.push(request_line.trim_end().to_string());
        }
        lines
    });
    (base, handle)
}

#[test]
fn llm_summary_is_opt_in() {
    let (base, server) = mock_llm(2);
    let endpoint = format!("{base}/openai/v1");
    let llm = [
        "--llm-provider",
        "openai-responses",
        "--llm-model",
        "gpt-test",
        "--llm-endpoint",
        endpoint.as_str(),
        "--llm-api-key",
        "sk-cli-secret",
    ];
    let json_args: Vec<&str> = ["--format", "json"].iter().chain(&llm).copied().collect();
    let with: Value = serde_json::from_str(&stdout(&json_args, "mixed.diff")).unwrap();
    let md = stdout(&llm, "mixed.diff");
    assert_eq!(
        server.join().unwrap(),
        vec!["POST /openai/v1/responses HTTP/1.1"; 2]
    );

    let ai = &with["llm_summary"];
    assert_eq!(ai["provider"], "openai-responses");
    assert_eq!(ai["model"], "gpt-test");
    assert_eq!(ai["overview"], "Removes the error guard in the handler.");
    assert_eq!(ai["changes"][0]["files"][0], "src/handler.go");
    assert_eq!(ai["changes"][0]["lines"][0], "src/handler.go:L20-L22");
    assert!(md.contains("### AI summary"), "{md}");
    assert!(
        md.contains("- **request handling:** errors from read\\(\\) are no longer returned — `src/handler.go`, `src/handler.go:L20-L22`"),
        "{md}"
    );
    assert!(md.find("### AI summary") < md.find("### High risk"));
    assert!(!md.contains("sk-cli-secret") && !with.to_string().contains("sk-cli-secret"));

    // Without LLM flags the output has no summary, and the rest is the same.
    let offline_json = stdout(&["--format", "json"], "mixed.diff");
    assert!(!offline_json.contains("llm_summary"));
    let mut stripped = with.clone();
    stripped.as_object_mut().unwrap().remove("llm_summary");
    assert_eq!(
        stripped,
        serde_json::from_str::<Value>(&offline_json).unwrap()
    );
    let offline_md = stdout(&[], "mixed.diff");
    assert!(!offline_md.contains("AI summary"));
    let ai_start = md.find("### AI summary").unwrap();
    let ai_end = md.find("### High risk").unwrap();
    // The AI summary embeds the handler.go hunk (indented in its list item);
    // High risk does not repeat it.
    let hunk_header = "@@ -20,6 +20,3 @@ func handle(w http.ResponseWriter, r *http.Request) {";
    let diff = format!(
        "```diff\n{hunk_header}\n \tbody, err := read(r)\n-\tif err != nil {{\n-\t\treturn\n-\t}}\n \tprocess(body)\n }}\n```\n"
    );
    let indented: String = diff.lines().map(|l| format!("  {l}\n")).collect();
    assert!(md[ai_start..ai_end].contains(&indented), "{md}");
    assert!(!md[ai_end..].contains(&diff), "{md}");
    let note = format!("_Diff of hunk `{hunk_header}` is shown in the AI summary above._\n");
    let drawer =
        format!("<details>\n<summary>Show diff (7 lines)</summary>\n\n{diff}\n</details>\n");
    let without_ai = format!("{}{}", &md[..ai_start], &md[ai_end..]).replace(&note, &drawer);
    assert_eq!(without_ai, offline_md);
}

#[test]
fn llm_failure_is_a_warning_and_bad_config_is_an_error() {
    // Nothing listens on this port after the listener is dropped.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let endpoint = format!("http://127.0.0.1:{port}/v1");
    let diff = std::fs::read_to_string(fixture("mixed.diff")).unwrap();
    let out = run(
        &[
            "--stdin",
            "--llm-provider",
            "openai",
            "--llm-model",
            "m",
            "--llm-endpoint",
            &endpoint,
            "--llm-api-key",
            "sk-cli-secret",
        ],
        &diff,
    );
    assert!(out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.starts_with("warning: LLM summary skipped:"), "{err}");
    assert!(!err.contains("sk-cli-secret"), "{err}");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("AI summary"));

    let out = run(
        &[
            "--stdin",
            "--llm-provider",
            "openai",
            "--llm-model",
            "m",
            "--llm-endpoint",
            "http://gateway.example.com/v1",
            "--llm-api-key",
            "sk-cli-secret",
        ],
        &diff,
    );
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("invalid --llm-endpoint"), "{err}");
    assert!(!err.contains("sk-cli-secret"), "{err}");
}
