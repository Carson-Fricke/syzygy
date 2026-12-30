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
        Cancellation, ErrorKind, Frame, FrameStream, ModelItem, ModelReply, Prepared,
        ProviderError, RequestOptions, ToolCall, ToolInput, Transport, dispatch,
    },
    session::{MessageContent, SessionMessage, ToolRequest},
};
use syzygy_session_policy::{OutputBuffer, Purpose, Recovery};

use crate::{
    Error,
    configuration::{Configuration, ContextEvent, FactKind, PositionedBlock, Role},
    context::{self, Origin},
    entries,
    host::answer,
    read::{self, Failure, RequestEnd, RequestOutcome, RequestStart},
    state::State,
    turn::{Interrupt, Next, Turn, blank, notice},
};

pub(crate) const TRUNCATED: &str = "The provider cut off the previous response at its output limit. No tool call from that response ran.";

/// The source a reply's content names: the agent's own words. Its entry's
/// `source` is the model.
pub(crate) const REPLY_SOURCE: &str = "agent";

/// One request in flight and the output it has streamed.
pub(crate) struct Invocation {
    contract: Option<crate::configuration::WireContract>,
    pub id: String,
    pub through: u64,
    pub profile: String,
    pub binding: syzygy_runtime_contracts::model::ProviderBinding,
    /// The conversation's own request, rather than a summary or evidence
    /// request: its output reaches the host's live port.
    own: bool,
    /// Whether any reply text streamed.
    streamed: bool,
    /// A whole-message policy must see the answer before any publication.
    filter: Option<crate::ReplyFilter>,
    buffer: OutputBuffer,
    fragments: usize,
    flushed: Instant,
}

impl Invocation {
    pub(crate) fn new(start: &RequestStart) -> Self {
        Self {
            id: start.invocation.clone(),
            through: start.through,
            profile: start.profile.clone(),
            contract: start.contract.clone(),
            binding: start.binding.clone(),
            own: start.purpose.is_none(),
            streamed: false,
            filter: None,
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

impl Configuration {
    /// Project settings onto the inputs the model actually sees. Multiple
    /// edits before the same input have only one effective value. The
    /// journal and the bindings used to authorize tools stay untouched.
    fn position_permissions(&mut self, state: &State, on_prompt: bool) {
        let mut updates = std::collections::BTreeMap::new();
        let mut initial = None;
        self.events.retain(|(position, event)| {
            let ContextEvent::Facts(change) = event else {
                return true;
            };
            if change.changed != [FactKind::Permissions] {
                return true;
            }
            let next = state.runs.partition_point(|run| run.position < *position);
            if next == 0 {
                initial = Some(change.facts.permissions);
                return false;
            }
            let previous = state.runs[next - 1].position;
            let (boundary, at) = if on_prompt {
                let start = state.messages.partition_point(|m| m.position() <= previous);
                let Some(prompt) = state.messages[start..]
                    .iter()
                    .find(|m| m.source == crate::sources::OPERATOR)
                else {
                    return false;
                };
                (prompt.position(), prompt.position())
            } else {
                // Keep the edit's order relative to other settings. Moving it
                // to the request itself can reorder history on later replay.
                (previous, *position)
            };
            updates.insert(boundary, (at, event.clone()));
            false
        });
        if let Some(mode) = initial
            && let Some((_, ContextEvent::Facts(first))) = self.events.first_mut()
        {
            first.facts.permissions = mode;
        }
        if !updates.is_empty() {
            self.events.extend(updates.into_values());
            self.events.sort_by_key(|(at, _)| *at);
        }
    }
}

impl Turn<'_> {
    pub(crate) fn generate(&mut self, state: &State) -> Result<Next, Error> {
        let mut current = self.configuration(state)?;
        let engine = self.engine;
        let host = engine.host();
        let conversation = &self.conversation;
        let mut resources = match answer(host.resources(conversation, current.as_ref()))? {
            Ok(r) => r,
            Err(failure) => return self.interrupted(state, failure),
        };
        if let Some(recorded) = &mut current {
            resources.config = recorded.config.clone();
            if let Some(change) = resources.withdrawal(recorded)? {
                self.try_claim(&change)?;
                return Ok(Next::Continue);
            }
            if let Some(profile) = resources
                .registry
                .harnesses
                .get(&recorded.effective.resolved.harness.profile)
            {
                recorded.position_permissions(state, profile.permissions_on_prompt());
            }
        }
        let phase = crate::Agent::assignment(conversation)
            .and_then(|a| a.workflow)
            .is_some_and(|b| b.executor);
        let (prepared, delta) = resources.compose(current.as_ref(), state.newest, phase)?;
        let typed_tools = prepared.typed_tools();
        let snapshot = prepared.snapshot;
        let resolved = &snapshot.resolved;
        let binding = resolved.binding.clone();
        let mut model = resources.providers.remove(&binding).ok_or_else(|| {
            Error::Invalid(format!("missing provider binding {}", binding.provider))
        })?;
        if model.provider.connection() != binding.account
            || model
                .provider
                .model_id()
                .is_some_and(|id| id != binding.model_id)
            || model.provider.wire() != snapshot.provider_model.wire
        {
            return Err(Error::Invalid("provider session changed".into()));
        }
        let profile = resources
            .registry
            .harnesses
            .get(&resolved.harness.profile)
            .ok_or_else(|| Error::Invalid("missing profile".into()))?;
        let summary = match resolved.compaction {
            crate::configuration::Compaction::None => None,
            crate::configuration::Compaction::Summary { ref threshold } => {
                let policy = profile
                    .summary(&snapshot.facts())
                    .ok_or_else(|| Error::Invalid("missing summary instructions".into()))?;
                policy.policy.validate()?;
                Some((policy, *threshold.initial()))
            }
        };
        let through = state.newest;
        let journal = engine.journal_config(
            through + 1,
            conversation.term,
            &resources,
            &snapshot,
            current.as_ref(),
            delta,
        )?;
        let tools = prepared.handlers;
        let mut blocks = prepared.blocks;
        model.options.reasoning_effort = resolved.reasoning.clone();
        model.options.fast = resolved.fast;
        model.options.provider_tools = resolved.provider_tools.clone();
        model.options.typed_tools = typed_tools;
        model.options.provider_model = Some(Arc::new(snapshot.provider_model.clone()));
        model.options.presentation = prepared.needs.presentation;
        model.options.context_management =
            prepared.needs.context_management && snapshot.provider_model.support.context_management;
        let own = snapshot.provider_model.support.prompt
            == crate::configuration::Placement::Instructions
            && matches!(
                resources.config.spec().instructions,
                crate::configuration::Instructions::Own(_)
            );
        let head = blocks
            .iter()
            .take_while(|b| {
                b.position == 0 && (own || b.block.role == crate::configuration::Role::BasePrompt)
            })
            .count();
        model.options.instructions = (head > 0).then(|| {
            blocks
                .drain(..head)
                .map(|b| b.block.text)
                .collect::<Vec<_>>()
                .join("\n\n")
        });
        let origin = Origin(&binding, snapshot.provider_model.contract.as_ref());
        if conversation.kind == crate::Kind::Agent
            && !phase
            && let Some(prompt) = profile.child_prompt(&resources.config.spec().instructions)
        {
            model.options.instructions = Some(prompt);
            // The agent's own guidance is already in its working prompt.
            if let crate::configuration::Instructions::OnHarness(text) =
                &resources.config.spec().instructions
                && blocks
                    .first()
                    .is_some_and(|b| b.position == 0 && b.block.text == *text)
            {
                blocks.remove(0);
            }
        }
        let mut added: Vec<_> = blocks
            .into_iter()
            .map(|PositionedBlock { position, block }| {
                let item = match block.role {
                    Role::UserNote => ModelItem::user(block.text),
                    _ => ModelItem::Developer(block.text),
                };
                (position, item)
            })
            .collect();
        let efforts = prepared.efforts.into_iter();
        added.extend(efforts.map(|(position, effort)| (position, ModelItem::Reasoning(effort))));
        added.sort_by_key(|(position, _)| *position);
        let checkpoint = state.checkpoints.last();
        let history =
            context::assemble_view(state, checkpoint, through, origin, host, profile, &added)?;
        let mut options = model.options.clone();
        // The conversation reads any later effort where it changed.
        options.reasoning_effort = prepared.reasoning;
        options.tools = tools.advertised();
        options.files = engine.request_files();
        // A checkpoint, a failure to fit or a usage notice comes first; the
        // turn then reads the conversation again before any request.
        let summary = summary.map(|(policy, threshold)| crate::compaction::SummaryContext {
            compaction: policy,
            threshold,
            contract: snapshot.provider_model.contract.as_ref(),
            binding: &binding,
            profile,
            added: &added,
        });
        let measured = context::measure(summary.as_ref().map(|_| host), &history, &options);
        if let Some(next) =
            self.prepare(state, &model, &tools, measured.usage, &options, summary)?
        {
            return Ok(next);
        }
        let filter = match answer(self.engine.host().reply_filter(&self.conversation))? {
            Ok(filter) => filter,
            Err(failure) => return self.interrupted(state, failure),
        };
        self.journal = Some(journal);
        let mut start = RequestStart {
            contract: snapshot.provider_model.contract.clone(),
            invocation: entries::ids::invocation(through + 1),
            through,
            snapshot: measured.snapshot,
            profile: model.profile.clone(),
            binding: binding.clone(),
            purpose: None,
            detail: None,
            audit: model.provider.audit(&history, &options),
        };
        if !self.start_model(&mut start)? {
            return Ok(Next::Continue);
        }
        let operator = state.pending_input().filter(|message| message.steers());
        self.policy
            .observe_operator_inputs(operator.map(|message| message.id().to_owned()).collect());
        self.offered = Some((start.invocation.clone(), Arc::clone(&tools)));
        let mut invocation = Invocation::new(&start);
        invocation.filter = filter;
        match self.stream(&mut invocation, model.provider, history, options)? {
            Streamed::Completed(reply) => self.complete(state, invocation, reply),
            Streamed::Failed(error) => self.fail(state, invocation, error),
            Streamed::Interrupted(interrupt) => self.interrupt(invocation, None, interrupt),
        }
    }

    pub(crate) fn stream(
        &mut self,
        invocation: &mut Invocation,
        provider: Arc<dyn Transport>,
        history: Vec<ModelItem>,
        mut options: RequestOptions,
    ) -> Result<Streamed, Error> {
        let lifetime = Arc::new(());
        options.cancellation = Some(Cancellation::new(&lifetime));
        let binding = invocation.binding.clone();
        let row = options
            .provider_model
            .clone()
            .ok_or_else(|| Error::Invalid("missing admitted provider model".into()))?;
        let (poll, flush) = (self.engine.settings().poll, self.engine.settings().flush);
        // Open the stream on the reader thread too. Waiting for the HTTP
        // headers can take just as long as waiting for the next frame.
        let open = std::iter::once_with(move || -> FrameStream {
            let request = Prepared {
                history: &history,
                options: &options,
                binding: &binding,
            };
            match dispatch(provider.as_ref(), &request, &row) {
                Ok(frames) => frames,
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
                Some(Ok(Frame::Delta(_))) if invocation.filter.is_some() => {}
                Some(Ok(Frame::Delta(delta))) => {
                    if invocation.own {
                        invocation.streamed |= delta.channel == OutputChannel::Text;
                        host.output(&self.conversation, &invocation.id, &delta);
                    }
                    invocation.record(delta);
                }
                Some(Ok(Frame::Completed(reply))) => {
                    if invocation.own
                        && invocation.filter.is_none()
                        && !invocation.streamed
                        && !reply.text.is_empty()
                    {
                        let whole = OutputDelta {
                            channel: OutputChannel::Text,
                            text: reply.text.clone(),
                        };
                        host.output(&self.conversation, &invocation.id, &whole);
                    }
                    return Ok(Streamed::Completed(reply));
                }
                Some(Err(mut error)) => {
                    // Failed responses may contain the entire unapproved answer.
                    if invocation.filter.is_some() && !error.evidence.is_null() {
                        *error.evidence = Value::Null;
                        error.message = "Provider response failed before output filtering".into();
                    }
                    return Ok(Streamed::Failed(error));
                }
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
        let mut entries = vec![];
        while let Some(batch) = invocation.buffer.next_batch() {
            invocation.fragments += 1;
            let entry = entries::output(
                &invocation.id,
                invocation.fragments,
                batch.channel,
                batch.offset,
                &batch.text,
            );
            entries.push(entry);
            if !invocation.buffer.commit_batch(&batch) {
                return Err(Error::Invalid(
                    "streamed output changed while it was stored".into(),
                ));
            }
        }
        if !entries.is_empty() {
            self.write(&entries, &[])?;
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
        mut invocation: Invocation,
        mut reply: ModelReply,
    ) -> Result<Next, Error> {
        // checked_stream verifies the supplied history. Also check calls
        // from the conversation's retired history before dispatch.
        let used = state.requested();
        let filtered = invocation.filter.is_some();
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
                    .with_evidence(if filtered { Value::Null } else { reply.replay }),
            );
        }
        if let Some(filter) = invocation.filter.take() {
            self.observe()?;
            if let Some(interrupt) = self.seen.interrupt() {
                return self.interrupt(invocation, None, interrupt);
            }
            let result = filter(&reply.text);
            self.observe()?;
            if let Some(interrupt) = self.seen.interrupt() {
                return self.interrupt(invocation, None, interrupt);
            }
            match result {
                Ok(text) if text != reply.text => {
                    reply.text = text;
                    // Provider-native replay can contain the original words.
                    // Use canonical text and the original structured calls.
                    reply.replay = Value::Null;
                }
                Ok(_) => {}
                Err(message) => {
                    let failure = json!({"kind":"reply_blocked", "message":message});
                    let mut end = RequestEnd::new(&invocation.id, RequestOutcome::Failed);
                    end.usage = reply.usage.as_deref().copied();
                    end.blocked = true;
                    end.failure = Some(failure.clone().into());
                    return self.block(
                        state,
                        invocation.through,
                        failure,
                        vec![entries::model_end(&end)],
                    );
                }
            }
        }
        let message = reply_message(&invocation, &reply)?;
        let mut end = RequestEnd::new(&invocation.id, RequestOutcome::Completed);
        end.usage = reply.usage.as_deref().copied();
        end.reply = Some(message.message_id().to_owned());
        let own = [self.model_message(&message)?, entries::model_end(&end)];
        if filtered && !reply.text.is_empty() {
            self.engine.host().output(
                &self.conversation,
                &invocation.id,
                &OutputDelta {
                    channel: OutputChannel::Text,
                    text: reply.text.clone(),
                },
            );
        }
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
        let mut end = RequestEnd::interrupted(&invocation.id, read::Interrupt::Unrecorded);
        end.failure = Some(Failure::from(json!({
            "kind": "output_unrecorded",
            "message": format!("The reply could not be recorded: {error}."),
            "certainty": "unknown_outcome",
            "retry_safe": false,
        })));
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
        let mut end = RequestEnd::interrupted(&invocation.id, interrupt.into());
        end.usage = reply.and_then(|reply| reply.usage.as_deref()).copied();
        let next = match interrupt {
            Interrupt::Reconfigured => {
                // Audit the abandoned request without replaying its partial reply.
                end.detail = invocation.partial_detail();
                self.write(&[entries::model_end(&end)], &[])?;
                return Ok(Next::Continue);
            }
            Interrupt::Steered => Next::Continue,
            Interrupt::Stopped => Next::End(crate::Ended::Stopped),
            Interrupt::Cancelled => Next::End(crate::Ended::Cancelled),
        };
        let message = partial(
            &invocation.id,
            &invocation.profile,
            &invocation.binding,
            reply.map_or(invocation.text(), |reply| reply.text.as_str()),
            invocation.reasoning(),
            None,
            !matches!(interrupt, Interrupt::Steered),
        )?;
        end.reply = Some(message.message_id().to_owned());
        let own = [self.model_message(&message)?, entries::model_end(&end)];
        self.write(&own, &[])?;
        Ok(next)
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
        if let Some(
            interrupt @ (Interrupt::Stopped | Interrupt::Cancelled | Interrupt::Reconfigured),
        ) = self.seen.interrupt()
        {
            return self.interrupt(invocation, None, interrupt);
        }
        let failure = provider_failure(&error);
        let mut own = Vec::new();
        let mut end = RequestEnd::failed(&invocation.id, &error, failure.clone());
        if !blank(invocation.text()) || !blank(invocation.reasoning()) {
            let message = partial(
                &invocation.id,
                &invocation.profile,
                &invocation.binding,
                invocation.text(),
                invocation.reasoning(),
                Some(&failure),
                false,
            )?;
            end.reply = Some(message.message_id().to_owned());
            own.push(self.model_message(&message)?);
        }
        self.finish_failure(state, invocation.through, error, end, own, None)
    }

    /// Summary failures have no partial reply or recovery prompt. Keep their
    /// pending input intact and report their own diagnostic on a block.
    pub(crate) fn finish_failure(
        &mut self,
        state: &State,
        covered: u64,
        error: ProviderError,
        mut end: RequestEnd,
        mut own: Vec<syzygy_runtime_storage::NewEntry>,
        summary_failure: Option<Value>,
    ) -> Result<Next, Error> {
        let more = self.outcome.requests < self.engine.settings().max_iterations;
        let failure = end.failure.as_ref().expect("failed request").detail.clone();
        let purpose = if summary_failure.is_some() {
            Purpose::Summary
        } else {
            Purpose::Reply
        };
        match self.policy.provider_recovery(&error, purpose, more) {
            Recovery::Fault => {
                end.blocked = true;
                own.push(entries::model_end(&end));
                self.halt(state, covered, failure, own)?;
                Err(Error::Host(error.message))
            }
            Recovery::Retry {
                delay,
                attempt,
                limit,
            } => {
                end.recovery = Some(attempt);
                end.retry_at = Some(self.engine.later(delay));
                own.push(entries::model_end(&end));
                if summary_failure.is_none() {
                    own.push(recovery_notice(
                        &end.invocation,
                        &failure,
                        delay,
                        attempt,
                        limit,
                    )?);
                }
                self.write(&own, &[])?;
                Ok(Next::Sleep(delay))
            }
            Recovery::Block => {
                end.blocked = true;
                own.push(entries::model_end(&end));
                match summary_failure {
                    Some(reason) => self.overflow(state, reason, own),
                    None => self.block(state, covered, failure, own),
                }
            }
            Recovery::Schedule => {
                let (attempt, at) = self.continuation(state, error.retry_after());
                end.continuation = Some(attempt);
                end.retry_at = Some(at);
                own.push(entries::model_end(&end));
                self.continue_later(state, failure, (attempt, at), covered, own)
            }
        }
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
            .map(|request| request.with_assignment(call.assignment))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut result = Map::new();
    result.insert("invocation".into(), invocation.id.clone().into());
    result.insert("profile".into(), invocation.profile.clone().into());
    result.insert("reply".into(), reply.id.clone().into());
    result.insert(
        "native".into(),
        json!({"binding":invocation.binding,"contract":invocation.contract,"data":reply.replay}),
    );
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
    binding: &syzygy_runtime_contracts::model::ProviderBinding,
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
    result.insert("native".into(), json!({"binding":binding,"data":null}));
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
            "Model provider interrupted generation. Automatically continuing this agent in {seconds}s (recovery {attempt}/{limit})."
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
