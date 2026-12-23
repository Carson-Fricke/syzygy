use super::*;
use crate::support::{self, Gate, Script, Seen, Step};
use runtime::{
    contracts::{
        ToolCorrelation,
        model::{ModelItem, Part, ProviderError, ToolOutput, ToolResult},
    },
    engine::{Action, Control, configuration::PermissionMode},
};
use serde_json::{Value, json};
use std::{
    fs,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
    thread,
};
use tempfile::tempdir;

fn texts(history: &[ModelItem]) -> Vec<String> {
    history
        .iter()
        .map(|item| match item {
            ModelItem::Developer(text) => text.clone(),
            ModelItem::User(parts) => parts
                .iter()
                .map(Part::to_text)
                .collect::<Vec<_>>()
                .join("\n"),
            ModelItem::Assistant { reply, .. } => reply.text.clone(),
            ModelItem::Reasoning(effort) => format!("effort {effort}"),
        })
        .collect()
}

fn input(id: &str, text: &str) -> Option<(String, String)> {
    Some((id.to_owned(), text.to_owned()))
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
    assert_eq!(chats.opening("chat").unwrap(), None);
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
    let [ModelItem::User(_), prompt] = first.as_slice() else {
        panic!("{first:?}")
    };
    assert!(texts(first)[0].starts_with(
        "<system-reminder>
# Environment
"
    ));
    assert_eq!(prompt, &ModelItem::user("What is here?"));
    assert!(
        options
            .instructions
            .as_deref()
            .unwrap()
            .starts_with(include_str!("../../../harness/src/claude_code/prompt.md"))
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
            json!("Read"),
            json!("Write"),
            json!("Edit"),
            json!("Glob"),
            json!("Grep"),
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
    assert_eq!(
        chats.opening("chat").unwrap().as_deref(),
        Some("What is here?")
    );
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
    assert_eq!(requests.len(), 3);
    let summary = requests[1].1.instructions.as_deref().unwrap();
    assert!(
        summary.starts_with("Summarize the conversation"),
        "{summary}"
    );
    // The summary replaces the first half; the harness context stays, and a
    // notice of the context's use may follow.
    let resumed = texts(&requests[2].0);
    let [summary, environment, second, ..] = &resumed[..] else {
        panic!("{} items", resumed.len());
    };
    assert_eq!(summary, "The first half says yes.");
    assert!(environment.contains("# Environment"));
    assert!(second.starts_with("second x"));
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
        Finish::Failed("unsupported request".into())
    );
    assert!(
        chats.resumable("chat").unwrap(),
        "the engine continues it later"
    );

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
fn the_step_limit_pauses_the_run() {
    let workspace = tempdir().unwrap();
    let root = workspace.path().canonicalize().unwrap();
    let chats = support::chats();
    let binding = support::binding(&root);
    chats.create("chat", &binding).unwrap();
    let script = Arc::new(Script::default());
    for n in 0..STEP_LIMIT {
        let id = format!("c{n}");
        script.then(vec![Step::Complete(support::reply(
            &format!("r{n}"),
            "",
            &[(&id, "Glob", r#"{"pattern":"*"}"#)],
        ))]);
    }
    let seen = Arc::new(Seen::default());
    let run = support::run(&binding, &script, &seen, false);
    let finish = chats.drive("chat", run, input("first", "Keep listing"));
    assert_eq!(finish.unwrap(), Finish::Paused);
    assert_eq!(script.requests().len(), STEP_LIMIT);
    assert!(chats.resumable("chat").unwrap());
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
        format!("cut off{}", crate::chats::UNKNOWN_OUTCOME)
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

/// A chat whose agent hands work to `helper`, a saved agent on the same model.
fn delegating(directory: &std::path::Path, permissions: &str) -> (Chats, Session) {
    let home = support::home(directory);
    let agents = json!({"agents": {
        "primary": {"provider": "claude", "model": "claude-scripted", "delegates": ["helper"]},
        "helper": {
            "provider": "claude",
            "model": "claude-scripted",
            "permissions": permissions,
            "instructions": "Report in one line.",
        },
    }});
    fs::write(&home.catalog, agents.to_string()).unwrap();
    let saved = crate::agents::Agents::load(&home.catalog).unwrap().unwrap();
    let chats = support::chats_with(&home);
    let binding = Session {
        config: saved.get("primary").definition(Some("primary")).unwrap(),
        ..support::binding(directory)
    };
    chats.create("chat", &binding).unwrap();
    (chats, binding)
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
    script.reply("r2", "Waiting for the count.", &[]);
    script.reply("r3", "Four files.", &[]);
    script.reply("r4", "There are four files.", &[]);
    let seen = Arc::new(Seen::default());
    let run = support::run(&binding, &script, &seen, false);
    let finish = chats.drive("chat", run, input("input", "How many files?"));
    assert_eq!(finish.unwrap(), Finish::Done);

    let requests = script.requests();
    assert_eq!(requests.len(), 4);
    let task = texts(&requests[2].0);
    assert!(task.contains(&"Count the files.".to_owned()), "{task:?}");
    assert!(!task.contains(&"How many files?".to_owned()));
    let report = texts(&requests[3].0).join("\n");
    assert!(report.contains("helper"), "{report}");
    // Only the chat's own words reach its window.
    assert!(!seen.text().contains("Four files."));

    let agents = chats.engine().agents("chat").unwrap();
    let [helper] = agents.as_slice() else {
        panic!("{} agents", agents.len());
    };
    let settings = chats.settings(helper.id()).unwrap();
    assert_eq!(settings.facts.permissions, PermissionMode::Ask);
    assert!(!chats.resumable("chat").unwrap());
}

#[test]
fn a_delegate_that_fails_tells_the_agent_that_asked() {
    let directory = tempdir().unwrap();
    let (chats, binding) = delegating(directory.path(), "ask");
    let script = Arc::new(Script::default());
    script.reply("r1", "I'll ask.", &[("c1", "Agent", TASK)]);
    script.reply("r2", "Waiting for the count.", &[]);
    script.then(vec![Step::Refuse(
        ProviderError::invalid("bad request").with_status(400),
    )]);
    script.reply("r3", "The helper failed.", &[]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
    let finish = chats.drive("chat", run, input("input", "How many files?"));
    assert_eq!(finish.unwrap(), Finish::Done);
    let requests = script.requests();
    let report = format!("{:?}", requests.last().unwrap().0);
    assert!(report.contains("failed"), "{report}");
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
    script.then(vec![
        Step::Gate(Arc::clone(&gate)),
        Step::Complete(support::reply("r3", "Four files.", &[])),
    ]);
    let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
    let driving = {
        let chats = Arc::clone(&chats);
        thread::spawn(move || chats.drive("chat", run, input("input", "How many files?")))
    };
    gate.reached();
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
    script.then(vec![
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
