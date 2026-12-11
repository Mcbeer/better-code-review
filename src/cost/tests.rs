use super::*;
use crate::diff::parse;

fn file(path: &str, body: &str) -> FileDiff {
    let diff = format!("--- a/{path}\n+++ b/{path}\n{body}");
    parse(&diff).unwrap().remove(0)
}

/// A new file with the given content.
fn new_file(path: &str, content: &str) -> FileDiff {
    let lines: Vec<&str> = content.lines().collect();
    let mut diff = format!(
        "--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{} @@\n",
        lines.len()
    );
    for l in lines {
        diff.push('+');
        diff.push_str(l);
        diff.push('\n');
    }
    parse(&diff).unwrap().remove(0)
}

fn points(cost: &Cost, signal: &str) -> u32 {
    cost.breakdown
        .iter()
        .find(|p| p.signal == signal)
        .map_or(0, |p| p.points)
}

const ACTION_BUMP: &str = "\
@@ -10,5 +10,5 @@ jobs:
   build:
     runs-on: ubuntu-latest
     steps:
-      - uses: actions/checkout@v4
+      - uses: actions/checkout@v5
       - run: cargo test
";

const CI_WORKFLOW: &str = "\
name: CI
on:
  push:
    branches: [main]
  pull_request:
permissions:
  contents: read
jobs:
  lint:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v5
      - name: Install toolchain
        uses: dtolnay/rust-toolchain@stable
        with:
          components: clippy, rustfmt
      - name: Format
        run: cargo fmt --check
      - name: Clippy
        run: cargo clippy --all-targets -- -D warnings
  test:
    needs: lint
    strategy:
      matrix:
        os: [ubuntu-latest, macos-latest]
    runs-on: ${{ matrix.os }}
    steps:
      - uses: actions/checkout@v5
      - name: Cache
        uses: actions/cache@v4
        with:
          path: target
          key: ${{ runner.os }}-cargo
      - name: Test
        run: |
          cargo test --all
          cargo test --doc
  release:
    if: github.ref == 'refs/heads/main'
    needs: [lint, test]
    runs-on: ubuntu-latest
    permissions:
      contents: write
    steps:
      - uses: actions/checkout@v5
      - name: Build
        run: cargo build --release
      - name: Upload
        uses: actions/upload-artifact@v4
        with:
          name: binary
          path: target/release/app
";

#[test]
fn action_bump_is_low_cost_and_new_workflow_is_high_cost() {
    let bump = estimate(&file(".github/workflows/ci.yml", ACTION_BUMP));
    assert_eq!(bump.tier, Tier::Low, "{bump:?}");
    assert!((1..=5).contains(&bump.score), "{bump:?}");
    assert_eq!(points(&bump, "declarations"), 0, "a bump is not a new step");

    let workflow = estimate(&new_file(".github/workflows/ci.yml", CI_WORKFLOW));
    assert_eq!(workflow.tier, Tier::High, "{workflow:?}");
    assert!(points(&workflow, "declarations") > 0, "{workflow:?}");
}

#[test]
fn lockfile_and_cosmetic_changes_cost_nothing() {
    let mut body = String::from("@@ -1,0 +1,40 @@\n");
    for i in 0..40 {
        body.push_str(&format!("+example.com/dep{i} v1.0.0 h1:abc{i}=\n"));
    }
    let lock = estimate(&file("go.sum", &body));
    assert_eq!((lock.score, lock.tier), (0, Tier::Low));
    assert!(lock.breakdown.is_empty());

    let fmt = estimate(&file(
        "a.rs",
        "@@ -1,1 +1,3 @@\n-fn f() { g(1,2) }\n+fn f() {\n+    g(1, 2)\n+}\n",
    ));
    assert_eq!((fmt.score, fmt.tier), (0, Tier::Low));
}

#[test]
fn binary_and_header_only_changes_cost_nothing() {
    let diff = "\
diff --git a/img.png b/img.png
Binary files a/img.png and b/img.png differ
diff --git a/run.sh b/run.sh
old mode 100644
new mode 100755
diff --git a/a.rs b/b.rs
similarity index 100%
rename from a.rs
rename to b.rs
";
    for f in parse(diff).unwrap() {
        assert_eq!(estimate(&f).score, 0, "{}", f.path());
    }
}

const FLAT: &str = "\
fn route(x: u32) -> u32 {
    if x == 1 {
        return 10;
    }
    if x == 2 {
        return 20;
    }
    if x == 3 {
        return 30;
    }
    0
}
";

const NESTED: &str = "\
fn route(x: u32) -> u32 {
    if x > 1 {
        if x > 2 {
            if x > 3 {
                return 30;
            }
        }
    }
    0
}
";

#[test]
fn nested_code_costs_more_than_flat_code() {
    let flat = estimate(&new_file("a.rs", FLAT));
    let nested = estimate(&new_file("a.rs", NESTED));
    assert!(
        points(&nested, "complexity") > points(&flat, "complexity"),
        "flat {flat:?}\nnested {nested:?}"
    );
    assert!(nested.score > flat.score);
}

#[test]
fn scattered_hunks_cost_more_than_one_hunk() {
    let one = estimate(&file(
        "notes.txt",
        "@@ -1,4 +1,4 @@\n-a\n-b\n+c\n+d\n x\n y\n",
    ));
    let scattered = estimate(&file(
        "notes.txt",
        "@@ -1 +1 @@\n-a\n+c\n@@ -20 +20 @@\n-b\n+d\n",
    ));
    assert_eq!(points(&one, "scatter"), 0);
    assert_eq!(points(&scattered, "scatter"), SCATTER_POINTS);
    assert!(scattered.score > one.score);
}

#[test]
fn tree_sitter_complexity_in_every_language() {
    let cases = [
        (
            "a.rs",
            "fn f(x: Option<u32>) -> u32 {\n    match x {\n        Some(v) if v > 0 && v < 9 => v,\n        _ => 0,\n    }\n}\n",
            3,
        ),
        (
            "a.ts",
            "function f(x: number) {\n  for (const i of [1]) {\n    if (x > i || x < 0) { return 1; }\n  }\n  return x ? 2 : 3;\n}\n",
            4,
        ),
        (
            "a.py",
            "def f(x):\n    try:\n        if x and x > 1:\n            return 1\n        elif x:\n            return 2\n    except ValueError:\n        return 3\n",
            4,
        ),
        (
            "a.go",
            "package a\n\nfunc f(x int) int {\n\tswitch {\n\tcase x > 1 && x < 5:\n\t\treturn 1\n\t}\n\tfor x > 0 {\n\t\tx--\n\t}\n\treturn x\n}\n",
            3,
        ),
    ];
    for (path, src, decisions) in cases {
        let cost = estimate(&new_file(path, src));
        let part = cost
            .breakdown
            .iter()
            .find(|p| p.signal == "complexity")
            .unwrap_or_else(|| panic!("{path}: {cost:?}"));
        assert!(
            part.detail
                .starts_with(&format!("{decisions} decision points")),
            "{path}: {part:?}"
        );
        assert!(points(&cost, "declarations") > 0, "{path}: {cost:?}");
    }
}

#[test]
fn nesting_increases_with_depth_in_every_language() {
    let cases = [
        ("a.ts", "if (a) {\n  if (b) {\n    x();\n  }\n}\n"),
        ("a.py", "if a:\n    if b:\n        x()\n"),
        (
            "a.go",
            "package a\n\nfunc f() {\n\tif a {\n\t\tif b {\n\t\t\tx()\n\t\t}\n\t}\n}\n",
        ),
    ];
    for (path, src) in cases {
        let cost = estimate(&new_file(path, src));
        let part = cost
            .breakdown
            .iter()
            .find(|p| p.signal == "complexity")
            .unwrap();
        assert_eq!(part.detail, "2 decision points, max nesting 1", "{path}");
    }
}

#[test]
fn changed_signature_is_not_a_new_declaration() {
    let cost = estimate(&file(
        "a.rs",
        "@@ -1,3 +1,3 @@\n-fn run(a: u32) -> u32 {\n+fn run(a: u64) -> u64 {\n     a + 1\n }\n",
    ));
    assert_eq!(points(&cost, "declarations"), 0, "{cost:?}");
}

#[test]
fn calibration() {
    let helper = "\
/// Clamp a value.
fn clamp(x: i32, lo: i32, hi: i32) -> i32 {
    if x < lo {
        return lo;
    }
    if x > hi {
        return hi;
    }
    x
}
";
    let cost = estimate(&new_file("a.rs", helper));
    assert_eq!(cost.tier, Tier::Low, "helper {cost:?}");

    let mut function = String::from("fn process(items: &[Item]) -> Vec<Out> {\n");
    function.push_str("    let mut out = Vec::new();\n");
    function.push_str("    for item in items {\n");
    function.push_str("        if item.skip {\n            continue;\n        }\n");
    for i in 0..30 {
        function.push_str(&format!("        let v{i} = item.value * {i};\n"));
    }
    function.push_str("        out.push(Out::new(v0));\n    }\n    out\n}\n");
    let cost = estimate(&new_file("a.rs", &function));
    assert_eq!(cost.tier, Tier::Medium, "function {cost:?}");

    let mut module = String::new();
    for f in 0..6 {
        module.push_str(&format!("pub fn f{f}(x: u32, y: u32) -> u32 {{\n"));
        module.push_str("    let mut acc = 0;\n");
        module.push_str("    for i in 0..x {\n");
        module.push_str("        if i % 2 == 0 && y > 0 {\n");
        module.push_str("            acc += match i {\n");
        module.push_str(
            "                0 => 1,\n                1 => 2,\n                _ => 3,\n",
        );
        module.push_str("            };\n        }\n    }\n    acc\n}\n\n");
    }
    let cost = estimate(&new_file("a.rs", &module));
    assert_eq!(cost.tier, Tier::High, "module {cost:?}");
}

#[test]
fn tiers_by_threshold() {
    assert_eq!(tier(0), Tier::Low);
    assert_eq!(tier(MEDIUM_THRESHOLD - 1), Tier::Low);
    assert_eq!(tier(MEDIUM_THRESHOLD), Tier::Medium);
    assert_eq!(tier(HIGH_THRESHOLD - 1), Tier::Medium);
    assert_eq!(tier(HIGH_THRESHOLD), Tier::High);
}

/// A one-hunk diff of `path`. Each line starts with ' ', '+' or '-'.
fn hunk_file(path: &str, lines: &[&str]) -> FileDiff {
    let old = lines.iter().filter(|l| !l.starts_with('+')).count();
    let new = lines.iter().filter(|l| !l.starts_with('-')).count();
    let mut body = format!("@@ -1,{old} +1,{new} @@\n");
    for l in lines {
        body.push_str(l);
        body.push('\n');
    }
    file(path, &body)
}

fn detail(cost: &Cost, signal: &str) -> String {
    cost.breakdown
        .iter()
        .find(|p| p.signal == signal)
        .map_or(String::new(), |p| p.detail.clone())
}

#[test]
fn yaml_reindent_is_not_cosmetic_for_cost() {
    let f = hunk_file(
        ".github/workflows/ci.yml",
        &[
            " jobs:",
            "   build:",
            "+    env:",
            "+      FOO: bar",
            "     steps:",
            "       - run: make",
            "-        env:",
            "-          FOO: bar",
        ],
    );
    // Risk keeps its own cosmetic check; cost sees the moved key.
    assert!(crate::cosmetic::is_cosmetic(&f.hunks[0], f.path()));
    let cost = estimate(&f);
    assert!(cost.score > 0, "{cost:?}");

    let spaced = hunk_file("a.yml", &[" a:", "-  b:  1", "+  b: 1"]);
    assert_eq!(estimate(&spaced).score, 0, "inner whitespace is cosmetic");
}

#[test]
fn workflow_items_only_in_workflow_files() {
    let content = "steps:\n  - name: one\n  - name: two\n";
    let plain = estimate(&new_file("docs/steps.txt", content));
    assert_eq!(points(&plain, "declarations"), 0, "{plain:?}");
    let workflow = estimate(&new_file(".github/workflows/a.yml", content));
    assert_eq!(detail(&workflow, "declarations"), "2 new workflow items");
}

#[test]
fn block_scalar_lines_are_not_steps() {
    let content = "\
jobs:
  build:
    steps:
      - name: Script
        run: |
          echo hi
          - name: not a step
          jobs:
      - run: |
          cargo build
          - name: also not a step
      - run: cargo test
";
    let cost = estimate(&new_file(".github/workflows/a.yml", content));
    // Job `build`, step `Script` and two unnamed `run` steps.
    assert_eq!(detail(&cost, "declarations"), "4 new workflow items");
}

#[test]
fn unnamed_run_steps_are_identified_by_script() {
    let f = hunk_file(
        ".github/workflows/a.yml",
        &[
            "     steps:",
            "       - run: |",
            "           cargo build",
            "+      - run: |",
            "+          cargo test",
        ],
    );
    assert_eq!(detail(&estimate(&f), "declarations"), "1 new workflow item");
}

#[test]
fn four_space_jobs_are_found() {
    let content = "\
jobs:
    build:
        runs-on: ubuntu-latest
    test:
        runs-on: ubuntu-latest
";
    let cost = estimate(&new_file(".github/workflows/a.yml", content));
    assert_eq!(detail(&cost, "declarations"), "2 new workflow items");
}

#[test]
fn four_space_action_bump_stays_low() {
    let f = hunk_file(
        ".github/workflows/a.yml",
        &[
            " jobs:",
            "     build:",
            "         steps:",
            "-            - uses: actions/checkout@v4",
            "+            - uses: actions/checkout@v5",
        ],
    );
    let cost = estimate(&f);
    assert_eq!(cost.tier, Tier::Low, "{cost:?}");
    assert_eq!(points(&cost, "declarations"), 0, "{cost:?}");
}

#[test]
fn same_name_in_another_scope_is_a_new_declaration() {
    let cases: [(&str, &[&str]); 4] = [
        (
            "a.rs",
            &[
                " impl A {",
                "     fn run(&self) {}",
                " }",
                " impl B {",
                "+    fn run(&self) {}",
                " }",
            ],
        ),
        ("a.go", &[" func (a *A) Run() {}", "+func (b *B) Run() {}"]),
        (
            "a.ts",
            &[
                " class A {",
                "   run() {}",
                " }",
                " class B {",
                "+  run() {}",
                " }",
            ],
        ),
        (
            "a.py",
            &[
                " class A:",
                "     def run(self):",
                "         pass",
                " class B:",
                "+    def run(self):",
                "+        pass",
            ],
        ),
    ];
    for (path, lines) in cases {
        let cost = estimate(&hunk_file(path, lines));
        assert_eq!(
            detail(&cost, "declarations"),
            "1 new declaration",
            "{path}: {cost:?}"
        );
    }
}

#[test]
fn signature_edit_in_scope_is_not_new() {
    let cost = estimate(&hunk_file(
        "a.rs",
        &[
            " impl A {",
            "-    fn run(&self, x: u32) {}",
            "+    fn run(&self, x: u64) {}",
            " }",
            " impl B {",
            "     fn run(&self) {}",
            " }",
        ],
    ));
    assert_eq!(points(&cost, "declarations"), 0, "{cost:?}");
}

#[test]
fn unbraced_nesting_costs_more() {
    let flat = estimate(&new_file("a.ts", "if (a) x();\nif (b) y();\n"));
    let nested = estimate(&new_file("a.ts", "if (a) if (b) x();\n"));
    assert_eq!(
        detail(&flat, "complexity"),
        "2 decision points, max nesting 0"
    );
    assert_eq!(
        detail(&nested, "complexity"),
        "2 decision points, max nesting 1"
    );
    assert!(nested.score > flat.score);
    let else_if = estimate(&new_file("a.ts", "if (a) x();\nelse if (b) y();\n"));
    assert_eq!(
        detail(&else_if, "complexity"),
        "2 decision points, max nesting 0",
        "else if is not nesting"
    );
}

#[test]
fn multiline_condition_edits_count_but_body_edits_do_not() {
    let cases: [(&str, &[&str]); 4] = [
        (
            "a.rs",
            &[
                " fn f() {",
                "     if x",
                "-        > 1",
                "+        > 2",
                "     {",
                "         y();",
                "     }",
                " }",
            ],
        ),
        ("a.ts", &[" if (x >", "-  1) {", "+  2) {", "   y();", " }"]),
        (
            "a.py",
            &[" if (x >", "-        1):", "+        2):", "     y()"],
        ),
        (
            "a.go",
            &[
                " func f() {",
                " \tif x >",
                "-\t\t1 {",
                "+\t\t2 {",
                " \t\ty()",
                " \t}",
                " }",
            ],
        ),
    ];
    for (path, lines) in cases {
        let cost = estimate(&hunk_file(path, lines));
        assert!(
            detail(&cost, "complexity").starts_with("1 decision point,"),
            "{path}: {cost:?}"
        );
    }
    let body_only = estimate(&hunk_file(
        "a.rs",
        &[" if x > 1 {", "-    a();", "+    b();", " }"],
    ));
    assert_eq!(points(&body_only, "complexity"), 0, "{body_only:?}");
}

#[test]
fn yaml_quoted_and_script_whitespace_is_not_cosmetic() {
    let script = |old: &str, new: &str| {
        estimate(&hunk_file(
            ".github/workflows/a.yml",
            &[
                " jobs:",
                "   build:",
                "     steps:",
                "       - run: |",
                &format!("-          {old}"),
                &format!("+          {new}"),
            ],
        ))
    };
    for (old, new) in [
        (r#"printf "%s" "a b""#, r#"printf "%s" "ab""#),
        ("ls -la", "ls - la"),
        ("#!/bin/sh", "#!/bin/bash"),
    ] {
        let cost = script(old, new);
        assert!(cost.score > 0, "{old} -> {new}: {cost:?}");
    }
    let quoted = hunk_file("a.yml", &[" a:", "-  b: \"x y\"", "+  b: \"xy\""]);
    assert!(estimate(&quoted).score > 0);
    let comment = hunk_file("a.yml", &[" a:", "-  b: 1 # old", "+  b:  1 # new"]);
    assert_eq!(estimate(&comment).score, 0, "comment and spacing only");
}

#[test]
fn yaml_header_comments_are_ignored() {
    let jobs = estimate(&new_file(
        ".github/workflows/a.yml",
        "jobs: # all jobs\n  build:\n    runs-on: x\n",
    ));
    assert_eq!(detail(&jobs, "declarations"), "1 new workflow item");

    let content = "\
jobs:
  build:
    steps:
      - run: | # literal script
          - name: not a step
      - run: >2-
          - name: also not a step
";
    let cost = estimate(&new_file(".github/workflows/a.yml", content));
    // Job `build` and two unnamed `run` steps.
    assert_eq!(detail(&cost, "declarations"), "3 new workflow items");
}

#[test]
fn block_indicators() {
    for v in ["|", ">", "|-", ">+", "|2", ">2-", "|-2"] {
        assert!(layout_indicator(v), "{v}");
    }
    for v in ["|x", "|--", "|22", "a"] {
        assert!(!layout_indicator(v), "{v}");
    }
}

fn layout_indicator(v: &str) -> bool {
    estimate(&new_file(
        ".github/workflows/a.yml",
        &format!("steps:\n  - run: {v}\n      - name: x\n"),
    ))
    .breakdown
    .iter()
    .any(|p| p.signal == "declarations" && p.detail == "1 new workflow item")
}

#[test]
fn workflow_files_only_in_root_workflows_dir() {
    let content = "jobs:\n  build:\n    runs-on: x\n";
    for path in [
        ".github/workflows/sub/ci.yml",
        "foo/.github/workflows/ci.yml",
        ".github/workflows/ci.txt",
    ] {
        let cost = estimate(&new_file(path, content));
        assert_eq!(points(&cost, "declarations"), 0, "{path}");
    }
    let cost = estimate(&new_file(".github/workflows/ci.yaml", content));
    assert_eq!(detail(&cost, "declarations"), "1 new workflow item");
}

#[test]
fn nested_function_in_another_function_is_new() {
    let cost = estimate(&hunk_file(
        "a.py",
        &[
            " def outer_a():",
            "     def run():",
            "         pass",
            " def outer_b():",
            "+    def run():",
            "+        pass",
        ],
    ));
    assert_eq!(
        detail(&cost, "declarations"),
        "1 new declaration",
        "{cost:?}"
    );
}

#[test]
fn do_while_condition_edits_count_but_body_edits_do_not() {
    let condition = estimate(&hunk_file(
        "a.ts",
        &[" do {", "   x();", " } while (a >", "-  1);", "+  2);"],
    ));
    assert!(
        detail(&condition, "complexity").starts_with("1 decision point,"),
        "{condition:?}"
    );
    let body = estimate(&hunk_file(
        "a.ts",
        &[" do {", "-  x();", "+  y();", " } while (a >", "   1);"],
    ));
    assert_eq!(points(&body, "complexity"), 0, "{body:?}");
}

#[test]
fn yaml_script_trailing_spaces_and_blank_lines_are_not_cosmetic() {
    let script = |lines: &[&str]| {
        let mut all = vec![" jobs:", "   build:", "     steps:", "       - run: |"];
        all.extend_from_slice(lines);
        estimate(&hunk_file(".github/workflows/a.yml", &all))
    };
    let trailing = script(&["-          echo hi  ", "+          echo hi"]);
    assert!(trailing.score > 0, "{trailing:?}");
    let blank = script(&["           echo a", "-", "           echo b"]);
    assert!(blank.score > 0, "{blank:?}");
    assert_eq!(points(&blank, "lines"), 1, "{blank:?}");
    // A blank line after the script, between steps, is still cosmetic.
    let between = script(&["           echo a", "-", "       - run: b"]);
    assert_eq!(between.score, 0, "{between:?}");
}

#[test]
fn yaml_escaped_quotes_keep_string_content() {
    let edit = |old: &str, new: &str| {
        estimate(&hunk_file(
            "a.yml",
            &[" a:", &format!("-  b: {old}"), &format!("+  b: {new}")],
        ))
        .score
    };
    // `#` and spaces after an escaped quote are still inside the string.
    assert!(edit(r#""a \" b # x""#, r#""a \" b # y""#) > 0);
    assert!(edit(r#""a \" b  c""#, r#""a \" b c""#) > 0);
    assert!(edit(r#""say \"hi\" # keep""#, r#""say \"hi\" # kept""#) > 0);
    assert!(
        edit(r#""a\\" # x"#, r#""a\\" # y"#) == 0,
        "comment after \\\\"
    );
    assert!(edit("'it''s # x'", "'it''s # y'") > 0);
    // A real comment after the string is still a comment.
    assert_eq!(edit(r#""a \" b" # x"#, r#""a \" b" # y"#), 0);
}
