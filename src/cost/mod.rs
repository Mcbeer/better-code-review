//! Review cost: the mental effort to read and verify a change.
//!
//! Cost is separate from risk. Risk is the impact if a change is wrong.
//! Cost is the effort to review it. A one-line version bump in a CI
//! workflow is high risk but low cost.
//!
//! Four deterministic signals on non-cosmetic hunks:
//! - effective changed lines,
//! - structural complexity (decision points and nesting, or layout depth),
//! - new declarations (or new CI jobs and steps),
//! - hunk scatter.
//!
//! Lockfiles, binary files, header-only changes and cosmetic hunks cost 0.

mod layout;
mod syntax;

use std::collections::BTreeSet;

use serde::Serialize;

use crate::cosmetic::is_cosmetic;
use crate::detectors::is_lockfile;
use crate::diff::{FileDiff, Hunk, LineKind, Side};
use crate::lang::Lang;
use crate::signal::Tier;

/// Minimum cost score for the Medium cost tier.
pub const MEDIUM_THRESHOLD: u32 = 15;
/// Minimum cost score for the High cost tier.
pub const HIGH_THRESHOLD: u32 = 45;

const LINES_PER_POINT: u32 = 5;
const MAX_LINE_POINTS: u32 = 30;
const MAX_COMPLEXITY_POINTS: u32 = 40;
const DECLARATION_POINTS: u32 = 4;
const MAX_DECLARATION_POINTS: u32 = 24;
const SCATTER_POINTS: u32 = 2;
const MAX_SCATTER_POINTS: u32 = 10;

/// Review cost of one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Cost {
    pub score: u32,
    pub tier: Tier,
    /// Contributing signals with non-zero points.
    pub breakdown: Vec<CostPart>,
}

/// One signal's part of the cost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CostPart {
    pub signal: &'static str,
    pub points: u32,
    pub detail: String,
}

impl Cost {
    fn from_parts(breakdown: Vec<CostPart>) -> Self {
        let score = breakdown.iter().map(|p| p.points).sum();
        Self {
            score,
            tier: tier(score),
            breakdown,
        }
    }
}

/// Cost tier of a cost score.
pub fn tier(score: u32) -> Tier {
    if score >= HIGH_THRESHOLD {
        Tier::High
    } else if score >= MEDIUM_THRESHOLD {
        Tier::Medium
    } else {
        Tier::Low
    }
}

/// Estimate the review cost of a file.
pub fn estimate(file: &FileDiff) -> Cost {
    if file.paths().any(is_lockfile) {
        return Cost::from_parts(Vec::new());
    }
    let path = file.path();
    let hunks: Vec<&Hunk> = file
        .hunks
        .iter()
        .filter(|h| !is_cosmetic_for_cost(h, path))
        .collect();
    let structure = structure_for(path);
    let parts = [
        lines_part(&hunks),
        complexity_part(&hunks, structure.as_ref()),
        declarations_part(&hunks, structure.as_ref()),
        scatter_part(&hunks),
    ];
    Cost::from_parts(parts.into_iter().flatten().collect())
}

/// Cosmetic hunks cost nothing. In YAML, indentation is structure, so a
/// re-indented YAML line is not cosmetic. Risk keeps its own check.
fn is_cosmetic_for_cost(hunk: &Hunk, path: &str) -> bool {
    if layout::is_yaml(path) {
        layout::same_yaml(hunk)
    } else {
        is_cosmetic(hunk, path)
    }
}

/// Reads the structure of one side of a hunk.
trait Structure {
    /// Weighted complexity of the changed rows.
    fn complexity(&self, side: &Side) -> Complexity;
    /// All declarations on the side.
    fn declarations(&self, side: &Side) -> Vec<Declaration>;
    /// Name of one complexity item, for example `decision point`.
    fn complexity_unit(&self) -> &'static str;
    /// Name of one new declaration, for example `new declaration`.
    fn declaration_unit(&self) -> &'static str;
}

/// Complexity of changed rows.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Complexity {
    points: u32,
    items: u32,
    max_depth: u32,
}

/// A declared symbol. `key` identifies it across both sides.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Declaration {
    key: String,
    /// The declaration starts on a changed row.
    changed: bool,
}

fn structure_for(path: &str) -> Box<dyn Structure> {
    match Lang::from_path(path) {
        Some(lang) => Box::new(syntax::Syntax(lang)),
        None => Box::new(layout::Layout::for_path(path)),
    }
}

fn part(signal: &'static str, points: u32, detail: String) -> Option<CostPart> {
    (points > 0).then_some(CostPart {
        signal,
        points,
        detail,
    })
}

fn plural(n: u32, unit: &str) -> String {
    if n == 1 {
        format!("{n} {unit}")
    } else {
        format!("{n} {unit}s")
    }
}

/// Signal 1: added plus removed lines that are not blank. When a
/// non-cosmetic change has only blank lines (for example inside a YAML
/// script), the blank lines count.
fn lines_part(hunks: &[&Hunk]) -> Option<CostPart> {
    let changed = || {
        hunks
            .iter()
            .flat_map(|h| &h.lines)
            .filter(|l| l.kind != LineKind::Context)
    };
    let non_blank = changed().filter(|l| !l.text.trim().is_empty()).count();
    let lines = if non_blank > 0 {
        non_blank
    } else {
        changed().count()
    };
    let lines = u32::try_from(lines).unwrap_or(u32::MAX);
    let points = lines.div_ceil(LINES_PER_POINT).min(MAX_LINE_POINTS);
    part("lines", points, plural(lines, "changed line"))
}

/// Signal 2: complexity of each hunk, taking the more complex side.
fn complexity_part(hunks: &[&Hunk], structure: &dyn Structure) -> Option<CostPart> {
    let total = hunks
        .iter()
        .map(|h| {
            let old = structure.complexity(&h.old_side());
            let new = structure.complexity(&h.new_side());
            if old.points > new.points { old } else { new }
        })
        .fold(Complexity::default(), |acc, c| Complexity {
            points: acc.points + c.points,
            items: acc.items + c.items,
            max_depth: acc.max_depth.max(c.max_depth),
        });
    let detail = format!(
        "{}, max nesting {}",
        plural(total.items, structure.complexity_unit()),
        total.max_depth
    );
    part(
        "complexity",
        total.points.min(MAX_COMPLEXITY_POINTS),
        detail,
    )
}

/// Signal 3: declarations that start on an added row and do not exist on the old side.
fn declarations_part(hunks: &[&Hunk], structure: &dyn Structure) -> Option<CostPart> {
    let old: BTreeSet<String> = hunks
        .iter()
        .flat_map(|h| structure.declarations(&h.old_side()))
        .map(|d| d.key)
        .collect();
    let new: BTreeSet<String> = hunks
        .iter()
        .flat_map(|h| structure.declarations(&h.new_side()))
        .filter(|d| d.changed && !old.contains(&d.key))
        .map(|d| d.key)
        .collect();
    let count = u32::try_from(new.len()).unwrap_or(u32::MAX);
    let points = count
        .saturating_mul(DECLARATION_POINTS)
        .min(MAX_DECLARATION_POINTS);
    let detail = plural(count, structure.declaration_unit());
    part("declarations", points, detail)
}

/// Signal 4: extra cost for each additional disjoint hunk.
fn scatter_part(hunks: &[&Hunk]) -> Option<CostPart> {
    let count = u32::try_from(hunks.len()).unwrap_or(u32::MAX);
    let points = count
        .saturating_sub(1)
        .saturating_mul(SCATTER_POINTS)
        .min(MAX_SCATTER_POINTS);
    part("scatter", points, format!("{count} separate hunks"))
}

#[cfg(test)]
mod tests;
