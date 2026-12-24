use super::*;

const MODEL: &str = "gpt-6.3-astra";
fn session(dir: &std::path::Path) -> (Chats, Session) {
    let home = support::home(dir);
    let chats = support::chats_with(&home);
    let mut binding = support::binding(dir);
    binding.account.provider = "chatgpt".into();
    binding.config = crate::agents::Agent::plain("chatgpt", MODEL)
        .definition(Some("primary"))
        .unwrap();
    chats.create("chat", &binding).unwrap();
    (chats, binding)
}

fn call(script: &Script, id: &str, group: &str, name: &str, args: Value) {
    let mut reply = support::reply(&format!("r{id}"), "", &[(id, name, &args.to_string())]);
    reply.calls[0].namespace = (!group.is_empty()).then(|| group.to_owned());
    if name == "exec" {
        reply.calls[0].input = runtime::contracts::model::ToolInput::Custom {
            input: args.as_str().unwrap().into(),
        };
    }
    script.then(vec![Step::Complete(reply)]);
}

#[test]
fn app_server_catalog_and_replay() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("AGENTS.md"), "LOCAL_RULE").unwrap();
    let (chats, binding) = session(dir.path());
    let script = Arc::new(Script::serving(MODEL));
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../harness/tests/fixtures/codex-0.180.0-alpha.5/gpt-6.3-astra.json"
    ))
    .unwrap();
    let replay = fixture[1]["input"].as_array().unwrap();
    let reference = &replay[replay.len() - 2];
    call(
        &script,
        reference["call_id"].as_str().unwrap(),
        reference["namespace"].as_str().unwrap_or_default(),
        "exec",
        reference["input"].clone(),
    );
    call(
        &script,
        "ask",
        "functions",
        "request_user_input_async",
        json!({"questions":[{"title":"Size?","options":["Small","Large"]}]}),
    );
    call(
        &script,
        "message",
        "functions",
        "send_message_to_user_async",
        json!({"message":"Still working."}),
    );
    script.reply("done", "Done.", &[]);
    let seen = Arc::new(Seen::default());
    let run = support::run(&binding, &script, &seen, false);
    assert_eq!(
        chats
            .drive("chat", run, input("start", "Say done."))
            .unwrap(),
        Finish::Done
    );
    assert!(seen.text().contains("Size?") && seen.text().contains("Still working."));
    let requests = script.requests();
    assert_eq!(requests.len(), 4);
    assert!(texts(&requests[0].0).join("\n").contains("LOCAL_RULE"));
    let render = |index: usize, settings| -> Value {
        let (history, options) = &requests[index];
        serde_json::from_str(
            &runtime::responses::request_body(
                MODEL,
                "test-connection",
                history,
                options,
                &settings,
            )
            .unwrap(),
        )
        .unwrap()
    };
    let app = render(0, runtime::responses::Settings::app_server(MODEL));
    let project = app["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["role"] == "user")
        .unwrap();
    assert!(
        project["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("LOCAL_RULE")
    );
    assert!(
        project["content"][1]["text"]
            .as_str()
            .unwrap()
            .starts_with("<environment_context>")
    );
    assert_eq!(app["parallel_tool_calls"], false);
    assert_eq!(app["reasoning"]["context"], "all_turns");
    assert!(app.get("tools").is_none());
    let groups = &app["input"][0]["tools"];
    let expected = &fixture[0]["input"][0]["tools"];
    assert_eq!(groups.as_array().unwrap().len(), 3);
    for (ours, theirs) in groups
        .as_array()
        .unwrap()
        .iter()
        .zip(expected.as_array().unwrap())
    {
        assert_eq!(ours["name"], theirs["name"]);
        assert_eq!(
            ours["tools"].as_array().unwrap().len(),
            theirs["tools"].as_array().unwrap().len()
        );
        for (a, b) in ours["tools"]
            .as_array()
            .unwrap()
            .iter()
            .zip(theirs["tools"].as_array().unwrap())
        {
            assert_eq!(a["name"], b["name"]);
            if a["name"] != "exec" {
                assert_eq!(a, b, "{}", a["name"]);
            }
        }
    }
    let public = render(1, runtime::responses::Settings::codex(MODEL));
    assert_eq!(&public["tools"], groups);
    assert_eq!(public["parallel_tool_calls"], false);
    assert!(
        !public["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["type"] == "additional_tools")
    );
    let input = public["input"].as_array().unwrap();
    assert_eq!(&input[input.len() - 2], reference);
    let mut actual = input.last().unwrap().clone();
    let header = actual["output"][0]["text"].as_str().unwrap();
    // Normalize only the duration, as in the capture script.
    let (head, rest) = header.split_once("Wall time ").unwrap();
    let (time, tail) = rest.split_once(" seconds").unwrap();
    assert!(time.parse::<f64>().unwrap() >= 0.0);
    actual["output"][0]["text"] = format!("{head}Wall time 0.0 seconds{tail}").into();
    assert_eq!(&actual, replay.last().unwrap());
}

#[test]
fn web_search_is_an_explicit_hosted_grant() {
    use runtime::contracts::model::{ProviderTool, RequestOptions};
    use runtime::responses::{Settings, request_body};
    let request = |options: &RequestOptions, settings| -> Value {
        serde_json::from_str(
            &request_body(
                "gpt-5.5",
                "test-connection",
                &[ModelItem::user("Search")],
                options,
                &settings,
            )
            .unwrap(),
        )
        .unwrap()
    };
    let mut options = RequestOptions::default();
    let app = Settings::app_server("gpt-5.5");
    assert_eq!(request(&options, app.clone())["tools"], json!([]));
    options.provider_tools.push(ProviderTool::WebSearch {
        allowed_domains: vec![],
        blocked_domains: vec![],
    });
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../harness/tests/fixtures/codex-0.180.0-alpha.5/gpt-5.5.json"
    ))
    .unwrap();
    let search = fixture[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["type"] == "web_search")
        .unwrap();
    assert_eq!(&request(&options, app)["tools"][0], search);
    assert_eq!(
        request(&options, Settings::codex("gpt-5.5"))["tools"],
        json!([{"type":"web_search"}])
    );
}

#[test]
fn a_named_worker_returns_and_accepts_a_followup() {
    let dir = tempdir().unwrap();
    let (chats, binding) = session(dir.path());
    let script = Arc::new(Script::serving(MODEL));
    call(
        &script,
        "spawn",
        "collaboration",
        "spawn_agent",
        json!({"task_name":"review","message":"review the patch","fork_turns":"none"}),
    );
    script.child(vec![Step::Complete(support::reply(
        "child",
        "initial report",
        &[],
    ))]);
    call(&script, "wait", "collaboration", "wait_agent", json!({}));
    call(&script, "list", "collaboration", "list_agents", json!({}));
    call(
        &script,
        "again",
        "collaboration",
        "followup_task",
        json!({"target":"/root/review","message":"check again"}),
    );
    script.child(vec![Step::Complete(support::reply(
        "child2",
        "second report",
        &[],
    ))]);
    call(&script, "wait2", "collaboration", "wait_agent", json!({}));
    script.reply("done", "Done.", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
    assert_eq!(
        chats
            .drive("chat", run, input("start", "Delegate review"))
            .unwrap(),
        Finish::Done
    );
    let requests = script.requests();
    let report = texts(&requests.last().unwrap().0).join("\n");
    assert!(
        report.contains("initial report")
            && report.contains("second report")
            && report.contains("Sender: /root/review"),
        "{report}"
    );
    assert_eq!(chats.engine().agents("chat").unwrap().len(), 1);
    let captured: Vec<Value> = serde_json::from_str(include_str!(
        "../../../harness/tests/fixtures/codex-0.180.0-alpha.5/collaboration.json"
    ))
    .unwrap();
    let receipt = captured
        .iter()
        .find(|i| i["type"] == "function_call_output")
        .unwrap()["output"]
        .as_str()
        .unwrap()
        .replace("/root/helper", "/root/review");
    assert!(outputs(&requests.last().unwrap().0).contains(&receipt));
}

fn outputs(items: &[ModelItem]) -> Vec<String> {
    items
        .iter()
        .flat_map(|item| match item {
            ModelItem::Assistant { results, .. } => {
                results.iter().map(|r| r.output.to_text()).collect()
            }
            _ => Vec::new(),
        })
        .collect()
}

#[test]
fn interrupted_worker_can_be_reopened_without_losing_its_history() {
    let dir = tempdir().unwrap();
    let (chats, binding) = session(dir.path());
    let script = Arc::new(Script::serving(MODEL));
    let gate = Gate::new();
    call(
        &script,
        "models",
        "functions",
        "list_agent_models",
        json!({}),
    );
    call(
        &script,
        "bad",
        "collaboration",
        "spawn_agent",
        json!({"task_name":"audit","message":"review","model":MODEL}),
    );
    call(
        &script,
        "spawn",
        "collaboration",
        "spawn_agent",
        json!({"task_name":"audit","message":"review the patch"}),
    );
    script.child(vec![
        Step::Gate(gate.clone()),
        Step::Complete(support::reply("stale", "Outdated.", &[])),
    ]);
    let mut steer = support::reply(
        "steer",
        "",
        &[(
            "s",
            "send_message",
            r#"{"target":"audit","message":"Look at the diff."}"#,
        )],
    );
    steer.calls[0].namespace = Some("collaboration".into());
    script.then(vec![Step::WaitFor(gate.clone()), Step::Complete(steer)]);
    call(
        &script,
        "stop",
        "collaboration",
        "interrupt_agent",
        json!({"target":"audit"}),
    );
    script.then(vec![
        Step::Release(gate),
        Step::Complete(support::reply("stopped", "Stopped.", &[])),
    ]);
    let run = || support::run(&binding, &script, &Arc::new(Seen::default()), false);
    assert_eq!(
        chats
            .drive("chat", run(), input("start", "Check the initial request."))
            .unwrap(),
        Finish::Done
    );
    let history = script.requests();
    let results = outputs(&history.last().unwrap().0).join("\n");
    for expected in [MODEL, "inherit the model", "previous_status"] {
        assert!(results.contains(expected), "{expected}: {results}");
    }
    call(&script, "sleep", "clock", "sleep", json!({"duration_ms":1}));
    call(
        &script,
        "again",
        "collaboration",
        "followup_task",
        json!({"target":"audit","message":"Please continue."}),
    );
    script.child(vec![Step::Complete(support::reply(
        "resume",
        "New report.",
        &[],
    ))]);
    call(&script, "wait", "collaboration", "wait_agent", json!({}));
    script.reply("finish", "Done.", &[]);
    assert_eq!(
        chats
            .drive("chat", run(), input("next", "Continue"))
            .unwrap(),
        Finish::Done
    );
    let requests = script.requests();
    assert!(
        outputs(&requests.last().unwrap().0)
            .join("\n")
            .contains("elapsed_ms")
    );
    assert!(
        texts(&requests.last().unwrap().0)
            .join("\n")
            .contains("New report.")
    );
    assert_eq!(chats.engine().agents("chat").unwrap().len(), 1);
    assert!(requests.iter().any(|(h, _)| {
        let text = texts(h).join("\n");
        text.contains("Please continue.")
            && text.contains("Check the initial request.")
            && text.contains("Look at the diff.")
    }));
}

#[test]
fn clock_skills_goals_and_deferred_tools_run_in_the_chat() {
    let dir = tempdir().unwrap();
    let skill = dir.path().join(".agents/skills/review");
    fs::create_dir_all(&skill).unwrap();
    fs::write(
        skill.join("SKILL.md"),
        "---\nname: review\ndescription: Review files\n---\nONLY_ON_LOAD",
    )
    .unwrap();
    let (chats, binding) = session(dir.path());
    let script = Arc::new(Script::serving(MODEL));
    call(
        &script,
        "create",
        "functions",
        "exec",
        json!(
            "notify('Progress seen');text(ALL_TOOLS.some(t=>t.name==='goals__create_goal'));text((await tools.goals__create_goal({objective:'Verify',token_budget:1000})).goal.status);text((await tools.clock__curr_time({})).current_time.endsWith('UTC'));text(await tools.list_mcp_resources({}));"
        ),
    );
    call(
        &script,
        "load",
        "functions",
        "exec",
        json!(
            "text(await tools.read_skill({name:'review'}));text((await tools.goals__get_goal({})).goal.objective);text((await tools.goals__update_goal({status:'complete'})).goal.status);"
        ),
    );
    script.reply("done", "Done.", &[]);
    let seen = Arc::new(Seen::default());
    let run = support::run(&binding, &script, &seen, false);
    assert_eq!(
        chats
            .drive("chat", run, input("start", "Create goal Verify"))
            .unwrap(),
        Finish::Done
    );
    let requests = script.requests();
    assert!(seen.text().contains("Progress seen"));
    assert!(!texts(&requests[0].0).join("\n").contains("ONLY_ON_LOAD"));
    let results = outputs(&requests.last().unwrap().0).join("\n");
    for item in [
        "active",
        "true",
        "resources",
        "ONLY_ON_LOAD",
        "Verify",
        "complete",
    ] {
        assert!(results.contains(item), "missing {item}: {results}");
    }
    assert_eq!(
        chats.engine().chat("chat").unwrap().attributes["codex_goal"]["status"],
        "complete"
    );
}

#[test]
fn codex_resumes_after_inline_compaction_with_the_same_tools() {
    use runtime::engine::configuration::ContextSize;
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("AGENTS.md"), "COMPACT_RULE").unwrap();
    let (chats, mut binding) = session(dir.path());
    binding.config = binding
        .config
        .with_context(ContextSize::Tokens(150_000))
        .unwrap();
    chats.create("compact", &binding).unwrap();
    let script = Arc::new(Script::serving(MODEL));
    for (id, text) in [("r1", "Read."), ("r2", "Done."), ("r3", "Continued.")] {
        script.reply(id, text, &[]);
    }
    for id in ["first", "second"] {
        let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
        let text = format!("{id} {}", "x".repeat(165_000));
        assert_eq!(
            chats.drive("compact", run, input(id, &text)).unwrap(),
            Finish::Done
        );
    }
    let requests = script.requests();
    assert_eq!(requests.len(), 3);
    let fixture: Vec<Value> = serde_json::from_str(include_str!(
        "../../../harness/tests/fixtures/codex-0.180.0-alpha.5/gpt-6.3-astra.json"
    ))
    .unwrap();
    let summary = fixture[2]["input"].as_array().unwrap().last().unwrap()["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(requests[1].1.summarizing);
    assert_eq!(requests[0].1.tools, requests[1].1.tools);
    assert_eq!(requests[0].1.tools, requests[2].1.tools);
    assert_eq!(
        texts(&requests[1].0).last().unwrap().trim(),
        summary.replace("\r\n", "\n").trim()
    );
    let expected = fixture[3]["input"].as_array().unwrap();
    let handoff = expected[expected.len() - 2]["content"][0]["text"]
        .as_str()
        .unwrap();
    let resumed = texts(&requests[2].0);
    let index = resumed
        .iter()
        .position(|s| s == handoff)
        .expect("missing user handoff");
    assert!(matches!(&requests[2].0[index], ModelItem::User(_)));
    assert!(resumed[..index].iter().any(|s| s.contains("COMPACT_RULE")));
    assert!(
        resumed[index + 1..]
            .iter()
            .any(|s| s.starts_with("second "))
    );
    assert!(!resumed.iter().any(|s| s.starts_with("first ")));
}

#[test]
fn plan_mode_removes_mutating_handlers() {
    use runtime::engine::configuration::{Capability::*, CapabilitySet};
    let dir = tempdir().unwrap();
    let (chats, mut binding) = session(dir.path());
    binding.config = binding
        .config
        .with_capabilities(CapabilitySet::new([
            Plan,
            ReadFiles,
            Search,
            Shell,
            WriteFiles,
            OperatorInput,
        ]))
        .unwrap();
    chats.create("planning", &binding).unwrap();
    let script = Arc::new(Script::serving(MODEL));
    call(
        &script,
        "tools",
        "functions",
        "exec",
        json!(
            "text(ALL_TOOLS.map(t=>t.name));text(await tools.update_plan({plan:[{step:'review',status:'in_progress'}]}))"
        ),
    );
    script.reply("done", "Done.", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
    assert_eq!(
        chats
            .drive("planning", run, input("start", "Plan the changes"))
            .unwrap(),
        Finish::Done
    );
    let requests = script.requests();
    let tools = outputs(&requests.last().unwrap().0).join("\n");
    assert!(
        tools.contains("Plan updated")
            && tools.contains("read_file")
            && tools.contains("message_user__request_user_input"),
        "{tools}"
    );
    for name in ["spawn_agent", "apply_patch", "exec_command", "write_file"] {
        assert!(!tools.contains(name), "{tools}");
    }
    assert!(
        requests[0]
            .1
            .tools
            .iter()
            .all(|g| g.name != "collaboration")
    );
}
