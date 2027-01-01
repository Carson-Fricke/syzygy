use super::*;
use crate::support::{self, Gate, Script, Seen, Step, delegating, delegating_session};
use runtime::{
    contracts::{
        ToolCorrelation,
        model::{ModelItem, Part, ProviderError, ToolOutput, ToolResult},
        session::{MessageContent, SessionMessage},
    },
    engine::{Action, Control, configuration::PermissionMode},
};
use serde_json::{Value, json};
use std::{
    fs,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
    thread,
    time::Instant,
};
use syzygy_local_tools::Approval;
use tempfile::tempdir;

#[path = "codex.rs"]
mod codex;
#[path = "../../../runtime/adapters/anthropic-messages/tests/unit/compare.rs"]
mod compare;
#[path = "message_hooks.rs"]
mod message_hooks;

fn texts(history: &[ModelItem]) -> Vec<String> {
    history
        .iter()
        .map(|item| match item {
            ModelItem::Developer(text) => text.clone(),
            ModelItem::User(parts) | ModelItem::Agent { parts, .. } => parts
                .iter()
                .map(Part::to_text)
                .collect::<Vec<_>>()
                .join("\n"),
            ModelItem::Assistant { reply, .. } => reply.text.clone(),
            ModelItem::Reasoning(effort) => format!("effort {effort}"),
        })
        .collect()
}

fn input(id: &str, text: &str) -> Option<Prompt> {
    Some(Prompt::new(id, text))
}

#[test]
fn attached_images_reach_both_coding_harnesses_and_replay_from_storage() {
    for codex in [false, true] {
        let dir = tempdir().unwrap();
        let (chats, binding) = if codex {
            codex::session(dir.path())
        } else {
            let model = "claude-opus-5-5";
            let (chats, binding) = delegating_session(dir.path(), "ask", model, model);
            chats.create("chat", &binding).unwrap();
            (chats, binding)
        };
        let model = binding.config.model();
        let script = Arc::new(Script::serving(model));
        let mut prompt = Prompt::new("first", "Compare [Attached image 1] and [Attached image 2]");
        for bytes in [b"one", b"two"] {
            prompt.images.push(Attachment {
                media_type: "image/png",
                bytes: bytes.as_slice().into(),
            });
        }
        for prompt in [prompt, Prompt::new("again", "Look again")] {
            script.reply(&format!("r-{}", prompt.id), "Done.", &[]);
            let run = support::run(&binding, &script, &Arc::default(), false);
            assert_eq!(
                chats.drive("chat", run, Some(prompt)).unwrap(),
                Finish::Done
            );
        }
        let requests = script.requests();
        assert_eq!(requests.len(), 2);
        for (history, options) in &requests {
            let files = options.files.as_ref().unwrap();
            let images: Vec<_> = history
                .iter()
                .filter_map(|item| match item {
                    ModelItem::User(parts) => Some(parts),
                    _ => None,
                })
                .flatten()
                .filter_map(|part| match part {
                    Part::File(file) => Some(file),
                    _ => None,
                })
                .collect();
            assert_eq!(images.len(), 2);
            assert_eq!(files.read(images[0]).unwrap(), b"one");
            assert_eq!(files.read(images[1]).unwrap(), b"two");
            let messages = if codex {
                let body = runtime::responses::request_body(
                    model,
                    "test-connection",
                    history,
                    options,
                    &runtime::responses::Settings::app_server(model),
                )
                .unwrap();
                serde_json::from_str::<Value>(&body).unwrap()["input"].take()
            } else {
                runtime::anthropic::request_body(
                    model,
                    &binding.account.fingerprint,
                    &Default::default(),
                    history,
                    options,
                )
                .unwrap()["messages"]
                    .take()
            };
            let content = messages
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|message| message["content"].as_array())
                .find(|parts| {
                    parts.iter().any(|part| {
                        part["text"].as_str().is_some_and(|s| {
                            s.contains("Compare [Attached image 1] and [Attached image 2]")
                        })
                    })
                })
                .unwrap();
            let blocks: Vec<_> = content
                .iter()
                .filter(|part| part["type"] == "input_image" || part["type"] == "image")
                .collect();
            assert_eq!(blocks.len(), 2);
            if codex {
                assert_eq!(blocks[0]["image_url"], "data:image/png;base64,b25l");
                assert_eq!(blocks[1]["image_url"], "data:image/png;base64,dHdv");
            } else {
                // Anthropic's offline request audit identifies uploads by digest.
                for (block, file) in blocks.iter().zip(images) {
                    assert_eq!(block["source"]["sha256"], file.sha256);
                }
            }
        }
    }
}

#[test]
fn claude_code_profile_matches_the_captured_request_through_a_tool_call() {
    use runtime::engine::configuration::{Capability::*, CapabilitySet};

    let model = "claude-opus-5-5";
    let directory = tempdir().unwrap();
    let (chats, mut binding) = delegating_session(directory.path(), "ask", model, model);
    let skill = directory.path().join(".claude/skills/local-review");
    fs::create_dir_all(&skill).unwrap();
    fs::write(skill.join("SKILL.md"), "Review a component").unwrap();
    binding.facts.platform = "windows".into();
    binding.facts.date = "2026-12-17".parse().unwrap();
    binding.facts.git = false;
    binding.config = binding
        .config
        // The restricted Claude Code capture has no Syzygy application tools.
        .with_tools(Default::default())
        .unwrap()
        .with_capabilities(CapabilitySet::new([
            Shell, ReadFiles, WriteFiles, Search, SubAgents,
        ]))
        .unwrap();
    chats.create("chat", &binding).unwrap();
    fs::write(directory.path().join("notes.txt"), "hello").unwrap();
    let script = Arc::new(Script::serving(model));
    let arguments = json!({"file_path":directory.path().join("notes.txt")});
    script.reply("r1", "", &[("c1", "Read", &arguments.to_string())]);
    script.reply("r2", "Done.", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
    let prompt = "Read notes.txt";
    assert_eq!(
        chats.drive("chat", run, input("input", prompt)).unwrap(),
        Finish::Done
    );
    let actual = bodies(&script, &binding);

    // The capture retained the working prompt and seven tools. Supply the
    // local environment and the one permitted delegate for this chat.
    let capture = include_str!(
        "../../../definitions/harness/tests/fixtures/claude-2.1.347/claude-opus-5-5.json"
    );
    let mut first: Value = serde_json::from_str(capture).unwrap();
    let sessions = sessions();
    let root = runtime::workspace::plain(directory.path());
    let path = root.display().to_string();
    let prompt_text = first["system"][0]["text"].as_str().unwrap().replace(
        "{memory}",
        &root.join(".claude/memory").display().to_string(),
    );
    first["system"][0]["text"] = prompt_text.into();
    let restricted = restricted();
    first["tools"] = restricted["tools"].clone();
    let env = sessions["environment"]
        .as_str()
        .unwrap()
        .replace("{root}", &path)
        .replace("{os}", "windows");
    let model = sessions["opus"].as_str().unwrap();
    let agents = sessions["agents"].as_str().unwrap();
    let date = sessions["today"]
        .as_str()
        .unwrap()
        .replace("{date}", "2026-12-17");
    let environment = format!(
        "{env}\n\n{model}\n\n{}\n\n{agents}\n\n{date}\n\nThe following skills are available for use with the Skill tool:\n\n- local-review: Review a component",
        restricted["deferred"].as_str().unwrap()
    );
    first["messages"] = json!([
        {"role":"user","content":[{"type":"text","text":prompt}]},
        {"role":"system","content":[{"type":"text","text":environment,"cache_control":{"type":"ephemeral"}}]}
    ]);
    let mut second = first.clone();
    second["messages"][1]["content"] = environment.into();
    second["messages"].as_array_mut().unwrap().extend([
        json!({"role":"assistant","content":[{"type":"tool_use","id":"c1","name":"Read","input":arguments}]}),
        json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"c1","content":"1\thello","cache_control":{"type":"ephemeral"}}]}),
    ]);
    compare::requests(&[first, second], &actual);
}

#[test]
fn claude_countdowns_follow_the_captured_model_and_each_completed_tool_batch() {
    for model in [
        "claude-sonnet-4-6",
        "claude-sonnet-5",
        "claude-opus-4-8",
        "claude-opus-5-5",
    ] {
        let directory = tempdir().unwrap();
        let (chats, mut binding) = delegating_session(directory.path(), "ask", model, model);
        binding.facts.date = "2026-12-17".parse().unwrap();
        chats.create("chat", &binding).unwrap();
        let path = directory.path().join("notes.txt");
        fs::write(&path, "hello").unwrap();
        let args = json!({"file_path":path}).to_string();
        let script = Arc::new(Script::serving(model));
        let calls = [("c1", "Read", args.as_str()), ("c2", "Read", args.as_str())];
        for (id, calls, tokens) in [
            ("r1", &calls[..], 60_398),
            ("r2", &[("c3", "Read", args.as_str())][..], 60_399),
        ] {
            let mut reply = support::reply(id, "", calls);
            reply.usage = Some(Box::new(runtime::contracts::model::TokenUsage {
                input_tokens: Some(tokens),
                output_tokens: Some(5),
                ..Default::default()
            }));
            script.then(vec![Step::Complete(reply)]);
        }
        script.reply("r3", "Done.", &[]);
        let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
        assert_eq!(
            chats
                .drive("chat", run, input("input", "Read notes.txt"))
                .unwrap(),
            Finish::Done
        );
        let actual = bodies(&script, &binding);
        assert_eq!(actual.len(), 3);
        if model == "claude-opus-5-5" {
            assert!(
                actual
                    .iter()
                    .all(|body| !body["messages"].to_string().contains("<total_tokens>"))
            );
            continue;
        }
        let wrap = |text: &str| {
            if model == "claude-opus-4-8" {
                text.to_owned()
            } else {
                format!("<system-reminder>\n{text}\n</system-reminder>")
            }
        };
        let start = wrap("<total_tokens>15000000 tokens left</total_tokens>");
        let date = wrap("Today's date is 2026-12-17.");
        let first = wrap("<total_tokens>14939597 tokens left</total_tokens>");
        let second = wrap("<total_tokens>14939596 tokens left</total_tokens>");
        let messages = &actual[2]["messages"];
        for (i, body) in actual.iter().enumerate() {
            assert_eq!(
                body["messages"]
                    .to_string()
                    .matches("<total_tokens>")
                    .count(),
                i + 1,
                "{model}"
            );
        }
        assert_eq!(messages[3]["content"][0]["content"], "1\thello");
        if model == "claude-sonnet-4-6" {
            assert_eq!(messages[0]["role"], "user");
            assert_eq!(messages[0]["content"][0]["text"], start);
            assert_eq!(messages[0]["content"][1]["text"], date);
            assert_eq!(
                messages[3]["content"][1]["content"],
                format!("1\thello\n\n{first}")
            );
            assert_eq!(
                messages[5]["content"][0]["content"],
                format!("1\thello\n\n{second}")
            );
        } else {
            assert_eq!(messages[1]["role"], "system");
            assert!(
                messages[1]["content"]
                    .as_str()
                    .unwrap()
                    .ends_with(&format!("{start}\n\n{date}"))
            );
            assert_eq!(messages[4], json!({"role":"system","content":first}));
            assert_eq!(messages[7]["role"], "system");
            assert_eq!(messages[7]["content"][0]["text"], second);
        }
    }
}

fn restricted() -> Value {
    serde_json::from_str(include_str!(
        "../../../definitions/harness/tests/fixtures/claude-2.1.347/restricted.json"
    ))
    .unwrap()
}

fn sessions() -> Value {
    serde_json::from_str(include_str!(
        "../../../definitions/harness/tests/fixtures/claude-2.1.347/sessions.json"
    ))
    .unwrap()
}

fn bodies(script: &Script, binding: &Session) -> Vec<Value> {
    script
        .requests()
        .into_iter()
        .map(|(history, options)| {
            runtime::anthropic::request_body(
                &options.provider_model.as_ref().unwrap().id,
                &binding.account.fingerprint,
                &Default::default(),
                &history,
                &options,
            )
            .unwrap()
        })
        .collect()
}

#[test]
fn review_and_tool_lookup_replay_the_captured_exchanges() {
    let root = tempdir().unwrap();
    let binding = support::binding(root.path());
    let chats = support::chats();
    chats.create("chat", &binding).unwrap();
    let script = Arc::new(Script::default());
    let fixtures = sessions();
    let exchanges = fixtures["review"].as_array().unwrap();
    for (i, exchange) in exchanges.iter().enumerate() {
        let call = &exchange[0]["content"][0];
        script.reply(
            &format!("r{i}"),
            "",
            &[(
                call["id"].as_str().unwrap(),
                call["name"].as_str().unwrap(),
                &call["input"].to_string(),
            )],
        );
    }
    script.reply("end", "Done.", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
    assert_eq!(
        chats
            .drive("chat", run, input("input", "Check findings"))
            .unwrap(),
        Finish::Done
    );
    let requests = bodies(&script, &binding);
    assert_eq!(requests.len(), exchanges.len() + 1);
    for (body, exchange) in requests[1..].iter().zip(exchanges) {
        let messages = body["messages"].as_array().unwrap();
        compare::requests(
            exchange.as_array().unwrap(),
            &messages[messages.len() - 2..],
        );
    }
}

#[test]
fn claude_rules_take_precedence_and_scoped_rules_follow_only_the_first_matching_read() {
    let dir = tempdir().unwrap();
    let root = runtime::workspace::plain(dir.path());
    fs::create_dir_all(root.join(".claude/rules")).unwrap();
    fs::create_dir(root.join("src")).unwrap();
    for (file, text) in [
        ("CLAUDE.md", "Use Claude rules.\r\n"),
        ("AGENTS.md", "Omit root fallback"),
        ("src/AGENTS.md", "Omit child fallback"),
        (".claude/rules/common.md", "Always check tests.\r\n"),
        (
            ".claude/rules/py.md",
            "---\r\npaths:\r\n  - \"src/**/*.py\"\r\n---\r\nFollow python style.\r\n",
        ),
        ("src/app.py", "x"),
        ("src/other.rs", "y"),
    ] {
        fs::write(root.join(file), text).unwrap()
    }
    let chats = support::chats();
    let binding = support::binding(&root);
    chats.create("chat", &binding).unwrap();
    let script = Arc::new(Script::default());
    for (i, file) in ["src/other.rs", "src/app.py", "src/app.py"]
        .iter()
        .enumerate()
    {
        script.reply(
            &format!("r{i}"),
            "",
            &[(
                &format!("c{i}"),
                "Read",
                &json!({"file_path":file}).to_string(),
            )],
        );
    }
    script.reply("end", "Done.", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
    assert_eq!(
        chats
            .drive("chat", run, input("input", "Read the sources"))
            .unwrap(),
        Finish::Done
    );
    let requests = bodies(&script, &binding);
    let fixture = sessions();
    let text = |key: &str| {
        fixture[key]
            .as_str()
            .unwrap()
            .replace('\\', std::path::MAIN_SEPARATOR_STR)
            .replace("{root}", &root.display().to_string())
    };
    assert_eq!(
        requests[0]["messages"][0]["content"][0]["text"],
        text("claude_rules")
    );
    assert!(!requests[1].to_string().contains("Follow python style"));
    let result = requests[2]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(result["content"][1]["text"], text("scoped"));
    assert_eq!(
        requests[3]
            .to_string()
            .matches("Follow python style")
            .count(),
        1
    );
    assert!(!requests[3].to_string().contains("Omit child fallback"));
}

#[test]
fn project_rules_and_invoked_skills_follow_the_call_that_loaded_them() {
    let directory = tempdir().unwrap();
    let root = runtime::workspace::plain(directory.path());
    let skill = root.join(".claude/skills/local-review");
    fs::create_dir_all(&skill).unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("AGENTS.md"), "Use the root rules.\r\n").unwrap();
    fs::write(root.join("src/AGENTS.md"), "Use the nested rules.\r\n").unwrap();
    fs::write(root.join("src/app.py"), "def main():\n    return 'alpha'\n").unwrap();
    fs::write(
        skill.join("SKILL.md"),
        "---\ndescription: Review a component\n---\nCheck tests for $ARGUMENTS.\r\n",
    )
    .unwrap();
    let binding = support::binding(&root);
    let chats = support::chats();
    chats.create("chat", &binding).unwrap();
    let script = Arc::new(Script::default());
    let file = json!({"file_path":format!("{}/src/app.py",root.display())}).to_string();
    script.reply("r1", "", &[("toolu_01", "Read", &file)]);
    script.reply(
        "r2",
        "",
        &[(
            "toolu_02",
            "Skill",
            r#"{"skill":"local-review","args":"widget"}"#,
        )],
    );
    script.reply("r3", "", &[("toolu_03", "Read", &file)]);
    script.reply("r4", "Done.", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
    assert_eq!(
        chats
            .drive("chat", run, input("input", "Review app.py"))
            .unwrap(),
        Finish::Done
    );
    let bodies = bodies(&script, &binding);
    let mut reference = sessions();
    fn resolve(value: &mut Value, root: &str) {
        match value {
            Value::String(s) => {
                *s = s
                    .replace('\\', std::path::MAIN_SEPARATOR_STR)
                    .replace("{root}", root)
            }
            Value::Array(a) => a.iter_mut().for_each(|v| resolve(v, root)),
            Value::Object(o) => o.values_mut().for_each(|v| resolve(v, root)),
            _ => {}
        }
    }
    resolve(&mut reference, &root.display().to_string());
    let opening = &bodies[0];
    assert_eq!(
        opening["messages"][0]["content"][0]["text"],
        reference["root_note"]
    );
    assert!(opening.to_string().contains("Review a component"));
    assert!(!opening.to_string().contains("Check tests for"));
    assert!(
        opening["tools"]
            .as_array()
            .unwrap()
            .contains(&reference["skill_tool"])
    );
    for (body, key) in [(&bodies[1], "nested"), (&bodies[2], "skill")] {
        let want = reference[key].as_array().unwrap();
        let messages = body["messages"].as_array().unwrap();
        compare::requests(want, &messages[messages.len() - want.len()..]);
    }
    assert_eq!(
        bodies[3]
            .to_string()
            .matches("Use the nested rules.")
            .count(),
        1
    );
}

#[test]
fn a_chat_reconstructs_its_settings_and_workspace_from_the_log() {
    let workspace = tempdir().unwrap();
    let chats = support::chats();
    let mut binding = support::binding(workspace.path());
    binding.config = binding.config.with_reasoning("high".into()).unwrap();
    chats.create("chat", &binding).unwrap();
    assert_eq!(chats.binding("chat").unwrap(), binding);
    assert_eq!(
        chats.list().unwrap(),
        (vec![("chat".to_owned(), binding)], 0)
    );
    assert_eq!(
        chats.binding("missing").unwrap_err().to_string(),
        "unknown chat"
    );
    assert_eq!(chats.sidebar_rows().unwrap().0[0].2, "");
    assert!(!chats.resumable("chat").unwrap());
}

/// Until December 17, 2026 a chat kept its settings as attributes.
#[test]
fn a_chat_from_an_older_version_leaves_the_rest_readable() {
    let workspace = tempdir().unwrap();
    let chats = support::chats();
    let attributes = json!({
        "provider": "claude-code",
        "model": "claude-opus-5-5",
        "workspace": workspace.path(),
        "connection": "default",
    });
    let engine = chats.engine();
    let kept = |id| engine.chat(id).unwrap().attributes;
    engine
        .create_chat(
            "old",
            Default::default(),
            attributes.as_object().unwrap().clone(),
        )
        .unwrap();
    let binding = support::binding(workspace.path());
    chats.create("new", &binding).unwrap();
    assert_eq!(
        chats.list().unwrap(),
        (vec![("new".to_owned(), binding)], 1)
    );
    #[cfg(feature = "desktop")]
    {
        engine
            .send("new", "first", "the opening", Value::Null)
            .unwrap();
        engine
            .send("new", "second", "the latest", Value::Null)
            .unwrap();
        let (rows, unreadable) = chats.sidebar_rows().unwrap();
        assert_eq!((rows.len(), unreadable), (1, 1));
        let (chat, path, title) = &rows[0];
        assert_eq!(chat.id, "new");
        // A runner can name its temporary folder by a short alias.
        assert_eq!(path, &runtime::workspace::plain(workspace.path()));
        assert_eq!(title, "the opening");
    }
    assert_eq!(Value::Object(kept("old")), attributes);
    assert_eq!(super::unreadable(0), None);
    assert!(super::unreadable(1).unwrap().starts_with("1 chat from"));
    assert!(super::unreadable(2).unwrap().starts_with("2 chats from"));
}

#[test]
fn a_run_streams_output_runs_tools_and_gives_the_agent_plain_text() {
    let workspace = tempdir().unwrap();
    let root = workspace.path().canonicalize().unwrap();
    fs::write(root.join("notes.md"), "hello").unwrap();
    let chats = support::chats();
    let binding = support::binding(&root);
    chats.create("chat", &binding).unwrap();
    let script = Arc::new(Script::default());
    script.reply("r1", "Looking.", &[("c1", "Glob", r#"{"pattern":"*"}"#)]);
    script.reply("r2", "There is one file.", &[]);
    let seen = Arc::new(Seen::default());
    let run = support::run(&binding, &script, &seen, false);
    let finish = chats.drive("chat", run, input("input", "What is here?"));
    assert_eq!(finish.unwrap(), Finish::Done);

    let requests = script.requests();
    assert_eq!(requests.len(), 2);
    let (first, options) = &requests[0];
    // The chat opens with Claude Code's environment block, then the prompt.
    let [ModelItem::Developer(_), prompt] = first.as_slice() else {
        panic!("{first:?}")
    };
    assert!(texts(first)[0].starts_with("# Environment\n"));
    assert_eq!(prompt, &ModelItem::user("What is here?"));
    assert!(
        options
            .instructions
            .as_deref()
            .unwrap()
            .starts_with(&syzygy_harness::claude_code::instructions(&root))
    );
    let names: Vec<_> = options.tools[0]
        .tools
        .iter()
        .map(|tool| serde_json::to_value(tool).unwrap()["name"].clone())
        .collect();
    assert!(options.tools[0].top_level());
    assert_eq!(
        names,
        [
            json!("Bash"),
            json!("CronCreate"),
            json!("CronDelete"),
            json!("CronList"),
            json!("WebFetch"),
            json!("WebSearch"),
            json!("Monitor"),
            json!("TaskStop"),
            json!("Read"),
            json!("Write"),
            json!("Edit"),
            json!("EnterWorktree"),
            json!("ExitWorktree"),
            json!("Glob"),
            json!("Grep"),
            json!("ReportFindings"),
            json!("ToolSearch"),
            json!("inspect_image"),
            json!("ask_operator")
        ]
    );
    let ModelItem::Assistant { reply, results } = &requests[1].0[2] else {
        panic!("the call and its result were not grouped");
    };
    assert_eq!(reply.calls[0].namespace, None);
    assert_eq!(
        results,
        &[ToolResult {
            call_id: "c1".into(),
            output: ToolOutput::text("notes.md"),
        }]
    );
    assert_eq!(seen.text(), "Looking.There is one file.");
    let ids = seen.ids();
    assert!(ids.starts_with(&["input".to_owned()]), "{ids:?}");
    assert!(ids.contains(&"call:c1".to_owned()) && ids.contains(&"result:c1".to_owned()));
    assert_eq!(chats.sidebar_rows().unwrap().0[0].2, "What is here?");
    assert!(!chats.resumable("chat").unwrap());
}

#[test]
fn a_chat_that_outgrows_its_model_is_summarized_and_continues() {
    let workspace = tempdir().unwrap();
    let chats = support::chats();
    let binding = support::binding(workspace.path());
    chats.create("chat", &binding).unwrap();
    let script = Arc::new(Script::default());
    script.reply("r1", "Read the first half.", &[]);
    script.then(vec![Step::Refuse(
        ProviderError::transient("temporary overload").with_status(503),
    )]);
    script.reply("r2", "The first half says yes.", &[]);
    script.reply("r3", "Read both halves.", &[]);
    let seen = Arc::new(Seen::default());
    // Each half fits a Claude model alone; both together do not.
    for half in ["first", "second"] {
        let run = support::run(&binding, &script, &seen, false);
        let text = format!("{half} {}", "x".repeat(1_500_000));
        assert_eq!(
            chats.drive("chat", run, input(half, &text)).unwrap(),
            Finish::Done
        );
    }

    let requests = script.requests();
    assert_eq!(requests.len(), 4);
    assert!(requests[1].1.summarizing && requests[2].1.summarizing);
    for (_, options) in &requests[1..=2] {
        assert_eq!(
            options.tool_choice,
            runtime::contracts::model::ToolChoice::None
        );
    }
    assert_eq!(requests[1].0, requests[2].0);
    assert_eq!(requests[1].1.tools, requests[2].1.tools);
    let summary = texts(&requests[2].0);
    assert_eq!(
        summary.last().unwrap(),
        sessions()["summary"].as_str().unwrap()
    );
    assert!(summary.iter().any(|s| s.starts_with("first x")));
    assert!(!summary.iter().any(|s| s.starts_with("second x")));
    assert!(requests[1].1.summarizing);
    assert_eq!(requests[1].1.tools, requests[0].1.tools);
    assert_eq!(requests[1].1.instructions, requests[0].1.instructions);
    // The summary replaces the first half; the harness context stays, and a
    // notice of the context's use may follow.
    let resumed = texts(&requests[3].0);
    let [summary, environment, second, ..] = &resumed[..] else {
        panic!("{} items", resumed.len());
    };
    assert!(summary.contains("Summary:\nThe first half says yes."));
    let path = summary
        .split_once("read the full transcript at: ")
        .unwrap()
        .1
        .lines()
        .next()
        .unwrap();
    let file = fs::read_to_string(path).unwrap();
    assert!(file.contains("first x") && !file.contains("second x"));
    assert!(summary.contains("Resume directly"));
    assert!(environment.contains("# Environment"));
    assert!(second.starts_with("second x"));
}

#[test]
fn claude_autonomous_runs_commands_edits_and_fetch_without_prompting() {
    use crate::settings::{Edit, plan};
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = support::home(&root);
    let chats = support::chats_with(&home);
    let mut binding = support::binding(&root);
    let tools = ["fetch_url"].into_iter().map(str::to_owned).collect();
    binding.config = binding.config.with_tools(tools).unwrap();
    chats.create("chat", &binding).unwrap();
    let script = Arc::new(Script::default());
    script.reply("old", "Ready.", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
    chats.drive("chat", run, input("start", "Hello")).unwrap();
    plan(
        &chats,
        &home,
        "chat",
        vec![Edit::Permissions(PermissionMode::Autonomous)],
    )
    .unwrap()
    .unwrap()
    .save(&chats, "chat")
    .unwrap();
    let binding = chats.binding("chat").unwrap();
    let write = json!({"file_path": root.join("edited"), "content": "saved"}).to_string();
    // Local addresses are blocked after checking approval. No external request.
    script.reply(
        "tools",
        "",
        &[
            (
                "cmd",
                "Bash",
                r#"{"command":"printf shell-ran > from-bash"}"#,
            ),
            ("edit", "Write", &write),
            ("fetch", "fetch_url", r#"{"url":"http://127.0.0.1/"}"#),
        ],
    );
    script.reply("done", "Done.", &[]);
    let (tx, prompts) = mpsc::channel();
    let run = Run::new(
        &binding,
        script.clone(),
        |_| {},
        move |_, action| {
            tx.send(action.kind()).unwrap();
            Ok(false)
        },
        |_| {},
    )
    .unwrap();
    assert_eq!(
        chats
            .drive("chat", run, input("test", "Check tools"))
            .unwrap(),
        Finish::Done
    );
    assert!(prompts.try_recv().is_err());
    assert_eq!(fs::read_to_string(root.join("edited")).unwrap(), "saved");
    let results = chats
        .events("chat", 0)
        .unwrap()
        .into_iter()
        .filter_map(|event| match event.fact {
            Fact::CallResult(result) => Some(display_result(&result.message)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        results
            .iter()
            .any(|result| result.contains("public destination")),
        "{results:?}"
    );
    assert_eq!(
        fs::read_to_string(root.join("from-bash")).unwrap(),
        "shell-ran"
    );
}

#[test]
fn a_permission_switch_keeps_the_live_reply_and_applies_to_its_tools() {
    use crate::settings::{Edit, plan};
    for (before, after, allowed) in [
        (PermissionMode::Ask, PermissionMode::Autonomous, true),
        (PermissionMode::Autonomous, PermissionMode::ReadOnly, false),
    ] {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = support::home(&root);
        let chats = support::chats_with(&home);
        let mut binding = support::binding(&root);
        binding.config = binding.config.with_permissions(before).unwrap();
        binding.facts.permissions = before;
        chats.create("chat", &binding).unwrap();
        let script = Arc::new(Script::default());
        let gate = Gate::new();
        let file = root.join("approval-probe");
        let write = json!({"file_path":file, "content":"once"}).to_string();
        script.then(vec![
            Step::Text("Working"),
            Step::Gate(gate.clone()),
            Step::Complete(support::reply(
                "first",
                "Working",
                &[("one", "Write", &write)],
            )),
        ]);
        script.reply("done", "Finished.", &[]);
        let run = Run::new(
            &binding,
            script.clone(),
            |_| {},
            |_, _| panic!("unexpected approval"),
            |_| {},
        )
        .unwrap();
        thread::scope(|scope| {
            let drive = scope.spawn(|| chats.drive("chat", run, input("start", "Prepare file.")));
            gate.reached();
            plan(&chats, &home, "chat", vec![Edit::Permissions(after)])
                .unwrap()
                .unwrap()
                .save(&chats, "chat")
                .unwrap();
            gate.open();
            assert_eq!(drive.join().unwrap().unwrap(), Finish::Done);
        });
        assert_eq!(file.exists(), allowed);
        let events = chats.events("chat", 0).unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e.fact, Fact::CallStarted(_)))
                .count(),
            1
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(&e.fact, Fact::RequestEnded(end) if end.reason.is_some()))
        );
        let requests = bodies(&script, &binding);
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["tools"], requests[1]["tools"]);
        let messages = requests[1]["messages"].as_array().unwrap();
        let bypass = include_str!("../../../definitions/harness/claude_code/bypass.md").trim_end();
        if allowed {
            assert_eq!(
                messages[messages.len() - 2]["content"][0]["type"],
                "tool_result"
            );
            assert_eq!(
                messages.last().unwrap(),
                &json!({"role":"system","content":[{"type":"text","text":bypass,"cache_control":{"type":"ephemeral"}}]})
            );
        } else {
            assert!(
                requests[0]
                    .to_string()
                    .contains("While bypass permissions mode is active:")
            );
            assert_eq!(
                messages.last().unwrap()["content"][0]["type"],
                "tool_result"
            );
        }
    }
}

#[test]
fn live_agent_change_finishes_claimed_work_and_discards_stale_calls() {
    change_during_a_tool_batch(true);
}

#[test]
fn live_permission_change_keeps_unstarted_calls_and_checks_them_under_the_new_policy() {
    change_during_a_tool_batch(false);
}

fn change_during_a_tool_batch(replace_agent: bool) {
    use crate::settings::{Edit, plan};
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = support::home(&root);
    let chats = support::chats_with(&home);
    let binding = support::binding(&root);
    chats.create("chat", &binding).unwrap();
    let script = Arc::new(Script::default());
    let write = |name: &str| json!({"file_path":root.join(name), "content":name}).to_string();
    script.reply(
        "first",
        "",
        &[
            ("started", "Write", &write("one")),
            ("stale", "Write", &write("two")),
        ],
    );
    script.reply("new", "", &[("fresh", "Write", &write("three"))]);
    script.reply("done", "All done.", &[]);
    let (tx, rx) = mpsc::channel();
    let run = Run::new(
        &binding,
        script.clone(),
        |_| {},
        move |owner, _| {
            assert_eq!(owner, "chat");
            let (answer, pending) = mpsc::channel();
            tx.send(answer).unwrap();
            Ok(pending
                .recv_timeout(Duration::from_secs(5))
                .expect("unexpected approval"))
        },
        |_| {},
    )
    .unwrap();
    thread::scope(|scope| {
        let driving = scope.spawn(|| chats.drive("chat", run, input("prompt", "Write.")));
        let approval = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let edit = if replace_agent {
            let agent = syzygy_app_definitions::agents::Agent::plain("claude", "claude-scripted");
            Edit::Agent(Box::new(agent.definition(Some("replacement")).unwrap()))
        } else {
            Edit::Permissions(PermissionMode::Autonomous)
        };
        plan(&chats, &home, "chat", vec![edit])
            .unwrap()
            .unwrap()
            .save(&chats, "chat")
            .unwrap();
        approval.send(true).unwrap();
        assert_eq!(driving.join().unwrap().unwrap(), Finish::Done);
    });
    assert_eq!(fs::read_to_string(root.join("one")).unwrap(), "one");
    if replace_agent {
        assert!(!root.join("two").exists());
        assert_eq!(
            chats.settings("chat").unwrap().config.spec().name,
            "replacement"
        );
    } else {
        assert_eq!(fs::read_to_string(root.join("two")).unwrap(), "two");
    }
    assert_eq!(fs::read_to_string(root.join("three")).unwrap(), "three");
    assert_eq!(script.requests().len(), 3);
}

#[test]
fn operator_input_steers_the_running_turn() {
    let workspace = tempdir().unwrap();
    let chats = Arc::new(support::chats());
    let binding = support::binding(workspace.path());
    chats.create("chat", &binding).unwrap();
    let script = Arc::new(Script::default());
    let gate = Gate::new();
    script.then(vec![
        Step::Text("Partial "),
        Step::Gate(Arc::clone(&gate)),
        Step::Text("answer"),
        Step::Complete(support::reply("r1", "Partial answer", &[])),
    ]);
    script.reply("r2", "Answering both.", &[]);
    let seen = Arc::new(Seen::default());
    let run = support::run(&binding, &script, &seen, false);
    let driving = {
        let chats = Arc::clone(&chats);
        thread::spawn(move || chats.drive("chat", run, input("first", "First question")))
    };
    gate.reached();
    chats
        .engine()
        .send("chat", "second", "Actually, this", Value::Null)
        .unwrap();
    gate.open();
    assert_eq!(driving.join().unwrap().unwrap(), Finish::Done);

    let requests = script.requests();
    assert_eq!(requests.len(), 2);
    // After the harness's environment block.
    let seen_second = texts(&requests[1].0[1..]);
    assert_eq!(seen_second.len(), 3, "{seen_second:?}");
    assert_eq!(seen_second[0], "First question");
    assert!(seen_second[1].ends_with("Partial answer:\nPartial answer"));
    assert_eq!(seen_second[2], "Actually, this");
    let messages = chats.engine().messages("chat", Window::default()).unwrap();
    let last = messages.last().unwrap();
    assert_eq!(last.message.content().text(), "Answering both.");
}

#[test]
fn stopping_a_long_rate_limit_wait_does_not_send_another_request() {
    use runtime::contracts::model::ErrorKind;
    let workspace = tempdir().unwrap();
    let chats = Arc::new(support::chats());
    let binding = support::binding(workspace.path());
    chats.create("chat", &binding).unwrap();
    let script = Arc::new(Script::default());
    let error = ProviderError::new(
        ErrorKind::Transient {
            retry_after: Some(Duration::from_secs(7784)),
        },
        "Rate limited",
    )
    .with_status(429);
    script.then(vec![Step::Refuse(error)]);
    let run = support::run(&binding, &script, &Arc::default(), false);
    let mut watch = chats.engine().watch().unwrap();
    let (finished, done) = mpsc::channel();
    let driver = chats.clone();
    thread::spawn(move || {
        let result = driver.drive("chat", run, input("first", "Question"));
        let _ = finished.send(result);
    });
    let deadline = Instant::now() + Duration::from_secs(8);
    while chats.continues_at("chat").unwrap().is_none() {
        assert!(Instant::now() < deadline, "retry never scheduled");
        watch.wait(Duration::from_millis(50)).unwrap();
    }
    chats.stop("chat").unwrap();
    assert_eq!(
        done.recv_timeout(Duration::from_secs(8)).unwrap().unwrap(),
        Finish::Done
    );
    assert_eq!(script.requests().len(), 1);
    assert!(chats.continues_at("chat").unwrap().is_none());
}

#[test]
fn a_stop_ends_the_run_and_keeps_what_streamed() {
    let workspace = tempdir().unwrap();
    let chats = Arc::new(support::chats());
    let binding = support::binding(workspace.path());
    chats.create("chat", &binding).unwrap();
    let script = Arc::new(Script::default());
    let gate = Gate::new();
    script.then(vec![
        Step::Text("Working"),
        Step::Gate(Arc::clone(&gate)),
        Step::Complete(support::reply("r1", "Working on it", &[])),
    ]);
    let seen = Arc::new(Seen::default());
    let run = support::run(&binding, &script, &seen, false);
    let driving = {
        let chats = Arc::clone(&chats);
        thread::spawn(move || chats.drive("chat", run, input("first", "Do a long thing")))
    };
    gate.reached();
    chats
        .engine()
        .control("chat", Control::new(Action::Stop))
        .unwrap();
    gate.open();
    assert_eq!(driving.join().unwrap().unwrap(), Finish::Done);
    let messages = chats.engine().messages("chat", Window::default()).unwrap();
    let sealed = messages.last().unwrap();
    assert!(sealed.interrupted());
    assert_eq!(sealed.result("stopped"), Some(&Value::Bool(true)));
    assert!(!chats.resumable("chat").unwrap());
    assert_eq!(script.requests().len(), 1);
}

#[test]
fn a_run_a_stopped_process_cut_off_is_sealed_when_the_chat_runs_again() {
    let workspace = tempdir().unwrap();
    let chats = support::chats();
    let binding = support::binding(workspace.path());
    chats.create("chat", &binding).unwrap();
    let script = Arc::new(Script::default());
    script.then(vec![Step::Text("Half an ans"), Step::Panic]);
    let seen = Arc::new(Seen::default());
    let run = support::run(&binding, &script, &seen, false);
    let crashed = catch_unwind(AssertUnwindSafe(|| {
        chats.drive("chat", run, input("first", "Question"))
    }));
    assert!(crashed.is_err());
    assert!(chats.resumable("chat").unwrap());

    let run = support::run(&binding, &script, &seen, false);
    assert_eq!(chats.drive("chat", run, None).unwrap(), Finish::Done);
    assert_eq!(script.requests().len(), 1, "the request is never repeated");
    let messages = chats.engine().messages("chat", Window::default()).unwrap();
    let sealed = messages.iter().find(|message| message.outgoing()).unwrap();
    assert!(sealed.interrupted());
    assert_eq!(sealed.message.content().text(), "Half an ans");
    assert!(!chats.resumable("chat").unwrap());
}

#[test]
fn failures_automatic_retry_cannot_fix_end_the_run() {
    let workspace = tempdir().unwrap();
    let chats = support::chats();
    let binding = support::binding(workspace.path());
    chats.create("chat", &binding).unwrap();
    let script = Arc::new(Script::default());
    let seen = Arc::new(Seen::default());
    script.then(vec![Step::Refuse(ProviderError::invalid(
        "unsupported request",
    ))]);
    let run = support::run(&binding, &script, &seen, false);
    assert_eq!(
        chats.drive("chat", run, input("first", "Hello")).unwrap(),
        Finish::Blocked("unsupported request".into())
    );
    assert!(!chats.resumable("chat").unwrap());

    script.then(vec![Step::Refuse(
        ProviderError::invalid("bad request").with_status(400),
    )]);
    let run = support::run(&binding, &script, &seen, false);
    let blocked = chats.drive("chat", run, input("second", "Try again"));
    assert_eq!(
        blocked.unwrap(),
        Finish::Blocked("bad request (HTTP 400)".into())
    );
    assert_eq!(
        chats.blocked("chat").unwrap().as_deref(),
        Some("bad request (HTTP 400)")
    );
    assert!(!chats.resumable("chat").unwrap());
}

#[test]
fn a_filtered_answer_waits_for_fresh_input() {
    let workspace = tempdir().unwrap();
    let chats = support::chats();
    let binding = support::binding(workspace.path());
    chats.create("chat", &binding).unwrap();
    let script = Arc::new(Script::default());
    let seen = Arc::new(Seen::default());
    script.then(vec![Step::Refuse(ProviderError::filtered(
        "Generation withheld.",
    ))]);
    let run = support::run(&binding, &script, &seen, false);
    let Finish::Blocked(reason) = chats.drive("chat", run, input("first", "Hello")).unwrap() else {
        panic!("the filtered answer should have blocked the chat");
    };
    assert!(reason.contains("filtered"));
    assert_eq!(chats.blocked("chat").unwrap(), Some(reason));
    assert!(!chats.resumable("chat").unwrap());
    assert!(chats.continues_at("chat").unwrap().is_none());
    script.reply("r2", "Done.", &[]);
    let run = support::run(&binding, &script, &seen, false);
    assert_eq!(
        chats
            .drive("chat", run, input("second", "New question"))
            .unwrap(),
        Finish::Done
    );
    assert_eq!(script.requests().len(), 2);
}

#[test]
fn a_background_command_that_outlives_the_turn_starts_the_chat_again() {
    let workspace = tempdir().unwrap();
    let root = workspace.path().canonicalize().unwrap();
    let chats = support::chats();
    let binding = support::binding(&root);
    chats.create("chat", &binding).unwrap();
    chats.create("other", &binding).unwrap();
    let script = Arc::new(Script::default());
    let command = json!({
        "command": "until [ -e go ]; do sleep 0.05; done; echo done",
        "run_in_background": true, "description": "Wait for go",
    });
    script.reply("r1", "", &[("c1", "Bash", &command.to_string())]);
    script.reply("r2", "I'll tell you when it ends.", &[]);
    script.reply("r3", "It ended.", &[]);
    let drive = |input| {
        let run = support::run(&binding, &script, &Arc::default(), true);
        assert_eq!(chats.drive("chat", run, input).unwrap(), Finish::Done);
    };
    drive(input("first", "Run it"));
    assert_eq!(script.requests().len(), 2);
    assert!(!chats.wake("chat").unwrap());

    std::fs::write(root.join("go"), "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !chats.resumable("chat").unwrap() {
        assert!(Instant::now() < deadline, "the end never woke the chat");
        std::thread::sleep(Duration::from_millis(20));
    }
    // Another process that runs the chat answers the news itself.
    let elsewhere = chats.claim_driver("chat").unwrap().unwrap();
    assert!(!chats.wake("chat").unwrap());
    drop(elsewhere);
    assert!(chats.wake("chat").unwrap());
    assert!(!chats.wake("chat").unwrap(), "each arrival starts it once");

    drive(None);
    let requests = script.requests();
    assert_eq!(requests.len(), 3);
    assert!(matches!(requests[2].0.last(), Some(ModelItem::User(_))));
    let news = texts(&requests[2].0);
    let news = news.last().unwrap();
    assert!(
        news.contains("<task-notification>") && news.contains("succeeded"),
        "{news}"
    );
    assert!(!chats.resumable("chat").unwrap() && !chats.wake("chat").unwrap());
    assert!(chats.drove("chat") && !chats.drove("other"));
}

#[test]
fn a_monitor_event_starts_the_idle_chat_with_a_user_turn() {
    let workspace = tempdir().unwrap();
    let root = workspace.path().canonicalize().unwrap();
    let chats = support::chats();
    let binding = support::binding(&root);
    chats.create("chat", &binding).unwrap();
    let script = Arc::new(Script::default());
    let command = json!({
        "command": "until [ -e go ]; do sleep 0.05; done; echo build is ready; sleep 2",
        "description": "Build", "timeout_ms": 60000,
    });
    script.reply("r1", "", &[("c1", "Monitor", &command.to_string())]);
    script.reply("r2", "Watching.", &[]);
    script.reply("r3", "The build is ready.", &[]);
    script.reply("r4", "The monitor ended.", &[]);
    let drive = |input| {
        let run = support::run(&binding, &script, &Arc::default(), true);
        assert_eq!(chats.drive("chat", run, input).unwrap(), Finish::Done);
    };
    drive(input("first", "Watch the build"));
    assert_eq!(script.requests().len(), 2);
    std::fs::write(root.join("go"), "").unwrap();
    for (n, news) in [(3, "build is ready"), (4, "succeeded")] {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !chats.wake("chat").unwrap() {
            assert!(Instant::now() < deadline, "no {news}");
            std::thread::sleep(Duration::from_millis(20));
        }
        drive(None);
        let requests = script.requests();
        assert_eq!(requests.len(), n);
        let asked = &requests[n - 1].0;
        assert!(
            matches!(asked.last(), Some(ModelItem::User(_))),
            "{asked:?}"
        );
        assert!(texts(asked).last().unwrap().contains(news), "{asked:?}");
    }
    assert!(!chats.resumable("chat").unwrap());
}

#[test]
fn ready_work_continues_across_multiple_slices_without_operator_or_model_notices() {
    let workspace = tempdir().unwrap();
    let root = workspace.path().canonicalize().unwrap();
    let chats = support::chats();
    let binding = support::binding(&root);
    chats.create("chat", &binding).unwrap();
    let script = Arc::new(Script::default());
    let slice = Settings::default().max_iterations;
    let calls = slice * 2 + 1;
    for n in 0..calls {
        let id = format!("c{n}");
        script.then(vec![Step::Complete(support::reply(
            &format!("r{n}"),
            "",
            &[(&id, "Glob", r#"{"pattern":"*"}"#)],
        ))]);
    }
    script.reply("last", "Done", &[]);
    let (tx, events) = mpsc::channel();
    let run = Run::new(
        &binding,
        script.clone(),
        |_| {},
        |_, _| Ok(false),
        move |event| match event.fact {
            Fact::CallResult(_) => tx.send((true, Instant::now())).unwrap(),
            Fact::RequestStarted(_) => tx.send((false, Instant::now())).unwrap(),
            _ => {}
        },
    )
    .unwrap();
    let finish = chats.drive("chat", run, input("first", "Keep listing"));
    assert_eq!(finish.unwrap(), Finish::Done);
    let requests = script.requests();
    assert_eq!(requests.len(), calls + 1);
    assert!(
        !texts(&requests.last().unwrap().0)
            .iter()
            .any(|t| t.contains("Execution slice finished"))
    );
    assert!(!chats.resumable("chat").unwrap());
    let mut times = events.try_iter();
    assert!(!times.next().unwrap().0);
    let mut boundaries = Vec::new();
    let mut ordinary = Vec::new();
    for i in 1..=calls {
        let (result, ready) = times.next().unwrap();
        let (call, started) = times.next().unwrap();
        assert!(result && !call);
        if i % slice == 0 {
            boundaries.push(started.duration_since(ready));
        } else {
            ordinary.push(started.duration_since(ready));
        }
    }
    ordinary.sort_unstable();
    println!(
        "In-memory tool result to request, ordinary median {:?}, across yields {boundaries:?}",
        ordinary[ordinary.len() / 2]
    );
}

#[test]
fn the_agent_reads_a_tool_result_as_what_the_tool_reported() {
    let answers = ToolCorrelation {
        request_message_id: "reply:3".into(),
        request_id: "c1".into(),
        tool_name: "read".into(),
    };
    let result = |fields: Value| {
        let Value::Object(fields) = fields else {
            unreachable!()
        };
        MessageContent::new(
            "read result",
            "tool",
            Some(answers.clone()),
            Some(fields),
            Vec::new(),
        )
        .unwrap()
    };
    let long = "x".repeat(600);
    let output = tool_output(&result(json!({"ok": true, "text": long})));
    assert_eq!(output, long);
    let failed = result(
        json!({"ok": false, "failure": {"message": "file changed", "certainty": "observed_failure"}}),
    );
    assert_eq!(tool_output(&failed), "file changed");
    let unknown = result(
        json!({"ok": false, "failure": {"message": "cut off", "certainty": "unknown_outcome"}}),
    );
    assert_eq!(
        tool_output(&unknown),
        format!("cut off{}", text::UNKNOWN_OUTCOME)
    );
    let operator = MessageContent::new("Hello", "operator", None, None, Vec::new()).unwrap();
    let message = SessionMessage::new(
        "input",
        runtime::contracts::MessageDirection::Incoming,
        Arc::new(operator),
        0,
    )
    .unwrap();
    assert_eq!(render(&message), "Hello");
}

const TASK: &str =
    r#"{"description":"Count files","prompt":"Count the files.","subagent_type":"helper"}"#;

#[test]
fn a_delegate_works_in_its_own_chat_and_its_report_continues_the_turn() {
    let directory = tempdir().unwrap();
    // It may not do more than the chat that asked.
    let (chats, binding) = delegating(directory.path(), "autonomous");
    let script = Arc::new(Script::default());
    script.reply("r1", "I'll ask.", &[("c1", "Agent", TASK)]);
    let gate = Gate::new();
    script.then(vec![
        Step::WaitFor(gate.clone()),
        Step::Release(gate.clone()),
        Step::Complete(support::reply("r2", "Waiting for the count.", &[])),
    ]);
    let mut reply = support::reply("r3", "Four files.", &[]);
    reply.usage = Some(Box::new(runtime::contracts::model::TokenUsage {
        input_tokens: Some(10),
        output_tokens: Some(5),
        ..Default::default()
    }));
    script.child(vec![
        Step::Gate(gate),
        Step::Text("Four files."),
        Step::Complete(reply),
    ]);
    script.reply("r4", "There are four files.", &[]);
    let seen = Arc::new(Seen::default());
    let run = support::run(&binding, &script, &seen, false);
    let finish = chats.drive("chat", run, input("input", "How many files?"));
    assert_eq!(finish.unwrap(), Finish::Done);

    let requests = script.requests();
    assert_eq!(requests.len(), 4);
    let task = texts(
        &requests
            .iter()
            .find(|r| {
                r.1.instructions
                    .as_deref()
                    .is_some_and(|s| s.contains("Report in one line."))
            })
            .unwrap()
            .0,
    );
    assert!(task.contains(&"Count the files.".to_owned()), "{task:?}");
    assert!(!task.contains(&"How many files?".to_owned()));
    let report = texts(&requests[3].0).join("\n");
    assert!(
        report.contains("<summary>Agent \"Count files\" finished</summary>"),
        "{report}"
    );
    assert!(report.contains("Four files."), "{report}");
    assert!(report.contains("<tool-use-id>c1</tool-use-id>"));
    // Only the chat's own words reach its window.
    assert!(!seen.text().contains("Four files."));

    let agents = chats.engine().agents("chat").unwrap();
    let [helper] = agents.as_slice() else {
        panic!("{} agents", agents.len());
    };
    let settings = chats.settings(helper.id()).unwrap();
    assert_eq!(settings.facts.permissions, PermissionMode::Ask);
    let output = report
        .split_once("<output-file>")
        .unwrap()
        .1
        .split_once("</output-file>")
        .unwrap()
        .0;
    let elapsed = report
        .split_once("<duration_ms>")
        .unwrap()
        .1
        .split_once("</duration_ms>")
        .unwrap()
        .0;
    let expected = sessions();
    let receipt = expected["background"][1]["content"][0]["content"][0]["text"]
        .as_str()
        .unwrap()
        .replace("{agent}", helper.id())
        .replace("{output}", output);
    let note = expected["notification"][0]["content"][0]["text"]
        .as_str()
        .unwrap()
        .replace("{agent}", helper.id())
        .replace("{output}", output)
        .replace("{elapsed}", elapsed)
        .replace("toolu_01", "c1")
        .replace("Done.", "Four files.");
    let wire = bodies(&script, &binding);
    assert!(wire.iter().any(|b| {
        b["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["content"][0]["content"][0]["text"] == receipt)
    }));
    assert!(texts(&requests[3].0).contains(&note), "{report}");
    assert!(!chats.resumable("chat").unwrap());
}

#[test]
fn progress_reminders_count_silent_batches_across_retries_and_reset_after_visible_text() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("a"), "example").unwrap();
    let chats = support::chats();
    let binding = support::binding(dir.path());
    chats.create("chat", &binding).unwrap();
    let script = Arc::new(Script::default());
    // The first 11 replies reproduce the 47-call trace, including a retry
    // after batch 3. Continue past the final reminder and a visible update.
    let sizes = [3, 3, 6, 5, 5, 4, 4, 4, 5, 4, 4];
    for i in 1..=27 {
        let ids = (0..sizes.get(i - 1).copied().unwrap_or(1))
            .map(|j| format!("c{i}_{j}"))
            .collect::<Vec<_>>();
        let calls = ids
            .iter()
            .map(|id| (id.as_str(), "Read", r#"{"file_path":"a"}"#))
            .collect::<Vec<_>>();
        script.reply(
            &format!("r{i}"),
            if i == 22 { "Working on it." } else { "" },
            &calls,
        );
        if i == 3 {
            script.then(vec![Step::Refuse(
                ProviderError::transient("temporary overload").with_status(503),
            )]);
            script.then(vec![
                Step::Text("Incomplete"),
                Step::Refuse(ProviderError::disconnected("connection lost")),
            ]);
        }
    }
    script.reply("end", "Done.", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
    assert_eq!(
        chats
            .drive("chat", run, input("input", "Read the file"))
            .unwrap(),
        Finish::Done
    );
    let progress = sessions()["progress"].as_str().unwrap().to_owned();
    let requests = bodies(&script, &binding);
    assert_eq!(requests.len(), 30);
    for attempt in &requests[4..=5] {
        assert!(
            attempt["messages"] == requests[3]["messages"],
            "retry changed Claude's input"
        );
    }
    for (index, body) in requests.iter().enumerate() {
        let completed = if index <= 3 {
            index
        } else {
            (index - 2).max(3)
        };
        let notes = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| {
                m["role"] == "system"
                    && (m["content"] == progress || m["content"][0]["text"] == progress)
            })
            .count();
        let expected = [5, 10, 15, 27]
            .into_iter()
            .filter(|n| *n <= completed)
            .count();
        assert_eq!(notes, expected, "after batch {completed}");
    }
}

#[test]
fn restricted_catalog_loads_in_selection_order_and_schedules_only_for_its_chat() {
    let dir = tempdir().unwrap();
    let (chats, binding) = delegating(dir.path(), "ask");
    let script = Arc::new(Script::default());
    let reference = restricted();
    let query = "select:SendMessage,TaskStop,Monitor,EnterWorktree,ExitWorktree,CronCreate,CronList,CronDelete,WebFetch,WebSearch";
    script.reply(
        "1",
        "",
        &[("toolu_3", "ToolSearch", &json!({"query":query}).to_string())],
    );
    script.reply(
        "2",
        "",
        &[(
            "create",
            "CronCreate",
            r#"{"cron":"30 12 * * *","prompt":"Review project.","durable":true}"#,
        )],
    );
    script.reply("3", "", &[("list", "CronList", "{}")]);
    script.reply("4", "Scheduled.", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), true);
    assert_eq!(
        chats.drive("chat", run, input("x", "Schedule")).unwrap(),
        Finish::Done
    );
    let req = bodies(&script, &binding);
    let tools = req[1]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["defer_loading"] == true && t["name"] != "DeferredToolPlaceholder")
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(tools, *reference["loaded"].as_array().unwrap());
    let results = req[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|m| {
            let c = &m["content"][0];
            (c["type"] == "tool_result").then_some(&c["content"])
        })
        .unwrap();
    assert_eq!(results, &reference["results"][2]["content"]);
    let tasks = chats.engine().schedules("chat").unwrap();
    assert_eq!(tasks.len(), 1);
    assert!(tasks[0].durable());
    assert!(chats.engine().schedules("other").unwrap().is_empty());
    assert!(
        req[3]["messages"]
            .to_string()
            .contains("Every day at 12:30 PM")
    );
    script.reply(
        "5",
        "",
        &[(
            "delete",
            "CronDelete",
            &json!({"id":tasks[0].id}).to_string(),
        )],
    );
    script.reply("6", "Cancelled", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), true);
    assert_eq!(
        chats.drive("chat", run, input("y", "Cancel")).unwrap(),
        Finish::Done
    );
    assert!(chats.engine().schedules("chat").unwrap().is_empty());
}

#[test]
fn notebook_is_neither_discoverable_nor_callable() {
    let dir = tempdir().unwrap();
    let (chats, binding) = delegating(dir.path(), "ask");
    let script = Arc::new(Script::default());
    let path = dir.path().join("t.ipynb");
    fs::write(&path, "unchanged").unwrap();
    script.reply(
        "1",
        "",
        &[(
            "toolu_1",
            "ToolSearch",
            r#"{"query":"select:NotebookEdit"}"#,
        )],
    );
    script.reply("2","",&[("toolu_2","NotebookEdit",&json!({"notebook_path":path,"edit_mode":"insert","new_source":"TEST","cell_type":"code"}).to_string())]);
    script.reply("3", "Done.", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), true);
    assert_eq!(
        chats.drive("chat", run, input("x", "Edit a cell")).unwrap(),
        Finish::Done
    );
    let requests = bodies(&script, &binding);
    let reference = restricted();
    for (i, expected) in reference["results"].as_array().unwrap()[..2]
        .iter()
        .enumerate()
    {
        let block = &requests[i + 1]["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["content"][0];
        let mut want = expected.clone();
        want["cache_control"] = json!({"type":"ephemeral"});
        assert_eq!(block, &want);
    }
    assert_eq!(fs::read_to_string(path).unwrap(), "unchanged");
}

#[test]
fn declined_or_unavailable_isolation_never_falls_back_to_the_parent() {
    let dir = tempdir().unwrap();
    fs::create_dir(dir.path().join(".git")).unwrap();
    let (chats, binding) = delegating(dir.path(), "ask");
    let script = Arc::new(Script::default());
    for mode in ["worktree", "remote"] {
        let mut args: Value = serde_json::from_str(TASK).unwrap();
        args["isolation"] = mode.into();
        script.reply(mode, "", &[(mode, "Agent", &args.to_string())]);
    }
    script.reply("end", "No changes.", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
    assert_eq!(
        chats
            .drive("chat", run, input("input", "Use isolation"))
            .unwrap(),
        Finish::Done
    );
    let requests = bodies(&script, &binding);
    assert_eq!(requests.len(), 3);
    for request in &requests[1..] {
        assert_eq!(
            request["messages"].as_array().unwrap().last().unwrap()["content"][0]["is_error"],
            true
        );
    }
    assert!(chats.engine().agents("chat").unwrap().is_empty());
    assert_eq!(
        requests[2]["messages"].as_array().unwrap().last().unwrap()["content"][0]["content"],
        "Permission to use Agent with isolation:remote has been denied."
    );
    assert!(!dir.path().join(".claude/worktrees").exists());
}

#[test]
fn concurrent_children_are_addressable_by_loaded_control_tools() {
    for stop in [false, true] {
        let dir = tempdir().unwrap();
        let (chats, binding) = delegating(dir.path(), "ask");
        let script = Arc::new(Script::default());
        let gate = Gate::new();
        script.child(vec![
            Step::Gate(gate.clone()),
            Step::Complete(support::reply("child", "Working.", &[])),
        ]);
        script.reply("r1", "", &[("a", "Agent", TASK)]);
        script.reply(
            "r2",
            "",
            &[(
                "b",
                "ToolSearch",
                r#"{"query":"select:SendMessage,TaskStop"}"#,
            )],
        );
        script.then(vec![
            Step::WaitFor(gate.clone()),
            Step::Complete(support::reply("r3", "", &[("c", "ListAgents", "{}")])),
        ]);
        script.reply("r4", "", &[("d", "TaskStop", r#"{"task_id":"chat"}"#)]);
        if stop {
            script.reply("r5", "", &[("e", "TaskStop", r#"{"task_id":"helper"}"#)]);
        } else {
            script.reply(
                "r5",
                "",
                &[(
                    "e",
                    "SendMessage",
                    r#"{"to":"helper","message":"Include hidden files."}"#,
                )],
            );
        }
        script.then(vec![
            Step::Release(gate),
            Step::Complete(support::reply("r6", "Done.", &[])),
        ]);
        if !stop {
            script.child(vec![Step::Complete(support::reply(
                "r7",
                "Four files.",
                &[],
            ))]);
            script.reply("r8", "Counted.", &[]);
        }
        let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
        assert_eq!(
            chats
                .drive("chat", run, input("input", "Count them"))
                .unwrap(),
            Finish::Done
        );
        let all = bodies(&script, &binding);
        let bodies: Vec<_> = all
            .iter()
            .filter(|b| !b["system"].to_string().contains("Report in one line."))
            .collect();
        for name in ["SendMessage", "TaskStop"] {
            let reference = restricted();
            let tool = reference["loaded"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == name)
                .unwrap();
            assert!(!bodies[0]["tools"].as_array().unwrap().contains(tool));
            assert!(bodies[2]["tools"].as_array().unwrap().contains(tool));
        }
        assert!(bodies[3]["messages"].to_string().contains("helper [agent-"));
        assert!(
            bodies[4]["messages"]
                .to_string()
                .contains("No task found with ID: chat")
        );
        if stop {
            assert!(bodies[5]["messages"].to_string().contains("cancelled"));
            assert_eq!(bodies.len(), 6);
        } else {
            assert!(
                all.iter()
                    .any(|b| b["system"].to_string().contains("Report in one line.")
                        && b["messages"].to_string().contains("Include hidden files."))
            );
        }
    }
}

#[test]
fn a_parent_can_keep_working_while_two_children_are_in_flight() {
    let dir = tempdir().unwrap();
    let (chats, binding) = delegating(dir.path(), "ask");
    let script = Arc::new(Script::default());
    let (a, b) = (Gate::new(), Gate::new());
    script.reply(
        "launch",
        "",
        &[("first", "Agent", TASK), ("second", "Agent", TASK)],
    );
    for (gate, id) in [(&a, "one"), (&b, "two")] {
        script.child(vec![
            Step::Gate(gate.clone()),
            Step::Complete(support::reply(id, id, &[])),
        ]);
    }
    // A serial dispatcher would time out before either gate could open.
    script.then(vec![
        Step::WaitFor(a.clone()),
        Step::WaitFor(b.clone()),
        Step::Release(a),
        Step::Release(b),
        Step::Complete(support::reply("parent", "Waiting", &[])),
    ]);
    script.reply("done", "Both finished.", &[]);
    script.reply("done2", "Both finished.", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
    assert_eq!(
        chats
            .drive("chat", run, input("x", "Run concurrently"))
            .unwrap(),
        Finish::Done
    );
    let tree = chats.engine().agents("chat").unwrap();
    assert_eq!(tree.len(), 2);
    let report = texts(&script.requests().last().unwrap().0).join("\n");
    for entry in tree {
        assert_eq!(
            report
                .matches(&format!("<task-id>{}</task-id>", entry.id()))
                .count(),
            1
        );
    }
}

#[test]
fn a_completed_agent_resumes_with_the_same_history_and_a_new_return() {
    let dir = tempdir().unwrap();
    let (chats, binding) = delegating(dir.path(), "ask");
    let script = Arc::new(Script::default());
    let mut args: Value = serde_json::from_str(TASK).unwrap();
    args["run_in_background"] = false.into();
    script.reply("1", "", &[("a", "Agent", &args.to_string())]);
    script.child(vec![Step::Complete(support::reply(
        "child-1",
        "Four files.",
        &[],
    ))]);
    script.reply(
        "2",
        "",
        &[("b", "ToolSearch", r#"{"query":"select:SendMessage"}"#)],
    );
    script.reply("3","",&[("c","SendMessage",r#"{"to":"helper","summary":"Count hidden files as well","message":"Also count hidden files."}"#)]);
    script.reply("4", "Waiting.", &[]);
    script.child(vec![Step::Complete(support::reply(
        "child-2",
        "Five files.",
        &[],
    ))]);
    script.reply("5", "Five in all.", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
    assert_eq!(
        chats.drive("chat", run, input("x", "Count")).unwrap(),
        Finish::Done
    );
    let tree = chats.engine().agents("chat").unwrap();
    assert_eq!(tree.len(), 1);
    let child = chats.engine().agent(tree[0].id()).unwrap();
    assert_eq!(
        chats.engine().agent("chat").unwrap().budget_spent,
        2 * (1 + child.config.delegation_budget()),
        "the follow-up uses another assignment even though the child is reused"
    );
    let requests = script.requests();
    assert_eq!(
        chats.engine().conversation(tree[0].id()).unwrap().term,
        2,
        "{:?}",
        requests.last().unwrap().0.last()
    );
    assert!(requests.iter().any(|(h, _)| {
        let t = texts(h);
        t.iter().any(|s| s == "Four files.") && t.iter().any(|s| s == "Also count hidden files.")
    }));
    let report = texts(&requests.last().unwrap().0).join("\n");
    assert!(
        report.contains("<tool-use-id>c</tool-use-id>") && report.contains("Five files."),
        "{report}"
    );
    let out = report
        .split_once("<output-file>")
        .unwrap()
        .1
        .split_once("</output-file>")
        .unwrap()
        .0;
    let transcript = fs::read_to_string(out).unwrap();
    let wire = bodies(&script, &binding);
    let text = wire
        .iter()
        .flat_map(|b| b["messages"].as_array().unwrap())
        .find_map(|m| {
            let block = &m["content"][0];
            if block["tool_use_id"] == "c" {
                block["content"][0]["text"].as_str()
            } else {
                None
            }
        })
        .unwrap();
    let actual: Value = serde_json::from_str(text).unwrap();
    let mut expected: Value = serde_json::from_str(
        restricted()["resumed"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let id = tree[0].id();
    let short = id.strip_prefix("agent-").unwrap();
    expected["message"] = format!("Resuming agent {}", &short[..7]).into();
    expected["resumedAgentId"] = id.into();
    expected["pin"] = json!({"id":id,"name":id,"ref":&short[..6]});
    assert_eq!(actual, expected);
    for line in transcript.lines() {
        let record: Value = serde_json::from_str(line).unwrap();
        assert_eq!(record["agentId"], tree[0].id());
    }
    assert!(transcript.contains("Four files.") && transcript.contains("Five files."));
    assert!(!transcript.contains("test-connection"));
}

#[test]
fn an_assigned_child_can_send_a_progress_message_to_its_parent() {
    let dir = tempdir().unwrap();
    let (chats, binding) = delegating(dir.path(), "ask");
    let script = Arc::new(Script::default());
    let mut args: Value = serde_json::from_str(TASK).unwrap();
    args["run_in_background"] = false.into();
    script.reply("1", "", &[("a", "Agent", &args.to_string())]);
    script.child(vec![Step::Complete(support::reply(
        "child-1",
        "",
        &[("load", "ToolSearch", r#"{"query":"select:SendMessage"}"#)],
    ))]);
    script.child(vec![Step::Complete(support::reply(
        "child-2",
        "",
        &[(
            "msg",
            "SendMessage",
            r#"{"to":"main","message":"Found <three>","summary":"Update on the file count"}"#,
        )],
    ))]);
    script.child(vec![Step::Complete(support::reply(
        "child-3",
        "Finished",
        &[],
    ))]);
    script.reply("2", "Done", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
    assert_eq!(
        chats.drive("chat", run, input("start", "Count")).unwrap(),
        Finish::Done
    );
    let inputs = chats.engine().messages("chat", Window::default()).unwrap();
    let message = inputs
        .iter()
        .find(|m| m.source == runtime::engine::sources::AGENT)
        .unwrap();
    assert!(
        message
            .message
            .content()
            .text()
            .contains("Found &lt;three&gt;")
    );
    assert_eq!(
        message.actor.as_deref(),
        Some(chats.engine().agents("chat").unwrap()[0].id())
    );
}

#[test]
fn builtin_fork_shares_history_without_repeating_its_launch_or_switching_models() {
    let dir = tempdir().unwrap();
    let chats = support::chats_with(&support::home(dir.path()));
    let binding = Session {
        config: syzygy_app_definitions::agents::Agent::plain("claude", "claude-scripted")
            .definition(None)
            .unwrap(),
        ..support::binding(dir.path())
    };
    chats.create("chat", &binding).unwrap();
    let script = Arc::new(Script::default());
    script.reply("one","",&[("a","Agent",r#"{"subagent_type":"fork","model":"opus","description":"Summarize","prompt":"Check prior task","run_in_background":false}"#)]);
    script.reply("two", "Checked", &[]);
    script.reply("three", "Done", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
    assert_eq!(
        chats
            .drive("chat", run, input("x", "Parent-only context"))
            .unwrap(),
        Finish::Done
    );
    let requests = script.requests();
    assert_eq!(requests.len(), 3, "{:?}", requests.last().map(|r| &r.0));
    let history = texts(&requests[1].0);
    assert!(
        history.iter().any(|s| s == "Parent-only context"),
        "{history:?}"
    );
    assert!(history.iter().any(|s| s == "Check prior task"));
    assert!(
        !requests[1]
            .0
            .iter()
            .any(|i| matches!(i,ModelItem::Assistant{reply,..} if !reply.calls.is_empty()))
    );
}

#[test]
fn foreground_agent_returns_once_as_its_tool_result() {
    let directory = tempdir().unwrap();
    let model = "claude-opus-5-5";
    let (chats, binding) = delegating_session(directory.path(), "ask", model, "claude-sonnet-5-5");
    chats.create("chat", &binding).unwrap();
    let script = Arc::new(Script::serving(model));
    let mut args: Value = serde_json::from_str(TASK).unwrap();
    args["run_in_background"] = false.into();
    args["effort"] = "high".into();
    args["model"] = "opus".into();
    script.reply("r1", "", &[("c1", "Agent", &args.to_string())]);
    let mut reply = support::reply("r2", "Done.", &[]);
    reply.usage = Some(Box::new(runtime::contracts::model::TokenUsage {
        input_tokens: Some(10),
        output_tokens: Some(5),
        ..Default::default()
    }));
    script.then(vec![Step::Complete(reply)]);
    script.reply("r3", "Finished.", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
    assert_eq!(
        chats
            .drive("chat", run, input("input", "Count them."))
            .unwrap(),
        Finish::Done
    );
    let requests = script.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1].1.reasoning_effort.as_deref(), Some("high"));
    let reference = sessions();
    assert_eq!(
        requests[1].1.instructions.as_deref(),
        reference["child_prompt"].as_str()
    );
    assert!(
        texts(&requests[1].0).contains(&reference["child_input"]["text"].as_str().unwrap().into())
    );
    let Some(ModelItem::Assistant { results, .. }) = requests[2].0.last() else {
        panic!("{:?}", requests[2].0)
    };
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].call_id, "c1");
    let text = results[0].output.to_text();
    assert!(
        text.contains("[Subagent hand-back]") && text.contains("  Done."),
        "{text}"
    );
    assert!(!text.contains("Agent started"));
    let wire = bodies(&script, &binding);
    assert_eq!(wire[1]["model"], model);
    let result = wire[2]["messages"].as_array().unwrap().last().unwrap();
    let mut expected = reference["foreground"][1].clone();
    expected["content"][0]["tool_use_id"] = "c1".into();
    let id = chats.engine().agents("chat").unwrap()[0].id().to_string();
    let duration = text
        .split_once("duration_ms: ")
        .unwrap()
        .1
        .strip_suffix("</usage>")
        .unwrap()
        .parse::<u64>()
        .unwrap();
    let report = &mut expected["content"][0]["content"][0]["text"];
    *report = report
        .as_str()
        .unwrap()
        .replace("{agent}", &id)
        .replace("{elapsed}", &duration.to_string())
        .into();
    compare::requests(&[expected], std::slice::from_ref(result));
    assert!(!chats.resumable("chat").unwrap());
}

#[test]
fn a_live_job_pins_a_hook_checkout_even_when_discarding_changes() {
    use runtime::engine::{Job, JobEnd};
    let dir = tempdir().unwrap();
    let (chats, binding) = delegating(dir.path(), "ask");
    let config = dir.path().join(".claude");
    fs::create_dir_all(&config).unwrap();
    let hook = |command: &str| json!([{"hooks":[{"type":"command","command":command}]}]);
    let settings = json!({"hooks":{
        "WorktreeCreate":hook("mkdir isolated && echo isolated"),
        "WorktreeRemove":hook("rmdir isolated")
    }});
    fs::write(config.join("settings.local.json"), settings.to_string()).unwrap();
    let path = dir.path().join("isolated");
    let job = Job::new("active", syzygy_local_tools::process::BACKGROUND)
        .with_detail(json!({"cwd":path}));
    chats.engine().submit("chat", job).unwrap();
    let run = |id: &str, calls: &[(&str, &str, &str)]| {
        let script = Arc::new(Script::default());
        for &(call, name, args) in calls {
            script.reply(call, "", &[(call, name, args)]);
        }
        script.reply(id, "Done", &[]);
        let run = support::run(&binding, &script, &Arc::new(Seen::default()), true);
        assert_eq!(
            chats
                .drive("chat", run, input(id, "Switch worktrees"))
                .unwrap(),
            Finish::Done
        );
        bodies(&script, &binding).last().unwrap().to_string()
    };
    let wire = run(
        "first",
        &[
            (
                "load",
                "ToolSearch",
                r#"{"query":"select:ExitWorktree,EnterWorktree"}"#,
            ),
            ("enter", "EnterWorktree", r#"{"name":"test"}"#),
            (
                "decline",
                "ExitWorktree",
                r#"{"action":"remove","discard_changes":true}"#,
            ),
        ],
    );
    assert!(
        wire.contains("A task may still be running"),
        "{}",
        &wire[wire.floor_char_boundary(wire.len().saturating_sub(1700))..]
    );
    assert!(path.is_dir());
    chats
        .engine()
        .finish_job(JobEnd::succeeded("active", Value::Null))
        .unwrap();
    let wire = run(
        "second",
        &[("remove", "ExitWorktree", r#"{"action":"remove"}"#)],
    );
    assert!(wire.contains("Returned to"));
    assert!(!path.exists());
}

#[test]
fn isolated_child_reads_the_commit_and_leaves_the_parent_checkout_alone() {
    let dir = tempdir().unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(dir.path())
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=.disabled",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q"]);
    let file = dir.path().join("notes.txt");
    fs::write(&file, "committed").unwrap();
    git(&["add", "notes.txt"]);
    git(&["commit", "-qm", "Fixture"]);
    fs::write(&file, "working copy").unwrap();
    let (chats, binding) = delegating(dir.path(), "ask");
    let script = Arc::new(Script::default());
    let mut args: Value = serde_json::from_str(TASK).unwrap();
    args["run_in_background"] = false.into();
    args["isolation"] = "worktree".into();
    script.reply("r1", "", &[("c1", "Agent", &args.to_string())]);
    script.reply("r2", "", &[("c2", "Read", r#"{"file_path":"notes.txt"}"#)]);
    script.reply("r3", "Verified.", &[]);
    script.reply("r4", "Finished.", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), true);
    assert_eq!(
        chats
            .drive("chat", run, input("input", "Use a worktree"))
            .unwrap(),
        Finish::Done
    );
    let requests = script.requests();
    let Some(ModelItem::Assistant { results, .. }) = requests[2].0.last() else {
        panic!("missing read")
    };
    assert_eq!(results[0].output.to_text(), "1\tcommitted");
    let Some(ModelItem::Assistant { results, .. }) = requests[3].0.last() else {
        panic!("missing report")
    };
    let child = chats.engine().agents("chat").unwrap()[0].id().to_owned();
    let checkout = chats.settings(&child).unwrap().facts.workspace;
    assert!(checkout.starts_with(runtime::workspace::plain(dir.path()).join(".claude/worktrees")));
    assert!(
        results[0]
            .output
            .to_text()
            .contains(&checkout.display().to_string())
    );
    assert_eq!(fs::read_to_string(file).unwrap(), "working copy");

    let script = Arc::new(Script::default());
    script.reply(
        "w1",
        "",
        &[(
            "load",
            "ToolSearch",
            r#"{"query":"select:ExitWorktree,EnterWorktree,Monitor"}"#,
        )],
    );
    script.reply(
        "w2",
        "",
        &[("enter", "EnterWorktree", r#"{"name":"demo"}"#)],
    );
    script.reply("w3", "", &[("in", "Read", r#"{"file_path":"notes.txt"}"#)]);
    script.reply(
        "w4",
        "",
        &[("exit", "ExitWorktree", r#"{"action":"remove"}"#)],
    );
    script.reply("w5", "", &[("out", "Read", r#"{"file_path":"notes.txt"}"#)]);
    script.reply("w6", "Done", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), true);
    assert_eq!(
        chats
            .drive("chat", run, input("next", "Switch worktrees"))
            .unwrap(),
        Finish::Done
    );
    let wire = bodies(&script, &binding);
    for (i, want) in [(3, "1\tcommitted"), (5, "1\tworking copy")] {
        let results: Vec<_> = wire[i]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["content"][0]["content"].as_str())
            .collect();
        assert_eq!(results.last(), Some(&want), "{results:?}");
    }
    assert!(!dir.path().join(".claude/worktrees/demo").exists());
    assert_eq!(
        chats.settings("chat").unwrap().facts.workspace,
        runtime::workspace::plain(dir.path())
    );
}

#[test]
fn a_delegate_that_fails_tells_the_agent_that_asked() {
    let directory = tempdir().unwrap();
    let (chats, binding) = delegating(directory.path(), "ask");
    let script = Arc::new(Script::default());
    script.reply("r1", "I'll ask.", &[("c1", "Agent", TASK)]);
    let gate = Gate::new();
    script.then(vec![
        Step::WaitFor(gate.clone()),
        Step::Release(gate.clone()),
        Step::Complete(support::reply("r2", "Waiting for the count.", &[])),
    ]);
    script.child(vec![
        Step::Gate(gate),
        Step::Refuse(ProviderError::invalid("bad request").with_status(400)),
    ]);
    script.reply("r3", "The helper failed.", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
    let finish = chats.drive("chat", run, input("input", "How many files?"));
    assert_eq!(finish.unwrap(), Finish::Done);
    let requests = script.requests();
    let report = format!("{:?}", requests.last().unwrap().0);
    assert!(report.contains("failed"), "{report}");
}

fn wait_for_parent(chats: &Chats) {
    let mut watch = chats.engine().watch().unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    while !matches!(chats.engine().activity("chat").unwrap(), Activity::Waiting) {
        assert!(Instant::now() < deadline, "parent never yielded");
        watch.wait(Duration::from_millis(50)).unwrap();
    }
}

#[test]
fn a_stop_also_ends_the_work_handed_out() {
    let directory = tempdir().unwrap();
    let (chats, binding) = delegating(directory.path(), "ask");
    let chats = Arc::new(chats);
    let script = Arc::new(Script::default());
    let gate = Gate::new();
    script.reply("r1", "I'll ask.", &[("c1", "Agent", TASK)]);
    script.reply("r2", "Waiting for the count.", &[]);
    script.child(vec![
        Step::Gate(Arc::clone(&gate)),
        Step::Complete(support::reply("r3", "Four files.", &[])),
    ]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
    let driving = {
        let chats = Arc::clone(&chats);
        thread::spawn(move || chats.drive("chat", run, input("input", "How many files?")))
    };
    gate.reached();
    wait_for_parent(&chats);
    chats.stop("chat").unwrap();
    gate.open();
    driving.join().unwrap().unwrap();
    assert_eq!(script.requests().len(), 3);
    assert!(!chats.resumable("chat").unwrap());
}

#[test]
fn a_configured_fork_reuses_the_workspace_and_reads_but_does_not_execute_prior_tools() {
    let workspace = tempdir().unwrap();
    let binding = support::binding(workspace.path());
    let chats = support::chats();
    chats.create("chat", &binding).unwrap();
    let seen = Arc::new(Seen::default());
    let script = Arc::new(Script::default());
    script.reply(
        "r1",
        "Checking.",
        &[("check", "Glob", r#"{"pattern":"*"}"#)],
    );
    script.reply("r2", "Checked.", &[]);
    let run = support::run(&binding, &script, &seen, false);
    chats.drive("chat", run, input("ask", "Check it")).unwrap();
    let position = chats.engine().transcript("chat").unwrap().turns[0]
        .end
        .unwrap()
        .position
        + 1;
    chats.fork("chat", position, "fork").unwrap();
    assert_eq!(chats.binding("fork").unwrap(), binding);
    assert!(!chats.resumable("fork").unwrap());
    script.reply("r3", "Yes.", &[]);
    let run = support::run(&binding, &script, &seen, false);
    chats.drive("fork", run, input("follow", "Sure?")).unwrap();
    let history = &script.requests()[2].0;
    assert!(texts(history).iter().any(|s| s == "Checked."));
    assert!(
        history
            .iter()
            .any(|i| matches!(i,ModelItem::Assistant{results,..} if results.len()==1))
    );
    assert!(chats.engine().transcript("fork").unwrap().calls.is_empty());
    chats.engine().delete("fork").unwrap();
    assert!(chats.binding("chat").is_ok());
}

#[test]
fn a_fork_during_a_live_delegate_request_has_no_stake_in_that_request() {
    let directory = tempdir().unwrap();
    let (chats, binding) = delegating(directory.path(), "ask");
    let chats = Arc::new(chats);
    let script = Arc::new(Script::default());
    let gate = Gate::new();
    script.reply("r1", "I'll ask.", &[("c1", "Agent", TASK)]);
    script.reply("r2", "Waiting for the count.", &[]);
    script.child(vec![
        Step::Gate(Arc::clone(&gate)),
        Step::Complete(support::reply("r3", "Four files.", &[])),
    ]);
    script.reply("r4", "There are four files.", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
    let driving = {
        let chats = Arc::clone(&chats);
        thread::spawn(move || chats.drive("chat", run, input("input", "How many files?")))
    };
    gate.reached();
    wait_for_parent(&chats);
    let position = chats.engine().transcript("chat").unwrap().turns[0]
        .end
        .unwrap()
        .position
        + 1;
    let branch = chats.fork("chat", position, "fork");
    gate.open();
    driving.join().unwrap().unwrap();
    branch.unwrap();
    assert_eq!(script.requests().len(), 4);
    assert_eq!(chats.engine().agents("chat").unwrap().len(), 1);
    assert!(chats.engine().agents("fork").unwrap().is_empty());
    assert!(!chats.resumable("fork").unwrap());
    script.reply("r5", "Different answer.", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
    chats
        .drive("fork", run, input("ask", "Continue here."))
        .unwrap();
    let text = texts(&script.requests()[4].0).join(" ");
    assert!(text.contains("Waiting for the count."));
    assert!(!text.contains("Four files."));
    assert!(!text.contains("There are four files."));
}

#[test]
fn hosted_fetch_is_a_cancellable_request_with_a_correlated_result() {
    let dir = tempdir().unwrap();
    let (chats, binding) = delegating(dir.path(), "ask");
    let script = Arc::new(Script::default());
    script.reply(
        "1",
        "",
        &[("select", "ToolSearch", r#"{"query":"select:WebFetch"}"#)],
    );
    script.reply(
        "2",
        "",
        &[(
            "fetch",
            "WebFetch",
            r#"{"url":"https://example.invalid/fixture","prompt":"Read the fixture"}"#,
        )],
    );
    script.reply("hosted", "Fixture answer.", &[]);
    script.reply("3", "Done.", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), true);
    let keep_open = run.clone();
    let status = chats.drive("chat", run, input("x", "Fetch")).unwrap();
    assert_eq!(status, Finish::Done);
    let entries = chats
        .engine()
        .entries(
            "chat",
            Window {
                kinds: &["hosted.request", "hosted.result"],
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert_eq!(entries[0].body["call_id"], "fetch");
    assert_eq!(entries[1].body["request"], entries[0].id);
    assert_eq!(entries[1].body["ok"], true);
    assert!(!entries[0].body.to_string().contains("example.invalid"));
    let requests = script.requests();
    let cancellation = requests[2].1.cancellation.as_ref().unwrap();
    assert!(!cancellation.cancelled());
    drop(keep_open);
    assert!(cancellation.cancelled());
}

#[test]
#[ignore = "scripted app performance probe"]
fn perf_probe_chat() {
    let dir = tempdir().unwrap();
    let store = support::chats();
    let binding = support::binding(dir.path());
    store.create("chat", &binding).unwrap();
    let mut samples = Vec::new();
    for n in 0..7 {
        let script = Arc::new(Script::default());
        let run = support::run(&binding, &script, &Arc::default(), false);
        for i in 0..4 {
            script.reply(
                &format!("reply-{n}-{i}"),
                "Looking.",
                &[(&format!("g-{n}-{i}"), "Glob", r#"{"pattern":"*.txt"}"#)],
            );
        }
        script.reply(&format!("done-{n}"), "Done.", &[]);
        let now = std::time::Instant::now();
        assert_eq!(
            store
                .drive("chat", run, input(&format!("x-{n}"), "Look for text"))
                .unwrap(),
            Finish::Done
        );
        samples.push(now.elapsed());
        assert_eq!(script.requests().len(), 5);
    }
    samples.sort();
    println!(
        "PERF scripted desktop chat 4 tools + final, median {:?}",
        samples[3]
    );
}

#[test]
fn a_workflow_with_more_than_one_driver_slice_runs_to_completion() {
    let tmp = tempdir().unwrap();
    let (chats, binding) =
        delegating_session(tmp.path(), "ask", "claude-scripted", "claude-scripted");
    let path = support::home(tmp.path())
        .accounts
        .directory()
        .join("workflows.json");
    let mut phases: Vec<_> = (0..40)
        .map(|i| {
            json!({
                "name": format!("p{i}"), "routes":{"next":[format!("p{}",i+1)]}
            })
        })
        .collect();
    phases.push(json!({"name":"p40","outcome":"completed"}));
    fs::write(
        path,
        json!({"chain":{"version":"1","initial":"p0","phases":phases}}).to_string(),
    )
    .unwrap();
    chats.create("chat", &binding).unwrap();
    let script = Arc::new(Script::default());
    script.reply(
        "launch",
        "",
        &[(
            "wf",
            "launch_workflow",
            r#"{"workflow":"chain","input":{}}"#,
        )],
    );
    script.reply("waiting", "Waiting.", &[]);
    script.reply("result", "Received.", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
    assert_eq!(
        chats
            .drive("chat", run, input("in", "Start chain"))
            .unwrap(),
        Finish::Done
    );
    let ids = chats.engine().child_ids("chat").unwrap();
    let graph = chats.engine().workflow_graph(&ids[0], None).unwrap();
    assert_eq!(graph.run.state, runtime::engine::RunState::Completed);
    assert!(graph.attempt("p39", None).is_some());
    assert_eq!(script.requests().len(), 3);
}

#[test]
fn claude_can_offer_the_review_skill_alongside_workflow_launch() {
    use syzygy_app_definitions::{agents::Agent, skills::ARCHITECTURE};
    let tmp = tempdir().unwrap();
    let chats = support::chats_with(&support::home(tmp.path()));
    let mut agent = Agent::plain("claude", "claude-opus-5-6");
    agent.skills.push(ARCHITECTURE.into());
    let binding = Session {
        config: agent.definition(Some("primary")).unwrap(),
        ..support::binding(tmp.path())
    };
    chats.create("chat", &binding).unwrap();
    let script = Arc::new(Script::serving("claude-opus-5-6"));
    script.reply(
        "r1",
        "Reviewing.",
        &[("load", "Skill", &json!({"skill": ARCHITECTURE}).to_string())],
    );
    script.reply("r2", "Done.", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
    assert_eq!(
        chats
            .drive("chat", run, input("in", "Review architecture"))
            .unwrap(),
        Finish::Done
    );
    let requests = bodies(&script, &binding);
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]["messages"]
            .to_string()
            .contains("# Codebase architecture review")
    );
    for body in requests {
        let tools = body["tools"].as_array().unwrap();
        for name in ["Skill", "launch_workflow"] {
            let tool = tools
                .iter()
                .find(|tool| tool["name"] == name)
                .unwrap_or_else(|| panic!("missing {name}"));
            let schema = &tool["input_schema"];
            assert_eq!(schema["type"], "object", "{name}");
            for keyword in ["oneOf", "anyOf", "allOf"] {
                assert!(schema.get(keyword).is_none(), "{name} has a root {keyword}");
            }
        }
    }
}

#[test]
fn a_registered_workflow_runs_inside_the_app_and_returns_to_the_caller() {
    use runtime::engine::RunState;
    let tmp = tempdir().unwrap();
    let (mut chats, binding) =
        delegating_session(tmp.path(), "ask", "claude-scripted", "claude-scripted");
    let home = support::home(tmp.path());
    let path = home.directory.join("workflows.json");
    fs::write(&path,json!({"sample":{"version":"1","initial":"write","title":"Sample run",
        "phases":[{"name":"write","agent":"helper","assignment":"Make a note.","routes":{"return":["done"]}},
                  {"name":"done","outcome":"completed"}]}}).to_string()).unwrap();
    assert_eq!(binding.config.application_tools(), ["launch_workflow"]);
    chats.create("chat", &binding).unwrap();
    let stage = Arc::new(Script::default());
    chats
        .home
        .transports
        .insert(binding.account.provider.clone(), stage.clone());
    let script = Arc::new(Script::default().scoped());
    script.reply(
        "r1",
        "Starting.",
        &[(
            "call",
            "launch_workflow",
            r#"{"workflow":"sample","input":{"text":"Draft"}}"#,
        )],
    );
    script.reply("r2", "Waiting.", &[]);
    stage.reply(
        "stage",
        "Done.",
        &[(
            "submit",
            "complete_phase",
            r#"{"completion":{"route":"return","report":"Ready"}}"#,
        )],
    );
    script.reply("r3", "Received.", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
    assert_eq!(
        chats
            .drive("chat", run, input("in", "Start sample"))
            .unwrap(),
        Finish::Done
    );
    let ids = chats.engine().child_ids("chat").unwrap();
    assert_eq!(ids.len(), 1);
    let graph = chats.engine().workflow_graph(&ids[0], None).unwrap();
    assert_eq!(graph.run.state, RunState::Completed, "{graph:?}");
    assert_eq!(graph.attempts[0].report, "Ready");
    let requests = script.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(stage.requests().len(), 1);
    assert!(
        serde_json::to_string(&requests[0].1.tools)
            .unwrap()
            .contains("launch_workflow")
    );
    assert!(
        texts(&stage.requests()[0].0)
            .join(" ")
            .contains("Report in one line.")
    );
}

#[path = "factory.rs"]
mod factory;
