//! One model request. Its `model` entry lands exactly after the snapshot it
//! covers; streamed output becomes durable as `output` entries; the reply
//! commits only if no operator input, stop or cancel landed since. Operator
//! input steers: the partial reply is sealed and the turn goes again with
//! the new input. A provider failure is retried in the turn after 1, 2 and 4
//! seconds (longer when the provider asks, up to 60), then continues
//! automatically later. A filtered answer or client rejection waits for
//! fresh input. Hosts can render guidance for a smaller step from the recorded truncation.

mod outcome;
mod stream;
pub(crate) use outcome::{partial, provider_failure};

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
    session::{MessageContent, SessionMessage, ToolRequest, blank},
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
    turn::{Interrupt, Next, Turn, notice},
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
}
