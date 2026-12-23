//! Aggregation of detector signals into scores and tiers.

use serde::Serialize;

use crate::cost::{self, Cost};
use crate::detectors::Detector;
use crate::diff::{FileDiff, FileStatus, Hunk};
use crate::llm::LlmSummary;
use crate::proof::{DiffProver, Proof, ProofSummary, Prover};
use crate::signal::{Signal, Tier};

/// Scored result for a whole diff.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub summary: Summary,
    pub files: Vec<FileReport>,
    /// Opt-in LLM summary (Pass 3). Absent from JSON when not requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub llm_summary: Option<LlmSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Summary {
    pub files: usize,
    pub high: usize,
    pub medium: usize,
    pub low: usize,
    pub total_score: u32,
    /// Review cost totals. Separate from the risk counts above.
    pub cost: CostSummary,
    /// Test proof counts. Separate from risk and cost.
    pub proof: ProofSummary,
}

/// Review cost counts by cost tier, and the total cost score.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CostSummary {
    pub high: usize,
    pub medium: usize,
    pub low: usize,
    pub total_score: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileReport {
    pub path: String,
    pub old_path: Option<String>,
    pub status: FileStatus,
    pub binary: bool,
    /// Sum of all file and hunk signal weights.
    pub score: u32,
    pub tier: Tier,
    /// File-level reasons. Hunk reasons are in `hunks`.
    pub reasons: Vec<Signal>,
    pub hunks: Vec<HunkReport>,
    /// Review cost. Separate from risk `score` and `tier`.
    pub cost: Cost,
    /// Test proof. Separate from risk and cost.
    pub proof: Proof,
}

impl FileReport {
    /// File-level reasons first, then hunk reasons, without duplicates.
    pub fn all_reasons(&self) -> Vec<&Signal> {
        let mut out: Vec<&Signal> = Vec::new();
        let hunk_reasons = self.hunks.iter().flat_map(|h| &h.reasons);
        for s in self.reasons.iter().chain(hunk_reasons) {
            if !out.iter().any(|o| o.reason == s.reason) {
                out.push(s);
            }
        }
        out
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct HunkReport {
    pub index: usize,
    pub header: String,
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    pub score: u32,
    pub tier: Tier,
    pub reasons: Vec<Signal>,
    pub patch: String,
}

impl HunkReport {
    /// Inclusive new-side line range. A deletion-only hunk refers to its
    /// position line.
    pub fn new_range(&self) -> (u32, u32) {
        let start = self.new_start.max(1);
        (
            start,
            start.saturating_add(self.new_lines.saturating_sub(1)),
        )
    }
}

/// Largest weight that a [`CriticalityClassifier`] can add to one file.
/// Alone it gives at most Medium; with other signals it can reach High.
pub const MAX_CLASSIFIER_WEIGHT: u32 = 25;

/// Detector name of classifier signals.
pub const CLASSIFIER_NAME: &str = "classifier";

/// Advisory criticality of one file from a [`CriticalityClassifier`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Criticality {
    /// Extra risk weight. The scorer caps it at [`MAX_CLASSIFIER_WEIGHT`].
    pub weight: u32,
    pub reason: String,
}

/// External criticality judgement, for example from a fast model. The
/// scorer adds the result as one soft file-level signal: it is bounded by
/// [`MAX_CLASSIFIER_WEIGHT`], never hard, and cannot remove detector signals.
pub trait CriticalityClassifier {
    /// Classify `file`. `signals` are the deterministic detector signals.
    /// `None` means no opinion.
    fn classify(&self, file: &FileDiff, signals: &[Signal]) -> Option<Criticality>;
}

/// Runs all detectors on every file and builds a [`Report`].
pub struct Scorer {
    detectors: Vec<Box<dyn Detector>>,
    prover: Prover,
    classifier: Option<Box<dyn CriticalityClassifier>>,
}

impl Scorer {
    pub fn new(detectors: Vec<Box<dyn Detector>>) -> Self {
        Self {
            detectors,
            prover: Prover::default(),
            classifier: None,
        }
    }

    /// Add advisory signals from `classifier`. The default is no classifier.
    pub fn with_classifier(mut self, classifier: Box<dyn CriticalityClassifier>) -> Self {
        self.classifier = Some(classifier);
        self
    }

    /// Use `prover` for test proof instead of the zero-config default.
    pub fn with_prover(mut self, prover: Prover) -> Self {
        self.prover = prover;
        self
    }

    pub fn score(&self, files: &[FileDiff]) -> Report {
        let prover = self.prover.for_diff(files);
        let mut reports: Vec<FileReport> =
            files.iter().map(|f| self.score_file(f, &prover)).collect();
        reports.sort_by(|a, b| {
            b.tier
                .cmp(&a.tier)
                .then(b.score.cmp(&a.score))
                .then(b.cost.score.cmp(&a.cost.score))
                .then(a.path.cmp(&b.path))
        });
        let count = |tier| reports.iter().filter(|r| r.tier == tier).count();
        let cost_count = |tier| reports.iter().filter(|r| r.cost.tier == tier).count();
        let summary = Summary {
            files: reports.len(),
            high: count(Tier::High),
            medium: count(Tier::Medium),
            low: count(Tier::Low),
            total_score: reports.iter().map(|r| r.score).sum(),
            cost: CostSummary {
                high: cost_count(Tier::High),
                medium: cost_count(Tier::Medium),
                low: cost_count(Tier::Low),
                total_score: reports.iter().map(|r| r.cost.score).sum(),
            },
            proof: ProofSummary::count(reports.iter().map(|r| &r.proof)),
        };
        Report {
            summary,
            files: reports,
            llm_summary: None,
        }
    }

    fn score_file(&self, file: &FileDiff, prover: &DiffProver<'_>) -> FileReport {
        let mut signals: Vec<Signal> = self.detectors.iter().flat_map(|d| d.detect(file)).collect();
        let advice = self
            .classifier
            .as_ref()
            .and_then(|c| c.classify(file, &signals));
        if let Some(c) = advice {
            let weight = c.weight.min(MAX_CLASSIFIER_WEIGHT);
            signals.push(Signal::file(CLASSIFIER_NAME, weight, c.reason));
        }
        let hunks = file
            .hunks
            .iter()
            .enumerate()
            .map(|(i, h)| hunk_report(i, h, signals.iter().filter(|s| s.hunk == Some(i))))
            .collect();
        let (score, tier) = aggregate(&signals);
        FileReport {
            path: file.path().to_string(),
            old_path: file.old_path.clone().filter(|o| o != file.path()),
            status: file.status,
            binary: file.binary,
            score,
            tier,
            reasons: signals.into_iter().filter(|s| s.hunk.is_none()).collect(),
            hunks,
            cost: cost::estimate(file),
            proof: prover.prove(file, tier),
        }
    }
}

fn hunk_report<'a>(
    index: usize,
    hunk: &Hunk,
    signals: impl Iterator<Item = &'a Signal>,
) -> HunkReport {
    let reasons: Vec<Signal> = signals.cloned().collect();
    let (score, tier) = aggregate(&reasons);
    HunkReport {
        index,
        header: hunk.header.clone(),
        old_start: hunk.old_start,
        old_lines: hunk.old_lines,
        new_start: hunk.new_start,
        new_lines: hunk.new_lines,
        score,
        tier,
        reasons,
        patch: hunk.to_patch(),
    }
}

/// Total weight and tier of a set of signals.
pub fn aggregate(signals: &[Signal]) -> (u32, Tier) {
    let score = signals.iter().map(|s| s.weight).sum();
    let hard = signals.iter().any(|s| s.hard);
    (score, Tier::bucket(score, hard))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::parse;

    /// Test detector: gives fixed signals for files whose path contains a key.
    struct Fixed(&'static str, Signal);

    impl Detector for Fixed {
        fn detect(&self, file: &FileDiff) -> Vec<Signal> {
            if file.path().contains(self.0) {
                vec![self.1.clone()]
            } else {
                Vec::new()
            }
        }
    }

    const DIFF: &str = "\
--- a/a.txt
+++ b/a.txt
@@ -1 +1 @@
-a
+b
--- a/hard.txt
+++ b/hard.txt
@@ -1 +1 @@
-a
+b
--- a/mid.txt
+++ b/mid.txt
@@ -1 +1 @@
-a
+b
@@ -5 +5 @@
-c
+d
";

    fn report() -> Report {
        let scorer = Scorer::new(vec![
            Box::new(Fixed("hard", Signal::file("t", 1, "hard rule").hard())),
            Box::new(Fixed("mid", Signal::file("t", 15, "file level"))),
            Box::new(Fixed("mid", Signal::file("t", 10, "in hunk").in_hunk(1))),
        ]);
        scorer.score(&parse(DIFF).unwrap())
    }

    #[test]
    fn aggregates_and_sorts() {
        let r = report();
        let order: Vec<_> = r
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.score, f.tier))
            .collect();
        assert_eq!(
            order,
            vec![
                ("hard.txt", 1, Tier::High),
                ("mid.txt", 25, Tier::Medium),
                ("a.txt", 0, Tier::Low),
            ]
        );
        assert_eq!(
            r.summary,
            Summary {
                files: 3,
                high: 1,
                medium: 1,
                low: 1,
                total_score: 26,
                cost: CostSummary {
                    high: 0,
                    medium: 0,
                    low: 3,
                    total_score: 5,
                },
                proof: ProofSummary {
                    not_applicable: 3,
                    ..ProofSummary::default()
                },
            }
        );
    }

    #[test]
    fn hunk_scores_use_only_hunk_signals() {
        let r = report();
        let mid = &r.files[1];
        assert_eq!(mid.reasons.len(), 1);
        assert_eq!(mid.hunks[0].score, 0);
        assert_eq!(mid.hunks[1].score, 10);
        assert_eq!(mid.hunks[1].reasons[0].reason, "in hunk");
        assert_eq!(mid.all_reasons().len(), 2);
    }

    #[test]
    fn equal_risk_is_ordered_by_cost() {
        let diff = "--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-a\n+b\n--- a/b.txt\n+++ b/b.txt\n@@ -1 +1 @@\n-a\n+b\n@@ -9 +9 @@\n-c\n+d\n";
        let r = Scorer::new(vec![]).score(&parse(diff).unwrap());
        let order: Vec<_> = r.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(order, vec!["b.txt", "a.txt"]);
        assert!(r.files[0].cost.score > r.files[1].cost.score);
    }

    /// Test double: gives a fixed opinion on files whose path contains a key,
    /// and reports the detector signal count it saw.
    struct Classifier(&'static str, u32);

    impl CriticalityClassifier for Classifier {
        fn classify(&self, file: &FileDiff, signals: &[Signal]) -> Option<Criticality> {
            file.path().contains(self.0).then(|| Criticality {
                weight: self.1,
                reason: format!("critical ({} signals)", signals.len()),
            })
        }
    }

    #[test]
    fn classifier_adds_bounded_soft_signal() {
        let scorer = Scorer::new(vec![Box::new(Fixed("mid", Signal::file("t", 15, "x")))])
            .with_classifier(Box::new(Classifier("txt", 1000)));
        let r = scorer.score(&parse(DIFF).unwrap());
        let file = |p: &str| r.files.iter().find(|f| f.path == p).unwrap();
        // Alone, the classifier gives at most Medium.
        let a = file("a.txt");
        assert_eq!((a.score, a.tier), (MAX_CLASSIFIER_WEIGHT, Tier::Medium));
        let reason = &a.reasons[0];
        assert_eq!(reason.detector, CLASSIFIER_NAME);
        assert_eq!(reason.reason, "critical (0 signals)");
        assert!(!reason.hard && reason.hunk.is_none());
        // With detector signals, it adds to the score and sees them.
        let mid = file("mid.txt");
        assert_eq!(
            (mid.score, mid.tier),
            (15 + MAX_CLASSIFIER_WEIGHT, Tier::Medium)
        );
        assert_eq!(mid.reasons[1].reason, "critical (1 signals)");
    }

    #[test]
    fn classifier_without_opinion_changes_nothing() {
        let scorer = Scorer::new(vec![]).with_classifier(Box::new(Classifier("none", 10)));
        let r = scorer.score(&parse(DIFF).unwrap());
        assert!(r.files.iter().all(|f| f.score == 0 && f.reasons.is_empty()));
    }

    #[test]
    fn aggregate_empty_is_low() {
        assert_eq!(aggregate(&[]), (0, Tier::Low));
    }
}
