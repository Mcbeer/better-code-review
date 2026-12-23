//! Pass 1: deterministic risk scoring of unified diffs.
//! Pass 2: test proof of changed production files.
//! Pass 3: opt-in LLM behavioral summary.

pub mod cosmetic;
pub mod cost;
pub mod decision;
pub mod detectors;
pub mod diff;
pub mod lang;
pub mod llm;
pub mod proof;
pub mod render;
pub mod score;
pub mod signal;
pub mod source;

use std::path::{Path, PathBuf};

use detectors::{
    AstDetector, ChurnDetector, CodeownersDetector, Detector, FanInDetector, HardPathDetector,
    WorkflowDetector,
};
use proof::Prover;
use score::Scorer;

/// Build the standard detector pipeline. Repo-based detectors (fan-in,
/// CODEOWNERS) run only when a repo path is given. Test proof always runs;
/// it uses coverage reports and repo tests when given. No criticality
/// classifier is set; see [`Scorer::with_classifier`].
pub fn default_scorer(repo: Option<&Path>, coverage: &[PathBuf]) -> std::io::Result<Scorer> {
    let mut detectors: Vec<Box<dyn Detector>> = vec![
        Box::new(HardPathDetector),
        Box::new(WorkflowDetector),
        Box::new(AstDetector),
        Box::new(ChurnDetector),
    ];
    if let Some(repo) = repo {
        detectors.push(Box::new(FanInDetector::scan(repo)?));
        if let Some(owners) = CodeownersDetector::load(repo) {
            detectors.push(Box::new(owners));
        }
    }
    Ok(Scorer::new(detectors).with_prover(Prover::load(coverage, repo)?))
}
