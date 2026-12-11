//! Tree-sitter structure for Rust, TypeScript/JavaScript, Python and Go.

use std::ops::RangeInclusive;

use tree_sitter::Node;

use super::{Complexity, Declaration, Structure};
use crate::diff::Side;
use crate::lang::{self, Lang};

/// Points for one decision point, plus points for each nesting level.
const DECISION_POINTS: u32 = 3;
const NESTING_POINTS: u32 = 2;

/// Branches, loops, arms and handlers.
const DECISIONS: &[&str] = &[
    // Rust
    "if_expression",
    "match_arm",
    "for_expression",
    "while_expression",
    "loop_expression",
    // TypeScript / JavaScript, Go, Python
    "if_statement",
    "for_statement",
    "for_in_statement",
    "while_statement",
    "do_statement",
    "switch_case",
    "catch_clause",
    "ternary_expression",
    "elif_clause",
    "except_clause",
    "case_clause",
    "conditional_expression",
    "expression_case",
    "type_case",
    "communication_case",
];

/// Binary operators that add a decision.
const LOGICAL_OPERATORS: &[&str] = &["&&", "||", "??", "and", "or"];

/// Constructs whose body block adds a nesting level.
const NESTING_OWNERS: &[&str] = &[
    "if_expression",
    "else_clause",
    "match_arm",
    "for_expression",
    "while_expression",
    "loop_expression",
    "if_statement",
    "elif_clause",
    "for_statement",
    "for_in_statement",
    "while_statement",
    "do_statement",
    "try_statement",
    "catch_clause",
    "finally_clause",
    "except_clause",
    "case_clause",
];

/// Body blocks of nesting constructs.
const BLOCKS: &[&str] = &["block", "statement_block"];

/// Case bodies without a block node: their content is one level deeper.
const CASES: &[&str] = &[
    "switch_case",
    "switch_default",
    "expression_case",
    "type_case",
    "communication_case",
    "default_case",
];

/// Functions, methods, types, traits, interfaces and modules.
const DECLARATIONS: &[&str] = &[
    // Rust
    "function_item",
    "function_signature_item",
    "struct_item",
    "enum_item",
    "union_item",
    "trait_item",
    "impl_item",
    "mod_item",
    "type_item",
    // TypeScript / JavaScript (and Go `function_declaration`)
    "function_declaration",
    "generator_function_declaration",
    "class_declaration",
    "abstract_class_declaration",
    "interface_declaration",
    "enum_declaration",
    "type_alias_declaration",
    "method_definition",
    "method_signature",
    // Python
    "function_definition",
    "class_definition",
    // Go
    "method_declaration",
    "type_spec",
];

pub(super) struct Syntax(pub Lang);

impl Structure for Syntax {
    fn complexity(&self, side: &Side) -> Complexity {
        let mut out = Complexity::default();
        let Some(source) = source(side) else {
            return out;
        };
        let Some(tree) = self.0.parse(&source) else {
            return out;
        };
        for node in lang::nodes(&tree) {
            if is_decision(node, &source)
                && header_rows(node)
                    .into_iter()
                    .flatten()
                    .any(|row| side.is_changed(row))
            {
                let depth = nesting(node);
                out.items += 1;
                out.points += DECISION_POINTS + NESTING_POINTS * depth;
                out.max_depth = out.max_depth.max(depth);
            }
        }
        out
    }

    fn declarations(&self, side: &Side) -> Vec<Declaration> {
        let Some(source) = source(side) else {
            return Vec::new();
        };
        let Some(tree) = self.0.parse(&source) else {
            return Vec::new();
        };
        lang::nodes(&tree)
            .into_iter()
            .filter_map(|node| {
                declaration_key(node, &source).map(|key| Declaration {
                    key,
                    changed: side.is_changed(node.start_position().row),
                })
            })
            .collect()
    }

    fn complexity_unit(&self) -> &'static str {
        "decision point"
    }

    fn declaration_unit(&self) -> &'static str {
        "new declaration"
    }
}

fn source(side: &Side) -> Option<String> {
    (!side.line_index.is_empty()).then(|| lang::dedent(&side.text))
}

fn is_decision(node: Node<'_>, source: &str) -> bool {
    match node.kind() {
        "binary_expression" | "boolean_operator" => node
            .child_by_field_name("operator")
            .is_some_and(|op| LOGICAL_OPERATORS.contains(&lang::text(op, source))),
        kind => DECISIONS.contains(&kind),
    }
}

/// Number of enclosing control-flow bodies, braced or not.
fn nesting(node: Node<'_>) -> u32 {
    let mut depth = 0;
    let mut child = node;
    while let Some(parent) = child.parent() {
        if in_body(child, parent) || CASES.contains(&parent.kind()) {
            depth += 1;
        }
        child = parent;
    }
    depth
}

/// True when `child` is the body of the control-flow construct `parent`,
/// not its condition. An `else if` continues a chain and is not a body.
fn in_body(child: Node<'_>, parent: Node<'_>) -> bool {
    if !NESTING_OWNERS.contains(&parent.kind()) {
        return false;
    }
    if BLOCKS.contains(&child.kind()) {
        return true;
    }
    if parent.kind() == "else_clause" {
        return child.is_named() && !IFS.contains(&child.kind());
    }
    body(parent).is_some_and(|b| b.id() == child.id())
}

/// `if` node kinds, used to detect `else if` chains.
const IFS: &[&str] = &["if_expression", "if_statement"];

/// The body of a control-flow construct, if it has one in a field.
fn body(node: Node<'_>) -> Option<Node<'_>> {
    let fields: &[&str] = if node.kind() == "match_arm" {
        &["value"]
    } else {
        &["consequence", "body"]
    };
    fields.iter().find_map(|f| node.child_by_field_name(f))
}

/// Rows of the decision header: the condition, pattern or operands, but not the body.
/// A condition after the body (`do ... while (c)`) is a separate range.
fn header_rows(node: Node<'_>) -> Vec<RangeInclusive<usize>> {
    let start = node.start_position().row;
    let mut rows = Vec::new();
    if !DECISIONS.contains(&node.kind()) {
        // A logical operator: all of its operands.
        rows.push(start..=node.end_position().row);
        return rows;
    }
    let mut cursor = node.walk();
    let body = body(node).or_else(|| {
        node.named_children(&mut cursor)
            .find(|c| BLOCKS.contains(&c.kind()))
    });
    let end = match body {
        Some(b) => b
            .prev_sibling()
            .map_or(b.start_position().row, |p| p.end_position().row),
        None => ["condition", "value"]
            .iter()
            .find_map(|f| node.child_by_field_name(f))
            .map_or(start, |c| c.end_position().row),
    };
    rows.push(start..=end.max(start));
    if let (Some(b), Some(c)) = (body, node.child_by_field_name("condition"))
        && c.start_byte() >= b.end_byte()
    {
        rows.push(c.start_position().row..=c.end_position().row);
    }
    rows
}

/// `kind:scope::name` of a declaration node, or `None` for other nodes.
/// The scope is the enclosing types, so `A.run` and `B.run` differ.
fn declaration_key(node: Node<'_>, source: &str) -> Option<String> {
    let kind = node.kind();
    if kind == "variable_declarator" {
        // `const f = () => ...` in TypeScript / JavaScript.
        let value = node.child_by_field_name("value")?;
        if !matches!(value.kind(), "arrow_function" | "function_expression") {
            return None;
        }
    } else if !DECLARATIONS.contains(&kind) {
        return None;
    }
    let mut path = scope(node, source);
    path.push(local_name(node, source));
    Some(format!("{kind}:{}", path.join("::")))
}

/// Types, traits, impls, classes, modules and named functions that can
/// enclose a declaration.
const SCOPES: &[&str] = &[
    "impl_item",
    "trait_item",
    "mod_item",
    "class_declaration",
    "abstract_class_declaration",
    "class",
    "interface_declaration",
    "class_definition",
    "function_item",
    "function_definition",
    "function_declaration",
    "generator_function_declaration",
    "method_definition",
    "method_declaration",
];

/// Names of the enclosing scopes, outermost first. For a Go method, the receiver type.
fn scope(node: Node<'_>, source: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = node.parent();
    while let Some(n) = current {
        if SCOPES.contains(&n.kind()) {
            out.push(local_name(n, source));
        }
        current = n.parent();
    }
    out.reverse();
    if let Some(receiver) = go_receiver(node, source) {
        out.push(receiver);
    }
    out
}

/// Receiver type of a Go method without pointer marker, for example `B` for `(b *B)`.
fn go_receiver(node: Node<'_>, source: &str) -> Option<String> {
    if node.kind() != "method_declaration" {
        return None;
    }
    let receiver = node.child_by_field_name("receiver")?;
    let mut cursor = receiver.walk();
    let param = receiver
        .named_children(&mut cursor)
        .find(|c| c.kind() == "parameter_declaration")?;
    let ty = lang::text(param.child_by_field_name("type")?, source);
    Some(ty.trim_start_matches('*').trim().to_string())
}

/// Own name of a declaration or scope node.
fn local_name(node: Node<'_>, source: &str) -> String {
    // Named items use `name`; Rust `impl` blocks use `trait` and `type`.
    let name = match node.child_by_field_name("name") {
        Some(n) => lang::text(n, source).to_string(),
        None => ["trait", "type"]
            .iter()
            .filter_map(|f| node.child_by_field_name(f))
            .map(|n| lang::text(n, source))
            .collect::<Vec<_>>()
            .join(" for "),
    };
    if name.is_empty() {
        lang::text(node, source)
            .lines()
            .next()
            .unwrap_or("")
            .to_string()
    } else {
        name
    }
}
