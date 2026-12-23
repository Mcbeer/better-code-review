//! JSON renderer for downstream passes.

use crate::score::Report;

/// Pretty-printed JSON. Field order and file order are deterministic.
pub fn render(report: &Report) -> String {
    serde_json::to_string_pretty(report).expect("report is always serializable")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detectors::HardPathDetector;
    use crate::diff::parse;
    use crate::score::Scorer;
    use serde_json::Value;

    #[test]
    fn renders_schema() {
        let diff = "--- a/Cargo.toml\n+++ b/Cargo.toml\n@@ -1 +1 @@\n-a = 1\n+a = 2\n";
        let report = Scorer::new(vec![Box::new(HardPathDetector)]).score(&parse(diff).unwrap());
        let out = render(&report);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["summary"]["files"], 1);
        assert_eq!(v["summary"]["medium"], 1);
        let f = &v["files"][0];
        assert_eq!(f["path"], "Cargo.toml");
        assert_eq!(f["status"], "modified");
        assert_eq!(f["tier"], "Medium");
        assert_eq!(f["score"], 30);
        assert_eq!(f["reasons"][0]["detector"], "hard-path");
        assert_eq!(f["reasons"][0]["hard"], false);
        assert!(f["reasons"][0].get("hunk").is_none());
        let h = &f["hunks"][0];
        assert_eq!(h["new_start"], 1);
        assert_eq!(h["tier"], "Low");
        assert_eq!(h["patch"], "@@ -1 +1 @@\n-a = 1\n+a = 2");
        // Cost sits beside risk and does not change it.
        assert_eq!(f["cost"]["score"], 1);
        assert_eq!(f["cost"]["tier"], "Low");
        assert_eq!(f["cost"]["breakdown"][0]["signal"], "lines");
        assert_eq!(f["cost"]["breakdown"][0]["detail"], "2 changed lines");
        assert_eq!(v["summary"]["cost"]["total_score"], 1);
        assert_eq!(v["summary"]["cost"]["low"], 1);
        assert_eq!(v["summary"]["cost"]["high"], 0);
        // Test proof does not apply to a manifest.
        assert_eq!(f["proof"]["status"], "not_applicable");
        assert_eq!(f["proof"]["untested_high_risk"], false);
        assert_eq!(v["summary"]["proof"]["not_applicable"], 1);
    }

    #[test]
    fn renders_proof_fields() {
        use crate::proof::Prover;
        use crate::proof::coverage::CoverageMap;
        let diff = "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1,2 @@\n-x();\n+y();\n+z();\n";
        let cov = CoverageMap::parse(
            "SF:src/a.rs\nDA:1,3\nDA:2,0\nend_of_record\n",
            &Default::default(),
        )
        .unwrap();
        let report = Scorer::new(vec![])
            .with_prover(Prover::new(Some(cov), None))
            .score(&parse(diff).unwrap());
        let v: Value = serde_json::from_str(&render(&report)).unwrap();
        let p = &v["files"][0]["proof"];
        assert_eq!(p["status"], "partial");
        assert_eq!(p["untested_high_risk"], false);
        assert_eq!(p["coverage"]["covered"], 1);
        assert_eq!(p["coverage"]["uncovered"], 1);
        assert_eq!(p["coverage"]["missed_lines"], serde_json::json!([2]));
        assert_eq!(p["changed_tests"], serde_json::json!([]));
        assert_eq!(v["summary"]["proof"]["partial"], 1);
        assert_eq!(v["summary"]["proof"]["untested_high_risk"], 0);
    }

    #[test]
    fn equal_scores_are_ordered_by_path_whatever_the_input_order() {
        let file = |p: &str| format!("--- a/{p}\n+++ b/{p}\n@@ -1 +1 @@\n-a\n+b\n");
        let paths = ["b.txt", "package.json", "a.txt", "Cargo.toml"];
        let forward: String = paths.iter().map(|p| file(p)).collect();
        let reverse: String = paths.iter().rev().map(|p| file(p)).collect();
        let scorer = Scorer::new(vec![Box::new(HardPathDetector)]);
        let a = render(&scorer.score(&parse(&forward).unwrap()));
        let b = render(&scorer.score(&parse(&reverse).unwrap()));
        assert_eq!(a, b);
        let v: Value = serde_json::from_str(&a).unwrap();
        let order: Vec<&str> = v["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["path"].as_str().unwrap())
            .collect();
        assert_eq!(order, vec!["Cargo.toml", "package.json", "a.txt", "b.txt"]);
    }
}
