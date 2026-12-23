//! Schema, permissions, changes and context of the Claude Code profile.
//! The captured tool calls and results are exercised in claude_code.rs.

use serde_json::{Map, Value, json};
use std::{fs, path::Path, sync::Arc};
use syzygy_harness::{
    Approval,
    claude_code::{self, Environment},
};
use tempfile::tempdir;

mod support;
use support::{claude_setup as setup, context};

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

#[test]
fn a_declined_command_does_not_run() {
    let dir = tempdir().unwrap();
    let mut tools = setup(dir.path(), dir.path());
    tools.approve = Arc::new(|_: Approval<'_>| Ok(false));
    let outcome = claude_code::bash(
        &tools,
        &context(),
        &arguments(json!({"command": "echo ran > ran.txt", "description": "Write a file"})),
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
    assert!(text.contains(r" - Primary working directory: C:\work"));
    assert!(text.contains(" - Shell: bash"));
    assert!(text.contains("The exact model ID is claude-opus-5-5."));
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
