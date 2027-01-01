//! Replay the 2.1.347 calls through the actual tool catalogue and Messages
//! renderer. Each request must keep the entire preceding tool exchange.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use regex::Regex;
use runtime::workspace::plain;
use runtime::{
    anthropic,
    contracts::{
        MessageDirection,
        model::{
            ModelItem, ModelReply, RequestOptions, ToolCall, ToolInput, ToolOutput, ToolResult,
        },
    },
    engine::{ToolContext, Window},
};
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    time::{Duration, Instant, SystemTime},
};
use syzygy_harness::claude_code::{self, Setup};

mod support;

const FIXTURE: &str = include_str!("fixtures/claude-2.1.347/results.json");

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

/// Check the detached job, its notification and the output Read can open.
fn background(context: &ToolContext, tools: &Setup, text: &str, captured: &str) -> String {
    let started = Regex::new(
        r"^Command running in background with ID: ([0-9a-z]{9})\. Output is being written to: (.+)\. You will be notified when it completes\. To check interim output, use Read on that file path\.$",
    )
    .unwrap();
    let captures = started.captures(text).unwrap_or_else(|| panic!("{text}"));
    let (id, output) = (captures[1].to_owned(), captures[2].to_owned());
    assert!(Path::new(&output).starts_with(plain(&tools.tasks)));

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
            assert_eq!(notice.data["job_wakeup"], id);
            assert_eq!(notice.data["tool_call_id"], context.call_id);
            assert_eq!(notice.data["summary"], "completed · Wait");
            assert!(notice.wake, "the end wakes a chat that went idle");
            break notice.message.content().text().to_owned();
        }
        assert!(Instant::now() < deadline, "no notice arrived");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(notice.contains(&format!("<task-id>{id}</task-id>")));
    assert!(notice.contains(&format!("<tool-use-id>{}</tool-use-id>", context.call_id)));
    assert!(notice.contains(&format!("<output-file>{output}</output-file>")));
    assert!(notice.contains("<status>completed</status>"));
    assert!(
        notice.contains("<summary>Background command \"Wait\" completed (exit code 0)</summary>")
    );
    assert_eq!(fs::read_to_string(&output).unwrap(), "done\n");

    // Read opens the output file, though it is outside the workspace.
    let read = claude_code::read(tools, json!({"file_path": output}).as_object().unwrap());
    assert_eq!(read.text, "1\tdone\n2\t");
    // Only the task id and the temporary directory vary between runs.
    let captured = started.captures(captured).unwrap();
    let captured_id = &captured[1];
    text.replace(&output, &format!("{{tasks}}/{id}.output"))
        .replace(&id, captured_id)
}

#[test]
fn every_captured_call_gets_the_result_claude_code_sent() {
    let dir = tempfile::tempdir().unwrap();
    project(dir.path());
    let tasks = tempfile::tempdir().unwrap();
    let setup = support::claude_setup(dir.path(), tasks.path());
    let native = plain(setup.workspace.root()).display().to_string();
    let forward = native.replace('\\', "/");
    let tools = claude_code::tools(setup.clone()).unwrap();
    let mut context = support::context();
    let options = RequestOptions {
        context_management: true,
        presentation: claude_code::presentation(),
        tools: tools.advertised(),
        ..Default::default()
    };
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
    // The fixture edits other.txt without a captured read.
    // Establish that precondition explicitly without changing captured answers.
    let prior = tools
        .nested(
            &context,
            100,
            "Read",
            json!({"file_path":format!("{forward}/other.txt")}),
        )
        .unwrap();
    assert!(prior.ok);
    land(&context, &prior);
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    let calls = fixture["calls"].as_array().unwrap();
    assert_eq!(calls.len(), 24);
    let mut history = vec![ModelItem::user("Run the tool checks.")];
    let mut previous =
        vec![json!({"role":"user","content":[{"type":"text","text":"Run the tool checks."}]})];
    for (step, call) in calls.iter().enumerate() {
        let tool = call["tool"].as_str().unwrap();
        let arguments = fill(&call["arguments"], &forward);
        let expected = &call["result"];
        let id = expected["id"].as_str().unwrap();
        context.call_id = id.into();
        let outcome = tools
            .nested(&context, step as u32, tool, arguments.clone())
            .unwrap();
        land(&context, &outcome);
        if outcome.ok && matches!(tool, "Edit" | "Write") {
            stamp(
                Path::new(arguments["file_path"].as_str().unwrap()),
                start + Duration::from_secs(step as u64 + 1),
            );
        }
        let mut output = ToolOutput::text(outcome.text);
        output.parts.extend(outcome.parts);
        output.error = !outcome.ok;
        history.push(ModelItem::Assistant {
            reply: ModelReply {
                id: format!("msg_{step}"),
                text: String::new(),
                calls: vec![ToolCall {
                    assignment: None,
                    call_id: id.into(),
                    namespace: None,
                    name: tool.into(),
                    input: ToolInput::Function {
                        arguments: arguments.to_string(),
                    },
                }],
                usage: None,
                replay: Value::Null,
            },
            results: vec![ToolResult {
                call_id: id.into(),
                output,
            }],
        });
        let mut body = anthropic::request_body(
            "claude-opus-5-5",
            "fixture",
            &Default::default(),
            &history,
            &options,
        )
        .unwrap();
        let messages = body["messages"].as_array_mut().unwrap();
        let marker = messages.last_mut().unwrap()["content"][0]
            .as_object_mut()
            .unwrap()
            .remove("cache_control");
        assert_eq!(marker, Some(json!({"type":"ephemeral"})));
        assert_eq!(messages.len(), 1 + 2 * (step + 1));
        assert_eq!(
            messages[..previous.len()],
            previous,
            "history changed at {id}"
        );
        assert_eq!(
            messages[messages.len() - 2],
            json!({"role":"assistant","content":[
                {"type":"tool_use","id":id,"name":tool,"input":arguments}
            ]})
        );
        let mut result =
            json!({"type":"tool_result","tool_use_id":id,"content":expected["content"]});
        if expected["is_error"].as_bool().unwrap() {
            result["is_error"] = true.into();
        }
        let mut last = messages.last().unwrap().clone();
        if let Value::String(text) = &mut last["content"][0]["content"] {
            if arguments["run_in_background"] == true {
                *text = background(
                    &context,
                    &setup,
                    text,
                    expected["content"].as_str().unwrap(),
                );
            } else {
                *text = text.replace(&native, "{root}").replace(&forward, "{root}");
            }
        }
        if !cfg!(windows)
            && let Value::String(text) = &mut result["content"]
        {
            *text = text.replace('\\', "/");
        }
        assert_eq!(
            last,
            json!({"role":"user","content":[result]}),
            "{id} {tool}"
        );
        previous = std::mem::take(messages);
    }
}

#[test]
fn large_files_pdf_ranges_and_bash_timeouts_use_the_pinned_tool_contract() {
    let dir = tempfile::tempdir().unwrap();
    let tasks = tempfile::tempdir().unwrap();
    let setup = support::claude_setup(dir.path(), tasks.path());
    let sessions: Value =
        serde_json::from_str(include_str!("fixtures/claude-2.1.347/sessions.json")).unwrap();
    let read = |args: Value| claude_code::read(&setup, args.as_object().unwrap());
    fs::write(dir.path().join("large.txt"), "line\n".repeat(2002)).unwrap();
    assert_eq!(
        read(json!({"file_path":"large.txt"})).text.lines().count(),
        2000
    );
    assert_eq!(
        read(json!({"file_path":"large.txt","allow_large":true}))
            .text
            .lines()
            .count(),
        2003
    );
    assert_eq!(
        read(json!({"file_path":"large.txt","allow_large":true,"offset":2002,"limit":1})).text,
        "2002\tline"
    );
    // Two blank pages, no external resources.
    let pdf=STANDARD.decode("JVBERi0xLjQKMSAwIG9iago8PC9UeXBlL0NhdGFsb2cvUGFnZXMgMiAwIFI+PgplbmRvYmoKMiAwIG9iago8PC9UeXBlL1BhZ2VzL0tpZHNbMyAwIFIgNCAwIFJdL0NvdW50IDI+PgplbmRvYmoKMyAwIG9iago8PC9UeXBlL1BhZ2UvUGFyZW50IDIgMCBSL01lZGlhQm94WzAgMCAzMCAzMF0vUmVzb3VyY2VzPDw+Pj4+CmVuZG9iago0IDAgb2JqCjw8L1R5cGUvUGFnZS9QYXJlbnQgMiAwIFIvTWVkaWFCb3hbMCAwIDMwIDMwXS9SZXNvdXJjZXM8PD4+Pj4KZW5kb2JqCnhyZWYKMCA1CjAwMDAwMDAwMDAgNjU1MzUgZiAKMDAwMDAwMDAwOSAwMDAwMCBuIAowMDAwMDAwMDU0IDAwMDAwIG4gCjAwMDAwMDAxMTEgMDAwMDAgbiAKMDAwMDAwMDE4OCAwMDAwMCBuIAp0cmFpbGVyCjw8L1NpemUgNS9Sb290IDEgMCBSPj4Kc3RhcnR4cmVmCjI2NQolJUVPRgo=").unwrap();
    fs::write(dir.path().join("sample.pdf"), pdf).unwrap();
    let pages = |s: &str| read(json!({"file_path":"sample.pdf","pages":s}));
    for (page, i) in [("1-21", 1), ("zzz", 2)] {
        let error = pages(page);
        assert!(!error.ok);
        assert_eq!(error.text, sessions["pdf_errors"][i]);
    }
    for invalid in ["0", "2-1", "1,2", "1-", "4294967295"] {
        assert!(!pages(invalid).ok);
    }
    let one = pages("2");
    if one.ok {
        assert_eq!(one.parts.len(), 1);
        assert_eq!(pages("1-2").parts.len(), 2);
    } else {
        assert_eq!(one.text, sessions["pdf_errors"][0]);
    }
    let timeout = &sessions["timeout"];
    let result = claude_code::bash(
        &setup,
        &support::context(),
        timeout[0]["content"][0]["input"].as_object().unwrap(),
    );
    assert!(!result.ok);
    assert_eq!(result.text, timeout[1]["content"][0]["content"]);
}

fn land(ctx: &ToolContext, out: &runtime::engine::ToolOutcome) {
    for append in &out.appends {
        ctx.engine
            .log()
            .append(
                ctx.engine.workspace(),
                &[runtime::storage::Write {
                    conversation: &ctx.conversation,
                    after: None,
                    entries: &append.entries,
                }],
            )
            .unwrap();
    }
}

#[test]
fn directory_and_file_versions_survive_rebuilding_the_registry() {
    let root = tempfile::tempdir().unwrap();
    let tasks = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("nested")).unwrap();
    let path = root.path().join("existing");
    fs::write(&path, "before").unwrap();
    let setup = support::claude_setup(root.path(), tasks.path());
    let ctx = support::context();
    let run = |index, name: &str, args| {
        let out = claude_code::tools(setup.clone())
            .unwrap()
            .nested(&ctx, index, name, args)
            .unwrap();
        land(&ctx, &out);
        out
    };
    let write = json!({"file_path":path,"content":"after"});
    assert!(!run(1, "Write", write.clone()).ok);
    assert!(run(2, "Read", json!({"file_path":path})).ok);
    fs::write(&path, "changed").unwrap();
    let stale = run(3, "Write", write);
    assert!(!stale.ok);
    assert!(stale.failure.unwrap().message.contains("Read the current"));
    assert_eq!(fs::read_to_string(&path).unwrap(), "changed");
    assert!(run(4, "Bash", json!({"command":"cd nested"})).ok);
    assert!(
        run(5, "Bash", json!({"command":"pwd"}))
            .text
            .trim_end()
            .ends_with("/nested")
    );
    assert!(!run(6, "Bash", json!({"command":"cd .. && false"})).ok);
    assert!(
        run(7, "Bash", json!({"command":"pwd"}))
            .text
            .trim_end()
            .ends_with("/nested")
    );
}
