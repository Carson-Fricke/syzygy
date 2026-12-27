//! The file tools beyond what the capture of Claude Code shows: limits,
//! offsets, encodings, approval and paths outside the workspace.

use std::{fs, io, sync::Mutex};

use runtime::workspace::Workspace;
use syzygy_local_tools::{
    Approval,
    files::{self, LINE_CHARS, LINE_LIMIT, Read},
};
use tempfile::TempDir;

fn workspace() -> (TempDir, Workspace) {
    let dir = tempfile::tempdir().unwrap();
    let ws = Workspace::new(dir.path()).unwrap();
    (dir, ws)
}

fn path(ws: &Workspace, name: &str) -> String {
    ws.root().join(name).display().to_string()
}

fn allow(_: Approval<'_>) -> io::Result<bool> {
    Ok(true)
}

fn deny(_: Approval<'_>) -> io::Result<bool> {
    Ok(false)
}

fn read_text(ws: &Workspace, name: &str, offset: Option<usize>, limit: Option<usize>) -> String {
    match files::read(ws, &path(ws, name), offset, limit) {
        Ok(Read::Text(text)) => text,
        other => panic!("not text: {other:?}"),
    }
}

#[test]
fn read_numbers_lines_from_the_offset_without_padding() {
    let (dir, ws) = workspace();
    let text: String = (1..=12).map(|n| format!("l{n}\n")).collect();
    fs::write(dir.path().join("a.txt"), text).unwrap();
    assert_eq!(
        read_text(&ws, "a.txt", Some(9), Some(3)),
        "9\tl9\n10\tl10\n11\tl11"
    );
    // An offset of 0 is the first line, as 1 is.
    assert_eq!(read_text(&ws, "a.txt", Some(0), Some(1)), "1\tl1");
    // A relative path is read from the root.
    assert_eq!(
        files::read(&ws, "a.txt", None, Some(1)),
        Ok(Read::Text("1\tl1".into()))
    );
}

#[test]
fn read_stops_at_the_line_limit_and_cuts_long_lines() {
    let (dir, ws) = workspace();
    let long = "x".repeat(LINE_CHARS + 50);
    let mut text = format!("{long}\n");
    for n in 2..=LINE_LIMIT + 10 {
        text.push_str(&format!("l{n}\n"));
    }
    fs::write(dir.path().join("big.txt"), text).unwrap();
    let read = read_text(&ws, "big.txt", None, None);
    let lines: Vec<&str> = read.lines().collect();
    assert_eq!(lines.len(), LINE_LIMIT);
    assert_eq!(lines[0], format!("1\t{}", "x".repeat(LINE_CHARS)));
    assert_eq!(
        lines[LINE_LIMIT - 1],
        format!("{LINE_LIMIT}\tl{LINE_LIMIT}")
    );
    // A limit of 0 is no limit given.
    assert_eq!(
        read_text(&ws, "big.txt", Some(2), Some(0)).lines().count(),
        LINE_LIMIT
    );
}

#[test]
fn windows_cross_reader_boundaries_and_an_observation_covers_the_entire_file() {
    let (dir, ws) = workspace();
    let body = format!(
        "{}\r\n{}\nz\n",
        "x".repeat(7999),
        "\u{1fa90}".repeat(LINE_CHARS + 1)
    );
    fs::write(dir.path().join("wide"), body.as_bytes()).unwrap();
    let mut digest = String::new();
    let window = files::read_snapshot(&ws, "wide", Some(2), Some(1), |bytes| {
        assert_eq!(bytes, body.as_bytes());
        digest = runtime::storage::file_hash(bytes);
    })
    .unwrap();
    assert_eq!(
        window,
        Read::Text(format!("2\t{}", "\u{1fa90}".repeat(LINE_CHARS)))
    );
    assert_eq!(read_text(&ws, "wide", Some(3), None), "3\tz\n4\t");
    let path = ws.resolve("wide").unwrap();
    let previous = files::Previous::Read {
        path: &path,
        digest: Some(&digest),
    };
    fs::write(&path, body.replace('z', "y")).unwrap();
    let never = |_: Approval<'_>| -> io::Result<bool> { panic!("stale edit reached approval") };
    assert!(
        files::edit_checked(&ws, "wide", "y", "q", false, &never, previous)
            .unwrap_err()
            .contains("Read the current")
    );
    assert!(
        files::write_checked(&ws, "wide", "q", &never, previous)
            .unwrap_err()
            .contains("Read the current")
    );
}

#[test]
fn read_reminds_of_an_empty_file_or_an_offset_past_the_end() {
    let (dir, ws) = workspace();
    fs::write(dir.path().join("empty.txt"), "").unwrap();
    fs::write(dir.path().join("three.txt"), "a\nb\nc").unwrap();
    fs::write(dir.path().join("ended.txt"), "a\nb\n").unwrap();
    let empty =
        "<system-reminder>Warning: the file exists but the contents are empty.</system-reminder>";
    assert_eq!(read_text(&ws, "empty.txt", None, None), empty);
    assert_eq!(read_text(&ws, "empty.txt", Some(5), None), empty);
    assert_eq!(
        read_text(&ws, "three.txt", Some(10), None),
        "<system-reminder>Warning: the file exists but is shorter than the provided offset (10). The file has 3 lines.</system-reminder>"
    );
    // The empty line after the last break holds no text either.
    assert_eq!(
        read_text(&ws, "ended.txt", Some(3), None),
        "<system-reminder>Warning: the file exists but is shorter than the provided offset (3). The file has 3 lines.</system-reminder>"
    );
}

#[test]
fn read_drops_carriage_returns_and_decodes_utf16_and_boms() {
    let (dir, ws) = workspace();
    fs::write(dir.path().join("crlf.txt"), "one\r\ntwo\r\n").unwrap();
    assert_eq!(
        read_text(&ws, "crlf.txt", None, None),
        "1\tone\n2\ttwo\n3\t"
    );
    let mut utf16 = vec![0xFF, 0xFE];
    utf16.extend("hé\nyo".encode_utf16().flat_map(u16::to_le_bytes));
    fs::write(dir.path().join("wide.txt"), utf16).unwrap();
    assert_eq!(read_text(&ws, "wide.txt", None, None), "1\thé\n2\tyo");
    fs::write(dir.path().join("bom.txt"), b"\xEF\xBB\xBFhi").unwrap();
    assert_eq!(read_text(&ws, "bom.txt", None, None), "1\thi");
}

#[test]
fn read_refuses_binary_files_and_returns_images_and_pdfs_whole() {
    let (dir, ws) = workspace();
    fs::write(dir.path().join("blob.bin"), b"ab\0cd").unwrap();
    assert_eq!(
        files::read(&ws, &path(&ws, "blob.bin"), None, None),
        Err(
            "This tool cannot read binary files. The file appears to be a binary .bin file.".into()
        )
    );
    fs::write(dir.path().join("doc.pdf"), b"%PDF-1.7\n\0").unwrap();
    assert_eq!(
        files::read(&ws, &path(&ws, "doc.pdf"), None, None),
        Ok(Read::Document {
            media_type: "application/pdf",
            data: b"%PDF-1.7\n\0".to_vec()
        })
    );
    // An image's type is read from its bytes when they say.
    fs::write(dir.path().join("photo.png"), b"\xFF\xD8\xFF\xE0rest").unwrap();
    assert!(matches!(
        files::read(&ws, &path(&ws, "photo.png"), None, None),
        Ok(Read::Image {
            media_type: "image/jpeg",
            ..
        })
    ));
}

#[test]
fn paths_outside_the_workspace_are_refused() {
    let (_dir, ws) = workspace();
    let outside = tempfile::tempdir().unwrap();
    let file = outside.path().join("secret.txt");
    fs::write(&file, "secret").unwrap();
    let file = file.display().to_string();
    let error = files::read(&ws, &file, None, None).unwrap_err();
    assert!(error.contains("outside the workspace"), "{error}");
    let error = files::read(&ws, "../escape.txt", None, None).unwrap_err();
    assert!(error.contains("outside the workspace"), "{error}");
    let error = files::write(&ws, &file, "x", &allow).unwrap_err();
    assert!(error.contains("outside the workspace"), "{error}");
    let error = files::edit(&ws, &file, "secret", "x", false, &allow).unwrap_err();
    assert!(error.contains("outside the workspace"), "{error}");
    assert_eq!(
        fs::read_to_string(outside.path().join("secret.txt")).unwrap(),
        "secret"
    );
}

#[test]
fn write_creates_directories_and_shows_the_host_the_change() {
    let (dir, ws) = workspace();
    let seen = Mutex::new(Vec::new());
    let record = |approval: Approval<'_>| {
        let Approval::Edit {
            path,
            before,
            after,
        } = approval
        else {
            panic!("not an edit");
        };
        seen.lock().unwrap().push((
            path.to_path_buf(),
            before.map(str::to_owned),
            after.map(str::to_owned),
        ));
        Ok(true)
    };
    let name = path(&ws, "deep/er/new.txt");
    let written = files::write(&ws, &name, "one\n", &record).unwrap();
    assert_eq!(
        written.text,
        format!(
            "File created successfully at: {name} (file state is current in your context — no need to Read it back)"
        )
    );
    assert_eq!(written.before, None);
    assert_eq!(written.after, "one\n");
    assert_eq!(
        fs::read_to_string(dir.path().join("deep/er/new.txt")).unwrap(),
        "one\n"
    );
    let rewritten = files::write(&ws, &name, "two\n", &record).unwrap();
    assert_eq!(rewritten.before.as_deref(), Some("one\n"));
    let seen = seen.into_inner().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0], (written.path.clone(), None, Some("one\n".into())));
    assert_eq!(
        seen[1],
        (written.path, Some("one\n".into()), Some("two\n".into()))
    );
}

#[test]
fn a_declined_change_is_not_written() {
    let (dir, ws) = workspace();
    fs::write(dir.path().join("keep.txt"), "kept\n").unwrap();
    let name = path(&ws, "keep.txt");
    let error = files::write(&ws, &name, "lost\n", &deny).unwrap_err();
    assert!(error.contains("declined"), "{error}");
    let error = files::edit(&ws, &name, "kept", "lost", false, &deny).unwrap_err();
    assert!(error.contains("declined"), "{error}");
    let failing = |_: Approval<'_>| Err(io::Error::other("host gone"));
    let error = files::edit(&ws, &name, "kept", "lost", false, &failing).unwrap_err();
    assert!(error.contains("host gone"), "{error}");
    assert_eq!(
        fs::read_to_string(dir.path().join("keep.txt")).unwrap(),
        "kept\n"
    );
    assert!(files::write(&ws, &path(&ws, "never.txt"), "x", &deny).is_err());
    assert!(!dir.path().join("never.txt").exists());
}

#[test]
fn edit_refuses_what_claude_code_refuses() {
    let (dir, ws) = workspace();
    fs::write(dir.path().join("a.txt"), "x\n").unwrap();
    let name = path(&ws, "a.txt");
    assert_eq!(
        files::edit(&ws, &name, "x", "x", false, &allow),
        Err("<tool_use_error>No changes to make: old_string and new_string are exactly the same.</tool_use_error>".into())
    );
    assert_eq!(
        files::edit(&ws, &name, "", "y", false, &allow),
        Err(
            "<tool_use_error>Cannot create new file - file already exists.</tool_use_error>".into()
        )
    );
    let root = ws.root().display().to_string();
    let root = root.strip_prefix(r"\\?\").unwrap_or(&root);
    assert_eq!(
        files::edit(&ws, &path(&ws, "gone.txt"), "x", "y", false, &allow),
        Err(format!(
            "<tool_use_error>File does not exist. Note: your current working directory is {root}.</tool_use_error>"
        ))
    );
    fs::create_dir(dir.path().join("sub")).unwrap();
    let error = files::edit(&ws, &path(&ws, "sub"), "x", "y", false, &allow).unwrap_err();
    assert!(
        error.starts_with("EISDIR: illegal operation on a directory, read '"),
        "{error}"
    );
    fs::write(dir.path().join("bad.txt"), b"\xFF\xFFx").unwrap();
    assert!(files::edit(&ws, &path(&ws, "bad.txt"), "x", "y", false, &allow).is_err());
    assert_eq!(fs::read(dir.path().join("bad.txt")).unwrap(), b"\xFF\xFFx");
}

#[test]
fn edit_with_an_empty_old_string_creates_or_fills_a_file() {
    let (dir, ws) = workspace();
    let name = path(&ws, "made/here.txt");
    let edited = files::edit(&ws, &name, "", "fresh\n", false, &allow).unwrap();
    assert_eq!(
        edited.text,
        format!("The file {name} has been updated successfully.")
    );
    assert_eq!(edited.before, None);
    assert_eq!(
        fs::read_to_string(dir.path().join("made/here.txt")).unwrap(),
        "fresh\n"
    );
    fs::write(dir.path().join("blank.txt"), "  \n").unwrap();
    files::edit(&ws, &path(&ws, "blank.txt"), "", "full\n", false, &allow).unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("blank.txt")).unwrap(),
        "full\n"
    );
}

#[test]
fn edit_keeps_crlf_line_breaks_and_the_encoding() {
    let (dir, ws) = workspace();
    fs::write(dir.path().join("crlf.txt"), "one\r\ntwo\r\nthree\r\n").unwrap();
    let edited = files::edit(
        &ws,
        &path(&ws, "crlf.txt"),
        "one\ntwo",
        "1\n2",
        false,
        &allow,
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("crlf.txt")).unwrap(),
        "1\r\n2\r\nthree\r\n"
    );
    assert_eq!(edited.before.as_deref(), Some("one\r\ntwo\r\nthree\r\n"));
    assert_eq!(edited.after, "1\r\n2\r\nthree\r\n");
    let mut utf16 = vec![0xFF, 0xFE];
    utf16.extend("old text".encode_utf16().flat_map(u16::to_le_bytes));
    fs::write(dir.path().join("wide.txt"), utf16).unwrap();
    files::edit(&ws, &path(&ws, "wide.txt"), "old", "new", false, &allow).unwrap();
    let mut expected = vec![0xFF, 0xFE];
    expected.extend("new text".encode_utf16().flat_map(u16::to_le_bytes));
    assert_eq!(fs::read(dir.path().join("wide.txt")).unwrap(), expected);
}

#[test]
fn removing_text_takes_the_line_break_after_it() {
    let (dir, ws) = workspace();
    let file = dir.path().join("a.txt");
    fs::write(&file, "keep\ndrop\nkeep too\n").unwrap();
    files::edit(&ws, &path(&ws, "a.txt"), "drop", "", false, &allow).unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "keep\nkeep too\n");
    fs::write(&file, "x\ny\nx\n").unwrap();
    let edited = files::edit(&ws, &path(&ws, "a.txt"), "x", "", true, &allow).unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "y\n");
    assert_eq!(
        edited.text,
        format!(
            "The file {} has been updated. All occurrences were successfully replaced.",
            path(&ws, "a.txt")
        )
    );
    // Replacement text is taken literally.
    fs::write(&file, "price\n").unwrap();
    files::edit(&ws, &path(&ws, "a.txt"), "price", "$1 $&", false, &allow).unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "$1 $&\n");
}

#[test]
fn read_of_a_missing_file_names_the_working_directory() {
    let (_dir, ws) = workspace();
    let error = files::read(&ws, &path(&ws, "nope.txt"), None, None).unwrap_err();
    let root = ws.root().display().to_string();
    let root = root.strip_prefix(r"\\?\").unwrap_or(&root);
    assert_eq!(
        error,
        format!("File does not exist. Note: your current working directory is {root}.")
    );
}

/// A write through such a link would make its target.
#[test]
fn a_link_to_a_missing_file_outside_is_refused() {
    let (dir, ws) = workspace();
    let outside = tempfile::tempdir().unwrap();
    let (link, target) = (dir.path().join("notes"), outside.path().join("made"));
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(&target, link);
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&target, link);
    if linked.is_err() {
        // Windows lets only some accounts make links.
        return;
    }
    assert!(ws.resolve("notes").is_err());
    assert!(ws.resolve("notes/below").is_err());
    assert!(files::write(&ws, &path(&ws, "notes"), "hello", &allow).is_err());
    assert!(!target.exists());
    // A plain file that doesn't exist yet can still be named.
    assert!(ws.resolve("new/file.txt").is_ok());
}

#[test]
fn an_approval_cannot_overwrite_a_newer_version() {
    let (_dir, ws) = workspace();
    let name = path(&ws, "file.txt");
    fs::write(&name, "before").unwrap();
    let approve = |_: Approval<'_>| {
        fs::write(&name, "concurrent")?;
        Ok(true)
    };
    let error = files::write(&ws, &name, "after", &approve).unwrap_err();
    assert!(error.contains("changed during approval"));
    assert_eq!(fs::read_to_string(name).unwrap(), "concurrent");
}
