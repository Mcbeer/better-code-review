//! The LLM answer: strict JSON, validated and grounded in the report.

use serde::{Deserialize, Serialize};

use super::LlmError;

const MAX_TEXT: usize = 600;
const MAX_CHANGES: usize = 20;
const MAX_FOCUS: usize = 10;
const MAX_REFS: usize = 20;

/// Behavioral summary written by an LLM from the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LlmSummary {
    pub provider: String,
    pub model: String,
    pub overview: String,
    pub changes: Vec<LlmChange>,
    pub review_focus: Vec<String>,
}

/// One behavioral change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LlmChange {
    pub area: String,
    pub summary: String,
    /// Report paths only.
    pub files: Vec<String>,
    /// `path:L10` or `path:L10-L25` for report paths only.
    pub lines: Vec<String>,
}

#[derive(Deserialize)]
struct RawAnswer {
    overview: String,
    changes: Vec<RawChange>,
    #[serde(default)]
    review_focus: Vec<String>,
}

#[derive(Deserialize)]
struct RawChange {
    area: String,
    summary: String,
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    lines: Vec<String>,
}

/// The parsed answer without provider metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub overview: String,
    pub changes: Vec<LlmChange>,
    pub review_focus: Vec<String>,
}

/// A report file the answer may refer to, with its new-side hunk line ranges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownFile<'a> {
    pub path: &'a str,
    /// Inclusive `(start, end)` new-side line ranges.
    pub ranges: Vec<(u32, u32)>,
}

/// Parse the model's answer. An optional ```` ```json ```` fence is removed.
/// Text fields must not be empty. File references to paths that are not in
/// `files`, and line references that do not overlap a hunk of that file, are
/// dropped, so the summary cannot point elsewhere.
pub fn parse_answer(text: &str, files: &[KnownFile<'_>]) -> Result<Answer, LlmError> {
    let json = strip_fence(text);
    // The serde message can quote model output, so only its category is kept.
    let raw: RawAnswer = serde_json::from_str(json).map_err(|e| {
        let kind = match e.classify() {
            serde_json::error::Category::Data => "wrong fields or types",
            serde_json::error::Category::Eof => "truncated",
            _ => "invalid syntax",
        };
        LlmError::response(format!(
            "LLM answer is not the expected JSON ({kind} at line {}, column {})",
            e.line(),
            e.column()
        ))
    })?;
    let overview = required(&raw.overview, "overview")?;
    if raw.changes.is_empty() {
        return Err(LlmError::response("LLM answer has no changes"));
    }
    let changes = raw
        .changes
        .iter()
        .take(MAX_CHANGES)
        .map(|c| {
            Ok(LlmChange {
                area: required(&c.area, "change area")?,
                summary: required(&c.summary, "change summary")?,
                files: c
                    .files
                    .iter()
                    .map(|f| f.trim())
                    .filter(|f| files.iter().any(|k| k.path == *f))
                    .take(MAX_REFS)
                    .map(str::to_string)
                    .collect(),
                lines: c
                    .lines
                    .iter()
                    .map(|l| l.trim())
                    .filter(|l| is_line_ref(l, files))
                    .take(MAX_REFS)
                    .map(str::to_string)
                    .collect(),
            })
        })
        .collect::<Result<Vec<_>, LlmError>>()?;
    let review_focus = raw
        .review_focus
        .iter()
        .take(MAX_FOCUS)
        .map(|f| required(f, "review focus item"))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Answer {
        overview,
        changes,
        review_focus,
    })
}

fn required(text: &str, what: &str) -> Result<String, LlmError> {
    let t = text.trim();
    if t.is_empty() {
        return Err(LlmError::response(format!(
            "LLM answer has an empty {what}"
        )));
    }
    Ok(t.chars().take(MAX_TEXT).collect())
}

fn strip_fence(text: &str) -> &str {
    let t = text.trim();
    if let Some(rest) = t.strip_prefix("```") {
        let body = rest.split_once('\n').map_or("", |(_, b)| b);
        return body.trim_end().strip_suffix("```").unwrap_or(body).trim();
    }
    t
}

/// `path:L<n>` or `path:L<n>-L<m>` (the second `L` is optional) with
/// `1 <= n <= m`, for a known path, overlapping one of its hunks.
fn is_line_ref(r: &str, files: &[KnownFile<'_>]) -> bool {
    let Some((path, start, end)) = parse_line_ref(r) else {
        return false;
    };
    files
        .iter()
        .filter(|k| k.path == path)
        .flat_map(|k| &k.ranges)
        .any(|(s, e)| start <= *e && *s <= end)
}

/// Split `path:L<n>` or `path:L<n>-L<m>` into `(path, n, m)`, with
/// `1 <= n <= m`. The second `L` is optional.
pub fn parse_line_ref(r: &str) -> Option<(&str, u32, u32)> {
    let (path, range) = r.rsplit_once(':')?;
    let range = range.strip_prefix('L')?;
    let num = |s: &str| {
        s.chars()
            .all(|c| c.is_ascii_digit())
            .then(|| s.parse::<u32>().ok())
            .flatten()
    };
    let (start, end) = match range.split_once('-') {
        Some((a, b)) => (num(a)?, num(b.strip_prefix('L').unwrap_or(b))?),
        None => (num(range)?, num(range)?),
    };
    (start >= 1 && start <= end).then_some((path, start, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files() -> Vec<KnownFile<'static>> {
        vec![
            KnownFile {
                path: "src/a.rs",
                ranges: vec![(1, 8), (40, 45)],
            },
            KnownFile {
                path: "web/b.ts",
                ranges: vec![(3, 3)],
            },
        ]
    }

    #[test]
    fn parses_fenced_json_and_grounds_refs() {
        let text = "```json\n{\"overview\": \" Adds X. \", \"changes\": [{\"area\": \"auth\", \"summary\": \"s\", \"files\": [\"src/a.rs\", \"evil.rs\"], \"lines\": [\"src/a.rs:L1-L5\", \"src/a.rs:L7\", \"evil.rs:L1\", \"src/a.rs:Lx\", \"src/a.rs\"]}], \"review_focus\": [\"check a\"]}\n```";
        let a = parse_answer(text, &files()).unwrap();
        assert_eq!(a.overview, "Adds X.");
        assert_eq!(a.changes[0].files, vec!["src/a.rs"]);
        assert_eq!(a.changes[0].lines, vec!["src/a.rs:L1-L5", "src/a.rs:L7"]);
        assert_eq!(a.review_focus, vec!["check a"]);
    }

    #[test]
    fn line_refs_must_be_valid_and_inside_hunks() {
        let f = files();
        for ok in [
            "src/a.rs:L8",
            "src/a.rs:L5-L10",
            "src/a.rs:L30-50",
            "web/b.ts:L3",
            "web/b.ts:L1-L3",
        ] {
            assert!(is_line_ref(ok, &f), "{ok}");
        }
        for bad in [
            "src/a.rs:L0",
            "src/a.rs:L0-L3",
            "src/a.rs:L20-L10",
            "src/a.rs:L9",
            "src/a.rs:L9-L39",
            "web/b.ts:L4",
            "src/a.rs:L-3",
            "src/a.rs:L+3",
            "src/a.rs:L99999999999",
            "src/a.rs:3",
            "other.rs:L1",
        ] {
            assert!(!is_line_ref(bad, &f), "{bad}");
        }
    }

    #[test]
    fn json_errors_do_not_quote_the_answer() {
        let e = parse_answer(
            "{\"overview\": 5, \"changes\": \"sk-leak \\u001b[2J\"}",
            &files(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            e.starts_with("LLM answer is not the expected JSON (wrong fields or types"),
            "{e}"
        );
        assert!(!e.contains("sk-leak") && !e.contains('\u{1b}'), "{e}");
        let e = parse_answer("Sure! sk-leak", &files())
            .unwrap_err()
            .to_string();
        assert!(!e.contains("sk-leak") && !e.contains("Sure"), "{e}");
    }

    #[test]
    fn rejects_malformed_or_empty_answers() {
        for (text, msg) in [
            ("not json", "not the expected JSON"),
            ("{\"overview\": \"x\"}", "not the expected JSON"),
            ("{\"overview\": \" \", \"changes\": []}", "empty overview"),
            ("{\"overview\": \"x\", \"changes\": []}", "no changes"),
            (
                "{\"overview\": \"x\", \"changes\": [{\"area\": \"\", \"summary\": \"s\"}]}",
                "empty change area",
            ),
            (
                "{\"overview\": \"x\", \"changes\": [{\"area\": \"a\", \"summary\": \"s\"}], \"review_focus\": [\"\"]}",
                "empty review focus item",
            ),
        ] {
            let e = parse_answer(text, &files()).unwrap_err().to_string();
            assert!(e.contains(msg), "{text}: {e}");
        }
    }

    #[test]
    fn accepts_empty_or_missing_review_focus() {
        for focus in [", \"review_focus\": []", ""] {
            let text = format!(
                "{{\"overview\": \"o\", \"changes\": [{{\"area\": \"a\", \"summary\": \"s\", \"files\": [\"src/a.rs\"], \"lines\": [\"src/a.rs:L2\", \"evil.rs:L1\"]}}]{focus}}}"
            );
            let a = parse_answer(&text, &files()).unwrap();
            assert!(a.review_focus.is_empty(), "{text}");
            assert_eq!(a.changes[0].files, vec!["src/a.rs"]);
            assert_eq!(a.changes[0].lines, vec!["src/a.rs:L2"]);
        }
    }

    #[test]
    fn caps_long_answers() {
        let long = "x".repeat(5000);
        let changes: Vec<String> = (0..50)
            .map(|_| format!("{{\"area\": \"{long}\", \"summary\": \"s\"}}"))
            .collect();
        let text = format!(
            "{{\"overview\": \"o\", \"changes\": [{}], \"review_focus\": []}}",
            changes.join(",")
        );
        let a = parse_answer(&text, &files()).unwrap();
        assert_eq!(a.changes.len(), MAX_CHANGES);
        assert_eq!(a.changes[0].area.chars().count(), MAX_TEXT);
    }
}
