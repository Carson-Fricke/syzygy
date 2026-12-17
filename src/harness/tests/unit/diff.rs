use super::*;

/// `count` lines, `l1` to `l<count>`, with `changes` replacing some.
fn numbered(count: usize, changes: &[(usize, &str)]) -> String {
    (1..=count)
        .map(|n| match changes.iter().find(|(at, _)| *at == n) {
            Some((_, line)) => format!("{line}\n"),
            None => format!("l{n}\n"),
        })
        .collect()
}

fn headers(diff: &str) -> Vec<&str> {
    diff.lines().filter(|line| line.starts_with("@@")).collect()
}

#[test]
fn a_created_or_deleted_file_is_diffed_from_or_to_nothing() {
    assert_eq!(
        unified("notes.md", None, Some("first\nsecond\n")),
        "--- /dev/null\n+++ b/notes.md\n@@ -0,0 +1,2 @@\n+first\n+second\n"
    );
    assert_eq!(
        unified("gone.txt", Some("x\n"), None),
        "--- a/gone.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-x\n"
    );
    assert_eq!(
        unified("empty", None, Some("")),
        "--- /dev/null\n+++ b/empty\n",
        "an empty file has no lines to add"
    );
    assert_eq!(
        unified("same", Some("a\n"), Some("a\n")),
        "--- a/same\n+++ b/same\n"
    );
}

#[test]
fn a_change_shows_three_lines_around_it() {
    let diff = unified(
        "src/lib.rs",
        Some(&numbered(10, &[])),
        Some(&numbered(10, &[(5, "five")])),
    );
    assert_eq!(
        diff,
        "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -2,7 +2,7 @@\n l2\n l3\n l4\n-l5\n+five\n l6\n l7\n l8\n"
    );
}

#[test]
fn changes_join_one_hunk_while_their_context_meets() {
    let old = numbered(20, &[]);
    let diff = |changes: &[(usize, &str)]| unified("f", Some(&old), Some(&numbered(20, changes)));
    let apart = diff(&[(2, "two"), (15, "fifteen")]);
    assert_eq!(headers(&apart), ["@@ -1,5 +1,5 @@", "@@ -12,7 +12,7 @@"]);
    assert!(apart.contains("\n l12\n l13\n l14\n-l15\n+fifteen\n l16\n l17\n l18\n"));
    // Six kept lines between two changes are both changes' context.
    assert_eq!(headers(&diff(&[(2, "two"), (9, "nine")])).len(), 1);
    assert_eq!(headers(&diff(&[(2, "two"), (10, "ten")])).len(), 2);
}

#[test]
fn unchanged_lines_inside_a_change_stay_context() {
    let diff = unified(
        "a.rs",
        Some("fn a() {\n    one();\n    two();\n}\n"),
        Some("fn b() {\n    one();\n    three();\n}\n"),
    );
    assert_eq!(
        diff,
        "--- a/a.rs\n+++ b/a.rs\n@@ -1,4 +1,4 @@\n-fn a() {\n+fn b() {\n     one();\n-    two();\n+    three();\n }\n"
    );
}

#[test]
fn a_last_line_without_an_ending_is_marked() {
    assert_eq!(
        unified("f", Some("a\nb"), Some("a\nc")),
        "--- a/f\n+++ b/f\n@@ -1,2 +1,2 @@\n a\n-b\n\\ No newline at end of file\n+c\n\\ No newline at end of file\n"
    );
    assert_eq!(
        unified("f", Some("a"), Some("a\n")),
        "--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n\\ No newline at end of file\n+a\n"
    );
}

#[test]
fn a_change_too_large_to_compare_replaces_its_lines() {
    let body: String = (0..2_000).map(|n| format!("x{n}\n")).collect();
    let diff = unified(
        "big",
        Some(&format!("start\n{body}end\n")),
        Some(&format!("START\n{body}END\n")),
    );
    let count = |mark: char| {
        diff.lines()
            .skip(2)
            .filter(|line| line.starts_with(mark))
            .count()
    };
    assert_eq!((count('-'), count('+')), (2_002, 2_002));
    assert_eq!(headers(&diff), ["@@ -1,2002 +1,2002 @@"]);
    // A smaller one keeps what it can.
    let body: String = (0..200).map(|n| format!("x{n}\n")).collect();
    let diff = unified(
        "small",
        Some(&format!("start\n{body}end\n")),
        Some(&format!("START\n{body}END\n")),
    );
    assert_eq!(headers(&diff), ["@@ -1,4 +1,4 @@", "@@ -199,4 +199,4 @@"]);
}
