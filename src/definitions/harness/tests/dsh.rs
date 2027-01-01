//! DSH headless calls captured against an isolated local Messages server.
use runtime::workspace::plain;
use runtime::{
    engine::{Engine, Host, Kind, Settings, ToolContext, configuration::*},
    storage::MemoryLog,
};
use serde_json::{Map, Value};
use std::{fs, sync::Arc};
use syzygy_harness::profiles::Local;
use syzygy_local_tools::{Approval, process::LocalShell};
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
        assignment: None,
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

#[test]
fn headless_calls_match_the_pinned_declarations_and_results() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = plain(&tmp.path().canonicalize().unwrap());
    fs::write(dir.join("example.txt"), "alpha\nbravo\n").unwrap();
    let local = Local {
        tasks: dir.join("tasks"),
        shell: Arc::new(LocalShell::default()),
        approve: Arc::new(|_: Approval<'_>| Ok(true)),
    };
    let facts = Facts {
        workspace: dir.clone(),
        shell: "pwsh".into(),
        platform: "windows".into(),
        date: "2026-01-01".parse().unwrap(),
        timezone: "UTC".into(),
        git: false,
        permissions: PermissionMode::Ask,
    };
    let mut registry = Registries::default();
    local.register(&mut registry, &facts).unwrap();
    let profile = registry.harnesses.get("dsh").unwrap();
    let capture: Value =
        serde_json::from_str(include_str!("fixtures/dsh-v0.3.0-rc.3/deepseek-flash.json")).unwrap();
    let support = Support {
        tool_choice: true,
        max_output_tokens: true,
        json_output: true,
        reasoning: vec![],
        provider_tools: vec![],
        freeform_tools: false,
        provider_typed_tools: vec![],
        media: vec![],
        prompt: Placement::Instructions,
        context_management: false,
        ..Support::default()
    };
    let caps = CapabilitySet::new([
        Capability::Shell,
        Capability::ReadFiles,
        Capability::WriteFiles,
        Capability::Search,
        Capability::ViewImages,
    ]);
    let tools = profile.tools(None, &"headless".into(), &caps, &support);
    assert_eq!(tools.len(), 8);
    for tool in &tools {
        let Declaration::Function {
            name,
            description,
            schema,
            ..
        } = &tool.declaration
        else {
            panic!()
        };
        let reference = capture["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == *name)
            .unwrap();
        assert_eq!(&reference["input_schema"], schema);
        assert_eq!(reference["description"], *description);
    }
    let steps: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/dsh-v0.3.0-rc.3/results.json")).unwrap();
    let mut ctx = context();
    for step in steps {
        let name = step["name"].as_str().unwrap();
        let tool = tools.iter().find(|t| t.declaration.name() == name).unwrap();
        ctx.tool = name.into();
        ctx.call_id = format!("test-{name}");
        let outcome = tool
            .handler
            .call(&ctx, step["input"].as_object().unwrap())
            .unwrap();
        assert!(outcome.ok, "{name}: {}", outcome.text);
        let expected = step["output"][0]["text"].as_str().unwrap();
        let actual = outcome
            .text
            .replace(&dir.display().to_string(), "<workspace>");
        let normalize = |s: &str| s.replace('\\', "/").replace("\r\n", "\n");
        if name == "pwsh" {
            assert_eq!(
                normalize(&actual),
                normalize(expected.split_once("[stderr]").unwrap().0)
            );
        } else {
            assert_eq!(normalize(&actual), normalize(expected), "{name}");
        }
    }
    assert_eq!(
        fs::read_to_string(dir.join("example.txt")).unwrap(),
        "beta\nbravo\n"
    );

    // The prompt promises a notice when a background job finishes.
    let shell = tools.iter().find(|t| t.declaration.name() == "pwsh");
    let arguments = serde_json::json!({
        "command": "exit 2", "description": "Fail", "run_in_background": true,
    });
    ctx.call_id = "background".into();
    let started = shell
        .unwrap()
        .handler
        .call(&ctx, arguments.as_object().unwrap())
        .unwrap();
    assert!(started.text.starts_with("Background job "));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while ctx.engine.woken("chat").unwrap().is_none() {
        assert!(std::time::Instant::now() < deadline, "no notice");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let messages = ctx.engine.messages("chat", Default::default()).unwrap();
    let notice = &messages.last().unwrap().data;
    assert_eq!(notice["summary"], "failed · exit 2");
    assert_eq!(notice["tool_call_id"], "background");
}
