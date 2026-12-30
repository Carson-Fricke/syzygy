//! Exercise both application designs through the same compiler.
use runtime::{
    contracts::model::ServedModel,
    engine::{Operation, ToolContext, ToolOutcome, configuration::*},
};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use syzygy_app_definitions::Operator;
use syzygy_coding_agent::coding;
use syzygy_harness::{catalog::model_facts, profiles::Local};
use syzygy_local_tools::{Approval, environment::facts, process::LocalShell};

fn served(model: &str) -> ServedModel {
    ServedModel {
        id: model.into(),
        name: model.into(),
        context_window: 32_000,
        max_context_window: None,
        output_limit: 4096,
        default_reasoning: None,
        default_fast: false,
        support: Support::default(),
    }
}
fn registry(f: &Facts, model: &str, freeform: bool) -> Registries {
    let mut r = Registries::default();
    Local {
        tasks: f.workspace.join("tasks"),
        shell: Arc::new(LocalShell::default()),
        approve: Arc::new(|_: Approval<'_>| Ok(false)),
    }
    .register(&mut r, f)
    .unwrap();
    r.register_model("local", "acct", model_facts(&served(model)));
    r.accounts.push(Account {
        provider: "local".into(),
        fingerprint: "acct".into(),
    });
    r.tool_calling.insert(("local".into(), model.into()));
    let support = Support {
        tool_choice: true,
        max_output_tokens: true,
        json_output: true,
        reasoning: vec![],
        provider_tools: vec![],
        freeform_tools: freeform,
        provider_typed_tools: vec![],
        media: vec![MediaKind::Image],
        prompt: Placement::FirstMessage,
        context_management: true,
        ..Support::default()
    };
    r.providers.insert(
        "local".into(),
        ProviderSpec {
            id: "local".into(),
            auth: AuthKind::ApiKey {
                env: "UNUSED".into(),
            },
            endpoint: "http://127.0.0.1".parse().unwrap(),
            models: ModelSource::Listed(vec![ProviderModel {
                contract: None,
                model: model.into(),
                id: model.into(),
                wire: WireKind::OpenAiResponses,
                support,
            }]),
        },
    );
    r
}
fn compile(r: &Registries, f: &Facts, config: &AgentConfig) -> Compilation {
    config
        .compile(
            r,
            &Operator,
            &[(
                3,
                ContextEvent::Facts(FactChange {
                    facts: f.clone(),
                    changed: f.changes(None),
                }),
            )],
            vec![],
            false,
        )
        .unwrap()
}
fn names(snapshot: &Compilation) -> Vec<&str> {
    snapshot.tools.iter().map(Declaration::name).collect()
}

#[test]
fn repository_ontology_reaches_both_native_profiles_once() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("ONTOLOGY.md"), "Only the indexer owns indexing").unwrap();
    std::fs::write(root.join("CLAUDE.md"), "Claude guidance").unwrap();
    std::fs::write(root.join("AGENTS.md"), "General guidance").unwrap();
    let f = facts(root.into(), PermissionMode::Ask);
    for (model, guidance) in [
        ("claude-opus-5-5", "Claude guidance"),
        ("gpt-5.5", "General guidance"),
    ] {
        let r = registry(&f, model, true);
        let snapshot = compile(&r, &f, &coding(model.into(), None));
        let docs = snapshot
            .blocks
            .iter()
            .filter(|b| b.block.role == Role::UserNote)
            .map(|b| b.block.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(docs.matches("Only the indexer owns indexing").count(), 1);
        assert!(docs.contains(guidance));
    }
}

#[test]
fn model_families_and_explicit_choices_are_independent_of_the_endpoint() {
    let tmp = tempfile::tempdir().unwrap();
    let f = facts(tmp.path().into(), PermissionMode::Ask);
    for (model, harness, variant) in [
        ("claude-opus-5-5", "claude-code", "tools"),
        ("anthropic/claude-sonnet-5-5", "claude-code", "tools"),
        ("gpt-5.5", "codex", "tools"),
        ("openai/gpt-5.5", "codex", "tools"),
        ("gpt-5.6", "codex", "code-mode"),
        ("gpt-6.1", "codex", "code-mode/gpt-6-sol"),
        ("deepseek/deepseek-v4.1-flash", "dsh", "headless"),
        ("qwen/qwen3-coder", "plain", "plain"),
    ] {
        let r = registry(&f, model, true);
        let config = coding(model.into(), None);
        let snapshot = compile(&r, &f, &config);
        assert_eq!(snapshot.snapshot.resolved.harness.profile, harness);
        assert_eq!(snapshot.snapshot.resolved.harness.variant, variant);
        let capture = match model {
            "gpt-5.5" => Some((
                include_str!(
                    "../../../definitions/harness/tests/fixtures/codex-rust-v0.179.0/gpt-5.5.json"
                ),
                "/input/0/content/0/text",
            )),
            "claude-opus-5-5" => Some((
                include_str!(
                    "../../../definitions/harness/tests/fixtures/claude-2.1.347/claude-opus-5-5.json"
                ),
                "/system/0/text",
            )),
            "deepseek/deepseek-v4.1-flash" => Some((
                include_str!(
                    "../../../definitions/harness/tests/fixtures/dsh-v0.3.0-rc.3/deepseek-flash.json"
                ),
                "/system",
            )),
            _ => None,
        };
        if let Some((capture, pointer)) = capture {
            let request: Value = serde_json::from_str(capture).unwrap();
            if harness == "codex" {
                assert_eq!(request["input"][0]["role"], "developer");
            }
            assert_eq!(snapshot.blocks[0].block.role, Role::BasePrompt);
            let root = runtime::workspace::plain(tmp.path());
            let expected = request.pointer(pointer).unwrap().as_str().unwrap().replace(
                "{memory}",
                &root.join(".claude/memory").display().to_string(),
            );
            assert_eq!(
                snapshot.blocks[0].block.text.as_bytes(),
                expected.as_bytes(),
                "{model}"
            );
        }
        // Codex's capture of this model holds its fallback prompt.
        if model == "gpt-5.6" {
            assert_eq!(
                snapshot.blocks[0].block.text,
                include_str!("../../../definitions/harness/codex/vendor/gpt-5.6.md")
            );
        }
        let plain = compile(&r, &f, &config.with_harness(HarnessPick::Plain).unwrap());
        assert_eq!(plain.snapshot.resolved.harness.profile, "plain");
        assert!(
            plain
                .blocks
                .iter()
                .all(|b| b.block.role != Role::BasePrompt)
        );
        let Declaration::Function { schema, .. } = plain
            .tools
            .iter()
            .find(|tool| tool.name() == "read_file")
            .unwrap()
        else {
            panic!("expected read_file function")
        };
        let fields = schema["properties"].as_object().unwrap();
        assert_eq!(fields.len(), 3);
        assert!(
            ["file_path", "offset", "limit"]
                .iter()
                .all(|k| fields.contains_key(*k))
        );
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(
            names(&plain),
            [
                "run_command",
                "read_file",
                "write_file",
                "edit_file",
                "find_files",
                "search_files",
                "inspect_image",
                "ask_operator"
            ]
        );
        assert!(
            r.harnesses
                .get("plain")
                .unwrap()
                .tools(
                    None,
                    &variant.into(),
                    &snapshot.snapshot.resolved.capabilities,
                    &snapshot.snapshot.provider_model.support
                )
                .is_empty()
        );
    }
}
#[test]
fn codex_uses_both_shell_operations_and_falls_back_only_for_missing_capabilities() {
    let tmp = tempfile::tempdir().unwrap();
    let f = facts(tmp.path().into(), PermissionMode::Ask);
    for freeform in [true, false] {
        let r = registry(&f, "gpt-5.5", freeform);
        let snapshot = compile(&r, &f, &coding("gpt-5.5".into(), None));
        let names = names(&snapshot);
        assert!(
            names.contains(&"exec_command")
                && names.contains(&"write_stdin")
                && !names.contains(&"run_command")
        );
        assert!(names.contains(&"view_image") && names.contains(&"request_user_input"));
        let patch = snapshot
            .tools
            .iter()
            .find(|d| d.name() == "apply_patch")
            .unwrap();
        assert_eq!(matches!(patch, Declaration::Freeform { .. }), freeform);
        assert!(snapshot.blocks[0].block.text.starts_with("You are Codex"));
        assert_eq!(snapshot.blocks[1].block.role, Role::Instruction);
        assert!(snapshot.blocks[1].block.text.contains("unless-trusted"));
        assert_eq!(snapshot.blocks[2].block.role, Role::UserNote);
        assert!(
            snapshot.blocks[2]
                .block
                .text
                .starts_with("<environment_context>")
        );
        assert!(snapshot.blocks[2].block.text.contains("<current_date>"));
    }
}
#[test]
fn discovery_and_coding_share_the_compiler_and_do_not_leak_metadata() {
    let tmp = tempfile::tempdir().unwrap();
    let f = facts(tmp.path().into(), PermissionMode::Ask);
    let mut r = registry(&f, "claude-opus-5-5", false);
    let coding = coding("claude-opus-5-5".into(), None);
    let claude = compile(&r, &f, &coding);
    assert_eq!(
        &names(&claude)[..15],
        [
            "Bash",
            "CronCreate",
            "CronDelete",
            "CronList",
            "WebFetch",
            "WebSearch",
            "Monitor",
            "TaskStop",
            "Read",
            "Write",
            "Edit",
            "EnterWorktree",
            "ExitWorktree",
            "Glob",
            "Grep"
        ]
    );
    assert!(
        claude.blocks[0]
            .block
            .text
            .starts_with(&syzygy_harness::claude_code::instructions(tmp.path()))
    );
    assert_eq!(claude.blocks[1].block.role, Role::Instruction);
    assert!(
        claude.blocks[1]
            .block
            .text
            .contains(" - Is a git repository: false")
    );
    assert!(claude.needs.context_management);
    assert!(matches!(
        claude.snapshot.resolved.compaction,
        Compaction::Summary { .. }
    ));
    let mut spec = coding.spec().clone();
    spec.name = "discovery".into();
    spec.instructions = Instructions::Own("Discover evidence".into());
    spec.metadata = json!({"collection":"private-id"});
    spec.capabilities = Setting::Fixed(CapabilitySet::new([
        Capability::Search,
        Capability::SubAgents,
    ]));
    spec.application_tools = Setting::Fixed(ToolSelection::new(["knowledge_search".into()]));
    spec.delegates = Setting::Fixed(vec!["review".into()]);
    spec.delegation_budget = Setting::Fixed(1);
    let config = Arc::new(spec)
        .default_config()
        .with_harness(HarnessPick::Plain)
        .unwrap();
    r.tools.insert(
        "knowledge_search".into(),
        RegisteredTool {
            declaration: Declaration::Function {
                name: "knowledge_search".into(),
                description: "Search the collection".into(),
                schema: json!({"type":"object"}),
                strict: false,
            },
            operation: Operation::Read,
            handler: Arc::new(|_: &ToolContext, _: &Map<String, Value>| {
                Ok(ToolOutcome::ok("match"))
            }),
        },
    );
    assert!(config.compile(&r, &Operator, &[], vec![], false).is_err());
    r.delegates.insert("review".into(), coding);
    let discovery = compile(&r, &f, &config);
    assert_eq!(
        names(&discovery),
        [
            "find_files",
            "search_files",
            "spawn_agent",
            "knowledge_search"
        ]
    );
    assert_eq!(discovery.blocks[0].block.text, "Discover evidence");
    assert!(
        !serde_json::to_string(&(&discovery.snapshot, &discovery.blocks, &discovery.tools))
            .unwrap()
            .contains("private-id")
    );
    let explicit = compile(
        &r,
        &f,
        &config
            .with_harness(HarnessPick::Named("claude-code".into()))
            .unwrap(),
    );
    assert_eq!(
        names(&explicit),
        [
            "Glob",
            "Grep",
            "ReportFindings",
            "ToolSearch",
            "Agent",
            "ListAgents",
            "SendMessage",
            "TaskStop",
            "knowledge_search"
        ]
    );
    // A Search grant can offer delegation. Sending a message still has side effects.
    let operation = |name: &str| {
        explicit
            .handlers
            .registered()
            .find(|t| t.declaration.name() == name)
            .unwrap()
            .operation
    };
    assert_eq!(operation("SendMessage"), Operation::Interact);
    assert_eq!(operation("Grep"), Operation::Read);
    assert!(
        !explicit
            .blocks
            .iter()
            .any(|b| b.block.role == Role::BasePrompt)
    );
}

#[test]
fn app_defaults_extend_the_shared_agent_without_leaking_to_other_hosts() {
    use syzygy_app_definitions::agents::Agent;

    let model = "gpt-6.3-astra";
    let base = coding(model.into(), None);
    let mut app = Agent::plain("codex", model);
    let primary = app.definition(None).unwrap();
    assert_eq!(
        primary.values().unwrap().capabilities,
        base.values().unwrap().capabilities
    );
    assert_eq!(
        primary.application_tools(),
        ["launch_workflow", "search_web", "fetch_url"]
    );
    assert_eq!(
        app.definition(Some("primary")).unwrap().application_tools(),
        primary.application_tools()
    );
    assert_eq!(
        app.definition(Some("custom")).unwrap().application_tools(),
        ["search_web", "fetch_url"]
    );
    assert!(base.application_tools().is_empty());
    app.tools = Some(vec![]);
    assert!(app.definition(None).unwrap().application_tools().is_empty());
    app.tools = None;
    assert_eq!(primary.delegates(), ["worker"]);
    assert!(base.delegates().is_empty());
    assert_eq!(base.delegation_budget(), 0);

    app.harness = Some("claude-code".into());
    let selected = app.definition(None).unwrap();
    assert_eq!(selected.application_tools(), ["launch_workflow"]);
    let caps = selected.values().unwrap().capabilities;
    assert!(!caps.contains(Capability::ViewImages));
    assert!(!caps.contains(Capability::OperatorInput));
    assert!(selected.delegates().iter().any(|n| n == "Explore"));

    app.tools = Some(vec!["ask-operator".into(), "read-files".into()]);
    let worker = app
        .delegate("review", PermissionMode::ReadOnly, false)
        .unwrap();
    let values = worker.values().unwrap();
    assert_eq!(
        values.capabilities,
        CapabilitySet::new([Capability::ReadFiles])
    );
    assert_eq!(values.permissions, PermissionMode::ReadOnly);
    assert_eq!(worker.spec().input, InputKind::OneShot);
    assert!(worker.delegates().is_empty());
}

/// No accounts, clients or HTTP. Exercise real compilers and wire projections.
#[test]
fn every_profile_can_offer_its_tools_on_every_installed_wire() {
    use runtime::{
        anthropic,
        contracts::model::{ModelItem, RequestOptions},
        openrouter, responses,
    };
    let tmp = tempfile::tempdir().unwrap();
    let f = facts(tmp.path().into(), PermissionMode::Ask);
    let history = [ModelItem::user("Inspect this project.")];
    for (model, profile) in [
        ("gpt-5.5", "codex"),
        ("gpt-6-sol", "codex"),
        ("claude-opus-5-6", "claude-code"),
        ("deepseek-v4-pro", "dsh"),
        ("plain", "plain"),
    ] {
        for (wire, freeform) in [
            ("messages", false),
            ("responses", true),
            ("app_server", true),
            ("router", false),
            ("deepseek", false),
        ] {
            let r = registry(&f, model, freeform);
            let config = coding(model.into(), None)
                .with_harness(HarnessPick::Named(profile.into()))
                .unwrap();
            let compiled = compile(&r, &f, &config);
            let needs = &compiled.needs;
            let options = RequestOptions {
                presentation: needs.presentation.clone(),
                context_management: needs.context_management && wire == "messages",
                tools: compiled.handlers.advertised(),
                ..Default::default()
            };
            let body: Value = match wire {
                "messages" => {
                    anthropic::request_body(model, "mock", &Default::default(), &history, &options)
                        .unwrap()
                }
                "responses" | "app_server" => {
                    let settings = if wire == "responses" {
                        responses::Settings::codex(model)
                    } else {
                        responses::Settings::app_server(model)
                    };
                    serde_json::from_str(
                        &responses::request_body(model, "mock", &history, &options, &settings)
                            .unwrap(),
                    )
                    .unwrap()
                }
                _ => {
                    let settings = if wire == "router" {
                        openrouter::Settings::default()
                    } else {
                        openrouter::Settings::deepseek()
                    };
                    serde_json::from_str(
                        &openrouter::request_body(model, "mock", &settings, &history, &options)
                            .unwrap(),
                    )
                    .unwrap()
                }
            };
            let tools = body["tools"]
                .as_array()
                .or_else(|| body["input"][0]["tools"].as_array())
                .unwrap();
            assert!(!tools.is_empty(), "{profile} via {wire}");
            if wire == "messages" {
                for tool in tools {
                    let schema = &tool["input_schema"];
                    assert_eq!(schema["type"], "object", "{profile}: {}", tool["name"]);
                    assert!(
                        ["oneOf", "anyOf", "allOf"]
                            .iter()
                            .all(|key| schema.get(key).is_none())
                    );
                }
            }
        }
    }
}
