//! Code around a hunk, read from the checkout: the header of the enclosing
//! function, method, class or impl, and a few lines before the hunk.
//!
//! The file is read only from inside the repository root: no `..`, no
//! absolute path, no symlinks, at most [`MAX_FILE_BYTES`]. Context is given
//! only when the checkout matches every new-side line of the hunk, so a
//! stale checkout never adds wrong code.

use std::fs::File;
use std::io::Read;
use std::path::{Component, Path};

use tree_sitter::{Node, Point, Tree};

use crate::lang::Lang;
use crate::score::HunkReport;

const MAX_FILE_BYTES: u64 = 1024 * 1024;
/// Lines shown before a hunk inside a known enclosing item.
const ENCLOSING_WINDOW: u32 = 15;
/// Lines shown before a hunk when no enclosing item is known.
const PLAIN_WINDOW: u32 = 5;
/// Most header lines of an enclosing item.
const MAX_HEADER_LINES: u32 = 4;

/// A checked-out source file that gives context to hunks.
pub struct SourceFile {
    lang: Option<Lang>,
    tree: Option<Tree>,
    lines: Vec<String>,
}

impl SourceFile {
    /// Read `path` (relative to `root`) safely, or `None` when the path is
    /// unsafe, missing, not a regular file or too large.
    pub fn read(root: &Path, path: &str) -> Option<Self> {
        Some(Self::new(path, &read_in_repo(root, path)?))
    }

    fn new(path: &str, text: &str) -> Self {
        let lang = Lang::from_path(path);
        Self {
            lang,
            tree: lang.and_then(|l| l.parse(text)),
            lines: text.lines().map(str::to_string).collect(),
        }
    }

    /// Unchanged lines before `hunk` as `(line number, text)`, in order:
    /// the enclosing item's header, then up to [`ENCLOSING_WINDOW`] lines
    /// (or [`PLAIN_WINDOW`] without a known item). Empty when the checkout
    /// does not match the hunk.
    pub fn context(&self, hunk: &HunkReport) -> Vec<(u32, &str)> {
        let Some(anchors) = self.matched_anchors(hunk) else {
            return Vec::new();
        };
        let start = if hunk.new_lines == 0 {
            hunk.new_start.saturating_add(1)
        } else {
            hunk.new_start
        };
        let mut picked: Vec<u32> = Vec::new();
        let (window, floor) = match self.enclosing_header(&anchors, start) {
            Some((first, last)) => {
                picked.extend(first..=last);
                (ENCLOSING_WINDOW, last + 1)
            }
            None => (PLAIN_WINDOW, 1),
        };
        picked.extend(start.saturating_sub(window).max(floor)..start);
        picked
            .into_iter()
            .filter_map(|n| Some((n, self.line(n)?)))
            .collect()
    }

    fn line(&self, n: u32) -> Option<&str> {
        let i = usize::try_from(n).ok()?.checked_sub(1)?;
        self.lines.get(i).map(String::as_str)
    }

    /// Changed new-side line numbers of `hunk` (added lines, or the lines
    /// next to a deletion), or `None` when any new-side line (context or
    /// added) differs from the checkout, or when the hunk has no new-side
    /// line to check (a deletion without context).
    fn matched_anchors(&self, hunk: &HunkReport) -> Option<Vec<u32>> {
        let mut n = hunk.new_start;
        let mut prev: Option<u32> = None;
        let mut pending = false;
        let mut anchors = Vec::new();
        for raw in hunk.patch.split('\n').skip(1) {
            let mut chars = raw.chars();
            let kind = chars.next();
            let text = chars.as_str();
            match kind {
                Some(' ' | '+') => {
                    if self.line(n).map(strip_cr) != Some(strip_cr(text)) {
                        return None;
                    }
                    if kind == Some('+') || pending {
                        anchors.push(n);
                        pending = false;
                    }
                    prev = Some(n);
                    n = n.checked_add(1)?;
                }
                Some('-') => match prev {
                    Some(p) => anchors.push(p),
                    None => pending = true,
                },
                _ => {}
            }
        }
        // No checked new-side line: nothing proves the checkout matches.
        prev?;
        if anchors.is_empty() {
            anchors.push(hunk.new_start);
        }
        Some(anchors)
    }

    /// First and last header line of the smallest enclosing item that
    /// spans all `anchors` and starts before line `start`.
    fn enclosing_header(&self, anchors: &[u32], start: u32) -> Option<(u32, u32)> {
        let lang = self.lang?;
        let tree = self.tree.as_ref()?;
        let lo = *anchors.iter().min()?;
        let hi = *anchors.iter().max()?;
        let lo_line = self.line(lo)?;
        let hi_line = self.line(hi)?;
        let from = Point::new(lo as usize - 1, lo_line.len() - lo_line.trim_start().len());
        let to = Point::new(hi as usize - 1, hi_line.trim_end().len());
        let mut node = tree.root_node().descendant_for_point_range(from, to);
        while let Some(n) = node {
            let first = n.start_position().row as u32 + 1;
            if first < start && is_enclosing(lang, n.kind()) {
                let last = header_end(lang, n)
                    .min(first + MAX_HEADER_LINES - 1)
                    .min(start - 1);
                return Some((first, last));
            }
            node = n.parent();
        }
        None
    }
}

fn strip_cr(s: &str) -> &str {
    s.strip_suffix('\r').unwrap_or(s)
}

/// Item kinds whose header names the code around a hunk.
fn is_enclosing(lang: Lang, kind: &str) -> bool {
    match lang {
        Lang::Rust => matches!(
            kind,
            "function_item" | "impl_item" | "trait_item" | "mod_item" | "struct_item" | "enum_item"
        ),
        Lang::TypeScript | Lang::Tsx => matches!(
            kind,
            "function_declaration"
                | "generator_function_declaration"
                | "function_expression"
                | "arrow_function"
                | "method_definition"
                | "class_declaration"
                | "abstract_class_declaration"
                | "class"
                | "interface_declaration"
        ),
        Lang::Python => matches!(kind, "function_definition" | "class_definition"),
        Lang::Go => matches!(
            kind,
            "function_declaration" | "method_declaration" | "func_literal" | "type_declaration"
        ),
    }
}

/// Last header line (1-based) of an item: up to the line that opens its
/// body. In Python the body starts on the line after the header.
fn header_end(lang: Lang, node: Node<'_>) -> u32 {
    let first = node.start_position().row as u32 + 1;
    let Some(body) = node.child_by_field_name("body") else {
        return first;
    };
    let body_line = body.start_position().row as u32 + 1;
    if lang == Lang::Python {
        body_line.saturating_sub(1).max(first)
    } else {
        body_line.max(first)
    }
}

/// Text of a regular file inside `root`. Rejects absolute paths, `..`, any
/// symlink on the way, non-regular files, and files over
/// [`MAX_FILE_BYTES`]. Checks run on the opened handle, so a path swapped
/// after the check cannot lead elsewhere.
fn read_in_repo(root: &Path, rel: &str) -> Option<String> {
    let mut names = Vec::new();
    for part in Path::new(rel).components() {
        let Component::Normal(name) = part else {
            return None;
        };
        names.push(name);
    }
    let file = open_no_follow(root, &names)?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() as u64 <= MAX_FILE_BYTES).then_some(text)
}

/// Open `root/names...` one component at a time with `openat`, never
/// following a symlink below `root`. The leaf opens non-blocking, so a FIFO
/// cannot hang the read before the regular-file check.
#[cfg(unix)]
fn open_no_follow(root: &Path, names: &[&std::ffi::OsStr]) -> Option<File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    fn open_at(dir: Option<&OwnedFd>, name: &[u8], flags: libc::c_int) -> Option<OwnedFd> {
        let name = CString::new(name).ok()?;
        let at = dir.map_or(libc::AT_FDCWD, |d| d.as_raw_fd());
        // SAFETY: `name` is a valid C string and `at` is AT_FDCWD or an
        // open directory descriptor that outlives this call.
        let fd = unsafe { libc::openat(at, name.as_ptr(), flags | libc::O_CLOEXEC) };
        // SAFETY: a non-negative result is a new descriptor that we own.
        (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
    }

    let (leaf, dirs) = names.split_last()?;
    // The root is given by the user, so it may itself be a symlink.
    let mut dir = open_at(
        None,
        root.as_os_str().as_bytes(),
        libc::O_RDONLY | libc::O_DIRECTORY,
    )?;
    for name in dirs {
        dir = open_at(
            Some(&dir),
            name.as_bytes(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        )?;
    }
    let fd = open_at(
        Some(&dir),
        leaf.as_bytes(),
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
    )?;
    Some(File::from(fd))
}

/// Without `openat` and `O_NOFOLLOW`, no file is read.
#[cfg(not(unix))]
fn open_no_follow(_root: &Path, _names: &[&std::ffi::OsStr]) -> Option<File> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signal::Tier;
    use std::fs;

    fn hunk(new_start: u32, new_lines: u32, body: &str) -> HunkReport {
        HunkReport {
            index: 0,
            header: format!("@@ -1 +{new_start},{new_lines} @@"),
            old_start: 1,
            old_lines: 1,
            new_start,
            new_lines,
            score: 0,
            tier: Tier::Low,
            reasons: Vec::new(),
            patch: format!("@@ -1 +{new_start},{new_lines} @@\n{body}"),
        }
    }

    fn texts<'a>(ctx: &[(u32, &'a str)]) -> Vec<&'a str> {
        ctx.iter().map(|(_, t)| *t).collect()
    }

    /// A file with a header on line 1, statements `x2`..`x30` (indent and
    /// `end` form a valid statement), a hunk that changes line 31, and
    /// `close` after it.
    fn long_body(header: &str, indent: &str, end: &str, close: &str) -> (String, HunkReport) {
        let mut src = format!("{header}\n");
        for i in 2..=30 {
            src.push_str(&format!("{indent}x{i}{end}\n"));
        }
        src.push_str(&format!(
            "{indent}changed{end}\n{indent}tail{end}\n{close}\n"
        ));
        let h = hunk(31, 2, &format!("+{indent}changed{end}\n {indent}tail{end}"));
        (src, h)
    }

    #[test]
    fn enclosing_header_and_window_in_every_language() {
        for (path, header, indent, end, close) in [
            ("a.rs", "fn compute(a: u32) -> u32 {", "    ", "();", "}"),
            (
                "a.ts",
                "function compute(a: number): number {",
                "  ",
                "();",
                "}",
            ),
            ("a.js", "class Box {", "  ", " = 1;", "}"),
            ("a.py", "def compute(a):", "    ", "()", ""),
            ("a.go", "func Compute(a int) int {", "\t", "()", "}"),
        ] {
            let (src, h) = long_body(header, indent, end, close);
            let file = SourceFile::new(path, &src);
            let ctx = file.context(&h);
            assert_eq!(ctx.first(), Some(&(1, header)), "{path}: {ctx:?}");
            let numbers: Vec<u32> = ctx.iter().map(|(n, _)| *n).collect();
            let mut want = vec![1];
            want.extend(16..=30);
            assert_eq!(numbers, want, "{path}");
            assert_eq!(ctx.last().unwrap().1, format!("{indent}x30{end}"), "{path}");
        }
    }

    #[test]
    fn smallest_enclosing_item_is_used() {
        let src = "impl Thing {\n    fn first(&self) {\n        a();\n    }\n\n    fn second(&self) {\n        b();\n        c();\n    }\n}\n";
        let h = hunk(8, 2, "+        c();\n     }");
        let file = SourceFile::new("a.rs", src);
        let ctx = file.context(&h);
        assert_eq!(
            texts(&ctx),
            vec!["    fn second(&self) {", "        b();"],
            "{ctx:?}"
        );
    }

    #[test]
    fn multi_line_signature_is_kept() {
        let src =
            "pub fn run(\n    a: u32,\n    b: u32,\n) -> u32 {\n    let x = a;\n    x + b\n}\n";
        let h = hunk(6, 2, "+    x + b\n }");
        let file = SourceFile::new("a.rs", src);
        let ctx = file.context(&h);
        let numbers: Vec<u32> = ctx.iter().map(|(n, _)| *n).collect();
        assert_eq!(numbers, vec![1, 2, 3, 4, 5], "{ctx:?}");
    }

    #[test]
    fn deletion_without_context_gives_no_context() {
        // `-U0` deletion: no new-side line can be checked, so a stale
        // checkout must not add code.
        let stale = "def other():\n    x = 1\n    y = 2\n    z = 3\n";
        let h = hunk(3, 0, "-    gone()");
        assert!(SourceFile::new("a.py", stale).context(&h).is_empty());
    }

    #[test]
    fn deletion_only_hunk_gets_context() {
        let src = "def f():\n    a = 1\n    b = 2\n    c = 3\n";
        let h = hunk(3, 2, "     b = 2\n-    gone()\n     c = 3");
        let file = SourceFile::new("a.py", src);
        let ctx = file.context(&h);
        assert_eq!(texts(&ctx), vec!["def f():", "    a = 1"], "{ctx:?}");
    }

    #[test]
    fn unsupported_language_gets_a_short_window() {
        let src: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        let h = hunk(15, 1, "+line 15");
        let file = SourceFile::new("notes.txt", &src);
        let ctx = file.context(&h);
        let numbers: Vec<u32> = ctx.iter().map(|(n, _)| *n).collect();
        assert_eq!(numbers, vec![10, 11, 12, 13, 14]);
    }

    #[test]
    fn stale_checkout_gives_no_context() {
        let (src, _) = long_body("fn compute() {", "    ", "();", "}");
        let stale = hunk(31, 2, "+    other();\n     tail();");
        assert!(SourceFile::new("a.rs", &src).context(&stale).is_empty());
        let shifted = hunk(30, 2, "+    changed();\n     tail();");
        assert!(SourceFile::new("a.rs", &src).context(&shifted).is_empty());
    }

    fn temp_repo(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("bcr-ctx-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src")).unwrap();
        root
    }

    #[test]
    #[cfg(unix)]
    fn reads_only_regular_files_inside_the_repo() {
        let root = temp_repo("read");
        fs::write(root.join("src/a.rs"), "fn a() {}\n").unwrap();
        fs::write(root.with_extension("secret.rs"), "fn secret() {}\n").unwrap();
        assert!(SourceFile::read(&root, "src/a.rs").is_some());
        assert!(SourceFile::read(&root, "src/missing.rs").is_none());
        assert!(SourceFile::read(&root, "src").is_none(), "directory");
        assert!(SourceFile::read(&root, "").is_none());
        let outside = root.with_extension("secret.rs");
        let name = outside.file_name().unwrap().to_str().unwrap();
        assert!(SourceFile::read(&root, &format!("../{name}")).is_none());
        assert!(SourceFile::read(&root, &format!("src/../../{name}")).is_none());
        assert!(SourceFile::read(&root, outside.to_str().unwrap()).is_none());
        std::os::unix::fs::symlink(&outside, root.join("src/link.rs")).unwrap();
        std::os::unix::fs::symlink(root.join("src"), root.join("dirlink")).unwrap();
        assert!(SourceFile::read(&root, "src/link.rs").is_none());
        assert!(SourceFile::read(&root, "dirlink/a.rs").is_none());
        let big = vec![b'a'; MAX_FILE_BYTES as usize + 1];
        fs::write(root.join("src/big.rs"), big).unwrap();
        assert!(SourceFile::read(&root, "src/big.rs").is_none());
        let fifo = std::ffi::CString::new(
            root.join("src/fifo.rs")
                .into_os_string()
                .into_encoded_bytes(),
        )
        .unwrap();
        // SAFETY: `fifo` is a valid C string.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(SourceFile::read(&root, "src/fifo.rs").is_none(), "fifo");
        let _ = fs::remove_file(outside);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(not(unix))]
    fn reads_nothing_without_unix_no_follow_open() {
        let root = temp_repo("closed");
        fs::write(root.join("src/a.rs"), "fn a() {}\n").unwrap();
        assert!(SourceFile::read(&root, "src/a.rs").is_none());
        let _ = fs::remove_dir_all(&root);
    }
}
