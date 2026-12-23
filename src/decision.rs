//! Opt-in dry-run review decision: would the report allow approval, or must a
//! person review the change? Read-only: no approvals, merges or API writes.

use serde::Serialize;

use crate::detectors::is_test_file;
use crate::diff::FileStatus;
use crate::lang::Lang;
use crate::proof::{ProofStatus, VERIFIED_PERCENT};
use crate::score::{FileReport, Report};

/// Docs that need no test proof.
const DOC_EXTS: [&str; 3] = ["md", "rst", "adoc"];

/// CI result known to the caller. `None` means unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CiStatus {
    Passed,
    Failed,
    Pending,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    WouldApprove,
    Hold,
}

/// One stable reason code, with the file it applies to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reason {
    pub code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Decision {
    pub dry_run: bool,
    pub decision: Verdict,
    pub ci: Option<CiStatus>,
    pub reasons: Vec<Reason>,
}

/// Trusted review policy from the CLI. A floor above the default and protected
/// paths add holds; a floor below the default can pass a measured `partial`
/// file. It cannot override CI, hard signals, unusable input or missing evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    /// Minimum changed-line coverage percent (1-100) for a production file.
    pub min_coverage: u64,
    /// Repository-relative files or directories that always need a person.
    pub protected: Vec<String>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            min_coverage: VERIFIED_PERCENT,
            protected: Vec::new(),
        }
    }
}

impl Policy {
    /// The same checks as the CLI: a floor of 1-100 and clean protected paths.
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=100).contains(&self.min_coverage) {
            return Err("min_coverage must be 1-100".into());
        }
        self.protected
            .iter()
            .try_for_each(|p| protected_path(p).map(drop))
    }
}

/// A clean repository-relative path: no leading `/`, no `.` or `..` parts.
/// Returns it without a leading `./` or trailing `/`.
pub fn protected_path(s: &str) -> Result<String, String> {
    let p = s.strip_prefix("./").unwrap_or(s).trim_end_matches('/');
    if p.is_empty() || s.starts_with('/') || p.split('/').any(|c| matches!(c, "" | "." | "..")) {
        return Err("need a repository-relative path such as `src/auth`".into());
    }
    Ok(p.to_string())
}

/// Path components after lexical cleanup: `a/./b//c/../d` gives `a b d`.
fn components(path: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for c in path.split('/') {
        match c {
            "" | "." => {}
            ".." => drop(out.pop()),
            c => out.push(c),
        }
    }
    out
}

/// The protected entry that `path` is, or is inside. Whole components only.
fn protected_by<'a>(policy: &'a Policy, path: &str) -> Option<&'a str> {
    let path = components(path);
    policy.protected.iter().map(String::as_str).find(|p| {
        let p = components(p);
        !p.is_empty() && path.starts_with(&p)
    })
}

fn reason(code: &'static str, path: Option<&str>, detail: impl Into<String>) -> Reason {
    let path = path.map(str::to_string);
    Reason {
        code,
        path,
        detail: detail.into(),
    }
}

/// A file without test proof that is still safe to skip: docs, or a test file
/// in a known language. Cosmetic-only source is not exempt.
fn is_exempt(f: &FileReport) -> bool {
    let ext = f.path.rsplit_once('.').map_or("", |(_, e)| e);
    DOC_EXTS.contains(&ext) || (is_test_file(&f.path) && Lang::from_path(&f.path).is_some())
}

/// True when the hunk patch has a `+` or `-` line after its header.
fn has_edits(patch: &str) -> bool {
    patch.lines().skip(1).any(|l| l.starts_with(['+', '-']))
}

/// Hold unless CI passed, every file has inspected content edits, no file or
/// hunk has a hard signal, and every file is verified by coverage or exempt.
pub fn decide(report: &Report, ci: Option<CiStatus>) -> Decision {
    decide_with(report, ci, &Policy::default())
}

/// [`decide`] with a trusted policy: a coverage floor and protected paths.
/// An invalid policy holds with one `invalid_policy` reason and checks nothing else.
pub fn decide_with(report: &Report, ci: Option<CiStatus>, policy: &Policy) -> Decision {
    if let Err(e) = policy.validate() {
        let reasons = vec![reason("invalid_policy", None, e)];
        return Decision {
            dry_run: true,
            decision: Verdict::Hold,
            ci,
            reasons,
        };
    }
    let mut holds = Vec::new();
    let mut passes = Vec::new();
    match ci {
        Some(CiStatus::Passed) => {}
        Some(CiStatus::Failed) => holds.push(reason("ci_failed", None, "CI failed")),
        Some(CiStatus::Pending) => holds.push(reason("ci_pending", None, "CI has not finished")),
        None => holds.push(reason("ci_unknown", None, "CI status not given")),
    }
    if report.files.is_empty() {
        holds.push(reason("empty_diff", None, "no changes to review"));
    }
    for f in &report.files {
        let path = Some(f.path.as_str());
        let unusable = if f.binary {
            Some(("binary_change", "binary content not inspected"))
        } else if f.status == FileStatus::Deleted {
            Some(("deleted_file", "deleted content not inspected"))
        } else if f.hunks.is_empty() {
            Some(("no_hunks", "no content edits to inspect"))
        } else if !f.hunks.iter().all(|h| has_edits(&h.patch)) {
            Some(("no_edits", "a hunk has no added or removed lines"))
        } else {
            None
        };
        if let Some((code, detail)) = unusable {
            holds.push(reason(code, path, detail));
        }
        let hunk_signals = f.hunks.iter().flat_map(|h| &h.reasons);
        for s in f.reasons.iter().chain(hunk_signals).filter(|s| s.hard) {
            holds.push(reason(
                "hard_signal",
                path,
                format!("{}: {}", s.detector, s.reason),
            ));
        }
        let sides = std::iter::once(&f.path).chain(&f.old_path);
        if let Some((side, p)) = sides
            .filter_map(|s| Some((s, protected_by(policy, s)?)))
            .next()
        {
            let detail = format!("{side} is protected by `{p}`");
            holds.push(reason("protected_path", path, detail));
        }
        let status = f.proof.status;
        let cov = f.proof.coverage.as_ref().filter(|c| c.executable() > 0);
        if status == ProofStatus::NotApplicable {
            if unusable.is_none() && !is_exempt(f) {
                let detail = "no test proof applies to this file type";
                holds.push(reason("uninspected_change", path, detail));
            }
        } else {
            let floor = policy.min_coverage;
            let measured = cov.map(|c| {
                let total = c.executable();
                format!(
                    "{}/{total} changed lines covered, floor {floor}%",
                    c.covered
                )
            });
            // Only measured coverage counts, whatever the status claims.
            let meets_floor = cov.is_some_and(|c| c.reaches(floor));
            match (status, measured) {
                (ProofStatus::Verified, Some(_)) if meets_floor => {}
                (ProofStatus::Verified, Some(m)) => {
                    holds.push(reason("coverage_below_floor", path, m))
                }
                // Only a floor below the default can pass a partial file.
                (ProofStatus::Partial, Some(m)) if meets_floor => {
                    passes.push(reason("coverage_floor_met", path, m))
                }
                (_, m) => {
                    let status = serde_json::to_value(status).expect("status serializes");
                    let status = status.as_str().unwrap_or_default();
                    let claims =
                        matches!(f.proof.status, ProofStatus::Verified | ProofStatus::Partial);
                    let detail = match m {
                        Some(m) => format!("test proof is {status}: {m}"),
                        None if claims => {
                            format!("test proof is {status}: no measured changed lines")
                        }
                        None => format!("test proof is {status}"),
                    };
                    holds.push(reason("insufficient_proof", path, detail));
                }
            }
        }
    }
    if holds.is_empty() {
        let p = &report.summary.proof;
        let detail = format!(
            "CI passed; no hard signals; {} verified, {} not applicable",
            p.verified, p.not_applicable
        );
        return Decision {
            dry_run: true,
            decision: Verdict::WouldApprove,
            ci,
            reasons: std::iter::once(reason("no_blockers", None, detail))
                .chain(passes)
                .collect(),
        };
    }
    Decision {
        dry_run: true,
        decision: Verdict::Hold,
        ci,
        reasons: holds,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detectors::{AstDetector, Detector};
    use crate::diff::{FileDiff, parse};
    use crate::proof::Prover;
    use crate::proof::coverage::CoverageMap;
    use crate::score::Scorer;
    use crate::signal::Signal;

    /// Test detector: fixed signals for files whose path contains a key.
    struct Fixed(&'static str, Vec<Signal>);

    impl Detector for Fixed {
        fn detect(&self, file: &FileDiff) -> Vec<Signal> {
            if file.path().contains(self.0) {
                self.1.clone()
            } else {
                Vec::new()
            }
        }
    }

    const RS: &str = "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-fn a() {}\n+fn a() { b(); }\n";
    const DOC: &str = "--- a/README.md\n+++ b/README.md\n@@ -1 +1 @@\n-a\n+b\n";

    fn report(diff: &str, lcov: Option<&str>) -> Report {
        let cov = lcov.map(|l| CoverageMap::parse(l, &Default::default()).unwrap());
        let same = Signal::file("t", 1, "same");
        let fixed = Fixed("hard", vec![same.clone(), same.in_hunk(0).hard()]);
        Scorer::new(vec![Box::new(fixed), Box::new(AstDetector)])
            .with_prover(Prover::new(cov, None))
            .score(&parse(diff).unwrap())
    }

    fn codes(d: &Decision) -> Vec<&str> {
        d.reasons.iter().map(|r| r.code).collect()
    }

    #[test]
    fn approves_verified_change_with_passed_ci() {
        let r = report(RS, Some("SF:src/a.rs\nDA:1,1\nend_of_record\n"));
        let d = decide(&r, Some(CiStatus::Passed));
        assert_eq!(d.decision, Verdict::WouldApprove);
        assert_eq!(codes(&d), ["no_blockers"]);
        assert_eq!(
            d.reasons[0].detail,
            "CI passed; no hard signals; 1 verified, 0 not applicable"
        );
    }

    #[test]
    fn only_docs_and_known_test_files_are_exempt() {
        let test = "--- a/tests/t.rs\n+++ b/tests/t.rs\n@@ -1 +1 @@\n-x\n+y\n";
        let d = decide(
            &report(&format!("{DOC}{test}"), None),
            Some(CiStatus::Passed),
        );
        assert_eq!(d.decision, Verdict::WouldApprove, "{:?}", d.reasons);
    }

    #[test]
    fn holds_on_uninspected_changes() {
        let cases = [
            ("diff --git a/src/h.rs b/src/h.rs\n", "no_hunks"),
            (
                "diff --git a/run.sh b/run.sh\nold mode 100644\nnew mode 100755\n",
                "no_hunks",
            ),
            (
                "--- a/src/a.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-fn a() {}\n",
                "deleted_file",
            ),
            (
                "--- a/run.sh\n+++ b/run.sh\n@@ -1 +1 @@\n-echo a\n+echo b\n",
                "uninspected_change",
            ),
            (
                "--- a/src/c.rs\n+++ b/src/c.rs\n@@ -1 +1 @@\n-fn c() {}\n+fn c()  {}\n",
                "uninspected_change",
            ),
            (
                "--- a/m.go\n+++ b/m.go\n@@ -1 +1 @@\n-//go:build linux\n+//go:build !linux\n",
                "uninspected_change",
            ),
            (
                "--- a/tests/run.sh\n+++ b/tests/run.sh\n@@ -1 +1 @@\n-a\n+b\n",
                "uninspected_change",
            ),
            (
                "--- a/README.md\n+++ b/README.md\n@@ -1 +1 @@\n a\n",
                "no_edits",
            ),
            (
                "--- a/README.md\n+++ b/README.md\n@@ -0,0 +0,0 @@\n",
                "no_edits",
            ),
            // A sensitive path without a hard signal still needs a person.
            (
                "--- a/Cargo.toml\n+++ b/Cargo.toml\n@@ -1 +1 @@\n-a = 1\n+a = 2\n",
                "uninspected_change",
            ),
        ];
        for (diff, code) in cases {
            let d = decide(&report(diff, None), Some(CiStatus::Passed));
            assert_eq!(codes(&d), [code], "{diff}");
        }
    }

    #[test]
    fn holds_on_ci_and_empty_diff() {
        let empty = report("", None);
        assert_eq!(codes(&decide(&empty, None)), ["ci_unknown", "empty_diff"]);
        assert_eq!(
            codes(&decide(&report(DOC, None), Some(CiStatus::Failed))),
            ["ci_failed"]
        );
        assert_eq!(
            codes(&decide(&report(DOC, None), Some(CiStatus::Pending))),
            ["ci_pending"]
        );
    }

    #[test]
    fn holds_on_untested_and_tests_only_proof() {
        let d = decide(&report(RS, None), Some(CiStatus::Passed));
        assert_eq!(d.decision, Verdict::Hold);
        assert_eq!(codes(&d), ["insufficient_proof"]);
        assert_eq!(d.reasons[0].path.as_deref(), Some("src/a.rs"));
        assert_eq!(d.reasons[0].detail, "test proof is untested");
        let with_test = format!("{RS}--- a/tests/a.rs\n+++ b/tests/a.rs\n@@ -1 +1 @@\n-x\n+a();\n");
        let d = decide(&report(&with_test, None), Some(CiStatus::Passed));
        assert_eq!(d.reasons[0].detail, "test proof is changed_tests_only");
    }

    #[test]
    fn holds_on_file_and_hunk_hard_signals() {
        // A soft file signal with the same text must not hide the hard hunk signal.
        let hard =
            "--- a/src/hard.rs\n+++ b/src/hard.rs\n@@ -1 +1 @@\n-fn a() {}\n+fn a() { b(); }\n";
        let r = report(hard, Some("SF:src/hard.rs\nDA:1,1\nend_of_record\n"));
        assert_eq!(codes(&decide(&r, Some(CiStatus::Passed))), ["hard_signal"]);
        let guard = "--- a/src/g.rs\n+++ b/src/g.rs\n@@ -1,4 +1,3 @@\n fn f(x: u8) {\n-    if x == 0 { return; }\n     g(x);\n }\n";
        let r = report(guard, Some("SF:src/g.rs\nDA:2,1\nend_of_record\n"));
        assert!(
            r.files[0].reasons.iter().all(|s| !s.hard),
            "hard signal is in the hunk"
        );
        let d = decide(&r, Some(CiStatus::Passed));
        assert!(codes(&d).contains(&"hard_signal"), "{:?}", d.reasons);
    }

    fn with(r: &Report, min_coverage: u64, protected: &[&str]) -> Vec<&'static str> {
        let protected = protected.iter().map(|p| p.to_string()).collect();
        let policy = Policy {
            min_coverage,
            protected,
        };
        let d = decide_with(r, Some(CiStatus::Passed), &policy);
        d.reasons.iter().map(|r| r.code).collect()
    }

    #[test]
    fn coverage_floor_uses_the_exact_ratio_and_needs_measured_lines() {
        let diff = "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1,5 @@\n-x();\n+a();\n+b();\n+c();\n+d();\n+e();\n";
        let lcov = |hits: &str| format!("SF:src/a.rs\n{hits}end_of_record\n");
        let verified = report(
            diff,
            Some(&lcov("DA:1,1\nDA:2,1\nDA:3,1\nDA:4,1\nDA:5,0\n")),
        );
        assert_eq!(with(&verified, 80, &[]), ["no_blockers"]);
        assert_eq!(with(&verified, 81, &[]), ["coverage_below_floor"]);
        // 2 of 3 executable lines: 66.7%, not rounded to 67%.
        let partial = report(diff, Some(&lcov("DA:1,1\nDA:2,1\nDA:3,0\n")));
        let details = |floor| {
            let policy = Policy {
                min_coverage: floor,
                ..Policy::default()
            };
            let d = decide_with(&partial, Some(CiStatus::Passed), &policy);
            d.reasons
                .into_iter()
                .map(|r| (r.code, r.detail))
                .collect::<Vec<_>>()
        };
        let (pass, hold) = (details(66), details(67));
        assert_eq!(
            pass[1],
            (
                "coverage_floor_met",
                "2/3 changed lines covered, floor 66%".into()
            )
        );
        assert_eq!(
            hold,
            [(
                "insufficient_proof",
                "test proof is partial: 2/3 changed lines covered, floor 67%".into()
            )]
        );
        let zero = report(diff, Some(&lcov("DA:1,0\n")));
        assert_eq!(with(&zero, 1, &[]), ["insufficient_proof"]);
        assert_eq!(with(&report(diff, None), 1, &[]), ["insufficient_proof"]);
    }

    #[test]
    fn invalid_policy_holds_before_any_ratio() {
        let diff = "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-x();\n+a();\n";
        let r = report(diff, Some("SF:src/a.rs\nDA:1,1\nend_of_record\n"));
        assert_eq!(with(&r, 100, &["./src/"]), ["protected_path"]);
        for (floor, path) in [
            (0, "src"),
            (101, "src"),
            (u64::MAX, "src"),
            (80, ""),
            (80, "/etc"),
            (80, "a/../b"),
        ] {
            let d = decide_with(
                &r,
                Some(CiStatus::Passed),
                &Policy {
                    min_coverage: floor,
                    protected: vec![path.into()],
                },
            );
            assert_eq!(
                (d.decision, codes(&d)),
                (Verdict::Hold, vec!["invalid_policy"]),
                "{floor} {path}"
            );
        }
    }

    #[test]
    fn mismatched_proof_from_a_caller_holds() {
        let diff = "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-x();\n+a();\n";
        let good = report(diff, Some("SF:src/a.rs\nDA:1,1\nend_of_record\n"));
        let mut no_lines = good.clone();
        no_lines.files[0].proof.coverage = None; // "verified" without measurement
        let d = decide(&no_lines, Some(CiStatus::Passed));
        assert_eq!(codes(&d), ["insufficient_proof"]);
        assert_eq!(
            d.reasons[0].detail,
            "test proof is verified: no measured changed lines"
        );
        // A lower floor passes only `partial`, not other states with coverage.
        for status in [ProofStatus::Untested, ProofStatus::ChangedTestsOnly] {
            let mut r = good.clone();
            r.files[0].proof.status = status;
            assert_eq!(with(&r, 1, &[]), ["insufficient_proof"], "{status:?}");
        }
    }

    #[test]
    fn protected_paths_match_whole_parts_and_the_old_rename_side() {
        let doc = |p: &str| format!("--- a/{p}\n+++ b/{p}\n@@ -1 +1 @@\n-a\n+b\n");
        let rename = "diff --git a/secret/x.md b/pub/x.md\nsimilarity index 50%\nrename from secret/x.md\nrename to pub/x.md\n--- a/secret/x.md\n+++ b/pub/x.md\n@@ -1 +1 @@\n-a\n+b\n";
        let r = report(
            &format!("{}{}{rename}", doc("docs/a.md"), doc("docsx/b.md")),
            None,
        );
        assert_eq!(with(&r, 80, &["docsx/b", "doc"]), ["no_blockers"]);
        assert_eq!(with(&r, 80, &["docs/", "docsx/b.md", "secret"]).len(), 3);
        let d = decide_with(
            &r,
            Some(CiStatus::Passed),
            &Policy {
                protected: vec!["secret".into()],
                ..Policy::default()
            },
        );
        assert_eq!(d.reasons[0].path.as_deref(), Some("pub/x.md"));
        assert_eq!(d.reasons[0].detail, "secret/x.md is protected by `secret`");
        // Plain unified diffs can keep `./`; components still match.
        let dotted = "--- ./docs/a.md\n+++ ./docs/a.md\n@@ -1 +1 @@\n-a\n+b\n--- ./secret/y.md\n+++ ./pub/y.md\n@@ -1 +1 @@\n-a\n+b\n";
        let r = report(dotted, None);
        assert_eq!(with(&r, 80, &["docs", "secret"]), ["protected_path"; 2]);
        assert_eq!(with(&r, 80, &["pub/y.md"]), ["protected_path"]);
    }
}
