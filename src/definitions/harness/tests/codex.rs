//! Codex's tools answer as the Codex CLI did when captured
//! (`fixtures/codex_results.json`), and its context reads as Codex's.

mod support;

use std::{fs, path::Path, sync::Arc};

use regex::Regex;
use runtime::workspace::{Workspace, plain};
use runtime::{
    contracts::model::Part,
    engine::{ToolContext, ToolOutcome},
};
use serde_json::{Map, Value, json};
use support::context;
use syzygy_harness::codex::{self, Environment, Exec, PermissionMode, Setup};
use syzygy_local_tools::{
    Approval,
    process::{Interpreter, LocalShell},
};
use tempfile::tempdir;

fn setup(root: &Path, shell: Interpreter) -> Setup {
    Setup {
        workspace: Workspace::new(root).unwrap(),
        shell,
        processes: Arc::new(LocalShell::default()),
        permissions: runtime::engine::configuration::PermissionMode::Ask,
        approve: Arc::new(|_: Approval<'_>| Ok(true)),
        custom_tools: true,
    }
}

fn arguments(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap()
}

/// The captured calls, with `{root}` for the capture's workspace.
fn captured() -> Vec<Value> {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/codex_results.json")).unwrap();
    fixture["calls"].as_array().unwrap().clone()
}

/// Text with the parts that differ between runs blanked: the chunk id, the
/// wall time and the session id.
fn steady(text: &str) -> String {
    let chunk = Regex::new(r"Chunk ID: [0-9a-f]{6}").unwrap();
    let wall = Regex::new(r"Wall time: \d+\.\d{4} seconds").unwrap();
    let session = Regex::new(r"(session ID|process id) \d+").unwrap();
    let text = chunk.replace_all(text, "Chunk ID: <chunk>");
    let text = wall.replace_all(&text, "Wall time: <wall> seconds");
    session.replace_all(&text, "$1 <session>").into_owned()
}

fn output(call: &Value) -> String {
    call["result"]["output"].as_str().unwrap().to_owned()
}

#[test]
fn the_permissions_message_reads_as_codex_writes_it() {
    assert_eq!(
        codex::permissions(PermissionMode::Autonomous),
        "<permissions instructions>\nFilesystem sandboxing defines which files can be read or written. `sandbox_mode` is `danger-full-access`: No filesystem sandboxing - all commands are permitted. Network access is enabled.\nApproval policy is currently never.\r\n</permissions instructions>"
    );
    assert!(
        codex::permissions(PermissionMode::Ask)
            .contains("`approval_policy` is `unless-trusted`: The harness will require user approval before running commands")
    );
}

/// Codex calls either PowerShell `powershell`, and ran `pwsh` when captured.
#[test]
fn the_environment_context_reads_as_codex_sent_it() {
    let text = codex::environment_context(
        &Environment {
            cwd: Path::new(r"C:\work"),
            shell: "pwsh",
            date: "2026-12-17",
            timezone: "America/Los_Angeles",
        },
        PermissionMode::Autonomous,
        true,
    );
    assert_eq!(
        text,
        "<environment_context>\n  <cwd>C:\\work</cwd>\n  <shell>powershell</shell>\n  <current_date>2026-12-17</current_date>\n  <timezone>America/Los_Angeles</timezone>\n  <filesystem><workspace_roots><root>C:\\work</root></workspace_roots><permission_profile type=\"disabled\"><file_system type=\"unrestricted\" /></permission_profile></filesystem>\n</environment_context>"
    );
}

#[test]
fn long_output_is_cut_from_its_middle_as_codex_cuts_it() {
    let text = "a".repeat(30) + &"b".repeat(30);
    assert_eq!(
        codex::truncate(&text, 10),
        format!(
            "Warning: truncated output (original token count: 15)\nTotal output lines: 1\n\n{}…5 tokens truncated…{}",
            "a".repeat(20),
            "b".repeat(20)
        )
    );
    assert_eq!(codex::truncate("short", 10), "short");
}

#[test]
fn the_tools_are_codexs() {
    let dir = tempdir().unwrap();
    let tools = codex::tools(setup(dir.path(), Interpreter::user())).unwrap();
    let advertised = tools.advertised();
    let names: Vec<_> = advertised[0]
        .tools
        .iter()
        .map(|tool| serde_json::to_value(tool).unwrap()["name"].clone())
        .collect();
    assert!(advertised[0].top_level());
    assert_eq!(
        names,
        [
            json!("exec_command"),
            json!("write_stdin"),
            json!("apply_patch"),
            json!("view_image")
        ]
    );
}

#[test]
fn an_image_comes_back_as_an_image() {
    let dir = tempdir().unwrap();
    let calls = captured();
    let url = calls[8]["result"]["output"][0]["image_url"]
        .as_str()
        .unwrap();
    let data = url.strip_prefix("data:image/png;base64,").unwrap();
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .unwrap();
    fs::write(dir.path().join("pic.png"), bytes).unwrap();
    let workspace = Workspace::new(dir.path()).unwrap();

    let seen = codex::view_image(&workspace, &arguments(calls[8]["arguments"].clone()));
    assert_eq!(
        seen.parts,
        [Part::Image {
            media_type: "image/png".into(),
            data: data.into(),
        }]
    );

    let missing = codex::view_image(&workspace, &arguments(calls[9]["arguments"].clone()));
    let root = plain(workspace.root()).display().to_string();
    let expected = output(&calls[9]).replace("{root}", &root);
    if cfg!(windows) {
        assert_eq!(missing.text, expected);
    } else {
        assert!(missing.text.starts_with("unable to locate image at `"));
    }
    assert!(!missing.ok);
}

fn run(exec: &Exec, context: &ToolContext, call: &Value, session: Option<&str>) -> ToolOutcome {
    let mut arguments = arguments(call["arguments"].clone());
    if let Some(session) = session {
        arguments.insert("session_id".into(), json!(session.parse::<u64>().unwrap()));
    }
    match call["tool"].as_str().unwrap() {
        "exec_command" => exec.exec_command(context, &arguments).unwrap(),
        _ => exec.write_stdin(context, &arguments).unwrap(),
    }
}

/// The captured commands are PowerShell's, as Codex runs them on Windows.
#[cfg(windows)]
#[test]
fn interactive_commands_use_a_terminal() {
    let dir = tempdir().unwrap();
    let exec = Exec::new(&setup(dir.path(), Interpreter::user()));
    let result = exec
        .exec_command(
            &context(),
            &arguments(json!({"cmd":"Write-Output ([Console]::IsOutputRedirected)","tty":true})),
        )
        .unwrap();
    assert!(result.ok && result.text.contains("False"), "{result:?}");
}

#[cfg(windows)]
#[test]
fn commands_answer_as_codex_answered() {
    let dir = tempdir().unwrap();
    let exec = Exec::new(&setup(dir.path(), Interpreter::user()));
    let context = context();
    let calls = captured();
    for call in &calls[..2] {
        let outcome = run(&exec, &context, call, None);
        assert_eq!(steady(&outcome.text), steady(&output(call)));
        assert!(outcome.ok);
    }
}

/// A command still running at its yield becomes a session; polling it
/// later reads the rest, and once it has ended its id is gone.
#[cfg(windows)]
#[test]
fn a_session_answers_as_codexs_did() {
    let dir = tempdir().unwrap();
    let exec = Exec::new(&setup(dir.path(), Interpreter::user()));
    let context = context();
    let calls = captured();
    let mut start = calls[2].clone();
    // Shorter than the capture's sleep, past Windows' 10 s first yield.
    start["arguments"]["cmd"] =
        json!("Write-Output early; Start-Sleep -Seconds 11; Write-Output late");
    let first = run(&exec, &context, &start, None);
    assert_eq!(steady(&first.text), steady(&output(&calls[2])));
    let session = Regex::new(r"session ID (\d+)")
        .unwrap()
        .captures(&first.text)
        .unwrap()[1]
        .to_owned();

    let second = run(&exec, &context, &calls[3], Some(&session));
    assert_eq!(steady(&second.text), steady(&output(&calls[3])));
    let gone = run(&exec, &context, &calls[4], Some(&session));
    assert_eq!(steady(&gone.text), steady(&output(&calls[4])));
    assert!(!gone.ok);
}

#[test]
fn a_refused_command_does_not_run() {
    let dir = tempdir().unwrap();
    let mut setup = setup(dir.path(), Interpreter::user());
    setup.approve = Arc::new(|_: Approval<'_>| Ok(false));
    let outcome = Exec::new(&setup)
        .exec_command(&context(), &arguments(json!({"cmd": "echo hi > ran.txt"})))
        .unwrap();
    assert_eq!(outcome.text, "exec command rejected by user");
    assert!(!dir.path().join("ran.txt").exists());
}

/// `value` with Windows line endings made `\n`, as the Windows build of the
/// Codex CLI sent some of its texts.
fn unix(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace("\r\n", "\n")),
        Value::Array(items) => Value::Array(items.into_iter().map(unix).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(key, value)| (key, unix(value)))
                .collect(),
        ),
        other => other,
    }
}

#[test]
fn the_tools_go_out_as_codex_sent_them_to_gpt_5_5() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/codex-rust-v0.179.0/gpt-5.5.json")).unwrap();
    let dir = tempdir().unwrap();
    let shell = Interpreter::PowerShell("powershell.exe".into());
    let tools = codex::tools(setup(dir.path(), shell)).unwrap();
    let ours: Vec<Value> = tools.advertised()[0]
        .tools
        .iter()
        .map(|tool| serde_json::to_value(tool).unwrap())
        .collect();
    let captured = fixture["tools"].as_array().unwrap();
    for name in ["apply_patch", "exec_command", "view_image", "write_stdin"] {
        if name == "exec_command" && !cfg!(windows) {
            // The Windows guidance and yield range are Windows'.
            continue;
        }
        let find = |tools: &[Value]| tools.iter().find(|tool| tool["name"] == name).cloned();
        let theirs = unix(find(captured).unwrap());
        assert_eq!(find(&ours), Some(theirs), "{name}");
    }
}
