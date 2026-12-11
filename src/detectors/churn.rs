//! Size of change. Cosmetic hunks get zero weight.

use super::{Detector, is_lockfile};
use crate::cosmetic::is_cosmetic;
use crate::diff::FileDiff;
use crate::signal::Signal;

const NAME: &str = "churn";
/// Changed lines per weight point.
const LINES_PER_POINT: usize = 10;
const MAX_WEIGHT: u32 = 10;

/// Adds a small weight for large hunks and marks cosmetic hunks.
pub struct ChurnDetector;

impl Detector for ChurnDetector {
    fn detect(&self, file: &FileDiff) -> Vec<Signal> {
        if file.paths().any(is_lockfile) {
            return Vec::new();
        }
        file.hunks
            .iter()
            .enumerate()
            .filter_map(|(i, hunk)| {
                let signal = if is_cosmetic(hunk, file.path()) {
                    Signal::file(NAME, 0, "formatting/whitespace/comment-only change")
                } else {
                    let changed = hunk.changed_lines();
                    let weight = ((changed / LINES_PER_POINT) as u32).min(MAX_WEIGHT);
                    if weight == 0 {
                        return None;
                    }
                    Signal::file(NAME, weight, format!("large change: {changed} lines"))
                };
                Some(signal.in_hunk(i))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::parse;

    fn detect(path: &str, body: &str) -> Vec<Signal> {
        let diff = format!("--- a/{path}\n+++ b/{path}\n{body}");
        ChurnDetector.detect(&parse(&diff).unwrap()[0])
    }

    #[test]
    fn cosmetic_hunk_has_zero_weight() {
        let s = detect("a.rs", "@@ -1 +1 @@\n-fn a(){}\n+fn a() {}\n");
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].weight, 0);
        assert!(s[0].reason.contains("formatting"));
    }

    #[test]
    fn small_change_has_no_signal() {
        assert!(detect("a.rs", "@@ -1 +1 @@\n-let a = 1;\n+let a = 2;\n").is_empty());
    }

    #[test]
    fn large_change_is_weighted_and_capped() {
        let body: String = (0..300).map(|i| format!("+let x{i} = {i};\n")).collect();
        let s = detect("a.rs", &format!("@@ -0,0 +1,300 @@\n{body}"));
        assert_eq!(s[0].weight, MAX_WEIGHT);
        assert_eq!(s[0].hunk, Some(0));
    }

    #[test]
    fn skips_lockfiles() {
        let body: String = (0..300)
            .map(|i| format!("+pkg/mod{i} v1.0.0 h1:abc=\n"))
            .collect();
        assert!(detect("go.sum", &format!("@@ -0,0 +1,300 @@\n{body}")).is_empty());
        assert!(detect("package-lock.json", &format!("@@ -0,0 +1,300 @@\n{body}")).is_empty());
    }
}
