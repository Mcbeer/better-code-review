//! Detection of cosmetic hunks: whitespace, formatting or comment-only changes.

use crate::diff::Hunk;
use crate::lang::{self, Lang};

/// True when a hunk changes only whitespace, formatting or comments.
pub fn is_cosmetic(hunk: &Hunk, path: &str) -> bool {
    match Lang::from_path(path) {
        Some(lang) => ast_equivalent(hunk, lang).unwrap_or_else(|| text_equivalent(hunk)),
        None => text_equivalent(hunk),
    }
}

/// Compare the code tokens of both sides. `None` if a side cannot be parsed.
fn ast_equivalent(hunk: &Hunk, lang: Lang) -> Option<bool> {
    let old = hunk.old_side().text;
    let new = hunk.new_side().text;
    let old_tree = lang.parse(&old)?;
    let new_tree = lang.parse(&new)?;
    let same_tokens = lang::code_tokens(&old_tree, &old) == lang::code_tokens(&new_tree, &new);
    // Indentation is part of the syntax in Python.
    let same_layout = lang != Lang::Python || python_indents(&old) == python_indents(&new);
    Some(same_tokens && same_layout)
}

fn python_indents(source: &str) -> Vec<usize> {
    source
        .lines()
        .filter(|l| {
            let t = l.trim_start();
            !t.is_empty() && !t.starts_with('#')
        })
        .map(|l| l.len() - l.trim_start().len())
        .collect()
}

/// Language-agnostic fallback: compare changed lines without whitespace and comment lines.
fn text_equivalent(hunk: &Hunk) -> bool {
    squash(hunk.removed()) == squash(hunk.added())
}

fn squash<'a>(lines: impl Iterator<Item = &'a str>) -> String {
    lines
        .filter(|l| !is_comment_line(l))
        .flat_map(|l| l.chars().filter(|c| !c.is_whitespace()))
        .collect()
}

fn is_comment_line(line: &str) -> bool {
    const PREFIXES: [&str; 6] = ["//", "#", "/*", "*", "--", "<!--"];
    let t = line.trim_start();
    PREFIXES.iter().any(|p| t.starts_with(p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::parse;

    fn hunk(path: &str, body: &str) -> (Hunk, String) {
        let diff = format!("--- a/{path}\n+++ b/{path}\n{body}");
        let mut files = parse(&diff).unwrap();
        (files.remove(0).hunks.remove(0), path.to_string())
    }

    #[test]
    fn rust_reformat_is_cosmetic() {
        let (h, p) = hunk(
            "a.rs",
            "@@ -1,1 +1,3 @@\n-fn f() { g(1,2) }\n+fn f() {\n+    g(1, 2)\n+}\n",
        );
        assert!(is_cosmetic(&h, &p));
    }

    #[test]
    fn comment_change_is_cosmetic() {
        let (h, p) = hunk(
            "a.ts",
            "@@ -1,2 +1,2 @@\n-// old note\n+// new note\n const a = 1;\n",
        );
        assert!(is_cosmetic(&h, &p));
    }

    #[test]
    fn code_change_is_not_cosmetic() {
        let (h, p) = hunk("a.go", "@@ -1 +1 @@\n-x := 1\n+x := 2\n");
        assert!(!is_cosmetic(&h, &p));
    }

    #[test]
    fn python_reindent_is_not_cosmetic() {
        let (h, p) = hunk(
            "a.py",
            "@@ -1,3 +1,3 @@\n if x:\n     a()\n-    b()\n+b()\n",
        );
        assert!(!is_cosmetic(&h, &p));
    }

    #[test]
    fn unsupported_language_uses_text_fallback() {
        let (h, p) = hunk("a.rb", "@@ -1 +1,2 @@\n-x = 1\n+x  =  1\n+# note\n");
        assert!(is_cosmetic(&h, &p));
        let (h, p) = hunk("a.rb", "@@ -1 +1 @@\n-x = 1\n+x = 3\n");
        assert!(!is_cosmetic(&h, &p));
    }
}
