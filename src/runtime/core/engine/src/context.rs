//! What the model sees: a conversation's messages projected for a provider,
//! with FCA's rules. A reply and its results form one tool group when every
//! call has a result. Only the originating binding sees native data.
//! Interrupted partial replies are shown as evidence of what arrived.
//!
//! Context assembly starts from the conversation's first message, or from
//! its newest checkpoint: the instructions, the checkpoint's summary, the
//! retired messages it kept verbatim, then every message after it. A result
//! whose request a checkpoint retired is shown as incoming evidence.
//!
//! A call's result is what the host renders for each message answering it,
//! then the parts each message keeps, such as images and structured data;
//! the call failed when any of them says `ok` is false. Evidence shows the
//! parts as text.

mod measurement;
mod projection;
pub(crate) use measurement::{Measurement, estimate, measure};
pub(crate) use projection::evidence;
use projection::{group, incomplete, ordinary};

use std::{
    collections::{BTreeSet, HashMap},
    fmt::Write as _,
};
use syzygy_runtime_contracts::model::AgentRoute;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use syzygy_provider_projection::{Continuation, IncompleteReason, Item, Message, Request, project};
use syzygy_runtime_contracts::{
    MessageDirection,
    model::{
        ModelItem, ModelReply, Part, RequestOptions, ToolCall, ToolInput, ToolOutput, ToolResult,
    },
    session::{SessionMessage, ToolRequest},
};

use crate::{
    CompactionCheckpoint, Error, Host,
    configuration::Profile,
    entries::{PARTS, StoredMessage},
    state::{Run, State},
};

use syzygy_tool_dispatch::{IMAGE_TOKENS, document_tokens};

/// Exact destination, including account identity.
#[derive(Clone, Copy)]
pub(crate) struct Origin<'a>(
    pub &'a syzygy_runtime_contracts::model::ProviderBinding,
    pub Option<&'a crate::configuration::WireContract>,
);

/// The model's order of a conversation's messages: each reply right after
/// the input its request covered, everything else by position. A message's
/// key is (its anchor, its position).
pub(crate) struct Order<'s> {
    state: &'s State,
}

impl<'s> Order<'s> {
    pub fn new(state: &'s State) -> Self {
        Self { state }
    }

    fn prefix_positions(&self) -> &HashMap<String, usize> {
        self.state.prefix_positions.get_or_init(|| {
            std::sync::Arc::new(
                self.state
                    .prefix()
                    .iter()
                    .enumerate()
                    .map(|(index, m)| (m.id().to_owned(), index))
                    .collect(),
            )
        })
    }

    /// Entries older than the checkpoint anchor cannot sort after it.
    /// Look up exceptions directly, then check the remaining suffix in
    /// model order to handle replies that raced with operator input.
    pub fn visible(
        &self,
        checkpoint: Option<&CompactionCheckpoint>,
    ) -> impl Iterator<Item = &'s StoredMessage> {
        let prefix = self.state.prefix();
        let messages = &self.state.messages;
        let mut kept = BTreeSet::new();
        let mut from = 0;
        if let Some(cp) = checkpoint {
            from = if cp.anchor == 0 {
                prefix.len().min(cp.through as usize)
            } else {
                prefix.len() + messages.partition_point(|m| m.position() < cp.anchor)
            };
            // Inherited context has already dropped source instructions.
            kept.extend(
                self.state
                    .instructions
                    .iter()
                    .map(|i| prefix.len() + i)
                    .take_while(|&i| i < from),
            );
            for id in &cp.retained {
                if let Some(i) = self
                    .state
                    .message_index
                    .get(id)
                    .map(|i| prefix.len() + i)
                    .or_else(|| self.prefix_positions().get(id).copied())
                    && i < from
                {
                    kept.insert(i);
                }
            }
        }
        kept.into_iter()
            .chain(from..prefix.len() + messages.len())
            .map(move |i| {
                if i < prefix.len() {
                    &prefix[i]
                } else {
                    &messages[i - prefix.len()]
                }
            })
            .filter(move |message| checkpoint.is_none_or(|cp| cp.keeps(message, self)))
    }

    /// The request `message` replies to.
    fn request(&self, message: &StoredMessage) -> Option<&Run> {
        let invocation = message.result("invocation").and_then(Value::as_str);
        let run = self
            .state
            .run_index
            .get(invocation?)
            .map(|&i| &self.state.runs[i]);
        run.filter(|_| message.outgoing())
    }

    pub fn key(&self, message: &StoredMessage) -> (u64, u64) {
        if message.position() == 0 {
            return (
                0,
                self.prefix_positions()
                    .get(message.id())
                    .map_or(0, |&i| i as u64 + 1),
            );
        }
        let request = self.request(message);
        let anchor = request.map_or(message.position(), |run| run.start.through);
        (anchor, message.position())
    }

    /// The last position whose changes the model read before `message`: a
    /// reply's request carried those recorded where it started.
    fn read(&self, message: &StoredMessage) -> u64 {
        let request = self.request(message);
        request.map_or(message.position(), |run| run.position)
    }
}

/// The model's history: every message at or before `through`, each reply
/// placed right after the input its request covered, as `checkpoint` would
/// leave it. Each `added` item goes right before the first message that
/// followed it, so a request's own changes stay ahead of its reply.
pub(crate) fn assemble_view(
    state: &State,
    checkpoint: Option<&CompactionCheckpoint>,
    through: u64,
    origin: Origin<'_>,
    host: &dyn Host,
    profile: &dyn Profile,
    added: &[(u64, ModelItem)],
) -> Result<Vec<ModelItem>, Error> {
    assemble_matching(
        state,
        checkpoint,
        origin,
        host,
        profile,
        added,
        |_, message| message.position() <= through,
    )
}

/// Summaries use model order, which can differ from append order when
/// input arrives during a request. Both paths project tool groups alike.
pub(crate) fn assemble_matching(
    state: &State,
    checkpoint: Option<&CompactionCheckpoint>,
    origin: Origin<'_>,
    host: &dyn Host,
    profile: &dyn Profile,
    added: &[(u64, ModelItem)],
    include: impl Fn(&Order<'_>, &StoredMessage) -> bool,
) -> Result<Vec<ModelItem>, Error> {
    let order = Order::new(state);
    let replay_failures = profile.replay_transport_failures();
    let usage_notices = profile.usage_notices();
    let mut scope: Vec<&StoredMessage> = order
        .visible(checkpoint)
        .filter(|message| include(&order, message))
        // A job wakeup schedules a turn. The active profile renders the
        // corresponding job end exactly once, including after a switch.
        .filter(|m| m.job_wakeup().is_none())
        .filter(|m| replay_failures || !m.transport_failure())
        .filter(|m| usage_notices || !m.usage_notice())
        .collect();
    scope.sort_by_key(|message| order.key(message));
    for message in &scope {
        if let Some(route) = message.agent_route()
            && route.encrypted()
            && (!route.matches(origin.0, origin.1)
                || route.split(message.message.content().text()).is_none()
                || !message.incoming()
                || !message.parts().is_empty())
        {
            return Err(Error::Invalid(
                "encrypted assignment requires its original account, model and wire contract"
                    .into(),
            ));
        }
    }
    let mut items = Vec::new();
    let mut handoff = None;
    if let Some(checkpoint) = checkpoint {
        scope.retain(|message| {
            let instruction = message.message.direction() == MessageDirection::Instruction;
            if instruction {
                items.push(ModelItem::Developer(
                    message.message.content().text().to_owned(),
                ));
            }
            !instruction
        });
        handoff = Some((items.len(), checkpoint));
        items.push(ModelItem::Assistant {
            reply: ModelReply {
                id: format!("checkpoint:{}", checkpoint.n),
                text: checkpoint.summary.clone(),
                calls: Vec::new(),
                replay: Value::Null,
                usage: None,
            },
            results: Vec::new(),
        });
    }
    let shape: Vec<Message> = scope.iter().map(|message| planned(message)).collect();
    let plan = project(&shape).map_err(|error| Error::Invalid(error.to_string()))?;
    items.reserve(plan.len());
    let mut added = added.iter().peekable();
    for item in plan {
        let index = match &item {
            Item::Ordinary { index }
            | Item::Incomplete { index, .. }
            | Item::Group { index, .. } => *index,
        };
        while let Some((_, item)) = added.next_if(|(at, _)| *at <= order.read(scope[index])) {
            items.push(item.clone());
        }
        let mut projected = match item {
            Item::Ordinary { index } => ordinary(scope[index], origin, host),
            Item::Incomplete { index, reason } => incomplete(scope[index], reason, host),
            Item::Group { index, results } => group(&scope, index, &results, origin, host),
        };
        let reminder = match &mut projected {
            ModelItem::Assistant { reply, results } if !results.is_empty() => {
                let usage = order
                    .request(scope[index])
                    .and_then(|run| run.end.as_ref()?.1.usage);
                profile.prepare_tool_results(&origin.0.model_id, reply, usage, results)
            }
            _ => None,
        };
        items.push(projected);
        items.extend(reminder);
    }
    items.extend(added.map(|(_, item)| item.clone()));
    profile.prepare_history(&mut items, handoff);
    Ok(items)
}

fn planned(message: &StoredMessage) -> Message {
    let content = message.message.content();
    let requests: Vec<Request> = content
        .requests()
        .iter()
        .map(|request| Request {
            id: request.id().to_owned(),
            name: request.name().to_owned(),
        })
        .collect();
    let continuation = Continuation::Local;
    Message {
        message_id: message.id().to_owned(),
        requests,
        correlation: content.correlation().cloned(),
        continuation,
    }
}

impl crate::configuration::Resolution {
    /// Check before committing a message to a running or reopened agent.
    /// Assembly repeats the check in case its destination changed in the meantime.
    pub fn accepts_delivery(&self, data: &Value) -> bool {
        AgentRoute::read(data).is_none_or(|route| {
            !route.encrypted()
                || route.matches(
                    &self.resolved.binding,
                    self.provider_model.contract.as_ref(),
                )
        })
    }
}

/// FCA's rendering of an incoming message: its content as canonical JSON,
/// without requests, native replay evidence or the parts the model reads
/// after it. A tool result leaves out the arguments when they repeat the
/// call's own.
pub fn render(message: &SessionMessage, request: Option<&ToolRequest>) -> String {
    let mut value = serde_json::to_value(message.content()).unwrap_or(Value::Null);
    if let Value::Object(fields) = &mut value {
        fields.remove("requests");
        if let Some(Value::Object(result)) = fields.get_mut("result") {
            for key in ["native", "reasoning", "profile", "reply", "calls"] {
                result.remove(key);
            }
            result.remove(PARTS);
            let repeated = request
                .and_then(|request| serde_json::from_str::<Value>(request.arguments()).ok())
                .filter(Value::is_object)
                .is_some_and(|arguments| result.get("arguments") == Some(&arguments));
            if repeated {
                result.remove("arguments");
            }
        }
    }
    canonical_json(&value)
}

/// JSON with sorted keys, no spaces and only ASCII characters, as Python's
/// `json.dumps(value, sort_keys=True, separators=(",", ":"))` writes it.
pub fn canonical_json(value: &Value) -> String {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Object(fields) => {
                let mut entries: Vec<_> = fields.iter().collect();
                entries.sort_by(|left, right| left.0.cmp(right.0));
                Value::Object(
                    entries
                        .into_iter()
                        .map(|(key, value)| (key.clone(), sorted(value)))
                        .collect::<Map<_, _>>(),
                )
            }
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    let text = sorted(value).to_string();
    let mut ascii = String::with_capacity(text.len());
    for character in text.chars() {
        if character.is_ascii() {
            ascii.push(character);
        } else {
            let mut units = [0; 2];
            for unit in character.encode_utf16(&mut units) {
                let _ = write!(ascii, "\\u{unit:04x}");
            }
        }
    }
    ascii
}
