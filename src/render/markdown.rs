//! Markdown renderer for PR descriptions.
//!
//! - Verdict: one deterministic triage line under the title.
//! - AI summary (opt-in): each behavioral change with its diff hunks in a
//!   collapsed `<details>` block.
//! - High: reasons and hunk findings, then the diff hunks in one collapsed
//!   `<details>` block; hunks already in the AI summary are not repeated.
//! - Medium: one summary line with a link and reasons.
//! - Low: collapsed in a `<details>` block.

use std::collections::HashSet;
use std::fmt::Write;

use crate::diff::FileStatus;
use crate::llm::LlmChange;
use crate::llm::summary::parse_line_ref;
use crate::proof::{Proof, ProofStatus};
use crate::score::{FileReport, HunkReport, Report};
use crate::signal::{Tier, code};

/// Maximum diff lines shown for one High-risk file or one AI change.
const MAX_PATCH_LINES: usize = 200;
/// Maximum missed line numbers or existing test files listed in a proof line.
const MAX_LISTED: usize = 10;

/// Hunks already shown, as `(file path, hunk index)`.
type Shown<'a> = HashSet<(&'a str, usize)>;

/// Render the report. `link_base` (for example a blob URL at the head commit)
/// makes file names into links.
pub fn render(report: &Report, link_base: Option<&str>) -> String {
    let s = &report.summary;
    let mut out = String::from("## Change risk report\n\n");
    if report.files.is_empty() {
        out.push_str("No changes found.\n");
        return out;
    }
    let _ = writeln!(out, "**Verdict:** {}\n", verdict(report));
    let c = &s.cost;
    let _ = writeln!(
        out,
        "**{} files** · Risk: High {} · Medium {} · Low {} (total {}) · Cost: High {} · Medium {} · Low {} (total {})\n",
        s.files, s.high, s.medium, s.low, s.total_score, c.high, c.medium, c.low, c.total_score
    );
    proof_summary(&mut out, report);
    let shown = ai_summary(&mut out, report, link_base);
    let in_tier = |t| report.files.iter().filter(move |f| f.tier == t);

    if s.high > 0 {
        out.push_str("### High risk\n\n");
        for f in in_tier(Tier::High) {
            high_file(&mut out, f, link_base, &shown);
        }
    }
    if s.medium > 0 {
        out.push_str("### Medium risk\n\n");
        for f in in_tier(Tier::Medium) {
            let _ = writeln!(out, "- {}", summary_line(f, link_base));
            if let Some(proof) = proof_line(&f.proof) {
                let _ = writeln!(out, "  - {proof}");
            }
        }
        out.push('\n');
    }
    if s.low > 0 {
        let _ = writeln!(
            out,
            "<details>\n<summary>Low risk ({} files)</summary>\n",
            s.low
        );
        for f in in_tier(Tier::Low) {
            let _ = writeln!(out, "- {}", summary_line(f, link_base));
        }
        out.push_str("\n</details>\n");
    }
    out
}

fn high_file(out: &mut String, f: &FileReport, link_base: Option<&str>, shown_in_ai: &Shown<'_>) {
    let _ = writeln!(
        out,
        "#### {} — {}{}\n",
        link(f, focus_hunk(f), link_base),
        axes(f),
        rename_note(f)
    );
    for r in f.all_reasons() {
        let marker = if r.hard { " **(hard rule)**" } else { "" };
        let _ = writeln!(out, "- {}{marker}", r.reason);
    }
    if !f.cost.breakdown.is_empty() {
        let parts: Vec<String> = f
            .cost
            .breakdown
            .iter()
            .map(|p| format!("{} (+{})", p.detail, p.points))
            .collect();
        let _ = writeln!(out, "- Review cost: {}", parts.join("; "));
    }
    if let Some(proof) = proof_line(&f.proof) {
        let _ = writeln!(out, "- {proof}");
    }
    out.push('\n');
    if f.binary {
        out.push_str("_Binary file._\n\n");
        return;
    }
    let mut budget = MAX_PATCH_LINES;
    let mut hidden = 0;
    let mut shown_lines = 0;
    let mut patches = String::new();
    for h in ranked_hunks(f) {
        let in_ai = shown_in_ai.contains(&(f.path.as_str(), h.index));
        let lines = h.patch.lines().count();
        // A preview needs the `@@` header and at least one change line.
        if !in_ai && lines > budget && budget < 2 {
            hidden += 1;
            continue;
        }
        if !h.reasons.is_empty() {
            let reasons: Vec<&str> = h.reasons.iter().map(|r| r.reason.as_str()).collect();
            let _ = writeln!(out, "Hunk {}: {}\n", code(&h.header), reasons.join("; "));
        }
        if in_ai {
            let _ = writeln!(
                out,
                "_Diff of hunk {} is shown in the AI summary above._\n",
                code(&h.header)
            );
            continue;
        }
        let take = lines.min(budget);
        budget -= take;
        shown_lines += take;
        if take == lines {
            let fence = fence_for(&h.patch);
            let _ = writeln!(patches, "{fence}diff\n{}\n{fence}\n", h.patch);
        } else {
            let preview: Vec<&str> = h.patch.lines().take(take).collect();
            let preview = preview.join("\n");
            let fence = fence_for(&preview);
            let _ = writeln!(
                patches,
                "{fence}diff\n{preview}\n{fence}\n\n_... (truncated, {} more lines)_\n",
                lines - take
            );
        }
    }
    if !patches.is_empty() {
        let _ = writeln!(
            out,
            "<details>\n<summary>Show diff ({shown_lines} lines)</summary>\n\n{patches}</details>\n"
        );
    }
    if hidden > 0 {
        let _ = writeln!(out, "_{hidden} more hunk(s) not shown._\n");
    }
}

/// Test proof counts, and the Untested High Risk files when there are any.
fn proof_summary(out: &mut String, report: &Report) {
    let p = &report.summary.proof;
    let _ = writeln!(
        out,
        "**Test proof:** Verified {} · Partial {} · Changed tests only {} · Existing tests only {} · Untested {} · Not applicable {}\n",
        p.verified,
        p.partial,
        p.changed_tests_only,
        p.existing_tests_only,
        p.untested,
        p.not_applicable
    );
    if p.untested_high_risk > 0 {
        let files: Vec<String> = report
            .files
            .iter()
            .filter(|f| f.proof.untested_high_risk)
            .map(|f| code(&f.path))
            .collect();
        let _ = writeln!(
            out,
            "**⚠️ Untested High Risk: {}** — {}\n",
            p.untested_high_risk,
            files.join(", ")
        );
    }
}

/// Deterministic triage verdict: High risk, untested High risk or LLM
/// concerns need review; Medium risk needs a quick skim; else safe to skim.
fn verdict(report: &Report) -> &'static str {
    let s = &report.summary;
    let concerns = report
        .llm_summary
        .as_ref()
        .is_some_and(|ai| !ai.review_focus.is_empty());
    if s.high > 0 || s.proof.untested_high_risk > 0 || concerns {
        "Needs review"
    } else if s.medium > 0 {
        "Quick skim"
    } else {
        "Safe to skim"
    }
}

/// The opt-in LLM summary, with the diff hunks of each change embedded.
/// Returns the hunks it showed. All LLM text is untrusted: prose goes through
/// [`sanitize`], and paths, line refs, provider and model are code spans.
fn ai_summary<'a>(out: &mut String, report: &'a Report, link_base: Option<&str>) -> Shown<'a> {
    let mut shown = Shown::new();
    let Some(ai) = &report.llm_summary else {
        return shown;
    };
    let _ = writeln!(
        out,
        "### AI summary\n\n_Written by an LLM ({} · {}) from this report. Verify before you rely on it._\n",
        code(&ai.provider),
        code(&ai.model)
    );
    let _ = writeln!(out, "**Overview:** {}\n", sanitize(&ai.overview));
    out.push_str("**What changed:**\n\n");
    for c in &ai.changes {
        let _ = writeln!(
            out,
            "- **{}:** {}{}",
            sanitize(&c.area),
            sanitize(&c.summary),
            change_refs(report, c, link_base)
        );
        let hunks = change_hunks(report, c, &shown);
        embed_hunks(out, &hunks);
        shown.extend(hunks.iter().map(|(f, h)| (f.path.as_str(), h.index)));
    }
    if !out.ends_with("\n\n") {
        out.push('\n');
    }
    if !ai.review_focus.is_empty() {
        out.push_str("**Needs attention:**\n\n");
        for f in &ai.review_focus {
            let _ = writeln!(out, "- {}", sanitize(f));
        }
        out.push('\n');
    } else if report.summary.proof.untested_high_risk == 0 {
        out.push_str("**Needs attention:** No concerns found.\n\n");
    }
    shown
}

/// ` — ` and the change's file and line references, linked when
/// `link_base` is set and the file still exists at head. Empty when there
/// are none.
fn change_refs(report: &Report, c: &LlmChange, link_base: Option<&str>) -> String {
    let base = |path: &str| {
        let deleted = report
            .files
            .iter()
            .any(|f| f.path == path && f.status == FileStatus::Deleted);
        link_base.filter(|_| !deleted)
    };
    let files = c.files.iter().map(|f| ref_link(f, f, None, base(f)));
    let lines = c.lines.iter().map(|l| match parse_line_ref(l) {
        Some((path, start, end)) => ref_link(l, path, Some((start, end)), base(path)),
        None => code(l),
    });
    let refs: Vec<String> = files.chain(lines).collect();
    if refs.is_empty() {
        String::new()
    } else {
        format!(" — {}", refs.join(", "))
    }
}

fn ref_link(text: &str, path: &str, lines: Option<(u32, u32)>, link_base: Option<&str>) -> String {
    let name = code(text);
    let Some(base) = link_base else {
        return name;
    };
    let anchor = match lines {
        Some((s, e)) if s < e => format!("#L{s}-L{e}"),
        Some((s, _)) => format!("#L{s}"),
        None => String::new(),
    };
    format!(
        "[{name}]({}/{}{anchor})",
        base.trim_end_matches('/'),
        encode_path(path)
    )
}

/// Hunks of a change that are not shown yet, in report order: hunks that
/// overlap the change's line references, or all hunks of a file that the
/// change names without line references. At most [`MAX_PATCH_LINES`] lines.
fn change_hunks<'a>(
    report: &'a Report,
    c: &LlmChange,
    shown: &Shown<'_>,
) -> Vec<(&'a FileReport, &'a HunkReport)> {
    let line_refs: Vec<(&str, u32, u32)> =
        c.lines.iter().filter_map(|l| parse_line_ref(l)).collect();
    let mut out = Vec::new();
    let mut budget = MAX_PATCH_LINES;
    for f in report.files.iter().filter(|f| !f.binary) {
        let refs: Vec<(u32, u32)> = line_refs
            .iter()
            .filter(|(p, ..)| *p == f.path)
            .map(|(_, s, e)| (*s, *e))
            .collect();
        if refs.is_empty() && !c.files.contains(&f.path) {
            continue;
        }
        for h in &f.hunks {
            let (s, e) = h.new_range();
            let hit = refs.is_empty() || refs.iter().any(|(a, b)| *a <= e && s <= *b);
            let lines = h.patch.lines().count();
            if !hit || shown.contains(&(f.path.as_str(), h.index)) || lines > budget {
                continue;
            }
            budget -= lines;
            out.push((f, h));
        }
    }
    out
}

/// Diff fences for the hunks, in a collapsed `<details>` block.
/// A file label precedes each hunk when the hunks span more than one file.
/// Every line is indented 2 spaces so it stays inside the change's list item.
fn embed_hunks(out: &mut String, hunks: &[(&FileReport, &HunkReport)]) {
    let Some((first, _)) = hunks.first() else {
        return;
    };
    let multi_file = hunks.iter().any(|(f, _)| f.path != first.path);
    let mut body = String::new();
    for (f, h) in hunks {
        if multi_file {
            let _ = writeln!(body, "{}\n", code(&f.path));
        }
        let fence = fence_for(&h.patch);
        let _ = writeln!(body, "{fence}diff\n{}\n{fence}\n", h.patch);
    }
    let lines: usize = hunks.iter().map(|(_, h)| h.patch.lines().count()).sum();
    let body =
        format!("<details>\n<summary>Show diff ({lines} lines)</summary>\n\n{body}</details>\n\n");
    out.push('\n');
    for line in body.split_inclusive('\n') {
        if line != "\n" {
            out.push_str("  ");
        }
        out.push_str(line);
    }
}

/// Untrusted prose as one line of inert Markdown: HTML is escaped, Markdown
/// punctuation is backslash-escaped, and URL-like words become code spans so
/// they cannot be links.
fn sanitize(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .map(|w| {
            let lower = w.to_ascii_lowercase();
            if w.contains("://") || lower.starts_with("www.") || lower.starts_with("mailto:") {
                return code(w);
            }
            let mut out = String::with_capacity(w.len());
            for c in w.chars() {
                match c {
                    '&' => out.push_str("&amp;"),
                    '<' => out.push_str("&lt;"),
                    '>' => out.push_str("&gt;"),
                    '\\' | '`' | '*' | '_' | '[' | ']' | '(' | ')' | '!' | '|' | '~' | '#' => {
                        out.push('\\');
                        out.push(c);
                    }
                    c => out.push(c),
                }
            }
            out
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// One line of test evidence, for example
/// `Test proof: Partial — 12/14 changed lines covered (86%); missed L5, L9`.
/// `None` when test proof does not apply.
fn proof_line(p: &Proof) -> Option<String> {
    let label = match p.status {
        ProofStatus::Verified => "Verified",
        ProofStatus::Partial => "Partial",
        ProofStatus::ChangedTestsOnly => "Changed tests only",
        ProofStatus::ExistingTestsOnly => "Existing tests only",
        ProofStatus::Untested => "UNTESTED",
        ProofStatus::NotApplicable => return None,
    };
    let mut details = Vec::new();
    if let Some(c) = &p.coverage {
        match c.percent() {
            Some(pct) => {
                let mut d = format!(
                    "{}/{} changed lines covered ({pct}%)",
                    c.covered,
                    c.executable()
                );
                if !c.missed_lines.is_empty() {
                    let lines: Vec<String> =
                        c.missed_lines.iter().map(|l| format!("L{l}")).collect();
                    let _ = write!(d, "; missed {}", listed(lines));
                }
                details.push(d);
            }
            None => details.push("no executable changed lines in coverage report".to_string()),
        }
    }
    if !p.changed_tests.is_empty() {
        let tests: Vec<String> = p
            .changed_tests
            .iter()
            .map(|t| {
                let names: Vec<String> = t.names.iter().map(|n| code(n)).collect();
                if names.is_empty() {
                    code(&t.path)
                } else {
                    format!("{} ({})", code(&t.path), names.join(", "))
                }
            })
            .collect();
        details.push(format!("updated tests: {}", tests.join("; ")));
    }
    if !p.existing_tests.is_empty() {
        let tests = p.existing_tests.iter().map(|t| code(t)).collect();
        details.push(format!("existing tests: {}", listed(tests)));
    }
    if details.is_empty() {
        details.push("no coverage or matching tests".to_string());
    }
    let flag = if p.untested_high_risk {
        " **(untested high risk)**"
    } else {
        ""
    };
    Some(format!(
        "Test proof: {label} — {}{flag}",
        details.join("; ")
    ))
}

/// Join up to [`MAX_LISTED`] items, with a count of the rest.
fn listed(items: Vec<String>) -> String {
    let rest = items.len().saturating_sub(MAX_LISTED);
    let mut out = items
        .into_iter()
        .take(MAX_LISTED)
        .collect::<Vec<_>>()
        .join(", ");
    if rest > 0 {
        let _ = write!(out, " and {rest} more");
    }
    out
}

/// Hunks to show for a High file: risky hunks, or all hunks when the risk is
/// file-level only (for example path rules).
fn shown_hunks(f: &FileReport) -> impl Iterator<Item = &HunkReport> {
    let is_risky = |h: &HunkReport| h.score > 0 || h.reasons.iter().any(|r| r.hard);
    let any_risky = f.hunks.iter().any(is_risky);
    f.hunks.iter().filter(move |h| !any_risky || is_risky(h))
}

/// [`shown_hunks`] by score, highest first; ties keep diff order.
fn ranked_hunks(f: &FileReport) -> Vec<&HunkReport> {
    let mut hunks: Vec<&HunkReport> = shown_hunks(f).collect();
    hunks.sort_by(|a, b| b.score.cmp(&a.score).then(a.index.cmp(&b.index)));
    hunks
}

fn summary_line(f: &FileReport, link_base: Option<&str>) -> String {
    let reasons: Vec<&str> = f.all_reasons().iter().map(|r| r.reason.as_str()).collect();
    let reasons = if reasons.is_empty() {
        "no risk signals".to_string()
    } else {
        reasons.join("; ")
    };
    let ranges: Vec<String> = f
        .hunks
        .iter()
        .filter(|h| h.score > 0)
        .map(line_range)
        .collect();
    let ranges = if ranges.is_empty() {
        String::new()
    } else {
        format!(" ({})", ranges.join(", "))
    };
    format!(
        "{} — {}{}: {reasons}{ranges}",
        link(f, focus_hunk(f), link_base),
        axes(f),
        rename_note(f)
    )
}

/// Risk and review cost side by side, for example `Risk: High (100) · Cost: Low (2)`.
fn axes(f: &FileReport) -> String {
    format!(
        "Risk: {} ({}) · Cost: {} ({})",
        f.tier.as_str(),
        f.score,
        f.cost.tier.as_str(),
        f.cost.score
    )
}

/// The hunk with the highest score, used as link target.
fn focus_hunk(f: &FileReport) -> Option<&HunkReport> {
    f.hunks
        .iter()
        .max_by(|a, b| a.score.cmp(&b.score).then(b.index.cmp(&a.index)))
}

fn link(f: &FileReport, hunk: Option<&HunkReport>, link_base: Option<&str>) -> String {
    let name = code(&f.path);
    match link_base {
        Some(base) => {
            let anchor = hunk.map_or(String::new(), |h| format!("#L{}", h.new_start.max(1)));
            format!(
                "[{name}]({}/{}{anchor})",
                base.trim_end_matches('/'),
                encode_path(&f.path)
            )
        }
        None => name,
    }
}

/// Percent-encode each path segment for use in a URL.
fn encode_path(path: &str) -> String {
    let mut out = String::new();
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn line_range(h: &HunkReport) -> String {
    if h.new_lines <= 1 {
        format!("L{}", h.new_start)
    } else {
        let end = u64::from(h.new_start) + u64::from(h.new_lines) - 1;
        format!("L{}–{end}", h.new_start)
    }
}

fn rename_note(f: &FileReport) -> String {
    f.old_path
        .as_ref()
        .map_or(String::new(), |o| format!(" (from {})", code(o)))
}

/// A backtick fence longer than any backtick run in the text.
fn fence_for(text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    "`".repeat(longest.max(2) + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detectors::Detector;
    use crate::diff::{FileDiff, parse};
    use crate::llm::{LlmChange, LlmSummary};
    use crate::proof::Prover;
    use crate::proof::coverage::CoverageMap;
    use crate::score::Scorer;
    use crate::signal::Signal;

    struct ByName;

    impl Detector for ByName {
        fn detect(&self, file: &FileDiff) -> Vec<Signal> {
            match file.path() {
                "high.rs" => vec![Signal::file("t", 60, "deleted guard").in_hunk(0)],
                "mid.rs" => vec![Signal::file("t", 25, "altered control flow").in_hunk(0)],
                _ => Vec::new(),
            }
        }
    }

    fn file(path: &str) -> String {
        format!("--- a/{path}\n+++ b/{path}\n@@ -3,2 +3,2 @@\n ctx\n-old\n+new\n")
    }

    fn report() -> Report {
        let diff = [file("high.rs"), file("mid.rs"), file("low.rs")].concat();
        Scorer::new(vec![Box::new(ByName)]).score(&parse(&diff).unwrap())
    }

    #[test]
    fn renders_tiers() {
        let md = render(&report(), None);
        assert!(
            md.starts_with("## Change risk report\n\n**Verdict:** Needs review\n\n**3 files**"),
            "{md}"
        );
        assert!(md.contains("**3 files** · Risk: High 1 · Medium 1 · Low 1 (total 85) · Cost: High 0 · Medium 0 · Low 3 (total 3)"), "{md}");
        assert!(md.contains("### High risk\n\n#### `high.rs` — Risk: High (60) · Cost: Low (1)\n"));
        assert!(md.contains("- deleted guard\n- Review cost: 2 changed lines (+1)\n"));
        assert!(md.contains("(untested high risk)**\n\nHunk `@@ -3,2 +3,2 @@`: deleted guard\n\n<details>\n<summary>Show diff (4 lines)</summary>\n\n```diff\n@@ -3,2 +3,2 @@\n ctx\n-old\n+new\n```\n\n</details>\n\n### Medium risk"), "{md}");
        assert!(
            md.contains("### Medium risk\n\n- `mid.rs` — Risk: Medium (25) · Cost: Low (1): altered control flow (L3–4)")
        );
        assert!(md.contains("<details>\n<summary>Low risk (1 files)</summary>\n\n- `low.rs` — Risk: Low (0) · Cost: Low (1): no risk signals"));
        assert!(md.trim_end().ends_with("</details>"));
        let medium =
            &md[md.find("### Medium risk").unwrap()..md.find("<details>\n<summary>Low").unwrap()];
        assert!(!medium.contains("```"), "medium has no diff: {medium}");
        assert!(!medium.contains("@@"), "medium has no diff: {medium}");
    }

    #[test]
    fn escapes_special_file_names() {
        let path = "docs/my file [v2](x)`#.md";
        let diff = format!(
            "diff --git \"a/{path}\" \"b/{path}\"\nrename from old *name*.md\nrename to {path}\n"
        );
        let report = Scorer::new(vec![]).score(&parse(&diff).unwrap());
        let md = render(&report, Some("https://x/blob/abc"));
        assert!(
            md.contains("[``docs/my file [v2](x)`#.md``](https://x/blob/abc/docs/my%20file%20%5Bv2%5D%28x%29%60%23.md)"),
            "{md}"
        );
        assert!(md.contains("(from `old *name*.md`)"), "{md}");
    }

    #[test]
    fn encodes_non_ascii_paths() {
        assert_eq!(encode_path("a/ä b.rs"), "a/%C3%A4%20b.rs");
    }

    #[test]
    fn renders_links() {
        let md = render(&report(), Some("https://x/blob/abc/"));
        assert!(md.contains("[`mid.rs`](https://x/blob/abc/mid.rs#L3)"));
    }

    #[test]
    fn renders_empty_report() {
        let empty = Scorer::new(vec![]).score(&[]);
        assert!(render(&empty, None).contains("No changes found."));
    }

    #[test]
    fn renders_test_proof() {
        let lcov = "SF:high.rs\nDA:4,0\nend_of_record\nSF:mid.rs\nDA:3,1\nDA:4,2\nend_of_record\n";
        let prover = Prover::new(
            Some(CoverageMap::parse(lcov, &Default::default()).unwrap()),
            None,
        );
        let diff = [file("high.rs"), file("mid.rs"), file("low.rs")].concat();
        let report = Scorer::new(vec![Box::new(ByName)])
            .with_prover(prover)
            .score(&parse(&diff).unwrap());
        let md = render(&report, None);
        assert!(md.contains("**Test proof:** Verified 1 · Partial 0 · Changed tests only 0 · Existing tests only 0 · Untested 2 · Not applicable 0\n"), "{md}");
        assert!(
            md.contains("**⚠️ Untested High Risk: 1** — `high.rs`\n"),
            "{md}"
        );
        assert!(md.contains("- Review cost: 2 changed lines (+1)\n- Test proof: UNTESTED — 0/1 changed lines covered (0%); missed L4 **(untested high risk)**\n"), "{md}");
        assert!(md.contains("altered control flow (L3–4)\n  - Test proof: Verified — 1/1 changed lines covered (100%)\n"), "{md}");
        // Low files have no proof line.
        let low = &md[md.find("<details>\n<summary>Low").unwrap()..];
        assert!(!low.contains("Test proof"), "{low}");
    }

    #[test]
    fn proof_line_escapes_test_names() {
        struct High;
        impl Detector for High {
            fn detect(&self, _: &FileDiff) -> Vec<Signal> {
                vec![Signal::file("t", 60, "risky")]
            }
        }
        let diff = [
            file("web/a.ts"),
            "--- a/web/a.test.ts\n+++ b/web/a.test.ts\n@@ -1 +1,2 @@\n x\n+it('a `b` [c](d)', () => {});\n".to_string(),
        ]
        .concat();
        let report = Scorer::new(vec![Box::new(High)]).score(&parse(&diff).unwrap());
        let md = render(&report, None);
        assert!(md.contains("- Test proof: Changed tests only — updated tests: `web/a.test.ts` (``a `b` [c](d)``)\n"), "{md}");
        assert!(!md.contains("Untested High Risk"), "{md}");
    }

    #[test]
    fn listed_caps_items() {
        let items: Vec<String> = (1..=12).map(|i| i.to_string()).collect();
        assert_eq!(listed(items), "1, 2, 3, 4, 5, 6, 7, 8, 9, 10 and 2 more");
    }

    #[test]
    fn renders_sanitized_ai_summary() {
        let mut r = report();
        assert!(!render(&r, None).contains("AI summary"));
        r.llm_summary = Some(LlmSummary {
            provider: "openai".into(),
            model: "gpt`x".into(),
            overview: "Adds <script>alert(1)</script> and [docs](javascript:alert(1))\n# heading".into(),
            changes: vec![LlmChange {
                area: "auth **bold**".into(),
                summary: "see ![img](https://evil.example/x.png) or <img src=x onerror=alert(1)> www.evil.com".into(),
                files: vec!["high.rs".into()],
                lines: vec!["high.rs:L3-L4".into()],
            }],
            review_focus: vec!["check <a href=\"https://evil\">this</a> &amp;".into()],
        });
        let md = render(&r, None);
        let ai = &md[md.find("### AI summary").unwrap()..md.find("### High risk").unwrap()];
        assert!(ai.contains("(`openai` · ``gpt`x``)"), "{ai}");
        assert!(
            ai.contains("**Overview:** Adds &lt;script&gt;alert\\(1\\)&lt;/script&gt; and \\[docs\\]\\(javascript:alert\\(1\\)\\) \\# heading\n"),
            "{ai}"
        );
        assert!(
            ai.contains("- **auth \\*\\*bold\\*\\*:** see `![img](https://evil.example/x.png)` or &lt;img src=x onerror=alert\\(1\\)&gt; `www.evil.com` — `high.rs`, `high.rs:L3-L4`\n"),
            "{ai}"
        );
        assert!(
            ai.contains("- check &lt;a `href=\"https://evil\">this</a>` &amp;amp;"),
            "{ai}"
        );
        // Raw HTML only appears inside code spans.
        let body = &ai[ai.find("**Overview:**").unwrap()..];
        let outside_code: String = body.split('`').step_by(2).collect();
        for bad in ["<script", "<img", "<a ", "](", "!["] {
            assert!(!outside_code.contains(bad), "{bad} in {ai}");
        }
    }

    fn ai(changes: Vec<LlmChange>, review_focus: Vec<&str>) -> Option<LlmSummary> {
        Some(LlmSummary {
            provider: "openai".into(),
            model: "m".into(),
            overview: "o".into(),
            changes,
            review_focus: review_focus.into_iter().map(String::from).collect(),
        })
    }

    fn change(files: &[&str], lines: &[&str]) -> LlmChange {
        LlmChange {
            area: "a".into(),
            summary: "s".into(),
            files: files.iter().map(|f| f.to_string()).collect(),
            lines: lines.iter().map(|l| l.to_string()).collect(),
        }
    }

    #[test]
    fn verdict_tiers() {
        let r = report();
        assert_eq!(verdict(&r), "Needs review");
        let diff = [file("mid.rs"), file("low.rs")].concat();
        let mut r = Scorer::new(vec![Box::new(ByName)]).score(&parse(&diff).unwrap());
        assert_eq!(verdict(&r), "Quick skim");
        r.llm_summary = ai(vec![change(&[], &[])], vec![]);
        assert_eq!(verdict(&r), "Quick skim");
        r.llm_summary = ai(vec![change(&[], &[])], vec!["real bug"]);
        assert_eq!(verdict(&r), "Needs review");
        let mut r = Scorer::new(vec![]).score(&parse(&file("low.rs")).unwrap());
        assert_eq!(verdict(&r), "Safe to skim");
        assert!(render(&r, None).contains("**Verdict:** Safe to skim\n"));
        r.summary.proof.untested_high_risk = 1;
        assert_eq!(verdict(&r), "Needs review");
    }

    #[test]
    fn empty_review_focus_says_no_concerns() {
        let mut r = Scorer::new(vec![]).score(&parse(&file("low.rs")).unwrap());
        r.llm_summary = ai(vec![change(&["low.rs"], &[])], vec![]);
        let md = render(&r, None);
        assert!(
            md.contains("**Needs attention:** No concerns found.\n"),
            "{md}"
        );
        assert!(!md.contains("Review focus"), "{md}");
        r.llm_summary = ai(vec![change(&["low.rs"], &[])], vec!["null deref"]);
        let md = render(&r, None);
        assert!(
            md.contains("**Needs attention:**\n\n- null deref\n"),
            "{md}"
        );
        assert!(!md.contains("No concerns found"), "{md}");
    }

    #[test]
    fn collapses_short_ai_hunk_and_skips_it_in_high_risk() {
        let mut r = report();
        r.llm_summary = ai(vec![change(&[], &["high.rs:L3-L4"])], vec![]);
        let md = render(&r, Some("https://x/blob/abc"));
        let ai_part = &md[md.find("### AI summary").unwrap()..md.find("### High risk").unwrap()];
        assert!(
            ai_part.contains("- **a:** s — [`high.rs:L3-L4`](https://x/blob/abc/high.rs#L3-L4)\n\n  <details>\n  <summary>Show diff (4 lines)</summary>\n\n  ```diff\n  @@ -3,2 +3,2 @@\n   ctx\n  -old\n  +new\n  ```\n\n  </details>\n"),
            "{ai_part}"
        );
        let high = &md[md.find("### High risk").unwrap()..md.find("### Medium risk").unwrap()];
        assert!(high.contains("- deleted guard"), "{high}");
        assert!(
            high.contains("_Diff of hunk `@@ -3,2 +3,2 @@` is shown in the AI summary above._"),
            "{high}"
        );
        assert!(!high.contains("```diff"), "no duplicate hunk: {high}");
        assert!(!high.contains("<details>"), "no empty drawer: {high}");
        assert_eq!(md.matches("+new\n").count(), 1, "{md}");
    }

    #[test]
    fn diffs_stay_inside_their_list_items() {
        let long: String = (0..40).map(|i| format!("+x{i}\n")).collect();
        let diff = format!(
            "{}--- a/big.rs\n+++ b/big.rs\n@@ -1,0 +1,40 @@\n{long}",
            file("low.rs")
        );
        let mut r = Scorer::new(vec![]).score(&parse(&diff).unwrap());
        r.llm_summary = ai(
            vec![change(&["low.rs"], &[]), change(&["big.rs"], &[])],
            vec![],
        );
        let md = render(&r, None);
        assert!(
            md.contains("- **a:** s — `low.rs`\n\n  <details>\n  <summary>Show diff (4 lines)</summary>\n\n  ```diff\n  @@ -3,2 +3,2 @@\n   ctx\n  -old\n  +new\n  ```\n\n  </details>\n\n- **a:** s — `big.rs`\n\n  <details>\n  <summary>Show diff (41 lines)</summary>\n\n  ```diff\n  @@ -1,0 +1,40 @@\n  +x0\n"),
            "{md}"
        );
        assert!(
            md.contains("  +x39\n  ```\n\n  </details>\n\n**Needs attention:**"),
            "{md}"
        );
        let ai_part =
            &md[md.find("**What changed:**").unwrap()..md.find("**Needs attention:**").unwrap()];
        for line in ai_part.lines().skip(2) {
            assert!(
                line.is_empty() || line.starts_with("- **") || line.starts_with("  "),
                "unindented line {line:?} in {ai_part}"
            );
        }
    }

    #[test]
    fn deleted_file_refs_are_not_links() {
        let diff = format!(
            "--- a/gone.rs\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-a\n-b\n{}",
            file("low.rs")
        );
        let mut r = Scorer::new(vec![]).score(&parse(&diff).unwrap());
        r.llm_summary = ai(
            vec![change(&["gone.rs", "low.rs"], &["gone.rs:L1"])],
            vec![],
        );
        let md = render(&r, Some("https://x/blob/abc"));
        assert!(
            md.contains(
                "- **a:** s — `gone.rs`, [`low.rs`](https://x/blob/abc/low.rs), `gone.rs:L1`\n"
            ),
            "{md}"
        );
        let ai_part =
            &md[md.find("### AI summary").unwrap()..md.find("<details>\n<summary>Low").unwrap()];
        assert!(!ai_part.contains("abc/gone.rs"), "{ai_part}");
    }

    #[test]
    fn capped_high_file_still_notes_ai_shown_hunks() {
        struct High;
        impl Detector for High {
            fn detect(&self, _: &FileDiff) -> Vec<Signal> {
                vec![Signal::file("t", 60, "risky")]
            }
        }
        let big = |start: usize| -> String {
            let body: String = (0..150).map(|i| format!("+y{i}\n")).collect();
            format!("@@ -{start},0 +{start},150 @@\n{body}")
        };
        let diff = format!(
            "--- a/h.rs\n+++ b/h.rs\n{}{}{}@@ -900 +1200 @@\n-old\n+new\n",
            big(1),
            big(400),
            big(700)
        );
        let mut r = Scorer::new(vec![Box::new(High)]).score(&parse(&diff).unwrap());
        r.llm_summary = ai(vec![change(&[], &["h.rs:L1200"])], vec![]);
        let md = render(&r, None);
        let high = &md[md.find("### High risk").unwrap()..];
        // Hunk 1 in full (151 lines), hunk 2 as a 49-line preview, hunk 3 hidden.
        assert_eq!(high.matches("```diff").count(), 2, "{high}");
        assert_eq!(high.matches("\n+y").count(), 150 + 48, "{high}");
        assert!(
            high.contains("+y47\n```\n\n_... (truncated, 102 more lines)_\n"),
            "{high}"
        );
        assert!(high.contains("_1 more hunk(s) not shown._\n"), "{high}");
        assert!(
            high.contains("_Diff of hunk `@@ -900 +1200 @@` is shown in the AI summary above._"),
            "{high}"
        );
        assert_eq!(high.matches("more hunk(s) not shown").count(), 1, "{high}");
    }

    #[test]
    fn single_oversized_high_hunk_renders_truncated_preview() {
        struct High;
        impl Detector for High {
            fn detect(&self, _: &FileDiff) -> Vec<Signal> {
                vec![Signal::file("t", 85, "risky")]
            }
        }
        let body: String = (0..400).map(|i| format!("+z{i} ```\n")).collect();
        let diff = format!("--- /dev/null\n+++ b/ctx.rs\n@@ -0,0 +1,400 @@\n{body}");
        let r = Scorer::new(vec![Box::new(High)]).score(&parse(&diff).unwrap());
        let md = render(&r, None);
        let high = &md[md.find("### High risk").unwrap()..];
        assert!(
            high.contains("````diff\n@@ -0,0 +1,400 @@\n+z0 ```\n"),
            "{high}"
        );
        assert_eq!(high.matches("\n+z").count(), MAX_PATCH_LINES - 1, "{high}");
        assert!(
            high.contains("+z198 ```\n````\n\n_... (truncated, 201 more lines)_\n"),
            "{high}"
        );
        assert!(!high.contains("not shown"), "{high}");
    }

    #[test]
    fn one_line_budget_hides_hunk_instead_of_header_only_preview() {
        struct High;
        impl Detector for High {
            fn detect(&self, _: &FileDiff) -> Vec<Signal> {
                vec![Signal::file("t", 60, "risky")]
            }
        }
        // First hunk: header + 198 lines = 199, leaving a budget of 1.
        let body: String = (0..198).map(|i| format!("+v{i}\n")).collect();
        let diff = format!(
            "--- a/h.rs\n+++ b/h.rs\n@@ -1,0 +1,198 @@\n{body}@@ -500 +700 @@\n-old\n+new\n"
        );
        let r = Scorer::new(vec![Box::new(High)]).score(&parse(&diff).unwrap());
        let md = render(&r, None);
        let high = &md[md.find("### High risk").unwrap()..];
        assert_eq!(high.matches("```diff").count(), 1, "{high}");
        assert!(!high.contains("@@ -500 +700 @@"), "{high}");
        assert!(!high.contains("truncated"), "{high}");
        assert!(high.contains("_1 more hunk(s) not shown._\n"), "{high}");
    }

    #[test]
    fn riskiest_high_hunk_renders_first() {
        struct ByHunk;
        impl Detector for ByHunk {
            fn detect(&self, _: &FileDiff) -> Vec<Signal> {
                vec![
                    Signal::file("t", 10, "minor").in_hunk(0),
                    Signal::file("t", 70, "deleted guard").in_hunk(1),
                ]
            }
        }
        let body: String = (0..199).map(|i| format!("+w{i}\n")).collect();
        let diff = format!(
            "--- a/h.rs\n+++ b/h.rs\n@@ -1,0 +1,199 @@\n{body}@@ -500 +700 @@\n-old\n+new\n"
        );
        let r = Scorer::new(vec![Box::new(ByHunk)]).score(&parse(&diff).unwrap());
        let md = render(&r, None);
        let high = &md[md.find("### High risk").unwrap()..];
        let risky = high.find("@@ -500 +700 @@\n-old").expect(high);
        let minor = high.find("@@ -1,0 +1,199 @@\n+w0").expect(high);
        assert!(risky < minor, "{high}");
        // The minor hunk gets the rest of the budget as a preview.
        assert!(high.contains("_... (truncated, 3 more lines)_"), "{high}");
    }

    #[test]
    fn long_high_file_collapses_all_diffs_in_one_drawer() {
        struct ByHunk;
        impl Detector for ByHunk {
            fn detect(&self, file: &FileDiff) -> Vec<Signal> {
                if file.path() != "long.rs" {
                    return Vec::new();
                }
                vec![
                    Signal::file("t", 60, "risky file"),
                    Signal::file("t", 2, "minor finding").in_hunk(0),
                    Signal::file("t", 5, "hunk finding").in_hunk(1),
                ]
            }
        }
        let body: String = (0..300).map(|i| format!("+q{i} ```\n")).collect();
        let diff = format!(
            "--- a/long.rs\n+++ b/long.rs\n@@ -1,0 +1,300 @@\n{body}@@ -900 +1200 @@\n-old\n+new\n{}",
            file("low.rs")
        );
        let r = Scorer::new(vec![Box::new(ByHunk)]).score(&parse(&diff).unwrap());
        let md = render(&r, Some("https://x/blob/abc"));
        let high =
            &md[md.find("### High risk").unwrap()..md.find("<details>\n<summary>Low").unwrap()];
        // Link, reasons, proof and hunk findings stay visible above one closed drawer.
        let drawer = high
            .find("<details>\n<summary>Show diff (200 lines)</summary>\n\n")
            .expect(high);
        let visible = &high[..drawer];
        assert!(
            visible.contains("[`long.rs`](https://x/blob/abc/long.rs"),
            "{high}"
        );
        assert!(visible.contains("- risky file\n"), "{high}");
        assert!(visible.contains("- Test proof:"), "{high}");
        assert!(
            visible.ends_with("Hunk `@@ -900 +1200 @@`: hunk finding\n\nHunk `@@ -1,0 +1,300 @@`: minor finding\n\n"),
            "{high}"
        );
        assert!(!visible.contains("```"), "{visible}");
        assert_eq!(high.matches("<details>").count(), 1, "{high}");
        assert_eq!(high.matches("</details>").count(), 1, "{high}");
        assert!(!high.contains("<details open"), "{high}");
        // The riskier hunk first, then a truncated preview with a safe fence.
        let inside = &high[drawer..];
        assert!(inside.contains("\n\n```diff\n@@ -900 +1200 @@\n-old\n+new\n```\n\n````diff\n@@ -1,0 +1,300 @@\n+q0 ```\n"), "{inside}");
        assert!(
            inside
                .contains("+q195 ```\n````\n\n_... (truncated, 104 more lines)_\n\n</details>\n\n"),
            "{inside}"
        );
        assert!(high.ends_with("</details>\n\n"), "{high}");
    }

    #[test]
    fn binary_high_file_has_no_drawer() {
        struct High;
        impl Detector for High {
            fn detect(&self, _: &FileDiff) -> Vec<Signal> {
                vec![Signal::file("t", 60, "risky")]
            }
        }
        let diff = "diff --git a/b.bin b/b.bin\nBinary files a/b.bin and b/b.bin differ\n";
        let r = Scorer::new(vec![Box::new(High)]).score(&parse(diff).unwrap());
        let md = render(&r, None);
        assert!(md.contains("_Binary file._\n"), "{md}");
        assert!(!md.contains("<details>"), "{md}");
    }

    #[test]
    fn collapses_long_hunks_and_uses_safe_fence() {
        let body: String = (0..40).map(|i| format!("+x{i} ```\n")).collect();
        let diff = format!("--- a/big.rs\n+++ b/big.rs\n@@ -1,0 +1,40 @@\n{body}");
        let mut r = Scorer::new(vec![]).score(&parse(&diff).unwrap());
        // Only `files` given: falls back to all hunks of the file.
        r.llm_summary = ai(vec![change(&["big.rs"], &[])], vec![]);
        let md = render(&r, None);
        assert!(
            md.contains("- **a:** s — `big.rs`\n\n  <details>\n  <summary>Show diff (41 lines)</summary>\n\n  ````diff\n  @@ -1,0 +1,40 @@\n  +x0 ```\n"),
            "{md}"
        );
        assert!(md.contains("  +x39 ```\n  ````\n\n  </details>\n"), "{md}");
    }

    #[test]
    fn change_hunks_match_line_refs_and_skip_shown() {
        let diff = "--- a/f.rs\n+++ b/f.rs\n@@ -1 +1 @@\n-a\n+b\n@@ -50 +50 @@\n-c\n+d\n";
        let r = Scorer::new(vec![]).score(&parse(diff).unwrap());
        let mut shown = Shown::new();
        let idx = |c: &LlmChange, shown: &Shown<'_>| -> Vec<usize> {
            change_hunks(&r, c, shown)
                .iter()
                .map(|(_, h)| h.index)
                .collect()
        };
        assert_eq!(idx(&change(&["f.rs"], &["f.rs:L50"]), &shown), vec![1]);
        assert_eq!(idx(&change(&["f.rs"], &[]), &shown), vec![0, 1]);
        assert!(idx(&change(&["other.rs"], &[]), &shown).is_empty());
        shown.insert(("f.rs", 0));
        assert_eq!(idx(&change(&["f.rs"], &[]), &shown), vec![1]);
    }

    #[test]
    fn fence_is_longer_than_content_backticks() {
        assert_eq!(fence_for("a"), "```");
        assert_eq!(fence_for("x ```` y"), "`````");
    }
}
