//! Risk detectors. Each detector looks at one changed file and returns signals.

mod ast;
mod churn;
mod codeowners;
mod fan_in;
mod paths;
mod workflow;

pub use ast::AstDetector;
pub use churn::ChurnDetector;
pub use codeowners::CodeownersDetector;
pub use fan_in::FanInDetector;
pub use paths::{HardPathDetector, is_lockfile, is_test_file};
pub use workflow::WorkflowDetector;

use crate::diff::FileDiff;
use crate::signal::Signal;

/// A source of risk signals for a changed file.
pub trait Detector {
    fn detect(&self, file: &FileDiff) -> Vec<Signal>;
}
