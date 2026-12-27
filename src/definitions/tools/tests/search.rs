//! The search tools beyond what the capture of Claude Code shows: ordering,
//! limits and pagination, filters, context, ignore rules and errors.

use std::{
    fs,
    path::{MAIN_SEPARATOR_STR as SEP, Path},
    time::{Duration, SystemTime},
};

use runtime::workspace::Workspace;
use syzygy_local_tools::search::{self, GLOB_LIMIT, GrepOptions, OutputMode};
use tempfile::TempDir;

fn workspace() -> (TempDir, Workspace) {
    let dir = tempfile::tempdir().unwrap();
    let ws = Workspace::new(dir.path()).unwrap();
    (dir, ws)
}

/// Writes `text` to `name` under `root`, last modified `age` seconds after
/// a fixed time, so a later age is a newer file.
fn file(root: &Path, name: &str, text: &str, age: u64) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, text).unwrap();
    let time = SystemTime::now() - Duration::from_secs(10_000) + Duration::from_secs(age);
    let handle = fs::File::options().write(true).open(&path).unwrap();
    handle.set_modified(time).unwrap();
}

fn native(path: &str) -> String {
    path.replace('/', SEP)
}

fn root_of(ws: &Workspace) -> String {
    let root = ws.root().display().to_string();
    root.strip_prefix(r"\\?\").unwrap_or(&root).to_owned()
}

fn grep(ws: &Workspace, pattern: &str, configure: impl FnOnce(&mut GrepOptions)) -> String {
    let mut options = GrepOptions {
        pattern: pattern.to_owned(),
        ..GrepOptions::default()
    };
    configure(&mut options);
    search::grep(ws, &options).unwrap()
}

#[test]
fn glob_lists_oldest_first_and_matches_names_at_any_depth() {
    let (dir, ws) = workspace();
    let root = dir.path();
    file(root, "a.rs", "", 4);
    file(root, "src/b.rs", "", 2);
    file(root, "src/deep/c.rs", "", 3);
    file(root, ".hidden/d.rs", "", 1);
    file(root, "x.txt", "", 5);
    // Glob follows no ignore files, in a repository or not.
    fs::create_dir(root.join(".git")).unwrap();
    file(root, ".gitignore", "ignored.rs\n", 6);
    file(root, "ignored.rs", "", 7);
    let expected = [
        ".hidden/d.rs",
        "src/b.rs",
        "src/deep/c.rs",
        "a.rs",
        "ignored.rs",
    ]
    .map(native);
    assert_eq!(
        search::glob(&ws, "*.rs", None).unwrap(),
        expected.join("\n")
    );
    assert_eq!(
        search::glob(&ws, "**/*.rs", None).unwrap(),
        expected.join("\n")
    );
    assert_eq!(
        search::glob(&ws, "*.rs", Some("src")).unwrap(),
        native("src/b.rs\nsrc/deep/c.rs")
    );
    assert_eq!(
        search::glob(&ws, "src/*.rs", None).unwrap(),
        native("src/b.rs")
    );
    // An absolute pattern searches from its own directory.
    let absolute = format!("{}/src/deep/*.rs", root_of(&ws).replace('\\', "/"));
    assert_eq!(
        search::glob(&ws, &absolute, None).unwrap(),
        native("src/deep/c.rs")
    );
    assert_eq!(search::glob(&ws, "*.none", None).unwrap(), "No files found");
}

#[test]
fn glob_notes_when_it_lists_only_the_first_files() {
    let (dir, ws) = workspace();
    for n in 0..GLOB_LIMIT + 5 {
        file(dir.path(), &format!("f{n:03}.txt"), "", n as u64);
    }
    let listed = search::glob(&ws, "*.txt", None).unwrap();
    let lines: Vec<&str> = listed.lines().collect();
    assert_eq!(lines.len(), GLOB_LIMIT + 1);
    assert_eq!(lines[0], "f000.txt");
    assert_eq!(lines[GLOB_LIMIT - 1], format!("f{:03}.txt", GLOB_LIMIT - 1));
    assert_eq!(
        lines[GLOB_LIMIT],
        "(Results are truncated. Consider using a more specific path or pattern.)"
    );
}

#[test]
fn glob_refuses_a_path_that_is_not_a_directory() {
    let (dir, ws) = workspace();
    file(dir.path(), "a.txt", "", 0);
    assert_eq!(
        search::glob(&ws, "*", Some("a.txt")),
        Err("<tool_use_error>Path is not a directory: a.txt</tool_use_error>".into())
    );
    assert_eq!(
        search::glob(&ws, "*", Some("nowhere")),
        Err(format!(
            "<tool_use_error>Directory does not exist: nowhere. Note: your current working directory is {}.</tool_use_error>",
            root_of(&ws)
        ))
    );
    let error = search::glob(&ws, "*", Some("..")).unwrap_err();
    assert!(error.contains("outside the workspace"), "{error}");
}

#[test]
fn grep_lists_files_newest_first_a_page_at_a_time() {
    let (dir, ws) = workspace();
    file(dir.path(), "a.txt", "x\n", 1);
    file(dir.path(), "b.txt", "x\n", 3);
    file(dir.path(), "c.txt", "x\n", 2);
    file(dir.path(), "d.txt", "y\n", 4);
    assert_eq!(grep(&ws, "x", |_| {}), "Found 3 files\nb.txt\nc.txt\na.txt");
    assert_eq!(
        grep(&ws, "x", |o| o.head_limit = Some(2)),
        "Found 2 files limit: 2\nb.txt\nc.txt"
    );
    assert_eq!(
        grep(&ws, "x", |o| {
            o.head_limit = Some(1);
            o.offset = Some(1);
        }),
        "Found 1 file limit: 1, offset: 1\nc.txt"
    );
    assert_eq!(
        grep(&ws, "x", |o| o.offset = Some(2)),
        "Found 1 file offset: 2\na.txt"
    );
    assert_eq!(grep(&ws, "x", |o| o.offset = Some(9)), "No files found");
    assert_eq!(
        grep(&ws, "x", |o| o.head_limit = Some(0)),
        "Found 3 files\nb.txt\nc.txt\na.txt"
    );
}

#[test]
fn grep_shows_context_with_breaks_between_groups_and_files() {
    let (dir, ws) = workspace();
    file(dir.path(), "a.txt", "1\n2\nhit\n4\n5\n6\n7\nhit\n9\n", 0);
    file(dir.path(), "b/c.txt", "hit\nz\n", 0);
    let shown = grep(&ws, "hit", |o| {
        o.output_mode = OutputMode::Content;
        o.context_lines = Some(1);
    });
    let c = native("b/c.txt");
    assert_eq!(
        shown,
        format!(
            "a.txt-2-2\na.txt:3:hit\na.txt-4-4\n--\na.txt-7-7\na.txt:8:hit\na.txt-9-9\n--\n{c}:1:hit\n{c}-2-z"
        )
    );
    // `context` wins over `-C`, and either over `-A` and `-B`.
    let shown = grep(&ws, "hit", |o| {
        o.output_mode = OutputMode::Content;
        o.path = Some("a.txt".into());
        o.context = Some(0);
        o.context_lines = Some(3);
        o.after = Some(1);
    });
    assert_eq!(shown, "3:hit\n8:hit");
    let shown = grep(&ws, "hit", |o| {
        o.output_mode = OutputMode::Content;
        o.path = Some("a.txt".into());
        o.after = Some(1);
        o.line_numbers = Some(false);
    });
    assert_eq!(shown, "hit\n4\n--\nhit\n9");
    // Context is for content mode only.
    assert_eq!(
        grep(&ws, "hit", |o| {
            o.output_mode = OutputMode::Count;
            o.context = Some(2);
        }),
        format!("a.txt:2\n{c}:1\n\nFound 3 total occurrences across 2 files.")
    );
}

#[test]
fn grep_pages_content_and_counts() {
    let (dir, ws) = workspace();
    file(dir.path(), "a.txt", "x\nx\n", 0);
    file(dir.path(), "b.txt", "x\n", 0);
    assert_eq!(
        grep(&ws, "x", |o| {
            o.output_mode = OutputMode::Content;
            o.head_limit = Some(2);
        }),
        "a.txt:1:x\na.txt:2:x\n\n[Showing results with pagination = limit: 2]"
    );
    assert_eq!(
        grep(&ws, "x", |o| {
            o.output_mode = OutputMode::Content;
            o.offset = Some(2);
        }),
        "b.txt:1:x\n\n[Showing results with pagination = offset: 2]"
    );
    assert_eq!(
        grep(&ws, "x", |o| {
            o.output_mode = OutputMode::Count;
            o.head_limit = Some(1);
        }),
        "a.txt:2\n\nFound 2 total occurrences across 1 file. with pagination = limit: 1"
    );
    assert_eq!(
        grep(&ws, "x", |o| {
            o.output_mode = OutputMode::Count;
            o.path = Some("b.txt".into());
        }),
        "1\n\nFound 1 total occurrence across 1 file."
    );
    assert_eq!(
        grep(&ws, "zzz", |o| o.output_mode = OutputMode::Count),
        "No matches found\n\nFound 0 total occurrences across 0 files."
    );
    assert_eq!(
        grep(&ws, "zzz", |o| o.output_mode = OutputMode::Content),
        "No matches found"
    );
}

#[test]
fn grep_takes_case_only_matching_and_multiline() {
    let (dir, ws) = workspace();
    file(dir.path(), "o.txt", "foo bar FOO\nstart\nmiddle\nend\n", 0);
    let content = |o: &mut GrepOptions| {
        o.output_mode = OutputMode::Content;
        o.path = Some("o.txt".into());
    };
    assert_eq!(grep(&ws, "FOO", content), "1:foo bar FOO");
    assert_eq!(
        grep(&ws, "fo+", |o| {
            content(o);
            o.case_insensitive = true;
            o.only_matching = true;
        }),
        "1:foo\n1:FOO"
    );
    assert_eq!(grep(&ws, "start.middle", content), "No matches found");
    assert_eq!(
        grep(&ws, "start.middle", |o| {
            content(o);
            o.multiline = true;
        }),
        "2:start\n3:middle"
    );
    // Where a match can span lines, count counts matches, not lines.
    assert_eq!(
        grep(&ws, "o|start.middle", |o| {
            o.output_mode = OutputMode::Count;
            o.multiline = true;
        }),
        "o.txt:3\n\nFound 3 total occurrences across 1 file."
    );
    assert_eq!(
        grep(&ws, "o", |o| o.output_mode = OutputMode::Count),
        "o.txt:1\n\nFound 1 total occurrence across 1 file."
    );
}

#[test]
fn grep_filters_by_glob_and_type() {
    let (dir, ws) = workspace();
    for name in ["a.rs", "b.toml", "c.md", "d.txt", "e.tsx", "f.ts"] {
        file(dir.path(), name, "needle\n", 0);
    }
    let files = |configure: fn(&mut GrepOptions)| {
        grep(&ws, "needle", |o| {
            o.output_mode = OutputMode::Count;
            configure(o);
        })
        .lines()
        .take_while(|line| !line.is_empty())
        .map(|line| line.split(':').next().unwrap().to_owned())
        .collect::<Vec<_>>()
    };
    assert_eq!(
        files(|o| o.glob = Some("*.{rs,toml}".into())),
        ["a.rs", "b.toml"]
    );
    assert_eq!(
        files(|o| o.glob = Some("*.{ts,tsx},*.md".into())),
        ["c.md", "e.tsx", "f.ts"]
    );
    assert_eq!(
        files(|o| o.glob = Some("*.rs *.txt".into())),
        ["a.rs", "d.txt"]
    );
    assert_eq!(files(|o| o.glob = Some("!*.t*".into())), ["a.rs", "c.md"]);
    assert_eq!(files(|o| o.file_type = Some("rust".into())), ["a.rs"]);
    let error = search::grep(
        &ws,
        &GrepOptions {
            pattern: "needle".into(),
            file_type: Some("nosuchtype".into()),
            ..GrepOptions::default()
        },
    )
    .unwrap_err();
    assert!(error.contains("nosuchtype"), "{error}");
}

#[test]
fn grep_searches_hidden_files_but_not_ignored_ones_or_version_control() {
    let (dir, ws) = workspace();
    let root = dir.path();
    fs::create_dir(root.join(".git")).unwrap();
    file(root, ".git/config", "needle\n", 0);
    file(root, ".gitignore", "ignored.txt\n", 0);
    file(root, "ignored.txt", "needle\n", 0);
    file(root, ".hidden.txt", "needle\n", 1);
    file(root, "seen.txt", "needle\n", 2);
    file(root, "binary.dat", "needle\0\n", 3);
    assert_eq!(
        grep(&ws, "needle", |_| {}),
        "Found 2 files\nseen.txt\n.hidden.txt"
    );
}

#[test]
fn grep_omits_long_lines() {
    let (dir, ws) = workspace();
    let long = format!("{}needle needle", "x".repeat(600));
    file(
        dir.path(),
        "long.txt",
        &format!("short\n{long}\nneedle\n"),
        0,
    );
    let content = |o: &mut GrepOptions| {
        o.output_mode = OutputMode::Content;
        o.path = Some("long.txt".into());
    };
    assert_eq!(
        grep(&ws, "needle", content),
        "2:[Omitted long line with 2 matches]\n3:needle"
    );
    assert_eq!(
        grep(&ws, "needle", |o| {
            content(o);
            o.before = Some(1);
        }),
        "1-short\n2:[Omitted long line with 2 matches]\n3:needle"
    );
    assert_eq!(
        grep(&ws, "short", |o| {
            content(o);
            o.after = Some(1);
        }),
        "1:short\n2-[Omitted long context line]"
    );
}

#[test]
fn page_limits_cover_partial_lines_context_breaks_and_exact_fits() {
    let (dir, ws) = workspace();
    for name in ["a", "b"] {
        fs::write(dir.path().join(name), "before\nx x x\nafter\n").unwrap();
    }
    let content = |o: &mut GrepOptions| {
        o.output_mode = OutputMode::Content;
        o.head_limit = Some(2);
        o.only_matching = true;
    };
    assert_eq!(
        grep(&ws, "x", |o| {
            content(o);
            o.offset = Some(2)
        }),
        "a:2:x\nb:2:x\n\n[Showing results with pagination = limit: 2, offset: 2]"
    );
    assert_eq!(
        grep(&ws, "x", |o| {
            content(o);
            o.offset = Some(4)
        }),
        "b:2:x\nb:2:x\n\n[Showing results with pagination = offset: 4]"
    );
    assert_eq!(
        grep(&ws, "x", |o| {
            o.output_mode = OutputMode::Content;
            o.context = Some(1);
            o.offset = Some(3);
            o.head_limit = Some(2);
        }),
        "--\nb-1-before\n\n[Showing results with pagination = limit: 2, offset: 3]"
    );
    assert!(
        grep(&ws, "x", |o| {
            content(o);
            o.offset = Some(usize::MAX)
        })
        .starts_with("No matches found")
    );
}

#[test]
fn grep_reports_bad_input() {
    let (_dir, ws) = workspace();
    let options = |pattern: &str, path: Option<&str>| GrepOptions {
        pattern: pattern.into(),
        path: path.map(str::to_owned),
        ..GrepOptions::default()
    };
    assert_eq!(
        search::grep(&ws, &options("x", Some("missing"))),
        Err(format!(
            "<tool_use_error>Path does not exist: missing. Note: your current working directory is {}.</tool_use_error>",
            root_of(&ws)
        ))
    );
    let error = search::grep(&ws, &options("(", None)).unwrap_err();
    assert!(error.contains("unclosed group"), "{error}");
    let error = search::grep(&ws, &options("x", Some("../.."))).unwrap_err();
    assert!(error.contains("outside the workspace"), "{error}");
}

#[test]
fn grep_options_take_claude_codes_argument_names() {
    let options: GrepOptions = serde_json::from_value(serde_json::json!({
        "pattern": "p", "path": "src", "glob": "*.rs", "output_mode": "content",
        "-B": 1, "-A": 2, "-C": 3, "context": 4, "-n": false, "-i": true, "-o": true,
        "type": "rust", "head_limit": 5, "offset": 6, "multiline": true,
    }))
    .unwrap();
    assert_eq!(options.output_mode, OutputMode::Content);
    assert_eq!(
        (
            options.before,
            options.after,
            options.context_lines,
            options.context
        ),
        (Some(1), Some(2), Some(3), Some(4))
    );
    assert_eq!(options.line_numbers, Some(false));
    assert!(options.case_insensitive && options.only_matching && options.multiline);
    assert_eq!(options.file_type.as_deref(), Some("rust"));
    assert_eq!((options.head_limit, options.offset), (Some(5), Some(6)));
    let defaults: GrepOptions =
        serde_json::from_value(serde_json::json!({"pattern": "p"})).unwrap();
    assert_eq!(defaults.output_mode, OutputMode::FilesWithMatches);
}

#[test]
#[ignore = "deterministic local file and search performance probe"]
fn perf_probe_local_tools() {
    use std::{hint::black_box, time::Instant};
    use syzygy_local_tools::files::{self, Read};

    let (dir, ws) = workspace();
    let record = "needle: a short line with a match and more text to skip.\n";
    let name = "many.txt";
    fs::write(dir.path().join(name), record.repeat(100_000)).unwrap();
    let sample = |label: &str, run: &dyn Fn()| {
        run();
        let mut times = [Duration::ZERO; 9];
        for time in &mut times {
            let start = Instant::now();
            run();
            *time = start.elapsed();
        }
        times.sort();
        println!(
            "{label} 100000 lines median {:?} max {:?}",
            times[4], times[8]
        );
    };
    sample("grep-250", &|| {
        let text = grep(&ws, "needle", |g| {
            g.output_mode = OutputMode::Content;
            g.path = Some(name.to_owned());
        });
        assert!(black_box(text).contains("limit: 250"));
    });
    sample("read-10", &|| {
        let read = files::read(&ws, name, Some(20), Some(10)).unwrap();
        assert!(matches!(black_box(read), Read::Text(s) if s.lines().count() == 10));
    });
}
