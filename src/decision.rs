//! Opt-in dry-run review decision: would the report allow approval, or must a
//! person review the change? Read-only: no approvals, merges or API writes.

use serde::Serialize;

use crate::detectors::is_test_file;
use crate::diff::FileStatus;
use crate::lang::Lang;
use crate::proof::ProofStatus;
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
    let mut holds = Vec::new();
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
        let status = f.proof.status;
        if status == ProofStatus::NotApplicable {
            if unusable.is_none() && !is_exempt(f) {
                let detail = "no test proof applies to this file type";
                holds.push(reason("uninspected_change", path, detail));
            }
        } else if status != ProofStatus::Verified {
            let status = serde_json::to_value(status).expect("status serializes");
            let detail = format!("test proof is {}", status.as_str().unwrap_or_default());
            holds.push(reason("insufficient_proof", path, detail));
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
            reasons: vec![reason("no_blockers", None, detail)],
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
}
