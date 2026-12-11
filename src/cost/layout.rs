//! Layout structure for YAML, JSON, TOML, Terraform, Dockerfiles and other
//! files without a Tree-sitter grammar. Structure comes from block headers,
//! list items and indentation depth. In GitHub workflow files, new jobs and
//! steps count as declarations.

use super::{Complexity, Declaration, Structure};
use crate::diff::{Hunk, Side};

/// Depth levels above this value cost no more.
const MAX_DEPTH: u32 = 4;
/// Keys that carry logic or permissions even when they have an inline value.
const LOGIC_KEYS: &[&str] = &["if:", "run:", "permissions:", "needs:", "when:"];
/// YAML block scalar indicator: `|` or `>`, then optional chomping (`-`, `+`)
/// and indentation digit, in either order. For example `|`, `>-`, `|2+`.
fn is_block_indicator(value: &str) -> bool {
    let Some(rest) = value.strip_prefix(['|', '>']) else {
        return false;
    };
    let chomps = rest.chars().filter(|c| matches!(c, '-' | '+')).count();
    let digits = rest.chars().filter(|c| matches!(c, '1'..='9')).count();
    rest.len() == chomps + digits && chomps <= 1 && digits <= 1
}

pub(super) struct Layout {
    /// The file is a GitHub Actions workflow: jobs and steps are declarations.
    workflow: bool,
}

impl Layout {
    pub(super) fn for_path(path: &str) -> Self {
        Self {
            workflow: is_workflow(path),
        }
    }
}

impl Structure for Layout {
    fn complexity(&self, side: &Side) -> Complexity {
        let mut out = Complexity::default();
        for line in scan(&side.text) {
            if side.is_changed(line.row) && !line.in_block_scalar && is_structural(line.text) {
                let depth = depth(line.indent);
                out.items += 1;
                out.points += 1 + depth;
                out.max_depth = out.max_depth.max(depth);
            }
        }
        out
    }

    fn declarations(&self, side: &Side) -> Vec<Declaration> {
        if !self.workflow {
            return Vec::new();
        }
        let mut out: Vec<Declaration> = Vec::new();
        // Index of an unnamed `- run: |` step whose key needs the first script line.
        let mut pending_run: Option<usize> = None;
        for line in scan(&side.text) {
            if line.in_block_scalar {
                if let Some(i) = pending_run.take_if(|_| !line.text.is_empty()) {
                    out[i].key.push_str(line.text);
                }
                continue;
            }
            pending_run = None;
            if let Some(item) = workflow_item(&line) {
                if item.awaits_script {
                    pending_run = Some(out.len());
                }
                out.push(Declaration {
                    key: item.key,
                    changed: side.is_changed(line.row),
                });
            }
        }
        out
    }

    fn complexity_unit(&self) -> &'static str {
        "structural line"
    }

    fn declaration_unit(&self) -> &'static str {
        "new workflow item"
    }
}

/// True for `*.yml` and `*.yaml` files.
pub(super) fn is_yaml(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".yml") || lower.ends_with(".yaml")
}

/// True for GitHub Actions workflow files: YAML files directly in the
/// repository's `.github/workflows/` directory.
fn is_workflow(path: &str) -> bool {
    path.strip_prefix(".github/workflows/")
        .is_some_and(|name| !name.is_empty() && !name.contains('/'))
        && is_yaml(path)
}

/// True when the changed lines of both sides have the same content at the
/// same indentation. Blank lines, comments and whitespace outside quotes do
/// not count. Block scalar lines (for example scripts) must match exactly.
pub(super) fn same_yaml(hunk: &Hunk) -> bool {
    yaml_shape(&hunk.old_side()) == yaml_shape(&hunk.new_side())
}

fn yaml_shape(side: &Side) -> Vec<(usize, String)> {
    scan(&side.text)
        .into_iter()
        .filter(|l| side.is_changed(l.row) && (l.in_block_scalar || !l.text.is_empty()))
        .map(|l| {
            let content = if l.in_block_scalar {
                // Script text is exact, with trailing spaces and blank lines.
                l.raw.to_string()
            } else {
                squash_unquoted(l.text)
            };
            (l.indent, content)
        })
        .collect()
}

/// Each character of `text` with its byte offset, and whether it lies outside
/// quoted strings. Quote characters count as inside. In double quotes, `\`
/// escapes the next character. In single quotes, `''` closes and reopens the
/// string, which keeps the state right.
fn chars_outside_quotes(text: &str) -> impl Iterator<Item = (usize, char, bool)> + '_ {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    text.char_indices().map(move |(i, c)| {
        let outside = quote.is_none() && c != '"' && c != '\'';
        match quote {
            Some('"') if escaped => escaped = false,
            Some('"') if c == '\\' => escaped = true,
            Some(q) if c == q => quote = None,
            None if c == '"' || c == '\'' => quote = Some(c),
            _ => {}
        }
        (i, c, outside)
    })
}

/// Remove whitespace outside quoted strings.
fn squash_unquoted(text: &str) -> String {
    chars_outside_quotes(text)
        .filter(|(_, c, outside)| !(*outside && c.is_whitespace()))
        .map(|(_, c, _)| c)
        .collect()
}

/// Text before a YAML comment. A comment starts with `#` at the line start or
/// after whitespace, outside quotes.
fn strip_comment(text: &str) -> &str {
    let mut prev = ' ';
    for (i, c, outside) in chars_outside_quotes(text) {
        if outside && c == '#' && prev.is_whitespace() {
            return text[..i].trim_end();
        }
        prev = c;
    }
    text
}

/// One line of a side, with its YAML context.
struct Line<'a> {
    row: usize,
    indent: usize,
    /// The line as is.
    raw: &'a str,
    /// Trimmed text. Outside block scalars, without a trailing comment.
    text: &'a str,
    /// The line is content of a block scalar (`key: |`), for example a script.
    /// Blank lines count only when more scalar content follows them.
    in_block_scalar: bool,
    /// Enclosing block keys with their indentation, outermost first.
    parents: Vec<(usize, &'a str)>,
}

/// Read the lines of a side and track block keys and block scalars by indentation.
fn scan(text: &str) -> Vec<Line<'_>> {
    let mut out: Vec<Line<'_>> = Vec::new();
    let mut parents: Vec<(usize, &str)> = Vec::new();
    // Column of the key that opened the current block scalar.
    let mut scalar_key: Option<usize> = None;
    // Blank lines in a block scalar that may be its trailing lines.
    let mut trailing_blanks: Vec<usize> = Vec::new();
    for (row, raw) in text.lines().enumerate() {
        let indent = indent_width(raw);
        let trimmed = raw.trim();
        let mut line = Line {
            row,
            indent,
            raw,
            text: trimmed,
            in_block_scalar: false,
            parents: Vec::new(),
        };
        if let Some(col) = scalar_key {
            if trimmed.is_empty() || indent > col {
                if trimmed.is_empty() {
                    trailing_blanks.push(out.len());
                } else {
                    trailing_blanks.clear();
                }
                line.in_block_scalar = true;
                out.push(line);
                continue;
            }
            scalar_key = None;
            for i in trailing_blanks.drain(..) {
                out[i].in_block_scalar = false;
            }
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            line.text = "";
            out.push(line);
            continue;
        }
        line.text = strip_comment(trimmed);
        while parents.last().is_some_and(|(i, _)| *i >= indent) {
            parents.pop();
        }
        line.parents = parents.clone();
        let (key_col, entry) = list_entry(line.text, indent);
        if let Some(key) = bare_key(entry) {
            parents.push((indent, key));
        }
        if is_block_scalar(entry) {
            scalar_key = Some(key_col);
        }
        out.push(line);
    }
    out
}

/// Strip leading `- ` list markers. Returns the column of the entry and its text.
fn list_entry(trimmed: &str, indent: usize) -> (usize, &str) {
    let mut col = indent;
    let mut entry = trimmed;
    while let Some(rest) = entry.strip_prefix("- ") {
        col += 2;
        entry = rest.trim_start();
    }
    (col, entry)
}

fn is_block_scalar(entry: &str) -> bool {
    entry
        .split_once(": ")
        .is_some_and(|(_, v)| is_block_indicator(v.trim()))
}

/// True for lines that open or shape a block.
fn is_structural(trimmed: &str) -> bool {
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("//") {
        return false;
    }
    trimmed == "-"
        || trimmed.starts_with("- ")
        || trimmed.ends_with([':', '{', '['])
        || is_block_scalar(trimmed)
        || LOGIC_KEYS.iter().any(|k| trimmed.starts_with(k))
}

/// A workflow job or step and its identity.
struct WorkflowItem {
    key: String,
    /// An unnamed `- run: |` step: the first script line completes the key.
    awaits_script: bool,
}

/// A workflow job (a block key directly below top-level `jobs:`) or step
/// (a `- name:`, `- uses:` or `- run:` item below `steps:`).
fn workflow_item(line: &Line<'_>) -> Option<WorkflowItem> {
    let item = |key: String, awaits_script| Some(WorkflowItem { key, awaits_script });
    if let [(0, "jobs")] = line.parents.as_slice() {
        return item(format!("job:{}", bare_key(line.text)?), false);
    }
    // Without `steps:` in the hunk context the parent is unknown: assume a step.
    let in_steps = line.parents.last().is_none_or(|(_, k)| *k == "steps");
    let entry = line.text.strip_prefix("- ")?;
    if !in_steps {
        return None;
    }
    let (key, value) = entry.split_once(':')?;
    let value = unquote(value);
    match key.trim() {
        "name" => item(format!("step:name:{value}"), false),
        // The version is not part of the identity: a bump is not a new step.
        "uses" => item(
            format!("step:uses:{}", value.split('@').next().unwrap_or(value)),
            false,
        ),
        "run" if is_block_indicator(value) => item("step:run:".to_string(), true),
        "run" => item(format!("step:run:{value}"), false),
        _ => None,
    }
}

/// `key` for a line `key:` without an inline value.
fn bare_key(trimmed: &str) -> Option<&str> {
    let key = trimmed.strip_suffix(':')?;
    (!key.is_empty() && !key.contains([' ', ':', '#'])).then_some(key)
}

fn unquote(value: &str) -> &str {
    value.trim().trim_matches(['"', '\''])
}

/// Leading whitespace width. A tab counts as two columns.
fn indent_width(line: &str) -> usize {
    line.chars()
        .take_while(|c| c.is_whitespace())
        .map(|c| if c == '\t' { 2 } else { 1 })
        .sum()
}

/// Indentation level, in steps of two columns.
fn depth(indent: usize) -> u32 {
    u32::try_from(indent / 2)
        .unwrap_or(MAX_DEPTH)
        .min(MAX_DEPTH)
}
