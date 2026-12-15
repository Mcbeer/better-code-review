//! Zero-config test matching: which tests belong to a changed production file.
//!
//! A test matches a production file by naming convention (`foo_test.go`,
//! `foo.test.ts`, `__tests__/foo.ts`, `test_foo.py`, `tests/foo.rs`) or
//! because it imports the module. Rust inline `#[cfg(test)]` tests in the
//! changed file itself also count.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use serde::Serialize;

use super::imports::Imports;
use super::rust_tests::{self, TestItem};
use crate::detectors::is_test_file;
use crate::diff::{FileDiff, Hunk, LineKind};
use crate::lang::Lang;

const MAX_FILE_BYTES: u64 = 1024 * 1024;
const SKIP_DIRS: [&str; 8] = [
    "target",
    "node_modules",
    "vendor",
    "dist",
    "build",
    "venv",
    "__pycache__",
    "out",
];
const TEST_DIRS: [&str; 3] = ["tests", "test", "__tests__"];

/// A test file and the test functions added or changed in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TestRef {
    pub path: String,
    /// Names of added test functions. Empty when only bodies changed.
    pub names: Vec<String>,
}

/// Language families that share test conventions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Go,
    Rust,
    Script,
    Python,
}

impl Family {
    fn of(path: &str) -> Option<Self> {
        Some(match Lang::from_path(path)? {
            Lang::Go => Family::Go,
            Lang::Rust => Family::Rust,
            Lang::TypeScript | Lang::Tsx => Family::Script,
            Lang::Python => Family::Python,
        })
    }
}

/// Directory, file name and module stem of a path.
struct Parts<'a> {
    dir: &'a str,
    name: &'a str,
    family: Family,
}

impl<'a> Parts<'a> {
    fn new(path: &'a str) -> Option<Self> {
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
        Some(Self {
            dir,
            name,
            family: Family::of(path)?,
        })
    }

    fn stem(&self) -> &'a str {
        self.name.split('.').next().unwrap_or(self.name)
    }

    /// Module name of a production file. `mod.rs` and `__init__.py` take
    /// the directory name.
    fn module(&self) -> &'a str {
        match self.name {
            "mod.rs" | "__init__.py" | "index.ts" | "index.js" => {
                self.dir.rsplit('/').next().unwrap_or("")
            }
            _ => self.stem(),
        }
    }

    /// Module that a test file is named after, by convention.
    fn test_subject(&self) -> Option<&'a str> {
        let name = self.name;
        match self.family {
            Family::Go => name.strip_suffix("_test.go"),
            Family::Python => {
                let stem = name.strip_suffix(".py")?;
                stem.strip_prefix("test_").or(stem.strip_suffix("_test"))
            }
            Family::Script => {
                let (stem, _) = name.rsplit_once('.')?;
                Some(
                    stem.strip_suffix(".test")
                        .or(stem.strip_suffix(".spec"))
                        .unwrap_or(stem),
                )
            }
            Family::Rust => name.strip_suffix(".rs"),
        }
    }

    fn in_test_dir(&self) -> bool {
        self.dir.split('/').any(|d| TEST_DIRS.contains(&d))
    }
}

/// True when `test` is named after `prod` and sits where tests for it live.
pub fn is_named_test_for(test: &str, prod: &str) -> bool {
    let (Some(t), Some(p)) = (Parts::new(test), Parts::new(prod)) else {
        return false;
    };
    if t.family != p.family || !is_test_file(test) || t.test_subject() != Some(p.module()) {
        return false;
    }
    let same_dir = t.dir == p.dir;
    match t.family {
        Family::Go => same_dir,
        Family::Rust => t.in_test_dir(),
        Family::Script | Family::Python => same_dir || t.in_test_dir(),
    }
}

/// True when the imports of a test file name the module of `prod`.
fn references(test: &str, imports: &Imports, prod: &str) -> bool {
    Family::of(test).is_some_and(|t| Family::of(prod) == Some(t))
        && is_test_file(test)
        && imports.names(test, prod)
}

/// Changed test files of one diff, with their imports read once.
pub struct DiffTests<'a> {
    tests: Vec<(&'a FileDiff, Imports)>,
}

impl<'a> DiffTests<'a> {
    /// Index the test files of a diff. Deleted files and non-test files are skipped.
    pub fn new(files: &'a [FileDiff]) -> Self {
        let tests = files
            .iter()
            .filter(|f| f.new_path.is_some() && is_test_file(f.path()))
            .map(|f| (f, Imports::extract(f.path(), &new_text(f))))
            .collect();
        Self { tests }
    }

    /// Tests in the diff that match the production file `prod`. `repo`
    /// adds scanned inline Rust test ranges.
    pub fn matching(&self, prod: &FileDiff, repo: Option<&RepoTests>) -> Vec<TestRef> {
        let path = prod.path();
        let mut out = Vec::new();
        if let Some(inline) = inline_rust_tests(prod, repo.and_then(|r| r.inline.get(path))) {
            out.push(inline);
        }
        for (test, imports) in &self.tests {
            let test_path = test.path();
            if test_path != path
                && (is_named_test_for(test_path, path) || references(test_path, imports, path))
            {
                out.push(TestRef {
                    path: test_path.to_string(),
                    names: test_names(test),
                });
            }
        }
        out
    }
}

/// Inline Rust tests (`#[cfg(test)]` items or `#[test]` functions) that
/// this diff changes in a Rust production file. Found with Tree-sitter, so
/// comments and strings do not count. `scanned` is the file from the repo
/// scan; its test ranges catch edits whose attribute is outside the hunk.
fn inline_rust_tests(file: &FileDiff, scanned: Option<&InlineTests>) -> Option<TestRef> {
    if Family::of(file.path()) != Some(Family::Rust) || is_test_file(file.path()) {
        return None;
    }
    let (mut touched, mut names) = rust_changed_tests(file);
    if let Some(scanned) = scanned {
        for hunk in file.hunks.iter().filter(|h| scanned.matches(h)) {
            let lines = changed_line_numbers(hunk);
            for item in &scanned.items {
                if !lines.iter().any(|l| *l >= 1 && item.spans(*l as usize - 1)) {
                    continue;
                }
                touched = true;
                if let Some(name) = &item.name
                    && !names.contains(name)
                {
                    names.push(name.clone());
                }
            }
        }
    }
    touched.then(|| TestRef {
        path: file.path().to_string(),
        names,
    })
}

/// New-side line numbers of added lines. A hunk without added lines (only
/// removals) gives all its new-side lines.
fn changed_line_numbers(hunk: &Hunk) -> Vec<u32> {
    let added: Vec<u32> = hunk
        .lines
        .iter()
        .filter(|l| l.kind == LineKind::Added)
        .filter_map(|l| l.new_line)
        .collect();
    if added.is_empty() {
        hunk.lines.iter().filter_map(|l| l.new_line).collect()
    } else {
        added
    }
}

/// A scanned Rust file with inline tests: its lines and test items.
pub struct InlineTests {
    lines: Vec<String>,
    items: Vec<TestItem>,
}

impl InlineTests {
    /// Test items of Rust source, or `None` if it has none.
    pub fn from_source(source: &str) -> Option<Self> {
        let items = rust_tests::test_items(source);
        (!items.is_empty()).then(|| Self {
            lines: source.lines().map(str::to_string).collect(),
            items,
        })
    }
    /// True when every new-side line of `hunk` (context and added) is the
    /// same in the scanned file at the same line number. A stale checkout
    /// fails this check, so its test ranges are not used.
    fn matches(&self, hunk: &Hunk) -> bool {
        hunk.lines.iter().all(|l| match l.new_line {
            Some(n) => {
                n >= 1 && self.lines.get(n as usize - 1).map(String::as_str) == Some(&l.text)
            }
            None => true,
        })
    }
}

/// Whether a changed row is inside a Rust test item, and the names of the
/// changed test functions.
fn rust_changed_tests(file: &FileDiff) -> (bool, Vec<String>) {
    let mut touched = false;
    let mut names: Vec<String> = Vec::new();
    for hunk in &file.hunks {
        let side = hunk.new_side();
        let changed: Vec<usize> = (0..side.changed_rows.len())
            .filter(|r| side.is_changed(*r))
            .collect();
        for item in rust_tests::test_items(&side.text) {
            if !changed.iter().any(|r| item.spans(*r)) {
                continue;
            }
            touched = true;
            if let Some(name) = item.name
                && !names.contains(&name)
            {
                names.push(name);
            }
        }
    }
    (touched, names)
}

/// The new side of every hunk (added and context lines).
fn new_text(file: &FileDiff) -> String {
    file.hunks.iter().map(|h| h.new_side().text).collect()
}

/// Names of test functions added in a file, in diff order, without
/// duplicates. For Rust, every changed test function counts.
pub fn test_names(file: &FileDiff) -> Vec<String> {
    let path = file.path();
    let Some(family) = Family::of(path) else {
        return Vec::new();
    };
    if family == Family::Rust {
        return rust_changed_tests(file).1;
    }
    let mut names: Vec<String> = Vec::new();
    for hunk in &file.hunks {
        for line in hunk.lines.iter().filter(|l| l.kind == LineKind::Added) {
            let text = line.text.trim();
            let name = match family {
                Family::Go if path.ends_with("_test.go") => go_test_name(text),
                Family::Python => python_test_name(text),
                Family::Script => script_test_name(text),
                _ => None,
            };
            if let Some(name) = name
                && !names.contains(&name)
            {
                names.push(name);
            }
        }
    }
    names
}

fn ident_prefix(s: &str) -> &str {
    let end = s
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(s.len());
    &s[..end]
}

fn go_test_name(line: &str) -> Option<String> {
    let mut rest = line.strip_prefix("func ")?.trim_start();
    if rest.starts_with('(') {
        rest = rest[rest.find(')')? + 1..].trim_start();
    }
    let name = ident_prefix(rest);
    ["Test", "Benchmark", "Fuzz", "Example"]
        .iter()
        .any(|p| name.starts_with(p))
        .then(|| name.to_string())
}

fn python_test_name(line: &str) -> Option<String> {
    let rest = line.strip_prefix("async ").unwrap_or(line);
    let name = ident_prefix(rest.strip_prefix("def ")?.trim_start());
    name.starts_with("test").then(|| name.to_string())
}

fn script_test_name(line: &str) -> Option<String> {
    const CALLS: [&str; 6] = [
        "test(",
        "it(",
        "test.only(",
        "it.only(",
        "test.skip(",
        "it.skip(",
    ];
    let args = CALLS
        .iter()
        .find_map(|c| line.strip_prefix(c))?
        .trim_start();
    let quote = args
        .chars()
        .next()
        .filter(|c| matches!(c, '\'' | '"' | '`'))?;
    let body = &args[1..];
    Some(body[..body.find(quote)?].to_string())
}

/// Test files of a repository, for matching existing tests.
///
/// Only the bounded scan reads files: it stays inside the root, does not
/// follow symlinks and skips files over [`MAX_FILE_BYTES`]. Lookups never
/// touch the file system, so diff paths cannot reach outside the repo.
pub struct RepoTests {
    /// (relative path, imports) of every test source file.
    files: Vec<(String, Imports)>,
    /// Test items of Rust production files with inline tests.
    inline: BTreeMap<String, InlineTests>,
}

impl RepoTests {
    /// Scan a repository for test files and Rust inline tests.
    pub fn scan(root: &Path) -> io::Result<Self> {
        let mut repo = Self {
            files: Vec::new(),
            inline: BTreeMap::new(),
        };
        repo.walk(root, root)?;
        repo.files.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(repo)
    }

    /// Repo test files that match `prod`: by name, by import, or inline
    /// tests in a Rust file.
    pub fn matching(&self, prod: &str) -> Vec<String> {
        let mut out: Vec<String> = self
            .files
            .iter()
            .filter(|(p, imports)| {
                p != prod && (is_named_test_for(p, prod) || references(p, imports, prod))
            })
            .map(|(p, _)| p.clone())
            .collect();
        if self.inline.contains_key(prod) {
            out.push(prod.to_string());
        }
        out
    }

    /// Like [`RepoTests::matching`] for a changed file. The file's own inline
    /// tests count only when the checkout matches every hunk of the diff.
    pub fn existing_for(&self, file: &FileDiff) -> Vec<String> {
        let path = file.path();
        let mut out = self.matching(path);
        let stale = self
            .inline
            .get(path)
            .is_some_and(|i| !file.hunks.iter().all(|h| i.matches(h)));
        if stale {
            out.retain(|p| p != path);
        }
        out
    }

    fn walk(&mut self, root: &Path, dir: &Path) -> io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // `DirEntry::file_type` does not follow symlinks.
            let kind = entry.file_type()?;
            if kind.is_dir() {
                if !name.starts_with('.') && !SKIP_DIRS.contains(&name.as_ref()) {
                    self.walk(root, &path)?;
                }
                continue;
            }
            if !kind.is_file() || entry.metadata()?.len() > MAX_FILE_BYTES {
                continue;
            }
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            let rel = rel.to_string_lossy().replace('\\', "/");
            let Some(family) = Family::of(&rel) else {
                continue;
            };
            let test = is_test_file(&rel);
            if !test && family != Family::Rust {
                continue;
            }
            let Ok(content) = fs::read_to_string(&path) else {
                continue;
            };
            if test {
                let imports = Imports::extract(&rel, &content);
                self.files.push((rel, imports));
            } else if content.contains("test")
                && let Some(inline) = InlineTests::from_source(&content)
            {
                self.inline.insert(rel, inline);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::parse;

    fn added(path: &str, lines: &[&str]) -> String {
        let body: String = lines.iter().map(|l| format!("+{l}\n")).collect();
        format!(
            "--- a/{path}\n+++ b/{path}\n@@ -0,0 +1,{} @@\n{body}",
            lines.len()
        )
    }

    #[test]
    fn names_tests_by_convention() {
        for (test, prod) in [
            ("pkg/foo_test.go", "pkg/foo.go"),
            ("web/foo.test.ts", "web/foo.ts"),
            ("web/foo.spec.tsx", "web/foo.tsx"),
            ("web/__tests__/foo.test.ts", "web/foo.ts"),
            ("web/__tests__/foo.ts", "web/foo.ts"),
            ("app/test_foo.py", "app/foo.py"),
            ("app/foo_test.py", "app/foo.py"),
            ("tests/test_foo.py", "app/foo.py"),
            ("tests/foo.rs", "src/foo.rs"),
            ("tests/foo.rs", "src/foo/mod.rs"),
        ] {
            assert!(is_named_test_for(test, prod), "{test} -> {prod}");
        }
        for (test, prod) in [
            ("other/foo_test.go", "pkg/foo.go"),
            ("pkg/bar_test.go", "pkg/foo.go"),
            ("web/foo.test.ts", "web/foobar.ts"),
            ("app/test_foo.py", "app/foo.go"),
            ("web/foo.ts", "web/foo.ts"),
            // A `tests.rs` submodule is not named after its siblings.
            ("src/tests.rs", "src/auth.rs"),
            ("src/llm/tests.rs", "src/llm/mod.rs"),
        ] {
            assert!(!is_named_test_for(test, prod), "{test} -> {prod}");
        }
    }

    #[test]
    fn references_by_import() {
        let refs = |test: &str, text: &str, prod: &str| {
            references(test, &Imports::extract(test, text), prod)
        };
        for (test, text, prod, expected) in [
            (
                "tests/api.rs",
                "use mycrate::billing::charge;",
                "src/billing.rs",
                true,
            ),
            (
                "tests/api.rs",
                "use mycrate::subbilling::x;",
                "src/billing.rs",
                false,
            ),
            (
                "tests/test_api.py",
                "from app.fmt import fmt",
                "app/fmt.py",
                true,
            ),
            (
                "web/list.spec.ts",
                "import { render } from '../src/list';",
                "src/list.ts",
                true,
            ),
            (
                "web/list.spec.ts",
                "import { x } from '../src/listing';",
                "src/list.ts",
                false,
            ),
            // Same module name in another directory or package does not match.
            (
                "tests/test_api.py",
                "from other.fmt import fmt",
                "app/fmt.py",
                false,
            ),
            (
                "web/list.spec.ts",
                "import { x } from './list';",
                "src/list.ts",
                false,
            ),
            (
                "tests/api.rs",
                "use mycrate::other::billing::x;",
                "src/billing.rs",
                false,
            ),
            // Comments never link a test.
            (
                "web/auth.test.ts",
                "// import { x } from '../src/auth';",
                "src/auth.ts",
                false,
            ),
            (
                "tests/api.rs",
                "// mycrate::auth::check();",
                "src/auth.rs",
                false,
            ),
            // Language families must agree.
            (
                "tests/api.rs",
                "use mycrate::billing;",
                "src/billing.py",
                false,
            ),
            // A `tests.rs` submodule that does not import the module.
            ("src/tests.rs", "use super::*;", "src/auth.rs", false),
        ] {
            assert_eq!(refs(test, text, prod), expected, "{test}: {text} -> {prod}");
        }
    }

    #[test]
    fn body_only_test_edit_links_by_context_import() {
        let diff = [
            added("src/auth.ts", &["export const check = () => true;"]),
            "--- a/web/login.test.ts\n+++ b/web/login.test.ts\n@@ -1,4 +1,4 @@\n import { check } from '../src/auth';\n \n test('checks', () => {\n-  expect(check()).toBe(false);\n+  expect(check()).toBe(true);\n".to_string(),
        ]
        .concat();
        let files = parse(&diff).unwrap();
        let tests = DiffTests::new(&files).matching(&files[0], None);
        assert_eq!(tests.len(), 1, "{tests:?}");
        assert_eq!(tests[0].path, "web/login.test.ts");
    }

    #[test]
    fn sibling_tests_rs_without_import_is_not_proof() {
        let diff = [
            added("src/auth.rs", &["pub fn check() -> bool { true }"]),
            added(
                "src/tests.rs",
                &["use super::*;", "#[test]", "fn other() {}"],
            ),
        ]
        .concat();
        let files = parse(&diff).unwrap();
        assert!(DiffTests::new(&files).matching(&files[0], None).is_empty());
    }

    #[test]
    fn extracts_go_test_names() {
        let diff = added(
            "x/a_test.go",
            &[
                "func TestA(t *testing.T) {",
                "func (s *Suite) TestB() {",
                "func BenchmarkC(b *testing.B) {",
                "func helper() {",
            ],
        );
        let names = test_names(&parse(&diff).unwrap()[0]);
        assert_eq!(names, vec!["TestA", "TestB", "BenchmarkC"]);
    }

    #[test]
    fn extracts_python_and_script_test_names() {
        let py = added(
            "test_a.py",
            &[
                "def test_one():",
                "    async def test_two(x):",
                "def helper():",
            ],
        );
        assert_eq!(
            test_names(&parse(&py).unwrap()[0]),
            vec!["test_one", "test_two"]
        );
        let ts = added(
            "a.test.ts",
            &[
                "describe('suite', () => {",
                "  it('adds `x`', () => {",
                "  test.only(\"subtracts\", () => {",
                "  it('adds `x`', () => {",
            ],
        );
        assert_eq!(
            test_names(&parse(&ts).unwrap()[0]),
            vec!["adds `x`", "subtracts"]
        );
    }

    #[test]
    fn extracts_rust_test_names() {
        let diff = "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,4 +1,9 @@\n #[test]\n-fn old() {}\n+fn renamed() {}\n+\n+#[tokio::test]\n+async fn added_async() {}\n+fn helper() {}\n #[test]\n fn untouched() {}\n+#[cfg(test)]\n";
        let file = &parse(diff).unwrap()[0];
        assert_eq!(test_names(file), vec!["renamed", "added_async"]);
        let inline = inline_rust_tests(file, None).unwrap();
        assert_eq!(inline.path, "src/a.rs");
    }

    #[test]
    fn comment_with_cfg_test_is_not_inline_proof() {
        let diff = added(
            "src/a.rs",
            &["// #[cfg(test)]", "/* #[test] */", "fn real() {}"],
        );
        let file = &parse(&diff).unwrap()[0];
        assert_eq!(inline_rust_tests(file, None), None);
        assert!(test_names(file).is_empty());
    }

    #[test]
    fn edit_inside_inline_test_module_is_proof() {
        let diff = "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -10,8 +10,8 @@ fn prod() {}\n #[cfg(test)]\n mod tests {\n     use super::*;\n-    const N: u32 = 1;\n+    const N: u32 = 2;\n     #[test]\n     fn checks() {\n-        assert!(a());\n+        assert!(b());\n     }\n";
        let file = &parse(diff).unwrap()[0];
        assert_eq!(
            inline_rust_tests(file, None),
            Some(TestRef {
                path: "src/a.rs".into(),
                names: vec!["checks".into()],
            })
        );
        // A change outside the test module is not proof.
        let diff = "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,4 +1,4 @@\n-fn prod() -> u32 { 1 }\n+fn prod() -> u32 { 2 }\n #[cfg(test)]\n mod tests {\n }\n";
        assert_eq!(inline_rust_tests(&parse(diff).unwrap()[0], None), None);
    }

    #[test]
    fn scanned_ranges_catch_edits_outside_hunk_context() {
        // `#[cfg(test)]` at line 1 is far outside the 3-line hunk context.
        let source = format!(
            "#[cfg(test)]\nmod tests {{\n{}    #[test]\n    fn checks() {{\n        assert!(true);\n    }}\n}}\nfn prod() {{ x() }}\n",
            "    // filler\n".repeat(20)
        );
        let items = InlineTests::from_source(&source).unwrap();
        let diff = "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -24,3 +24,3 @@\n     fn checks() {\n-        assert!(false);\n+        assert!(true);\n     }\n";
        let file = &parse(diff).unwrap()[0];
        assert_eq!(inline_rust_tests(file, None), None);
        assert_eq!(
            inline_rust_tests(file, Some(&items)),
            Some(TestRef {
                path: "src/a.rs".into(),
                names: vec!["checks".into()],
            })
        );
        // An edit to production code after the module does not count, even
        // though the checkout matches.
        let diff =
            "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -28 +28 @@\n-fn prod() {}\n+fn prod() { x() }\n";
        assert_eq!(
            inline_rust_tests(&parse(diff).unwrap()[0], Some(&items)),
            None
        );
    }

    #[test]
    fn stale_checkout_ranges_are_ignored() {
        // The checkout has a test at lines 24-26, but the diff is for other
        // code: its production line 25 falls on the checkout test's range.
        let source = format!(
            "#[cfg(test)]\nmod tests {{\n{}    #[test]\n    fn checks() {{\n        assert!(true);\n    }}\n}}\n",
            "    // filler\n".repeat(20)
        );
        let scanned = InlineTests::from_source(&source).unwrap();
        let diff = "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -24,3 +24,3 @@\n fn compute() -> u32 {\n-    1\n+    2\n }\n";
        let file = &parse(diff).unwrap()[0];
        assert_eq!(inline_rust_tests(file, Some(&scanned)), None);
    }

    #[cfg(unix)]
    #[test]
    fn repo_tests_never_read_outside_the_scan() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!("bcr-traversal-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (repo, outside) = (base.join("repo"), base.join("outside"));
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let evil = "#[cfg(test)]\nmod tests {}\n";
        fs::write(outside.join("evil.rs"), evil).unwrap();
        fs::write(repo.join("src/real.rs"), evil).unwrap();
        symlink(outside.join("evil.rs"), repo.join("src/link.rs")).unwrap();
        symlink(&outside, repo.join("src/linkdir")).unwrap();
        let tests = RepoTests::scan(&repo).unwrap();
        assert_eq!(tests.matching("src/real.rs"), vec!["src/real.rs"]);
        let absolute = outside.join("evil.rs").to_string_lossy().into_owned();
        for prod in [
            "../outside/evil.rs",
            "src/../../outside/evil.rs",
            absolute.as_str(),
            "src/link.rs",
            "src/linkdir/evil.rs",
        ] {
            assert!(tests.matching(prod).is_empty(), "{prod}");
        }
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn changed_tests_finds_matches_in_diff() {
        let diff = [
            added("svc/handler.go", &["func Handle() {}"]),
            added("svc/handler_test.go", &["func TestHandle(t *testing.T) {}"]),
            added("svc/other_test.go", &["func TestOther(t *testing.T) {}"]),
        ]
        .concat();
        let files = parse(&diff).unwrap();
        let tests = DiffTests::new(&files).matching(&files[0], None);
        assert_eq!(
            tests,
            vec![TestRef {
                path: "svc/handler_test.go".into(),
                names: vec!["TestHandle".into()],
            }]
        );
    }

    #[test]
    fn repo_tests_match_by_name_import_and_inline() {
        let dir = std::env::temp_dir().join(format!("bcr-repotests-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for d in ["src", "tests", "app", "node_modules/x"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        fs::write(dir.join("src/inline.rs"), "#[cfg(test)]\nmod tests {}\n").unwrap();
        fs::write(dir.join("src/plain.rs"), "fn a() {}\n").unwrap();
        fs::write(dir.join("tests/it.rs"), "use c::plain::a;\n").unwrap();
        fs::write(dir.join("app/test_fmt.py"), "def test_x(): pass\n").unwrap();
        fs::write(dir.join("node_modules/x/a.test.js"), "").unwrap();
        let repo = RepoTests::scan(&dir).unwrap();
        assert_eq!(repo.matching("src/plain.rs"), vec!["tests/it.rs"]);
        assert_eq!(repo.matching("src/inline.rs"), vec!["src/inline.rs"]);
        assert_eq!(repo.matching("app/fmt.py"), vec!["app/test_fmt.py"]);
        assert!(repo.matching("x/a.js").is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }
}
