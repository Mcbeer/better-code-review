//! Source language detection and Tree-sitter parsing.

use tree_sitter::{Node, Parser, Tree};

/// Languages with Tree-sitter support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Rust,
    TypeScript,
    /// TSX grammar, also used for JavaScript and JSX.
    Tsx,
    Python,
    Go,
}

impl Lang {
    /// Detect the language from a file path. Returns `None` for unsupported files.
    pub fn from_path(path: &str) -> Option<Self> {
        let ext = path.rsplit_once('.')?.1;
        match ext {
            "rs" => Some(Lang::Rust),
            "ts" | "mts" | "cts" => Some(Lang::TypeScript),
            "tsx" | "js" | "jsx" | "mjs" | "cjs" => Some(Lang::Tsx),
            "py" | "pyi" => Some(Lang::Python),
            "go" => Some(Lang::Go),
            _ => None,
        }
    }

    fn grammar(self) -> tree_sitter::Language {
        match self {
            Lang::Rust => tree_sitter_rust::LANGUAGE.into(),
            Lang::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Lang::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Lang::Python => tree_sitter_python::LANGUAGE.into(),
            Lang::Go => tree_sitter_go::LANGUAGE.into(),
        }
    }

    /// Parse source text. Tree-sitter is error tolerant, so partial snippets
    /// still give a tree. Returns `None` only if the parser fails.
    pub fn parse(self, source: &str) -> Option<Tree> {
        let mut parser = Parser::new();
        parser.set_language(&self.grammar()).ok()?;
        parser.parse(source, None)
    }
}

/// All nodes of a tree in pre-order.
pub fn nodes(tree: &Tree) -> Vec<Node<'_>> {
    descendants(tree.root_node())
}

/// A node and all its descendants in pre-order.
pub fn descendants(node: Node<'_>) -> Vec<Node<'_>> {
    descendants_pruned(node, |_| false)
}

/// Like [`descendants`], but does not walk into nodes (other than `node`)
/// for which `prune` is true. Pruned nodes themselves are included.
pub fn descendants_pruned<'t>(node: Node<'t>, prune: impl Fn(Node<'t>) -> bool) -> Vec<Node<'t>> {
    let mut out = Vec::new();
    let mut cursor = node.walk();
    loop {
        let current = cursor.node();
        out.push(current);
        let descend = current == node || !prune(current);
        if (descend && cursor.goto_first_child()) || cursor.goto_next_sibling() {
            continue;
        }
        loop {
            if !cursor.goto_parent() {
                return out;
            }
            if cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

/// Text of the code tokens (leaf nodes without comments), in order.
pub fn code_tokens<'s>(tree: &Tree, source: &'s str) -> Vec<&'s str> {
    nodes(tree)
        .into_iter()
        .filter(|n| n.child_count() == 0 && !in_comment(*n))
        .filter_map(|n| n.utf8_text(source.as_bytes()).ok())
        .filter(|t| !t.is_empty())
        .collect()
}

fn in_comment(node: Node<'_>) -> bool {
    let mut current = Some(node);
    while let Some(n) = current {
        if n.kind().contains("comment") {
            return true;
        }
        current = n.parent();
    }
    false
}

/// Text of a node, or an empty string.
pub fn text<'s>(node: Node<'_>, source: &'s str) -> &'s str {
    node.utf8_text(source.as_bytes()).unwrap_or("")
}

/// Remove the common leading indentation, so that indented snippets parse.
/// Rows stay the same.
pub fn dedent(text: &str) -> String {
    let indent = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    text.lines()
        .map(|l| l.get(indent..).unwrap_or(l.trim_start()))
        .fold(String::new(), |mut out, l| {
            out.push_str(l);
            out.push('\n');
            out
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_languages() {
        assert_eq!(Lang::from_path("src/a.rs"), Some(Lang::Rust));
        assert_eq!(Lang::from_path("a/b.ts"), Some(Lang::TypeScript));
        assert_eq!(Lang::from_path("a/b.jsx"), Some(Lang::Tsx));
        assert_eq!(Lang::from_path("x.py"), Some(Lang::Python));
        assert_eq!(Lang::from_path("main.go"), Some(Lang::Go));
        assert_eq!(Lang::from_path("README.md"), None);
        assert_eq!(Lang::from_path("Makefile"), None);
    }

    #[test]
    fn tokens_skip_comments_and_whitespace() {
        let a = "fn f() { 1 } // hi\n";
        let b = "fn f() {\n    1\n}\n/* other */\n";
        let ta = Lang::Rust.parse(a).unwrap();
        let tb = Lang::Rust.parse(b).unwrap();
        assert_eq!(code_tokens(&ta, a), code_tokens(&tb, b));
    }

    #[test]
    fn dedent_keeps_rows() {
        assert_eq!(dedent("    a\n\n      b\n"), "a\n\n  b\n");
    }

    #[test]
    fn parses_every_language() {
        for (lang, src) in [
            (Lang::Rust, "fn a() {}"),
            (Lang::TypeScript, "let a: number = 1;"),
            (Lang::Tsx, "const a = <div/>;"),
            (Lang::Python, "def a():\n    pass\n"),
            (Lang::Go, "package a\nfunc A() {}\n"),
        ] {
            let tree = lang.parse(src).unwrap();
            assert!(!tree.root_node().has_error(), "{lang:?}");
        }
    }
}
