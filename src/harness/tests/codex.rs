//! Codex's tools answer as the Codex CLI did when captured
//! (`fixtures/codex_results.json`), and its context reads as Codex's.

use std::{fs, path::Path, sync::Arc};

use regex::Regex;
use runtime::{
    contracts::model::Part,
    engine::{Engine, Host, Kind, Settings, ToolContext, ToolOutcome, ToolSet},
    storage::MemoryLog,
};
use serde_json::{Map, Value, json};
use syzygy_harness::{
    Approval, Workspace,
    codex::{self, Environment, Exec, PermissionMode, Setup},
    process::{LocalShell, Shell},
    workspace::plain,
};
use tempfile::tempdir;

struct Quiet;

impl Host for Quiet {}

fn context() -> ToolContext {
    let engine = Engine::new(
        Arc::new(MemoryLog::default()),
        "tests",
        Arc::new(Quiet),
        Settings::default(),
    )
    .unwrap();
    engine
        .create_chat("chat", Default::default(), Map::new())
        .unwrap();
    ToolContext {
        engine,
        workspace: "tests".into(),
        chat: "chat".into(),
        conversation: "chat".into(),
        kind: Kind::Chat,
        agent: None,
        workflow: None,
        actor: None,
        invocation: "request".into(),
        request_message: "message".into(),
        call_id: "call".into(),
        tool: "tool".into(),
        idempotency_key: "key".into(),
    }
}

fn setup(root: &Path, shell: Shell) -> Setup {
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
        "<permissions instructions>\nFilesystem sandboxing defines which files can be read or written. `sandbox_mode` is `danger-full-access`: No filesystem sandboxing - all commands are permitted. Network access is enabled.\nApproval policy is currently never.\n</permissions instructions>"
    );
    assert!(
        codex::permissions(PermissionMode::Ask)
            .contains("`approval_policy` is `unless-trusted`: The harness will require user approval before running commands")
    );
}

#[test]
fn the_environment_context_reads_as_codex_sent_it() {
    let text = codex::environment_context(&Environment {
        cwd: Path::new(r"C:\work"),
        shell: "powershell",
        date: "2026-12-17",
        timezone: "America/Los_Angeles",
    });
    assert_eq!(
        text,
        "<environment_context>\n  <cwd>C:\\work</cwd>\n  <shell>powershell</shell>\n  <current_date>2026-12-17</current_date>\n  <timezone>America/Los_Angeles</timezone>\n  <filesystem><workspace_roots><root>C:\\work</root></workspace_roots><permission_profile type=\"disabled\"><file_system type=\"unrestricted\" /></permission_profile></filesystem>\n</environment_context>"
    );
}

#[test]
fn the_instructions_are_gpt_5_5s() {
    assert!(codex::INSTRUCTIONS.starts_with("You are Codex, a coding agent based on GPT-5."));
    assert!(!codex::INSTRUCTIONS.contains('\r'));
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
    let tools = codex::tools(setup(dir.path(), Shell::user())).unwrap();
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
fn commands_answer_as_codex_answered() {
    let dir = tempdir().unwrap();
    let exec = Exec::new(&setup(dir.path(), Shell::user()));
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
    let exec = Exec::new(&setup(dir.path(), Shell::user()));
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
    let mut setup = setup(dir.path(), Shell::user());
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

/// The tools go out as the Codex CLI sent them to gpt-5.5, but for the
/// `login` wording Codex 0.179 changed after the capture.
#[test]
fn the_tools_go_out_as_the_codex_cli_sent_them() {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/codex_tools.json")).unwrap();
    let dir = tempdir().unwrap();
    let shell = Shell::PowerShell("powershell.exe".into());
    let tools = codex::tools(setup(dir.path(), shell)).unwrap();
    let ours: Vec<Value> = tools.advertised()[0]
        .tools
        .iter()
        .map(|tool| serde_json::to_value(tool).unwrap())
        .collect();
    for captured in fixture["tools"].as_array().unwrap() {
        let mut captured = unix(captured.clone());
        let name = captured["name"].clone();
        let ours = ours
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("{name} is not offered"));
        if name == "exec_command" {
            captured["parameters"]["properties"]["login"]["description"] =
                ours["parameters"]["properties"]["login"]["description"].clone();
            if !cfg!(windows) {
                // The Windows guidance and yield range are Windows'.
                continue;
            }
        }
        assert_eq!(ours, &captured, "{name}");
    }
}

#[test]
fn code_mode_executes_checked_tools_and_resumes_only_in_its_own_conversation() {
    use runtime::engine::configuration::{Facts, Registries};
    use syzygy_harness::profiles::Local;
    let tmp = tempdir().unwrap();
    let facts = Facts {
        workspace: tmp.path().into(),
        platform: "test".into(),
        shell: "sh".into(),
        date: "2026-01-01".parse().unwrap(),
        timezone: "UTC".into(),
        git: false,
        permissions: PermissionMode::ReadOnly,
    };
    let mut r = Registries::default();
    Local {
        tasks: tmp.path().join("tasks"),
        shell: Arc::new(LocalShell::default()),
        approve: Arc::new(|_: Approval<'_>| Ok(false)),
    }
    .register(&mut r, &facts)
    .unwrap();
    let profile = r.harnesses.get("codex").unwrap();
    let mut tools = ToolSet::top_level();
    tools.add(runtime::engine::ToolSpec{name:"answer".into(),description:"Echo n".into(),parameters:json!({"type":"object","properties":{"n":{"type":"integer"}},"required":["n"]}),operation:runtime::engine::Operation::Read,strict:false},|_:&ToolContext,a:&Map<String,Value>|Ok(ToolOutcome::ok(a["n"].to_string()))).unwrap();
    let declarations = tools
        .registered()
        .map(|t| t.declaration)
        .collect::<Vec<_>>();
    let exposed = profile
        .package(&"code-mode".into(), &declarations, Arc::new(tools))
        .unwrap();
    assert_eq!(
        exposed
            .iter()
            .map(|t| t.declaration.name())
            .collect::<Vec<_>>(),
        ["exec", "wait"]
    );
    let ctx = context();
    let exec = |source: &str| {
        exposed[0]
            .handler
            .call(&ctx, json!({"input":source}).as_object().unwrap())
            .unwrap()
    };
    let first = exec(
        "text((await tools.answer({n:6*7})).output);await yield_control();text(typeof process);",
    );
    assert!(first.ok && first.text.starts_with("42\n"), "{first:?}");
    let id = first.text.split_whitespace().last().unwrap();
    let args = json!({"cell_id":id});
    let wait = |ctx: &ToolContext| exposed[1].handler.call(ctx, args.as_object().unwrap());
    let mut other = ctx.clone();
    other.conversation.push('x');
    assert!(wait(&other).is_err());
    assert_eq!(wait(&ctx).unwrap().text, "undefined\n");
    assert!(wait(&ctx).is_err());
    assert!(!exec("await tools.answer({n:'invalid'})").ok);
    assert!(!exec("await tools.unknown()").ok);
    let more = exec("// @exec: {\"max_output_tokens\":12}\ntext('abcdef'.repeat(2000))");
    assert!(more.ok && more.text.len() < 256);
    let pause = exec("await yield_control();text('should never run')");
    let cancel = json!({"cell_id":pause.text.split_whitespace().last().unwrap(),"terminate":true});
    let stopped = exposed[1]
        .handler
        .call(&ctx, cancel.as_object().unwrap())
        .unwrap();
    assert_eq!(stopped.text, "Cell terminated");
}
