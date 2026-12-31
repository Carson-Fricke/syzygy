//! Context compaction, as FCA does it, on the log.
//!
//! Before each model request the engine estimates the whole request. From
//! half the window on, profiles using runtime notices get one per new 5% band.
//! When the model asked for a checkpoint with the compact tool, or the
//! request would not fit, the oldest consumed history is summarised by the
//! same model without executing tools, and a `checkpoint` entry stands in for it from
//! then on. Pending input and instructions are never retired, and only whole
//! groups of requests and their results are. A summary that asks for tools,
//! is empty, is longer than its budget or does not shrink the request is
//! rejected and audited. If an inline summary ignores the tool restriction,
//! try once with no declarations. A failed summary changes nothing, and
//! context that cannot be made to fit blocks the conversation until new input.

use std::{
    collections::{BTreeSet, HashSet},
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use syzygy_runtime_contracts::{
    MessageDirection,
    model::{ModelItem, ModelReply, RequestOptions, ToolChoice},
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

mod evidence;
mod planning;
mod summary;
use planning::{
    Plan, Planned, Requested, Unit, plan, requested, reserved, selected_items, synthetic,
};
pub use planning::{retiring_prefix, select_evidence};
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
    estimate_bytes(text.len())
}

/// Estimate static overhead when only the byte count was retained.
pub fn estimate_bytes(bytes: usize) -> usize {
    bytes.div_ceil(3)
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
        if reason == "tool_requests" {
            "The model requested a tool instead of summarizing the chat. No tool ran.".to_owned()
        } else {
            format!("Compaction summary rejected: {reason}.")
        },
    );
    rejected["validation_reason"] = reason.into();
    rejected["estimated_summary_tokens"] = size.into();
    rejected["summary_token_limit"] = limit.into();
    rejected["rejected_response"] =
        json!({"id": reply.id, "text": reply.text, "calls": reply.calls});
    rejected
}

pub(crate) struct SummaryContext<'a> {
    pub contract: Option<&'a crate::configuration::WireContract>,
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
        if context.profile.usage_notices() {
            self.notify(state, &compaction.policy, usage, tools)
        } else {
            Ok(None)
        }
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
            .find(|message| message.usage_notice())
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
