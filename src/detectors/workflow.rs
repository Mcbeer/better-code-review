//! GitHub workflow privilege changes: new write permissions and new
//! `pull_request_target` triggers. These are hard High signals.
//!
//! Each hunk side (old: context and removed lines, new: context and added
//! lines) gives a set of grants and triggers. Only items on the new side
//! that are not on the old side count. A `write-all` on the old side covers
//! every grant at the same `permissions:` key, so narrowing it is not new.
//! An item needs positive context in the hunk: a top-level `on:` or
//! `permissions:`, a `permissions:` key of a job that is a direct child of a
//! visible top-level `jobs:`, or a scope key under such a `permissions:`
//! key. Keys whose parent is not visible, or is another key such as `env:`
//! or a block scalar, do not count.
//!
//! This is a line-based check, not a YAML parser. A grant that moves to a
//! different visible parent counts as new.

use super::Detector;
use crate::diff::{FileDiff, Hunk, LineKind};
use crate::signal::{Signal, code};

const NAME: &str = "workflow";
const WEIGHT: u32 = 50;
const TRIGGER: &str = "pull_request_target";

/// Permission scopes of the `GITHUB_TOKEN`.
const SCOPES: [&str; 15] = [
    "actions",
    "attestations",
    "checks",
    "contents",
    "deployments",
    "discussions",
    "id-token",
    "issues",
    "models",
    "packages",
    "pages",
    "pull-requests",
    "repository-projects",
    "security-events",
    "statuses",
];

/// Flags new write permissions and new `pull_request_target` triggers in
/// GitHub workflow files.
pub struct WorkflowDetector;

impl Detector for WorkflowDetector {
    fn detect(&self, file: &FileDiff) -> Vec<Signal> {
        if !file.new_path.as_deref().is_some_and(is_workflow) {
            return Vec::new();
        }
        file.hunks
            .iter()
            .enumerate()
            .flat_map(|(i, hunk)| {
                hunk_reasons(hunk)
                    .into_iter()
                    .map(move |r| Signal::file(NAME, WEIGHT, r).hard().in_hunk(i))
            })
            .collect()
    }
}

fn is_workflow(path: &str) -> bool {
    path.starts_with(".github/workflows/") && (path.ends_with(".yml") || path.ends_with(".yaml"))
}

/// A grant or trigger, with the keys of its visible parents.
#[derive(Debug, PartialEq, Eq)]
enum Item {
    /// Write access for a scope, or `write-all`.
    Grant(Vec<String>, String),
    Trigger(Vec<String>),
}

/// Reasons for the grants and triggers that are new in `hunk`.
fn hunk_reasons(hunk: &Hunk) -> Vec<String> {
    let side = |skip: LineKind| {
        let texts = hunk.lines.iter().filter(move |l| l.kind != skip);
        items(texts.map(|l| l.text.as_str()))
    };
    let old = side(LineKind::Added);
    let mut reasons: Vec<String> = Vec::new();
    for (item, text) in side(LineKind::Removed) {
        if old.iter().any(|(o, _)| *o == item || covers(o, &item)) {
            continue;
        }
        let shown = code(strip_comment(text).trim());
        let reason = match item {
            Item::Grant(..) => format!("new workflow write permission: {shown}"),
            Item::Trigger(_) => format!("new `{TRIGGER}` trigger: {shown}"),
        };
        if !reasons.contains(&reason) {
            reasons.push(reason);
        }
    }
    reasons
}

/// True if `old` is `write-all` at the same `permissions:` key as `new`.
fn covers(old: &Item, new: &Item) -> bool {
    matches!((old, new), (Item::Grant(o, all), Item::Grant(n, _)) if all == "write-all" && o == n)
}

/// A YAML line without its comment.
struct Node<'a> {
    indent: usize,
    /// The line is a sequence entry (`- ...`).
    entry: bool,
    key: Option<&'a str>,
    value: &'a str,
    parent: Option<usize>,
}

impl<'a> Node<'a> {
    /// `None` for blank and comment-only lines.
    fn parse(text: &'a str) -> Option<Self> {
        let text = strip_comment(text).trim_end();
        let body = text.trim_start();
        if body.is_empty() {
            return None;
        }
        let indent = text.len() - body.len();
        let rest = body.strip_prefix("- ").map(str::trim_start);
        let body = rest.unwrap_or(body);
        let (key, value) = match body.split_once(':') {
            Some((k, v)) if !k.contains([' ', '{', '[']) => (Some(unquote(k)), v.trim()),
            _ => (None, body),
        };
        Some(Self {
            indent,
            entry: rest.is_some(),
            key,
            value,
            parent: None,
        })
    }
}

/// Grants and triggers of one hunk side, with the line of each.
fn items<'a>(texts: impl Iterator<Item = &'a str>) -> Vec<(Item, &'a str)> {
    let mut nodes: Vec<Node> = Vec::new();
    let mut lines: Vec<&str> = Vec::new();
    for text in texts {
        let Some(mut node) = Node::parse(text) else {
            continue;
        };
        // A sequence entry may sit at the same indent as its parent key.
        node.parent = nodes.iter().rposition(|p| {
            p.indent < node.indent || (node.entry && !p.entry && p.indent == node.indent)
        });
        nodes.push(node);
        lines.push(text);
    }
    let tree = Tree(&nodes);
    let mut out = Vec::new();
    for (i, text) in lines.into_iter().enumerate() {
        out.extend(tree.items_of(i).into_iter().map(|item| (item, text)));
    }
    out
}

struct Tree<'n, 'a>(&'n [Node<'a>]);

impl Tree<'_, '_> {
    /// Keys from the first visible parent down to node `i`.
    fn path(&self, mut i: Option<usize>) -> Vec<String> {
        let mut keys = Vec::new();
        while let Some(n) = i {
            keys.push(self.0[n].key.unwrap_or(self.0[n].value).to_string());
            i = self.0[n].parent;
        }
        keys.reverse();
        keys
    }

    fn is_top_level(&self, i: usize) -> bool {
        self.0[i].indent == 0 && self.0[i].parent.is_none()
    }

    /// A job: a direct child of a visible top-level `jobs:`.
    fn is_job(&self, i: usize) -> bool {
        let node = &self.0[i];
        !node.entry
            && node
                .parent
                .is_some_and(|p| self.0[p].key == Some("jobs") && self.is_top_level(p))
    }

    /// A `permissions:` key at the top level or in a job.
    fn is_permissions(&self, i: usize) -> bool {
        self.0[i].key == Some("permissions")
            && (self.is_top_level(i) || self.0[i].parent.is_some_and(|p| self.is_job(p)))
    }

    fn items_of(&self, i: usize) -> Vec<Item> {
        let node = &self.0[i];
        let parent = node.parent;
        let in_on = parent.is_some_and(|p| self.0[p].key == Some("on") && self.is_top_level(p));
        let names_trigger =
            node.key == Some(TRIGGER) || (node.key.is_none() && unquote(node.value) == TRIGGER);
        match node.key {
            Some("on") if self.is_top_level(i) => flow_entries(node.value)
                .iter()
                .any(|(k, _)| *k == TRIGGER)
                .then(|| Item::Trigger(self.path(Some(i))))
                .into_iter()
                .collect(),
            _ if names_trigger && in_on => vec![Item::Trigger(self.path(parent))],
            Some("permissions") if self.is_permissions(i) => {
                let value = unquote(node.value);
                let grant = |scope: &str| Item::Grant(self.path(Some(i)), scope.to_string());
                if value == "write-all" {
                    vec![grant(value)]
                } else if value.starts_with('{') {
                    flow_entries(value)
                        .into_iter()
                        .filter(|(k, v)| SCOPES.contains(k) && *v == "write")
                        .map(|(k, _)| grant(k))
                        .collect()
                } else {
                    Vec::new()
                }
            }
            Some(scope)
                if SCOPES.contains(&scope)
                    && unquote(node.value) == "write"
                    && parent.is_some_and(|p| self.is_permissions(p)) =>
            {
                vec![Item::Grant(self.path(parent), scope.to_string())]
            }
            _ => Vec::new(),
        }
    }
}

/// Top-level entries of a flow map `{k: v, ...}` or flow sequence
/// `[a, ...]` as unquoted `(key, value)` pairs. A sequence entry or a plain
/// scalar has an empty value.
fn flow_entries(value: &str) -> Vec<(&str, &str)> {
    let v = value.trim();
    let inner =
        if (v.starts_with('{') && v.ends_with('}')) || (v.starts_with('[') && v.ends_with(']')) {
            &v[1..v.len() - 1]
        } else {
            v
        };
    let mut out = Vec::new();
    let (mut depth, mut start, mut colon) = (0i32, 0, None);
    for (i, c) in inner.char_indices().chain([(inner.len(), ',')]) {
        match c {
            '{' | '[' => depth += 1,
            '}' | ']' => depth -= 1,
            ':' if depth == 0 && colon.is_none() => colon = Some(i),
            ',' if depth == 0 => {
                let (k, v) = colon.map_or((&inner[start..i], ""), |c| {
                    (&inner[start..c], &inner[c + 1..i])
                });
                if !k.trim().is_empty() {
                    out.push((unquote(k.trim()), unquote(v.trim())));
                }
                (start, colon) = (i + 1, None);
            }
            _ => {}
        }
    }
    out
}

fn unquote(s: &str) -> &str {
    s.trim_matches(['"', '\''])
}

/// Text before a YAML comment: a `#` at the start or after whitespace.
fn strip_comment(text: &str) -> &str {
    let mut prev = ' ';
    for (i, c) in text.char_indices() {
        if c == '#' && prev.is_whitespace() {
            return &text[..i];
        }
        prev = c;
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::parse;

    const PATH: &str = ".github/workflows/ci.yml";

    /// Reasons for a hunk given as diff lines. The header is computed.
    fn reasons_in(path: &str, lines: &[&str]) -> Vec<String> {
        let old = lines.iter().filter(|l| !l.starts_with('+')).count();
        let new = lines.iter().filter(|l| !l.starts_with('-')).count();
        let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
        let diff = format!("--- a/{path}\n+++ b/{path}\n@@ -1,{old} +1,{new} @@\n{body}");
        let file = parse(&diff).unwrap().remove(0);
        WorkflowDetector
            .detect(&file)
            .into_iter()
            .inspect(|s| assert!(s.hard && s.hunk.is_some()))
            .map(|s| s.reason)
            .collect()
    }

    fn reasons(lines: &[&str]) -> Vec<String> {
        reasons_in(PATH, lines)
    }

    fn quiet(lines: &[&str]) {
        assert!(reasons(lines).is_empty(), "{lines:?}: {:?}", reasons(lines));
    }

    #[test]
    fn flags_new_write_scopes_under_permissions() {
        let r = reasons(&[
            " permissions:",
            "   contents: read",
            "+  pull-requests: write",
            "+  'id-token': \"write\"",
        ]);
        assert_eq!(
            r,
            vec![
                "new workflow write permission: `pull-requests: write`",
                "new workflow write permission: `'id-token': \"write\"`",
            ]
        );
        let r = reasons(&[" permissions:", "-  contents: read", "+  contents: write"]);
        assert_eq!(r, vec!["new workflow write permission: `contents: write`"]);
    }

    #[test]
    fn flags_write_all_and_flow_maps() {
        let r = reasons(&[
            " name: x",
            "+permissions: write-all",
            "+permissions: { contents: read, issues: write } # c",
        ]);
        assert_eq!(r.len(), 2, "{r:?}");
        assert!(r[1].ends_with("`permissions: { contents: read, issues: write }`"));
    }

    #[test]
    fn flags_job_level_grants() {
        let r = reasons(&[
            " jobs:",
            "   build:",
            "+    permissions:",
            "+      contents: write",
        ]);
        assert_eq!(r.len(), 1, "{r:?}");
    }

    #[test]
    fn ignores_job_like_keys_without_visible_jobs() {
        // Job keys alone do not make a job: `jobs:` must be visible.
        quiet(&[
            "   build:",
            "     runs-on: x",
            "+    permissions:",
            "+      contents: write",
        ]);
        // Partial hunk: a new `needs:` does not make the retained grant new.
        quiet(&[
            "   build:",
            "     name: test",
            "     permissions: write-all",
            "+    needs: other",
        ]);
        // Job-like keys in a block scalar under `env:`.
        quiet(&[
            " env:",
            "   CONFIG: |",
            "     example:",
            "       runs-on: ubuntu-latest",
            "+      permissions: write-all",
        ]);
        // A `jobs:` key that is not top-level.
        quiet(&[
            " env:",
            "   jobs:",
            "     a:",
            "+      permissions: write-all",
        ]);
    }

    #[test]
    fn flags_new_grant_in_another_job() {
        let r = reasons(&[
            " jobs:",
            "   a:",
            "     permissions:",
            "       contents: write",
            "+  b:",
            "+    permissions:",
            "+      contents: write",
        ]);
        assert_eq!(r, vec!["new workflow write permission: `contents: write`"]);
    }

    #[test]
    fn flags_grant_when_parent_changes_to_permissions() {
        let r = reasons(&["-env:", "+permissions:", "   contents: write"]);
        assert_eq!(r, vec!["new workflow write permission: `contents: write`"]);
    }

    #[test]
    fn flags_new_pull_request_target_triggers() {
        for lines in [
            &["+on: pull_request_target"][..],
            &["+on: [push, pull_request_target]"],
            &["+\"on\": { pull_request_target: { types: [opened] } }"],
            &[" on:", "   push:", "+  pull_request_target:"],
            &[" on:", "+  - pull_request_target"],
            &[" on:", "+- pull_request_target"],
            &["-on: push", "+on: [push, pull_request_target]"],
        ] {
            let r = reasons(lines);
            assert_eq!(r.len(), 1, "{lines:?}");
            assert!(
                r[0].starts_with("new `pull_request_target` trigger: "),
                "{lines:?}"
            );
        }
    }

    #[test]
    fn ignores_keys_outside_permissions_and_on() {
        quiet(&[
            " env:",
            "+  permissions: write-all",
            "+  pull_request_target: enabled",
        ]);
        quiet(&["+on: {push: {branches: [pull_request_target]}}"]);
        quiet(&[
            " on:",
            "   push:",
            "     branches:",
            "+      - pull_request_target",
        ]);
        quiet(&[
            " jobs:",
            "   a:",
            "     env:",
            "+      permissions: write-all",
            "     with:",
            "+      contents: write",
        ]);
        quiet(&["+contents: write", "+pull_request_target:"]);
    }

    #[test]
    fn ignores_keys_without_visible_parent() {
        quiet(&["-      contents: read", "+      contents: write"]);
        quiet(&["+    permissions: write-all", "+    pull_request_target:"]);
        quiet(&["+  on: pull_request_target"]);
    }

    #[test]
    fn ignores_block_scalars() {
        quiet(&[
            " jobs:",
            "   a:",
            "     steps:",
            "       - run: |",
            "+          permissions:",
            "+            contents: write",
            "+          on: pull_request_target",
            "+          pull_request_target:",
        ]);
    }

    #[test]
    fn ignores_retained_grants_and_triggers() {
        // Comment added to an existing grant.
        quiet(&[
            " permissions:",
            "-  contents: write",
            "+  contents: write # why",
        ]);
        // Flow lists and maps edited around a retained item.
        quiet(&[
            "-on: [push, pull_request_target]",
            "+on: [push, pull_request_target, workflow_dispatch]",
        ]);
        quiet(&[
            "-on: [push, pull_request_target]",
            "+on: [pull_request_target]",
        ]);
        quiet(&[
            "-permissions: { contents: write }",
            "+permissions: { contents: write, issues: read }",
        ]);
        quiet(&[
            "-permissions: {contents: write, issues: read}",
            "+permissions: {contents: write}",
        ]);
        // Block form to flow form.
        quiet(&[
            "-permissions:",
            "-  contents: write",
            "+permissions: { contents: write }",
        ]);
    }

    #[test]
    fn narrowing_write_all_is_not_a_new_grant() {
        quiet(&["-permissions: write-all", "+permissions: {contents: write}"]);
        quiet(&[
            "-permissions: write-all",
            "+permissions:",
            "+  contents: write",
        ]);
        quiet(&[
            " jobs:",
            "   a:",
            "-    permissions: write-all",
            "+    permissions:",
            "+      pull-requests: write",
        ]);
        // `write-all` covers only its own scope, not another job.
        let r = reasons(&[
            " jobs:",
            "   a:",
            "-    permissions: write-all",
            "+    permissions: read-all",
            "   b:",
            "+    permissions: {contents: write}",
        ]);
        assert_eq!(r.len(), 1, "{r:?}");
    }

    #[test]
    fn ignores_context_removals_comments_and_unrelated_strings() {
        quiet(&[
            " on: pull_request_target",
            " permissions:",
            "   contents: write",
            "-  pull-requests: write",
            "+  pull-requests: read",
            "+  # issues: write",
            "+  # on: pull_request_target",
            " jobs:",
            "   a:",
            "     steps:",
            "-      - uses: actions/checkout@v4",
            "+      - uses: actions/checkout@v5",
            "+      - if: github.event_name == 'pull_request_target'",
            "+        run: echo \"contents: write\" pull_request_target",
            "+        with:",
            "+          contents: write",
        ]);
    }

    #[test]
    fn ignores_files_outside_workflows() {
        let lines = [" x: 1", "+on: pull_request_target"];
        assert!(reasons_in(".github/actions/a/action.yml", &lines).is_empty());
        assert!(reasons_in("docs/ci.yml", &lines).is_empty());
        assert!(reasons_in(".github/workflows/README.md", &lines).is_empty());
    }

    #[test]
    fn splits_flow_entries() {
        assert_eq!(
            flow_entries("{push: {branches: [a, b]}, 'x': y}"),
            vec![("push", "{branches: [a, b]}"), ("x", "y")]
        );
        assert_eq!(flow_entries("[a, \"b\"]"), vec![("a", ""), ("b", "")]);
        assert_eq!(flow_entries("a"), vec![("a", "")]);
    }

    #[test]
    fn strips_comments() {
        assert_eq!(strip_comment("a: b # c"), "a: b ");
        assert_eq!(strip_comment("# c"), "");
        assert_eq!(strip_comment("a: b#c"), "a: b#c");
    }
}
