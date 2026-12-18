//! The Claude Code profile offers Claude Code's tools by their names and
//! schemas, runs Bash as Claude Code does, and tells the conversation when
//! a detached command ends.

use std::{
    fs,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use regex::Regex;
use runtime::{
    contracts::MessageDirection,
    engine::{Engine, Host, Kind, Settings, ToolContext, Window},
    storage::MemoryLog,
};
use serde_json::{Map, Value, json};
use syzygy_harness::{
    Approval, Workspace,
    claude_code::{self, Environment, Setup},
    process::LocalShell,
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
        call_id: "toolu_23".into(),
        tool: "Bash".into(),
        idempotency_key: "key".into(),
    }
}

fn setup(root: &Path, tasks: &Path) -> Setup {
    Setup {
        workspace: Workspace::new(root).unwrap(),
        tasks: tasks.to_path_buf(),
        processes: Arc::new(LocalShell::default()),
        permissions: runtime::engine::configuration::PermissionMode::Ask,
        approve: Arc::new(|_: Approval<'_>| Ok(true)),
    }
}

fn arguments(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap()
}

/// `value` with every description text removed.
fn structure(value: &Value) -> Value {
    match value {
        Value::Object(fields) => fields
            .iter()
            .filter(|(key, field)| !(key.as_str() == "description" && field.is_string()))
            .map(|(key, field)| (key.clone(), structure(field)))
            .collect(),
        Value::Array(items) => items.iter().map(structure).collect(),
        other => other.clone(),
    }
}

#[test]
fn the_tools_have_claude_codes_names_and_schemas() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/claude_code_tools.json")).unwrap();
    let dir = tempdir().unwrap();
    let tools = claude_code::tools(setup(dir.path(), dir.path())).unwrap();
    let advertised = tools.advertised();
    assert!(advertised[0].top_level());
    let ours: Vec<Value> = advertised[0]
        .tools
        .iter()
        .map(|tool| serde_json::to_value(tool).unwrap())
        .collect();
    let captured = fixture["tools"].as_array().unwrap();
    assert_eq!(ours.len(), captured.len());
    for captured in captured {
        let name = &captured["name"];
        let ours = ours
            .iter()
            .find(|tool| &tool["name"] == name)
            .unwrap_or_else(|| panic!("{name} is not offered"));
        assert_eq!(ours["type"], "function");
        assert!(!ours["description"].as_str().unwrap().is_empty());
        assert_eq!(
            structure(&ours["parameters"]),
            captured["input_schema"],
            "{name}"
        );
        // Every field is described, in our own words.
        for (field, schema) in ours["parameters"]["properties"].as_object().unwrap() {
            assert!(schema["description"].is_string(), "{name}.{field}");
        }
    }
}

/// The captured calls, with `{root}` and `{tasks}` for the capture's
/// directories.
fn captured() -> Vec<Value> {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/claude_code_results.json")).unwrap();
    fixture["calls"].as_array().unwrap().clone()
}

#[test]
fn commands_answer_as_claude_codes_did() {
    let dir = tempdir().unwrap();
    let tools = setup(dir.path(), &dir.path().join("tasks"));
    let context = context();
    let calls = captured();
    for call in &calls[20..22] {
        let outcome = bash(&tools, &context, &call["arguments"]);
        let result = &call["result"];
        assert_eq!(outcome.text, result["content"].as_str().unwrap());
        assert_eq!(outcome.ok, !result["is_error"].as_bool().unwrap());
    }
}

fn bash(setup: &Setup, context: &ToolContext, arguments: &Value) -> runtime::engine::ToolOutcome {
    claude_code::bash(setup, context, &self::arguments(arguments.clone()))
}

#[test]
fn a_background_command_writes_its_output_and_wakes_the_conversation() {
    let dir = tempdir().unwrap();
    let tasks = dir.path().join("tasks");
    let tools = setup(dir.path(), &tasks);
    let context = context();
    let calls = captured();
    let outcome = bash(&tools, &context, &calls[22]["arguments"]);
    let started = Regex::new(
        r"^Command running in background with ID: ([0-9a-z]{9})\. Output is being written to: (.+)\. You will be notified when it completes\. To check interim output, use Read on that file path\.$",
    )
    .unwrap();
    let captures = started
        .captures(&outcome.text)
        .unwrap_or_else(|| panic!("{}", outcome.text));
    let (id, output) = (captures[1].to_owned(), captures[2].to_owned());
    assert!(Path::new(&output).starts_with(syzygy_harness::workspace::plain(&tasks)));

    let deadline = Instant::now() + Duration::from_secs(30);
    let notice = loop {
        let messages = context.engine.messages("chat", Window::default()).unwrap();
        let notice = messages.into_iter().find(|stored| {
            stored.message.direction() == MessageDirection::Instruction
                && stored
                    .message
                    .content()
                    .text()
                    .contains("<task-notification>")
        });
        if let Some(notice) = notice {
            break notice.message.content().text().to_owned();
        }
        assert!(Instant::now() < deadline, "no notice arrived");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(notice.contains(&format!("<task-id>{id}</task-id>")));
    assert!(notice.contains("<tool-use-id>toolu_23</tool-use-id>"));
    assert!(notice.contains(&format!("<output-file>{output}</output-file>")));
    assert!(notice.contains("<status>completed</status>"));
    assert!(
        notice.contains("<summary>Background command \"Wait\" completed (exit code 0)</summary>")
    );
    assert_eq!(fs::read_to_string(&output).unwrap(), "done\n");

    // Read opens the output file, though it is outside the workspace.
    let read = claude_code::read(&tools, &arguments(json!({"file_path": output})));
    assert_eq!(read.text, "1\tdone\n2\t");
}

#[test]
fn a_declined_command_does_not_run() {
    let dir = tempdir().unwrap();
    let mut tools = setup(dir.path(), dir.path());
    tools.approve = Arc::new(|_: Approval<'_>| Ok(false));
    let outcome = bash(
        &tools,
        &context(),
        &json!({"command": "echo ran > ran.txt", "description": "Write a file"}),
    );
    assert!(!outcome.ok);
    assert!(!dir.path().join("ran.txt").exists());
}

#[test]
fn an_edit_lands_in_the_log_as_a_file_change() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();
    let tools = setup(dir.path(), dir.path());
    let root = syzygy_harness::workspace::plain(tools.workspace.root());
    let outcome = claude_code::edit(
        &tools,
        &arguments(json!({
            "file_path": root.join("a.txt"),
            "old_string": "two",
            "new_string": "three"
        })),
    );
    assert!(outcome.ok, "{}", outcome.text);
    let effect = serde_json::to_value(&outcome.effects[0]).unwrap();
    assert_eq!(
        (&effect["type"], &effect["path"], &effect["kind"]),
        (&json!("file_change"), &json!("a.txt"), &json!("modified"))
    );
    assert!(effect["diff"].as_str().unwrap().contains("-two\n+three\n"));
}

#[test]
fn the_environment_block_names_the_session() {
    let text = claude_code::environment(&Environment {
        cwd: Path::new(r"C:\work"),
        git: true,
        platform: "win32",
        os: "Windows 11",
        model: Some("claude-opus-5-5"),
        date: "2026-12-17",
    });
    assert!(text.starts_with("# Environment\n"));
    assert!(text.contains(r" - Working directory: C:\work"));
    assert!(text.contains(" - Shell: bash"));
    assert!(text.ends_with("You are running as the model claude-opus-5-5."));
    let request: Value =
        serde_json::from_str(include_str!("fixtures/claude-2.1.347/claude-opus-5-5.json")).unwrap();
    assert_eq!(request["system"][0]["text"], claude_code::INSTRUCTIONS);
    let declarations: Value =
        serde_json::from_str(include_str!("../src/claude_code/tools.json")).unwrap();
    let agent: Value = serde_json::from_str(include_str!("../src/claude_code/agent.json")).unwrap();
    for entry in request["tools"].as_array().unwrap() {
        let name = entry["name"].as_str().unwrap();
        assert_eq!(
            entry,
            if name == "Agent" {
                &agent
            } else {
                &declarations[name]
            }
        );
    }
}
