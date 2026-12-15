//! Fan-in (blast radius): how many repo files import a changed module.

use std::fs;
use std::io;
use std::path::Path;

use super::{Detector, is_lockfile, is_test_file};
use crate::diff::FileDiff;
use crate::signal::Signal;

const NAME: &str = "fan-in";
const HIGH_FAN_IN: usize = 10;
const HIGH_WEIGHT: u32 = 30;
const MEDIUM_FAN_IN: usize = 3;
const MEDIUM_WEIGHT: u32 = 15;
const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MIN_KEY_LEN: usize = 3;

const SOURCE_EXTS: [&str; 19] = [
    "rs", "ts", "tsx", "js", "jsx", "mjs", "cjs", "py", "go", "java", "kt", "rb", "cs", "php", "c",
    "h", "cpp", "hpp", "swift",
];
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
const IMPORT_PREFIXES: [&str; 10] = [
    "use ", "pub use ", "mod ", "pub mod ", "import ", "from ", "export ", "#include", "require",
    "\"",
];

/// Counts files that import a changed file and weights high fan-in.
pub struct FanInDetector {
    /// (relative path, content) of every source file in the repo.
    sources: Vec<(String, String)>,
}

impl FanInDetector {
    /// Scan a repository for source files.
    pub fn scan(root: &Path) -> io::Result<Self> {
        let mut sources = Vec::new();
        walk(root, root, &mut sources)?;
        sources.sort();
        Ok(Self::from_sources(sources))
    }

    pub fn from_sources(sources: Vec<(String, String)>) -> Self {
        Self { sources }
    }

    /// Number of other non-test files that import the given path.
    fn fan_in(&self, path: &str) -> usize {
        if is_test_file(path) || is_lockfile(path) {
            return 0;
        }
        let keys = module_keys(path);
        if keys.is_empty() {
            return 0;
        }
        self.sources
            .iter()
            .filter(|(p, _)| p != path && !is_test_file(p))
            .filter(|(_, content)| {
                content
                    .lines()
                    .filter(|l| is_import_line(l))
                    .any(|l| keys.iter().any(|k| contains_word(l, k)))
            })
            .count()
    }
}

impl Detector for FanInDetector {
    fn detect(&self, file: &FileDiff) -> Vec<Signal> {
        let count = self.fan_in(file.path());
        let (weight, level) = if count >= HIGH_FAN_IN {
            (HIGH_WEIGHT, "high")
        } else if count >= MEDIUM_FAN_IN {
            (MEDIUM_WEIGHT, "moderate")
        } else {
            return Vec::new();
        };
        vec![Signal::file(
            NAME,
            weight,
            format!("{level} fan-in: imported by {count} files"),
        )]
    }
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            if !name.starts_with('.') && !SKIP_DIRS.contains(&name.as_ref()) {
                walk(root, &path, out)?;
            }
        } else if kind.is_file()
            && name
                .rsplit_once('.')
                .is_some_and(|(_, ext)| SOURCE_EXTS.contains(&ext))
            && entry.metadata()?.len() <= MAX_FILE_BYTES
            && let Ok(rel) = path.strip_prefix(root)
        {
            let rel = rel.to_string_lossy().replace('\\', "/");
            if !is_test_file(&rel)
                && let Ok(content) = fs::read_to_string(&path)
            {
                out.push((rel, content));
            }
        }
    }
    Ok(())
}

/// Names that other files use to import this file.
fn module_keys(path: &str) -> Vec<String> {
    let mut parts = path.rsplit('/');
    let name = parts.next().unwrap_or("");
    let parent = parts.next();
    let stem = name.split('.').next().unwrap_or("");
    let mut keys = Vec::new();
    match stem {
        "mod" | "index" | "__init__" => keys.extend(parent.map(str::to_string)),
        "lib" | "main" => {}
        _ => keys.push(stem.to_string()),
    }
    // Go imports packages (directories), not files.
    if name.ends_with(".go") {
        keys.extend(parent.map(str::to_string));
    }
    keys.retain(|k| k.len() >= MIN_KEY_LEN);
    keys.dedup();
    keys
}

fn is_import_line(line: &str) -> bool {
    let t = line.trim_start();
    IMPORT_PREFIXES.iter().any(|p| t.starts_with(p))
        || t.contains("require(")
        || t.contains("import(")
}

/// True if `word` occurs in `text` with no identifier character on either side.
fn contains_word(text: &str, word: &str) -> bool {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(word).any(|(i, _)| {
        let before = text[..i].chars().next_back();
        let after = text[i + word.len()..].chars().next();
        !before.is_some_and(is_ident) && !after.is_some_and(is_ident)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::parse;

    fn file(path: &str) -> FileDiff {
        parse(&format!(
            "--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-a\n+b\n"
        ))
        .unwrap()
        .remove(0)
    }

    fn importers(n: usize, line: &str) -> Vec<(String, String)> {
        (0..n)
            .map(|i| (format!("src/user{i}.ts"), format!("{line}\nconst x = 1;\n")))
            .collect()
    }

    #[test]
    fn high_fan_in() {
        let d = FanInDetector::from_sources(importers(12, "import { a } from './billing';"));
        let s = d.detect(&file("src/billing.ts"));
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].weight, HIGH_WEIGHT);
        assert!(s[0].reason.contains("12 files"));
    }

    #[test]
    fn moderate_fan_in() {
        let d = FanInDetector::from_sources(importers(4, "from app.billing import charge"));
        assert_eq!(d.detect(&file("app/billing.py"))[0].weight, MEDIUM_WEIGHT);
    }

    #[test]
    fn low_fan_in_has_no_signal() {
        let d = FanInDetector::from_sources(importers(2, "use crate::billing;"));
        assert!(d.detect(&file("src/billing.rs")).is_empty());
    }

    #[test]
    fn ignores_non_import_mentions_and_partial_words() {
        let mut sources = importers(5, "// billing is mentioned here");
        sources.extend(importers(5, "import { a } from './billingHelpers';"));
        let d = FanInDetector::from_sources(sources);
        assert!(d.detect(&file("src/billing.ts")).is_empty());
    }

    #[test]
    fn index_and_go_packages_use_directory() {
        assert_eq!(module_keys("src/auth/index.ts"), vec!["auth"]);
        assert_eq!(module_keys("pkg/server/http.go"), vec!["http", "server"]);
        assert!(module_keys("src/lib.rs").is_empty());
    }

    #[test]
    fn go_import_block_lines_count() {
        let sources = importers(3, "\t\"example.com/app/pkg/server\"");
        let d = FanInDetector::from_sources(sources);
        assert_eq!(
            d.detect(&file("pkg/server/http.go"))[0].weight,
            MEDIUM_WEIGHT
        );
    }

    #[test]
    fn scans_repo_on_disk() {
        let root = std::env::temp_dir().join(format!("bcr-fanin-{}", std::process::id()));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("node_modules/x")).unwrap();
        fs::write(root.join("src/core.rs"), "pub fn a() {}\n").unwrap();
        for i in 0..3 {
            fs::write(root.join(format!("src/m{i}.rs")), "use crate::core;\n").unwrap();
        }
        fs::write(root.join("node_modules/x/a.js"), "require('core')\n").unwrap();
        let d = FanInDetector::scan(&root).unwrap();
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(d.sources.len(), 4);
        assert!(d.detect(&file("src/core.rs"))[0].reason.contains("3 files"));
    }

    #[cfg(unix)]
    #[test]
    fn scan_skips_symlinks() {
        let root = std::env::temp_dir().join(format!("bcr-fanin-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/m0.rs"), "use crate::core;\n").unwrap();
        std::os::unix::fs::symlink(root.join("src/m0.rs"), root.join("src/m1.rs")).unwrap();
        std::os::unix::fs::symlink(root.join("src"), root.join("linked")).unwrap();
        let d = FanInDetector::scan(&root).unwrap();
        fs::remove_dir_all(&root).unwrap();
        let paths: Vec<&str> = d.sources.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(paths, vec!["src/m0.rs"]);
    }

    #[test]
    fn test_files_do_not_inherit_fan_in_or_count_as_importers() {
        let mut sources = importers(4, "\t\"example.com/app/config\"");
        sources.extend([
            (
                "config/env_test.go".to_string(),
                "import \"example.com/app/config\"\n".to_string(),
            ),
            (
                "cmd/main_test.go".to_string(),
                "import \"example.com/app/config\"\n".to_string(),
            ),
        ]);
        let d = FanInDetector::from_sources(sources);
        // Test file itself must not inherit Go package fan-in.
        assert!(d.detect(&file("config/env_test.go")).is_empty());
        // Production file counts only the 4 non-test importers, not the 2 *_test.go files.
        let s = d.detect(&file("config/env.go"));
        assert_eq!(s.len(), 1);
        assert!(s[0].reason.contains("4 files"), "{}", s[0].reason);
    }

    #[test]
    fn rust_tests_submodule_has_no_fan_in_and_does_not_count() {
        let mut sources = importers(27, "mod tests;");
        sources.push(("src/cost/tests.rs".into(), "use crate::llm;\n".into()));
        sources.extend((0..3).map(|i| (format!("src/a{i}.rs"), "use crate::llm;\n".into())));
        let d = FanInDetector::from_sources(sources);
        assert!(d.detect(&file("src/llm/tests.rs")).is_empty());
        // `src/cost/tests.rs` is not an importer of `llm`.
        let s = d.detect(&file("src/llm/mod.rs"));
        assert!(s[0].reason.contains("3 files"), "{}", s[0].reason);
    }

    #[test]
    fn scan_skips_test_files() {
        let root = std::env::temp_dir().join(format!("bcr-fanin-tests-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("config")).unwrap();
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::write(root.join("config/env.go"), "package config\n").unwrap();
        fs::write(
            root.join("config/env_test.go"),
            "package config\nimport \"example.com/app/config\"\n",
        )
        .unwrap();
        fs::write(root.join("tests/integration.rs"), "use crate::config;\n").unwrap();
        let d = FanInDetector::scan(&root).unwrap();
        fs::remove_dir_all(&root).unwrap();
        let paths: Vec<&str> = d.sources.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(paths, vec!["config/env.go"]);
    }
}
