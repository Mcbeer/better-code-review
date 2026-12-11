//! CODEOWNERS: boost files that match an owned, specific pattern.

use std::fs;
use std::path::Path;

use super::Detector;
use crate::diff::FileDiff;
use crate::signal::{Signal, code};

const NAME: &str = "codeowners";
const WEIGHT: u32 = 15;
const LOCATIONS: [&str; 3] = [".github/CODEOWNERS", "CODEOWNERS", "docs/CODEOWNERS"];

struct Rule {
    pattern: String,
    owners: Vec<String>,
}

/// Adds weight when a changed path has explicit owners.
/// Catch-all patterns (`*`, `**`) do not count, because they match everything.
pub struct CodeownersDetector {
    rules: Vec<Rule>,
}

impl CodeownersDetector {
    /// Load the first CODEOWNERS file found in the repo. `None` if there is none.
    pub fn load(root: &Path) -> Option<Self> {
        LOCATIONS
            .iter()
            .find_map(|loc| fs::read_to_string(root.join(loc)).ok())
            .map(|content| Self::parse(&content))
    }

    pub fn parse(content: &str) -> Self {
        let rules = content
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .filter_map(|l| {
                let mut parts = l.split_whitespace();
                let pattern = parts.next()?.to_string();
                let owners = parts
                    .take_while(|p| !p.starts_with('#'))
                    .map(str::to_string);
                Some(Rule {
                    pattern,
                    owners: owners.collect(),
                })
            })
            .collect();
        Self { rules }
    }

    /// The last matching rule wins, as in GitHub.
    fn owner_rule(&self, path: &str) -> Option<&Rule> {
        self.rules.iter().rev().find(|r| matches(&r.pattern, path))
    }
}

impl Detector for CodeownersDetector {
    fn detect(&self, file: &FileDiff) -> Vec<Signal> {
        let Some(rule) = self.owner_rule(file.path()) else {
            return Vec::new();
        };
        if rule.owners.is_empty() || is_catch_all(&rule.pattern) {
            return Vec::new();
        }
        vec![Signal::file(
            NAME,
            WEIGHT,
            format!(
                "owned path {} ({})",
                code(&rule.pattern),
                rule.owners
                    .iter()
                    .map(|o| code(o))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )]
    }
}

fn is_catch_all(pattern: &str) -> bool {
    matches!(pattern.trim_start_matches('/'), "*" | "**" | "**/*")
}

/// Match a CODEOWNERS pattern against a repo-relative path.
///
/// A pattern whose last segment is literal also matches everything under that
/// directory. A last segment with a wildcard (`docs/*`) matches direct
/// children only, as in GitHub.
fn matches(pattern: &str, path: &str) -> bool {
    let anchored = pattern.starts_with('/') || pattern.trim_end_matches('/').contains('/');
    let dir_only = pattern.ends_with('/');
    let pattern = pattern.trim_matches('/');
    let mut pat: Vec<&str> = pattern.split('/').collect();
    if !anchored {
        pat.insert(0, "**");
    }
    let segments: Vec<&str> = path.split('/').collect();
    let last = pat.last().copied().unwrap_or("");
    let wildcard_last = last != "**" && last.contains(['*', '?']);
    let ends = prefix_matches(&pat, &segments);
    let n = segments.len();
    if dir_only {
        (1..n).any(|k| ends[k])
    } else if wildcard_last {
        ends[n]
    } else {
        (1..=n).any(|k| ends[k])
    }
}

/// `result[k]` is true when the whole pattern matches `segs[..k]`.
/// Dynamic programming: O(pattern segments × path segments).
fn prefix_matches(pat: &[&str], segs: &[&str]) -> Vec<bool> {
    let mut row = vec![false; segs.len() + 1];
    row[0] = true;
    for p in pat {
        let mut next = vec![false; segs.len() + 1];
        for j in 0..=segs.len() {
            next[j] = if *p == "**" {
                row[j] || (j > 0 && next[j - 1])
            } else {
                j > 0 && row[j - 1] && glob(p, segs[j - 1])
            };
        }
        row = next;
    }
    row
}

/// Match one segment with `*` and `?` wildcards. Iterative, O(pattern × text).
fn glob(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some((s, mark)) = star {
            star = Some((s, mark + 1));
            pi = s + 1;
            ti = mark + 1;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::parse;

    const CODEOWNERS: &str = "\
# comment
*            @everyone
/src/billing/ @payments-team
*.sql        @dba # trailing comment
docs/        @docs
/src/billing/README.md
";

    fn detect(path: &str) -> Vec<Signal> {
        let file = parse(&format!(
            "--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-a\n+b\n"
        ))
        .unwrap()
        .remove(0);
        CodeownersDetector::parse(CODEOWNERS).detect(&file)
    }

    #[test]
    fn boosts_owned_paths() {
        let s = detect("src/billing/charge.rs");
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].weight, WEIGHT);
        assert!(s[0].reason.contains("@payments-team"));
        assert!(detect("db/001.sql")[0].reason.contains("@dba"));
        assert!(detect("x/docs/guide.md")[0].reason.contains("@docs"));
    }

    #[test]
    fn catch_all_does_not_boost() {
        assert!(detect("src/other.rs").is_empty());
    }

    #[test]
    fn last_rule_wins_and_no_owner_clears() {
        assert!(detect("src/billing/README.md").is_empty());
    }

    #[test]
    fn pattern_matching() {
        assert!(matches("/src/", "src/a/b.rs"));
        assert!(!matches("/src/", "lib/src/a.rs"));
        assert!(matches("src/", "lib/src/a.rs"));
        assert!(matches("*.rs", "a/b/c.rs"));
        assert!(matches("/a/**/z.rs", "a/b/c/z.rs"));
        assert!(matches("a/b", "a/b/c"));
        assert!(!matches("a/b", "x/a/b"));
        assert!(matches("file?.txt", "dir/file1.txt"));
        assert!(matches("/docs/**", "docs/a/b/c.md"));
        assert!(matches("**/logs", "x/y/logs/today.txt"));
    }

    #[test]
    fn star_is_a_wildcard_even_when_text_has_a_star() {
        assert!(glob("foo*bar", "foo*xyzbar"));
        assert!(glob("*", "*"));
        assert!(glob("a*", "a*b"));
        assert!(!glob("foo*bar", "foo*xyz"));
    }

    #[test]
    fn wildcard_last_segment_matches_direct_children_only() {
        assert!(matches("docs/*", "docs/getting-started.md"));
        assert!(!matches("docs/*", "docs/build-app/troubleshooting.md"));
        assert!(!matches("/src/*.rs", "src/nested/a.rs"));
        assert!(matches("/src/*.rs", "src/a.rs"));
    }

    #[test]
    fn pathological_patterns_finish_fast() {
        let start = std::time::Instant::now();
        let text = "a".repeat(5_000);
        assert!(glob(&"a*".repeat(200), &text));
        assert!(!glob(&format!("{}b", "a*".repeat(200)), &text));
        let deep = vec!["d"; 300].join("/");
        let pattern = format!("/{}x", "**/".repeat(100));
        assert!(!matches(&pattern, &deep));
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn load_returns_none_without_file() {
        assert!(CodeownersDetector::load(Path::new("/nonexistent-dir-bcr")).is_none());
    }
}
