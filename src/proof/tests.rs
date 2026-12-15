use super::*;
use crate::diff::parse;
use coverage::PathContext;

fn files(diff: &str) -> Vec<FileDiff> {
    parse(diff).unwrap()
}

fn change(path: &str) -> String {
    format!("--- a/{path}\n+++ b/{path}\n@@ -1,2 +1,3 @@\n ctx\n-a = 1\n+a = 2\n+b = 3\n")
}

fn prove(prover: &Prover, diff: &str, path: &str, tier: Tier) -> Proof {
    let files = files(diff);
    let file = files.iter().find(|f| f.path() == path).unwrap();
    prover.for_diff(&files).prove(file, tier)
}

fn lcov(path: &str, hits: &[(u32, u64)]) -> CoverageMap {
    let das: String = hits.iter().map(|(l, h)| format!("DA:{l},{h}\n")).collect();
    CoverageMap::parse(
        &format!("SF:{path}\n{das}end_of_record\n"),
        &PathContext::default(),
    )
    .unwrap()
}

#[test]
fn non_production_files_are_not_applicable() {
    let mut diff: String = [
        "README.md",
        "docs/guide.txt",
        "go.sum",
        "Cargo.lock",
        "src/a_test.go",
        "web/a.test.ts",
        "tests/it.rs",
        "src/llm/tests.rs",
        "Cargo.toml",
    ]
    .iter()
    .map(|p| change(p))
    .collect();
    diff.push_str("diff --git a/img.rs b/img.rs\nBinary files a/img.rs and b/img.rs differ\n");
    diff.push_str("diff --git a/mode.rs b/mode.rs\nold mode 100644\nnew mode 100755\n");
    diff.push_str("--- a/fmt.rs\n+++ b/fmt.rs\n@@ -1 +1 @@\n-fn f(){}\n+fn f() {}\n");
    diff.push_str("--- a/gone.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-fn f() {}\n");
    let files = files(&diff);
    let default = Prover::default();
    let prover = default.for_diff(&files);
    for f in &files {
        let p = prover.prove(f, Tier::High);
        assert_eq!(p.status, ProofStatus::NotApplicable, "{}", f.path());
        assert!(!p.untested_high_risk, "{}", f.path());
    }
}

#[test]
fn untested_high_risk_without_coverage_or_tests() {
    let diff = change("src/api.rs");
    let p = prove(&Prover::default(), &diff, "src/api.rs", Tier::High);
    assert_eq!(p.status, ProofStatus::Untested);
    assert!(p.untested_high_risk);
    let p = prove(&Prover::default(), &diff, "src/api.rs", Tier::Medium);
    assert_eq!(p.status, ProofStatus::Untested);
    assert!(!p.untested_high_risk);
}

#[test]
fn coverage_gives_verified_partial_and_zero() {
    let diff = change("src/api.rs");
    let with = |hits: &[(u32, u64)]| {
        let prover = Prover::new(Some(lcov("src/api.rs", hits)), None);
        prove(&prover, &diff, "src/api.rs", Tier::High)
    };
    let p = with(&[(1, 1), (2, 1), (3, 4)]);
    assert_eq!(p.status, ProofStatus::Verified);
    assert_eq!(p.coverage.as_ref().unwrap().covered, 2);
    assert!(!p.untested_high_risk);

    let p = with(&[(2, 1), (3, 0)]);
    assert_eq!(p.status, ProofStatus::Partial);
    assert_eq!(p.coverage.as_ref().unwrap().missed_lines, vec![3]);
    assert!(!p.untested_high_risk);

    let p = with(&[(2, 0), (3, 0)]);
    assert_eq!(p.status, ProofStatus::Untested);
    assert!(p.untested_high_risk);

    // No executable changed lines: fall back to test matching.
    let p = with(&[(1, 1)]);
    assert_eq!(p.status, ProofStatus::Untested);
    assert_eq!(p.coverage.as_ref().unwrap().executable(), 0);
}

#[test]
fn high_percentage_is_verified() {
    let mut diff = String::from("--- a/a.go\n+++ b/a.go\n@@ -0,0 +1,5 @@\n");
    for i in 0..5 {
        diff.push_str(&format!("+x{i}()\n"));
    }
    let cov = lcov("a.go", &[(1, 1), (2, 1), (3, 1), (4, 1), (5, 0)]);
    let p = prove(&Prover::new(Some(cov), None), &diff, "a.go", Tier::High);
    assert_eq!(p.status, ProofStatus::Verified);
    assert_eq!(p.coverage.unwrap().percent(), Some(80));
}

#[test]
fn just_below_threshold_is_partial() {
    let mut diff = String::from("--- a/a.go\n+++ b/a.go\n@@ -0,0 +1,250 @@\n");
    let mut lcov_text = String::from("SF:a.go\n");
    for i in 1..=250 {
        diff.push_str(&format!("+x{i}()\n"));
        lcov_text.push_str(&format!("DA:{i},{}\n", u8::from(i <= 199)));
    }
    lcov_text.push_str("end_of_record\n");
    let cov = CoverageMap::parse(&lcov_text, &PathContext::default()).unwrap();
    let p = prove(&Prover::new(Some(cov), None), &diff, "a.go", Tier::High);
    assert_eq!(p.status, ProofStatus::Partial);
    assert_eq!(p.coverage.unwrap().percent(), Some(80));
}

#[test]
fn zero_coverage_with_changed_tests_is_still_flagged() {
    let diff = [
        change("pkg/a.go"),
        "--- a/pkg/a_test.go\n+++ b/pkg/a_test.go\n@@ -1 +1,2 @@\n x\n+func TestA(t *testing.T) {}\n"
            .to_string(),
    ]
    .concat();
    let p = prove(&Prover::default(), &diff, "pkg/a.go", Tier::High);
    assert_eq!(p.status, ProofStatus::ChangedTestsOnly);
    assert_eq!(p.changed_tests[0].names, vec!["TestA"]);
    assert!(!p.untested_high_risk);

    let cov = lcov("pkg/a.go", &[(2, 0), (3, 0)]);
    let p = prove(&Prover::new(Some(cov), None), &diff, "pkg/a.go", Tier::High);
    assert_eq!(p.status, ProofStatus::ChangedTestsOnly);
    assert!(p.untested_high_risk);
}

#[test]
fn scanned_inline_tests_need_a_matching_checkout() {
    let dir = std::env::temp_dir().join(format!("bcr-stale-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let filler = "    // filler\n".repeat(20);
    std::fs::write(
        dir.join("src/a.rs"),
        format!("#[cfg(test)]\nmod tests {{\n{filler}    #[test]\n    fn checks() {{\n        assert!(true);\n    }}\n}}\n"),
    )
    .unwrap();
    let prover = Prover::load(&[] as &[&Path], Some(&dir)).unwrap();

    // Matching checkout: a body-only edit inside the inline test counts.
    let matching = "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -24,3 +24,3 @@\n     fn checks() {\n-        assert!(false);\n+        assert!(true);\n     }\n";
    let p = prove(&prover, matching, "src/a.rs", Tier::High);
    assert_eq!(p.status, ProofStatus::ChangedTestsOnly);
    assert_eq!(p.changed_tests[0].names, vec!["checks"]);

    // Stale checkout: a production edit on the checkout's test lines does not.
    let stale = "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -24,3 +24,3 @@\n fn compute() -> u32 {\n-    1\n+    2\n }\n";
    let p = prove(&prover, stale, "src/a.rs", Tier::High);
    assert_eq!(p.changed_tests, vec![]);
    assert_eq!(p.existing_tests, Vec::<String>::new());
    assert_eq!(p.status, ProofStatus::Untested);
    assert!(p.untested_high_risk);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn existing_repo_tests_are_used_when_diff_has_none() {
    let dir = std::env::temp_dir().join(format!("bcr-proof-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("app")).unwrap();
    std::fs::write(dir.join("app/test_fmt.py"), "def test_x(): pass\n").unwrap();
    let prover = Prover::load(&[] as &[&Path], Some(&dir)).unwrap();
    let p = prove(&prover, &change("app/fmt.py"), "app/fmt.py", Tier::High);
    assert_eq!(p.status, ProofStatus::ExistingTestsOnly);
    assert_eq!(p.existing_tests, vec!["app/test_fmt.py"]);
    assert!(!p.untested_high_risk);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn summary_counts_statuses() {
    let diff = [change("a.rs"), change("README.md")].concat();
    let files = files(&diff);
    let default = Prover::default();
    let prover = default.for_diff(&files);
    let proofs: Vec<Proof> = files.iter().map(|f| prover.prove(f, Tier::High)).collect();
    let s = ProofSummary::count(&proofs);
    assert_eq!(s.untested, 1);
    assert_eq!(s.not_applicable, 1);
    assert_eq!(s.untested_high_risk, 1);
}
