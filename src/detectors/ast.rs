//! Tree-sitter detector: public contract changes, control flow changes and deleted guards.

use std::collections::BTreeSet;

use tree_sitter::Node;

use super::{Detector, is_test_file};
use crate::cosmetic::is_cosmetic;
use crate::diff::{FileDiff, Hunk, LineKind, Side};
use crate::lang::{self, Lang};
use crate::signal::{Signal, code};

const NAME: &str = "ast";
const CONTRACT_WEIGHT: u32 = 50;
const GUARD_WEIGHT: u32 = 40;
const CONTROL_FLOW_WEIGHT: u32 = 25;
/// Maximum number of items named in one reason.
const MAX_NAMED: usize = 3;
const MAX_SNIPPET: usize = 60;

/// Finds semantic risk in Rust, TypeScript/JavaScript, Python and Go hunks.
/// Unsupported languages and cosmetic hunks give no signals.
pub struct AstDetector;

impl Detector for AstDetector {
    fn detect(&self, file: &FileDiff) -> Vec<Signal> {
        if is_test_file(file.path()) {
            return Vec::new();
        }
        let Some(lang) = Lang::from_path(file.path()) else {
            return Vec::new();
        };
        let rules = Rules::for_lang(lang);
        file.hunks
            .iter()
            .enumerate()
            .filter(|(_, h)| !is_cosmetic(h, file.path()))
            .flat_map(|(i, h)| analyze(h, lang, &rules).into_signals(i))
            .collect()
    }
}

/// A guard: a conditional that exits early, or an assertion.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Guard {
    /// Whole guard text without whitespace, for exact matching.
    key: String,
    /// How the guard stops execution (`return`, `throw`, `assert`, ...).
    role: &'static str,
    /// Short text for reasons.
    label: String,
}

/// What changed in one hunk.
#[derive(Default)]
struct Findings {
    contracts: BTreeSet<String>,
    control_flow: BTreeSet<&'static str>,
    removed_guards: Vec<Guard>,
    added_guards: Vec<Guard>,
}

impl Findings {
    fn into_signals(mut self, hunk: usize) -> Vec<Signal> {
        let mut signals = Vec::new();
        if !self.contracts.is_empty() {
            signals.push(Signal::file(
                NAME,
                CONTRACT_WEIGHT,
                format!(
                    "public contract/signature changed: {}",
                    list(&self.contracts)
                ),
            ));
        }
        let (deleted, modified) = match_guards(self.removed_guards, self.added_guards);
        if modified {
            self.control_flow.insert("guard condition");
        }
        if !deleted.is_empty() {
            signals.push(
                Signal::file(
                    NAME,
                    GUARD_WEIGHT,
                    format!("deleted guard/check: {}", list(&deleted)),
                )
                .hard(),
            );
        } else if !self.control_flow.is_empty() {
            signals.push(Signal::file(
                NAME,
                CONTROL_FLOW_WEIGHT,
                format!(
                    "altered control flow: {}",
                    self.control_flow
                        .iter()
                        .copied()
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
        }
        signals.into_iter().map(|s| s.in_hunk(hunk)).collect()
    }
}

/// Compare guards before and after the change.
///
/// Equal guards cancel out. A remaining removed guard pairs with a remaining
/// added guard of the same role (a modified guard). Removed guards left over
/// are deleted. Returns the labels of deleted guards and whether a guard was
/// modified.
fn match_guards(mut removed: Vec<Guard>, mut added: Vec<Guard>) -> (BTreeSet<String>, bool) {
    removed.retain(|r| match added.iter().position(|a| a.key == r.key) {
        Some(pos) => {
            added.remove(pos);
            false
        }
        None => true,
    });
    let mut modified = false;
    removed.retain(|r| match added.iter().position(|a| a.role == r.role) {
        Some(pos) => {
            added.remove(pos);
            modified = true;
            false
        }
        None => true,
    });
    (removed.into_iter().map(|g| g.label).collect(), modified)
}

fn list<S: AsRef<str>>(items: impl IntoIterator<Item = S>) -> String {
    let items: Vec<String> = items.into_iter().map(|s| code(s.as_ref())).collect();
    let mut out = items
        .iter()
        .take(MAX_NAMED)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if items.len() > MAX_NAMED {
        out.push_str(&format!(" (+{} more)", items.len() - MAX_NAMED));
    }
    out
}

fn analyze(hunk: &Hunk, lang: Lang, rules: &Rules) -> Findings {
    let changed: Vec<bool> = hunk
        .lines
        .iter()
        .map(|l| l.kind != LineKind::Context)
        .collect();
    let mut findings = Findings::default();
    for (side, removed) in [(hunk.old_side(), true), (hunk.new_side(), false)] {
        analyze_side(&side, &changed, lang, rules, removed, &mut findings);
    }
    findings
}

fn analyze_side(
    side: &Side,
    changed: &[bool],
    lang: Lang,
    rules: &Rules,
    removed: bool,
    f: &mut Findings,
) {
    if side.line_index.is_empty() {
        return;
    }
    let source = lang::dedent(&side.text);
    let Some(tree) = lang.parse(&source) else {
        return;
    };
    let side_changed = |from: usize, to: usize| (from..=to).any(|row| side.is_changed(row));
    for node in lang::nodes(&tree) {
        let start = node.start_position().row;
        if let Some(header_end) = (rules.public_item)(node, &source)
            && side_changed(start, header_end)
        {
            f.contracts.insert(snippet(node, &source));
        }
        if let Some(kind) = rules.control_flow.iter().find(|k| **k == node.kind())
            && side_changed(start, condition_end(node))
        {
            f.control_flow.insert(kind);
        }
        // A guard counts when any line of the hunk inside its span changed,
        // on either side, so that body-only edits are compared too.
        if let Some(role) = guard_role(node, &source, rules)
            && touches_change(node, side, changed)
        {
            let guards = if removed {
                &mut f.removed_guards
            } else {
                &mut f.added_guards
            };
            guards.push(Guard {
                key: lang::text(node, &source).split_whitespace().collect(),
                role,
                label: snippet(node, &source),
            });
        }
    }
}

/// Last row of the condition of a conditional or loop, else the first row.
fn condition_end(node: Node<'_>) -> usize {
    node.child_by_field_name("condition")
        .map_or(node.start_position().row, |c| c.end_position().row)
}

/// True if a changed hunk line (added or removed) lies inside the node span.
fn touches_change(node: Node<'_>, side: &Side, changed: &[bool]) -> bool {
    let last_row = side.line_index.len() - 1;
    let start = node.start_position().row.min(last_row);
    let end = node.end_position();
    let end = if end.column == 0 && end.row > start {
        end.row - 1
    } else {
        end.row
    }
    .min(last_row);
    let (from, to) = (side.line_index[start], side.line_index[end]);
    changed[from..=to].contains(&true)
}

/// The role of a guard node, or `None` if the node is not a guard.
fn guard_role(node: Node<'_>, source: &str, rules: &Rules) -> Option<&'static str> {
    if (rules.is_assertion)(node, source) {
        return Some("assert");
    }
    let body = if rules.conditionals.contains(&node.kind()) {
        node.child_by_field_name("consequence")?
    } else if node.kind() == "let_declaration" {
        // Rust `let ... else { return }`.
        node.child_by_field_name("alternative")?
    } else {
        return None;
    };
    lang::descendants_pruned(body, |n| CALLABLES.contains(&n.kind()))
        .into_iter()
        .find_map(|n| (rules.exit_role)(n, source))
}

/// Nodes that start a new function scope. An exit inside them (for example
/// `return` in a callback) does not leave the guarded code.
const CALLABLES: &[&str] = &[
    // Rust
    "closure_expression",
    "function_item",
    "async_block",
    // TypeScript / JavaScript
    "arrow_function",
    "function_expression",
    "function",
    "function_declaration",
    "generator_function",
    "generator_function_declaration",
    "method_definition",
    "class",
    "class_declaration",
    // Python
    "lambda",
    "function_definition",
    "class_definition",
    // Go
    "func_literal",
    "method_declaration",
];

/// First line of a node, with collapsed whitespace and limited length.
fn snippet(node: Node<'_>, source: &str) -> String {
    let first = lang::text(node, source).lines().next().unwrap_or("");
    let squashed = first.split_whitespace().collect::<Vec<_>>().join(" ");
    let squashed = squashed.trim_end_matches(['{', ':', ' ']).to_string();
    match squashed.char_indices().nth(MAX_SNIPPET) {
        Some((idx, _)) => format!("{}…", &squashed[..idx]),
        None => squashed,
    }
}

/// Language-specific node rules.
struct Rules {
    control_flow: &'static [&'static str],
    /// Conditional kinds that are guards when their consequence exits.
    conditionals: &'static [&'static str],
    /// The exit role of a node (`return`, `throw`, `panic`, ...), if any.
    exit_role: fn(Node<'_>, &str) -> Option<&'static str>,
    is_assertion: fn(Node<'_>, &str) -> bool,
    /// For a public item, the last row of its signature (header).
    public_item: fn(Node<'_>, &str) -> Option<usize>,
}

impl Rules {
    fn for_lang(lang: Lang) -> Self {
        match lang {
            Lang::Rust => Rules {
                control_flow: &[
                    "if_expression",
                    "match_expression",
                    "match_arm",
                    "for_expression",
                    "while_expression",
                    "loop_expression",
                    "return_expression",
                    "break_expression",
                    "continue_expression",
                    "try_expression",
                ],
                conditionals: &["if_expression"],
                exit_role: rust_exit,
                is_assertion: rust_assertion,
                public_item: rust_public,
            },
            Lang::TypeScript | Lang::Tsx => Rules {
                control_flow: &[
                    "if_statement",
                    "switch_statement",
                    "switch_case",
                    "for_statement",
                    "for_in_statement",
                    "while_statement",
                    "do_statement",
                    "return_statement",
                    "throw_statement",
                    "try_statement",
                    "catch_clause",
                    "break_statement",
                    "continue_statement",
                    "ternary_expression",
                ],
                conditionals: &["if_statement"],
                exit_role: ts_exit,
                is_assertion: |_, _| false,
                public_item: ts_public,
            },
            Lang::Python => Rules {
                control_flow: &[
                    "if_statement",
                    "elif_clause",
                    "for_statement",
                    "while_statement",
                    "try_statement",
                    "except_clause",
                    "raise_statement",
                    "return_statement",
                    "match_statement",
                    "case_clause",
                    "break_statement",
                    "continue_statement",
                    "conditional_expression",
                ],
                conditionals: &["if_statement", "elif_clause"],
                exit_role: python_exit,
                is_assertion: |n, _| n.kind() == "assert_statement",
                public_item: python_public,
            },
            Lang::Go => Rules {
                control_flow: &[
                    "if_statement",
                    "for_statement",
                    "expression_switch_statement",
                    "type_switch_statement",
                    "select_statement",
                    "expression_case",
                    "type_case",
                    "communication_case",
                    "return_statement",
                    "break_statement",
                    "continue_statement",
                    "goto_statement",
                    "defer_statement",
                ],
                conditionals: &["if_statement"],
                exit_role: go_exit,
                is_assertion: |_, _| false,
                public_item: go_public,
            },
        }
    }
}

/// Last row of the item header: the row of the last token before its body,
/// or the last row of the item when it has no body.
fn header_end(node: Node<'_>) -> usize {
    match node.child_by_field_name("body") {
        Some(body) => body
            .prev_sibling()
            .map_or(body.start_position().row, |p| p.end_position().row),
        None => node.end_position().row,
    }
}

fn whole(node: Node<'_>) -> usize {
    node.end_position().row
}

fn name_of<'s>(node: Node<'_>, source: &'s str) -> &'s str {
    node.child_by_field_name("name")
        .map_or("", |n| lang::text(n, source))
}

fn macro_name<'s>(node: Node<'_>, source: &'s str) -> &'s str {
    if node.kind() != "macro_invocation" {
        return "";
    }
    node.child_by_field_name("macro")
        .map_or("", |m| lang::text(m, source))
}

fn rust_assertion(node: Node<'_>, source: &str) -> bool {
    let name = macro_name(node, source);
    name.starts_with("assert") || name.starts_with("debug_assert") || name == "ensure"
}

fn rust_exit(node: Node<'_>, source: &str) -> Option<&'static str> {
    match node.kind() {
        "return_expression" => Some("return"),
        "break_expression" | "continue_expression" => Some("loop exit"),
        "macro_invocation" => match macro_name(node, source) {
            "panic" | "unreachable" | "unimplemented" | "todo" => Some("panic"),
            "bail" => Some("return"),
            _ => None,
        },
        _ => None,
    }
}

fn ts_exit(node: Node<'_>, source: &str) -> Option<&'static str> {
    match node.kind() {
        "return_statement" => Some("return"),
        "throw_statement" => Some("throw"),
        "break_statement" | "continue_statement" => Some("loop exit"),
        "call_expression" => node
            .child_by_field_name("function")
            .filter(|f| lang::text(*f, source) == "process.exit")
            .map(|_| "exit"),
        _ => None,
    }
}

fn python_exit(node: Node<'_>, source: &str) -> Option<&'static str> {
    match node.kind() {
        "return_statement" => Some("return"),
        "raise_statement" => Some("throw"),
        "break_statement" | "continue_statement" => Some("loop exit"),
        "call" => node
            .child_by_field_name("function")
            .filter(|f| matches!(lang::text(*f, source), "sys.exit" | "exit" | "abort"))
            .map(|_| "exit"),
        _ => None,
    }
}

fn go_exit(node: Node<'_>, source: &str) -> Option<&'static str> {
    match node.kind() {
        "return_statement" => Some("return"),
        "break_statement" | "continue_statement" | "goto_statement" => Some("loop exit"),
        "call_expression" => {
            let callee = node
                .child_by_field_name("function")
                .map_or("", |f| lang::text(f, source));
            match callee {
                "panic" | "log.Panic" | "log.Panicf" => Some("panic"),
                "os.Exit" | "log.Fatal" | "log.Fatalf" | "log.Fatalln" => Some("exit"),
                _ => None,
            }
        }
        _ => None,
    }
}

fn rust_public(node: Node<'_>, source: &str) -> Option<usize> {
    const HEADER_ONLY: [&str; 6] = [
        "function_item",
        "struct_item",
        "union_item",
        "impl_item",
        "mod_item",
        "function_signature_item",
    ];
    const WHOLE: [&str; 6] = [
        "enum_item",
        "trait_item",
        "type_item",
        "const_item",
        "static_item",
        "field_declaration",
    ];
    let kind = node.kind();
    if !HEADER_ONLY.contains(&kind) && !WHOLE.contains(&kind) {
        return None;
    }
    let mut cursor = node.walk();
    let is_pub = node
        .children(&mut cursor)
        .any(|c| c.kind() == "visibility_modifier" && lang::text(c, source) == "pub");
    if !is_pub {
        return None;
    }
    Some(if WHOLE.contains(&kind) {
        whole(node)
    } else {
        header_end(node)
    })
}

fn ts_public(node: Node<'_>, _source: &str) -> Option<usize> {
    if node.kind() != "export_statement" {
        return None;
    }
    let Some(decl) = node.child_by_field_name("declaration") else {
        return Some(whole(node));
    };
    match decl.kind() {
        "interface_declaration" | "enum_declaration" | "type_alias_declaration" => {
            Some(whole(node))
        }
        "function_declaration"
        | "generator_function_declaration"
        | "class_declaration"
        | "abstract_class_declaration" => Some(header_end(decl)),
        _ => Some(node.start_position().row),
    }
}

fn python_public(node: Node<'_>, source: &str) -> Option<usize> {
    if !matches!(node.kind(), "function_definition" | "class_definition") {
        return None;
    }
    let name = name_of(node, source);
    let dunder = name.starts_with("__") && name.ends_with("__");
    if name.starts_with('_') && !dunder {
        return None;
    }
    let mut parent = node.parent();
    while let Some(p) = parent {
        if p.kind() == "function_definition" {
            return None;
        }
        parent = p.parent();
    }
    Some(header_end(node))
}

fn go_public(node: Node<'_>, source: &str) -> Option<usize> {
    let end = match node.kind() {
        "function_declaration" | "method_declaration" => header_end(node),
        "type_spec" | "type_alias" => node.child_by_field_name("type").map_or(whole(node), |t| {
            if t.kind() == "struct_type" || t.kind() == "interface_type" {
                t.start_position().row
            } else {
                whole(node)
            }
        }),
        "const_spec" | "var_spec" | "field_declaration" | "method_elem" | "method_spec" => {
            whole(node)
        }
        _ => return None,
    };
    let exported = name_of(node, source)
        .chars()
        .next()
        .is_some_and(char::is_uppercase);
    exported.then_some(end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::parse;

    fn detect(path: &str, body: &str) -> Vec<Signal> {
        let diff = format!("--- a/{path}\n+++ b/{path}\n{body}");
        AstDetector.detect(&parse(&diff).unwrap()[0])
    }

    fn has(signals: &[Signal], prefix: &str) -> bool {
        signals.iter().any(|s| s.reason.starts_with(prefix))
    }

    // --- Rust ---

    #[test]
    fn rust_pub_signature_change() {
        let s = detect(
            "src/a.rs",
            "@@ -1,3 +1,3 @@\n-pub fn run(a: u32) -> u32 {\n+pub fn run(a: u64) -> u64 {\n     a + 1\n }\n",
        );
        assert!(
            has(
                &s,
                "public contract/signature changed: `pub fn run(a: u32) -> u32`, `pub fn run(a: u64) -> u64`"
            ),
            "{s:?}"
        );
        assert!(s.iter().all(|s| s.hunk == Some(0)));
    }

    #[test]
    fn rust_private_fn_is_not_contract() {
        let s = detect(
            "src/a.rs",
            "@@ -1 +1 @@\n-fn run(a: u32) {}\n+fn run(a: u64) {}\n",
        );
        assert!(!has(&s, "public contract"), "{s:?}");
    }

    #[test]
    fn rust_body_change_in_pub_fn_is_not_contract() {
        let s = detect(
            "src/a.rs",
            "@@ -1,3 +1,3 @@\n pub fn run() -> u32 {\n-    1\n+    2\n }\n",
        );
        assert!(s.is_empty(), "{s:?}");
    }

    #[test]
    fn rust_deleted_guard_is_hard() {
        let s = detect(
            "src/a.rs",
            "@@ -1,6 +1,3 @@\n fn check(x: u32) -> Result<(), E> {\n-    if x == 0 {\n-        return Err(E);\n-    }\n     Ok(())\n }\n",
        );
        let guard = s
            .iter()
            .find(|s| s.reason.starts_with("deleted guard"))
            .expect("guard");
        assert!(guard.hard);
        assert!(guard.reason.contains("if x == 0"));
    }

    #[test]
    fn rust_deleted_guard_without_fn_context() {
        let s = detect(
            "src/a.rs",
            "@@ -10,5 +10,2 @@\n     let a = load()?;\n-    if a.is_empty() {\n-        return Err(E);\n-    }\n     process(a)\n",
        );
        assert!(has(&s, "deleted guard"), "{s:?}");
    }

    #[test]
    fn rust_deleted_assert_is_guard() {
        let s = detect(
            "src/a.rs",
            "@@ -1,3 +1,2 @@\n fn f(x: u32) {\n-    assert!(x > 0);\n     g(x);\n",
        );
        assert!(has(&s, "deleted guard"), "{s:?}");
    }

    #[test]
    fn rust_changed_condition_is_control_flow() {
        let s = detect(
            "src/a.rs",
            "@@ -1,3 +1,3 @@\n fn f(x: u32) {\n-    if x > 0 { g() }\n+    if x >= 0 { g() }\n }\n",
        );
        let cf = s
            .iter()
            .find(|s| s.reason.starts_with("altered control flow"))
            .expect("cf");
        assert!(!cf.hard);
        assert_eq!(cf.weight, CONTROL_FLOW_WEIGHT);
        assert!(!has(&s, "deleted guard"));
    }

    #[test]
    fn rust_formatting_only_has_no_signals() {
        let s = detect(
            "src/a.rs",
            "@@ -1 +1,3 @@\n-pub fn run(a:u32)->u32{if a>0{1}else{0}}\n+pub fn run(a: u32) -> u32 {\n+    if a > 0 { 1 } else { 0 }\n+}\n",
        );
        assert!(s.is_empty(), "{s:?}");
    }

    // --- TypeScript / JavaScript ---

    #[test]
    fn ts_export_change() {
        let s = detect(
            "src/api.ts",
            "@@ -1,3 +1,3 @@\n-export function getUser(id: string): User {\n+export function getUser(id: number): User {\n   return db.get(id);\n }\n",
        );
        assert!(has(&s, "public contract"), "{s:?}");
    }

    #[test]
    fn ts_exported_interface_field_change() {
        let s = detect(
            "src/types.ts",
            "@@ -1,3 +1,3 @@\n export interface User {\n-  id: string;\n+  id: number;\n }\n",
        );
        assert!(has(&s, "public contract"), "{s:?}");
    }

    #[test]
    fn js_deleted_guard() {
        let s = detect(
            "src/a.js",
            "@@ -1,4 +1,3 @@\n function f(user) {\n-  if (!user) throw new Error('no user');\n   return user.name;\n }\n",
        );
        assert!(has(&s, "deleted guard"), "{s:?}");
    }

    #[test]
    fn ts_loop_change_is_control_flow() {
        let s = detect(
            "src/a.ts",
            "@@ -1,3 +1,3 @@\n function f(xs: number[]) {\n-  for (const x of xs) g(x);\n+  for (const x of xs.slice(1)) g(x);\n }\n",
        );
        assert!(has(&s, "altered control flow"), "{s:?}");
    }

    // --- Python ---

    #[test]
    fn python_public_def_change() {
        let s = detect(
            "app/svc.py",
            "@@ -1,2 +1,2 @@\n-def handle(req):\n+def handle(req, ctx):\n     return req\n",
        );
        assert!(has(&s, "public contract"), "{s:?}");
    }

    #[test]
    fn python_private_def_is_not_contract() {
        let s = detect(
            "app/svc.py",
            "@@ -1,2 +1,2 @@\n-def _handle(req):\n+def _handle(req, ctx):\n     return req\n",
        );
        assert!(!has(&s, "public contract"), "{s:?}");
    }

    #[test]
    fn python_indented_deleted_guard() {
        let s = detect(
            "app/svc.py",
            "@@ -10,4 +10,2 @@\n     def handle(self, req):\n-        if req is None:\n-            raise ValueError()\n         return req\n",
        );
        assert!(has(&s, "deleted guard"), "{s:?}");
    }

    #[test]
    fn python_return_change_is_control_flow() {
        let s = detect(
            "app/svc.py",
            "@@ -1,2 +1,2 @@\n def _f(x):\n-    return x\n+    return x + 1\n",
        );
        assert!(has(&s, "altered control flow"), "{s:?}");
    }

    // --- Go ---

    #[test]
    fn go_exported_func_change() {
        let s = detect(
            "pkg/a.go",
            "@@ -1,3 +1,3 @@\n-func Serve(addr string) error {\n+func Serve(addr string, tls bool) error {\n \treturn nil\n }\n",
        );
        assert!(has(&s, "public contract"), "{s:?}");
    }

    #[test]
    fn go_unexported_func_is_not_contract() {
        let s = detect(
            "pkg/a.go",
            "@@ -1,3 +1,3 @@\n-func serve(addr string) error {\n+func serve(addr string, tls bool) error {\n \treturn nil\n }\n",
        );
        assert!(!has(&s, "public contract"), "{s:?}");
    }

    #[test]
    fn go_deleted_err_check() {
        let s = detect(
            "pkg/a.go",
            "@@ -1,6 +1,3 @@\n func f() error {\n \terr := g()\n-\tif err != nil {\n-\t\treturn err\n-\t}\n \treturn nil\n",
        );
        assert!(has(&s, "deleted guard"), "{s:?}");
    }

    #[test]
    fn go_exported_struct_field_change() {
        let s = detect(
            "pkg/a.go",
            "@@ -1,3 +1,3 @@\n type Config struct {\n-\tPort int\n+\tPort string\n }\n",
        );
        assert!(has(&s, "public contract"), "{s:?}");
    }

    // --- Fallback ---

    #[test]
    fn unsupported_language_gives_no_signals() {
        assert!(detect("a.rb", "@@ -1 +1 @@\n-if x\n+if y\n").is_empty());
    }

    #[test]
    fn unparseable_snippet_does_not_panic() {
        let _ = detect("a.rs", "@@ -1 +1 @@\n-}}}((( fn\n+))) {{{ pub\n");
    }

    #[test]
    fn guard_replaced_by_unrelated_if_is_still_deleted() {
        let s = detect(
            "src/a.rs",
            "@@ -1,6 +1,6 @@\n fn f(user: &User) -> Result<(), E> {\n-    if !user.is_admin() {\n-        return Err(E::Forbidden);\n-    }\n+    if debug() {\n+        log(\"called\");\n+    }\n     Ok(())\n }\n",
        );
        let guard = s
            .iter()
            .find(|s| s.reason.starts_with("deleted guard"))
            .unwrap_or_else(|| panic!("{s:?}"));
        assert!(guard.hard);
        assert!(guard.reason.contains("if !user.is_admin()"));
    }

    #[test]
    fn ts_throw_guard_replaced_by_logging_if_is_deleted() {
        let s = detect(
            "src/a.ts",
            "@@ -1,3 +1,3 @@\n function f(user: User) {\n-  if (!user.isAdmin) throw new Error('forbidden');\n+  if (verbose) console.log('called');\n   return user.name;\n",
        );
        assert!(has(&s, "deleted guard"), "{s:?}");
    }

    #[test]
    fn guard_body_losing_its_exit_is_deleted() {
        let s = detect(
            "pkg/a.go",
            "@@ -1,5 +1,5 @@\n func f() error {\n \tif err := g(); err != nil {\n-\t\treturn err\n+\t\tlog.Println(err)\n \t}\n \treturn nil\n",
        );
        assert!(has(&s, "deleted guard"), "{s:?}");
    }

    #[test]
    fn guard_body_edit_that_keeps_exit_is_not_deleted() {
        let s = detect(
            "pkg/a.go",
            "@@ -1,6 +1,5 @@\n func f() error {\n \tif err := g(); err != nil {\n-\t\tlog.Println(err)\n \t\treturn err\n \t}\n \treturn nil\n",
        );
        assert!(!has(&s, "deleted guard"), "{s:?}");
    }

    #[test]
    fn changed_guard_condition_is_control_flow_not_deleted() {
        let s = detect(
            "app/svc.py",
            "@@ -1,3 +1,3 @@\n def _f(x):\n-    if x is None:\n+    if not x:\n         raise ValueError()\n",
        );
        assert!(has(&s, "altered control flow: guard condition"), "{s:?}");
        assert!(!has(&s, "deleted guard"), "{s:?}");
    }

    #[test]
    fn python_multiline_condition_change_is_control_flow() {
        let s = detect(
            "app/svc.py",
            "@@ -1,5 +1,5 @@\n def _f(user, x):\n     if (user.active and\n-            x > 0):\n+            x >= 0):\n         notify(user)\n     return x\n",
        );
        assert!(has(&s, "altered control flow: if_statement"), "{s:?}");
    }

    #[test]
    fn python_multiline_guard_condition_weakened() {
        let s = detect(
            "app/svc.py",
            "@@ -1,5 +1,4 @@\n def _f(user):\n     if (not user.active or\n-            not user.is_admin):\n+            False):\n         raise PermissionError()\n-    return 1\n",
        );
        assert!(has(&s, "altered control flow"), "{s:?}");
    }

    #[test]
    fn return_inside_callback_is_not_a_guard_exit() {
        let cases = [
            (
                "src/a.ts",
                "@@ -1,4 +1,4 @@\n function f() {\n-  if (!authorized()) { return; }\n+  if (!authorized()) { audit(() => { return; }); }\n   run();\n }\n",
            ),
            (
                "src/a.js",
                "@@ -1,4 +1,4 @@\n function f() {\n-  if (!authorized()) { return; }\n+  if (!authorized()) { audit(function () { return; }); }\n   run();\n }\n",
            ),
            (
                "src/a.rs",
                "@@ -1,3 +1,3 @@\n fn f() {\n-    if !authorized() { return; }\n+    if !authorized() { audit(|| { return; }); }\n }\n",
            ),
            (
                "pkg/a.go",
                "@@ -1,3 +1,3 @@\n func f() {\n-\tif !authorized() { return }\n+\tif !authorized() { audit(func() { return }) }\n }\n",
            ),
            (
                "app/a.py",
                "@@ -1,4 +1,6 @@\n def _f():\n-    if not authorized():\n-        return\n+    if not authorized():\n+        def cb():\n+            return\n+        audit(cb)\n     run()\n",
            ),
        ];
        for (path, body) in cases {
            let s = detect(path, body);
            let guard = s
                .iter()
                .find(|s| s.reason.starts_with("deleted guard"))
                .unwrap_or_else(|| panic!("{path}: {s:?}"));
            assert!(guard.hard, "{path}");
        }
    }

    #[test]
    fn match_guards_pairs_by_key_then_role() {
        let g = |key: &str, role| Guard {
            key: key.into(),
            role,
            label: key.into(),
        };
        let (deleted, modified) = match_guards(
            vec![g("a", "return"), g("b", "throw"), g("c", "return")],
            vec![g("a", "return"), g("z", "return")],
        );
        assert_eq!(deleted.into_iter().collect::<Vec<_>>(), vec!["b"]);
        assert!(modified);
    }

    #[test]
    fn skips_test_files() {
        let cases = [
            (
                "config/env_test.go",
                "@@ -0,0 +1,5 @@\n+func TestGetOptionalEnvBool(t *testing.T) {\n+\tif true {\n+\t\treturn\n+\t}\n+}\n",
            ),
            (
                "src/auth.test.ts",
                "@@ -1,4 +1,3 @@\n export function helper() {\n-  if (!ok) { throw new Error(); }\n   return 1;\n }\n",
            ),
            (
                "app/test_billing.py",
                "@@ -1,3 +1,2 @@\n def test_charge():\n-    assert charge(1) == 1\n     pass\n",
            ),
            (
                "tests/integration.rs",
                "@@ -1,3 +1,2 @@\n pub fn helper() {\n-    assert!(true);\n }\n",
            ),
            (
                "src/llm/tests.rs",
                "@@ -1,3 +1,2 @@\n pub fn helper() {\n-    if ok { return; }\n }\n",
            ),
        ];
        for (path, body) in cases {
            assert!(
                detect(path, body).is_empty(),
                "expected no AST signals for {path}"
            );
        }
    }
}
