//! Pass 2: test proof. For each changed production file, the evidence that
//! the change is tested: changed-line coverage from CI reports, and tests
//! that match the file in the diff or in the repo.

pub mod coverage;
mod imports;
pub mod matcher;
mod rust_tests;

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use serde::Serialize;

use crate::cosmetic::is_cosmetic;
use crate::detectors::{is_lockfile, is_test_file};
use crate::diff::FileDiff;
use crate::lang::Lang;
use crate::signal::Tier;
use coverage::{CoverageMap, LineCoverage, LineHits, changed_line_coverage};
use matcher::{DiffTests, RepoTests, TestRef};

/// Changed-line coverage at or above this percentage is verified (exact ratio).
pub const VERIFIED_PERCENT: u64 = 80;

/// Source extensions without Tree-sitter support that still need test proof.
const OTHER_SOURCE_EXTS: [&str; 12] = [
    "java", "kt", "rb", "cs", "php", "c", "h", "cpp", "hpp", "swift", "scala", "m",
];

/// How well the change to a production file is proven by tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProofStatus {
    /// All changed executable lines are covered, or at least [`VERIFIED_PERCENT`].
    Verified,
    /// Some changed executable lines are covered, some are not.
    Partial,
    /// No coverage data, but matching tests changed in this diff.
    ChangedTestsOnly,
    /// No coverage data and no changed tests, but matching tests exist in the repo.
    ExistingTestsOnly,
    /// No coverage hits and no matching tests.
    Untested,
    /// Not production code: tests, lockfiles, docs, binary, mode-only or cosmetic-only.
    NotApplicable,
}

/// Test proof of one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Proof {
    pub status: ProofStatus,
    /// High risk and no test evidence (or 0 covered changed lines).
    pub untested_high_risk: bool,
    /// Changed-line coverage, if a coverage report has the file.
    pub coverage: Option<LineCoverage>,
    /// Matching tests changed in this diff.
    pub changed_tests: Vec<TestRef>,
    /// Matching test files in the repo that this diff does not change.
    pub existing_tests: Vec<String>,
}

impl Proof {
    fn not_applicable() -> Self {
        Self {
            status: ProofStatus::NotApplicable,
            untested_high_risk: false,
            coverage: None,
            changed_tests: Vec::new(),
            existing_tests: Vec::new(),
        }
    }
}

/// Test proof counts by status.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ProofSummary {
    pub verified: usize,
    pub partial: usize,
    pub changed_tests_only: usize,
    pub existing_tests_only: usize,
    pub untested: usize,
    pub not_applicable: usize,
    pub untested_high_risk: usize,
}

impl ProofSummary {
    pub fn count<'a>(proofs: impl IntoIterator<Item = &'a Proof>) -> Self {
        let mut s = Self::default();
        for p in proofs {
            *match p.status {
                ProofStatus::Verified => &mut s.verified,
                ProofStatus::Partial => &mut s.partial,
                ProofStatus::ChangedTestsOnly => &mut s.changed_tests_only,
                ProofStatus::ExistingTestsOnly => &mut s.existing_tests_only,
                ProofStatus::Untested => &mut s.untested,
                ProofStatus::NotApplicable => &mut s.not_applicable,
            } += 1;
            s.untested_high_risk += usize::from(p.untested_high_risk);
        }
        s
    }
}

/// Builds the test proof of changed files.
#[derive(Default)]
pub struct Prover {
    coverage: Option<CoverageMap>,
    repo_tests: Option<RepoTests>,
}

impl Prover {
    pub fn new(coverage: Option<CoverageMap>, repo_tests: Option<RepoTests>) -> Self {
        Self {
            coverage,
            repo_tests,
        }
    }

    /// Load coverage reports (if any) and scan the repo for tests (if given).
    pub fn load(coverage_reports: &[impl AsRef<Path>], repo: Option<&Path>) -> io::Result<Self> {
        let coverage = if coverage_reports.is_empty() {
            None
        } else {
            Some(CoverageMap::load(coverage_reports, repo)?)
        };
        let repo_tests = repo.map(RepoTests::scan).transpose()?;
        Ok(Self::new(coverage, repo_tests))
    }

    /// Prepare proof for one diff: resolve coverage paths against all
    /// diff paths and read changed test imports, once.
    pub fn for_diff<'a>(&'a self, files: &'a [FileDiff]) -> DiffProver<'a> {
        let coverage = self.coverage.as_ref().map(|c| {
            let paths: Vec<&str> = files.iter().map(FileDiff::path).collect();
            c.resolve(&paths)
        });
        DiffProver {
            repo_tests: self.repo_tests.as_ref(),
            tests: DiffTests::new(files),
            coverage,
        }
    }
}

/// Test proof for the files of one diff.
pub struct DiffProver<'a> {
    repo_tests: Option<&'a RepoTests>,
    /// Changed test files of the diff.
    tests: DiffTests<'a>,
    /// Line hits per diff path, when coverage reports were given.
    coverage: Option<BTreeMap<String, LineHits>>,
}

impl DiffProver<'_> {
    /// Test proof of `file`; `tier` is the file's risk tier.
    pub fn prove(&self, file: &FileDiff, tier: Tier) -> Proof {
        if !is_production_change(file) {
            return Proof::not_applicable();
        }
        let coverage = self
            .coverage
            .as_ref()
            .and_then(|c| c.get(file.path()))
            .map(|hits| changed_line_coverage(file, hits));
        let changed_tests = self.tests.matching(file, self.repo_tests);
        let existing_tests: Vec<String> = self
            .repo_tests
            .map(|r| r.existing_for(file))
            .unwrap_or_default()
            .into_iter()
            .filter(|p| !changed_tests.iter().any(|t| &t.path == p))
            .collect();
        let measured = coverage.as_ref().filter(|c| c.executable() > 0);
        let status = match measured {
            Some(c) if c.uncovered == 0 || c.reaches(VERIFIED_PERCENT) => ProofStatus::Verified,
            Some(c) if c.covered > 0 => ProofStatus::Partial,
            _ if !changed_tests.is_empty() => ProofStatus::ChangedTestsOnly,
            _ if !existing_tests.is_empty() => ProofStatus::ExistingTestsOnly,
            _ => ProofStatus::Untested,
        };
        let zero_covered = measured.is_some_and(|c| c.covered == 0);
        Proof {
            status,
            untested_high_risk: tier == Tier::High
                && (status == ProofStatus::Untested || zero_covered),
            coverage,
            changed_tests,
            existing_tests,
        }
    }
}

/// True for a non-cosmetic change to production source code.
fn is_production_change(file: &FileDiff) -> bool {
    let path = file.path();
    file.new_path.is_some()
        && !file.binary
        && is_source(path)
        && !is_test_file(path)
        && !file.paths().any(is_lockfile)
        && file
            .hunks
            .iter()
            .any(|h| h.changed_lines() > 0 && !is_cosmetic(h, path))
}

fn is_source(path: &str) -> bool {
    Lang::from_path(path).is_some()
        || path
            .rsplit_once('.')
            .is_some_and(|(_, ext)| OTHER_SOURCE_EXTS.contains(&ext))
}

#[cfg(test)]
mod tests;
