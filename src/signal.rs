//! Risk signals produced by detectors, and risk tiers.

use serde::Serialize;

/// Risk tier of a file or hunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub enum Tier {
    Low,
    Medium,
    High,
}

impl Tier {
    /// Minimum score for the Medium tier.
    pub const MEDIUM_THRESHOLD: u32 = 20;
    /// Minimum score for the High tier.
    pub const HIGH_THRESHOLD: u32 = 50;

    /// Bucket a score. A hard signal always gives High.
    pub fn bucket(score: u32, hard: bool) -> Self {
        if hard || score >= Self::HIGH_THRESHOLD {
            Tier::High
        } else if score >= Self::MEDIUM_THRESHOLD {
            Tier::Medium
        } else {
            Tier::Low
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Low => "Low",
            Tier::Medium => "Medium",
            Tier::High => "High",
        }
    }
}

/// Format dynamic text (paths, code, owners) as a Markdown code span.
/// The fence is longer than any backtick run in the text, so the text
/// cannot end the span or inject Markdown.
pub fn code(text: &str) -> String {
    let text = text.replace(['\n', '\r'], " ");
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    let pad = if text.starts_with('`') || text.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{fence}{pad}{text}{pad}{fence}")
}

/// One reason why a change is risky.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Signal {
    /// Name of the detector that produced the signal.
    pub detector: &'static str,
    pub weight: u32,
    /// A hard signal forces the High tier.
    pub hard: bool,
    pub reason: String,
    /// Index of the hunk in the file, or `None` for a file-level signal.
    #[serde(skip)]
    pub hunk: Option<usize>,
}

impl Signal {
    pub fn file(detector: &'static str, weight: u32, reason: impl Into<String>) -> Self {
        Self {
            detector,
            weight,
            hard: false,
            reason: reason.into(),
            hunk: None,
        }
    }

    pub fn in_hunk(mut self, hunk: usize) -> Self {
        self.hunk = Some(hunk);
        self
    }

    pub fn hard(mut self) -> Self {
        self.hard = true;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_by_threshold() {
        assert_eq!(Tier::bucket(0, false), Tier::Low);
        assert_eq!(Tier::bucket(19, false), Tier::Low);
        assert_eq!(Tier::bucket(20, false), Tier::Medium);
        assert_eq!(Tier::bucket(49, false), Tier::Medium);
        assert_eq!(Tier::bucket(50, false), Tier::High);
    }

    #[test]
    fn hard_signal_forces_high() {
        assert_eq!(Tier::bucket(0, true), Tier::High);
    }

    #[test]
    fn code_spans_are_safe() {
        assert_eq!(code("a.rs"), "`a.rs`");
        assert_eq!(code("a`b"), "``a`b``");
        assert_eq!(code("`x`"), "`` `x` ``");
        assert_eq!(code("a\nb"), "`a b`");
    }

    #[test]
    fn signal_builders() {
        let s = Signal::file("x", 5, "why").in_hunk(2).hard();
        assert_eq!(s.hunk, Some(2));
        assert!(s.hard);
    }
}
