//! Each model gets the harness it was made for, with that harness's
//! instructions, opening context and tools.

use serde_json::Value;
use syzygy_agent::Harness;
use tempfile::tempdir;

fn names(harness: Harness) -> Vec<String> {
    harness.advertised()[0]
        .tools
        .iter()
        .map(|tool| serde_json::to_value(tool).unwrap()["name"].clone())
        .map(|name| name.as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn claude_models_work_in_claude_codes_harness_and_the_rest_in_codexs() {
    let cases = [
        ("claude", "claude-opus-5-5", Harness::ClaudeCode),
        (
            "openrouter",
            "anthropic/claude-sonnet-5-5",
            Harness::ClaudeCode,
        ),
        ("chatgpt", "gpt-5.5", Harness::Codex),
        ("openrouter", "openai/gpt-5.5", Harness::Codex),
        ("openrouter", "qwen/qwen3-coder", Harness::Codex),
    ];
    for (provider, model, harness) in cases {
        assert_eq!(Harness::for_model(provider, model), harness, "{model}");
    }
}

#[test]
fn each_harness_offers_its_own_tools() {
    assert_eq!(
        names(Harness::ClaudeCode),
        ["Bash", "Read", "Write", "Edit", "Glob", "Grep"]
    );
    assert_eq!(
        names(Harness::Codex),
        ["exec_command", "write_stdin", "apply_patch", "view_image"]
    );
    let patch = &Harness::Codex.advertised()[0].tools[2];
    assert_eq!(
        serde_json::to_value(patch).unwrap()["type"],
        Value::from("custom")
    );
}

#[test]
fn a_chat_opens_with_its_harnesss_context() {
    let workspace = tempdir().unwrap();
    let claude = Harness::ClaudeCode.context(workspace.path(), "claude-opus-5-5");
    assert_eq!(claude.len(), 1);
    assert!(claude[0].starts_with("# Environment\n"));
    assert!(claude[0].contains(" - Git repository: no"));

    let codex = Harness::Codex.context(workspace.path(), "gpt-5.5");
    assert_eq!(codex.len(), 2);
    assert!(codex[0].starts_with("<permissions instructions>\n"));
    assert!(codex[0].contains("`approval_policy` is `unless-trusted`"));
    assert!(codex[1].starts_with("<environment_context>\n"));
    assert!(codex[1].contains("<current_date>"));

    assert!(
        Harness::ClaudeCode
            .instructions()
            .starts_with("You are a coding agent.")
    );
    assert!(Harness::Codex.instructions().starts_with("You are Codex"));
}
