//! Rust test items found with Tree-sitter: `#[test]`-like functions and
//! `#[cfg(test)]` items. Comments and strings never count.

use tree_sitter::Node;

use crate::lang::{self, Lang};

/// A test item and the rows it spans, from its first attribute to its end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestItem {
    pub first_row: usize,
    pub last_row: usize,
    /// Function name for a test function; `None` for a `#[cfg(test)]` item.
    pub name: Option<String>,
}

impl TestItem {
    pub fn spans(&self, row: usize) -> bool {
        (self.first_row..=self.last_row).contains(&row)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Attr {
    TestFn,
    CfgTest,
    Other,
}

/// All test items in Rust source. Partial snippets are parsed with error
/// recovery; braces left open at the end of a snippet are closed first, so
/// rows inside an unfinished `mod tests {` still belong to it.
pub fn test_items(source: &str) -> Vec<TestItem> {
    let open = source.matches('{').count();
    let closed = source.matches('}').count();
    let mut source = source.to_string();
    for _ in closed..open {
        source.push_str("}\n");
    }
    let source = source.as_str();
    let Some(tree) = Lang::Rust.parse(source) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for node in lang::nodes(&tree) {
        if node.kind() != "attribute_item" {
            continue;
        }
        let kind = classify(lang::text(node, source));
        if kind == Attr::Other {
            continue;
        }
        let Some(item) = annotated_item(node) else {
            continue;
        };
        let name = match (kind, item.kind()) {
            (Attr::TestFn, "function_item") => item
                .child_by_field_name("name")
                .map(|n| lang::text(n, source).to_string()),
            (Attr::CfgTest, _) => None,
            _ => continue,
        };
        out.push(TestItem {
            first_row: node.start_position().row,
            last_row: item.end_position().row,
            name,
        });
    }
    out
}

/// The item after an attribute, skipping further attributes and comments.
fn annotated_item(attr: Node<'_>) -> Option<Node<'_>> {
    let mut next = attr.next_named_sibling();
    while let Some(n) = next {
        if !matches!(
            n.kind(),
            "attribute_item" | "line_comment" | "block_comment"
        ) {
            return Some(n);
        }
        next = n.next_named_sibling();
    }
    None
}

fn classify(attr: &str) -> Attr {
    let compact: String = attr.chars().filter(|c| !c.is_whitespace()).collect();
    let inner = compact
        .strip_prefix("#[")
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or("");
    let path = inner.split(['(', '=']).next().unwrap_or("");
    if path == "test" || path.ends_with("::test") {
        Attr::TestFn
    } else if inner == "cfg(test)" || inner.starts_with("cfg(all(test,") {
        Attr::CfgTest
    } else {
        Attr::Other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_test_functions_and_cfg_test_items() {
        let src = "fn a() {}\n#[test]\nfn one() {}\n#[tokio::test]\n// note\nasync fn two() {}\n#[cfg(test)]\nmod tests {\n    fn helper() {}\n}\n";
        let items = test_items(src);
        assert_eq!(
            items,
            vec![
                TestItem {
                    first_row: 1,
                    last_row: 2,
                    name: Some("one".into())
                },
                TestItem {
                    first_row: 3,
                    last_row: 5,
                    name: Some("two".into())
                },
                TestItem {
                    first_row: 6,
                    last_row: 9,
                    name: None
                },
            ]
        );
    }

    #[test]
    fn comments_and_strings_are_not_tests() {
        let src = "// #[cfg(test)]\n/* #[test] */\nfn a() { let s = \"#[test] fn x() {}\"; }\n#[cfg(not(test))]\nmod real {}\n#[derive(Debug)]\nstruct S;\n";
        assert!(test_items(src).is_empty());
    }

    #[test]
    fn partial_snippet_inside_test_module() {
        let src =
            "#[cfg(test)]\nmod tests {\n    use super::*;\n    fn helper() -> u32 {\n        2\n";
        let items = test_items(src);
        assert_eq!(items.len(), 1, "{items:?}");
        assert!(items[0].spans(4));
    }
}
