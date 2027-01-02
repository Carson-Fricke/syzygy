use super::*;
use crate::{
    chats::{Chats, Finish, Prompt},
    support::{self, Gate, Script, Seen, Step},
};
use runtime::{
    contracts::model::ProviderError,
    engine::{Action, Control},
};
use serde_json::Value;
use std::{
    fs,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
    thread,
};
use tempfile::{TempDir, tempdir};

#[test]
fn only_new_bytes_in_the_current_request_fade() {
    let mut arrivals = Arrivals::default();
    let start = Instant::now();
    let mid = start + FADE / 2;
    arrivals.push(0, 1, 0, start);
    arrivals.push(0, 1, "hello 🪐".len(), mid);
    let samples: Vec<_> = arrivals.samples(mid).collect();
    assert_eq!(samples.len(), 2);
    assert!(samples[0].1 > samples[1].1 && samples[1].1 > 0.);
    assert_eq!(
        arrivals.samples(start + FADE).next().unwrap().0,
        "hello 🪐".len()
    );
    assert_eq!(arrivals.samples(mid + FADE).count(), 0);
    arrivals.push(0, 2, 0, mid);
    assert_eq!(arrivals.samples(mid).count(), 1);
    arrivals.push(1, 1, 0, mid);
    assert_eq!(arrivals.samples(mid).count(), 1);
}

struct Fixture {
    _workspace: TempDir,
    chats: Arc<Chats>,
    binding: crate::Session,
    script: Arc<Script>,
}

fn fixture() -> Fixture {
    let workspace = tempdir().unwrap();
    let root = workspace.path().canonicalize().unwrap();
    fs::write(root.join("main.rs"), "fn main() {}").unwrap();
    let chats = Arc::new(support::chats());
    let binding = support::binding(&root);
    chats.create("chat", &binding).unwrap();
    Fixture {
        _workspace: workspace,
        chats,
        binding,
        script: Arc::new(Script::default()),
    }
}

impl Fixture {
    fn drive(&self, id: &str, text: &str) -> Finish {
        let seen = Arc::new(Seen::default());
        let run = support::run(&self.binding, &self.script, &seen, false);
        let input = Some(Prompt::new(id, text));
        self.chats.drive("chat", run, input).unwrap()
    }

    fn events(&self) -> Vec<Event> {
        self.chats.events("chat", 0).unwrap()
    }
}

#[test]
fn runtime_usage_is_hidden_even_when_a_prompt_has_identical_text() {
    use runtime::{
        contracts::session::{MessageContent, MessageDirection, SessionMessage},
        engine::{Delivery, sources},
    };
    let f = fixture();
    let text = "Context usage estimate";
    f.script.reply("r1", "Ready.", &[]);
    assert_eq!(f.drive("first", text), Finish::Done);
    let result = serde_json::json!({"context_usage": {
        "window_tokens": 1000, "estimated_input_tokens": 600, "estimated_used_percent": 60.0,
        "reserved_output_tokens": 100, "reserved_safety_tokens": 50, "remaining_input_tokens": 250
    }});
    let content = MessageContent::new(
        text,
        sources::RUNTIME,
        None,
        result.as_object().cloned(),
        vec![],
    )
    .unwrap();
    let message =
        SessionMessage::new("estimate", MessageDirection::Incoming, Arc::new(content), 0).unwrap();
    f.chats
        .engine()
        .deliver("chat", Delivery::new(message, sources::RUNTIME))
        .unwrap();
    let mut transcript = Transcript::default();
    let events = f.events();
    assert!(events.iter().any(|event| matches!(
        &event.fact,
        Fact::Notice(read::Notice {
            kind: NoticeKind::Usage { .. },
            ..
        })
    )));
    for event in events {
        transcript.apply(&event);
    }
    let [turn] = &transcript.turns[..] else {
        panic!("expected one prompt")
    };
    assert_eq!(turn.prompt, text);
    assert!(turn.work.is_empty());
}

#[test]
fn loading_a_tool_stays_in_the_original_turn_during_replay() {
    let f = fixture();
    f.script.reply(
        "r1",
        "Checking availability.",
        &[("load", "ToolSearch", r#"{"query":"select:WebSearch"}"#)],
    );
    f.script.reply("r2", "Ready.", &[]);
    assert_eq!(f.drive("first", "Find boots"), Finish::Done);
    // The literal words are still a valid prompt if a person sends them.
    f.script.reply("r3", "Understood.", &[]);
    assert_eq!(f.drive("second", "Tool loaded."), Finish::Done);
    let mut transcript = Transcript::default();
    let mut saw_context = false;
    for event in f.events() {
        transcript.apply(&event);
        if let Fact::Notice(notice) = &event.fact
            && notice.message.source == runtime::engine::sources::TOOL
            && notice.text() == "Tool loaded."
        {
            saw_context = true;
            assert_eq!(transcript.turns.len(), 1);
        }
    }
    assert!(saw_context);
    let [first, second] = &transcript.turns[..] else {
        panic!("expected two prompts")
    };
    assert_eq!(first.prompt, "Find boots");
    assert_eq!(first.summary.as_deref(), Some("Ready."));
    assert!(first.ending.is_none());
    assert!(
        first
            .work
            .iter()
            .any(|work| matches!(work, Work::Tool(call) if call.id=="load"))
    );
    assert!(
        !first
            .work
            .iter()
            .any(|work| matches!(work, Work::Message(text) | Work::Notice(Notice { title: text, .. }) if text=="Tool loaded."))
    );
    assert_eq!(second.prompt, "Tool loaded.");
}

#[test]
fn background_tasks_stay_in_the_work_block_and_only_real_prompts_start_turns() {
    use runtime::{
        contracts::session::{MessageContent, MessageDirection, SessionMessage},
        engine::{Delivery, sources},
    };
    let f = fixture();
    let read = r#"{"file_path":"main.rs"}"#;
    f.script.reply("r1", "Checking.", &[("c1", "Read", read)]);
    let gate = Gate::new();
    f.script.then(vec![
        Step::Gate(gate.clone()),
        Step::Complete(support::reply("r2", "Next.", &[("c2", "Read", read)])),
    ]);
    f.script.reply("r3", "Finished.", &[]);
    let text = "A background task ended. This notice comes from the harness, not from the user.\n\n<task-notification>\n<tool-use-id>c1</tool-use-id>\n<summary>Tests completed</summary>\n</task-notification>";
    thread::scope(|scope| {
        let drive = scope.spawn(|| f.drive("start", "Read this"));
        gate.reached();
        for (id, data) in [
            ("old", serde_json::json!({"job_wakeup":"old"})),
            (
                "new",
                serde_json::json!({"job_wakeup":"new","summary":"Finished tests","tool_call_id":"c1"}),
            ),
        ] {
            let content =
                MessageContent::new(text.to_owned(), sources::TOOL, None, None, Vec::new())
                    .unwrap();
            let message = SessionMessage::new(
                format!("task-notification-{id}"),
                MessageDirection::Instruction,
                Arc::new(content),
                0,
            )
            .unwrap();
            f.chats
                .engine()
                .deliver("chat", Delivery::new(message, sources::TOOL).data(data))
                .unwrap();
        }
        gate.open();
        assert_eq!(drive.join().unwrap(), Finish::Done);
    });
    f.script.reply("r4", "Understood.", &[]);
    assert_eq!(f.drive("next", text), Finish::Done);
    let mut transcript = Transcript::default();
    for event in f.events() {
        transcript.apply(&event);
    }
    let [first, second] = &transcript.turns[..] else {
        panic!("expected two prompts")
    };
    assert_eq!(second.prompt, text);
    assert_eq!(first.summary.as_deref(), Some("Finished."));
    let groups = transcript.turn_work(0).groups().collect::<Vec<_>>();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].message, Some("Checking."));
    assert!(
        matches!(groups[0].details, [Work::Tool(_), Work::Background(old), Work::Background(new)]
        if old == "Tests completed" && new == "Finished tests")
    );
    assert_eq!(groups[1].message, Some("Next."));
    assert!(matches!(groups[1].details, [Work::Tool(_)]));
}

#[test]
fn codex_agent_launch_shows_the_assignment_and_leaves_failed_calls_expandable() {
    use runtime::contracts::model::Assignment;
    for encoding in [Assignment::Encrypted, Assignment::Plaintext] {
        let dir = tempdir().unwrap();
        let chats = support::chats_with(&support::home(dir.path()));
        let mut binding = support::binding(dir.path());
        let model = "gpt-6.3-astra";
        binding.account.provider = "chatgpt".into();
        binding.config = syzygy_app_definitions::agents::Agent::plain("chatgpt", model)
            .definition(Some("primary"))
            .unwrap();
        chats.create("chat", &binding).unwrap();
        let script = Arc::new(Script::serving(model));
        let mut batch = support::reply(
            "batch",
            "",
            &[
                (
                    "a",
                    "spawn_agent",
                    r#"{"task_name":"scout","message":"Find the call sites","fork_turns":"none"}"#,
                ),
                (
                    "b",
                    "spawn_agent",
                    r#"{"task_name":"bad name","message":"Check the tests"}"#,
                ),
            ],
        );
        for call in &mut batch.calls {
            call.namespace = Some("collaboration".into());
        }
        batch.calls[0].assignment = Some(encoding);
        batch.calls[1].assignment = Some(runtime::contracts::model::Assignment::Encrypted);
        script.then(vec![Step::Complete(batch)]);
        script.child(vec![Step::Complete(support::reply("child", "Two.", &[]))]);
        let mut wait = support::reply("wait", "", &[("c", "wait_agent", "{}")]);
        wait.calls[0].namespace = Some("collaboration".into());
        script.then(vec![Step::Complete(wait)]);
        script.reply("answer", "Done.", &[]);
        let run = support::run(&binding, &script, &Arc::default(), false);
        assert_eq!(
            chats
                .drive("chat", run, Some(Prompt::new("in", "Delegate")))
                .unwrap(),
            Finish::Done
        );
        let mut transcript = Transcript::default();
        transcript.replay(chats.events("chat", 0).unwrap(), false);
        let group = transcript.turn_work(0).groups().next().unwrap();
        let [Work::Spawn(spawn)] = group.agents else {
            panic!("missing scout")
        };
        assert_eq!(spawn.name, "scout");
        let mut child = Transcript::default();
        child.replay(chats.events(&spawn.child, 0).unwrap(), false);
        let prompt = &child.turns[0].prompt;
        if encoding == Assignment::Encrypted {
            let placeholder = syzygy_harness::presentation::ENCRYPTED;
            assert_eq!(spawn.assignment, placeholder);
            assert!(
                prompt.contains(placeholder)
                    && prompt.contains("/root/scout")
                    && prompt.contains(model)
                    && !prompt.contains("Find the call sites"),
                "{prompt}"
            );
        } else {
            assert_eq!(spawn.assignment, "Find the call sites");
            assert_eq!(prompt, "Find the call sites");
        }
        assert!(
            matches!(group.details, [Work::Tool(t), ..] if t.id == "b" && t.result.is_some() && !t.arguments.contains("Check the tests") && t.arguments.contains("bad name"))
        );
    }
}

#[test]
fn agent_launches_group_in_call_order_and_split_the_remaining_tool_counts() {
    let f = fixture();
    let read = r#"{"file_path":"main.rs"}"#;
    f.script.reply(
        "r1",
        "Checking.",
        &[
            ("before", "Read", read),
            ("first", "Read", read),
            ("second", "Read", read),
            ("after", "Read", read),
        ],
    );
    f.script.reply("r2", "Ready.", &[]);
    assert_eq!(f.drive("first", "Read"), Finish::Done);
    let mut transcript = Transcript::default();
    for event in f.events() {
        transcript.apply(&event);
    }
    // Apply the typed launch records out of order to an existing batch of calls.
    // A further term for an existing child should stay an ordinary call.
    for (id, handle, name) in [
        ("second", "child-2", "Reviewer"),
        ("first", "child-1", "Scout"),
        ("after", "child-1#2", "Scout"),
    ] {
        transcript.work(0, &Fact::Awaiting(read::Awaiting {
            handle: handle.into(),
            kind: "agent".into(),
            call_id: Some(id.into()),
            tool: Some("Agent".into()),
            detail: serde_json::json!({"task_name": name, "role":"worker", "description":"Check files"}),
        }));
    }
    let work = transcript.turn_work(0);
    assert!(!work.active && work.visible(false) && work.group_toggles());
    assert_eq!(work.label().as_deref(), Some("2 tool calls"));
    let groups = work.groups().collect::<Vec<_>>();
    let [before, launches] = groups.as_slice() else {
        panic!("expected two groups")
    };
    assert_eq!(before.message, Some("Checking."));
    assert_eq!(before.label().as_deref(), Some("1 tool call"));
    assert!(matches!(before.details, [Work::Tool(t)] if t.id == "before"));
    assert_eq!(launches.start, 2);
    assert!(matches!(launches.agents, [Work::Spawn(a), Work::Spawn(b)]
        if a.name == "Scout" && a.child == "child-1" && b.name == "Reviewer" && b.child == "child-2"));
    assert_eq!(launches.label().as_deref(), Some("1 tool call"));
    assert!(matches!(launches.details, [Work::Tool(t)] if t.id == "after"));
}

#[test]
fn prompts_and_answers_stay_separate_from_work_during_streaming_and_replay() {
    let f = fixture();
    f.script.reply(
        "r1",
        "Reading the entry point.",
        &[("c1", "Read", r#"{"file_path":"main.rs"}"#)],
    );
    f.script.reply("r2", "The entry point is empty.", &[]);
    assert_eq!(f.drive("first", "Read main.rs"), Finish::Done);
    let events = f.events();
    let last = events
        .iter()
        .rposition(|event| event.fact.message().is_some())
        .unwrap();

    let mut transcript = Transcript::default();
    for event in &events[..last] {
        transcript.apply(event);
    }
    let turn = &transcript.turns[0];
    assert_eq!(turn.prompt, "Read main.rs");
    assert_eq!(
        transcript.turn_work(0).label().as_deref(),
        Some("1 tool call")
    );
    assert!(turn.summary.is_none());
    let [Work::Message(_), Work::Tool(call)] = &turn.work[..] else {
        panic!("one request, start and result should render as a single call");
    };
    assert_eq!(call.id, "c1");
    assert_eq!(call.caption, "Read · main.rs");
    assert!(call.started);
    assert_eq!(call.arguments, r#"{"file_path":"main.rs"}"#);
    assert!(call.result.as_ref().unwrap().contains("fn main() {}"));
    {
        let mut groups = transcript.turn_work(0).groups();
        let group = groups.next().unwrap();
        assert_eq!(group.message, Some("Reading the entry point."));
        assert!(matches!(group.details, [Work::Tool(_)]));
        assert_eq!(group.label().as_deref(), Some("1 tool call"));
        assert!(groups.next().is_none());
    }
    let live = transcript.streaming().unwrap();
    live.partial = "The entry".into();
    live.thinking = "Checking the answer.".into();
    {
        let groups = transcript.turn_work(0).groups().collect::<Vec<_>>();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].label().as_deref(), Some("1 tool call"));
        assert!(groups[0].thinking.is_empty());
        assert_eq!(groups[1].message, Some("The entry"));
        assert!(groups[1].details.is_empty());
        assert_eq!(groups[1].label().as_deref(), Some("Thinking…"));
    }
    for event in &events[last..] {
        transcript.apply(event);
    }
    let counts = transcript.usage.breakdown(0);
    assert!(counts[2] > 0 && counts[3] > 0 && counts[4] > 0);
    for event in &events {
        transcript.apply(event);
    }
    assert_eq!(transcript.usage.breakdown(0), counts);
    let turn = &transcript.turns[0];
    assert_eq!(turn.prompt, "Read main.rs");
    assert_eq!(
        transcript.turn_work(0).label().as_deref(),
        Some("1 tool call")
    );
    assert!(turn.partial.is_empty());
    assert_eq!(turn.summary.as_deref(), Some("The entry point is empty."));
    assert_eq!(turn.ending, None);
    // A refresh or a later turn must not double count prior work.
    for event in &events {
        transcript.apply(event);
    }
    f.script.reply("r3", "Nothing else.", &[]);
    assert_eq!(f.drive("second", "What next?"), Finish::Done);
    for event in f.chats.events("chat", transcript.position).unwrap() {
        transcript.apply(&event);
    }
    assert_eq!(
        transcript.turn_work(0).label().as_deref(),
        Some("1 tool call")
    );
    assert_eq!(transcript.turn_work(1).label(), None);
    assert_eq!(
        transcript.turns[1].summary.as_deref(),
        Some("Nothing else.")
    );

    let mut reopened = Transcript::default();
    for event in f.events() {
        reopened.apply(&event);
    }
    assert_eq!(reopened.turns[0].prompt, "Read main.rs");
    assert_eq!(
        reopened.turn_work(0).label().as_deref(),
        Some("1 tool call")
    );
    assert_eq!(reopened.turns[0].work.len(), 2);
    assert_eq!(reopened.turns.len(), 2);
}

#[test]
fn reasoning_moves_from_the_live_disclosure_to_the_saved_work() {
    let f = fixture();
    f.script.reply("r1", "Answer.", &[]);
    f.drive("first", "Question");
    let mut transcript = Transcript::default();
    for mut event in f.events() {
        if let Fact::Reply(reply) = &mut event.fact {
            let turn = transcript.streaming().unwrap();
            turn.thinking = "Checking".into();
            assert_eq!(
                transcript.turn_work(0).label().as_deref(),
                Some("Thinking…")
            );
            reply.reasoning = "Checking the result.".into();
        }
        transcript.apply(&event);
    }
    let turn = &transcript.turns[0];
    assert!(turn.thinking.is_empty());
    assert_eq!(
        transcript.turn_work(0).label().as_deref(),
        Some("Work details")
    );
    assert!(matches!(&turn.work[..], [Work::Reasoning(text)] if text == "Checking the result."));
    assert_eq!(turn.summary.as_deref(), Some("Answer."));
}

#[test]
fn a_stopped_turn_folds_to_its_streamed_text() {
    let f = fixture();
    let gate = Gate::new();
    f.script.then(vec![
        Step::Text("It starts"),
        Step::Gate(Arc::clone(&gate)),
        Step::Complete(support::reply("r1", "It starts here", &[])),
    ]);
    let driving = {
        let (chats, binding, script) = (
            Arc::clone(&f.chats),
            f.binding.clone(),
            Arc::clone(&f.script),
        );
        thread::spawn(move || {
            let seen = Arc::new(Seen::default());
            let run = support::run(&binding, &script, &seen, false);
            chats.drive("chat", run, Some(Prompt::new("turn", "Explain")))
        })
    };
    gate.reached();
    let mut transcript = Transcript::default();
    for event in f.events() {
        transcript.apply(&event);
    }
    let turn = transcript.streaming().unwrap();
    turn.partial = "It starts".into();
    turn.thinking = "Reading".into();
    f.chats
        .engine()
        .control("chat", Control::new(Action::Stop))
        .unwrap();
    gate.open();
    assert_eq!(driving.join().unwrap().unwrap(), Finish::Done);
    for event in f.chats.events("chat", transcript.position).unwrap() {
        transcript.apply(&event);
    }
    let turn = &transcript.turns[0];
    assert_eq!(turn.ending, Some("Stopped"));
    assert_eq!(turn.summary.as_deref(), Some("It starts here"));
    assert!(turn.partial.is_empty() && turn.thinking.is_empty());
    assert_eq!(turn.prompt, "Explain");
}

#[test]
fn steering_ends_the_running_turn_and_the_reply_answers_the_new_one() {
    let f = fixture();
    let gate = Gate::new();
    f.script.reply(
        "working",
        "Reading.",
        &[("c1", "Read", r#"{"file_path":"main.rs"}"#)],
    );
    f.script.then(vec![
        Step::Text("Partial "),
        Step::Gate(Arc::clone(&gate)),
        Step::Complete(support::reply("r1", "Partial answer", &[])),
    ]);
    f.script.reply("r2", "Answering both.", &[]);
    let driving = {
        let (chats, binding, script) = (
            Arc::clone(&f.chats),
            f.binding.clone(),
            Arc::clone(&f.script),
        );
        thread::spawn(move || {
            let seen = Arc::new(Seen::default());
            let run = support::run(&binding, &script, &seen, false);
            chats.drive("chat", run, Some(Prompt::new("first", "First question")))
        })
    };
    gate.reached();
    f.chats
        .engine()
        .send("chat", "second", "Actually, this", Value::Null)
        .unwrap();
    // Snapshot the live turn, then release the provider before replaying it.
    // Cold tokenizer initialization can outlast the engine's steering poll.
    let streaming = f.events();
    gate.open();
    let mut transcript = Transcript::default();
    for event in streaming {
        transcript.apply(&event);
    }
    // Output still streaming belongs to the request the first turn started.
    assert_eq!(transcript.streaming().unwrap().id, "first");
    // The new input folds the old work before its interrupted reply lands.
    let prior = transcript.turn_work(0);
    assert!(!prior.visible(false));
    assert!(prior.visible(true));
    assert_eq!(prior.label().as_deref(), Some("1 tool call"));
    assert_eq!(prior.groups().next().unwrap().message, Some("Reading."));
    assert!(transcript.turn_work(1).visible(false));
    assert_eq!(driving.join().unwrap().unwrap(), Finish::Done);
    for event in f.chats.events("chat", transcript.position).unwrap() {
        transcript.apply(&event);
    }
    let [first, second] = &transcript.turns[..] else {
        panic!("expected two turns");
    };
    assert_eq!(
        (first.ending, first.summary.as_deref()),
        (None, Some("Partial answer"))
    );
    assert_eq!(first.takeover, Some(Takeover::Interrupted));
    assert_eq!(second.takeover, None);
    assert!(transcript.interrupts(1) && !transcript.interrupts(0));
    assert_eq!(
        (second.ending, second.summary.as_deref()),
        (None, Some("Answering both."))
    );
    assert_eq!(transcript.streaming().unwrap().id, "second");
    assert!(!transcript.turn_work(1).visible(false));
}

#[test]
fn disconnects_show_only_the_current_reconnect_attempt() {
    let f = fixture();
    for _ in 0..2 {
        f.script.then(vec![Step::Refuse(ProviderError::disconnected(
            "A long provider error\nwith multiple lines",
        ))]);
    }
    f.script.reply("reconnected", "Back online.", &[]);
    assert_eq!(f.drive("first", "Question"), Finish::Done);
    let mut transcript = Transcript::default();
    let mut statuses = Vec::new();
    for event in f.events() {
        transcript.apply(&event);
        if let Some(status) = transcript.retry() {
            statuses.push(super::super::retry::RetryLine::new(0, status).text(status.at));
        }
    }
    statuses.dedup();
    assert_eq!(
        statuses,
        ["Reconnecting · attempt 1", "Reconnecting · attempt 2"]
    );
    assert!(transcript.retry().is_none());
    assert!(transcript.turns[0].work.is_empty());
    assert_eq!(transcript.turns[0].summary.as_deref(), Some("Back online."));
}

#[test]
fn filtered_turns_are_closed_with_or_without_partial_text() {
    let f = fixture();
    for (id, partial) in [("first", "A fragment"), ("second", "")] {
        let mut steps = Vec::new();
        if !partial.is_empty() {
            steps.push(Step::Text(partial));
        }
        steps.push(Step::Refuse(ProviderError::filtered(
            "Generation withheld.",
        )));
        f.script.then(steps);
        assert!(matches!(f.drive(id, "Question"), Finish::Blocked(_)));
    }
    let mut transcript = Transcript::default();
    for event in f.events() {
        transcript.apply(&event);
    }
    assert!(transcript.retry().is_none());
    assert_eq!(transcript.turns.len(), 2);
    for (turn, partial) in transcript.turns.iter().zip(["A fragment", ""]) {
        assert_eq!(turn.ending, Some("Filtered"));
        let fault = turn.fault.as_ref().unwrap();
        assert_eq!(fault.title, "Response filtered");
        assert!(fault.detail.contains("Generation withheld."));
        assert!(turn.work.is_empty());
        assert_eq!(turn.summary.as_deref(), Some(partial));
    }
}

#[test]
fn a_truncated_turn_keeps_the_fragment_separate_from_the_final_answer() {
    let f = fixture();
    f.script.then(vec![
        Step::Text("Fragment"),
        Step::Refuse(ProviderError::truncated("Output limit")),
    ]);
    f.script.reply("r2", "Done.", &[]);
    assert_eq!(f.drive("first", "Question"), Finish::Done);
    let mut transcript = Transcript::default();
    for event in f.events() {
        transcript.apply(&event);
    }
    let turn = &transcript.turns[0];
    assert!(transcript.retry().is_none());
    assert_eq!(turn.summary.as_deref(), Some("Done."));
    assert!(
        matches!(&turn.work[0], Work::Notice(n) if n.title.contains("output limit") && n.detail == "Fragment")
    );
}

#[test]
fn a_turn_a_stopped_process_cut_off_ends_as_interrupted() {
    let f = fixture();
    f.script.then(vec![Step::Text("Half an ans"), Step::Panic]);
    let crashed = catch_unwind(AssertUnwindSafe(|| f.drive("first", "Question")));
    assert!(crashed.is_err());
    let seen = Arc::new(Seen::default());
    let run = support::run(&f.binding, &f.script, &seen, false);
    assert_eq!(f.chats.drive("chat", run, None).unwrap(), Finish::Done);
    let mut transcript = Transcript::default();
    for event in f.events() {
        transcript.apply(&event);
    }
    let turn = &transcript.turns[0];
    assert_eq!(turn.ending, Some("Interrupted"));
    assert_eq!(turn.summary.as_deref(), Some("Half an ans"));
    let fault = turn.fault.as_ref().unwrap();
    assert_eq!(fault.level, Level::Interrupted);
    assert!(turn.work.is_empty());
}

#[test]
fn a_settings_change_is_noted_after_the_turn_it_follows() {
    use runtime::engine::configuration::PermissionMode;
    let f = fixture();
    let home = support::home(f._workspace.path());
    let change = |edit| {
        let plan = crate::settings::plan(&f.chats, &home, "chat", vec![edit]).unwrap();
        plan.unwrap().save(&f.chats, "chat").unwrap();
    };
    f.script.reply("r1", "Done.", &[]);
    f.script.reply("r2", "Done again.", &[]);
    f.drive("first", "One");
    change(crate::settings::Edit::Permissions(PermissionMode::ReadOnly));
    f.drive("second", "Two");
    let mut transcript = Transcript::default();
    for event in f.events() {
        transcript.apply(&event);
    }
    let notes = transcript.turns.iter().map(|turn| turn.notes.clone());
    assert_eq!(
        notes.collect::<Vec<_>>(),
        [vec!["Permissions: Ask → Read only".to_owned()], vec![]]
    );
}

#[test]
fn bulk_settlement_reopens_only_the_latest_target_when_resumed() {
    let f = fixture();
    for i in 0..3 {
        f.chats
            .engine()
            .send("chat", &format!("in-{i}"), "pending", Value::Null)
            .unwrap();
    }
    f.script.reply("r1", "answer", &[]);
    assert_eq!(f.drive("latest", "finish"), Finish::Done);
    let events = f.events();
    let inputs: Vec<_> = events
        .iter()
        .filter(|e| matches!(e.fact, Fact::Input(_)))
        .collect();
    assert_eq!(inputs.len(), 4);
    let mut transcript = Transcript::default();
    for input in &inputs {
        transcript.apply(input);
    }
    let through = inputs[1].position;
    let pos = transcript.position;
    let mut event = Event {
        conversation: "chat".into(),
        id: "ack".into(),
        position: pos + 1,
        fact: Fact::Acknowledged(through),
    };
    transcript.apply(&event);
    assert!(
        transcript.turns[..2]
            .iter()
            .all(|t| t.ending == Some("Acknowledged"))
    );
    assert!(transcript.turns[2..].iter().all(|t| t.summary.is_none()));
    event.position += 1;
    event.fact = Fact::Control(read::ControlRequest {
        request: "stop".into(),
        action: read::ControlAction::Stop,
        epoch: None,
        detail: Value::Null,
    });
    transcript.apply(&event);
    assert!(
        transcript.turns[2..]
            .iter()
            .all(|t| t.ending == Some("Stopped"))
    );
    event.position += 1;
    event.fact = events
        .iter()
        .find(|e| matches!(e.fact, Fact::RequestStarted(_)))
        .unwrap()
        .fact
        .clone();
    transcript.apply(&event);
    assert!(transcript.turns[3].summary.is_none());
    assert_eq!(transcript.turns[2].ending, Some("Stopped"));
    event.position += 1;
    event.fact = Fact::Acknowledged(pos);
    transcript.apply(&event);
    assert_eq!(transcript.turns[3].ending, Some("Acknowledged"));
}

/// What a host appends to the chat by itself. Only an incoming message
/// starts work again.
fn deliver(f: &Fixture, id: &str, source: &str, data: Value) {
    use runtime::{
        contracts::session::{MessageContent, MessageDirection, SessionMessage},
        engine::{Delivery, sources},
    };
    let direction = if source == sources::TOOL {
        MessageDirection::Instruction
    } else {
        MessageDirection::Incoming
    };
    let content = MessageContent::new(id, source, None, None, vec![]).unwrap();
    let message = SessionMessage::new(id, direction, Arc::new(content), 0).unwrap();
    f.chats
        .engine()
        .deliver("chat", Delivery::new(message, source).data(data))
        .unwrap();
}

fn applied(events: Vec<Event>) -> Transcript {
    let mut transcript = Transcript::default();
    for event in events {
        transcript.apply(&event);
    }
    transcript
}

#[test]
fn a_resumed_turn_keeps_its_answer_above_what_arrived_later() {
    let f = fixture();
    let read = r#"{"file_path":"main.rs"}"#;
    f.script.reply("r1", "Checking.", &[("c1", "Read", read)]);
    f.script.reply("r2", "First answer.", &[]);
    assert_eq!(f.drive("first", "Read this"), Finish::Done);
    let answered = applied(f.events()).turns[0].through;
    assert!(answered.is_some());
    for id in ["Tests finished", "Build finished"] {
        let data = serde_json::json!({"job_wakeup": id, "summary": id, "tool_call_id": "c1"});
        deliver(&f, id, runtime::engine::sources::TOOL, data);
    }
    deliver(
        &f,
        "Host report",
        runtime::engine::sources::RUNTIME,
        Value::Null,
    );
    // The reply stays the turn's answer until work resumes.
    let waiting = applied(f.events());
    assert_eq!(waiting.turns[0].summary.as_deref(), Some("First answer."));
    f.script.reply("r3", "Looking.", &[("c2", "Read", read)]);
    f.script.reply("r4", "Both passed.", &[]);
    let seen = Arc::new(Seen::default());
    let run = support::run(&f.binding, &f.script, &seen, false);
    assert_eq!(f.chats.drive("chat", run, None).unwrap(), Finish::Done);
    let transcript = applied(f.events());
    let [turn] = &transcript.turns[..] else {
        panic!("a background task is not a prompt")
    };
    assert_eq!(turn.summary.as_deref(), Some("Both passed."));
    assert!(
        matches!(&turn.work[..], [
            Work::Message(first), Work::Tool(_),
            Work::Message(answer), Work::Background(tests), Work::Background(build), Work::Notice(report),
            Work::Message(next), Work::Tool(_),
        ] if first == "Checking." && answer == "First answer." && tests == "Tests finished"
            && build == "Build finished" && report.title == "Host report" && next == "Looking."),
        "{:?}",
        transcript
            .turn_work(0)
            .groups()
            .map(|g| g.message)
            .collect::<Vec<_>>()
    );

    // Midway, the earlier answer still offers its own fork.
    let events = f.events();
    let resumed = events
        .iter()
        .rposition(|e| matches!(&e.fact, Fact::RequestStarted(start) if start.own()))
        .unwrap();
    let first_resume = events[..resumed]
        .iter()
        .rposition(|e| matches!(&e.fact, Fact::RequestStarted(start) if start.own()))
        .unwrap();
    let live = applied(events[..=first_resume].to_vec());
    let update = live.turns[0].latest_update.unwrap();
    assert_eq!(Some(update.through), answered);
    assert_eq!(
        live.turns[0].reply_text(Some(update)),
        Some("First answer.")
    );
}

#[test]
fn steering_before_any_text_adds_no_words_to_the_conversation() {
    let f = fixture();
    let gate = Gate::new();
    f.script.then(vec![
        Step::Gate(Arc::clone(&gate)),
        Step::Complete(support::reply("r1", "", &[])),
    ]);
    f.script.reply("r2", "Answering both.", &[]);
    thread::scope(|scope| {
        let drive = scope.spawn(|| f.drive("first", "First question"));
        gate.reached();
        f.chats
            .engine()
            .send("chat", "second", "Actually, this", Value::Null)
            .unwrap();
        gate.open();
        assert_eq!(drive.join().unwrap(), Finish::Done);
    });
    let events = f.events();
    let cut = events
        .iter()
        .find_map(|e| match &e.fact {
            Fact::Reply(reply) if reply.interrupted => Some(reply),
            _ => None,
        })
        .unwrap();
    assert!(!cut.text().is_empty());
    assert_eq!(cut.written(), "");
    let transcript = applied(events);
    let first = &transcript.turns[0];
    assert!(first.summary.as_deref().unwrap_or_default().is_empty());
    assert_eq!(first.without_text(), "Interrupted");
    assert!(first.unanswered() && transcript.interrupts(1));
    assert!(first.fault.is_none() && first.work.is_empty());
}

#[test]
fn steering_during_a_tool_call_interrupts_the_turn_without_a_caption() {
    let f = fixture();
    let command = r#"{"command":"echo hello","description":"Say hello"}"#;
    f.script.reply("r1", "", &[("c1", "Bash", command)]);
    f.script.reply("r2", "Answering both.", &[]);
    // The call waits for approval while the operator sends something else.
    let chats = Arc::clone(&f.chats);
    let run = crate::chats::Run::new(
        &f.binding,
        f.script.clone(),
        |_| {},
        move |_, _| {
            chats
                .engine()
                .send("chat", "second", "Actually, this", Value::Null)
                .unwrap();
            Ok(false)
        },
        |_| {},
    )
    .unwrap();
    let input = Some(Prompt::new("first", "Say hello"));
    assert_eq!(f.chats.drive("chat", run, input).unwrap(), Finish::Done);
    let transcript = applied(f.events());
    let [first, second] = &transcript.turns[..] else {
        panic!("expected two turns")
    };
    assert_eq!(first.takeover, Some(Takeover::Interrupted));
    assert!(first.ending.is_none() && first.fault.is_none());
    assert!(first.unanswered() && transcript.interrupts(1));
    assert_eq!(
        transcript.turn_work(0).label().as_deref(),
        Some("1 tool call")
    );
    assert_eq!(second.summary.as_deref(), Some("Answering both."));
}

#[test]
fn messages_answered_together_interrupt_nothing() {
    let f = fixture();
    for (id, text) in [("first", "Question"), ("second", "And another")] {
        f.chats
            .engine()
            .send("chat", id, text, Value::Null)
            .unwrap();
    }
    f.script.reply("r1", "Both answered.", &[]);
    assert_eq!(f.drive("third", "One more"), Finish::Done);
    let mut transcript = applied(f.events());
    let taken: Vec<_> = transcript.turns.iter().map(|t| t.takeover).collect();
    let together = Some(Takeover::Together);
    assert_eq!(taken, [together, together, None]);
    assert!((0..3).all(|i| !transcript.interrupts(i)));

    // An agent's message in between doesn't hide what the operator cut off.
    transcript.turns[0].takeover = Some(Takeover::Interrupted);
    transcript.turns[1].sender = Some("agent".into());
    transcript.turns[1].operator = false;
    assert!(transcript.interrupts(2) && !transcript.interrupts(1));
}

#[test]
fn a_prompt_sent_during_a_call_waits_for_it_without_ending_the_turn() {
    let f = fixture();
    let read = r#"{"file_path":"main.rs"}"#;
    f.script.reply("r1", "Reading.", &[("c1", "Read", read)]);
    f.script.reply("r2", "Done.", &[]);
    f.drive("first", "Read this");
    let events = f.events();
    let started = events
        .iter()
        .position(|e| matches!(e.fact, Fact::CallStarted(_)))
        .unwrap();
    let mut transcript = applied(events[..=started].to_vec());
    assert!(!transcript.waits_for_calls(0));
    let mut next = events
        .iter()
        .find(|e| matches!(e.fact, Fact::Input(_)))
        .unwrap()
        .clone();
    next.position = transcript.position + 1;
    if let Fact::Input(input) = &mut next.fact {
        let content = Arc::clone(input.message.content());
        input.message = runtime::contracts::session::SessionMessage::new(
            "second",
            runtime::contracts::session::MessageDirection::Incoming,
            content,
            next.position,
        )
        .unwrap();
    }
    transcript.apply(&next);
    assert!(transcript.waits_for_calls(1));
    assert!(transcript.turns[0].ending.is_none());
    let mut result = events
        .iter()
        .find(|e| matches!(e.fact, Fact::CallResult(_)))
        .unwrap()
        .clone();
    result.position = transcript.position + 1;
    transcript.apply(&result);
    assert!(!transcript.waits_for_calls(1));
}

#[test]
fn a_rejected_request_blocks_its_turn_until_work_goes_on() {
    use crate::chats::blocked_message;
    let f = fixture();
    f.script.then(vec![
        Step::Text("Half"),
        Step::Refuse(ProviderError::rejected("unknown field").with_status(400)),
    ]);
    let Finish::Blocked(reason) = f.drive("first", "Question") else {
        panic!("a rejection blocks the chat")
    };
    let mut transcript = applied(f.events());
    let fault = transcript.turns[0].fault.clone().unwrap();
    assert_eq!(
        (fault.title.as_str(), fault.detail.as_str(), fault.level),
        (
            "Request rejected",
            "unknown field (HTTP 400)",
            Level::Blocked
        )
    );
    assert_eq!(
        fault.guidance(),
        "unknown field (HTTP 400). Send a new message to continue."
    );
    // The composer would only repeat what the transcript now ends with.
    assert!(transcript.explains(&blocked_message(&reason)));
    assert!(!transcript.explains("Another problem"));
    assert_eq!(transcript.turns[0].summary.as_deref(), Some("Half"));
    f.script.reply("r2", "Better.", &[]);
    assert_eq!(f.drive("second", "Try again"), Finish::Done);
    for event in f.events() {
        transcript.apply(&event);
    }
    assert_eq!(transcript.turns[0].fault, Some(fault));
    assert!(transcript.turns[1].fault.is_none());
    assert!(!transcript.explains(&blocked_message(&reason)));
}

#[test]
fn an_interruption_folds_into_the_work_once_the_turn_resumes() {
    let f = fixture();
    let read = r#"{"file_path":"main.rs"}"#;
    f.script.reply("r1", "Reading.", &[("c1", "Read", read)]);
    f.script.then(vec![Step::Panic]);
    let crashed = catch_unwind(AssertUnwindSafe(|| f.drive("first", "Question")));
    assert!(crashed.is_err());
    let seen = Arc::new(Seen::default());
    let run = support::run(&f.binding, &f.script, &seen, false);
    f.chats.drive("chat", run, None).unwrap();
    let events = f.events();
    let mut transcript = applied(events.clone());
    assert_eq!(
        transcript.turns[0].fault.as_ref().unwrap().level,
        Level::Interrupted
    );
    assert_eq!(
        transcript.turn_work(0).label().as_deref(),
        Some("1 tool call")
    );
    let mut again = events
        .iter()
        .find(|e| matches!(e.fact, Fact::RequestStarted(_)))
        .unwrap()
        .clone();
    again.position = transcript.position + 1;
    transcript.apply(&again);
    let turn = &transcript.turns[0];
    assert!(turn.fault.is_none() && turn.ending.is_none());
    assert!(matches!(turn.work.last(), Some(Work::Notice(n)) if n.level == Level::Interrupted));
    assert_eq!(
        transcript.turn_work(0).label().as_deref(),
        Some("1 tool call · 1 issue")
    );
}

#[test]
fn agents_report_how_they_ended_on_their_own_row() {
    for fails in [false, true] {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (chats, binding) = support::delegating(&root, "ask");
        let script = Arc::new(Script::default());
        let task = r#"{"description":"Count files","prompt":"Count.","subagent_type":"helper","run_in_background":true}"#;
        script.reply("r1", "Delegating.", &[("a", "Agent", task)]);
        // An agent that ended before the second request would be part of it,
        // and leave nothing for a third.
        let asked = support::Gate::new();
        script.then(vec![
            Step::Release(Arc::clone(&asked)),
            Step::Complete(support::reply("r2", "Started.", &[])),
        ]);
        script.reply("r3", "All done.", &[]);
        let end = if fails {
            Step::Refuse(ProviderError::rejected("no such\n model").with_status(404))
        } else {
            Step::Complete(support::reply("child", "Four.", &[]))
        };
        script.child(vec![Step::Gate(asked), end]);
        let run = support::run(&binding, &script, &Arc::default(), false);
        let input = Some(Prompt::new("in", "Delegate"));
        assert_eq!(chats.drive("chat", run, input).unwrap(), Finish::Done);
        let events = chats.events("chat", 0).unwrap();
        assert!(events.iter().any(|e| matches!(e.fact, Fact::Returned(_))));
        let transcript = applied(events);
        let [turn] = &transcript.turns[..] else {
            panic!("a returning agent is not a prompt")
        };
        let launch = turn
            .work
            .iter()
            .find_map(|work| match work {
                Work::Spawn(launch) => Some(launch),
                _ => None,
            })
            .unwrap();
        let expected = fails.then_some("no such model (HTTP 404)");
        assert_eq!(launch.problem.as_deref(), expected);
        // Nothing about the agent is worded like part of the conversation.
        let words: Vec<_> = turn
            .work
            .iter()
            .filter_map(|work| match work {
                Work::Message(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(words, ["Delegating.", "Started."]);
        assert_eq!(turn.summary.as_deref(), Some("All done."));
        assert!(!turn.work.iter().any(|w| matches!(w, Work::Background(_))));
        assert!(
            turn.work
                .iter()
                .all(|w| !matches!(w, Work::Notice(n) if n.level != Level::Activity))
        );
    }
}

#[test]
fn a_child_without_a_row_leaves_one_compact_entry() {
    use runtime::{
        contracts::session::{MessageContent, MessageDirection, SessionMessage},
        engine::sources,
    };
    let f = fixture();
    f.script.reply("r1", "Ready.", &[]);
    f.drive("first", "Go");
    let mut transcript = applied(f.events());
    let Fact::Input(sample) = f
        .events()
        .into_iter()
        .map(|e| e.fact)
        .find(|fact| matches!(fact, Fact::Input(_)))
        .unwrap()
    else {
        unreachable!()
    };
    let long = "A host's own outcome. ".repeat(20);
    let mut returned = |child: &str, status, text: &str, fields: Value| {
        let fields = fields.as_object().cloned();
        let content = MessageContent::new(text, sources::CHILD, None, fields, vec![]).unwrap();
        let mut message = sample.clone();
        message.message =
            SessionMessage::new(child, MessageDirection::Incoming, Arc::new(content), 0).unwrap();
        transcript.work(
            0,
            &Fact::Returned(read::Returned {
                message,
                handle: child.into(),
                child: child.into(),
                term: 1,
                status,
            }),
        );
        match transcript.turns[0].work.pop() {
            Some(Work::Notice(notice)) => Some((notice.title, notice.detail, notice.level)),
            None => None,
            _ => panic!("expected a compact entry"),
        }
    };
    let failed = serde_json::json!({"workflow": "review", "reason": "No reviewers"});
    assert_eq!(
        returned("run", Some(Lifecycle::Failed), "Workflow ended.", failed),
        Some((
            "Workflow review failed".into(),
            "No reviewers".into(),
            Level::Issue
        ))
    );
    let done = serde_json::json!({"role": "helper", "result": "Four."});
    assert_eq!(
        returned(
            "agent",
            Some(Lifecycle::Completed),
            "Sub-agent ended.",
            done
        ),
        Some((
            "Agent helper finished".into(),
            "Four.".into(),
            Level::Activity
        ))
    );
    let (title, detail, level) = returned("host", None, &long, Value::Null).unwrap();
    assert!(title.ends_with('…') && title.chars().count() < 80);
    assert_eq!((detail, level), (long, Level::Activity));
}
