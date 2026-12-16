//! One model request. Its `model` entry lands exactly after the snapshot it
//! covers; streamed output becomes durable as `output` entries; the reply
//! commits only if no operator input, stop or cancel landed since. Operator
//! input steers: the partial reply is sealed and the turn goes again with
//! the new input. A provider failure is retried in the turn after 1, 2 and 4
//! seconds (longer when the provider asks, up to 60), then continues
//! automatically later. A filtered answer or client rejection waits for
//! fresh input. A truncated answer requests a smaller step on the retry.

use std::{
    panic::{self, AssertUnwindSafe},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Map, Value, json};
use syzygy_runtime_contracts::{
    MessageDirection, OutputChannel, OutputDelta,
    model::{
        Cancellation, ErrorKind, Frame, FrameStream, ModelItem, ModelReply, Provider,
        ProviderError, ProviderOutcome, RequestOptions, ToolCall, ToolInput, checked_stream,
    },
    session::{MessageContent, SessionMessage, ToolRequest},
};
use syzygy_runtime_storage::{LogError, Write};
use syzygy_session_policy::OutputBuffer;

use crate::{
    Error,
    context::{self, Origin},
    entries::{self, ModelEnd, ModelStart},
    host::answer,
    state::State,
    turn::{Interrupt, Next, Turn, blank, notice},
};

pub(crate) const TRUNCATED: &str = "The provider cut off the previous response at its output limit. Continue with a smaller step and a shorter response. No tool call from that response ran.";

/// The source a reply's content names: the agent's own words. Its entry's
/// `source` is the model.
pub(crate) const REPLY_SOURCE: &str = "agent";

/// One request in flight and the output it has streamed.
pub(crate) struct Invocation {
    pub id: String,
    pub through: u64,
    pub profile: String,
    /// The conversation's own request, rather than a summary or evidence
    /// request: its output reaches the host's live port.
    own: bool,
    /// Whether any reply text streamed.
    streamed: bool,
    buffer: OutputBuffer,
    fragments: usize,
    flushed: Instant,
}

impl Invocation {
    pub(crate) fn new(start: &ModelStart) -> Self {
        Self {
            id: start.invocation.clone(),
            through: start.through,
            profile: start.profile.clone(),
            own: start.purpose.is_none(),
            streamed: false,
            buffer: OutputBuffer::default(),
            fragments: 0,
            flushed: Instant::now(),
        }
    }

    fn record(&mut self, delta: OutputDelta) {
        self.buffer.record_partial(delta.channel, &delta.text);
        self.buffer.enqueue(delta.channel, delta.text);
    }

    /// Whether output waits that should become durable now.
    fn due(&self, every: Duration) -> bool {
        self.buffer.has_pending() && (self.buffer.should_flush() || self.flushed.elapsed() >= every)
    }

    fn text(&self) -> &str {
        self.buffer.partial(OutputChannel::Text)
    }

    fn reasoning(&self) -> &str {
        self.buffer.partial(OutputChannel::Reasoning)
    }

    /// Summary requests have no outgoing message to hold their partial output.
    pub(crate) fn partial_detail(&self) -> Option<Value> {
        (!self.text().is_empty() || !self.reasoning().is_empty())
            .then(|| json!({"partial": {"text": self.text(), "reasoning": self.reasoning()}}))
    }
}

pub(crate) enum Streamed {
    Completed(ModelReply),
    Failed(ProviderError),
    Interrupted(Interrupt),
}

impl Turn<'_> {
    pub(crate) fn generate(&mut self, state: &State) -> Result<Next, Error> {
        let engine = self.engine;
        let host = engine.host();
        // The tools come first: a catalog that cannot be read now holds the
        // request off before anything else about it is asked for.
        let tools = match answer(host.tools(&self.conversation))? {
            Ok(tools) => tools,
            Err(failure) => return self.interrupted(state, failure),
        };
        let model = match answer(host.model(&self.conversation))? {
            Ok(model) => model,
            Err(failure) => return self.interrupted(state, failure),
        };
        let origin = Origin {
            profile: &model.profile,
            connection: model.provider.connection(),
        };
        let through = state.newest;
        let history = context::assemble(state, through, origin, host)?;
        let mut options = model.options.clone();
        options.tools = tools.advertised();
        // A checkpoint, a failure to fit or a usage notice comes first; the
        // turn then reads the conversation again before any request.
        if let Some(next) = self.prepare(state, &model, &tools, &history, &options)? {
            return Ok(next);
        }
        self.outcome.requests += 1;
        let start = ModelStart {
            invocation: entries::ids::invocation(through + 1),
            through,
            snapshot: context::snapshot(&history, &options),
            profile: model.profile.clone(),
            purpose: None,
            detail: None,
            request: model.provider.audit(&history, &options),
        };
        let operator = state.pending_input().filter(|message| message.steers());
        self.policy
            .observe_operator_inputs(operator.map(|message| message.id().to_owned()).collect());
        // The request covers exactly what was read: anything newer stays
        // pending for the next request.
        let write = Write {
            conversation: &self.conversation.id,
            after: Some(through),
            entries: &[entries::model_start(&start)],
        };
        match engine
            .log()
            .append_held(engine.workspace(), &[write], &mut self.hold)
        {
            Ok(appended) => {
                self.admit_dispatch(&appended)?;
                self.newest = through + 1;
            }
            Err(LogError::Stale) => return Ok(Next::Continue),
            Err(error) => return Err(error.into()),
        }
        self.offered = Some((start.invocation.clone(), Arc::clone(&tools)));
        self.seen.operator = false;
        let mut invocation = Invocation::new(&start);
        match self.stream(&mut invocation, model.provider, history, options)? {
            Streamed::Completed(reply) => self.complete(state, invocation, reply),
            Streamed::Failed(error) => self.fail(state, invocation, error),
            Streamed::Interrupted(interrupt) => self.interrupt(invocation, None, interrupt),
        }
    }

    pub(crate) fn stream(
        &mut self,
        invocation: &mut Invocation,
        provider: Arc<dyn Provider>,
        history: Vec<ModelItem>,
        mut options: RequestOptions,
    ) -> Result<Streamed, Error> {
        let lifetime = Arc::new(());
        options.cancellation = Some(Cancellation::new(&lifetime));
        if let Err(error) = provider.capabilities().check(&options) {
            return Ok(Streamed::Failed(error));
        }
        let (poll, flush) = (self.engine.settings().poll, self.engine.settings().flush);
        // Open the stream on the reader thread too. Waiting for the HTTP
        // headers can take just as long as waiting for the next frame.
        let open = std::iter::once_with(move || -> FrameStream {
            match provider.stream(&history, &options) {
                Ok(frames) => checked_stream(&history, frames),
                Err(error) => Box::new(std::iter::once(Err(error))),
            }
        });
        let mut frames = Producer::start(Box::new(open.flatten()));
        let tick = flush.min(poll).max(Duration::from_millis(5));
        let mut polled = Instant::now();
        let host = self.engine.host();
        loop {
            let frame = frames.next(tick);
            let check = polled.elapsed() >= poll;
            if check {
                self.alive()?;
            }
            match frame {
                Some(Ok(Frame::Delta(delta))) => {
                    if invocation.own {
                        invocation.streamed |= delta.channel == OutputChannel::Text;
                        host.output(&self.conversation, &invocation.id, &delta);
                    }
                    invocation.record(delta);
                }
                Some(Ok(Frame::Completed(reply))) => {
                    if invocation.own && !invocation.streamed && !reply.text.is_empty() {
                        let whole = OutputDelta {
                            channel: OutputChannel::Text,
                            text: reply.text.clone(),
                        };
                        host.output(&self.conversation, &invocation.id, &whole);
                    }
                    return Ok(Streamed::Completed(reply));
                }
                Some(Err(error)) => return Ok(Streamed::Failed(error)),
                None if frames.ended() => {
                    return Ok(Streamed::Failed(ProviderError::transient(
                        "the provider stream ended before its reply completed",
                    )));
                }
                None => {}
            }
            if invocation.due(flush) {
                self.flush(invocation)?;
            }
            if check {
                polled = Instant::now();
                self.observe()?;
                if let Some(interrupt) = self.seen.interrupt() {
                    return Ok(Streamed::Interrupted(interrupt));
                }
            }
        }
    }

    /// Make the output that waits durable, one `output` entry per batch.
    fn flush(&mut self, invocation: &mut Invocation) -> Result<(), Error> {
        while let Some(batch) = invocation.buffer.next_batch() {
            invocation.fragments += 1;
            let entry = entries::output(
                &invocation.id,
                invocation.fragments,
                batch.channel,
                batch.offset,
                &batch.text,
            );
            self.write(&[entry], &[])?;
            if !invocation.buffer.commit_batch(&batch) {
                return Err(Error::Invalid(
                    "streamed output changed while it was stored".into(),
                ));
            }
        }
        invocation.buffer.finish_flush();
        invocation.flushed = Instant::now();
        Ok(())
    }

    /// Commit the reply against the snapshot it answered, unless operator
    /// input, a stop or a cancel landed since.
    fn complete(
        &mut self,
        state: &State,
        invocation: Invocation,
        reply: ModelReply,
    ) -> Result<Next, Error> {
        // checked_stream verifies the supplied history. Also check calls
        // from the conversation's retired history before dispatch.
        let used = state.requested();
        if reply
            .calls
            .iter()
            .any(|call| used.contains(call.call_id.as_str()))
        {
            return self.fail(
                state,
                invocation,
                ProviderError::invalid("provider reused a tool call identity")
                    .with_usage(reply.usage.as_deref().copied())
                    .with_evidence(reply.replay),
            );
        }
        let message = reply_message(&invocation, &reply)?;
        let mut end = ModelEnd::new(&invocation.id, ProviderOutcome::Completed.as_str());
        end.usage = reply.usage.as_deref().copied();
        end.reply = Some(message.message_id().to_owned());
        let own = [self.model_message(&message)?, entries::model_end(&end)];
        loop {
            if let Some(interrupt) = self.seen.interrupt() {
                return self.interrupt(invocation, Some(&reply), interrupt);
            }
            match self.try_write(&own, &[]) {
                Ok(true) => break,
                Ok(false) => {}
                Err(error) => return Err(self.unrecorded(&invocation, error)),
            }
        }
        self.policy.provider_succeeded();
        Ok(Next::Continue)
    }

    /// A reply the log refused ends its request interrupted, when the log
    /// still takes entries, rather than leaving it open for recovery. It is
    /// not retried: whether the reply could ever land is unknown.
    fn unrecorded(&mut self, invocation: &Invocation, error: Error) -> Error {
        if matches!(error, Error::Lost | Error::NotFound(_)) {
            return error;
        }
        let mut end = ModelEnd::new(&invocation.id, "interrupted");
        end.reason = Some("unrecorded".into());
        end.failure = Some(json!({
            "kind": "output_unrecorded",
            "message": format!("The reply could not be recorded: {error}."),
            "certainty": "unknown_outcome",
            "retry_safe": false,
        }));
        // The request stays open for recovery if this write fails too.
        let _ = self.write(&[entries::model_end(&end)], &[]);
        error
    }

    /// Seal what arrived as an interrupted reply.
    fn interrupt(
        &mut self,
        invocation: Invocation,
        reply: Option<&ModelReply>,
        interrupt: Interrupt,
    ) -> Result<Next, Error> {
        let text = reply.map_or(invocation.text(), |reply| reply.text.as_str());
        let stopped = !matches!(interrupt, Interrupt::Steered);
        let message = partial(
            &invocation.id,
            &invocation.profile,
            text,
            invocation.reasoning(),
            None,
            stopped,
        )?;
        let mut end = ModelEnd::new(&invocation.id, "interrupted");
        end.usage = reply.and_then(|reply| reply.usage.as_deref()).copied();
        end.reason = Some(interrupt.reason().into());
        end.reply = Some(message.message_id().to_owned());
        let own = [self.model_message(&message)?, entries::model_end(&end)];
        self.write(&own, &[])?;
        Ok(match interrupt {
            Interrupt::Steered => Next::Continue,
            Interrupt::Stopped => Next::End(crate::Ended::Stopped),
            Interrupt::Cancelled => Next::End(crate::Ended::Cancelled),
        })
    }

    fn fail(
        &mut self,
        state: &State,
        invocation: Invocation,
        error: ProviderError,
    ) -> Result<Next, Error> {
        // A stop or cancel that landed while the request ran ends it, even
        // when the stream failed before the turn looked. One landing after
        // this look still wins: a failure is due only for a request that
        // started after the newest stop.
        self.observe()?;
        if let Some(interrupt @ (Interrupt::Stopped | Interrupt::Cancelled)) = self.seen.interrupt()
        {
            return self.interrupt(invocation, None, interrupt);
        }
        let failure = provider_failure(&error);
        let mut own = Vec::new();
        let mut end = ModelEnd::failed(&invocation.id, &error, failure.clone());
        if !blank(invocation.text()) || !blank(invocation.reasoning()) {
            let message = partial(
                &invocation.id,
                &invocation.profile,
                invocation.text(),
                invocation.reasoning(),
                Some(&failure),
                false,
            )?;
            end.reply = Some(message.message_id().to_owned());
            own.push(self.model_message(&message)?);
        }
        if error.kind == ErrorKind::Fault {
            // A defect in the provider's own code: nothing automatic can fix
            // it, so the conversation blocks and the turn fails loudly.
            end.blocked = true;
            own.push(entries::model_end(&end));
            self.halt(state, invocation.through, failure, own)?;
            return Err(Error::Host(error.message));
        }
        let retry_after = error.retry_after();
        let more = self.outcome.requests < self.engine.settings().max_iterations;
        let recovery = self.policy.provider_recovery(
            retry_after.map(|delay| delay.as_secs_f64()),
            error.is_transient(),
            more,
        );
        if let Some((delay, attempt, limit)) = recovery {
            self.policy.record_provider_recovery();
            let delay = Duration::from_secs_f64(delay);
            end.recovery = Some(attempt);
            end.retry_at = Some(self.engine.later(delay));
            own.push(entries::model_end(&end));
            own.push(recovery_notice(
                &invocation.id,
                &failure,
                delay,
                attempt,
                limit,
            )?);
            self.write(&own, &[])?;
            return Ok(Next::Sleep(delay));
        }
        if error.kind == ErrorKind::Filtered
            || (!error.is_transient()
                && error
                    .status
                    .is_some_and(|status| (400..500).contains(&status)))
        {
            end.blocked = true;
            own.push(entries::model_end(&end));
            return self.block(state, invocation.through, failure, own);
        }
        let (attempt, at) = self.continuation(state, retry_after);
        end.continuation = Some(attempt);
        end.retry_at = Some(at);
        own.push(entries::model_end(&end));
        self.continue_later(state, failure, (attempt, at), invocation.through, own)
    }
}

/// The outgoing message for a completed reply. Its result keeps what a
/// later request needs to replay it: the invocation, the host profile, the
/// provider's reply id and native replay evidence, the reasoning, and each
/// call's namespace and input kind.
fn reply_message(invocation: &Invocation, reply: &ModelReply) -> Result<SessionMessage, Error> {
    let requests = reply
        .calls
        .iter()
        .map(|call| {
            let arguments = match &call.input {
                ToolInput::Function { arguments } => arguments,
                ToolInput::Custom { input } => input,
            };
            ToolRequest::new(
                call.call_id.as_str(),
                call.name.as_str(),
                arguments.as_str(),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut result = Map::new();
    result.insert("invocation".into(), invocation.id.clone().into());
    result.insert("profile".into(), invocation.profile.clone().into());
    result.insert("reply".into(), reply.id.clone().into());
    if !reply.replay.is_null() {
        result.insert("replay".into(), reply.replay.clone());
    }
    if !invocation.reasoning().is_empty() {
        result.insert("reasoning".into(), invocation.reasoning().into());
    }
    let shaped = |call: &ToolCall| {
        call.namespace.is_some() || matches!(call.input, ToolInput::Custom { .. })
    };
    if reply.calls.iter().any(shaped) {
        let calls = reply
            .calls
            .iter()
            .map(|call| json!({"namespace": call.namespace, "custom": matches!(call.input, ToolInput::Custom { .. })}))
            .collect();
        result.insert("calls".into(), Value::Array(calls));
    }
    let content = MessageContent::new(
        reply.text.as_str(),
        REPLY_SOURCE,
        None,
        Some(result),
        requests,
    )?;
    Ok(SessionMessage::new(
        entries::reply_id(&invocation.id),
        MessageDirection::Outgoing,
        Arc::new(content),
        0,
    )?)
}

/// An interrupted reply: what streamed before it was cut off, by operator
/// steering, a stop, a provider failure or a dead worker.
pub(crate) fn partial(
    invocation: &str,
    profile: &str,
    text: &str,
    reasoning: &str,
    failure: Option<&Value>,
    stopped: bool,
) -> Result<SessionMessage, Error> {
    let fallback = if failure.is_some() {
        "Model generation interrupted by provider failure."
    } else if stopped {
        "Model turn stopped before it completed."
    } else {
        "Model turn interrupted by new operator input."
    };
    let mut result = Map::new();
    result.insert("invocation".into(), invocation.into());
    result.insert("profile".into(), profile.into());
    result.insert("reasoning".into(), reasoning.into());
    result.insert("interrupted".into(), true.into());
    if let Some(failure) = failure {
        result.insert("failure".into(), failure.clone());
    }
    if stopped {
        result.insert("stopped".into(), true.into());
    }
    let body = if blank(text) { fallback } else { text };
    let content = MessageContent::new(body, REPLY_SOURCE, None, Some(result), Vec::new())?;
    Ok(SessionMessage::new(
        entries::reply_id(invocation),
        MessageDirection::Outgoing,
        Arc::new(content),
        0,
    )?)
}

/// A provider failure in FCA's shape.
pub(crate) fn provider_failure(error: &ProviderError) -> Value {
    if error.kind == ErrorKind::Fault {
        return json!({
            "kind": "runtime_fault",
            "message": error.message,
            "certainty": "unknown_outcome",
            "retry_safe": false,
        });
    }
    let unreachable = error.disconnected;
    let mut failure = Map::new();
    let kind = match error.kind {
        ErrorKind::Filtered => "provider_filtered",
        ErrorKind::Truncated => "provider_truncated",
        _ if unreachable => "provider_unreachable",
        _ => "provider_rejected",
    };
    failure.insert("kind".into(), kind.into());
    failure.insert("message".into(), error.message.clone().into());
    let certainty = if unreachable {
        "unknown_outcome"
    } else {
        "observed_failure"
    };
    failure.insert("certainty".into(), certainty.into());
    failure.insert("retry_safe".into(), false.into());
    if !unreachable {
        failure.insert("status".into(), error.status.into());
    }
    if let Some(retry_after) = error.retry_after() {
        failure.insert("retry_after".into(), retry_after.as_secs_f64().into());
    }
    failure.insert("recoverable".into(), error.is_transient().into());
    Value::Object(failure)
}

fn recovery_notice(
    invocation: &str,
    failure: &Value,
    delay: Duration,
    attempt: usize,
    limit: usize,
) -> Result<syzygy_runtime_storage::NewEntry, Error> {
    let seconds = delay.as_secs_f64();
    let text = if failure["kind"] == "provider_truncated" {
        format!("{TRUNCATED} Retrying in {seconds}s (recovery {attempt}/{limit}).")
    } else {
        format!(
            "Model provider interrupted generation. Automatically continuing this agent in {seconds}s (recovery {attempt}/{limit}). \
            Continue the existing task from retained messages and tool results; reconcile retained job IDs rather than repeating submissions. \
            If the response was unusable, take a smaller actionable step; author incrementally rather than reasoning through the entire program again."
        )
    };
    let mut result = Map::new();
    result.insert(
        "providerRecovery".into(),
        json!({"invocationId": invocation, "attempt": attempt, "delaySeconds": seconds, "failure": failure}),
    );
    notice(format!("notice:recovery:{invocation}"), text, Some(result))
}

/// What the frame-reading thread hands the turn.
enum Produced {
    Frame(Result<Frame, ProviderError>),
    /// The provider's stream panicked; the turn panics with it.
    Panic(Box<dyn std::any::Any + Send>),
    End,
}

/// A provider stream read on a thread of its own, one frame for each ask,
/// so the engine thread can make waiting output durable while the provider
/// is idle. When the engine stops asking, a reader that waits for an ask
/// drops the stream at once, which closes the provider's connection before
/// the turn goes on; one still reading drops it when its frame arrives.
struct Producer {
    asks: Option<mpsc::Sender<()>>,
    frames: mpsc::Receiver<Produced>,
    reader: Option<thread::JoinHandle<()>>,
    asked: bool,
    ended: bool,
}

impl Producer {
    fn start(mut frames: FrameStream) -> Self {
        let (asks, asked) = mpsc::channel::<()>();
        let (sender, receiver) = mpsc::channel();
        let reader = thread::spawn(move || {
            while asked.recv().is_ok() {
                let next = panic::catch_unwind(AssertUnwindSafe(|| frames.next()));
                let produced = match next {
                    Ok(Some(frame)) => Produced::Frame(frame),
                    Ok(None) => Produced::End,
                    Err(payload) => Produced::Panic(payload),
                };
                let last = !matches!(produced, Produced::Frame(_));
                if sender.send(produced).is_err() || last {
                    break;
                }
            }
            drop(frames);
        });
        Self {
            asks: Some(asks),
            frames: receiver,
            reader: Some(reader),
            asked: false,
            ended: false,
        }
    }

    /// The next frame, or None when none arrived within `wait` or the
    /// stream ended.
    fn next(&mut self, wait: Duration) -> Option<Result<Frame, ProviderError>> {
        if self.ended {
            return None;
        }
        if !self.asked {
            let asked = self.asks.as_ref().is_some_and(|asks| asks.send(()).is_ok());
            if !asked {
                self.ended = true;
                return None;
            }
            self.asked = true;
        }
        match self.frames.recv_timeout(wait) {
            Ok(Produced::Frame(frame)) => {
                self.asked = false;
                Some(frame)
            }
            Ok(Produced::Panic(payload)) => {
                self.ended = true;
                panic::resume_unwind(payload)
            }
            Ok(Produced::End) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.ended = true;
                None
            }
            Err(mpsc::RecvTimeoutError::Timeout) => None,
        }
    }

    fn ended(&self) -> bool {
        self.ended
    }
}

impl Drop for Producer {
    fn drop(&mut self) {
        self.asks.take();
        if let Some(reader) = self.reader.take()
            && (!self.asked || self.ended)
        {
            // The reader is between frames or done: it drops the stream now.
            let _ = reader.join();
        }
    }
}
