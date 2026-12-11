//! Coverage reports: LCOV, Go coverprofile and Cobertura XML.
//!
//! Every report becomes line ranges with hit counts per file. Lines that a
//! report does not cover with a range are not executable. Ranges are never
//! expanded, so a huge Go block cannot exhaust memory.
//!
//! Report paths are resolved to diff paths per report:
//! - relative paths (after `./`, Go module and repo-root stripping) match exactly;
//! - absolute paths and unstripped Go import paths "float": the report's
//!   root prefix is inferred from the diff paths only with evidence (see
//!   `Report::floating_root`), and `root + diff path` must match exactly;
//! - a file whose candidate paths (one per Cobertura `<source>`) match more
//!   than one diff path is ambiguous and gives no coverage.
//!
//! Hits for one diff path merge over all reports.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

use serde::Serialize;

use crate::diff::{FileDiff, LineKind};

/// A coverage report that cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverageError {
    /// 1-based line number in the report, if known.
    pub line: Option<usize>,
    pub message: String,
}

impl CoverageError {
    fn at(line: usize, message: impl Into<String>) -> Self {
        Self {
            line: Some(line + 1),
            message: message.into(),
        }
    }

    fn whole(message: impl Into<String>) -> Self {
        Self {
            line: None,
            message: message.into(),
        }
    }
}

impl fmt::Display for CoverageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            Some(line) => write!(f, "line {line}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

impl std::error::Error for CoverageError {}

/// Hit counts of line ranges in one file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineHits {
    blocks: Vec<Block>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Block {
    start: u32,
    end: u32,
    hits: u64,
}

impl LineHits {
    fn add(&mut self, start: u32, end: u32, hits: u64) {
        self.blocks.push(Block { start, end, hits });
    }

    fn extend(&mut self, other: &LineHits) {
        self.blocks.extend_from_slice(&other.blocks);
    }

    /// Highest hit count of the ranges that contain `line`, or `None` if
    /// the line is not executable.
    pub fn get(&self, line: u32) -> Option<u64> {
        self.blocks
            .iter()
            .filter(|b| (b.start..=b.end).contains(&line))
            .map(|b| b.hits)
            .max()
    }
}

/// Changed-line coverage of one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LineCoverage {
    /// Added executable lines with hits > 0.
    pub covered: u32,
    /// Added executable lines with 0 hits.
    pub uncovered: u32,
    /// Line numbers (new side) of the uncovered lines.
    pub missed_lines: Vec<u32>,
}

impl LineCoverage {
    /// Number of added executable lines.
    pub fn executable(&self) -> u64 {
        u64::from(self.covered) + u64::from(self.uncovered)
    }

    /// Rounded percentage of covered changed lines, for display. `None`
    /// when there are no executable changed lines.
    pub fn percent(&self) -> Option<u64> {
        let total = self.executable();
        (total > 0).then(|| (u64::from(self.covered) * 100 + total / 2) / total)
    }

    /// Exact check: at least `percent` % of executable changed lines are
    /// covered. No rounding, so 79.6% does not reach 80%.
    pub fn reaches(&self, percent: u64) -> bool {
        let total = self.executable();
        total > 0 && u64::from(self.covered) * 100 >= total * percent
    }
}

/// How report paths are cleaned: Go module and repo roots to strip.
#[derive(Debug, Clone, Default)]
pub struct PathContext {
    go_module: Option<String>,
    /// Absolute repo root spellings, each with a trailing `/`.
    repo_roots: Vec<String>,
}

impl PathContext {
    /// Context for a repo: its `go.mod` module and its absolute root paths.
    pub fn for_repo(repo: Option<&Path>) -> Self {
        let Some(repo) = repo else {
            return Self::default();
        };
        let mut repo_roots = Vec::new();
        let canonical = fs::canonicalize(repo).ok();
        let raw = repo.is_absolute().then(|| repo.to_path_buf());
        for root in canonical.into_iter().chain(raw) {
            let root = format!("{}/", clean(&root.to_string_lossy()).trim_end_matches('/'));
            if !repo_roots.contains(&root) {
                repo_roots.push(root);
            }
        }
        Self {
            go_module: go_module(repo),
            repo_roots,
        }
    }

    pub fn with_go_module(module: &str) -> Self {
        Self {
            go_module: Some(module.trim_end_matches('/').to_string()),
            repo_roots: Vec::new(),
        }
    }

    /// Cleaned path and whether it floats (needs root inference).
    fn resolve(&self, raw: &str, go: bool) -> (String, bool) {
        let p = clean(raw);
        if is_absolute(&p) {
            for root in &self.repo_roots {
                if let Some(rest) = p.strip_prefix(root.as_str()) {
                    return (rest.to_string(), false);
                }
            }
            return (p, true);
        }
        if go {
            return match self
                .go_module
                .as_ref()
                .and_then(|m| p.strip_prefix(&format!("{m}/")))
            {
                Some(rest) => (rest.to_string(), false),
                None => (p, true),
            };
        }
        (p, false)
    }
}

/// `\` to `/`, without `.` and empty segments. A leading `/` stays.
fn clean(path: &str) -> String {
    let p = path.trim().replace('\\', "/");
    let body = p
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect::<Vec<_>>()
        .join("/");
    if p.starts_with('/') {
        format!("/{body}")
    } else {
        body
    }
}

fn is_absolute(p: &str) -> bool {
    let b = p.as_bytes();
    p.starts_with('/')
        || (b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/')
}

/// The module path from `<repo>/go.mod`.
fn go_module(repo: &Path) -> Option<String> {
    let text = fs::read_to_string(repo.join("go.mod")).ok()?;
    text.lines()
        .find_map(|l| l.trim().strip_prefix("module "))
        .map(|m| m.trim().trim_matches('"').trim_end_matches('/').to_string())
        .filter(|m| !m.is_empty())
}

/// A candidate path of a covered file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    path: String,
    floating: bool,
}

/// One covered file of one report. Cobertura files with several
/// `<source>` roots have one candidate path per root.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileCov {
    candidates: Vec<Candidate>,
    hits: LineHits,
}

/// Covered files of one report.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Report {
    files: Vec<FileCov>,
}

impl Report {
    fn floating(&self) -> impl Iterator<Item = &str> {
        self.files
            .iter()
            .flat_map(|f| &f.candidates)
            .filter(|c| c.floating)
            .map(|c| c.path.as_str())
    }

    /// The prefix that turns floating paths into diff paths. A root is a
    /// candidate when a floating path is `root + diff path`. It needs
    /// evidence: an empty root (identical path), a diff path with a
    /// directory, or two or more diff paths. The root with the most diff
    /// paths wins; a tie gives no root.
    fn floating_root(&self, diff_paths: &[&str]) -> Option<String> {
        let mut evidence: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for p in self.floating() {
            for d in diff_paths {
                if let Some(root) = p.strip_suffix(d)
                    && (root.is_empty() || root.ends_with('/'))
                {
                    evidence.entry(root).or_default().insert(d);
                }
            }
        }
        let mut accepted: Vec<(&str, usize)> = evidence
            .into_iter()
            .filter(|(root, ds)| {
                root.is_empty() || ds.len() >= 2 || ds.iter().any(|d| d.contains('/'))
            })
            .map(|(root, ds)| (root, ds.len()))
            .collect();
        accepted.sort_by_key(|a| std::cmp::Reverse(a.1));
        match accepted.as_slice() {
            [(root, _)] => Some(root.to_string()),
            [(root, n), (_, m), ..] if n > m => Some(root.to_string()),
            _ => None,
        }
    }
}

/// Coverage from one or more reports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CoverageMap {
    reports: Vec<Report>,
}

impl CoverageMap {
    /// Read and merge coverage reports. With a repo, its `go.mod` module and
    /// its absolute root are stripped from report paths.
    pub fn load(reports: &[impl AsRef<Path>], repo: Option<&Path>) -> io::Result<Self> {
        let ctx = PathContext::for_repo(repo);
        let mut map = Self::default();
        for report in reports {
            let report = report.as_ref();
            let text = fs::read_to_string(report).map_err(|e| {
                io::Error::new(e.kind(), format!("coverage {}: {e}", report.display()))
            })?;
            let parsed = Self::parse(&text, &ctx).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("coverage {}: {e}", report.display()),
                )
            })?;
            map.reports.extend(parsed.reports);
        }
        Ok(map)
    }

    /// Detect the format and parse one report.
    pub fn parse(text: &str, ctx: &PathContext) -> Result<Self, CoverageError> {
        let start = text.trim_start_matches('\u{feff}').trim_start();
        let (raw, go) = if start.is_empty() {
            return Err(CoverageError::whole("empty coverage report"));
        } else if start.starts_with("mode:") {
            (parse_go(text)?, true)
        } else if start.starts_with('<') {
            (parse_cobertura(text)?, false)
        } else if text.lines().any(|l| l.trim().starts_with("SF:")) {
            (parse_lcov(text)?, false)
        } else {
            return Err(CoverageError::whole(
                "unknown coverage format: expected LCOV, Go coverprofile or Cobertura XML",
            ));
        };
        let files = raw
            .into_iter()
            .map(|(paths, hits)| FileCov {
                candidates: paths
                    .iter()
                    .map(|p| {
                        let (path, floating) = ctx.resolve(p, go);
                        Candidate { path, floating }
                    })
                    .collect(),
                hits,
            })
            .collect();
        Ok(Self {
            reports: vec![Report { files }],
        })
    }

    /// Line hits per diff path, merged over all reports. A file whose
    /// candidate paths match more than one diff path is ambiguous and skipped.
    pub fn resolve(&self, diff_paths: &[&str]) -> BTreeMap<String, LineHits> {
        let diff: BTreeSet<&str> = diff_paths.iter().copied().collect();
        let mut out: BTreeMap<String, LineHits> = BTreeMap::new();
        for report in &self.reports {
            let root = report.floating_root(diff_paths);
            for file in &report.files {
                let matched: BTreeSet<&str> = file
                    .candidates
                    .iter()
                    .filter_map(|c| {
                        let path = if c.floating {
                            c.path.strip_prefix(root.as_deref()?)?
                        } else {
                            c.path.as_str()
                        };
                        diff.get(path).copied()
                    })
                    .collect();
                if let [d] = matched.into_iter().collect::<Vec<_>>().as_slice() {
                    out.entry(d.to_string()).or_default().extend(&file.hits);
                }
            }
        }
        out
    }
}

/// Compare the added, non-blank lines of a file with line hits. Lines
/// without hit data are not executable and are not counted.
pub fn changed_line_coverage(file: &FileDiff, hits: &LineHits) -> LineCoverage {
    let mut out = LineCoverage {
        covered: 0,
        uncovered: 0,
        missed_lines: Vec::new(),
    };
    let added = file
        .hunks
        .iter()
        .flat_map(|h| &h.lines)
        .filter(|l| l.kind == LineKind::Added && !l.text.trim().is_empty());
    for line in added {
        let Some(n) = line.new_line else { continue };
        match hits.get(n) {
            Some(0) => {
                out.uncovered += 1;
                out.missed_lines.push(n);
            }
            Some(_) => out.covered += 1,
            None => {}
        }
    }
    out
}

type RawCoverage = Vec<(Vec<String>, LineHits)>;

/// LCOV: `SF:<path>`, `DA:<line>,<hits>[,<checksum>]`, `end_of_record`.
fn parse_lcov(text: &str) -> Result<RawCoverage, CoverageError> {
    let mut out = Vec::new();
    let mut current: Option<(String, LineHits)> = None;
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if let Some(path) = line.strip_prefix("SF:") {
            if current.is_some() {
                return Err(CoverageError::at(n, "SF: before end_of_record"));
            }
            current = Some((path.to_string(), LineHits::default()));
        } else if let Some(data) = line.strip_prefix("DA:") {
            let (_, hits) = current
                .as_mut()
                .ok_or_else(|| CoverageError::at(n, "DA: outside of a SF: record"))?;
            let mut parts = data.split(',');
            let line_no = parts.next().and_then(|v| v.trim().parse::<u32>().ok());
            let count = parts.next().and_then(|v| parse_hits(v.trim()));
            let (Some(line_no), Some(count)) = (line_no, count) else {
                return Err(CoverageError::at(
                    n,
                    format!("malformed DA: record `{data}`"),
                ));
            };
            hits.add(line_no, line_no, count);
        } else if line == "end_of_record" {
            let record = current
                .take()
                .ok_or_else(|| CoverageError::at(n, "end_of_record without SF:"))?;
            out.push((vec![record.0], record.1));
        }
    }
    if let Some((path, hits)) = current {
        out.push((vec![path], hits));
    }
    Ok(out)
}

/// Hit counts. Some tools write negative or fractional counts; any value
/// above zero is a hit.
fn parse_hits(v: &str) -> Option<u64> {
    v.parse::<u64>()
        .ok()
        .or_else(|| v.parse::<f64>().ok().map(|f| u64::from(f > 0.0)))
}

/// Go coverprofile: exactly one `mode: set|count|atomic` header first, then
/// `<file>:<startLine>.<startCol>,<endLine>.<endCol> <numStmts> <count>`.
fn parse_go(text: &str) -> Result<RawCoverage, CoverageError> {
    let mut files: BTreeMap<String, LineHits> = BTreeMap::new();
    let mut mode_seen = false;
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(mode) = line.strip_prefix("mode:") {
            if mode_seen {
                return Err(CoverageError::at(n, "duplicate `mode:` header"));
            }
            if !matches!(mode.trim(), "set" | "count" | "atomic") {
                return Err(CoverageError::at(
                    n,
                    format!("invalid coverprofile mode `{}`", mode.trim()),
                ));
            }
            mode_seen = true;
            continue;
        }
        if !mode_seen {
            return Err(CoverageError::at(n, "coverprofile must start with `mode:`"));
        }
        let (path, start, end, hits) = parse_go_block(line)
            .ok_or_else(|| CoverageError::at(n, format!("malformed coverprofile line `{line}`")))?;
        files
            .entry(path.to_string())
            .or_default()
            .add(start, end, hits);
    }
    Ok(files.into_iter().map(|(p, h)| (vec![p], h)).collect())
}

/// Path, start line, end line and count of one block. `None` if any field is invalid.
fn parse_go_block(line: &str) -> Option<(&str, u32, u32, u64)> {
    let (path, block) = line.rsplit_once(':')?;
    let mut fields = block.split(' ');
    let (Some(range), Some(stmts), Some(count), None) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return None;
    };
    let pos = |p: &str| -> Option<(u32, u32)> {
        let (l, c) = p.split_once('.')?;
        Some((l.parse().ok()?, c.parse().ok()?))
    };
    let (start, end) = range.split_once(',')?;
    let (start, end) = (pos(start)?, pos(end)?);
    stmts.parse::<u32>().ok()?;
    let count = count.parse::<u64>().ok()?;
    let valid = !path.is_empty() && start.0 >= 1 && start.1 >= 1 && end.1 >= 1 && start <= end;
    valid.then_some((path, start.0, end.0, count))
}

/// Cobertura XML: `<class filename="...">` with `<line number=".." hits=".."/>`,
/// and `<source>` directories for relative filenames.
///
/// A small, strict scanner: it checks that elements nest and close, skips
/// comments, CDATA, processing instructions and the DOCTYPE, and decodes only
/// the five XML entities and numeric references. Other entities are errors,
/// so external entities are never loaded.
fn parse_cobertura(text: &str) -> Result<RawCoverage, CoverageError> {
    let mut scan = Scanner {
        text,
        // An optional UTF-8 byte order mark.
        pos: text
            .strip_prefix('\u{feff}')
            .map_or(0, |_| '\u{feff}'.len_utf8()),
        stack: Vec::new(),
        root_seen: false,
    };
    let mut classes: Vec<(String, LineHits)> = Vec::new();
    let mut in_class: Option<usize> = None;
    let mut sources: Vec<String> = Vec::new();
    let mut source_text: Option<String> = None;
    while let Some(token) = scan.next()? {
        match token {
            Token::Text(t) => {
                if let Some(s) = source_text.as_mut() {
                    s.push_str(&t);
                }
            }
            Token::Open { name, attrs, empty } => match name {
                "class" => {
                    let file = attr(&attrs, "filename")
                        .ok_or_else(|| CoverageError::whole("<class> without filename"))?;
                    classes.push((file.to_string(), LineHits::default()));
                    in_class = (!empty).then_some(classes.len() - 1);
                }
                "line" => {
                    let Some(i) = in_class else { continue };
                    let number = attr(&attrs, "number").and_then(|v| v.parse::<u32>().ok());
                    let hits = attr(&attrs, "hits").and_then(parse_hits);
                    let (Some(number), Some(hits)) = (number, hits) else {
                        return Err(CoverageError::whole(format!(
                            "malformed <line> in {}",
                            classes[i].0
                        )));
                    };
                    classes[i].1.add(number, number, hits);
                }
                "source" if !empty => source_text = Some(String::new()),
                _ => {}
            },
            Token::Close(name) => match name {
                "class" => in_class = None,
                "source" => {
                    let s = source_text.take().unwrap_or_default();
                    if !s.trim().is_empty() {
                        sources.push(s.trim().to_string());
                    }
                }
                _ => {}
            },
        }
    }
    if !scan.root_seen {
        return Err(CoverageError::whole(
            "not a Cobertura report: no <coverage> element",
        ));
    }
    let mut out = Vec::new();
    for (file, hits) in classes {
        let file = file.replace('\\', "/");
        if sources.is_empty() || is_absolute(&file) {
            out.push((vec![file], hits));
            continue;
        }
        let mut candidates: Vec<String> = Vec::new();
        for source in &sources {
            let source = source.replace('\\', "/");
            let joined = match source.trim_end_matches('/') {
                "" | "." => file.clone(),
                s => format!("{s}/{file}"),
            };
            if !candidates.contains(&joined) {
                candidates.push(joined);
            }
        }
        out.push((candidates, hits));
    }
    Ok(out)
}

enum Token<'a> {
    Text(String),
    Open {
        name: &'a str,
        attrs: Vec<(&'a str, String)>,
        empty: bool,
    },
    Close(&'a str),
}

/// XML tokenizer that tracks element nesting.
struct Scanner<'a> {
    text: &'a str,
    pos: usize,
    stack: Vec<&'a str>,
    root_seen: bool,
}

impl<'a> Scanner<'a> {
    /// Next token. Comments, processing instructions and the DOCTYPE are
    /// skipped in a loop, so many of them cannot exhaust the stack.
    fn next(&mut self) -> Result<Option<Token<'a>>, CoverageError> {
        loop {
            let text = self.text;
            let rest = &text[self.pos..];
            let Some(lt) = rest.find('<') else {
                self.outside_root_text(rest)?;
                self.pos = text.len();
                return match self.stack.last() {
                    Some(open) => Err(CoverageError::whole(format!(
                        "truncated XML: <{open}> is not closed"
                    ))),
                    None => Ok(None),
                };
            };
            if lt > 0 {
                let raw = &rest[..lt];
                self.outside_root_text(raw)?;
                self.pos += lt;
                return Ok(Some(Token::Text(decode(raw)?)));
            }
            let skip_to = |marker: &str, what: &str| {
                rest.find(marker)
                    .map(|i| i + marker.len())
                    .ok_or_else(|| CoverageError::whole(format!("unterminated {what}")))
            };
            if rest.starts_with("<!--") {
                self.pos += skip_to("-->", "XML comment")?;
                continue;
            }
            if let Some(cdata) = rest.strip_prefix("<![CDATA[") {
                let end = skip_to("]]>", "CDATA section")?;
                let body = &cdata[..end - "<![CDATA[".len() - "]]>".len()];
                self.outside_root_text(body)?;
                self.pos += end;
                return Ok(Some(Token::Text(body.to_string())));
            }
            if rest.starts_with("<?") {
                self.pos += skip_to("?>", "processing instruction")?;
                continue;
            }
            let end = tag_end(rest, rest.starts_with("<!"))
                .ok_or_else(|| CoverageError::whole("unterminated XML tag"))?;
            let tag = &rest[1..end];
            self.pos += end + 1;
            if tag.starts_with('!') {
                // DOCTYPE: skipped, never expanded.
                continue;
            }
            return self.element(tag).map(Some);
        }
    }

    /// Only whitespace may sit outside the root element.
    fn outside_root_text(&self, text: &str) -> Result<(), CoverageError> {
        if self.stack.is_empty() && !text.trim().is_empty() {
            return Err(CoverageError::whole("text outside the root element"));
        }
        Ok(())
    }

    /// An open or close tag (without `<` and `>`).
    fn element(&mut self, tag: &'a str) -> Result<Token<'a>, CoverageError> {
        if let Some(name) = tag.strip_prefix('/') {
            let name = name.trim();
            return match self.stack.pop() {
                Some(open) if open == name => Ok(Token::Close(name)),
                Some(open) => Err(CoverageError::whole(format!(
                    "mismatched XML: </{name}> closes <{open}>"
                ))),
                None => Err(CoverageError::whole(format!("unexpected </{name}>"))),
            };
        }
        let empty = tag.ends_with('/');
        let body = tag.strip_suffix('/').unwrap_or(tag);
        let name_end = body.find(char::is_whitespace).unwrap_or(body.len());
        let name = &body[..name_end];
        if name.is_empty() {
            return Err(CoverageError::whole("XML tag without a name"));
        }
        if self.stack.is_empty() {
            if self.root_seen {
                return Err(CoverageError::whole("more than one root element"));
            }
            if name != "coverage" {
                return Err(CoverageError::whole(format!(
                    "not a Cobertura report: root element is <{name}>"
                )));
            }
            self.root_seen = true;
        }
        let attrs = parse_attrs(&body[name_end..])
            .ok_or_else(|| CoverageError::whole(format!("malformed attributes in <{name}>")))?;
        let attrs = attrs
            .into_iter()
            .map(|(k, v)| Ok((k, decode(v)?)))
            .collect::<Result<_, CoverageError>>()?;
        if !empty {
            self.stack.push(name);
        }
        Ok(Token::Open { name, attrs, empty })
    }
}

/// Index of the `>` that ends the tag at the start of `s`, outside quotes.
/// A DOCTYPE may hold an internal subset in `[...]`.
fn tag_end(s: &str, doctype: bool) -> Option<usize> {
    let mut quote: Option<char> = None;
    let mut depth = 0usize;
    for (i, c) in s.char_indices().skip(1) {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '[') if doctype => depth += 1,
            (None, ']') if doctype => depth = depth.saturating_sub(1),
            (None, '>') if depth == 0 => return Some(i),
            (None, '<') if !doctype => return None,
            _ => {}
        }
    }
    None
}

/// `name="value"` pairs. `None` if the text is not a valid attribute list.
fn parse_attrs(s: &str) -> Option<Vec<(&str, &str)>> {
    let mut out = Vec::new();
    let mut rest = s.trim_start();
    while !rest.is_empty() {
        let (key, tail) = rest.split_once('=')?;
        let key = key.trim();
        if key.is_empty() || key.contains(char::is_whitespace) {
            return None;
        }
        let tail = tail.trim_start();
        let quote = tail.chars().next().filter(|c| *c == '"' || *c == '\'')?;
        let end = tail[1..].find(quote)?;
        out.push((key, &tail[1..1 + end]));
        rest = tail[end + 2..].trim_start();
    }
    Some(out)
}

fn attr<'v>(attrs: &'v [(&str, String)], name: &str) -> Option<&'v str> {
    attrs
        .iter()
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.as_str())
}

/// Decode the five XML entities and numeric character references.
fn decode(s: &str) -> Result<String, CoverageError> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let semi = after
            .find(';')
            .filter(|i| *i <= 10)
            .ok_or_else(|| CoverageError::whole("malformed XML entity reference"))?;
        let entity = &after[..semi];
        let c = match entity {
            "lt" => '<',
            "gt" => '>',
            "amp" => '&',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let code = if let Some(hex) = entity
                    .strip_prefix("#x")
                    .or_else(|| entity.strip_prefix("#X"))
                {
                    u32::from_str_radix(hex, 16).ok()
                } else if let Some(dec) = entity.strip_prefix('#') {
                    dec.parse::<u32>().ok()
                } else {
                    return Err(CoverageError::whole(format!(
                        "unsupported XML entity `&{entity};`"
                    )));
                };
                code.and_then(char::from_u32).ok_or_else(|| {
                    CoverageError::whole(format!("invalid character reference `&{entity};`"))
                })?
            }
        };
        out.push(c);
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::parse;

    fn none() -> PathContext {
        PathContext::default()
    }

    /// Hits of lines 1..=max for a diff path, after resolution.
    fn hits_upto(map: &CoverageMap, path: &str, max: u32) -> Vec<(u32, u64)> {
        let resolved = map.resolve(&[path]);
        let hits = resolved
            .get(path)
            .unwrap_or_else(|| panic!("{path} missing"));
        (1..=max)
            .filter_map(|l| hits.get(l).map(|h| (l, h)))
            .collect()
    }

    fn found(map: &CoverageMap, diff_paths: &[&str], path: &str) -> bool {
        map.resolve(diff_paths).contains_key(path)
    }

    /// Whether the candidate `path` floats, or `None` if no file has it.
    fn floating(map: &CoverageMap, path: &str) -> Option<bool> {
        map.reports
            .iter()
            .flat_map(|r| &r.files)
            .flat_map(|f| &f.candidates)
            .find(|c| c.path == path)
            .map(|c| c.floating)
    }

    #[test]
    fn parses_lcov() {
        let text = "TN:\nSF:./src/a.rs\nDA:1,3\nDA:2,0\nDA:3,1,abc\nLF:3\nend_of_record\nSF:/ci/build/src/b.rs\nDA:7,0\nend_of_record\n";
        let map = CoverageMap::parse(text, &none()).unwrap();
        assert_eq!(hits_upto(&map, "src/a.rs", 9), vec![(1, 3), (2, 0), (3, 1)]);
        assert_eq!(hits_upto(&map, "src/b.rs", 9), vec![(7, 0)]);
    }

    #[test]
    fn lcov_errors_are_clean() {
        let e = CoverageMap::parse("SF:a.rs\nDA:x,1\n", &none()).unwrap_err();
        assert_eq!(e.to_string(), "line 2: malformed DA: record `x,1`");
        let e = CoverageMap::parse("DA:1,1\nSF:a.rs\n", &none()).unwrap_err();
        assert_eq!(e.to_string(), "line 1: DA: outside of a SF: record");
    }

    #[test]
    fn parses_go_coverprofile_and_strips_module() {
        let text = "mode: set\nexample.com/app/config/env.go:3.20,5.2 1 1\nexample.com/app/config/env.go:7.2,8.10 2 0\n";
        let map =
            CoverageMap::parse(text, &PathContext::with_go_module("example.com/app")).unwrap();
        assert_eq!(
            hits_upto(&map, "config/env.go", 9),
            vec![(3, 1), (4, 1), (5, 1), (7, 0), (8, 0)]
        );
        assert_eq!(floating(&map, "config/env.go"), Some(false));
    }

    #[test]
    fn go_module_path_matches_by_inferred_root_without_go_mod() {
        let text = "mode: count\nexample.com/app/config/env.go:3.1,3.9 1 4\n";
        let map = CoverageMap::parse(text, &none()).unwrap();
        assert_eq!(hits_upto(&map, "config/env.go", 5), vec![(3, 4)]);
        // Whole path components only.
        assert!(!found(&map, &["nv.go"], "nv.go"));
        assert!(!found(&map, &["g/env.go"], "g/env.go"));
    }

    #[test]
    fn go_rejects_duplicate_mode_header() {
        let e =
            CoverageMap::parse("mode: set\na.go:1.1,1.5 1 1\nmode: set\n", &none()).unwrap_err();
        assert_eq!(e.to_string(), "line 3: duplicate `mode:` header");
        let e = CoverageMap::parse("mode: set\nmode: count\n", &none()).unwrap_err();
        assert_eq!(e.to_string(), "line 2: duplicate `mode:` header");
    }

    #[test]
    fn go_rejects_column_zero() {
        for bad in ["a.go:1.0,2.1 1 1", "a.go:1.1,2.0 1 1"] {
            let e = CoverageMap::parse(&format!("mode: set\n{bad}\n"), &none()).unwrap_err();
            assert_eq!(
                e.to_string(),
                format!("line 2: malformed coverprofile line `{bad}`")
            );
        }
    }

    #[test]
    fn go_fields_are_validated() {
        for (bad, msg) in [
            ("mode: fast\n", "line 1: invalid coverprofile mode `fast`"),
            (
                "mode: set\nnot a line\n",
                "line 2: malformed coverprofile line `not a line`",
            ),
            (
                "mode: set\na.go:9.1,3.1 1 1\n",
                "line 2: malformed coverprofile line `a.go:9.1,3.1 1 1`",
            ),
            (
                "mode: set\na.go:3.9,3.1 1 1\n",
                "line 2: malformed coverprofile line `a.go:3.9,3.1 1 1`",
            ),
            (
                "mode: set\na.go:1.x,3.1 1 1\n",
                "line 2: malformed coverprofile line `a.go:1.x,3.1 1 1`",
            ),
            (
                "mode: set\na.go:1.1,3 1 1\n",
                "line 2: malformed coverprofile line `a.go:1.1,3 1 1`",
            ),
            (
                "mode: set\na.go:1.1,3.1 x 1\n",
                "line 2: malformed coverprofile line `a.go:1.1,3.1 x 1`",
            ),
            (
                "mode: set\na.go:1.1,3.1 1 -1\n",
                "line 2: malformed coverprofile line `a.go:1.1,3.1 1 -1`",
            ),
            (
                "mode: set\na.go:0.1,3.1 1 1\n",
                "line 2: malformed coverprofile line `a.go:0.1,3.1 1 1`",
            ),
            (
                "mode: set\n:1.1,3.1 1 1\n",
                "line 2: malformed coverprofile line `:1.1,3.1 1 1`",
            ),
            (
                "mode: set\na.go:1.1,3.1 1 1 9\n",
                "line 2: malformed coverprofile line `a.go:1.1,3.1 1 1 9`",
            ),
        ] {
            let e = CoverageMap::parse(bad, &none()).unwrap_err();
            assert_eq!(e.to_string(), msg, "{bad:?}");
        }
    }

    #[test]
    fn huge_go_range_is_not_expanded() {
        let text = format!("mode: set\na.go:1.1,{}.1 1 0\n", u32::MAX);
        let map = CoverageMap::parse(&text, &none()).unwrap();
        assert_eq!(map.reports[0].files[0].hits.blocks.len(), 1);
        let diff = format!(
            "--- a/a.go\n+++ b/a.go\n@@ -{0},0 +{0},1 @@\n+x()\n",
            u32::MAX - 1
        );
        let file = &parse(&diff).unwrap()[0];
        let hits = &map.resolve(&["a.go"])["a.go"];
        let cov = changed_line_coverage(file, hits);
        assert_eq!((cov.covered, cov.uncovered), (0, 1));
    }

    #[test]
    fn go_module_is_read_from_go_mod() {
        let dir = std::env::temp_dir().join(format!("bcr-gomod-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("go.mod"),
            "// c\nmodule example.com/x\n\ngo 1.22\n",
        )
        .unwrap();
        assert_eq!(go_module(&dir).as_deref(), Some("example.com/x"));
        let report = dir.join("c.out");
        fs::write(&report, "mode: set\nexample.com/x/a.go:1.1,1.5 1 1\n").unwrap();
        let map = CoverageMap::load(&[&report], Some(&dir)).unwrap();
        assert_eq!(floating(&map, "a.go"), Some(false));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parses_cobertura() {
        let text = r#"<?xml version="1.0"?>
<!DOCTYPE coverage SYSTEM "http://x/coverage.dtd" [ <!ENTITY e SYSTEM "file:///etc/passwd"> ]>
<coverage line-rate="0.5"><!-- <class filename="ignored.py"> -->
  <packages><package name="app"><classes>
    <class name="fmt" filename="app/fmt.py" line-rate="0.5">
      <methods><method name="f"><lines><line number="2" hits="1"/></lines></method></methods>
      <lines>
        <line number="1" hits="1"/>
        <line hits='0' number='2' branch="false" condition-coverage="50% (1/2) -> x"/>
        <line number="3" hits="0"/>
      </lines>
    </class>
    <class name="b" filename="app/a&amp;b&#46;py"><lines><line number="9" hits="2"/></lines></class>
    <class name="c" filename="app/&#x63;.py"><![CDATA[ <line number="1" hits="1"/> ]]></class>
  </classes></package></packages>
</coverage>"#;
        let map = CoverageMap::parse(text, &none()).unwrap();
        assert_eq!(
            hits_upto(&map, "app/fmt.py", 9),
            vec![(1, 1), (2, 1), (3, 0)]
        );
        assert_eq!(hits_upto(&map, "app/a&b.py", 9), vec![(9, 2)]);
        // CDATA content is text, not a <line>.
        assert_eq!(hits_upto(&map, "app/c.py", 9), vec![]);
        assert!(!found(&map, &["ignored.py"], "ignored.py"));
    }

    #[test]
    fn cobertura_sources_resolve_relative_filenames() {
        let text = r#"<coverage><sources><source>/home/ci/repo/src</source><source><![CDATA[lib]]></source></sources>
<packages><package><classes><class filename="pkg/m.py"><lines><line number="4" hits="3"/></lines></class></classes></package></packages></coverage>"#;
        let map = CoverageMap::parse(text, &none()).unwrap();
        assert_eq!(hits_upto(&map, "src/pkg/m.py", 5), vec![(4, 3)]);
        assert_eq!(hits_upto(&map, "lib/pkg/m.py", 5), vec![(4, 3)]);
        // Both roots match changed files: ambiguous, so no coverage at all.
        let both = map.resolve(&["src/pkg/m.py", "lib/pkg/m.py"]);
        assert!(both.is_empty(), "{both:?}");
        // Hits are not copied per source.
        assert_eq!(map.reports[0].files.len(), 1);
        assert_eq!(map.reports[0].files[0].candidates.len(), 2);
    }

    #[test]
    fn many_comments_do_not_overflow_the_stack() {
        let text = format!(
            "{}<coverage>{}</coverage>",
            "<!-- c --><?pi x?>".repeat(200_000),
            "<!-- c -->".repeat(200_000)
        );
        assert!(CoverageMap::parse(&text, &none()).is_ok());
    }

    #[test]
    fn text_outside_root_is_rejected_but_bom_is_allowed() {
        for bad in [
            "<coverage></coverage> trailing",
            "<?xml version=\"1.0\"?>junk<coverage></coverage>",
            "<coverage></coverage><![CDATA[x]]>",
        ] {
            let e = CoverageMap::parse(bad, &none()).unwrap_err();
            assert_eq!(e.to_string(), "text outside the root element", "{bad}");
        }
        assert!(CoverageMap::parse("\u{feff}<coverage>\n</coverage>\n", &none()).is_ok());
    }

    #[test]
    fn cobertura_errors_are_clean() {
        for (bad, msg) in [
            (
                "<html></html>",
                "not a Cobertura report: root element is <html>",
            ),
            (
                "<coverage><class filename=\"a.py\"><line number=\"x\" hits=\"1\"/></class></coverage>",
                "malformed <line> in a.py",
            ),
            ("<coverage", "unterminated XML tag"),
            (
                "<coverage><packages><class filename=\"a.py\"><lines><line number=\"1\" hits=\"1\"/>",
                "truncated XML: <lines> is not closed",
            ),
            (
                "<coverage><class filename=\"a.py\"></lines></coverage>",
                "mismatched XML: </lines> closes <class>",
            ),
            ("<coverage><!-- x", "unterminated XML comment"),
            ("<coverage><![CDATA[ x", "unterminated CDATA section"),
            (
                "<coverage><class filename=\"&xxe;\"/></coverage>",
                "unsupported XML entity `&xxe;`",
            ),
            (
                "<coverage><class filename=\"&#xD800;\"/></coverage>",
                "invalid character reference `&#xD800;`",
            ),
            ("<coverage/><coverage/>", "more than one root element"),
            ("<coverage a=1/>", "malformed attributes in <coverage>"),
        ] {
            let e = CoverageMap::parse(bad, &none()).unwrap_err();
            assert_eq!(e.to_string(), msg, "{bad}");
        }
    }

    #[test]
    fn empty_and_unknown_reports_fail() {
        assert_eq!(
            CoverageMap::parse(" \n", &none()).unwrap_err().to_string(),
            "empty coverage report"
        );
        assert!(
            CoverageMap::parse("hello\n", &none())
                .unwrap_err()
                .to_string()
                .starts_with("unknown coverage format")
        );
    }

    #[test]
    fn relative_paths_match_exactly() {
        let map = CoverageMap::parse("SF:vendor/a.py\nDA:1,1\nend_of_record\n", &none()).unwrap();
        assert!(!found(&map, &["a.py"], "a.py"));
        let map = CoverageMap::parse("SF:mod.rs\nDA:1,1\nend_of_record\n", &none()).unwrap();
        assert!(!found(&map, &["src/a/mod.rs"], "src/a/mod.rs"));
    }

    #[test]
    fn floating_root_needs_evidence() {
        // A deeper vendored file never covers an unrelated root file.
        let vendor =
            CoverageMap::parse("SF:/ci/repo/vendor/a.py\nDA:1,1\nend_of_record\n", &none())
                .unwrap();
        assert!(vendor.resolve(&["a.py"]).is_empty());

        let text = "SF:/w/repo/a.py\nDA:1,5\nend_of_record\nSF:/w/repo/vendor/a.py\nDA:1,0\nend_of_record\nSF:/w/repo/b.py\nDA:1,1\nend_of_record\n";
        let map = CoverageMap::parse(text, &none()).unwrap();
        // One bare file name is not enough evidence for a root.
        assert!(map.resolve(&["a.py"]).is_empty());
        // Two diff paths agree on `/w/repo/`.
        let two = map.resolve(&["a.py", "b.py"]);
        assert_eq!(two["a.py"].get(1), Some(5));
        assert_eq!(two["b.py"].get(1), Some(1));
        // A diff path with a directory is evidence too.
        let both = map.resolve(&["a.py", "vendor/a.py"]);
        assert_eq!(both["vendor/a.py"].get(1), Some(0));
        assert_eq!(both["a.py"].get(1), Some(5));
    }

    #[test]
    fn tied_roots_are_ambiguous() {
        let text = "SF:/r/lib/src/a.py\nDA:1,1\nend_of_record\n";
        let map = CoverageMap::parse(text, &none()).unwrap();
        // `/r/` + `lib/src/a.py` and `/r/lib/` + `src/a.py` both fit.
        assert!(map.resolve(&["src/a.py", "lib/src/a.py"]).is_empty());
    }

    #[test]
    fn mixed_absolute_and_relative_reports_merge() {
        let rel =
            CoverageMap::parse("SF:src/a.py\nDA:1,0\nDA:3,0\nend_of_record\n", &none()).unwrap();
        let abs = CoverageMap::parse(
            "SF:/abs/repo/src/a.py\nDA:1,3\nDA:2,0\nend_of_record\n",
            &none(),
        )
        .unwrap();
        let mut map = CoverageMap::default();
        map.reports.extend(rel.reports);
        map.reports.extend(abs.reports);
        assert_eq!(hits_upto(&map, "src/a.py", 5), vec![(1, 3), (2, 0), (3, 0)]);
    }

    #[test]
    fn repo_root_is_stripped_from_absolute_paths() {
        let dir = std::env::temp_dir().join(format!("bcr-root-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let ctx = PathContext::for_repo(Some(&dir));
        let root = fs::canonicalize(&dir).unwrap();
        let text = format!("SF:{}/src/a.py\nDA:1,2\nend_of_record\n", root.display());
        let map = CoverageMap::parse(&text, &ctx).unwrap();
        assert_eq!(floating(&map, "src/a.py"), Some(false));
        assert_eq!(hits_upto(&map, "src/a.py", 1), vec![(1, 2)]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn changed_lines_count_hit_missed_and_skip_non_executable() {
        let diff = "--- a/a.rs\n+++ b/a.rs\n@@ -1,3 +1,7 @@\n ctx\n-old\n+hit\n+missed\n+// comment, no data\n+\n+hit2\n x\n";
        let file = &parse(diff).unwrap()[0];
        let mut hits = LineHits::default();
        for (l, h) in [(1, 9), (2, 1), (3, 0), (5, 0), (6, 2)] {
            hits.add(l, l, h);
        }
        let cov = changed_line_coverage(file, &hits);
        assert_eq!(cov.covered, 2);
        assert_eq!(cov.uncovered, 1);
        assert_eq!(cov.missed_lines, vec![3]);
        assert_eq!(cov.percent(), Some(67));
        let none = changed_line_coverage(file, &LineHits::default());
        assert_eq!(none.percent(), None);
    }

    #[test]
    fn threshold_is_exact_and_overflow_safe() {
        let cov = |covered, uncovered| LineCoverage {
            covered,
            uncovered,
            missed_lines: Vec::new(),
        };
        // 199/250 = 79.6%: displays as 80% but does not reach 80%.
        assert_eq!(cov(199, 51).percent(), Some(80));
        assert!(!cov(199, 51).reaches(80));
        assert!(cov(200, 50).reaches(80));
        let big = cov(u32::MAX, u32::MAX);
        assert_eq!(big.executable(), 2 * u64::from(u32::MAX));
        assert_eq!(big.percent(), Some(50));
        assert!(!cov(0, 0).reaches(0));
    }
}
