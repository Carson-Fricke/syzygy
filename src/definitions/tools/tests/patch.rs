//! Codex's `apply_patch` through `plan` and `commit`: the results captured
//! from the Codex CLI, Codex's own tests of applying patches (ported from
//! openai/codex `codex-rs/apply-patch/src/lib.rs` and `file_update_tests.rs`
//! at `rust-v0.179.0`, def35dc, Apache License 2.0), and the edges of the
//! port.

use std::{fs, io, path::MAIN_SEPARATOR, time::Duration};

use base64::Engine;
use runtime::workspace::Workspace;
use serde_json::Value;
use syzygy_local_tools::patch::{self, Change, Kind, display_path};
use tempfile::{TempDir, tempdir};

/// A patch with `body` between its markers.
fn wrap_patch(body: &str) -> String {
    format!("*** Begin Patch\n{body}\n*** End Patch")
}

/// A temporary directory and the workspace at it.
fn workspace() -> (TempDir, Workspace) {
    let dir = tempdir().unwrap();
    let workspace = Workspace::new(dir.path()).unwrap();
    (dir, workspace)
}

/// Plans and commits `patch`, and returns what the freeform tool returns to
/// the model, as a success or a failure.
fn run(workspace: &Workspace, patch: &str) -> Result<String, String> {
    let changes = patch::plan(workspace, patch).map_err(|error| patch::refused(&error))?;
    match patch::commit(&changes) {
        Ok(()) => Ok(patch::applied(&changes, Duration::ZERO)),
        Err(error) => Err(patch::not_applied(&error, Duration::ZERO)),
    }
}

/// The summary Codex prints, inside the freeform tool's result.
fn output(summary: &str) -> String {
    format!(
        "Exit code: 0\nWall time: 0 seconds\nOutput:\nSuccess. Updated the following files:\n{summary}"
    )
}

/// The files of the project the capture ran in; see `capture_results.py`.
fn capture_project(root: &std::path::Path) {
    fs::write(
        root.join("notes.txt"),
        "alpha\nbeta\ngamma\ndelta\nalpha again\n",
    )
    .unwrap();
    fs::write(root.join("other.txt"), "untouched\n").unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("src").join("app.py"),
        "def main():\n    return 'alpha'\n",
    )
    .unwrap();
    let png = base64::engine::general_purpose::STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==")
        .unwrap();
    fs::write(root.join("pic.png"), png).unwrap();
    fs::write(root.join("remove.txt"), "bye\n").unwrap();
}

#[test]
fn the_captured_codex_results_are_reproduced() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../harness/tests/fixtures/codex_results.json"
    ))
    .unwrap();
    let (dir, workspace) = workspace();
    capture_project(dir.path());
    let root = display_path(workspace.root());
    // The capture ran on Windows; elsewhere the separator and the text of a
    // missing file's error are the platform's.
    let missing = io::Error::from_raw_os_error(2).to_string();

    let calls: Vec<&Value> = fixture["calls"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|call| call["tool"] == "apply_patch")
        .collect();
    assert_eq!(calls.len(), 3);
    for call in calls {
        let patch = call["arguments"].as_str().unwrap();
        let expected = call["result"]["output"]
            .as_str()
            .unwrap()
            .replace("{root}\\", &format!("{root}{MAIN_SEPARATOR}"))
            .replace(
                "The system cannot find the file specified. (os error 2)",
                &missing,
            );
        let result = run(&workspace, patch);
        assert_eq!(result.unwrap_or_else(|error| error), expected, "{patch}");
    }

    let read = |name: &str| fs::read_to_string(dir.path().join(name)).unwrap();
    assert_eq!(read("added.txt"), "one\ntwo\n");
    assert_eq!(
        read("notes.txt"),
        "alpha\nBETA\ngamma\ndelta\nalpha again\n"
    );
    assert!(!dir.path().join("remove.txt").exists());
    assert!(!dir.path().join("missing.txt").exists());
}

#[test]
fn test_add_file_hunk_creates_file_with_contents() {
    let (dir, workspace) = workspace();
    let path = dir.path().join("add.txt");
    let patch = wrap_patch(&format!("*** Add File: {}\n+ab\n+cd", path.display()));
    assert_eq!(
        run(&workspace, &patch),
        Ok(output(&format!("A {}\n", path.display())))
    );
    assert_eq!(fs::read_to_string(path).unwrap(), "ab\ncd\n");
}

#[test]
fn test_apply_patch_hunks_accept_relative_and_absolute_paths() {
    let (dir, workspace) = workspace();
    let relative_add = dir.path().join("relative-add.txt");
    let absolute_add = dir.path().join("absolute-add.txt");
    let relative_delete = dir.path().join("relative-delete.txt");
    let absolute_delete = dir.path().join("absolute-delete.txt");
    let relative_update = dir.path().join("relative-update.txt");
    let absolute_update = dir.path().join("absolute-update.txt");
    fs::write(&relative_delete, "delete relative\n").unwrap();
    fs::write(&absolute_delete, "delete absolute\n").unwrap();
    fs::write(&relative_update, "relative old\n").unwrap();
    fs::write(&absolute_update, "absolute old\n").unwrap();

    let patch = wrap_patch(&format!(
        r#"*** Add File: relative-add.txt
+relative add
*** Add File: {}
+absolute add
*** Delete File: relative-delete.txt
*** Delete File: {}
*** Update File: relative-update.txt
@@
-relative old
+relative new
*** Update File: {}
@@
-absolute old
+absolute new"#,
        absolute_add.display(),
        absolute_delete.display(),
        absolute_update.display(),
    ));

    assert_eq!(
        run(&workspace, &patch),
        Ok(output(&format!(
            "A relative-add.txt\nA {}\nM relative-update.txt\nM {}\nD relative-delete.txt\nD {}\n",
            absolute_add.display(),
            absolute_update.display(),
            absolute_delete.display(),
        )))
    );
    assert_eq!(fs::read_to_string(&relative_add).unwrap(), "relative add\n");
    assert_eq!(fs::read_to_string(&absolute_add).unwrap(), "absolute add\n");
    assert!(!relative_delete.exists());
    assert!(!absolute_delete.exists());
    assert_eq!(
        fs::read_to_string(&relative_update).unwrap(),
        "relative new\n"
    );
    assert_eq!(
        fs::read_to_string(&absolute_update).unwrap(),
        "absolute new\n"
    );
}

#[test]
fn test_delete_file_hunk_removes_file() {
    let (dir, workspace) = workspace();
    let path = dir.path().join("del.txt");
    fs::write(&path, "x").unwrap();
    let patch = wrap_patch(&format!("*** Delete File: {}", path.display()));
    assert_eq!(
        run(&workspace, &patch),
        Ok(output(&format!("D {}\n", path.display())))
    );
    assert!(!path.exists());
}

#[test]
fn test_update_file_hunk_modifies_content() {
    let (dir, workspace) = workspace();
    let path = dir.path().join("update.txt");
    fs::write(&path, "foo\nbar\n").unwrap();
    let patch = wrap_patch(&format!(
        "*** Update File: {}\n@@\n foo\n-bar\n+baz",
        path.display()
    ));
    assert_eq!(
        run(&workspace, &patch),
        Ok(output(&format!("M {}\n", path.display())))
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "foo\nbaz\n");
}

#[test]
fn test_update_file_hunk_can_move_file() {
    let (dir, workspace) = workspace();
    let src = dir.path().join("src.txt");
    let dest = dir.path().join("dst.txt");
    fs::write(&src, "line\n").unwrap();
    let patch = wrap_patch(&format!(
        "*** Update File: {}\n*** Move to: {}\n@@\n-line\n+line2",
        src.display(),
        dest.display()
    ));
    assert_eq!(
        run(&workspace, &patch),
        Ok(output(&format!("M {}\n", dest.display())))
    );
    assert!(!src.exists());
    assert_eq!(fs::read_to_string(&dest).unwrap(), "line2\n");
}

/// One update hunk with two chunks changes two places in its file, and the
/// summary lists the file once.
#[test]
fn test_multiple_update_chunks_apply_to_single_file() {
    let (dir, workspace) = workspace();
    let path = dir.path().join("multi.txt");
    fs::write(&path, "foo\nbar\nbaz\nqux\n").unwrap();
    let patch = wrap_patch(&format!(
        "*** Update File: {}\n@@\n foo\n-bar\n+BAR\n@@\n baz\n-qux\n+QUX",
        path.display()
    ));
    assert_eq!(
        run(&workspace, &patch),
        Ok(output(&format!("M {}\n", path.display())))
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "foo\nBAR\nbaz\nQUX\n");
}

/// Additions, deletions and replacements in chunks far apart in one file,
/// with a line added at the end.
#[test]
fn test_update_file_hunk_interleaved_changes() {
    let (dir, workspace) = workspace();
    let path = dir.path().join("interleaved.txt");
    fs::write(&path, "a\nb\nc\nd\ne\nf\n").unwrap();
    let patch = wrap_patch(&format!(
        "*** Update File: {}\n@@\n a\n-b\n+B\n@@\n c\n d\n-e\n+E\n@@\n f\n+g\n*** End of File",
        path.display()
    ));
    assert_eq!(
        run(&workspace, &patch),
        Ok(output(&format!("M {}\n", path.display())))
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "a\nB\nc\nd\nE\nf\ng\n");
}

#[test]
fn test_pure_addition_chunk_followed_by_removal() {
    let (dir, workspace) = workspace();
    let path = dir.path().join("panic.txt");
    fs::write(&path, "line1\nline2\nline3\n").unwrap();
    let patch = wrap_patch(&format!(
        "*** Update File: {}\n@@\n+after-context\n+second-line\n@@\n line1\n-line2\n-line3\n+line2-replacement",
        path.display()
    ));
    run(&workspace, &patch).unwrap();
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        "line1\nline2-replacement\nafter-context\nsecond-line\n"
    );
}

/// A patch written with ASCII updates a line with typographic punctuation
/// (EN DASH, NON-BREAKING HYPHEN).
#[test]
fn test_update_line_with_unicode_dash() {
    let (dir, workspace) = workspace();
    let path = dir.path().join("unicode.py");
    fs::write(
        &path,
        "import asyncio  # local import \u{2013} avoids top\u{2011}level dep\n",
    )
    .unwrap();
    let patch = wrap_patch(&format!(
        "*** Update File: {}\n@@\n-import asyncio  # local import - avoids top-level dep\n+import asyncio  # HELLO",
        path.display()
    ));
    assert_eq!(
        run(&workspace, &patch),
        Ok(output(&format!("M {}\n", path.display())))
    );
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "import asyncio  # HELLO\n"
    );
}

/// The text before and after of an update, planned without writing.
fn planned(original: &str, chunks: &str) -> (Option<String>, Option<String>) {
    let (dir, workspace) = workspace();
    fs::write(dir.path().join("file.txt"), original).unwrap();
    let mut changes = patch::plan(
        &workspace,
        &wrap_patch(&format!("*** Update File: file.txt\n{chunks}")),
    )
    .unwrap();
    assert_eq!(changes.len(), 1);
    let change = changes.remove(0);
    assert_eq!(
        fs::read_to_string(dir.path().join("file.txt")).unwrap(),
        original,
        "planning writes nothing"
    );
    (change.before, change.after)
}

#[test]
fn test_unified_diff_contents() {
    let both = |before: &str, after: &str| (Some(before.to_string()), Some(after.to_string()));
    // Two chunks.
    assert_eq!(
        planned(
            "foo\nbar\nbaz\nqux\n",
            "@@\n foo\n-bar\n+BAR\n@@\n baz\n-qux\n+QUX"
        ),
        both("foo\nbar\nbaz\nqux\n", "foo\nBAR\nbaz\nQUX\n")
    );
    // The first line replaced.
    assert_eq!(
        planned("foo\nbar\nbaz\n", "@@\n-foo\n+FOO\n bar\n"),
        both("foo\nbar\nbaz\n", "FOO\nbar\nbaz\n")
    );
    // The last line replaced.
    assert_eq!(
        planned("foo\nbar\nbaz\n", "@@\n foo\n bar\n-baz\n+BAZ\n"),
        both("foo\nbar\nbaz\n", "foo\nbar\nBAZ\n")
    );
    // A line inserted at the end.
    assert_eq!(
        planned("foo\nbar\nbaz\n", "@@\n+quux\n*** End of File\n"),
        both("foo\nbar\nbaz\n", "foo\nbar\nbaz\nquux\n")
    );
    // Interleaved changes and an insertion at the end.
    assert_eq!(
        planned(
            "a\nb\nc\nd\ne\nf\n",
            "@@\n a\n-b\n+B\n@@\n d\n-e\n+E\n@@\n f\n+g\n*** End of File"
        ),
        both("a\nb\nc\nd\ne\nf\n", "a\nB\nc\nd\nE\nf\ng\n")
    );
}

#[test]
fn an_update_keeps_each_line_ending_and_ends_inserted_lines_like_the_first() {
    assert_eq!(
        planned(
            "one\r\ntwo\nthree",
            "@@\n one\n+inserted\n two\n-three\n+THREE"
        )
        .1,
        Some("one\r\ninserted\r\ntwo\nTHREE\r\n".to_string())
    );
}

#[test]
fn a_plan_lists_each_change_and_writes_nothing() {
    let (dir, workspace) = workspace();
    capture_project(dir.path());
    let changes = patch::plan(
        &workspace,
        "*** Begin Patch\n*** Add File: new/deep.txt\n+x\n*** Update File: other.txt\n*** Move to: moved/other.txt\n@@\n-untouched\n+touched\n*** Delete File: remove.txt\n*** End Patch",
    )
    .unwrap();
    let root = workspace.root();
    assert_eq!(
        changes,
        vec![
            Change {
                path: root.join("new").join("deep.txt"),
                written: "new/deep.txt".to_string(),
                kind: Kind::Add,
                before: None,
                after: Some("x\n".to_string()),
            },
            Change {
                path: root.join("other.txt"),
                written: "other.txt".to_string(),
                kind: Kind::Update {
                    move_to: Some(patch::Destination {
                        before: None,
                        path: root.join("moved").join("other.txt"),
                        written: "moved/other.txt".to_string(),
                    }),
                },
                before: Some("untouched\n".to_string()),
                after: Some("touched\n".to_string()),
            },
            Change {
                path: root.join("remove.txt"),
                written: "remove.txt".to_string(),
                kind: Kind::Delete,
                before: Some("bye\n".to_string()),
                after: None,
            },
        ]
    );
    assert!(!dir.path().join("new").exists());
    assert!(!dir.path().join("moved").exists());
    assert!(dir.path().join("remove.txt").exists());

    patch::commit(&changes).unwrap();
    assert_eq!(
        patch::summary(&changes),
        "Success. Updated the following files:\nA new/deep.txt\nM moved/other.txt\nD remove.txt\n"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("new/deep.txt")).unwrap(),
        "x\n"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("moved/other.txt")).unwrap(),
        "touched\n"
    );
    assert!(!dir.path().join("other.txt").exists());
    assert!(!dir.path().join("remove.txt").exists());
}

#[test]
fn a_hunk_sees_the_files_as_the_hunks_before_it_leave_them() {
    let (dir, workspace) = workspace();
    fs::write(dir.path().join("a.txt"), "from a\n").unwrap();
    fs::write(dir.path().join("b.txt"), "from b\n").unwrap();
    let patch = wrap_patch(
        "*** Update File: a.txt\n*** Move to: b.txt\n@@\n-from a\n+moved a\n*** Update File: b.txt\n@@\n-moved a\n+moved and changed",
    );
    assert_eq!(run(&workspace, &patch), Ok(output("M b.txt\nM b.txt\n")));
    assert!(!dir.path().join("a.txt").exists());
    assert_eq!(
        fs::read_to_string(dir.path().join("b.txt")).unwrap(),
        "moved and changed\n"
    );
}

#[test]
fn refusals_read_as_codex_reports_them() {
    let (dir, workspace) = workspace();
    capture_project(dir.path());
    let root = display_path(workspace.root());
    let at = |name: &str| format!("{root}{MAIN_SEPARATOR}{name}");
    let refused = |patch: &str| run(&workspace, patch).unwrap_err();

    assert_eq!(
        refused("*** Begin Patch\n*** End Patch"),
        "patch rejected: empty patch"
    );
    assert_eq!(
        refused("bad"),
        "apply_patch verification failed: invalid patch: The first line of the patch must be '*** Begin Patch'"
    );
    assert_eq!(
        refused(&wrap_patch("*** Update File: notes.txt")),
        "apply_patch verification failed: invalid hunk at line 2, Update file hunk for path 'notes.txt' is empty"
    );
    assert_eq!(
        refused(&wrap_patch(
            "*** Delete File: notes.txt\n*** Add File: notes.txt\n+x"
        )),
        format!(
            "apply_patch verification failed: invalid patch: multiple operations target {}",
            at("notes.txt")
        )
    );
    assert_eq!(
        refused(&wrap_patch(
            "*** Update File: notes.txt\n@@ no such line\n-beta\n+b"
        )),
        format!(
            "apply_patch verification failed: Failed to find context 'no such line' in {}",
            at("notes.txt")
        )
    );
    assert_eq!(
        refused(&wrap_patch(
            "*** Update File: notes.txt\n@@\n-one\n-two\n+x"
        )),
        format!(
            "apply_patch verification failed: Failed to find expected lines in {}:\none\ntwo",
            at("notes.txt")
        )
    );
    assert_eq!(
        refused(&wrap_patch("*** Delete File: gone.txt")),
        format!(
            "apply_patch verification failed: Failed to read {}: {}",
            at("gone.txt"),
            io::Error::from_raw_os_error(2)
        )
    );
    assert_eq!(
        refused(&wrap_patch("*** Delete File: pic.png")),
        format!(
            "apply_patch verification failed: Failed to read {}: invalid utf-8 sequence of 1 bytes from index 0",
            at("pic.png")
        )
    );
    let outside = refused(&wrap_patch("*** Add File: ../escape.txt\n+x"));
    assert_eq!(
        outside,
        format!("apply_patch verification failed: ../escape.txt is outside the workspace {root}")
    );
    assert!(!dir.path().parent().unwrap().join("escape.txt").exists());
    assert_eq!(
        fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
        "alpha\nbeta\ngamma\ndelta\nalpha again\n",
        "a refused patch writes nothing"
    );
}

#[test]
fn a_patch_wrapped_in_a_heredoc_applies() {
    let (dir, workspace) = workspace();
    let patch = "<<'EOF'\n*** Begin Patch\n*** Add File: hello.txt\n+hello\n*** End Patch\nEOF\n";
    assert_eq!(run(&workspace, patch), Ok(output("A hello.txt\n")));
    assert_eq!(
        fs::read_to_string(dir.path().join("hello.txt")).unwrap(),
        "hello\n"
    );
}

#[test]
fn a_failed_commit_reads_as_codex_reports_it() {
    let (dir, workspace) = workspace();
    fs::write(dir.path().join("file.txt"), "old\n").unwrap();
    let changes = patch::plan(
        &workspace,
        &wrap_patch("*** Update File: file.txt\n@@\n-old\n+new"),
    )
    .unwrap();
    // The file becomes a directory between planning and committing.
    fs::remove_file(dir.path().join("file.txt")).unwrap();
    fs::create_dir(dir.path().join("file.txt")).unwrap();
    let error = patch::commit(&changes).unwrap_err();
    let path = display_path(&workspace.root().join("file.txt"));
    assert_eq!(error.to_string(), format!("Failed to write file {path}"));
    assert!(std::error::Error::source(&error).is_some());
    assert_eq!(
        patch::not_applied(&error, Duration::ZERO),
        format!("Exit code: 1\nWall time: 0 seconds\nOutput:\nFailed to write file {path}\n")
    );
}

#[test]
fn wall_time_is_rounded_to_a_tenth_of_a_second() {
    let wall = |millis| {
        patch::exec_output(0, Duration::from_millis(millis), "")
            .lines()
            .nth(1)
            .unwrap()
            .to_string()
    };
    assert_eq!(wall(0), "Wall time: 0 seconds");
    assert_eq!(wall(40), "Wall time: 0 seconds");
    assert_eq!(wall(1250), "Wall time: 1.3 seconds");
    assert_eq!(wall(2000), "Wall time: 2 seconds");
}

#[test]
fn the_tool_is_offered_as_codex_offers_it() {
    assert_eq!(patch::NAME, "apply_patch");
    assert_eq!(
        patch::FREEFORM_DESCRIPTION,
        "The `apply_patch` tool can be used to edit files. This is a FREEFORM tool, so do not wrap the patch in JSON."
    );
    assert!(patch::GRAMMAR.starts_with("start: begin_patch hunk+ end_patch\n"));
    assert!(patch::GRAMMAR.ends_with("%import common.LF\n"));
    assert_eq!(patch::DECLINED, "patch rejected by user");
}

#[test]
fn stale_second_target_rolls_back_the_first() {
    let (dir, ws) = workspace();
    let second = dir.path().join("b");
    fs::write(&second, "old\n").unwrap();
    let changes = patch::plan(
        &ws,
        &wrap_patch("*** Add File: a\n+one\n*** Update File: b\n@@\n-old\n+two"),
    )
    .unwrap();
    fs::write(&second, "concurrent\n").unwrap();
    assert!(patch::commit(&changes).is_err());
    assert!(!dir.path().join("a").exists());
    assert_eq!(fs::read_to_string(second).unwrap(), "concurrent\n");
}
