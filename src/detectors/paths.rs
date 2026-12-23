//! Path-based risk rules. All are soft signals: a path alone gives Medium,
//! never High. A file reaches High only when other signals add to the
//! path weight, or when a content detector gives a hard signal.

use super::Detector;
use crate::diff::FileDiff;
use crate::signal::{Signal, code};

const NAME: &str = "hard-path";
/// Sensitive path weight: Medium alone, below [`crate::signal::Tier::HIGH_THRESHOLD`].
const WEIGHT: u32 = 30;
const LOCKFILE_NAME: &str = "lockfile";
const LOCKFILE_WEIGHT: u32 = 25;

/// One category of sensitive paths.
struct Rule {
    detector: &'static str,
    weight: u32,
    reason: &'static str,
    matches: fn(&PathParts) -> bool,
}

const RULES: &[Rule] = &[
    Rule {
        detector: NAME,
        weight: WEIGHT,
        reason: "database migration",
        matches: is_migration,
    },
    Rule {
        detector: NAME,
        weight: WEIGHT,
        reason: "CI/CD pipeline configuration",
        matches: is_ci,
    },
    Rule {
        detector: NAME,
        weight: WEIGHT,
        reason: "auth/security/permission code",
        matches: is_security,
    },
    Rule {
        detector: NAME,
        weight: WEIGHT,
        reason: "infrastructure (Docker/Terraform/Kubernetes)",
        matches: is_infra,
    },
    Rule {
        detector: NAME,
        weight: WEIGHT,
        reason: "dependency manifest",
        matches: is_dependency_manifest,
    },
    Rule {
        detector: LOCKFILE_NAME,
        weight: LOCKFILE_WEIGHT,
        reason: "dependency lockfile",
        matches: is_dependency_lockfile,
    },
];

/// Flags changes to migrations, CI/CD, auth/security, infra, dependency
/// manifests and dependency lockfiles. All signals are soft (Medium alone).
/// When several rules match one file (for example `auth/Dockerfile` or a
/// rename), every reason is kept but only the heaviest one has weight, so
/// path signals alone never sum to High.
pub struct HardPathDetector;

impl Detector for HardPathDetector {
    fn detect(&self, file: &FileDiff) -> Vec<Signal> {
        let mut signals: Vec<Signal> = RULES
            .iter()
            .filter_map(|rule| {
                let path = file.paths().find(|p| (rule.matches)(&PathParts::new(p)))?;
                Some(Signal::file(
                    rule.detector,
                    rule.weight,
                    format!("{}: {}", rule.reason, code(path)),
                ))
            })
            .collect();
        let max = signals.iter().map(|s| s.weight).max().unwrap_or(0);
        let mut kept = false;
        for s in &mut signals {
            if s.weight == max && !kept {
                kept = true;
            } else {
                s.weight = 0;
            }
        }
        signals
    }
}

/// True if `path` follows a common test-file naming or directory convention.
pub fn is_test_file(path: &str) -> bool {
    let p = PathParts::new(path);
    if p.has_dir(&["tests", "test", "__tests__"]) {
        return true;
    }
    if p.name.ends_with("_test.go") || p.name == "tests.rs" {
        return true;
    }
    let Some((stem, ext)) = p.name.rsplit_once('.') else {
        return false;
    };
    match ext {
        "ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs" => {
            stem.ends_with(".test") || stem.ends_with(".spec")
        }
        "py" => stem.starts_with("test_") || stem.ends_with("_test"),
        _ => false,
    }
}

/// True if `path` is a dependency lockfile.
pub fn is_lockfile(path: &str) -> bool {
    is_dependency_lockfile(&PathParts::new(path))
}

/// A path split into lowercase pieces for matching.
struct PathParts {
    full: String,
    dirs: Vec<String>,
    name: String,
    /// Words of all path segments, split on separators and camelCase.
    words: Vec<String>,
}

impl PathParts {
    fn new(path: &str) -> Self {
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let (name, dirs) = segments
            .split_last()
            .map_or(("", &[][..]), |(n, d)| (*n, d));
        Self {
            full: path.to_lowercase(),
            dirs: dirs.iter().map(|d| d.to_lowercase()).collect(),
            name: name.to_lowercase(),
            words: segments.iter().flat_map(|s| split_words(s)).collect(),
        }
    }

    fn has_dir(&self, names: &[&str]) -> bool {
        self.dirs.iter().any(|d| names.contains(&d.as_str()))
    }

    fn ext(&self) -> &str {
        self.name.rsplit_once('.').map_or("", |(_, e)| e)
    }
}

/// Split a path segment into lowercase words on non-alphanumerics and camelCase.
fn split_words(segment: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut prev_lower = false;
    for c in segment.chars() {
        if (!c.is_alphanumeric() || (c.is_uppercase() && prev_lower)) && !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
        if c.is_alphanumeric() {
            current.extend(c.to_lowercase());
        }
        prev_lower = c.is_lowercase() || c.is_ascii_digit();
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn is_migration(p: &PathParts) -> bool {
    p.has_dir(&["migrations", "migration", "migrate"])
        || p.words
            .iter()
            .any(|w| w == "migration" || w == "migrations")
        || p.full.contains("alembic/versions/")
        || p.name == "schema.prisma"
        || p.name == "schema.rb"
}

fn is_ci(p: &PathParts) -> bool {
    const FILES: [&str; 6] = [
        ".gitlab-ci.yml",
        "jenkinsfile",
        "azure-pipelines.yml",
        "bitbucket-pipelines.yml",
        ".travis.yml",
        "cloudbuild.yaml",
    ];
    p.full.starts_with(".github/workflows/")
        || p.full.starts_with(".github/actions/")
        || p.has_dir(&[".circleci", ".buildkite", ".gitlab"])
        || FILES.contains(&p.name.as_str())
}

fn is_security(p: &PathParts) -> bool {
    const WORDS: [&str; 20] = [
        "auth",
        "authn",
        "authz",
        "authentication",
        "authorization",
        "authorize",
        "oauth",
        "security",
        "permission",
        "permissions",
        "rbac",
        "acl",
        "acls",
        "secret",
        "secrets",
        "crypto",
        "credential",
        "credentials",
        "password",
        "passwords",
    ];
    p.words.iter().any(|w| WORDS.contains(&w.as_str()))
}

fn is_infra(p: &PathParts) -> bool {
    p.name.starts_with("dockerfile")
        || p.name.ends_with(".dockerfile")
        || p.name.starts_with("docker-compose")
        || p.name == "compose.yml"
        || p.name == "compose.yaml"
        || p.name.starts_with("kustomization.")
        || p.name == "chart.yaml"
        || matches!(p.ext(), "tf" | "tfvars" | "hcl")
        || p.has_dir(&[
            "terraform",
            "k8s",
            "kubernetes",
            "helm",
            "charts",
            "infra",
            "infrastructure",
        ])
}

fn is_dependency_manifest(p: &PathParts) -> bool {
    const FILES: [&str; 10] = [
        "cargo.toml",
        "package.json",
        "go.mod",
        "pipfile",
        "pyproject.toml",
        "gemfile",
        "pom.xml",
        "build.gradle",
        "build.gradle.kts",
        "composer.json",
    ];
    FILES.contains(&p.name.as_str())
        || (p.name.starts_with("requirements") && p.name.ends_with(".txt"))
}

fn is_dependency_lockfile(p: &PathParts) -> bool {
    const FILES: [&str; 20] = [
        "cargo.lock",
        "package-lock.json",
        "npm-shrinkwrap.json",
        "yarn.lock",
        "pnpm-lock.yaml",
        "bun.lock",
        "bun.lockb",
        "go.sum",
        "pipfile.lock",
        "poetry.lock",
        "uv.lock",
        "gemfile.lock",
        "composer.lock",
        "flake.lock",
        "podfile.lock",
        "mix.lock",
        "pubspec.lock",
        "packages.lock.json",
        "gradle.lockfile",
        "package.resolved",
    ];
    FILES.contains(&p.name.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::parse;

    fn signals(path: &str) -> Vec<Signal> {
        let diff = format!("--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-a\n+b\n");
        let file = parse(&diff).unwrap().remove(0);
        HardPathDetector.detect(&file)
    }

    fn reasons(path: &str) -> Vec<String> {
        signals(path)
            .into_iter()
            .inspect(|s| assert!(!s.hard && s.weight == WEIGHT))
            .map(|s| s.reason)
            .collect()
    }

    fn flagged(path: &str, reason: &str) -> bool {
        reasons(path).iter().any(|r| r.starts_with(reason))
    }

    #[test]
    fn flags_migrations() {
        assert!(flagged("db/migrations/001_init.sql", "database migration"));
        assert!(flagged(
            "src/20240101_add_user_migration.rs",
            "database migration"
        ));
        assert!(flagged("alembic/versions/abc.py", "database migration"));
    }

    #[test]
    fn flags_ci() {
        assert!(flagged(".github/workflows/ci.yml", "CI/CD"));
        assert!(flagged(".gitlab-ci.yml", "CI/CD"));
        assert!(flagged("Jenkinsfile", "CI/CD"));
    }

    #[test]
    fn flags_security_paths() {
        assert!(flagged("src/auth/login.ts", "auth/security"));
        assert!(flagged("src/AuthService.ts", "auth/security"));
        assert!(flagged("app/permissions.py", "auth/security"));
        assert!(!flagged("src/author.rs", "auth/security"));
    }

    #[test]
    fn flags_infra() {
        assert!(flagged("Dockerfile", "infrastructure"));
        assert!(flagged("deploy/main.tf", "infrastructure"));
        assert!(flagged("k8s/deployment.yaml", "infrastructure"));
        assert!(flagged("docker-compose.yml", "infrastructure"));
    }

    #[test]
    fn flags_dependency_manifests() {
        for p in [
            "Cargo.toml",
            "web/package.json",
            "go.mod",
            "pyproject.toml",
            "requirements-dev.txt",
            "Gemfile",
            "pom.xml",
            "build.gradle",
            "build.gradle.kts",
            "composer.json",
        ] {
            assert!(flagged(p, "dependency manifest"), "{p}");
            assert!(!is_lockfile(p), "{p}");
        }
    }

    #[test]
    fn flags_dependency_lockfiles_as_medium() {
        for p in [
            "go.sum",
            "Cargo.lock",
            "package-lock.json",
            "yarn.lock",
            "pnpm-lock.yaml",
            "poetry.lock",
            "uv.lock",
            "Gemfile.lock",
            "composer.lock",
            "Pipfile.lock",
            "flake.lock",
            "bun.lock",
            "bun.lockb",
            "web/package-lock.json",
            "Podfile.lock",
            "mix.lock",
            "pubspec.lock",
            "packages.lock.json",
            "gradle.lockfile",
            "Package.resolved",
        ] {
            assert!(is_lockfile(p), "{p}");
            let sigs = signals(p);
            assert_eq!(sigs.len(), 1, "{p}");
            assert_eq!(sigs[0].detector, LOCKFILE_NAME, "{p}");
            assert_eq!(sigs[0].weight, LOCKFILE_WEIGHT, "{p}");
            assert!(!sigs[0].hard, "{p}");
            assert!(sigs[0].reason.starts_with("dependency lockfile:"), "{p}");
            assert_eq!(
                crate::signal::Tier::bucket(sigs[0].weight, sigs[0].hard),
                crate::signal::Tier::Medium,
                "{p}"
            );
        }
    }

    #[test]
    fn path_rules_alone_are_medium() {
        for p in [
            "db/migrations/001_init.sql",
            ".github/workflows/ci.yml",
            "src/auth/login.ts",
            "Dockerfile",
            "Cargo.toml",
        ] {
            let sigs = signals(p);
            assert_eq!(sigs.len(), 1, "{p}");
            assert_eq!(
                crate::signal::Tier::bucket(sigs[0].weight, sigs[0].hard),
                crate::signal::Tier::Medium,
                "{p}"
            );
        }
    }

    #[test]
    fn overlapping_path_rules_do_not_sum_to_high() {
        let check = |sigs: Vec<Signal>, reasons: usize| {
            assert_eq!(sigs.len(), reasons, "{sigs:?}");
            let total: u32 = sigs.iter().map(|s| s.weight).sum();
            assert_eq!(total, WEIGHT, "{sigs:?}");
            assert!(sigs.iter().all(|s| !s.hard));
        };
        // Security + infra, CI + security, migration + security.
        check(signals("auth/Dockerfile"), 2);
        check(signals(".github/workflows/security.yml"), 2);
        check(signals("db/migrations/auth_users.sql"), 2);
        // A rename touches two sensitive paths.
        let diff = "diff --git a/src/auth.rs b/infra/main.tf\nsimilarity index 90%\nrename from src/auth.rs\nrename to infra/main.tf\n--- a/src/auth.rs\n+++ b/infra/main.tf\n@@ -1 +1 @@\n-a\n+b\n";
        check(HardPathDetector.detect(&parse(diff).unwrap()[0]), 2);
        // Manifest renamed to a lockfile: the heavier manifest weight is kept.
        let diff = "--- a/Cargo.toml\n+++ b/Cargo.lock\n@@ -1 +1 @@\n-a\n+b\n";
        check(HardPathDetector.detect(&parse(diff).unwrap()[0]), 2);
    }

    #[test]
    fn detects_test_files_across_languages() {
        for p in [
            // Go
            "config/env_test.go",
            "telemetry/telemetry_test.go",
            "main_test.go",
            // TypeScript / JavaScript
            "src/app.test.ts",
            "src/Button.test.tsx",
            "src/utils.test.js",
            "src/Card.test.jsx",
            "src/esm.test.mts",
            "src/cjs.test.cts",
            "src/mod.test.mjs",
            "src/old.test.cjs",
            "src/app.spec.ts",
            "src/Button.spec.tsx",
            "src/utils.spec.js",
            "src/Card.spec.jsx",
            "src/esm.spec.mts",
            "src/cjs.spec.cts",
            "src/mod.spec.mjs",
            "src/old.spec.cjs",
            "src/__tests__/app.ts",
            "__tests__/helpers/mock.js",
            // Python
            "test_auth.py",
            "app/test_billing.py",
            "app/billing_test.py",
            "tests/conftest.py",
            // Rust & general
            "tests/cli.rs",
            "crates/core/tests/integration.rs",
            "test/smoke.rs",
            "pkg/test/fixture.go",
            // Rust test submodules
            "src/tests.rs",
            "src/llm/tests.rs",
            "src/cost/Tests.rs",
            "tests.rs",
        ] {
            assert!(is_test_file(p), "expected test file: {p}");
        }
    }

    #[test]
    fn does_not_misclassify_production_files_as_tests() {
        for p in [
            "src/latest.rs",
            "src/contest.go",
            "src/attest.py",
            "src/protest.ts",
            "src/inspect.js",
            "src/test.rs",
            "src/attests.rs",
            "src/tests.rs.orig",
            "src/test.ts",
            "src/spec.js",
            "src/testing/helper.go",
            "src/test_utils/mod.rs",
            "config/env.go",
            "telemetry/telemetry.go",
            "src/api.rs",
            "Makefile",
        ] {
            assert!(!is_test_file(p), "expected production file: {p}");
        }
    }

    #[test]
    fn ignores_ordinary_source() {
        assert!(reasons("src/lib.rs").is_empty());
        assert!(reasons("README.md").is_empty());
    }

    #[test]
    fn splits_words() {
        assert_eq!(split_words("AuthService.ts"), vec!["auth", "service", "ts"]);
        assert_eq!(split_words("user_acl-v2"), vec!["user", "acl", "v2"]);
    }
}
