//! Replays the calls captured from Claude Code (`fixtures/claude_code_results.json`,
//! made by `capture_results.py`) through the file and search tools, and
//! checks each gets the result Claude Code sent back, word for word.

use std::{
    fs,
    path::Path,
    time::{Duration, SystemTime},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use syzygy_harness::{
    Approval, Workspace,
    files::{self, Read},
    search::{self, GrepOptions},
};

const FIXTURE: &str = include_str!("fixtures/claude_code_results.json");

/// The 1x1 PNG the capture's project holds.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

/// The project the capture ran in, as `project_files` writes it.
fn project(root: &Path) {
    fs::write(
        root.join("notes.txt"),
        "alpha\nbeta\ngamma\ndelta\nalpha again\n",
    )
    .unwrap();
    fs::write(root.join("other.txt"), "untouched\n").unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/app.py"), "def main():\n    return 'alpha'\n").unwrap();
    fs::write(root.join("pic.png"), STANDARD.decode(PNG).unwrap()).unwrap();
    fs::write(root.join("remove.txt"), "bye\n").unwrap();
}

fn stamp(path: &Path, time: SystemTime) {
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(time).unwrap();
}

/// `value` with `{root}` in its strings replaced by `root`.
fn fill(value: &Value, root: &str) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace("{root}", root)),
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| (k.clone(), fill(v, root)))
            .collect(),
        other => other.clone(),
    }
}

fn text(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap().to_owned()
}

fn number(value: &Value, key: &str) -> Option<usize> {
    value[key].as_u64().map(|n| n as usize)
}

fn outcome(result: Result<String, String>) -> (Value, bool) {
    match result {
        Ok(text) => (Value::String(text), false),
        Err(text) => (Value::String(text), true),
    }
}

#[test]
fn every_captured_call_gets_the_result_claude_code_sent() {
    let dir = tempfile::tempdir().unwrap();
    project(dir.path());
    let ws = Workspace::new(dir.path()).unwrap();
    let native = ws.root().display().to_string();
    let native = native.strip_prefix(r"\\?\").unwrap_or(&native).to_owned();
    let forward = native.replace('\\', "/");
    // Every file starts at one time, and each change moves its file a
    // second later, so modification order is the order of the calls.
    let start = SystemTime::now() - Duration::from_secs(3600);
    for file in [
        "notes.txt",
        "other.txt",
        "src/app.py",
        "pic.png",
        "remove.txt",
    ] {
        stamp(&dir.path().join(file), start);
    }
    let allow = |_: Approval<'_>| Ok(true);
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    let mut replayed = 0;
    for (step, call) in fixture["calls"].as_array().unwrap().iter().enumerate() {
        let tool = call["tool"].as_str().unwrap();
        let arguments = fill(&call["arguments"], &forward);
        let mut changed = None;
        let (content, is_error) = match tool {
            "Bash" => continue,
            "Read" => {
                let read = files::read(
                    &ws,
                    &text(&arguments, "file_path"),
                    number(&arguments, "offset"),
                    number(&arguments, "limit"),
                );
                match read {
                    Ok(Read::Text(text)) => (Value::String(text), false),
                    Ok(Read::Image { media_type, data }) => (
                        json!([{
                            "type": "image",
                            "source": {"type": "base64", "data": STANDARD.encode(data), "media_type": media_type},
                        }]),
                        false,
                    ),
                    Ok(other) => panic!("call {step}: unexpected {other:?}"),
                    Err(text) => (Value::String(text), true),
                }
            }
            "Write" => outcome(
                files::write(
                    &ws,
                    &text(&arguments, "file_path"),
                    &text(&arguments, "content"),
                    &allow,
                )
                .map(|written| {
                    changed = Some(written.path);
                    written.text
                }),
            ),
            "Edit" => outcome(
                files::edit(
                    &ws,
                    &text(&arguments, "file_path"),
                    &text(&arguments, "old_string"),
                    &text(&arguments, "new_string"),
                    arguments["replace_all"].as_bool().unwrap_or(false),
                    &allow,
                )
                .map(|edited| {
                    changed = Some(edited.path);
                    edited.text
                }),
            ),
            "Glob" => outcome(search::glob(
                &ws,
                &text(&arguments, "pattern"),
                arguments["path"].as_str(),
            )),
            "Grep" => {
                let options: GrepOptions = serde_json::from_value(arguments.clone()).unwrap();
                outcome(search::grep(&ws, &options))
            }
            other => panic!("call {step}: no tool {other}"),
        };
        if let Some(path) = changed {
            stamp(&path, start + Duration::from_secs(step as u64 + 1));
        }
        let content = match content {
            Value::String(text) => {
                Value::String(text.replace(&native, "{root}").replace(&forward, "{root}"))
            }
            other => other,
        };
        let expected = &call["result"];
        let mut wanted = expected["content"].clone();
        if !cfg!(windows) {
            // The capture ran on Windows, where paths are shown with `\`.
            if let Value::String(text) = &wanted {
                wanted = Value::String(text.replace('\\', "/"));
            }
        }
        assert_eq!(
            (&content, is_error),
            (&wanted, expected["is_error"].as_bool().unwrap()),
            "call {} ({tool} {arguments})",
            step + 1
        );
        replayed += 1;
    }
    assert_eq!(replayed, 21);
}
