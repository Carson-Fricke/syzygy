//! Turn execution over an in-memory log with scripted provider responses.

use std::{collections::VecDeque, sync::Mutex, time::Duration};

use serde_json::Value;
use syzygy_conversation::{
    Body, Capabilities, Error, ErrorKind, Frame, FrameStream, Item, MemoryLog, Message, ModelItem,
    ModelReply, Outgoing, OutputDelta, Provider, ProviderError, RequestOptions, RunOutcome, Status,
    Timeline, ToolCall, ToolInput, ToolOutput, ToolResult, TurnHost,
};
use syzygy_runtime_contracts::OutputChannel;

/// One scripted model step: refuse the request, or stream these frames.
enum Step {
    Refuse(ProviderError),
    Frames(Vec<Result<Frame, ProviderError>>),
}

/// The history and options of one model request.
type Request = (Vec<ModelItem>, RequestOptions);

/// Plays scripted steps in order and records each request it was given.
struct Script {
    steps: Mutex<VecDeque<Step>>,
    seen: Mutex<Vec<Request>>,
}

impl Script {
    fn new(steps: impl IntoIterator<Item = Step>) -> Self {
        Self {
            steps: Mutex::new(steps.into_iter().collect()),
            seen: Mutex::default(),
        }
    }

    fn last_history(&self) -> Vec<ModelItem> {
        self.seen.lock().unwrap().last().cloned().unwrap().0
    }

    fn options(&self) -> Vec<RequestOptions> {
        let seen = self.seen.lock().unwrap();
        seen.iter().map(|(_, options)| options.clone()).collect()
    }
}

impl Provider for Script {
    fn connection(&self) -> &str {
        "scripted"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    fn stream(
        &self,
        history: &[ModelItem],
        options: &RequestOptions,
    ) -> Result<FrameStream, ProviderError> {
        let request = (history.to_vec(), options.clone());
        self.seen.lock().unwrap().push(request);
        let step = self.steps.lock().unwrap().pop_front();
        match step.expect("unexpected model step") {
            Step::Refuse(error) => Err(error),
            Step::Frames(frames) => Ok(Box::new(frames.into_iter())),
        }
    }
}

/// Records output, executes calls with an answer, and stops on request.
#[derive(Default)]
struct Host {
    deltas: Vec<OutputDelta>,
    executed: Vec<String>,
    retries: Vec<Duration>,
    stop_after_deltas: Option<usize>,
    stop_after_calls: Option<usize>,
}

impl TurnHost for Host {
    fn execute(&mut self, call: &ToolCall) -> Result<ToolOutput, String> {
        self.executed.push(call.call_id.clone());
        Ok(ToolOutput::Text(format!("ran {}", call.call_id)))
    }

    fn output(&mut self, delta: OutputDelta) {
        self.deltas.push(delta);
    }

    fn stop_requested(&self) -> bool {
        self.stop_after_deltas
            .is_some_and(|limit| self.deltas.len() >= limit)
            || self
                .stop_after_calls
                .is_some_and(|limit| self.executed.len() >= limit)
    }

    fn retrying(&mut self, delay: Duration, _: &ProviderError) {
        self.retries.push(delay);
    }
}

fn text(text: &str) -> Result<Frame, ProviderError> {
    Ok(Frame::Delta(OutputDelta {
        channel: OutputChannel::Text,
        text: text.into(),
    }))
}

fn reply(id: &str, text: &str, calls: &[&str]) -> Result<Frame, ProviderError> {
    Ok(Frame::Completed(ModelReply {
        id: id.into(),
        text: text.into(),
        calls: calls
            .iter()
            .map(|call_id| ToolCall {
                call_id: (*call_id).into(),
                namespace: Some("workspace".into()),
                name: "read".into(),
                input: ToolInput::Function {
                    arguments: "{}".into(),
                },
            })
            .collect(),
        replay: Value::Null,
    }))
}

fn last_item(timeline: &Timeline<MemoryLog>) -> Item {
    let records = timeline.records("chat", 0, 100).unwrap();
    records.last().unwrap().item.clone()
}

fn stopped(turn: &str, text: &str) -> Item {
    Item::Message(Message {
        id: format!("stopped:{turn}"),
        body: Body::Outgoing(Outgoing::Interrupted { text: text.into() }),
    })
}

#[test]
fn stopping_mid_stream_keeps_the_partial_reply_and_ends_the_turn() {
    let mut timeline = Timeline::new(MemoryLog::default());
    timeline
        .start("chat", "first", "Explain the parser")
        .unwrap();
    let provider = Script::new([
        Step::Frames(vec![text("It reads "), text("tokens"), text(" and")]),
        Step::Frames(vec![reply("r2", "Continuing.", &[])]),
    ]);
    let mut host = Host {
        stop_after_deltas: Some(2),
        ..Host::default()
    };
    let outcome = timeline
        .run("chat", &provider, &RequestOptions::default(), &mut host)
        .unwrap();
    assert_eq!(outcome, RunOutcome::Stopped);
    assert_eq!(last_item(&timeline), stopped("first", "It reads tokens"));
    assert_eq!(timeline.status("chat").unwrap(), Status::Complete);

    timeline.start("chat", "second", "Go on").unwrap();
    let outcome = timeline
        .run(
            "chat",
            &provider,
            &RequestOptions::default(),
            &mut Host::default(),
        )
        .unwrap();
    assert_eq!(outcome, RunOutcome::Complete);
    let history = provider.last_history();
    assert!(matches!(
        &history[..],
        [
            ModelItem::User(_),
            ModelItem::Assistant { reply, results },
            ModelItem::User(next),
        ] if reply.text == "It reads tokens" && reply.replay.is_null()
            && reply.calls.is_empty() && results.is_empty() && next == "Go on"
    ));
}

#[test]
fn stopping_between_tools_settles_the_unstarted_calls_as_not_run() {
    let mut timeline = Timeline::new(MemoryLog::default());
    timeline.start("chat", "first", "Read two files").unwrap();
    let provider = Script::new([
        Step::Frames(vec![reply("r1", "Reading both.", &["c1", "c2"])]),
        Step::Frames(vec![reply("r2", "Done.", &[])]),
    ]);
    let mut host = Host {
        stop_after_calls: Some(1),
        ..Host::default()
    };
    let outcome = timeline
        .run("chat", &provider, &RequestOptions::default(), &mut host)
        .unwrap();
    assert_eq!(outcome, RunOutcome::Stopped);
    assert_eq!(host.executed, ["c1"]);
    assert_eq!(last_item(&timeline), stopped("first", ""));

    timeline.start("chat", "second", "Summarize").unwrap();
    timeline
        .run(
            "chat",
            &provider,
            &RequestOptions::default(),
            &mut Host::default(),
        )
        .unwrap();
    let history = provider.last_history();
    let ModelItem::Assistant { results, .. } = &history[1] else {
        panic!("expected the stopped reply and its results");
    };
    assert_eq!(
        results[0],
        ToolResult {
            call_id: "c1".into(),
            output: ToolOutput::Text("ran c1".into()),
        }
    );
    assert_eq!(results[1].call_id, "c2");
    assert!(matches!(&results[1].output, ToolOutput::Text(text) if text.starts_with("Not run")));
}

#[test]
fn transient_failures_retry_while_rejections_leave_the_turn_runnable() {
    let mut timeline = Timeline::new(MemoryLog::default());
    timeline.start("chat", "first", "Hello").unwrap();
    let provider = Script::new([
        Step::Frames(vec![
            text("Hel"),
            Err(ProviderError::transient("connection reset")),
        ]),
        Step::Frames(vec![text("Hello"), reply("r1", "Hello", &[])]),
    ]);
    let mut host = Host::default();
    let options = RequestOptions {
        instructions: Some("Answer briefly.".into()),
        reasoning_effort: Some("low".into()),
        ..RequestOptions::default()
    };
    let outcome = timeline
        .run("chat", &provider, &options, &mut host)
        .unwrap();
    assert_eq!(outcome, RunOutcome::Complete);
    assert_eq!(host.retries.len(), 1);
    assert!(host.retries[0] >= Duration::from_secs(1));
    assert_eq!(provider.options(), [options.clone(), options]);

    timeline.start("chat", "second", "Again").unwrap();
    let refusing = Script::new([Step::Refuse(
        ProviderError::rejected("prompt too long").with_status(400),
    )]);
    let error = timeline
        .run(
            "chat",
            &refusing,
            &RequestOptions::default(),
            &mut Host::default(),
        )
        .unwrap_err();
    assert!(matches!(error, Error::Provider(ref error) if error.kind == ErrorKind::Rejected));
    assert_eq!(timeline.status("chat").unwrap(), Status::Runnable);
}

#[test]
fn a_reply_whose_text_never_streamed_is_shown_whole() {
    let mut timeline = Timeline::new(MemoryLog::default());
    timeline.start("chat", "first", "Hello").unwrap();
    let provider = Script::new([Step::Frames(vec![reply("r1", "Hi there.", &[])])]);
    let mut host = Host::default();
    timeline
        .run("chat", &provider, &RequestOptions::default(), &mut host)
        .unwrap();
    assert_eq!(host.deltas.len(), 1);
    assert_eq!(host.deltas[0].text, "Hi there.");
}
