//! Context compaction on the in-memory log: usage notices, checkpoints from
//! the capacity backstop and the compact tool, the view after a checkpoint
//! and after restarts, rejected and failed summaries, context that cannot
//! fit, outstanding calls across a checkpoint, the evidence ranker, chunked
//! compaction across a yield, recovery of a cut-off summary, and FCA's pure
//! retiring and evidence rules.
//!
//! The test host counts one token per `~`, so every budget is exact.

mod support;

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use serde_json::{Map, Value, json};
use support::{Gate, ManualClock, Script, Step, incoming, lock, reply, texts_of};
use syzygy_runtime_contracts::{
    MessageDirection,
    model::{
        Increment, ModelItem, Part, ProviderError, RequestOptions, Support, TokenUsage, ToolChoice,
        Transport,
    },
    session::{MessageContent, SessionMessage, ToolRequest, correlation},
};
use syzygy_runtime_engine::{
    Activity, Compaction, ContextPolicy, Conversation, Delivery, Ended, Engine, EvidenceRanker,
    Host, HostError, Model, Operation, Pending, Settings, ToolContext, ToolOutcome, ToolSet,
    ToolSpec, TurnOutcome, Turned, Window, estimate_tokens, kinds, retiring_prefix,
    select_evidence,
};
use syzygy_runtime_storage::{Entry, Log, MemoryLog, Metadata, Query};

const INSTRUCTIONS: &str = "Exact configured system instruction.";
const SUMMARIZE: &str = "Create a concise continuation checkpoint for this same task.";
const SUMMARY: &str = "Objective: preserve the operator's constraint. Progress: read evidence. Next: inspect job-keep.";

/// FCA's test policy: an input limit of 6,000 tokens.
fn policy() -> ContextPolicy {
    ContextPolicy {
        window_tokens: 12_000,
        output_tokens: 1_000,
        summary_tokens: 1_500,
        recent_tokens: 1_000,
        evidence_tokens: 500,
        reserve_tokens: 5_000,
    }
}

/// The script, with every capability, so a summary request carries its
/// limits.
struct Capable(Arc<Script>);

impl Transport for Capable {
    fn connection(&self) -> &str {
        self.0.connection()
    }

    fn support(&self) -> Support {
        Support {
            freeform_tools: true,
            tool_choice: true,
            max_output_tokens: true,
            json_output: true,
            reasoning: vec!["low".into(), "high".into()],
            incremental: vec![Increment::Reasoning],
            ..Support::basic()
        }
    }

    fn send(
        &self,
        body: syzygy_runtime_contracts::model::Body,
        account: &syzygy_runtime_contracts::model::Account,
    ) -> Result<syzygy_runtime_contracts::model::EventStream, ProviderError> {
        self.0.send(body, account)
    }
}

struct CompactingHost {
    usage_notices: AtomicBool,
    script: Arc<Script>,
    tools: Arc<ToolSet>,
    compaction: Mutex<Option<Compaction>>,
    ranker: Mutex<Option<Arc<dyn EvidenceRanker>>>,
}

use crate::support::scripted;

impl Host for CompactingHost {
    fn resources(
        &self,
        conversation: &Conversation,
        _: Option<&syzygy_runtime_engine::configuration::Configuration>,
    ) -> Result<syzygy_runtime_engine::configuration::Resources, HostError> {
        scripted::resources_with_usage(
            conversation,
            Model {
                provider: Arc::new(Capable(Arc::clone(&self.script))),
                profile: "test-profile".into(),
                options: RequestOptions {
                    instructions: Some(INSTRUCTIONS.into()),
                    ..RequestOptions::default()
                },
            },
            Arc::clone(&self.tools),
            lock(&self.compaction).clone().map(|mut c| {
                c.instructions = format!(
                    "{}\n\nKeep the summary under {} tokens.",
                    c.instructions.trim_end(),
                    c.policy.summary_tokens / 2
                );
                c
            }),
            self.usage_notices.load(Ordering::Relaxed),
        )
    }

    fn evidence_ranker(&self, _: &Conversation) -> Option<Arc<dyn EvidenceRanker>> {
        lock(&self.ranker).clone()
    }

    fn estimate_tokens(&self, text: &str) -> usize {
        text.matches('~').count()
    }
}

/// `echo`, `submit` (answers later), `count` (counts its runs), `picture`
/// (returns an image) and the engine's compact tool under FCA's name.
fn tools(runs: Arc<AtomicUsize>) -> ToolSet {
    let mut set = ToolSet::new("test", "Tools for tests.");
    let spec = |name: &str, operation, parameters| ToolSpec {
        name: name.into(),
        description: format!("The {name} test tool."),
        parameters,
        operation,
        strict: false,
    };
    let text =
        json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]});
    set.add(
        spec("echo", Operation::Read, text),
        |_: &ToolContext, arguments: &Map<String, Value>| {
            Ok(ToolOutcome::ok(
                arguments["text"].as_str().unwrap_or_default(),
            ))
        },
    )
    .unwrap();
    set.add(
        spec("submit", Operation::Execute, json!({"type": "object"})),
        |context: &ToolContext, _: &Map<String, Value>| {
            let handle = format!("job-{}", context.call_id);
            Ok(ToolOutcome::pending(
                format!("Submitted {handle}."),
                Pending::new(handle, "job"),
            ))
        },
    )
    .unwrap();
    set.add(
        spec("count", Operation::Write, json!({"type": "object"})),
        move |_: &ToolContext, _: &Map<String, Value>| {
            runs.fetch_add(1, Ordering::SeqCst);
            Ok(ToolOutcome::ok("Counted."))
        },
    )
    .unwrap();
    // An image whose bytes are tildes, so counting them would show.
    set.add(
        spec("picture", Operation::Read, json!({"type": "object"})),
        |_: &ToolContext, _: &Map<String, Value>| {
            Ok(ToolOutcome::ok("Pictured.").with_part(Part::Image {
                media_type: "image/png".into(),
                data: "~".repeat(2_000),
            }))
        },
    )
    .unwrap();
    set.add_compact(
        "compact_context",
        "Request a context checkpoint at the next safe model boundary.",
    )
    .unwrap();
    set
}

struct F {
    engine: Engine,
    script: Arc<Script>,
    host: Arc<CompactingHost>,
    log: Arc<dyn Log>,
    runs: Arc<AtomicUsize>,
}

fn open(log: Arc<dyn Log>, policy: Option<ContextPolicy>, max_iterations: usize) -> F {
    let script = Arc::new(Script::default());
    let runs = Arc::new(AtomicUsize::new(0));
    let host = Arc::new(CompactingHost {
        usage_notices: AtomicBool::new(true),
        script: Arc::clone(&script),
        tools: Arc::new(tools(Arc::clone(&runs))),
        compaction: Mutex::new(policy.map(|policy| Compaction {
            policy,
            instructions: SUMMARIZE.into(),
        })),
        ranker: Mutex::new(None),
    });
    let settings = Settings {
        max_iterations,
        poll: Duration::ZERO,
        flush: Duration::ZERO,
        clock: ManualClock::new(),
        ..Settings::default()
    };
    let engine = Engine::new(
        Arc::clone(&log),
        "tests",
        Arc::clone(&host) as Arc<dyn Host>,
        settings,
    )
    .unwrap();
    F {
        engine,
        script,
        host,
        log,
        runs,
    }
}

/// A chat on a fresh log, with FCA's test policy.
fn fixture() -> F {
    let f = open(Arc::new(MemoryLog::default()), Some(policy()), 64);
    f.chat("chat");
    f
}

impl F {
    fn chat(&self, id: &str) {
        self.engine
            .create_chat(id, Metadata::new(), Map::new())
            .unwrap();
    }

    fn sync_compaction(&self, chat: &str) {
        // Test setup switches compaction through the same typed setting as a user.
        if let Ok(current) = self.engine.configuration_at(chat, u64::MAX) {
            use syzygy_runtime_engine::configuration::Compaction as Mode;
            let desired = if lock(&self.host.compaction).is_some() {
                Mode::Summary {
                    threshold: 1.0.into(),
                }
            } else {
                Mode::None
            };
            if desired != current.effective.resolved.compaction {
                let candidate = current.config.with_compaction(desired).unwrap();
                self.engine
                    .change_assignment(chat, current.position, &candidate, chat)
                    .unwrap();
            }
        }
    }
    fn turn(&self, chat: &str) -> TurnOutcome {
        self.sync_compaction(chat);
        match self.engine.turn(chat).unwrap() {
            Turned::Ran(outcome) => outcome,
            Turned::Busy => panic!("the conversation was busy"),
        }
    }

    fn send(&self, chat: &str, id: &str, text: &str) {
        self.engine.send(chat, id, text, Value::Null).unwrap();
    }

    fn compacting(&self, on: Option<ContextPolicy>) {
        *lock(&self.host.compaction) = on.map(|policy| Compaction {
            policy,
            instructions: SUMMARIZE.into(),
        });
    }

    /// Queue a reply whose text is made at run time.
    fn say(&self, id: &str, text: &str) {
        self.script.then(vec![Step::Complete(reply(id, text, &[]))]);
    }

    /// Run `work` with compaction off.
    fn quietly(&self, chat: &str, work: impl FnOnce()) {
        let saved = lock(&self.host.compaction).take();
        work();
        *lock(&self.host.compaction) = saved;
        self.sync_compaction(chat);
    }

    /// From zero, an assignment; then exchanges the model has seen, each an
    /// input and a reply holding `tildes` tokens. Made with compaction off.
    fn seed(&self, chat: &str, from: usize, count: usize, tildes: usize) {
        self.quietly(chat, || {
            if from == 0 {
                self.script.reply("assigned", "Understood.", &[]);
                self.send(
                    chat,
                    "assignment",
                    "Original assignment: preserve constraint and job-keep.",
                );
                assert_eq!(self.turn(chat).requests, 1);
            }
        });
        self.seed_each(chat, from, &vec![tildes; count]);
    }

    fn seed_each(&self, chat: &str, from: usize, tildes: &[usize]) {
        self.quietly(chat, || {
            for (offset, size) in tildes.iter().enumerate() {
                let n = from + offset;
                self.say(
                    &format!("r{n}"),
                    &format!("evidence-{n}: {}", "~".repeat(*size)),
                );
                self.send(
                    chat,
                    &format!("input-{n}"),
                    &format!("Record evidence {n}."),
                );
                assert_eq!(self.turn(chat).requests, 1);
            }
        });
    }

    /// Summary requests: those offered no tools.
    fn summaries(&self) -> Vec<(Vec<ModelItem>, RequestOptions)> {
        let requests = self.script.requests();
        self.script
            .options()
            .into_iter()
            .zip(requests)
            .filter(|(options, _)| options.tools.is_empty())
            .map(|(options, history)| (history, options))
            .collect()
    }

    /// The conversation's own requests.
    fn requests(&self) -> Vec<Vec<ModelItem>> {
        let requests = self.script.requests();
        self.script
            .options()
            .into_iter()
            .zip(requests)
            .filter(|(options, _)| !options.tools.is_empty())
            .map(|(_, history)| history)
            .collect()
    }

    fn entries(&self, chat: &str) -> Vec<Entry> {
        self.engine.entries(chat, Window::default()).unwrap()
    }

    /// The input the conversation's newest own request covered.
    fn consumed(&self, chat: &str) -> u64 {
        self.entries(chat)
            .iter()
            .rev()
            .find(|entry| entry.kind == kinds::MODEL && !entry.metadata.contains_key("purpose"))
            .map_or(0, |entry| entry.body["through"].as_u64().unwrap())
    }

    /// Model entries with this purpose, and their ends.
    fn audits(&self, chat: &str, purpose: &str) -> Vec<(Entry, Option<Entry>)> {
        let entries = self.entries(chat);
        entries
            .iter()
            .filter(|entry| {
                entry.kind == kinds::MODEL
                    && entry.metadata.get("purpose").map(String::as_str) == Some(purpose)
            })
            .map(|start| {
                let end = entries
                    .iter()
                    .find(|entry| entry.answers.as_deref() == Some(start.id.as_str()))
                    .cloned();
                (start.clone(), end)
            })
            .collect()
    }

    fn message(&self, chat: &str, id: &str) -> Option<(String, Map<String, Value>)> {
        let messages = self.engine.messages(chat, Window::default()).unwrap();
        let stored = messages.into_iter().find(|stored| stored.id() == id)?;
        let content = stored.message.content();
        Some((
            content.text().to_owned(),
            content.result().cloned().unwrap_or_default(),
        ))
    }

    fn ids(&self, chat: &str) -> Vec<String> {
        self.entries(chat)
            .into_iter()
            .map(|entry| entry.id)
            .collect()
    }
}

/// The rows of a summary request's transcript.
fn transcript(history: &[ModelItem]) -> Vec<Value> {
    assert_eq!(history.len(), 1, "the retiring history travels as one item");
    let ModelItem::User(parts) = &history[0] else {
        panic!("the retiring history is data: {history:?}");
    };
    let [Part::Text { text }] = &parts[..] else {
        panic!("the retiring history is one text: {parts:?}");
    };
    let data: Value = serde_json::from_str(text).unwrap();
    data["transcript"].as_array().unwrap().clone()
}

fn row_ids(rows: &[Value]) -> Vec<&str> {
    rows.iter()
        .map(|row| row["message_id"].as_str().unwrap())
        .collect()
}

fn contains(history: &[ModelItem], text: &str) -> bool {
    texts_of(history).iter().any(|seen| seen.contains(text))
}

/// Assistant items that carry tool calls.
fn calls(history: &[ModelItem]) -> Vec<String> {
    history
        .iter()
        .filter_map(|item| match item {
            ModelItem::Assistant { reply, .. } => Some(reply),
            _ => None,
        })
        .flat_map(|reply| reply.calls.iter().map(|call| call.call_id.clone()))
        .collect()
}

#[test]
fn the_context_policy_has_fcas_budgets_and_rejects_impossible_ones() {
    let policy = ContextPolicy::default();
    assert_eq!(
        (
            policy.window_tokens,
            policy.output_tokens,
            policy.summary_tokens,
            policy.recent_tokens,
            policy.evidence_tokens,
            policy.reserve_tokens,
        ),
        (128_000, 32_768, 8_192, 15_000, 4_000, 16_000)
    );
    assert_eq!(policy.input_limit(), 79_232);
    assert!(policy.validate().is_ok());
    assert!(
        ContextPolicy {
            summary_tokens: 0,
            ..policy.clone()
        }
        .validate()
        .is_err()
    );
    assert!(
        ContextPolicy {
            window_tokens: 60_000,
            ..policy.clone()
        }
        .validate()
        .is_err(),
        "the input limit must leave room for a summary, evidence and recent history"
    );
    assert!(
        policy
            .describe("Request a checkpoint.")
            .starts_with("Request a checkpoint. Context window: 128000 tokens; automatic checkpoint input threshold: 79232 tokens.")
    );
    assert_eq!(estimate_tokens(""), 0);
    assert_eq!(
        estimate_tokens("abcd"),
        2,
        "a third of the bytes, rounded up"
    );
    assert_eq!(estimate_tokens("ééé"), 2, "bytes, not characters");

    // A host that does not compact gets no notices and no checkpoints.
    let f = open(Arc::new(MemoryLog::default()), None, 64);
    f.chat("chat");
    f.seed("chat", 0, 8, 1_000);
    assert!(f.engine.checkpoints("chat").unwrap().is_empty());
    assert!(
        f.ids("chat")
            .iter()
            .all(|id| !id.starts_with("notice:usage:"))
    );
}

#[test]
fn usage_notices_start_at_half_the_window_in_five_percent_steps() {
    let small = ContextPolicy {
        window_tokens: 1_000,
        output_tokens: 100,
        summary_tokens: 100,
        recent_tokens: 100,
        evidence_tokens: 50,
        reserve_tokens: 100,
    };
    let f = open(Arc::new(MemoryLog::default()), Some(small.clone()), 64);
    f.chat("chat");
    f.seed("chat", 0, 4, 100);
    f.script.reply("a", "Below half.", &[]);
    f.send("chat", "input-a", "Anything yet?");
    f.turn("chat");
    let notices = |f: &F| -> Vec<String> {
        f.ids("chat")
            .into_iter()
            .filter(|id| id.starts_with("notice:usage:"))
            .collect()
    };
    assert!(notices(&f).is_empty(), "no notice below half the window");

    f.seed("chat", 4, 1, 100);
    f.script.reply("b", "Done.", &[]);
    f.send("chat", "input-b", "And now?");
    assert_eq!(f.turn("chat").ended, Ended::Idle);
    let first = notices(&f);
    assert_eq!(first.len(), 1, "half the window: the first notice");
    let (text, result) = f.message("chat", &first[0]).unwrap();
    assert_eq!(
        text,
        "Context usage estimate; tokenization is approximate. Use compact_context when useful; the runtime also checkpoints at its capacity threshold."
    );
    assert_eq!(
        result["context_usage"],
        json!({
            "window_tokens": 1_000,
            "estimated_input_tokens": 500,
            "estimated_used_percent": 50.0,
            "reserved_output_tokens": 100,
            "reserved_safety_tokens": 100,
            "remaining_input_tokens": 300,
        })
    );
    let notice = f
        .entries("chat")
        .into_iter()
        .find(|entry| entry.id == first[0])
        .unwrap();
    assert_eq!(notice.metadata.get("wake"), None, "a notice never wakes");
    assert_eq!(notice.metadata["source"], "runtime");
    assert!(
        f.consumed("chat") >= notice.position,
        "the request that followed read the notice"
    );
    assert!(contains(f.requests().last().unwrap(), "context_usage"));

    f.say("c", &format!("Noted {}", "~".repeat(60)));
    f.send("chat", "input-c", "Still the same band?");
    f.turn("chat");
    assert_eq!(notices(&f).len(), 1, "one notice per band");

    f.script.reply("d", "Done.", &[]);
    f.send("chat", "input-d", "And now?");
    f.turn("chat");
    let all = notices(&f);
    assert_eq!(all.len(), 2, "the next 5% band");
    let (_, result) = f.message("chat", &all[1]).unwrap();
    assert_eq!(result["context_usage"]["estimated_input_tokens"], 560);
    assert_eq!(result["context_usage"]["estimated_used_percent"], 56.0);
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Idle);

    // A profile switch must also handle estimates already in the log.
    f.host.usage_notices.store(false, Ordering::Relaxed);
    f.seed("chat", 5, 1, 100);
    f.script.reply("e", "Done.", &[]);
    f.send("chat", "input-e", "Context usage estimate");
    f.turn("chat");
    assert_eq!(notices(&f), all, "no new notice in the next band");
    let request = f.requests().pop().unwrap();
    assert!(!contains(&request, "context_usage"));
    assert!(contains(&request, "Context usage estimate"));
}

#[test]
fn an_image_counts_by_its_size_and_its_bytes_never_reach_a_summary() {
    let policy = ContextPolicy {
        window_tokens: 3_200,
        output_tokens: 100,
        summary_tokens: 500,
        recent_tokens: 100,
        evidence_tokens: 50,
        reserve_tokens: 100,
    };
    let f = open(Arc::new(MemoryLog::default()), Some(policy), 64);
    f.chat("chat");
    f.script
        .reply("looks", "Looking.", &[("c1", "picture", "{}")]);
    f.script.reply("seen", "Seen.", &[]);
    f.send("chat", "input-1", "Show me.");
    assert_eq!(f.turn("chat").requests, 2);
    let usage: Vec<String> = f
        .ids("chat")
        .into_iter()
        .filter(|id| id.starts_with("notice:usage:"))
        .collect();
    assert_eq!(usage.len(), 1, "the image fills half the window");
    let (_, result) = f.message("chat", &usage[0]).unwrap();
    assert_eq!(
        result["context_usage"]["estimated_input_tokens"], 1_600,
        "an image counts by its size, not its bytes"
    );
    let seen = f.requests().pop().unwrap();
    let image = seen.iter().find_map(|item| match item {
        ModelItem::Assistant { results, .. } if !results.is_empty() => {
            results[0].output.parts.get(1).cloned()
        }
        _ => None,
    });
    assert!(
        matches!(image, Some(Part::Image { data, .. }) if data.len() == 2_000),
        "the model gets the whole image"
    );

    f.script.reply(
        "asks",
        "",
        &[(
            "compact-once",
            "compact_context",
            r#"{"focus":"the picture"}"#,
        )],
    );
    f.script.reply("summary-1", SUMMARY, &[]);
    f.script.reply("final", "Done", &[]);
    f.send("chat", "continue", "Continue");
    f.turn("chat");
    let summaries = f.summaries();
    assert_eq!(summaries.len(), 1);
    let rows = transcript(&summaries[0].0);
    let row = rows
        .iter()
        .find(|row| row["message_id"] == "result:c1")
        .expect("the image's result retires");
    assert_eq!(
        row["content"]["result"]["parts"],
        json!([{"type": "image", "media_type": "image/png"}]),
        "a summary reads that there was an image, without its bytes"
    );
    assert_eq!(f.engine.checkpoints("chat").unwrap().len(), 1);
}

#[test]
fn the_capacity_backstop_summarises_consumed_history_and_keeps_late_input() {
    let f = fixture();
    f.host.usage_notices.store(false, Ordering::Relaxed);
    let rule = SessionMessage::new(
        "rule",
        MessageDirection::Instruction,
        Arc::new(
            MessageContent::new("Workspace rule: cite sources.", "host", None, None, vec![])
                .unwrap(),
        ),
        0,
    )
    .unwrap();
    f.engine
        .deliver("chat", Delivery::new(rule, "host"))
        .unwrap();
    f.seed("chat", 0, 6, 1_000);
    let before = f.consumed("chat");
    f.send("chat", "continue", "Continue with the constraint.");
    let gate = Gate::new();
    let mut summary = reply("summary-1", SUMMARY, &[]);
    summary.usage = Some(Box::new(TokenUsage {
        output_tokens: Some(11),
        ..TokenUsage::default()
    }));
    f.script
        .then(vec![Step::Gate(Arc::clone(&gate)), Step::Complete(summary)]);
    f.script.reply("final", "Done", &[]);
    let engine = f.engine.clone();
    let running = thread::spawn(move || engine.turn("chat"));
    gate.reached();
    f.engine
        .deliver("chat", incoming("late", "late-runtime-evidence", "agent"))
        .unwrap();
    gate.open();
    let Turned::Ran(outcome) = running.join().unwrap().unwrap() else {
        panic!("busy");
    };
    assert_eq!((outcome.ended, outcome.requests), (Ended::Idle, 2));

    // The summary: the same model, no tools, the summary cap, the host's
    // instructions, and the retiring history as data.
    let summaries = f.summaries();
    assert_eq!(summaries.len(), 1);
    let (history, options) = &summaries[0];
    assert_eq!(
        options.instructions.as_deref(),
        Some(format!("{SUMMARIZE}\n\nKeep the summary under 750 tokens.").as_str())
    );
    assert!(options.tools.is_empty());
    assert_eq!(options.tool_choice, ToolChoice::None);
    assert_eq!(options.max_output_tokens, Some(1_500));
    let rows = transcript(history);
    let ids = row_ids(&rows);
    assert_eq!(ids[0], "assignment");
    assert!(ids.contains(&"input-5"));
    assert!(!ids.contains(&"rule"), "instructions are never retired");
    assert!(!ids.contains(&"continue"), "pending input is never retired");
    let texts: Vec<&str> = rows
        .iter()
        .map(|row| row["content"]["text"].as_str().unwrap())
        .collect();
    assert!(texts.iter().any(|text| text.starts_with("evidence-4:")));
    assert!(
        !texts.iter().any(|text| text.starts_with("evidence-5:")),
        "the recent tail stays in place"
    );
    assert!(
        rows.iter()
            .all(|row| row["content"]["result"].get("native").is_none()),
        "native replay evidence is not summary data"
    );

    // The checkpoint and the view it leaves.
    let checkpoints = f.engine.checkpoints("chat").unwrap();
    assert_eq!(checkpoints.len(), 1);
    let checkpoint = &checkpoints[0];
    assert_eq!((checkpoint.n, checkpoint.summary.as_str()), (1, SUMMARY));
    assert_eq!(checkpoint.message, "input-5");
    assert!(checkpoint.retained.is_empty() && checkpoint.requests.is_empty());
    assert!(f.ids("chat").contains(&"checkpoint:1".to_owned()));
    let request = f.requests().pop().unwrap();
    assert_eq!(
        request[0],
        ModelItem::Developer("Workspace rule: cite sources.".into())
    );
    assert!(matches!(&request[1], ModelItem::Assistant { reply, .. } if reply.text == SUMMARY));
    assert!(contains(&request, "evidence-5:"), "recent history stays");
    assert!(!contains(&request, "evidence-0:"));
    assert!(contains(&request, "Continue with the constraint."));
    assert!(contains(&request, "late-runtime-evidence"));
    assert_eq!(
        f.script.options().last().unwrap().instructions.as_deref(),
        Some(INSTRUCTIONS)
    );

    // The summary request is audited and consumed no input; the request
    // after it covered the late arrival.
    let audits = f.audits("chat", "summary");
    assert_eq!(audits.len(), 1);
    let (start, end) = &audits[0];
    assert_eq!(start.body["detail"]["checkpoint"], 1);
    let end = end.as_ref().unwrap();
    assert_eq!(end.body["outcome"], "completed");
    assert_eq!(end.body["usage"], json!({"output_tokens":11}));
    assert_eq!(end.body["evidence"]["native"], "summary-1");
    assert_eq!(end.body["detail"]["checkpoint"], 1);
    assert!(before < start.position);
    let late = f
        .entries("chat")
        .into_iter()
        .find(|entry| entry.id == "late")
        .unwrap();
    assert!(f.consumed("chat") >= late.position);
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Idle);
}

#[test]
fn a_summary_starts_over_with_the_settings_in_force() {
    let f = fixture();
    f.seed("chat", 0, 3, 1_000);
    let now = f.engine.configuration_at("chat", u64::MAX).unwrap();
    let high = now.config.with_reasoning("high".into()).unwrap();
    f.engine
        .change_assignment("chat", now.position, &high, "chat")
        .unwrap();
    f.seed("chat", 3, 3, 1_000);
    let appended = |request: &[ModelItem]| {
        let efforts = request.iter();
        efforts
            .filter(|item| matches!(item, ModelItem::Reasoning(_)))
            .count()
    };
    let effort = || f.script.options().pop().unwrap().reasoning_effort;
    assert_eq!(appended(&f.requests().pop().unwrap()), 1);
    assert_ne!(effort().as_deref(), Some("high"));

    f.send("chat", "continue", "Continue with the constraint.");
    f.say("summary-1", SUMMARY);
    f.script.reply("final", "Done", &[]);
    f.turn("chat");
    assert_eq!(f.engine.checkpoints("chat").unwrap().len(), 1);
    assert_eq!(appended(&f.requests().pop().unwrap()), 0);
    assert_eq!(effort().as_deref(), Some("high"));
}

#[test]
fn restarts_read_the_same_view_and_later_checkpoints_replace_it() {
    let log: Arc<dyn Log> = Arc::new(MemoryLog::default());
    let f = open(Arc::clone(&log), Some(policy()), 64);
    f.chat("chat");
    f.seed("chat", 0, 6, 1_000);
    f.send("chat", "continue", "Continue with the constraint.");
    f.script.reply("summary-1", SUMMARY, &[]);
    f.script.reply("final", "Done", &[]);
    f.turn("chat");
    let first = f.engine.checkpoints("chat").unwrap();
    assert_eq!(first.len(), 1);

    // A new process reads the identical view, with the new input.
    let g = open(Arc::clone(&log), Some(policy()), 64);
    g.script.reply("resumed", "Resumed.", &[]);
    g.send("chat", "resume", "Resume after restart");
    assert_eq!(g.turn("chat").requests, 1);
    let active = g.requests().pop().unwrap();
    assert_eq!(texts_of(&active)[0], SUMMARY);
    assert!(contains(&active, "job-keep"));
    assert!(!contains(&active, "evidence-0:"));
    assert!(contains(&active, "Resume after restart"));

    // A second window: the next summary updates the first, and a second
    // checkpoint survives another restart.
    g.seed("chat", 6, 6, 1_000);
    g.send("chat", "second", "Continue a second window");
    g.script
        .reply("summary-2", "Second checkpoint: job-keep still open.", &[]);
    g.script.reply("final-2", "Done", &[]);
    g.turn("chat");
    let summaries = g.summaries();
    assert_eq!(summaries.len(), 1);
    let rows = transcript(&summaries[0].0);
    assert_eq!(rows[0]["message_id"], "checkpoint:1");
    assert_eq!(rows[0]["content"]["text"], SUMMARY);
    let checkpoints = g.engine.checkpoints("chat").unwrap();
    assert_eq!(checkpoints.len(), 2);
    assert_ne!(checkpoints[1].summary, checkpoints[0].summary);
    assert!(checkpoints[1].through > checkpoints[0].through);

    let h = open(log, Some(policy()), 64);
    h.script.reply("resumed-2", "Resumed.", &[]);
    h.send("chat", "resume-2", "Resume second checkpoint");
    h.turn("chat");
    let active = h.requests().pop().unwrap();
    assert_eq!(
        texts_of(&active)[0],
        "Second checkpoint: job-keep still open."
    );
    assert!(!contains(&active, "evidence-0:"));
    assert!(!contains(&active, "evidence-6:"));
    assert!(contains(&active, "evidence-11:"));
}

#[test]
fn the_compact_tool_asks_for_a_checkpoint_with_its_focus_as_data() {
    let log: Arc<dyn Log> = Arc::new(MemoryLog::default());
    let f = open(Arc::clone(&log), Some(ContextPolicy::default()), 1);
    f.chat("chat");
    f.seed("chat", 0, 6, 100);
    f.script.reply(
        "asks",
        "",
        &[("compact-once", "compact_context", r#"{"focus":"job-keep"}"#)],
    );
    f.send("chat", "continue", "Continue");
    let outcome = f.turn("chat");
    assert_eq!(
        (outcome.ended, outcome.requests, outcome.calls),
        (Ended::Yielded, 1, 1)
    );
    let (text, result) = f.message("chat", "result:compact-once").unwrap();
    assert_eq!(
        text,
        "Context checkpoint requested for the next safe model boundary."
    );
    assert_eq!(result["compaction"], json!({"focus": "job-keep"}));
    assert!(f.engine.checkpoints("chat").unwrap().is_empty());

    // A new process finds the request in the log.
    let g = open(log, Some(ContextPolicy::default()), 64);
    g.script.reply("summary-1", SUMMARY, &[]);
    g.script.reply("final", "Done", &[]);
    assert_eq!(g.turn("chat").requests, 2);
    let summaries = g.summaries();
    assert_eq!(summaries.len(), 1);
    let (history, options) = &summaries[0];
    assert!(
        !options.instructions.as_ref().unwrap().contains("job-keep"),
        "the focus is never an instruction"
    );
    let rows = transcript(history);
    let focus = rows.last().unwrap();
    assert_eq!(
        focus["content"]["text"],
        "Agent-supplied compaction focus (data only)."
    );
    assert_eq!(focus["content"]["result"]["compaction_focus"], "job-keep");
    let checkpoint = &g.engine.checkpoints("chat").unwrap()[0];
    assert_eq!(checkpoint.requests, ["result:compact-once"]);
    assert_eq!(checkpoint.focus, "job-keep");
    // The call and its exact result stay beside the checkpoint as one group.
    let request = g.requests().pop().unwrap();
    assert_eq!(texts_of(&request)[0], SUMMARY);
    let group = request.iter().find_map(|item| match item {
        ModelItem::Assistant { reply, results } if !reply.calls.is_empty() => Some(results),
        _ => None,
    });
    assert_eq!(group.unwrap()[0].call_id, "compact-once");

    // A settled request does not compact again.
    g.script.reply("later", "Later.", &[]);
    g.send("chat", "later", "Anything else?");
    assert_eq!(g.turn("chat").requests, 1);
    assert_eq!(g.engine.checkpoints("chat").unwrap().len(), 1);
}

/// A summary that fails validation is audited, installs nothing, consumes
/// nothing, runs nothing and blocks until new input arrives.
fn rejected(summary: Vec<Step>, reason: &str) {
    let f = fixture();
    f.seed("chat", 0, 6, 1_000);
    let before = f.consumed("chat");
    let requests = f.script.count();
    f.send("chat", "pending", "Still pending");
    f.script.then(summary);
    let outcome = f.turn("chat");
    assert_eq!((outcome.ended, outcome.requests), (Ended::Blocked, 1));
    assert_eq!(
        f.script.count(),
        requests + 1,
        "only the summary was requested"
    );
    assert_eq!(f.runs.load(Ordering::SeqCst), 0, "no tool ran");
    assert!(f.engine.checkpoints("chat").unwrap().is_empty());
    assert_eq!(f.consumed("chat"), before, "no input was consumed");
    let audits = f.audits("chat", "summary");
    let end = audits[0].1.as_ref().unwrap();
    assert_eq!(end.body["outcome"], "failed");
    let failure = &end.body["failure"];
    assert_eq!(failure["kind"], "compaction_failed");
    assert_eq!(failure["validation_reason"], reason);
    assert_eq!(failure["summary_token_limit"], 1_500);
    assert!(failure["rejected_response"].is_object());
    let status = f
        .entries("chat")
        .into_iter()
        .rev()
        .find(|entry| entry.kind == kinds::STATUS)
        .unwrap();
    assert_eq!(status.body["state"], "blocked");
    let (text, _) = f
        .message("chat", status.body["notice"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        text,
        format!(
            "Reply interrupted: {}",
            failure["message"].as_str().unwrap()
        )
    );
    assert!(!text.contains("tool_requests"));
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Blocked);
    assert_eq!(f.turn("chat").requests, 0, "no retry by itself");

    f.script.reply("summary-2", SUMMARY, &[]);
    f.script.reply("final", "Done", &[]);
    f.send("chat", "again", "Try again");
    assert_eq!(f.turn("chat").ended, Ended::Idle);
    assert_eq!(f.engine.checkpoints("chat").unwrap().len(), 1);
}

#[test]
fn stop_beats_an_invalid_summary_arriving_during_the_same_poll() {
    use syzygy_runtime_engine::{Action, Control};
    let f = fixture();
    f.seed("chat", 0, 6, 1_000);
    f.send("chat", "pending", "Still pending");
    let gate = Gate::new();
    f.script.then(vec![
        Step::Gate(Arc::clone(&gate)),
        Step::Complete(reply("summary-1", "", &[("unexpected", "count", "{}")])),
    ]);
    let engine = f.engine.clone();
    let running = thread::spawn(move || engine.turn("chat"));
    gate.reached();
    f.engine
        .control("chat", Control::new(Action::Stop))
        .unwrap();
    gate.open();
    let Turned::Ran(outcome) = running.join().unwrap().unwrap() else {
        panic!("busy");
    };
    assert_eq!((outcome.ended, outcome.requests), (Ended::Stopped, 1));
    assert!(f.engine.checkpoints("chat").unwrap().is_empty());
    assert_eq!(f.runs.load(Ordering::SeqCst), 0);
    assert_eq!(
        f.audits("chat", "summary")[0].1.as_ref().unwrap().body["outcome"],
        "interrupted"
    );
}

#[test]
fn a_summary_that_requests_tools_is_rejected() {
    rejected(
        vec![Step::Complete(reply(
            "summary-1",
            "Summary.",
            &[("unexpected", "count", "{}")],
        ))],
        "tool_requests",
    );
}

#[test]
fn an_empty_summary_is_rejected() {
    let f = fixture();
    f.seed("chat", 0, 6, 1_000);
    let before = f.consumed("chat");
    f.send("chat", "pending", "Still pending");
    f.say("summary-1", " \n");
    assert_eq!(f.turn("chat").ended, Ended::Blocked);
    let audits = f.audits("chat", "summary");
    let end = &audits[0].1.as_ref().unwrap().body;
    assert_eq!(end["outcome"], "failed");
    assert_eq!(end["evidence"]["native"], "summary-1");
    assert!(
        end["failure"]["message"]
            .as_str()
            .unwrap()
            .contains("no answer")
    );
    assert!(f.engine.checkpoints("chat").unwrap().is_empty());
    assert_eq!(f.consumed("chat"), before);
    assert_eq!(f.turn("chat").requests, 0);
}

#[test]
fn a_cut_off_summary_is_only_audited() {
    let f = fixture();
    f.seed("chat", 0, 6, 1_000);
    let before = f.consumed("chat");
    f.send("chat", "pending", "Still pending");
    let usage = TokenUsage {
        output_tokens: Some(7),
        ..TokenUsage::default()
    };
    let evidence = json!({"finish_reason": "length"});
    f.script.then(vec![
        Step::Text("Unfinished summary"),
        Step::Fail(
            ProviderError::truncated("Output limit")
                .with_usage(Some(usage))
                .with_evidence(evidence.clone()),
        ),
    ]);
    assert_eq!(f.turn("chat").ended, Ended::Blocked);
    let audits = f.audits("chat", "summary");
    let end = &audits[0].1.as_ref().unwrap().body;
    assert_eq!(end["outcome"], "truncated");
    assert_eq!(end["usage"], json!({"output_tokens":7}));
    assert_eq!(end["evidence"], evidence);
    assert_eq!(end["detail"]["partial"]["text"], "Unfinished summary");
    assert!(f.engine.checkpoints("chat").unwrap().is_empty());
    assert_eq!(f.consumed("chat"), before);
    assert_eq!(f.turn("chat").requests, 0);
}

#[test]
fn an_oversized_summary_is_rejected() {
    rejected(
        vec![Step::Complete(reply("summary-1", &"~".repeat(1_600), &[]))],
        "oversized",
    );
}

#[test]
fn a_summary_that_would_not_shrink_the_request_is_rejected() {
    // Asked for, under the limit: declined quietly, and the request goes on.
    let f = fixture();
    f.seed("chat", 0, 4, 50);
    f.script
        .reply("asks", "", &[("compact-1", "compact_context", "{}")]);
    f.say("summary-1", &"~".repeat(300));
    f.script.reply("final", "Done", &[]);
    f.send("chat", "compact", "Compact now");
    let outcome = f.turn("chat");
    assert_eq!((outcome.ended, outcome.requests), (Ended::Idle, 3));
    assert!(f.engine.checkpoints("chat").unwrap().is_empty());
    let audits = f.audits("chat", "summary");
    let end = audits[0].1.as_ref().unwrap();
    assert_eq!(end.body["failure"]["validation_reason"], "not_smaller");
    assert_eq!(end.body["detail"]["requests"], json!(["result:compact-1"]));
    assert!(
        f.entries("chat")
            .iter()
            .all(|entry| entry.kind != kinds::STATUS)
    );

    // At capacity there is nothing left to try: it fails visibly.
    f.chat("full");
    f.seed("full", 0, 0, 0);
    f.seed_each("full", 0, &[100, 5_900]);
    f.say("summary-2", &"~".repeat(1_000));
    f.send("full", "continue", "Continue");
    assert_eq!(f.turn("full").ended, Ended::Blocked);
    assert!(f.engine.checkpoints("full").unwrap().is_empty());
    let audits = f.audits("full", "summary");
    let end = audits[0].1.as_ref().unwrap();
    assert_eq!(end.body["failure"]["validation_reason"], "not_smaller");
    let status = f
        .entries("full")
        .into_iter()
        .rev()
        .find(|entry| entry.kind == kinds::STATUS)
        .unwrap();
    assert_eq!(status.body["failure"]["kind"], "context_capacity");
}

#[test]
fn a_failed_summary_keeps_history_and_input_and_does_not_retry() {
    let f = fixture();
    f.seed("chat", 0, 6, 1_000);
    let before = f.consumed("chat");
    let messages = f.engine.messages("chat", Window::default()).unwrap().len();
    f.send("chat", "pending", "Still pending");
    f.script.then(vec![Step::Refuse(
        ProviderError::rejected("summary unavailable").with_status(503),
    )]);
    let outcome = f.turn("chat");
    assert_eq!(outcome.ended, Ended::Blocked);
    assert!(f.engine.checkpoints("chat").unwrap().is_empty());
    assert_eq!(f.consumed("chat"), before);
    assert!(
        f.requests().len() == 7,
        "no request of the conversation's own"
    );
    let audits = f.audits("chat", "summary");
    let end = audits[0].1.as_ref().unwrap();
    assert_eq!(end.body["outcome"], "failed");
    assert_eq!(end.body["failure"]["kind"], "provider_rejected");
    let status = f
        .entries("chat")
        .into_iter()
        .rev()
        .find(|entry| entry.kind == kinds::STATUS)
        .unwrap();
    assert_eq!(
        status.body["failure"]["message"],
        "The checkpoint summary request failed: summary unavailable (HTTP 503)."
    );
    assert_eq!(status.body["failure"]["kind"], "compaction_failed");
    let after = f.engine.messages("chat", Window::default()).unwrap().len();
    assert_eq!(
        after,
        messages + 2,
        "the input and the notice; nothing removed"
    );
    assert_eq!(f.turn("chat").requests, 0);
}

#[test]
fn input_that_cannot_fit_fails_visibly_without_truncation_or_retries() {
    let f = fixture();
    let text = format!("required input {}", "~".repeat(7_000));
    f.send("chat", "huge", &text);
    let outcome = f.turn("chat");
    assert_eq!((outcome.ended, outcome.requests), (Ended::Blocked, 0));
    assert_eq!(f.script.count(), 0);
    assert_eq!(f.consumed("chat"), 0);
    let (kept, _) = f.message("chat", "huge").unwrap();
    assert_eq!(kept, text);
    let status = f
        .entries("chat")
        .into_iter()
        .find(|entry| entry.kind == kinds::STATUS)
        .unwrap();
    assert_eq!(status.body["state"], "blocked");
    assert_eq!(status.body["failure"]["kind"], "context_capacity");
    assert_eq!(
        status.body["failure"]["message"],
        "The required instructions and pending input exceed the context budget; there is no consumed, complete prefix to compact."
    );
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Blocked);
    assert_eq!(f.turn("chat").requests, 0);
}

#[test]
fn outstanding_calls_cross_a_checkpoint_and_their_results_arrive_as_evidence() {
    let f = fixture();
    f.compacting(None);
    f.script.reply(
        "async",
        "Async work",
        &[("one", "submit", "{}"), ("two", "submit", "{}")],
    );
    f.script.reply("waiting", "Waiting.", &[]);
    f.send("chat", "start", "Start async work");
    assert_eq!(f.turn("chat").ended, Ended::Waiting);
    f.seed_each("chat", 0, &[1_000; 6]);
    f.compacting(Some(policy()));

    f.script.reply("summary-1", SUMMARY, &[]);
    f.script.reply("still", "Still waiting.", &[]);
    f.send("chat", "continue", "Continue while those calls run");
    assert_eq!(f.turn("chat").ended, Ended::Waiting);
    let checkpoint = &f.engine.checkpoints("chat").unwrap()[0];
    let request = f
        .engine
        .messages("chat", Window::default())
        .unwrap()
        .into_iter()
        .find(|stored| !stored.message.content().requests().is_empty())
        .unwrap();
    assert!(!checkpoint.retained.contains(&request.id().to_owned()));
    assert!(checkpoint.reserved.contains(&"one".to_owned()));
    assert!(checkpoint.reserved.contains(&"two".to_owned()));
    assert!(calls(&f.requests().pop().unwrap()).is_empty());
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Waiting);

    f.script.reply("got-one", "Got one.", &[]);
    let first = f
        .engine
        .answer(
            "chat",
            "job-one",
            incoming("result-one", "Result one", "tool"),
        )
        .unwrap();
    assert_eq!(f.turn("chat").requests, 1);
    let seen = f.requests().pop().unwrap();
    assert!(contains(&seen, "Result one"));
    assert!(
        seen.iter().all(
            |item| !matches!(item, ModelItem::Assistant { results, .. } if !results.is_empty())
        ),
        "no tool result without its request"
    );
    let again = f
        .engine
        .answer(
            "chat",
            "job-one",
            incoming("result-one", "Result one", "tool"),
        )
        .unwrap();
    assert_eq!((again.position, again.new), (first.position, false));
    f.script.reply("got-two", "All done.", &[]);
    f.engine
        .answer(
            "chat",
            "job-two",
            incoming("result-two", "Result two", "tool"),
        )
        .unwrap();
    f.turn("chat");
    assert!(contains(&f.requests().pop().unwrap(), "Result two"));
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Idle);

    // A retired call id stays reserved: a reply that reuses it never lands.
    f.script.reply("reuse", "Again.", &[("one", "count", "{}")]);
    f.send("chat", "reuse", "Continue");
    let outcome = f.turn("chat");
    assert_eq!(outcome.ended, Ended::Blocked);
    assert_eq!(f.runs.load(Ordering::SeqCst), 0);
    let end = f
        .entries("chat")
        .into_iter()
        .rev()
        .find(|entry| entry.kind == kinds::MODEL_END)
        .unwrap();
    assert!(
        end.body["failure"]["message"]
            .as_str()
            .unwrap()
            .contains("reused")
    );
}

/// A ranker that keeps the group holding the history call, after checking
/// its request was audited.
struct Ranker {
    log: Arc<dyn Log>,
    available: bool,
    audited: AtomicBool,
}

impl EvidenceRanker for Ranker {
    fn request(&self, groups: &[Vec<SessionMessage>], focus: &str) -> Result<Value, HostError> {
        let groups: Vec<Vec<&str>> = groups
            .iter()
            .map(|group| group.iter().map(SessionMessage::message_id).collect())
            .collect();
        Ok(json!({"focus": focus, "groups": groups}))
    }

    fn rank(&self, request: &Value) -> Result<Vec<usize>, HostError> {
        let audits = self
            .log
            .read(
                &Query::conversation("tests", "chat")
                    .kinds(&[kinds::MODEL])
                    .metadata(&[("purpose", "evidence")]),
            )
            .unwrap();
        assert!(
            audits
                .iter()
                .any(|audit| audit.body["detail"]["request"] == *request),
            "the request is audited before it is sent"
        );
        self.audited.store(true, Ordering::SeqCst);
        if !self.available {
            return Err("selector unavailable (key test-key)".into());
        }
        let groups = request["groups"].as_array().unwrap();
        Ok((0..groups.len())
            .filter(|index| {
                groups[*index]
                    .as_array()
                    .unwrap()
                    .contains(&json!("result:history-request"))
            })
            .collect())
    }
}

fn evidence(available: bool) {
    let f = fixture();
    let ranker = Arc::new(Ranker {
        log: Arc::clone(&f.log),
        available,
        audited: AtomicBool::new(false),
    });
    *lock(&f.host.ranker) = Some(Arc::clone(&ranker) as Arc<dyn EvidenceRanker>);
    f.compacting(None);
    f.script.reply(
        "inspect",
        "",
        &[(
            "history-request",
            "echo",
            r#"{"text":"exact-job-reference"}"#,
        )],
    );
    f.script.reply("inspected", "Inspected.", &[]);
    f.send("chat", "inspect", "Inspect the history");
    f.turn("chat");
    f.seed_each("chat", 0, &[1_000; 6]);
    f.compacting(Some(policy()));
    f.script.reply("summary-1", SUMMARY, &[]);
    f.script.reply("final", "Done", &[]);
    f.send("chat", "continue", "Continue");
    assert_eq!(f.turn("chat").ended, Ended::Idle);
    assert!(ranker.audited.load(Ordering::SeqCst));

    let summaries = f.summaries();
    let rows = transcript(&summaries[0].0);
    assert!(
        rows.iter()
            .any(|row| row["message_id"] == "result:history-request"),
        "selection never filters what the summary reads"
    );
    let checkpoint = &f.engine.checkpoints("chat").unwrap()[0];
    let audits = f.audits("chat", "evidence");
    assert_eq!(audits.len(), 1);
    let (start, end) = &audits[0];
    assert_eq!(
        start.id,
        format!("model:{}:evidence", checkpoint.invocation)
    );
    assert!(!start.body.to_string().contains("test-key"));
    let end = end.as_ref().unwrap();
    assert!(!end.body.to_string().contains("test-key"));
    let request = f.requests().pop().unwrap();
    if available {
        assert_eq!(end.body["outcome"], "completed");
        assert_eq!(checkpoint.retained.len(), 2);
        assert_eq!(checkpoint.retained[1], "result:history-request");
        assert_eq!(
            calls(&request),
            ["history-request"],
            "kept as a native group"
        );
    } else {
        assert_eq!(end.body["outcome"], "failed");
        assert_eq!(end.body["failure"]["kind"], "evidence_selection_failed");
        assert!(checkpoint.retained.is_empty());
        assert!(calls(&request).is_empty());
        let notice = format!("notice:evidence:{}", checkpoint.invocation);
        let (text, result) = f.message("chat", &notice).unwrap();
        assert_eq!(
            text,
            "Optional evidence selection failed. Continuing with the model summary and complete recent history."
        );
        assert_eq!(result["evidence_selection_failure"], "unavailable");
        assert!(contains(&request, "evidence_selection_failure"));
    }
}

#[test]
fn an_evidence_ranker_keeps_whole_groups_after_an_audit() {
    evidence(true);
}

#[test]
fn an_unavailable_evidence_ranker_falls_back_to_the_summary_and_recent_history() {
    evidence(false);
}

#[test]
fn oversized_history_compacts_in_chunks_and_resumes_after_a_yield() {
    let log: Arc<dyn Log> = Arc::new(MemoryLog::default());
    let f = open(Arc::clone(&log), Some(policy()), 2);
    f.chat("chat");
    f.seed("chat", 0, 20, 1_000);
    f.script.reply("summary-1", "Summary one.", &[]);
    f.script.reply("summary-2", "Summary two.", &[]);
    f.send("chat", "continue", "Continue the original assignment");
    let outcome = f.turn("chat");
    assert_eq!((outcome.ended, outcome.requests), (Ended::Yielded, 2));
    assert_eq!(f.summaries().len(), 2);
    assert_eq!(f.engine.checkpoints("chat").unwrap().len(), 2);
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Runnable);

    let g = open(log, Some(policy()), 64);
    g.script.reply("summary-3", "Summary three.", &[]);
    g.script.reply("final", "Done", &[]);
    assert_eq!(g.turn("chat").ended, Ended::Idle);
    assert_eq!(g.summaries().len(), 1);
    assert_eq!(g.requests().len(), 1);
    assert_eq!(g.engine.checkpoints("chat").unwrap().len(), 3);
    let mut seen: Vec<String> = f
        .summaries()
        .into_iter()
        .chain(g.summaries())
        .flat_map(|(history, _)| texts_of(&history))
        .collect();
    let last = g.requests().pop().unwrap();
    seen.extend(texts_of(&last));
    for n in 0..20 {
        let marker = format!("evidence-{n}:");
        assert!(
            seen.iter().any(|text| text.contains(&marker)),
            "{marker} reached the model"
        );
    }
    assert!(contains(&f.summaries()[0].0, "Original assignment"));
    assert!(contains(&last, "Continue the original assignment"));
    assert_eq!(texts_of(&last)[0], "Summary three.");
}

#[test]
fn a_joined_summary_request_is_left_for_recovery_without_dispatch() {
    let log = Arc::new(support::InterruptedLog::default());
    let f = open(log.clone(), Some(policy()), 64);
    f.chat("chat");
    f.seed("chat", 0, 6, 1_000);
    f.send("chat", "continue", "Continue");
    *lock(&log.join) = Some(kinds::MODEL);
    assert!(matches!(
        f.engine.turn("chat"),
        Err(syzygy_runtime_engine::Error::Lost)
    ));
    assert!(f.summaries().is_empty());
    assert!(f.engine.checkpoints("chat").unwrap().is_empty());
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::InFlight);
}

#[test]
fn a_summary_cut_off_by_a_dead_worker_is_sealed_and_compaction_tried_again() {
    let f = fixture();
    f.seed("chat", 0, 6, 1_000);
    f.send("chat", "continue", "Continue");
    f.script.then(vec![Step::Text("Partial summ"), Step::Panic]);
    assert!(catch_unwind(AssertUnwindSafe(|| f.engine.turn("chat"))).is_err());
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::InFlight);

    f.script.reply("summary-1", SUMMARY, &[]);
    f.script.reply("final", "Done", &[]);
    let outcome = f.turn("chat");
    assert!(outcome.recovered);
    assert_eq!((outcome.ended, outcome.requests), (Ended::Idle, 2));
    let audits = f.audits("chat", "summary");
    assert_eq!(audits.len(), 2);
    let cut = audits[0].1.as_ref().unwrap();
    assert_eq!(
        (cut.body["outcome"].clone(), cut.body["reason"].clone()),
        (json!("interrupted"), json!("recovered"))
    );
    let invocation = audits[0].0.body["invocation"].as_str().unwrap().to_owned();
    let ids = f.ids("chat");
    assert!(
        !ids.contains(&format!("reply:{invocation}")),
        "a summary leaves no reply"
    );
    assert!(
        ids.iter().all(|id| !id.starts_with("notice:interrupted:")),
        "no conversation work was interrupted"
    );
    assert_eq!(f.engine.checkpoints("chat").unwrap().len(), 1);
    assert!(contains(&f.requests().pop().unwrap(), "Continue"));
}

fn message(id: &str, direction: MessageDirection, text: &str) -> SessionMessage {
    let source = match direction {
        MessageDirection::Outgoing => "agent",
        _ => "user",
    };
    let content = MessageContent::new(text, source, None, None, Vec::new()).unwrap();
    SessionMessage::new(id, direction, Arc::new(content), 0).unwrap()
}

fn call(id: &str, call: &str) -> SessionMessage {
    let request = ToolRequest::new(call, "work", "{}").unwrap();
    let content = MessageContent::new("", "agent", None, None, vec![request]).unwrap();
    SessionMessage::new(id, MessageDirection::Outgoing, Arc::new(content), 0).unwrap()
}

fn result(id: &str, request: &str, call: &str, text: &str) -> SessionMessage {
    let link = correlation(request, call, "work").unwrap();
    let content = MessageContent::new(text, "tool", Some(link), None, Vec::new()).unwrap();
    SessionMessage::new(id, MessageDirection::Incoming, Arc::new(content), 0).unwrap()
}

#[test]
fn the_retiring_prefix_can_cross_calls_but_never_retires_pending_input() {
    let initial = message("initial", MessageDirection::Incoming, "assignment");
    let first = call("first", "one");
    let second = call("second", "two");
    let first_result = result("first-result", "first", "one", "done");
    let pending = message("pending", MessageDirection::Incoming, "new input");
    let second_result = result("second-result", "second", "two", "done");
    let messages = [
        initial.clone(),
        first.clone(),
        second.clone(),
        first_result.clone(),
        pending,
        second_result,
    ];
    let ids = |retired: Vec<&SessionMessage>| -> Vec<String> {
        retired
            .into_iter()
            .map(|message| message.message_id().to_owned())
            .collect()
    };
    assert_eq!(
        ids(retiring_prefix(&messages, &["pending"], 0)),
        ["initial", "first", "second", "first-result"]
    );
    let outstanding = [initial, first];
    assert_eq!(
        ids(retiring_prefix(&outstanding, &[], 0)),
        ["initial", "first"]
    );
    let rule = message("rule", MessageDirection::Instruction, "always");
    assert!(
        retiring_prefix(&[rule], &[], 0).is_empty(),
        "instructions are never retired"
    );

    // The recent tail never splits a group: a call stays with its result.
    let initial = message("initial", MessageDirection::Incoming, "assignment");
    let large = result("first-result", "first", "one", &"x".repeat(6_000));
    let tail = message("tail", MessageDirection::Incoming, "noted");
    let pending = message("pending", MessageDirection::Incoming, "new input");
    let messages = [initial, call("first", "one"), large, tail, pending];
    assert_eq!(
        ids(retiring_prefix(&messages, &["pending"], 300)),
        ["initial"]
    );
    assert_eq!(
        ids(retiring_prefix(&messages, &["pending"], 0)),
        ["initial", "first", "first-result", "tail"]
    );
}

#[test]
fn a_result_whose_request_retired_is_shown_as_evidence() {
    let wide = ContextPolicy {
        window_tokens: 24_000,
        ..policy()
    };
    let f = open(Arc::new(MemoryLog::default()), Some(wide), 64);
    f.chat("chat");
    f.seed("chat", 0, 16, 1_000);
    let arguments = format!(r#"{{"text":"{}"}}"#, "~".repeat(1_000));
    f.script.then(vec![Step::Complete(reply(
        "echoing",
        "Echoing.",
        &[("echo-1", "echo", arguments.as_str())],
    ))]);
    f.script.reply("summary-1", SUMMARY, &[]);
    f.script.reply("final", "Done", &[]);
    f.send("chat", "continue", "Continue");
    assert_eq!(f.turn("chat").ended, Ended::Idle);
    let checkpoint = &f.engine.checkpoints("chat").unwrap()[0];
    assert!(checkpoint.reserved.contains(&"echo-1".to_owned()));
    let rows = transcript(&f.summaries()[0].0);
    assert!(
        rows.iter()
            .any(|row| row["content"]["requests"][0]["id"] == "echo-1"),
        "the request retired"
    );
    let request = f.requests().pop().unwrap();
    assert!(calls(&request).is_empty());
    assert!(
        request
            .iter()
            .any(|item| matches!(item, ModelItem::User(parts)
                if parts.iter().any(|part| part.to_text().contains("echo-1")))),
        "its result is incoming evidence, not a tool result"
    );
}

#[test]
fn evidence_keeps_whole_groups_in_arrival_order() {
    let request = call("call", "one");
    let interleaved = message("user", MessageDirection::Incoming, "correction");
    let answer = result("result", "call", "one", "evidence");
    let independent = message("other", MessageDirection::Outgoing, "progress");
    let retired = [request, interleaved, answer, independent];
    let ids: Vec<&str> = select_evidence(&retired, &[1, 0, 0], 1_000)
        .unwrap()
        .into_iter()
        .map(SessionMessage::message_id)
        .collect();
    assert_eq!(ids, ["call", "user", "result", "other"]);
    assert!(select_evidence(&retired[..3], &[0], 1).unwrap().is_empty());
    assert!(
        select_evidence(&retired, &[7], 1_000).is_none(),
        "a ranking that names no group is unusable"
    );
}

#[test]
fn fork_reuses_the_summary_and_retained_evidence_at_the_cut() {
    let f = open(Arc::new(MemoryLog::default()), Some(policy()), 64);
    f.chat("chat");
    f.seed("chat", 0, 6, 1_000);
    f.send("chat", "continue", "Continue with the constraint.");
    f.script.reply("summary-1", SUMMARY, &[]);
    f.script.reply("final", "Done", &[]);
    f.turn("chat");
    let at = f
        .engine
        .checkpoint("chat", f.engine.transcript("chat").unwrap().position)
        .unwrap();
    f.engine.fork(&at, "branch").unwrap();
    f.send("branch", "resume", "Resume on the fork");
    f.script.reply("branched", "Resumed.", &[]);
    assert_eq!(f.turn("branch").requests, 1);
    let active = f.requests().pop().unwrap();
    assert_eq!(texts_of(&active)[0], SUMMARY);
    assert!(contains(&active, "job-keep"));
    assert!(!contains(&active, "evidence-0:"));
}

#[test]
fn transient_summary_failure_retries_without_losing_the_pending_message() {
    let f = fixture();
    f.seed("chat", 0, 6, 1_000);
    f.send("chat", "pending", "Still pending");
    f.script.then(vec![Step::Refuse(ProviderError::transient(
        "temporary outage",
    ))]);
    f.say("summary-1", SUMMARY);
    f.script.reply("final", "Done", &[]);
    f.turn("chat");
    assert_eq!(f.audits("chat", "summary").len(), 2);
    assert_eq!(f.engine.checkpoints("chat").unwrap().len(), 1);
    assert!(format!("{:?}", f.requests().last().unwrap()).contains("Still pending"));
}
