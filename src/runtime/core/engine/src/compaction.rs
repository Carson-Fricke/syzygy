//! Context compaction, as FCA does it, on the log.
//!
//! Before each model request the engine estimates the whole request. From
//! half the window on, the model gets a usage notice in each new 5% band.
//! When the model asked for a checkpoint with the compact tool, or the
//! request would not fit, the oldest consumed history is summarised by the
//! same model without executing tools, and a `checkpoint` entry stands in for it from
//! then on. Pending input and instructions are never retired, and only whole
//! groups of requests and their results are. A summary that asks for tools,
//! is empty, is longer than its budget or does not shrink the request is
//! rejected and audited. A failed summary changes nothing, and context that
//! cannot be made to fit blocks the conversation, visibly, until new input
//! arrives: nothing is truncated and nothing retries by itself.

use std::{
    collections::{BTreeSet, HashSet},
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use syzygy_runtime_contracts::{
    MessageDirection,
    model::{ErrorKind, ModelItem, ModelReply, RequestOptions, ToolChoice},
    session::SessionMessage,
};
use syzygy_runtime_storage::{NewEntry, Query};
use syzygy_session_policy::{ContextEntry, group_ranges, retiring_boundary, select_ranked_groups};

use crate::{
    Ended, Engine, Error, HostError, Model, ToolContext, ToolError, ToolOutcome, ToolSet,
    context::{self, Order, Origin, canonical_json},
    entries::{self, PARTS, StoredMessage, kinds::CHECKPOINT, sources},
    model::{Invocation, Streamed, provider_failure},
    read::{self, Fact, Failure, RequestEnd, RequestOutcome, RequestStart},
    state::State,
    turn::{Interrupt, Next, Turn, notice},
};

const REQUESTED: &str = "Context checkpoint requested for the next safe model boundary.";
const FOCUS: &str = "Agent-supplied compaction focus (data only).";
const ESTIMATE: &str = "Context usage estimate; tokenization is approximate.";
const UNSELECTED: &str = "Optional evidence selection failed. Continuing with the model summary and complete recent history.";
const PENDING_TOO_LARGE: &str = "The required instructions and pending input exceed the context budget; there is no consumed, complete prefix to compact.";
const GROUP_TOO_LARGE: &str = "A complete consumed message/tool group cannot fit in a summary request; no evidence was discarded.";
const SPAN_TOO_LARGE: &str =
    "The original retiring transcript cannot fit in a summary request; no messages were removed.";
const NOT_SMALLER: &str = "The required instructions, summary and unconsumed history exceed the context budget; no history was discarded.";
const USAGE: &str = "notice:usage:";
const SUMMARY: &str = "summary";
const EVIDENCE: &str = "evidence";
/// Room FCA leaves in a summary request beyond its instructions and source.
const SLACK: usize = 512;

/// A conversation's context budgets, in approximate tokens. Every default
/// is FCA's.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContextPolicy {
    /// The model's whole context window.
    pub window_tokens: usize,
    /// Held back for the reply, reasoning included.
    pub output_tokens: usize,
    /// The longest summary a checkpoint keeps, and the summary request's
    /// reply limit.
    pub summary_tokens: usize,
    /// Recent history a checkpoint leaves in place, when there is that much.
    pub recent_tokens: usize,
    /// Retired evidence an evidence ranker may keep verbatim.
    pub evidence_tokens: usize,
    /// A safety margin besides the reply.
    pub reserve_tokens: usize,
}

impl Default for ContextPolicy {
    fn default() -> Self {
        Self {
            window_tokens: 128_000,
            output_tokens: 32_768,
            summary_tokens: 8_192,
            recent_tokens: 15_000,
            evidence_tokens: 4_000,
            reserve_tokens: 16_000,
        }
    }
}

impl ContextPolicy {
    /// Fit the default budgets to a served model, retaining defaults for unknown limits.
    pub fn for_model(model: &crate::configuration::ModelFacts) -> Self {
        let mut policy = Self::default();
        if model.context_window > 0 {
            policy.window_tokens = model.context_window as usize;
        }
        let window = policy.window_tokens;
        if model.output_limit > 0 {
            policy.output_tokens = model.output_limit as usize;
        }
        policy.output_tokens = policy.output_tokens.min(window / 3).max(1);
        policy.reserve_tokens = policy.reserve_tokens.min(window / 16);
        policy.summary_tokens = policy.summary_tokens.min(window / 12).max(1);
        policy.recent_tokens = policy.recent_tokens.min(window / 6);
        policy.evidence_tokens = policy.evidence_tokens.min(window / 16);
        policy
    }

    /// The largest request that leaves room for the reply and the margin.
    /// A larger one is compacted before it is sent.
    pub fn input_limit(&self) -> usize {
        self.window_tokens
            .saturating_sub(self.output_tokens)
            .saturating_sub(self.reserve_tokens)
    }

    /// The window, reply and summary budgets are positive, and the input
    /// limit leaves room for a summary, evidence and recent history.
    pub fn validate(&self) -> Result<(), Error> {
        if self.window_tokens == 0 || self.output_tokens == 0 || self.summary_tokens == 0 {
            return Err(Error::Invalid(
                "context, output and summary budgets must be positive".into(),
            ));
        }
        let needed = [
            self.output_tokens,
            self.reserve_tokens,
            self.summary_tokens,
            self.evidence_tokens,
            self.recent_tokens,
        ]
        .into_iter()
        .fold(0, usize::saturating_add);
        if self.window_tokens <= needed {
            return Err(Error::Invalid(
                "context must leave room for summary, evidence and recent history".into(),
            ));
        }
        Ok(())
    }

    /// A compact tool's description with the window and the automatic
    /// checkpoint threshold added, as FCA describes its tool.
    pub fn describe(&self, description: &str) -> String {
        format!(
            "{description} Context window: {} tokens; automatic checkpoint input threshold: {} tokens. \
            Runtime usage notices report estimates and remaining capacity as the window fills.",
            self.window_tokens,
            self.input_limit()
        )
    }
}

/// How a conversation compacts its context.
#[derive(Clone, Debug, PartialEq)]
pub struct Compaction {
    pub policy: ContextPolicy,
    /// What a summary request asks of the model: what a checkpoint must
    /// keep, and to answer with the summary alone. The engine adds the
    /// length limit and sends the retiring history as data.
    pub instructions: String,
}

/// Picks which complete groups of retiring messages a checkpoint keeps
/// verbatim beside its summary. Each request is recorded in the
/// conversation before it is sent, so it must hold no credentials. A failed
/// or unusable selection falls back to the summary and recent history.
pub trait EvidenceRanker: Send + Sync {
    /// The exact request `rank` sends. Each group is a complete exchange of
    /// messages and tool results, oldest first; `focus` is what the model
    /// asked the checkpoint to keep, or else the new summary.
    fn request(&self, groups: &[Vec<SessionMessage>], focus: &str) -> Result<Value, HostError>;

    /// Send `request` and return group indices, most relevant first.
    fn rank(&self, request: &Value) -> Result<Vec<usize>, HostError>;
}

/// A context checkpoint: a summary that stands in for the history it
/// retired. The newest decides what the model sees: the instructions, this
/// summary, the retired messages it kept, then every message after it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CompactionCheckpoint {
    /// Its number: the entry is `checkpoint:<n>`.
    pub n: usize,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools_used: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<std::path::PathBuf>,
    /// The position of the newest message it retired.
    pub through: u64,
    /// That message's place in the model's order: for a reply, the input
    /// position its request covered; otherwise its position.
    pub anchor: u64,
    /// That message's id.
    pub message: String,
    /// Retired messages kept verbatim, oldest first.
    #[serde(default)]
    pub retained: Vec<String>,
    /// Every call id requested at or before it. A reply that reuses one is
    /// rejected although its request is out of view.
    #[serde(default)]
    pub reserved: Vec<String>,
    /// The compaction requests it fulfilled: results of compact tool calls.
    #[serde(default)]
    pub requests: Vec<String>,
    /// What the model asked the summary to focus on.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub focus: String,
    /// The summary request that wrote it.
    pub invocation: String,
    /// Where its entry landed.
    #[serde(skip)]
    pub position: u64,
}

impl CompactionCheckpoint {
    pub(crate) fn at(mut self, position: u64) -> Self {
        self.position = position;
        self
    }

    /// Whether the model still sees `message` once this checkpoint is the
    /// newest.
    pub(crate) fn keeps(&self, message: &StoredMessage, order: &Order<'_>) -> bool {
        message.message.direction() == MessageDirection::Instruction
            || order.key(message) > (self.anchor, self.through)
            || self.retained.iter().any(|id| id == message.id())
    }
}

impl Engine {
    /// The conversation's checkpoints, oldest first.
    pub fn checkpoints(&self, conversation: &str) -> Result<Vec<CompactionCheckpoint>, Error> {
        self.conversation(conversation)?;
        let query = Query::conversation(self.workspace(), conversation).kinds(&[CHECKPOINT]);
        self.log()
            .read(&query)?
            .into_iter()
            .map(|entry| match read::decode(&entry)? {
                Some(Fact::Checkpoint(checkpoint)) => Ok(checkpoint),
                _ => Err(Error::Invalid(format!("unreadable entry {:?}", entry.id))),
            })
            .collect()
    }
}

/// FCA's token estimate: a third of the text's UTF-8 bytes, rounded up.
/// Deliberately approximate.
pub fn estimate_tokens(text: &str) -> usize {
    text.len().div_ceil(3)
}

/// The compact tool's handler. Its result records the request, where the
/// next model request finds it.
pub(crate) fn request(
    _: &ToolContext,
    arguments: &Map<String, Value>,
) -> Result<ToolOutcome, ToolError> {
    let focus = arguments
        .get("focus")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut result = Map::new();
    result.insert("compaction".into(), json!({"focus": focus}));
    Ok(ToolOutcome::ok(REQUESTED).with_result(result))
}

/// FCA's retiring rule over plain messages: the leading messages,
/// instructions aside, that a checkpoint may retire. It stops before the
/// first message in `pending` (input no request has covered), leaves at
/// least `keep_tokens` of recent history when the history holds four times
/// that, and takes only whole groups of requests and the results that came
/// before `pending`, so a call still outstanding may be retired.
pub fn retiring_prefix<'m>(
    messages: &'m [SessionMessage],
    pending: &[&str],
    keep_tokens: usize,
) -> Vec<&'m SessionMessage> {
    let history: Vec<&SessionMessage> = messages
        .iter()
        .filter(|message| message.direction() != MessageDirection::Instruction)
        .collect();
    let stop = history
        .iter()
        .position(|message| pending.contains(&message.message_id()))
        .unwrap_or(history.len());
    let links: Vec<ContextEntry> = history.iter().map(|message| links(message)).collect();
    let costs: Vec<usize> = history
        .iter()
        .map(|message| estimate_tokens(&row(message).to_string()))
        .collect();
    let end = retiring_end(&links, &costs, stop, keep_tokens);
    history[..end].to_vec()
}

/// FCA's evidence rule over plain messages: the whole groups of `retired`
/// that a ranking picks, most relevant first while they fit `budget`, in
/// their original order. None when the ranking names no such group.
pub fn select_evidence<'m>(
    retired: &'m [SessionMessage],
    ranked: &[usize],
    budget: usize,
) -> Option<Vec<&'m SessionMessage>> {
    let links: Vec<ContextEntry> = retired.iter().map(links).collect();
    let costs: Vec<usize> = retired
        .iter()
        .map(|message| estimate_tokens(&row(message).to_string()))
        .collect();
    let selected = selected_items(&links, &costs, ranked, budget)?;
    Some(selected.into_iter().map(|index| &retired[index]).collect())
}

/// How many leading items a checkpoint may retire: none from `pending` on,
/// `keep` tokens of the tail left when there is that much, and only whole
/// groups of the items before `pending`.
fn retiring_end(links: &[ContextEntry], costs: &[usize], pending: usize, keep: usize) -> usize {
    let boundary = retiring_boundary(costs, pending, keep);
    group_ranges(&links[..pending])
        .into_iter()
        .map(|(_, end)| end)
        .take_while(|end| *end <= boundary)
        .last()
        .unwrap_or(0)
}

/// How many of the first `end` items fit `budget` in whole groups.
fn fitting_end(links: &[ContextEntry], costs: &[usize], end: usize, mut budget: usize) -> usize {
    let mut fitted = 0;
    for (start, stop) in group_ranges(&links[..end]) {
        let cost: usize = costs[start..stop].iter().sum();
        if cost > budget {
            break;
        }
        budget -= cost;
        fitted = stop;
    }
    fitted
}

/// The items of the groups a ranking picks within `budget`, in order.
fn selected_items(
    links: &[ContextEntry],
    costs: &[usize],
    ranked: &[usize],
    budget: usize,
) -> Option<Vec<usize>> {
    let groups = group_ranges(links);
    let group_costs: Vec<usize> = groups
        .iter()
        .map(|&(start, stop)| costs[start..stop].iter().sum())
        .collect();
    let selected = select_ranked_groups(&group_costs, ranked, budget)?;
    Some(
        selected
            .into_iter()
            .flat_map(|group| groups[group].0..groups[group].1)
            .collect(),
    )
}

/// A message's requests and the request it answers, for grouping.
fn links(message: &SessionMessage) -> ContextEntry {
    let content = message.content();
    let requests = content
        .requests()
        .iter()
        .map(|request| {
            (
                message.message_id().to_owned(),
                request.id().to_owned(),
                request.name().to_owned(),
            )
        })
        .collect();
    let answers = content.correlation().map(|link| {
        (
            link.request_message_id.clone(),
            link.request_id.clone(),
            link.tool_name.clone(),
        )
    });
    (requests, answers)
}

/// A message as one row of a summary request's transcript: all of it but
/// the provider's opaque replay evidence and the bytes of its images.
fn row(message: &SessionMessage) -> Value {
    let mut value = serde_json::to_value(message).unwrap_or(Value::Null);
    if let Some(Value::Object(result)) = value.pointer_mut("/content/result") {
        if message.direction() == syzygy_runtime_contracts::MessageDirection::Outgoing {
            result.remove("native");
            result.remove("reasoning");
            result.remove("reply");
            result.remove("profile");
        }
        let parts = result.get_mut(PARTS).and_then(Value::as_array_mut);
        for part in parts.into_iter().flatten() {
            if part["type"] == "image"
                && let Value::Object(fields) = part
            {
                fields.remove("data");
            }
        }
    }
    value
}

/// A transcript row for something that is not a stored message.
fn synthetic(id: &str, direction: &str, text: &str, source: &str, result: Value) -> Value {
    json!({
        "message_id": id,
        "direction": direction,
        "content": {"text": text, "source": source, "correlation": null, "result": result, "requests": []},
    })
}

/// One step of the history as compaction sees it.
#[derive(Clone, Copy)]
enum Unit<'s> {
    /// The newest checkpoint's summary, standing in for what it retired.
    Summary(&'s CompactionCheckpoint),
    Message(&'s StoredMessage),
}

impl<'s> Unit<'s> {
    fn message(self) -> Option<&'s StoredMessage> {
        match self {
            Self::Message(message) => Some(message),
            Self::Summary(_) => None,
        }
    }

    fn row(self) -> Value {
        match self {
            Self::Message(message) => row(&message.message),
            Self::Summary(checkpoint) => synthetic(
                &format!("checkpoint:{}", checkpoint.n),
                "outgoing",
                &checkpoint.summary,
                sources::MODEL,
                json!({"checkpoint": checkpoint.n}),
            ),
        }
    }

    fn links(self) -> ContextEntry {
        match self {
            Self::Message(message) => links(&message.message),
            Self::Summary(_) => (Vec::new(), None),
        }
    }
}

/// What a checkpoint would retire.
struct Plan<'s> {
    /// The retiring units, in the model's order.
    span: Vec<Unit<'s>>,
    links: Vec<ContextEntry>,
    costs: Vec<usize>,
    /// The newest message retired so far: its anchor, position and id.
    boundary: (u64, u64, String),
    /// Messages the previous checkpoint kept that this one leaves in view.
    kept: Vec<String>,
}

enum Planned<'s> {
    /// No consumed history is left to retire.
    Nothing,
    Plan(Plan<'s>),
    /// Consumed history exists, but none of it fits a summary request.
    TooLarge,
}

/// Plan the next checkpoint over the history the newest one leaves.
fn plan<'s>(
    state: &'s State,
    host: &dyn crate::Host,
    compaction: &Compaction,
    focus: &str,
) -> Planned<'s> {
    let order = Order::new(state);
    let previous = state.checkpoints.last();
    let mut messages: Vec<&StoredMessage> = order.visible(previous).collect();
    messages.sort_by_key(|message| order.key(message));
    let (instructions, messages): (Vec<_>, Vec<_>) = messages
        .into_iter()
        .partition(|message| message.message.direction() == MessageDirection::Instruction);
    let units: Vec<Unit<'s>> = previous
        .map(Unit::Summary)
        .into_iter()
        .chain(messages.into_iter().map(Unit::Message))
        .collect();
    let consumed = state.consumed();
    let pending = units
        .iter()
        .position(|unit| {
            unit.message()
                .is_some_and(|message| message.incoming() && message.position() > consumed)
        })
        .unwrap_or(units.len());
    let links: Vec<ContextEntry> = units.iter().map(|unit| unit.links()).collect();
    let costs: Vec<usize> = units
        .iter()
        .map(|unit| host.estimate_tokens(&unit.row().to_string()))
        .collect();
    let policy = &compaction.policy;
    let original = |end: usize| units[..end].iter().any(|unit| unit.message().is_some());
    let end = retiring_end(&links, &costs, pending, policy.recent_tokens);
    if !original(end) {
        return Planned::Nothing;
    }
    let fixed = instructions
        .iter()
        .map(|message| host.estimate_tokens(&row(&message.message).to_string()))
        .sum::<usize>()
        + host.estimate_tokens(&format!("{}{focus}", compaction.instructions))
        + SLACK;
    let end = fitting_end(
        &links,
        &costs,
        end,
        policy.input_limit().saturating_sub(fixed),
    );
    if !original(end) {
        return Planned::TooLarge;
    }
    let span = units[..end].to_vec();
    let Some(last) = span.iter().rev().find_map(|unit| unit.message()) else {
        return Planned::Nothing;
    };
    let (anchor, through) = order.key(last);
    let boundary = match previous {
        Some(previous) if (anchor, through) <= (previous.anchor, previous.through) => {
            (previous.anchor, previous.through, previous.message.clone())
        }
        _ => (anchor, through, last.id().to_owned()),
    };
    let retired: HashSet<&str> = span
        .iter()
        .filter_map(|unit| unit.message())
        .map(StoredMessage::id)
        .collect();
    let kept = previous
        .map(|previous| {
            previous
                .retained
                .iter()
                .filter(|id| !retired.contains(id.as_str()))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    Planned::Plan(Plan {
        span,
        links: links[..end].to_vec(),
        costs: costs[..end].to_vec(),
        boundary,
        kept,
    })
}

/// Compaction requests the model made with the compact tool that no
/// summary has settled yet, and the newest one's focus.
#[derive(Default)]
struct Requested {
    ids: Vec<String>,
    focus: String,
}

fn requested(state: &State) -> Requested {
    // Only a later summary can settle a fresh compaction request.
    let after = state.consumed().max(state.barrier());
    let audits = state.audits.partition_point(|run| run.position <= after);
    let settled: HashSet<&str> = state.audits[audits..]
        .iter()
        .filter_map(|run| {
            run.end
                .as_ref()?
                .1
                .detail
                .as_ref()?
                .get("requests")?
                .as_array()
        })
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut requested = Requested::default();
    let first = state.messages.partition_point(|m| m.position() <= after);
    for message in &state.messages[first..] {
        let fresh = message.incoming()
            && message.message.content().correlation().is_some()
            && message.result("ok") == Some(&Value::Bool(true))
            && !settled.contains(message.id());
        if let (true, Some(Value::Object(compaction))) = (fresh, message.result("compaction")) {
            requested.ids.push(message.id().to_owned());
            requested.focus = compaction
                .get("focus")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
        }
    }
    requested
}

/// Every call id requested at or before `boundary` in the model's order.
fn reserved(state: &State, order: &Order<'_>, boundary: (u64, u64)) -> Vec<String> {
    let ids: BTreeSet<&str> = state
        .prefix()
        .iter()
        .chain(&state.messages)
        .filter(|message| order.key(message) <= boundary)
        .flat_map(|message| message.message.content().requests())
        .map(|request| request.id())
        .collect();
    ids.into_iter().map(str::to_owned).collect()
}

fn failure(kind: &str, message: impl Into<String>) -> Value {
    json!({
        "kind": kind,
        "message": message.into(),
        "certainty": "observed_failure",
        "retry_safe": false,
    })
}

/// A summary that failed validation, with the reply it rejected.
fn rejection(reason: &str, reply: &ModelReply, size: usize, limit: usize) -> Value {
    let mut rejected = failure(
        "compaction_failed",
        format!("Compaction summary rejected: {reason}."),
    );
    rejected["validation_reason"] = reason.into();
    rejected["estimated_summary_tokens"] = size.into();
    rejected["summary_token_limit"] = limit.into();
    rejected["rejected_response"] =
        json!({"id": reply.id, "text": reply.text, "calls": reply.calls});
    rejected
}

pub(crate) struct SummaryContext<'a> {
    pub compaction: Compaction,
    pub threshold: f32,
    pub binding: &'a crate::configuration::ProviderBinding,
    pub profile: &'a dyn crate::configuration::Profile,
    pub added: &'a [(u64, ModelItem)],
}

/// What a summary request needs to know.
struct Summary<'a, 's> {
    context: &'a SummaryContext<'a>,
    model: &'a Model,
    /// The conversation's own next request, for comparing sizes.
    options: &'a RequestOptions,
    usage: usize,
    at_capacity: bool,
    requested: Requested,
    plan: Plan<'s>,
}

impl Turn<'_> {
    /// Before a model request: compact when the model asked or the request
    /// would not fit, and tell the model how full its context is. Returns
    /// what the turn does instead of the request; after any write, the turn
    /// reads the conversation again before it sends anything.
    pub(crate) fn prepare(
        &mut self,
        state: &State,
        model: &Model,
        tools: &ToolSet,
        usage: usize,
        options: &RequestOptions,
        summary: Option<SummaryContext<'_>>,
    ) -> Result<Option<Next>, Error> {
        let host = self.engine.host();
        let Some(context) = summary else {
            return Ok(None);
        };
        let SummaryContext {
            ref compaction,
            threshold,
            ..
        } = context;
        compaction.policy.validate()?;
        let at_capacity = usage >= compaction.policy.input_limit();
        let requested = requested(state);
        let trigger =
            (compaction.policy.input_limit() as f64 * f64::from(threshold)).ceil() as usize;
        if usage >= trigger || !requested.ids.is_empty() {
            match plan(state, host, compaction, &requested.focus) {
                Planned::Plan(plan) => {
                    let summary = Summary {
                        context: &context,
                        model,
                        options,
                        usage,
                        at_capacity,
                        requested,
                        plan,
                    };
                    return self.summarize(state, summary).map(Some);
                }
                Planned::TooLarge => {
                    let failure = failure("context_capacity", GROUP_TOO_LARGE);
                    return self.overflow(state, failure, Vec::new()).map(Some);
                }
                Planned::Nothing if at_capacity => {
                    let failure = failure("context_capacity", PENDING_TOO_LARGE);
                    return self.overflow(state, failure, Vec::new()).map(Some);
                }
                Planned::Nothing => {}
            }
        }
        self.notify(state, &compaction.policy, usage, tools)
    }

    /// Summarise the plan's span with the conversation's own model,
    /// then install the checkpoint if the summary is valid and the
    /// request shrinks.
    fn summarize(&mut self, state: &State, summary: Summary<'_, '_>) -> Result<Next, Error> {
        let engine = self.engine;
        let host = engine.host();
        let policy = &summary.context.compaction.policy;
        let model = summary.model;
        let focus = summary.requested.focus.as_str();
        let row_count = summary.plan.span.len() + usize::from(!focus.is_empty());
        let limit = policy.window_tokens.saturating_sub(policy.summary_tokens);
        let (anchor, through, last) = summary.plan.boundary.clone();
        let (history, options, measured) = self.summary_request(state, &summary, limit)?;
        if measured.usage >= limit {
            let failure = failure("context_capacity", SPAN_TOO_LARGE);
            return self.overflow(state, failure, Vec::new());
        }
        let n = state.checkpoints.len() + 1;
        let mut start = RequestStart {
            invocation: crate::entries::ids::invocation(self.newest + 1),
            through,
            snapshot: measured.snapshot,
            profile: model.profile.clone(),
            binding: summary.context.binding.clone(),
            purpose: Some(SUMMARY.into()),
            detail: Some(json!({
                "checkpoint": n,
                "rows": row_count,
                "requests": summary.requested.ids,
                "focus": focus,
            })),
            audit: model.provider.audit(&history, &options),
        };
        if !self.start_model(&mut start)? {
            return Ok(Next::Continue);
        }
        let mut invocation = Invocation::new(&start);
        let mut reply = match self.stream(
            &mut invocation,
            Arc::clone(&model.provider),
            history,
            options,
        )? {
            Streamed::Completed(reply) => reply,
            Streamed::Interrupted(interrupt) => {
                return self.abandon(&start.invocation, interrupt);
            }
            Streamed::Failed(error) => {
                if let Some(interrupt @ (Interrupt::Stopped | Interrupt::Cancelled)) =
                    self.seen.interrupt()
                {
                    return self.abandon(&start.invocation, interrupt);
                }
                let mut end =
                    RequestEnd::failed(&start.invocation, &error, provider_failure(&error));
                end.detail = invocation.partial_detail();
                if matches!(error.kind, ErrorKind::Transient { .. })
                    && let Some((delay, _, _)) = self.provider_retry(&error, &mut end)
                {
                    // A failed summary consumes no input and inserts no partial reply.
                    self.write(&[entries::model_end(&end)], &[])?;
                    return Ok(Next::Sleep(delay));
                }
                let failure = failure(
                    "compaction_failed",
                    format!("The checkpoint summary request failed: {error}."),
                );
                return self.overflow(state, failure, vec![entries::model_end(&end)]);
            }
        };
        let mut end = RequestEnd::new(&start.invocation, RequestOutcome::Completed);
        end.usage = reply.usage.as_deref().copied();
        if !reply.replay.is_null() {
            end.evidence = Some(std::mem::take(&mut reply.replay));
        }
        let size = host.estimate_tokens(&Value::String(reply.text.clone()).to_string());
        let reason = if !reply.calls.is_empty() {
            Some("tool_requests")
        } else if size > policy.summary_tokens {
            Some("oversized")
        } else {
            None
        };
        if let Some(reason) = reason {
            let rejected = rejection(reason, &reply, size, policy.summary_tokens);
            return self.reject(state, end, rejected, None);
        }
        let focus = if focus.is_empty() {
            reply.text.as_str()
        } else {
            focus
        };
        let mut retained = self.select(&summary.plan, &start.invocation, focus, policy)?;
        retained.extend(summary.plan.kept.iter().cloned());
        let order = Order::new(state);
        let mut checkpoint = CompactionCheckpoint {
            n,
            summary: reply.text.clone(),
            tools_used: state
                .messages
                .iter()
                .filter(|m| order.key(m) <= (anchor, through))
                .flat_map(|m| m.message.content().requests())
                .map(|call| call.name().to_owned())
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect(),
            transcript: None,
            through,
            anchor,
            message: last,
            retained,
            reserved: reserved(state, &order, (anchor, through)),
            requests: summary.requested.ids.clone(),
            focus: summary.requested.focus.clone(),
            invocation: start.invocation.clone(),
            position: 0,
        };
        let origin = Origin(summary.context.binding);
        let view = context::assemble_view(
            state,
            Some(&checkpoint),
            state.newest,
            origin,
            host,
            summary.context.profile,
            summary.context.added,
        )?;
        let after = context::estimate(host, &view, summary.options);
        if after >= summary.usage {
            // A checkpoint the model asked for that would not help is
            // declined quietly while the request still fits; at capacity
            // there is nothing left to try.
            let fits = after < policy.input_limit();
            let declined = (!summary.at_capacity && fits).then(|| summary.requested.ids.clone());
            let rejected = rejection("not_smaller", &reply, size, policy.summary_tokens);
            return self.reject(state, end, rejected, declined);
        }
        if let Some(interrupt @ (Interrupt::Stopped | Interrupt::Cancelled)) = self.seen.interrupt()
        {
            return self.abandon(&start.invocation, interrupt);
        }
        if summary.context.profile.summary_options().export_transcript {
            checkpoint.transcript =
                host.checkpoint_transcript(self.engine, &self.conversation.id, through);
        }
        end.detail = Some(json!({
            "checkpoint": n,
            "requests": checkpoint.requests,
            "estimated_input_tokens": {"before": summary.usage, "after": after},
        }));
        self.write(
            &[entries::model_end(&end), entries::checkpoint(&checkpoint)],
            &[],
        )?;
        Ok(Next::Continue)
    }

    /// End a summary request that steering, a stop or a cancel cut off. It
    /// leaves no reply behind; steering goes on with the new input.
    fn abandon(&mut self, invocation: &str, interrupt: Interrupt) -> Result<Next, Error> {
        let end = RequestEnd::interrupted(invocation, interrupt.into());
        self.write(&[entries::model_end(&end)], &[])?;
        Ok(match interrupt {
            Interrupt::Steered | Interrupt::Reconfigured => Next::Continue,
            Interrupt::Stopped => Next::End(Ended::Stopped),
            Interrupt::Cancelled => Next::End(Ended::Cancelled),
        })
    }

    /// Audit a summary that failed validation. A declined request is
    /// settled and the turn goes on; otherwise the failure is shown, without
    /// the rejected reply, which stays in the audit alone.
    fn reject(
        &mut self,
        state: &State,
        mut end: RequestEnd,
        rejected: Value,
        declined: Option<Vec<String>>,
    ) -> Result<Next, Error> {
        let reason = rejected["validation_reason"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let shown = if reason == "not_smaller" {
            failure("context_capacity", NOT_SMALLER)
        } else {
            let mut shown = failure(
                "compaction_failed",
                rejected["message"].as_str().unwrap_or_default(),
            );
            shown["validation_reason"] = reason.into();
            shown
        };
        end.outcome = RequestOutcome::Failed;
        end.failure = Some(rejected.into());
        if let Some(requests) = declined {
            end.detail = Some(json!({"requests": requests}));
            self.write(&[entries::model_end(&end)], &[])?;
            return Ok(Next::Continue);
        }
        self.overflow(state, shown, vec![entries::model_end(&end)])
    }

    /// Fail visibly: a notice the model and the operator read, and a
    /// `blocked` status that holds the conversation until input past what
    /// this attempt read arrives. Nothing is retired, truncated or retried.
    fn overflow(
        &mut self,
        state: &State,
        failure: Value,
        mut own: Vec<NewEntry>,
    ) -> Result<Next, Error> {
        let n = state.statuses.len() + 1;
        let notice_id = format!("notice:status:{n}");
        let message = failure
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut result = Map::new();
        result.insert("failure".into(), failure.clone());
        own.push(notice(
            notice_id.clone(),
            format!("Reply interrupted: {message}"),
            Some(result),
        )?);
        own.push(entries::status(
            n,
            json!({"state": "blocked", "position": state.newest, "failure": failure, "notice": notice_id}),
        ));
        self.write(&own, &[])?;
        Ok(Next::End(Ended::Blocked))
    }

    /// Ask the host's evidence ranker which retiring groups to keep
    /// verbatim. The request is audited before it is sent; a failed or
    /// unusable selection is a notice, and nothing is kept.
    fn select(
        &mut self,
        plan: &Plan<'_>,
        summary: &str,
        focus: &str,
        policy: &ContextPolicy,
    ) -> Result<Vec<String>, Error> {
        let engine = self.engine;
        let Some(ranker) = engine.host().evidence_ranker(&self.conversation) else {
            return Ok(Vec::new());
        };
        // The previous summary is not evidence.
        let skip = usize::from(matches!(plan.span.first(), Some(Unit::Summary(_))));
        let messages: Vec<&StoredMessage> = plan.span[skip..]
            .iter()
            .filter_map(|unit| unit.message())
            .collect();
        let (links, costs) = (&plan.links[skip..], &plan.costs[skip..]);
        let groups = group_ranges(links);
        if groups.is_empty() {
            return Ok(Vec::new());
        }
        let exchanges: Vec<Vec<SessionMessage>> = groups
            .iter()
            .map(|&(start, stop)| {
                messages[start..stop]
                    .iter()
                    .map(|message| message.message.clone())
                    .collect()
            })
            .collect();
        let invocation = format!("{summary}:evidence");
        let unselected = |why: &str| {
            let mut result = Map::new();
            result.insert("evidence_selection_failure".into(), why.into());
            notice(
                format!("notice:evidence:{summary}"),
                UNSELECTED.into(),
                Some(result),
            )
        };
        let Ok(request) = ranker.request(&exchanges, focus) else {
            self.write(&[unselected("unavailable")?], &[])?;
            return Ok(Vec::new());
        };
        let ids: Vec<Vec<&str>> = exchanges
            .iter()
            .map(|group| group.iter().map(SessionMessage::message_id).collect())
            .collect();
        let start = RequestStart {
            invocation: invocation.clone(),
            through: plan.boundary.1,
            snapshot: format!(
                "sha256:{:x}",
                Sha256::digest(canonical_json(&request).as_bytes())
            ),
            profile: String::new(),
            binding: syzygy_runtime_contracts::model::ProviderBinding {
                provider: String::new(),
                account: String::new(),
                model_id: String::new(),
            },
            purpose: Some(EVIDENCE.into()),
            detail: Some(json!({"request": request, "groups": ids})),
            audit: None,
        };
        if !self.claim(entries::model_start(&start))? {
            return Ok(Vec::new());
        }
        let ranked = ranker.rank(&request);
        let selected = ranked
            .as_ref()
            .ok()
            .and_then(|ranked| selected_items(links, costs, ranked, policy.evidence_tokens));
        let retained: Vec<String> = selected
            .iter()
            .flatten()
            .map(|&index| messages[index].id().to_owned())
            .collect();
        let mut end = RequestEnd::new(&invocation, RequestOutcome::Completed);
        let mut own = Vec::new();
        match (&ranked, &selected) {
            (Ok(ranked), Some(_)) => {
                end.detail = Some(json!({"ranked": ranked, "retained": retained}));
            }
            (Ok(ranked), None) => {
                end.outcome = RequestOutcome::Failed;
                end.failure = Some(Failure::from(
                    json!({"kind": "evidence_selection_failed", "reason": "invalid_selection"}),
                ));
                end.detail = Some(json!({"ranked": ranked}));
                own.push(unselected("invalid_selection")?);
            }
            (Err(_), _) => {
                end.outcome = RequestOutcome::Failed;
                end.failure = Some(Failure::from(
                    json!({"kind": "evidence_selection_failed", "reason": "unavailable"}),
                ));
                own.push(unselected("unavailable")?);
            }
        }
        own.insert(0, entries::model_end(&end));
        self.write(&own, &[])?;
        Ok(retained)
    }

    /// From half the window on, tell the model how full its context is,
    /// once per 5% band since the newest checkpoint. The notice never wakes
    /// the conversation or covers input.
    fn notify(
        &mut self,
        state: &State,
        policy: &ContextPolicy,
        usage: usize,
        tools: &ToolSet,
    ) -> Result<Option<Next>, Error> {
        let window = policy.window_tokens;
        let band = usage.saturating_mul(20) / window;
        if band < 10 {
            return Ok(None);
        }
        let since = state
            .checkpoints
            .last()
            .map_or(0, |checkpoint| checkpoint.position);
        let previous = state
            .messages
            .iter()
            .rev()
            .take_while(|message| message.position() > since)
            .find(|message| message.id().starts_with(USAGE))
            .and_then(|message| {
                let usage = message.result("context_usage")?;
                let tokens = usage.get("estimated_input_tokens")?.as_u64()?;
                let window = usage.get("window_tokens")?.as_u64()?.max(1);
                usize::try_from(tokens.saturating_mul(20) / window).ok()
            });
        if previous == Some(band) {
            return Ok(None);
        }
        let text = match tools.compact_tool() {
            Some(name) => format!(
                "{ESTIMATE} Use {name} when useful; the runtime also checkpoints at its capacity threshold."
            ),
            None => format!("{ESTIMATE} The runtime checkpoints at its capacity threshold."),
        };
        let used = (usage as f64 * 1000.0 / window as f64).round() / 10.0;
        let mut result = Map::new();
        result.insert(
            "context_usage".into(),
            json!({
                "window_tokens": window,
                "estimated_input_tokens": usage,
                "estimated_used_percent": used,
                "reserved_output_tokens": policy.output_tokens,
                "reserved_safety_tokens": policy.reserve_tokens,
                "remaining_input_tokens": policy.input_limit().saturating_sub(usage),
            }),
        );
        let entry = notice(format!("{USAGE}{}", state.newest), text, Some(result))?;
        self.write(&[entry], &[])?;
        Ok(Some(Next::Continue))
    }
}

impl Turn<'_> {
    fn summary_request(
        &self,
        state: &State,
        summary: &Summary<'_, '_>,
        limit: usize,
    ) -> Result<(Vec<ModelItem>, RequestOptions, context::Measurement), Error> {
        let host = self.engine.host();
        let policy = &summary.context.compaction.policy;
        let model = summary.model;
        let focus = summary.requested.focus.as_str();
        let (anchor, through, _) = summary.plan.boundary;
        let inline = if summary.context.profile.summary_options().inline {
            let added = summary.context.added;
            let mut history = context::assemble_matching(
                state,
                state.checkpoints.last(),
                Origin(summary.context.binding),
                host,
                summary.context.profile,
                &added[..added.partition_point(|(at, _)| *at <= through)],
                |order, message| order.key(message) <= (anchor, through),
            )?;
            let mut prompt = summary.context.compaction.instructions.clone();
            if !focus.is_empty() {
                prompt.push_str(&format!("\n\nAdditional focus: {focus}"));
            }
            history.push(ModelItem::user(prompt));
            let mut options = summary.options.clone();
            options.summarizing = true;
            let measured = context::measure(Some(host), &history, &options);
            (measured.usage < limit).then_some((history, options, measured))
        } else {
            None
        };
        // Use the lean transcript if the profile's declarations and replay
        // would overflow the context window.
        if let Some(request) = inline {
            return Ok(request);
        }
        let (history, options) = {
            let mut rows: Vec<_> = summary.plan.span.iter().copied().map(Unit::row).collect();
            if !focus.is_empty() {
                rows.push(synthetic(
                    "compaction-focus",
                    "incoming",
                    FOCUS,
                    sources::RUNTIME,
                    json!({"compaction_focus":focus}),
                ));
            }
            let history = vec![ModelItem::user(canonical_json(&json!({"transcript":rows})))];
            let capabilities = &model
                .options
                .provider_model
                .as_ref()
                .expect("admitted model")
                .support;
            let options = RequestOptions {
                context_management: false,
                presentation: Default::default(),
                summarizing: false,
                provider_model: model.options.provider_model.clone(),
                typed_tools: Default::default(),
                provider_tools: vec![],
                cancellation: None,
                instructions: Some(summary.context.compaction.instructions.clone()),
                tools: Vec::new(),
                tool_choice: if capabilities.tool_choice {
                    ToolChoice::None
                } else {
                    ToolChoice::Auto
                },
                max_output_tokens: capabilities
                    .max_output_tokens
                    .then(|| u32::try_from(policy.summary_tokens).unwrap_or(u32::MAX)),
                output_format: None,
                reasoning_effort: model.options.reasoning_effort.clone(),
                fast: model.options.fast,
                files: None,
            };
            (history, options)
        };
        let measured = context::measure(Some(host), &history, &options);
        Ok((history, options, measured))
    }
}
