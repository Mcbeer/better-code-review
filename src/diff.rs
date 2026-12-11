//! Unified diff parser.

use std::fmt;

use serde::Serialize;

/// Kind of a single line inside a hunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LineKind {
    Context,
    Added,
    Removed,
}

/// One line of a hunk, with its line numbers on each side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiffLine {
    pub kind: LineKind,
    pub text: String,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    /// The line was followed by `\ No newline at end of file`.
    pub no_newline: bool,
}

/// One `@@ ... @@` hunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Hunk {
    pub header: String,
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    pub lines: Vec<DiffLine>,
}

impl Hunk {
    /// Number of added plus removed lines.
    pub fn changed_lines(&self) -> usize {
        self.lines
            .iter()
            .filter(|l| l.kind != LineKind::Context)
            .count()
    }

    pub fn added(&self) -> impl Iterator<Item = &str> {
        self.lines_of(LineKind::Added)
    }

    pub fn removed(&self) -> impl Iterator<Item = &str> {
        self.lines_of(LineKind::Removed)
    }

    fn lines_of(&self, kind: LineKind) -> impl Iterator<Item = &str> {
        self.lines
            .iter()
            .filter(move |l| l.kind == kind)
            .map(|l| l.text.as_str())
    }

    /// The old side of the hunk as text, with the rows that were removed.
    pub fn old_side(&self) -> Side {
        self.side(LineKind::Removed)
    }

    /// The new side of the hunk as text, with the rows that were added.
    pub fn new_side(&self) -> Side {
        self.side(LineKind::Added)
    }

    fn side(&self, changed: LineKind) -> Side {
        let mut side = Side {
            text: String::new(),
            changed_rows: Vec::new(),
            line_index: Vec::new(),
        };
        for (i, line) in self.lines.iter().enumerate() {
            if line.kind == LineKind::Context || line.kind == changed {
                side.text.push_str(&line.text);
                side.text.push('\n');
                side.changed_rows.push(line.kind == changed);
                side.line_index.push(i);
            }
        }
        side
    }

    /// The hunk as unified diff text (header plus prefixed lines).
    pub fn to_patch(&self) -> String {
        let mut out = self.header.clone();
        for line in &self.lines {
            out.push('\n');
            out.push(match line.kind {
                LineKind::Context => ' ',
                LineKind::Added => '+',
                LineKind::Removed => '-',
            });
            out.push_str(&line.text);
            if line.no_newline {
                out.push_str("\n\\ No newline at end of file");
            }
        }
        out
    }
}

/// One side (old or new) of a hunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Side {
    pub text: String,
    /// `changed_rows[row]` is true when that row was removed (old) or added (new).
    pub changed_rows: Vec<bool>,
    /// `line_index[row]` is the index of that row in [`Hunk::lines`].
    pub line_index: Vec<usize>,
}

impl Side {
    pub fn is_changed(&self, row: usize) -> bool {
        self.changed_rows.get(row).copied().unwrap_or(false)
    }
}

/// Change status of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FileStatus {
    Added,
    Deleted,
    Modified,
    Renamed,
}

/// All changes to one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileDiff {
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    pub status: FileStatus,
    pub binary: bool,
    pub hunks: Vec<Hunk>,
}

impl FileDiff {
    /// The most relevant path: the new path, or the old path for deleted files.
    pub fn path(&self) -> &str {
        self.new_path
            .as_deref()
            .or(self.old_path.as_deref())
            .unwrap_or("")
    }

    /// All distinct paths that this change touches.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        let old = self
            .old_path
            .as_deref()
            .filter(|o| Some(*o) != self.new_path.as_deref());
        self.new_path.as_deref().into_iter().chain(old)
    }

    fn empty() -> Self {
        Self {
            old_path: None,
            new_path: None,
            status: FileStatus::Modified,
            binary: false,
            hunks: Vec::new(),
        }
    }

    fn finalize(mut self, header_line: usize) -> Result<Self, ParseError> {
        if self.old_path.is_none() && self.new_path.is_none() {
            return Err(ParseError {
                line: header_line + 1,
                message: "cannot determine the file path of this file section".into(),
            });
        }
        self.status = match (&self.old_path, &self.new_path) {
            (None, Some(_)) => FileStatus::Added,
            (Some(_), None) => FileStatus::Deleted,
            (Some(o), Some(n)) if o != n => FileStatus::Renamed,
            _ => FileStatus::Modified,
        };
        Ok(self)
    }
}

/// A malformed diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    /// 1-based input line number.
    pub line: usize,
    pub message: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid diff at line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for ParseError {}

/// Lines still expected in the current hunk, and the next line numbers.
struct HunkState {
    old_left: u32,
    new_left: u32,
    old_next: u32,
    new_next: u32,
}

/// Parse a unified diff (as produced by `git diff` or `diff -u`).
pub fn parse(input: &str) -> Result<Vec<FileDiff>, ParseError> {
    let mut files = Vec::new();
    // The current file and the index of its first header line.
    let mut current: Option<(FileDiff, usize)> = None;
    let mut state: Option<HunkState> = None;
    // Whether `---`/`+++` paths carry `a/`/`b/` prefixes.
    let mut strip_prefixes = true;
    let mut after_hunk_line = false;
    let mut lines = input.lines().enumerate().peekable();
    let err = |line: usize, message: String| ParseError {
        line: line + 1,
        message,
    };
    let mut finish = |current: Option<(FileDiff, usize)>| -> Result<(), ParseError> {
        if let Some((file, start)) = current {
            files.push(file.finalize(start)?);
        }
        Ok(())
    };

    while let Some((n, line)) = lines.next() {
        if line.starts_with('\\') && after_hunk_line {
            if let Some(last) = current
                .as_mut()
                .and_then(|(f, _)| f.hunks.last_mut())
                .and_then(|h| h.lines.last_mut())
            {
                last.no_newline = true;
            }
            continue;
        }
        after_hunk_line = false;

        if let Some(s) = state.as_mut() {
            let hunk = current
                .as_mut()
                .and_then(|(f, _)| f.hunks.last_mut())
                .expect("hunk state implies a hunk");
            let diff_line = hunk_line(line, s).map_err(|m| err(n, m))?;
            hunk.lines.push(diff_line);
            after_hunk_line = true;
            if s.old_left == 0 && s.new_left == 0 {
                state = None;
            }
            continue;
        }

        if let Some(rest) = line.strip_prefix("diff --git ") {
            finish(current.take())?;
            let mut file = FileDiff::empty();
            // A header that cannot be split has no `a/`/`b/` prefixes.
            strip_prefixes = false;
            if let Some((old, new, prefixed)) = split_git_header(rest) {
                file.old_path = Some(old);
                file.new_path = Some(new);
                strip_prefixes = prefixed;
            }
            current = Some((file, n));
        } else if line.starts_with("--- ")
            && lines
                .peek()
                .is_some_and(|(_, next)| next.starts_with("+++ "))
        {
            let starts_new_file = current.as_ref().is_none_or(|(f, _)| !f.hunks.is_empty());
            if starts_new_file {
                // A plain diff without a `diff --git` header.
                strip_prefixes = true;
            }
            let old = parse_path(&line[4..], strip_prefixes);
            let new = lines
                .next()
                .and_then(|(_, l)| parse_path(&l[4..], strip_prefixes));
            if starts_new_file {
                finish(current.take())?;
                current = Some((FileDiff::empty(), n));
            }
            if let Some((file, _)) = current.as_mut() {
                file.old_path = old;
                file.new_path = new;
            }
        } else if line.starts_with("@@ ") {
            let (file, _) = current
                .as_mut()
                .ok_or_else(|| err(n, "hunk without a file header".into()))?;
            let hunk = parse_hunk_header(line).map_err(|m| err(n, m))?;
            if hunk.old_lines > 0 || hunk.new_lines > 0 {
                state = Some(HunkState {
                    old_left: hunk.old_lines,
                    new_left: hunk.new_lines,
                    old_next: hunk.old_start,
                    new_next: hunk.new_start,
                });
            }
            file.hunks.push(hunk);
        } else if let Some((file, _)) = current.as_mut() {
            if !file.hunks.is_empty() && line.starts_with(['+', '-', ' ']) {
                return Err(err(
                    n,
                    "hunk has more lines than its header declares".into(),
                ));
            }
            apply_extended_header(file, line);
        }
    }
    if let Some(s) = state {
        return Err(ParseError {
            line: input.lines().count(),
            message: format!(
                "truncated hunk: {} old and {} new lines missing",
                s.old_left, s.new_left
            ),
        });
    }
    finish(current)?;
    Ok(files)
}

/// Parse one hunk body line and advance the hunk state.
fn hunk_line(line: &str, s: &mut HunkState) -> Result<DiffLine, String> {
    let (kind, text) = match line.chars().next() {
        Some('+') => (LineKind::Added, &line[1..]),
        Some('-') => (LineKind::Removed, &line[1..]),
        Some(' ') => (LineKind::Context, &line[1..]),
        None => (LineKind::Context, ""),
        Some(_) => {
            return Err(format!(
                "truncated hunk: {} old and {} new lines missing",
                s.old_left, s.new_left
            ));
        }
    };
    let uses_old = kind != LineKind::Added;
    let uses_new = kind != LineKind::Removed;
    if (uses_old && s.old_left == 0) || (uses_new && s.new_left == 0) {
        return Err("hunk has more lines than its header declares".into());
    }
    let old_line = uses_old.then_some(s.old_next);
    let new_line = uses_new.then_some(s.new_next);
    // The header check guarantees that start + count fits in u32.
    if uses_old {
        s.old_left -= 1;
        s.old_next += 1;
    }
    if uses_new {
        s.new_left -= 1;
        s.new_next += 1;
    }
    Ok(DiffLine {
        kind,
        text: text.to_string(),
        old_line,
        new_line,
        no_newline: false,
    })
}

fn apply_extended_header(file: &mut FileDiff, line: &str) {
    if line.starts_with("new file mode") {
        file.old_path = None;
    } else if line.starts_with("deleted file mode") {
        file.new_path = None;
    } else if let Some(p) = line.strip_prefix("rename from ") {
        file.old_path = Some(decode_path(p));
    } else if let Some(p) = line.strip_prefix("rename to ") {
        file.new_path = Some(decode_path(p));
    } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
        file.binary = true;
    }
}

/// Split `a/<old> b/<new>` from a `diff --git` header. Paths may be Git-quoted.
/// Headers without `a/` and `b/` prefixes (`diff.noprefix`) keep the paths as is.
/// The flag tells whether the header used the prefixes.
fn split_git_header(rest: &str) -> Option<(String, String, bool)> {
    let (old, new) = if rest.starts_with('"') {
        let (old, tail) = take_quoted(rest)?;
        (old, decode_path(tail.strip_prefix(' ')?))
    } else if let Some(idx) = rest.find(" \"") {
        (rest[..idx].to_string(), decode_path(&rest[idx + 1..]))
    } else {
        split_unquoted(rest)?
    };
    match (old.strip_prefix("a/"), new.strip_prefix("b/")) {
        (Some(o), Some(n)) => Some((o.to_string(), n.to_string(), true)),
        _ => Some((old, new, false)),
    }
}

/// Unquoted paths may contain spaces. Prefer the split where both sides name
/// the same path, which is the case for every change except renames.
fn split_unquoted(rest: &str) -> Option<(String, String)> {
    let half = rest.len().checked_sub(1)? / 2;
    if let (Some(a), Some(b)) = (rest.get(..half), rest.get(half + 1..))
        && rest.as_bytes().get(half) == Some(&b' ')
        && (a == b
            || a.strip_prefix("a/")
                .is_some_and(|a| Some(a) == b.strip_prefix("b/")))
    {
        return Some((a.to_string(), b.to_string()));
    }
    let idx = rest.find(" b/")?;
    Some((rest[..idx].to_string(), rest[idx + 1..].to_string()))
}

/// Path from a `---`/`+++` line. `None` for `/dev/null`.
/// `strip_prefixes` removes a leading `a/` or `b/`.
fn parse_path(raw: &str, strip_prefixes: bool) -> Option<String> {
    let path = if raw.starts_with('"') {
        decode_path(raw)
    } else {
        raw.split('\t').next().unwrap_or(raw).trim_end().to_string()
    };
    if path == "/dev/null" {
        return None;
    }
    if !strip_prefixes {
        return Some(path);
    }
    let stripped = path
        .strip_prefix("a/")
        .or_else(|| path.strip_prefix("b/"))
        .unwrap_or(&path);
    Some(stripped.to_string())
}

/// Decode a path that may be Git-quoted.
fn decode_path(raw: &str) -> String {
    match take_quoted(raw) {
        Some((path, _)) => path,
        None => raw.to_string(),
    }
}

/// Decode a leading Git C-style quoted string. Returns the value and the rest.
fn take_quoted(s: &str) -> Option<(String, &str)> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut out = Vec::new();
    let mut i = 1;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Some((String::from_utf8_lossy(&out).into_owned(), &s[i + 1..])),
            b'\\' => {
                let c = *bytes.get(i + 1)?;
                i += 2;
                out.push(match c {
                    b'a' => 0x07,
                    b'b' => 0x08,
                    b't' => b'\t',
                    b'n' => b'\n',
                    b'v' => 0x0b,
                    b'f' => 0x0c,
                    b'r' => b'\r',
                    b'0'..=b'7' => {
                        let digits = s.get(i - 1..i + 2)?;
                        i += 2;
                        u8::from_str_radix(digits, 8).ok()?
                    }
                    other => other,
                });
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    None
}

fn parse_hunk_header(line: &str) -> Result<Hunk, String> {
    let invalid = || format!("invalid hunk header `{line}`");
    let body = line.strip_prefix("@@ -").ok_or_else(invalid)?;
    let end = body.find(" @@").ok_or_else(invalid)?;
    let (old, new) = body[..end].split_once(" +").ok_or_else(invalid)?;
    let (old_start, old_lines) = parse_range(old).ok_or_else(invalid)?;
    let (new_start, new_lines) = parse_range(new).ok_or_else(invalid)?;
    if old_start.checked_add(old_lines).is_none() || new_start.checked_add(new_lines).is_none() {
        return Err(format!("hunk range overflows in `{line}`"));
    }
    Ok(Hunk {
        header: line.to_string(),
        old_start,
        old_lines,
        new_start,
        new_lines,
        lines: Vec::new(),
    })
}

fn parse_range(range: &str) -> Option<(u32, u32)> {
    match range.split_once(',') {
        Some((start, len)) => Some((start.parse().ok()?, len.parse().ok()?)),
        None => Some((range.parse().ok()?, 1)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIT_DIFF: &str = "\
diff --git a/src/lib.rs b/src/lib.rs
index 111..222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,4 @@ fn main()
 fn a() {}
-fn b() {}
+fn b() { x(); }
+fn c() {}
 fn d() {}
@@ -10 +11 @@
--- removed line that looks like a header
+++ added line that looks like a header
diff --git a/new.txt b/new.txt
new file mode 100644
--- /dev/null
+++ b/new.txt
@@ -0,0 +1 @@
+hello
\\ No newline at end of file
diff --git a/old.txt b/old.txt
deleted file mode 100644
--- a/old.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
diff --git a/a.rs b/b.rs
similarity index 100%
rename from a.rs
rename to b.rs
diff --git a/img.png b/img.png
Binary files a/img.png and b/img.png differ
";

    fn ok(input: &str) -> Vec<FileDiff> {
        parse(input).expect("valid diff")
    }

    #[test]
    fn parses_files_and_statuses() {
        let files = ok(GIT_DIFF);
        let summary: Vec<_> = files.iter().map(|f| (f.path(), f.status)).collect();
        assert_eq!(
            summary,
            vec![
                ("src/lib.rs", FileStatus::Modified),
                ("new.txt", FileStatus::Added),
                ("old.txt", FileStatus::Deleted),
                ("b.rs", FileStatus::Renamed),
                ("img.png", FileStatus::Modified),
            ]
        );
        assert!(files[4].binary);
    }

    #[test]
    fn parses_hunks_with_line_numbers() {
        let files = ok(GIT_DIFF);
        let hunks = &files[0].hunks;
        assert_eq!(hunks.len(), 2);
        let h = &hunks[0];
        assert_eq!(
            (h.old_start, h.old_lines, h.new_start, h.new_lines),
            (1, 3, 1, 4)
        );
        assert_eq!(h.changed_lines(), 3);
        assert_eq!(h.removed().collect::<Vec<_>>(), vec!["fn b() {}"]);
        let numbers: Vec<_> = h.lines.iter().map(|l| (l.old_line, l.new_line)).collect();
        assert_eq!(
            numbers,
            vec![
                (Some(1), Some(1)),
                (Some(2), None),
                (None, Some(2)),
                (None, Some(3)),
                (Some(3), Some(4)),
            ]
        );
    }

    #[test]
    fn header_like_lines_inside_hunk_are_content() {
        let files = ok(GIT_DIFF);
        let h = &files[0].hunks[1];
        assert_eq!(
            h.removed().collect::<Vec<_>>(),
            vec!["-- removed line that looks like a header"]
        );
        assert_eq!(
            h.added().collect::<Vec<_>>(),
            vec!["++ added line that looks like a header"]
        );
    }

    #[test]
    fn parses_plain_unified_diff_without_git_header() {
        let diff = "--- a.py\t2024-01-01\n+++ a.py\t2024-01-02\n@@ -1 +1 @@\n-x = 1\n+x = 2\n";
        let files = ok(diff);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path(), "a.py");
        assert_eq!(files[0].hunks[0].changed_lines(), 2);
    }

    #[test]
    fn hunk_sides_mark_changed_rows() {
        let files = ok(GIT_DIFF);
        let h = &files[0].hunks[0];
        let old = h.old_side();
        assert_eq!(old.text, "fn a() {}\nfn b() {}\nfn d() {}\n");
        assert_eq!(old.changed_rows, vec![false, true, false]);
        assert_eq!(old.line_index, vec![0, 1, 4]);
        let new = h.new_side();
        assert_eq!(new.changed_rows, vec![false, true, true, false]);
        assert_eq!(new.line_index, vec![0, 2, 3, 4]);
        assert!(new.is_changed(2));
        assert!(!new.is_changed(9));
    }

    #[test]
    fn hunk_to_patch_round_trips() {
        let files = ok(GIT_DIFF);
        assert_eq!(
            files[0].hunks[0].to_patch(),
            "@@ -1,3 +1,4 @@ fn main()\n fn a() {}\n-fn b() {}\n+fn b() { x(); }\n+fn c() {}\n fn d() {}"
        );
    }

    #[test]
    fn keeps_no_newline_markers() {
        let files = ok(GIT_DIFF);
        assert_eq!(
            files[1].hunks[0].to_patch(),
            "@@ -0,0 +1 @@\n+hello\n\\ No newline at end of file"
        );
        let diff = "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n\\ No newline at end of file\n+b\n\\ No newline at end of file\n";
        assert_eq!(
            ok(diff)[0].hunks[0].to_patch(),
            "@@ -1 +1 @@\n-a\n\\ No newline at end of file\n+b\n\\ No newline at end of file"
        );
    }

    #[test]
    fn empty_input_gives_no_files() {
        assert!(ok("").is_empty());
    }

    #[test]
    fn huge_line_numbers_are_an_error_not_a_panic() {
        let diff = "--- a/x\n+++ b/x\n@@ -4294967295,2 +4294967295,2 @@\n a\n b\n";
        let e = parse(diff).unwrap_err();
        assert_eq!(e.line, 3);
        assert!(e.message.contains("overflows"), "{e}");
        let diff = "--- a/x\n+++ b/x\n@@ -99999999999 +1 @@\n-a\n+b\n";
        assert!(
            parse(diff)
                .unwrap_err()
                .message
                .contains("invalid hunk header")
        );
    }

    #[test]
    fn largest_valid_line_number_parses() {
        let diff = "--- a/x\n+++ b/x\n@@ -4294967294 +4294967294 @@\n-a\n+b\n";
        let h = &ok(diff)[0].hunks[0];
        assert_eq!(h.lines[1].new_line, Some(u32::MAX - 1));
    }

    #[test]
    fn truncated_hunk_is_an_error() {
        let at_eof = "--- a/x\n+++ b/x\n@@ -1,3 +1,3 @@\n a\n-b\n";
        assert!(
            parse(at_eof)
                .unwrap_err()
                .message
                .contains("truncated hunk")
        );
        let before_next_file = "--- a/x\n+++ b/x\n@@ -1,3 +1,3 @@\n a\ndiff --git a/y b/y\n";
        let e = parse(before_next_file).unwrap_err();
        assert_eq!(e.line, 5);
        assert!(e.message.contains("truncated hunk"), "{e}");
    }

    #[test]
    fn too_many_lines_for_one_side_is_an_error() {
        let diff = "--- a/x\n+++ b/x\n@@ -1 +1,2 @@\n-a\n-b\n+c\n";
        assert!(parse(diff).unwrap_err().message.contains("more lines"));
    }

    #[test]
    fn surplus_lines_after_complete_hunk_are_an_error() {
        let diff = "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-x\n+y\n+extra\n";
        let e = parse(diff).unwrap_err();
        assert_eq!(e.line, 6);
        assert!(e.message.contains("more lines"), "{e}");
        for surplus in ["-extra", " extra"] {
            let diff = format!("--- a/x\n+++ b/x\n@@ -1 +1 @@\n-x\n+y\n{surplus}\n");
            assert!(parse(&diff).is_err(), "{surplus}");
        }
    }

    #[test]
    fn complete_hunk_may_be_followed_by_marker_and_headers() {
        let diff = "\
--- a/x
+++ b/x
@@ -1 +1 @@
-x
+y
\\ No newline at end of file
@@ -5 +5 @@
-a
+b
--- a/z
+++ b/z
@@ -1 +1 @@
-c
+d

diff --git a/w b/w
";
        let files = ok(diff);
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].hunks.len(), 2);
    }

    #[test]
    fn parses_noprefix_header_only_changes() {
        let diff = "\
diff --git .github/workflows/ci.yml .github/workflows/ci.yml
old mode 100644
new mode 100755
diff --git img.png img.png
Binary files img.png and img.png differ
";
        let files = ok(diff);
        assert_eq!(files[0].path(), ".github/workflows/ci.yml");
        assert_eq!(files[0].status, FileStatus::Modified);
        assert_eq!(files[1].path(), "img.png");
        assert!(files[1].binary);
    }

    #[test]
    fn noprefix_content_diff_keeps_real_a_and_b_dirs() {
        let diff = "\
diff --git a/components/api.ts a/components/api.ts
index 111..222 100644
--- a/components/api.ts
+++ a/components/api.ts
@@ -1 +1 @@
-x
+y
diff --git b/util.ts b/util.ts
--- b/util.ts
+++ b/util.ts
@@ -1 +1 @@
-x
+y
diff --git new.ts new.ts
new file mode 100644
--- /dev/null
+++ new.ts
@@ -0,0 +1 @@
+z
";
        let files = ok(diff);
        assert_eq!(files[0].path(), "a/components/api.ts");
        assert_eq!(files[0].status, FileStatus::Modified);
        assert_eq!(files[1].path(), "b/util.ts");
        assert_eq!(files[2].path(), "new.ts");
        assert_eq!(files[2].status, FileStatus::Added);
    }

    #[test]
    fn prefixed_and_plain_diffs_still_strip_prefixes() {
        let diff = "\
diff --git a/a/x.ts b/a/x.ts
--- a/a/x.ts
+++ b/a/x.ts
@@ -1 +1 @@
-x
+y
--- a/plain.py
+++ b/plain.py
@@ -1 +1 @@
-x
+y
";
        let files = ok(diff);
        assert_eq!(files[0].path(), "a/x.ts");
        assert_eq!(files[1].path(), "plain.py");
    }

    #[test]
    fn unresolvable_file_path_is_an_error() {
        let diff = "diff --git old.rs new.rs\nold mode 100644\nnew mode 100755\n";
        let e = parse(diff).unwrap_err();
        assert_eq!(e.line, 1);
        assert!(e.message.contains("cannot determine the file path"), "{e}");
    }

    #[test]
    fn decodes_quoted_paths_in_header_only_changes() {
        let diff = "\
diff --git \"a/.github/workflows/d\\303\\251ploy \\\"x\\\".yml\" \"b/.github/workflows/d\\303\\251ploy \\\"x\\\".yml\"
old mode 100644
new mode 100755
diff --git \"a/img\\tone.png\" \"b/img\\tone.png\"
Binary files \"a/img\\tone.png\" and \"b/img\\tone.png\" differ
diff --git a/my file.txt b/my file.txt
old mode 100644
new mode 100755
";
        let files = ok(diff);
        assert_eq!(files[0].path(), ".github/workflows/déploy \"x\".yml");
        assert_eq!(files[0].status, FileStatus::Modified);
        assert_eq!(files[1].path(), "img\tone.png");
        assert!(files[1].binary);
        assert_eq!(files[2].path(), "my file.txt");
    }

    #[test]
    fn decodes_quoted_renames() {
        let diff = "\
diff --git \"a/old n\\303\\244me.rs\" b/new.rs
similarity index 100%
rename from \"old n\\303\\244me.rs\"
rename to new.rs
";
        let f = &ok(diff)[0];
        assert_eq!(f.old_path.as_deref(), Some("old näme.rs"));
        assert_eq!(f.new_path.as_deref(), Some("new.rs"));
        assert_eq!(f.status, FileStatus::Renamed);
    }

    #[test]
    fn decodes_quoted_minus_plus_paths() {
        let diff = "--- \"a/sp ace\\\\.py\"\n+++ \"b/sp ace\\\\.py\"\n@@ -1 +1 @@\n-a\n+b\n";
        assert_eq!(ok(diff)[0].path(), "sp ace\\.py");
    }
}
