//! Markdown renderer for PR descriptions.
//!
//! - High: diff hunks plus reasons.
//! - Medium: one summary line with a link and reasons.
//! - Low: collapsed in a `<details>` block.

use std::fmt::Write;

use crate::llm::LlmSummary;
use crate::proof::{Proof, ProofStatus};
use crate::score::{FileReport, HunkReport, Report};
use crate::signal::{Tier, code};

/// Maximum diff lines shown for one High-risk file.
const MAX_PATCH_LINES: usize = 200;
/// Maximum missed line numbers or existing test files listed in a proof line.
const MAX_LISTED: usize = 10;

/// Render the report. `link_base` (for example a blob URL at the head commit)
/// makes file names into links.
pub fn render(report: &Report, link_base: Option<&str>) -> String {
    let s = &report.summary;
    let mut out = String::from("## Change risk report\n\n");
    if report.files.is_empty() {
        out.push_str("No changes found.\n");
        return out;
    }
    let c = &s.cost;
    let _ = writeln!(
        out,
        "**{} files** · Risk: High {} · Medium {} · Low {} (total {}) · Cost: High {} · Medium {} · Low {} (total {})\n",
        s.files, s.high, s.medium, s.low, s.total_score, c.high, c.medium, c.low, c.total_score
    );
    proof_summary(&mut out, report);
    if let Some(ai) = &report.llm_summary {
        ai_summary(&mut out, ai);
    }
    let in_tier = |t| report.files.iter().filter(move |f| f.tier == t);

    if s.high > 0 {
        out.push_str("### High risk\n\n");
        for f in in_tier(Tier::High) {
            high_file(&mut out, f, link_base);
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

fn high_file(out: &mut String, f: &FileReport, link_base: Option<&str>) {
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
    for (shown, h) in shown_hunks(f).enumerate() {
        let lines = h.patch.lines().count();
        if lines > budget {
            let _ = writeln!(
                out,
                "_{} more hunk(s) not shown._\n",
                shown_hunks(f).count() - shown
            );
            break;
        }
        budget -= lines;
        if !h.reasons.is_empty() {
            let reasons: Vec<&str> = h.reasons.iter().map(|r| r.reason.as_str()).collect();
            let _ = writeln!(out, "Hunk {}: {}\n", code(&h.header), reasons.join("; "));
        }
        let fence = fence_for(&h.patch);
        let _ = writeln!(out, "{fence}diff\n{}\n{fence}\n", h.patch);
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

/// The opt-in LLM summary. All LLM text is untrusted: prose goes through
/// [`sanitize`], and paths, line refs, provider and model are code spans.
fn ai_summary(out: &mut String, ai: &LlmSummary) {
    let _ = writeln!(
        out,
        "### AI summary\n\n_Written by an LLM ({} · {}) from this report. Verify before you rely on it._\n",
        code(&ai.provider),
        code(&ai.model)
    );
    let _ = writeln!(out, "**Overview:** {}\n", sanitize(&ai.overview));
    out.push_str("**Behavioral changes:**\n\n");
    for c in &ai.changes {
        let refs: Vec<String> = c.files.iter().chain(&c.lines).map(|r| code(r)).collect();
        let refs = if refs.is_empty() {
            String::new()
        } else {
            format!(" — {}", refs.join(", "))
        };
        let _ = writeln!(
            out,
            "- **{}:** {}{refs}",
            sanitize(&c.area),
            sanitize(&c.summary)
        );
    }
    out.push('\n');
    if !ai.review_focus.is_empty() {
        out.push_str("**Review focus:**\n\n");
        for f in &ai.review_focus {
            let _ = writeln!(out, "- {}", sanitize(f));
        }
        out.push('\n');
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
/// file-level only (for example a hard path rule).
fn shown_hunks(f: &FileReport) -> impl Iterator<Item = &HunkReport> {
    let is_risky = |h: &HunkReport| h.score > 0 || h.reasons.iter().any(|r| r.hard);
    let any_risky = f.hunks.iter().any(is_risky);
    f.hunks.iter().filter(move |h| !any_risky || is_risky(h))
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
        assert!(md.contains("**3 files** · Risk: High 1 · Medium 1 · Low 1 (total 85) · Cost: High 0 · Medium 0 · Low 3 (total 3)"), "{md}");
        assert!(md.contains("### High risk\n\n#### `high.rs` — Risk: High (60) · Cost: Low (1)\n"));
        assert!(md.contains("- deleted guard\n- Review cost: 2 changed lines (+1)\n"));
        assert!(md.contains("```diff\n@@ -3,2 +3,2 @@\n ctx\n-old\n+new\n```"));
        assert!(
            md.contains("### Medium risk\n\n- `mid.rs` — Risk: Medium (25) · Cost: Low (1): altered control flow (L3–4)")
        );
        assert!(md.contains("<details>\n<summary>Low risk (1 files)</summary>\n\n- `low.rs` — Risk: Low (0) · Cost: Low (1): no risk signals"));
        assert!(md.trim_end().ends_with("</details>"));
        let medium = &md[md.find("### Medium risk").unwrap()..md.find("<details>").unwrap()];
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
        let low = &md[md.find("<details>").unwrap()..];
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
        use crate::llm::{LlmChange, LlmSummary};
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

    #[test]
    fn fence_is_longer_than_content_backticks() {
        assert_eq!(fence_for("a"), "```");
        assert_eq!(fence_for("x ```` y"), "`````");
    }
}
