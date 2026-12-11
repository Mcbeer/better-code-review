//! Import resolution: does a test file import one specific production module?
//!
//! Imports are read from the syntax tree, so comments and unrelated string
//! literals never count. Each import is resolved to a module path; a bare
//! module name in another directory or package does not match.

use tree_sitter::Node;

use crate::lang::{self, Lang};

const SCRIPT_EXTS: [&str; 8] = ["ts", "tsx", "js", "jsx", "mts", "cts", "mjs", "cjs"];

/// Resolved imports of one test file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Imports {
    /// Absolute dotted module paths.
    Python(Vec<String>),
    /// Repo-relative paths of relative specifiers, without extension.
    Script(Vec<String>),
    /// `a::b::c` paths in code.
    Rust(Vec<String>),
    None,
}

impl Imports {
    /// Read the imports of a test file from its text (file content or hunk lines).
    pub fn extract(test: &str, text: &str) -> Self {
        let test_dir = dir_of(test);
        match Lang::from_path(test) {
            Some(Lang::Python) => Imports::Python(python_imports(test_dir, text)),
            Some(lang @ (Lang::TypeScript | Lang::Tsx)) => {
                Imports::Script(script_imports(lang, test_dir, text))
            }
            Some(Lang::Rust) => Imports::Rust(rust_paths(text)),
            _ => Imports::None,
        }
    }

    /// True when one import names the production module `prod`.
    /// `test` is the test path, for same-directory Python imports.
    pub fn names(&self, test: &str, prod: &str) -> bool {
        match self {
            Imports::Python(modules) => python_names(modules, test, prod),
            Imports::Script(paths) => script_names(paths, prod),
            Imports::Rust(paths) => rust_names(paths, prod),
            Imports::None => false,
        }
    }
}

fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(d, _)| d)
}

/// Nodes of the given kinds in `text` parsed as `lang`.
fn statements<'t>(tree: &'t tree_sitter::Tree, kinds: &[&str]) -> Vec<Node<'t>> {
    lang::nodes(tree)
        .into_iter()
        .filter(|n| kinds.contains(&n.kind()))
        .collect()
}

// --- Python ---

fn python_imports(test_dir: &str, text: &str) -> Vec<String> {
    let source = lang::dedent(text);
    let Some(tree) = Lang::Python.parse(&source) else {
        return Vec::new();
    };
    statements(&tree, &["import_statement", "import_from_statement"])
        .into_iter()
        .flat_map(|n| {
            // One line, without comments inside parenthesized imports.
            let stmt = lang::text(n, &source)
                .lines()
                .map(|l| l.split('#').next().unwrap_or(""))
                .collect::<Vec<_>>()
                .join(" ");
            python_imported(test_dir, &stmt)
        })
        .collect()
}

/// `import a.b`, `from a import b`, `from .b import x` resolve to `a.b`.
/// A leading `src.` is optional. A bare name matches only a module in the
/// test's own directory.
fn python_names(modules: &[String], test: &str, prod: &str) -> bool {
    let Some(module) = python_module(prod) else {
        return false;
    };
    let (module_dir, leaf) = module.rsplit_once('.').unwrap_or(("", &module));
    let module_dir = module_dir.replace('.', "/");
    let short = module.strip_prefix("src.");
    let same_dir = dir_of(test) == module_dir;
    modules
        .iter()
        .any(|r| *r == module || Some(r.as_str()) == short || (r == leaf && same_dir))
}

/// Dotted module path of a Python file. `__init__.py` names its package.
fn python_module(prod: &str) -> Option<String> {
    let stem = prod
        .strip_suffix(".py")
        .or_else(|| prod.strip_suffix(".pyi"))?;
    let stem = stem.strip_suffix("/__init__").unwrap_or(stem);
    (!stem.is_empty() && stem != "__init__").then(|| stem.replace('/', "."))
}

/// Modules one import statement refers to, as absolute dotted paths.
fn python_imported(test_dir: &str, stmt: &str) -> Vec<String> {
    let stmt = stmt.split_whitespace().collect::<Vec<_>>().join(" ");
    let first_word = |s: &str| s.split_whitespace().next().unwrap_or("").to_string();
    if let Some(rest) = stmt.strip_prefix("from ") {
        let Some((base, names)) = rest.split_once(" import ") else {
            return Vec::new();
        };
        let Some(base) = resolve_relative(test_dir, base.trim()) else {
            return Vec::new();
        };
        let names = names.trim_matches(|c: char| c == '(' || c == ')' || c.is_whitespace());
        let mut out = vec![base.clone()];
        for name in names.split(',').map(first_word) {
            if !name.is_empty() && name != "*" {
                out.push(if base.is_empty() {
                    name
                } else {
                    format!("{base}.{name}")
                });
            }
        }
        out.retain(|m| !m.is_empty());
        out
    } else if let Some(rest) = stmt.strip_prefix("import ") {
        rest.split(',')
            .map(first_word)
            .filter(|m| !m.is_empty())
            .collect()
    } else {
        Vec::new()
    }
}

/// `.x` and `..x` resolve against the test's package directory.
fn resolve_relative(test_dir: &str, base: &str) -> Option<String> {
    let dots = base.chars().take_while(|c| *c == '.').count();
    if dots == 0 {
        return Some(base.to_string());
    }
    let mut parts: Vec<&str> = test_dir.split('/').filter(|p| !p.is_empty()).collect();
    for _ in 1..dots {
        parts.pop()?;
    }
    let rest = &base[dots..];
    if !rest.is_empty() {
        parts.push(rest);
    }
    Some(parts.join("."))
}

// --- TypeScript / JavaScript ---

/// Relative specifiers of `import`/`export ... from`, `require()` and
/// `import()`, resolved against the test directory.
fn script_imports(lang: Lang, test_dir: &str, text: &str) -> Vec<String> {
    let Some(tree) = lang.parse(text) else {
        return Vec::new();
    };
    let mut specs = Vec::new();
    for n in statements(
        &tree,
        &["import_statement", "export_statement", "call_expression"],
    ) {
        let source = if n.kind() == "call_expression" {
            let callee = n.child_by_field_name("function");
            let is_import = callee.is_some_and(|f| {
                f.kind() == "import"
                    || (f.kind() == "identifier" && lang::text(f, text) == "require")
            });
            n.child_by_field_name("arguments")
                .filter(|_| is_import)
                .and_then(|a| a.named_child(0))
        } else {
            n.child_by_field_name("source")
        };
        if let Some(s) = source.filter(|s| matches!(s.kind(), "string" | "template_string")) {
            let raw = lang::text(s, text);
            specs.push(raw.get(1..raw.len().saturating_sub(1)).unwrap_or(""));
        }
    }
    specs
        .into_iter()
        .filter(|s| s.starts_with("./") || s.starts_with("../"))
        .filter_map(|s| join_normalized(test_dir, s))
        .map(|p| strip_script_ext(&p).to_string())
        .collect()
}

/// A resolved specifier names the production file, with or without
/// extension, or its directory for `index.*`.
fn script_names(paths: &[String], prod: &str) -> bool {
    let Some((prod_stem, _)) = prod.rsplit_once('.') else {
        return false;
    };
    let index_dir = prod_stem.strip_suffix("/index");
    paths
        .iter()
        .any(|p| p == prod_stem || Some(p.as_str()) == index_dir)
}

fn strip_script_ext(path: &str) -> &str {
    match path.rsplit_once('.') {
        Some((stem, ext)) if SCRIPT_EXTS.contains(&ext) && !stem.ends_with('/') => stem,
        _ => path,
    }
}

/// Join a relative path to a directory. `None` if it leaves the repo root.
fn join_normalized(dir: &str, rel: &str) -> Option<String> {
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for seg in rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    Some(parts.join("/"))
}

// --- Rust ---

/// Paths in code (`use` trees, calls, types), without whitespace.
fn rust_paths(text: &str) -> Vec<String> {
    let Some(tree) = Lang::Rust.parse(text) else {
        return Vec::new();
    };
    statements(&tree, &["scoped_identifier", "scoped_type_identifier"])
        .into_iter()
        .map(|n| lang::text(n, text).split_whitespace().collect())
        .collect()
}

/// A path `<crate>::<module path>[::...]` names the production module, for
/// example `mycrate::billing::charge` for `src/billing.rs`.
fn rust_names(paths: &[String], prod: &str) -> bool {
    let Some(module) = rust_module_path(prod) else {
        return false;
    };
    let nested = format!("{module}::");
    paths.iter().any(|p| {
        p.split_once("::").is_some_and(|(krate, rest)| {
            !krate.is_empty()
                && krate.chars().all(|c| c.is_alphanumeric() || c == '_')
                && (rest == module || rest.starts_with(&nested))
        })
    })
}

/// `src/a/b.rs` and `src/a/b/mod.rs` give `a::b`. Crate roots give `None`.
fn rust_module_path(prod: &str) -> Option<String> {
    let parts: Vec<&str> = prod.split('/').collect();
    let src = parts.iter().rposition(|p| *p == "src")?;
    let mut module: Vec<&str> = parts[src + 1..].to_vec();
    let last = module.pop()?.strip_suffix(".rs")?;
    if last != "mod" {
        module.push(last);
    }
    if module.is_empty() || matches!(module.as_slice(), ["lib"] | ["main"]) {
        return None;
    }
    Some(module.join("::"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn imports(test: &str, text: &str, prod: &str) -> bool {
        Imports::extract(test, text).names(test, prod)
    }

    #[test]
    fn python_resolves_dotted_and_relative_imports() {
        for (test, line, prod) in [
            ("tests/test_x.py", "from app.fmt import fmt", "app/fmt.py"),
            ("tests/test_x.py", "import app.fmt as f", "app/fmt.py"),
            (
                "tests/test_x.py",
                "from app import (\n    fmt,  # the one\n    other,\n)",
                "app/fmt.py",
            ),
            ("app/tests/test_x.py", "from ..fmt import fmt", "app/fmt.py"),
            ("app/test_x.py", "from .fmt import fmt", "app/fmt.py"),
            ("app/test_x.py", "import fmt", "app/fmt.py"),
            ("tests/test_x.py", "from app.fmt import x", "src/app/fmt.py"),
            ("tests/t.py", "import app", "app/__init__.py"),
            ("tests/t.py", "    from app.fmt import x\n", "app/fmt.py"),
        ] {
            assert!(imports(test, line, prod), "{test}: {line}");
        }
        for (test, line) in [
            ("tests/test_x.py", "import fmt"),
            ("tests/test_x.py", "from other.fmt import fmt"),
            ("tests/test_x.py", "from vendor.app.fmt import x"),
            ("tests/test_x.py", "# from app.fmt import x"),
            ("tests/test_x.py", "x = 'from app.fmt import y'"),
            ("tests/test_x.py", "\"\"\"\nimport app.fmt\n\"\"\""),
        ] {
            assert!(!imports(test, line, "app/fmt.py"), "{test}: {line}");
        }
    }

    #[test]
    fn script_resolves_relative_specifiers() {
        let prod = "src/list.ts";
        for (test, line) in [
            ("web/list.spec.ts", "import { render } from '../src/list';"),
            ("src/list.test.ts", "import { render } from \"./list.js\";"),
            ("src/__tests__/a.ts", "const l = require('../list')"),
            ("src/a.test.tsx", "const l = await import('./list');"),
            ("src/a.test.ts", "export { x } from './list';"),
            ("src/a.test.ts", "import {\n  render,\n} from './list';"),
        ] {
            assert!(imports(test, line, prod), "{test}: {line}");
        }
        for (test, line) in [
            ("web/list.spec.ts", "import { x } from '../src/listing';"),
            ("web/list.spec.ts", "import { x } from './list';"),
            ("lib/list.spec.ts", "import { x } from 'list';"),
            ("a.spec.ts", "import { x } from '../../src/list';"),
            ("src/a.test.ts", "// import { x } from './list';"),
            ("src/a.test.ts", "/* import { x } from './list'; */"),
            ("src/a.test.ts", "const s = \"import { x } from './list'\";"),
            ("src/a.test.ts", "load('./list');"),
        ] {
            assert!(!imports(test, line, prod), "{test}: {line}");
        }
        assert!(imports(
            "web/a.test.ts",
            "import x from '../src/ui'",
            "src/ui/index.ts"
        ));
    }

    #[test]
    fn rust_matches_module_path_after_crate_name() {
        let t = "tests/it.rs";
        assert!(imports(
            t,
            "use mycrate::billing::charge;",
            "src/billing.rs"
        ));
        assert!(imports(t, "use mycrate::billing;", "src/billing/mod.rs"));
        assert!(imports(
            t,
            "use mycrate::billing::{a, b};",
            "src/billing.rs"
        ));
        assert!(imports(
            t,
            "fn f() { let x = mycrate::a::b::f(); }",
            "crates/c/src/a/b.rs"
        ));
        for (text, prod) in [
            ("use mycrate::subbilling::x;", "src/billing.rs"),
            ("use mycrate::billing_ext::x;", "src/billing.rs"),
            ("use mycrate::payments::billing::x;", "src/billing.rs"),
            ("use mycrate::billing::x;", "src/payments/billing.rs"),
            ("use mycrate::lib;", "src/lib.rs"),
            ("// mycrate::billing::check();", "src/billing.rs"),
            ("/* use mycrate::billing; */", "src/billing.rs"),
            (
                "fn f() { let s = \"mycrate::billing::check\"; }",
                "src/billing.rs",
            ),
        ] {
            assert!(!imports(t, text, prod), "{text} -> {prod}");
        }
    }
}
