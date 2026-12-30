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

use std::{
    collections::{BTreeSet, HashMap},
    fmt::Write as _,
};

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
            && message.encrypted_assignment().is_some()
            && !origin.matches(route)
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
            Item::Incomplete { index, reason } => incomplete(scope[index], reason),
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

impl Origin<'_> {
    fn matches(self, record: &Value) -> bool {
        if record["binding"] != json!(self.0) {
            return false;
        }
        // Legacy native records did not have a contract field.
        match record.get("contract") {
            Some(contract) => *contract == json!(self.1),
            None => crate::configuration::WireContract::accepts(self.1, None),
        }
    }
}

impl crate::configuration::Resolution {
    /// Check before committing a message to a running or reopened agent.
    /// Assembly repeats the check in case its destination changed in the meantime.
    pub fn accepts_delivery(&self, data: &Value) -> bool {
        let Some(route) = data
            .get("agent_route")
            .filter(|r| r.get("binding").is_some())
        else {
            return true;
        };
        Origin(
            &self.resolved.binding,
            self.provider_model.contract.as_ref(),
        )
        .matches(route)
    }
}

fn replayable(message: &StoredMessage, origin: Origin<'_>) -> bool {
    message
        .result("native")
        .is_some_and(|native| origin.matches(native))
}

fn reply(
    message: &StoredMessage,
    text: String,
    calls: Vec<ToolCall>,
    origin: Origin<'_>,
) -> ModelReply {
    let local = replayable(message, origin);
    let replay = if local && !message.interrupted() {
        message
            .result("native")
            .map(|native| native["data"].clone())
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let id = if local {
        message
            .result("reply")
            .and_then(Value::as_str)
            .unwrap_or(message.id())
    } else {
        message.id()
    };
    ModelReply {
        id: id.to_owned(),
        text,
        calls,
        replay,
        // Accounting belongs to the original invocation, not its replay.
        usage: None,
    }
}

fn ordinary(message: &StoredMessage, origin: Origin<'_>, host: &dyn Host) -> ModelItem {
    let content = message.message.content();
    match message.message.direction() {
        MessageDirection::Instruction => ModelItem::Developer(content.text().to_owned()),
        MessageDirection::Incoming => {
            let mut output = ToolOutput::default();
            shown(&mut output, message, host.render(&message.message, None));
            // Only trusted deliveries can supply routing. User text is never parsed as an envelope.
            if let Some(route) = message.agent_route()
                && let (Some(author), Some(recipient)) =
                    (route["author"].as_str(), route["recipient"].as_str())
            {
                // Old histories combined the header and payload in one string.
                // New deliveries store the header on the route and the body as message text.
                if let [Part::Text { text }] = output.parts.as_slice() {
                    let task = route["header"]
                        .as_str()
                        .map(|header| (header, text.as_str()))
                        .or_else(|| {
                            text.split_at_checked(route["payload_start"].as_u64()?.try_into().ok()?)
                        });
                    if let Some((header, body)) = task {
                        let payload = if message.encrypted_assignment().is_some() {
                            Part::TaskPayload { text: body.into() }
                        } else {
                            Part::Text { text: body.into() }
                        };
                        output.parts = vec![
                            Part::Text {
                                text: header.into(),
                            },
                            payload,
                        ];
                    }
                }
                ModelItem::Agent {
                    author: author.into(),
                    recipient: recipient.into(),
                    parts: output.parts,
                }
            } else {
                ModelItem::User(output.parts)
            }
        }
        MessageDirection::Outgoing => {
            let text = if message.interrupted() && replayable(message, origin) {
                interrupted(message)
            } else {
                content.text().to_owned()
            };
            ModelItem::Assistant {
                reply: reply(message, text, Vec::new(), origin),
                results: Vec::new(),
            }
        }
    }
}

/// A partial reply as evidence: what streamed before it was cut off.
fn interrupted(message: &StoredMessage) -> String {
    syzygy_provider_projection::interrupted_text(
        message.message.content().text(),
        message
            .result("reasoning")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        message
            .result("failure")
            .is_some_and(|failure| !failure.is_null()),
        message.result("stopped").and_then(Value::as_bool) == Some(true),
    )
}

fn incomplete(message: &StoredMessage, reason: IncompleteReason) -> ModelItem {
    let label = match reason {
        IncompleteReason::ReusedIds => {
            "Incomplete request group (duplicate/reused request IDs) / runtime evidence:\n"
        }
        IncompleteReason::MissingResults => {
            "Incomplete request group (missing results) / runtime evidence:\n"
        }
        IncompleteReason::Interrupted => "Interrupted request / runtime evidence:\n",
    };
    let mut value = serde_json::to_value(&message.message).unwrap_or(Value::Null);
    if let Some(Value::Object(result)) = value.pointer_mut("/content/result") {
        for key in ["native", "reasoning", "profile", "reply", "calls"] {
            result.remove(key);
        }
    }
    ModelItem::user(format!("{label}{}", canonical_json(&value)))
}

fn group(
    scope: &[&StoredMessage],
    index: usize,
    results: &[Vec<usize>],
    origin: Origin<'_>,
    host: &dyn Host,
) -> ModelItem {
    let message = scope[index];
    let content = message.message.content();
    let namespaces = message.result("calls").and_then(Value::as_array);
    let calls = content
        .requests()
        .iter()
        .enumerate()
        .map(|(position, request)| {
            let shape = namespaces.and_then(|calls| calls.get(position));
            let namespace = shape
                .filter(|_| replayable(message, origin))
                .and_then(|shape| shape.get("namespace"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let arguments = if request.assignment()
                == Some(syzygy_runtime_contracts::model::Assignment::Encrypted)
                && !replayable(message, origin)
            {
                // An opaque argument is provider state, even when native replay
                // itself is omitted. Keep the call/result pair correlated.
                "{}".into()
            } else {
                request.arguments().to_owned()
            };
            let input = if shape
                .and_then(|shape| shape.get("custom"))
                .and_then(Value::as_bool)
                == Some(true)
            {
                ToolInput::Custom { input: arguments }
            } else {
                ToolInput::Function { arguments }
            };
            ToolCall {
                assignment: request.assignment(),
                call_id: request.id().to_owned(),
                namespace,
                name: request.name().to_owned(),
                input,
            }
        })
        .collect();
    let results = content
        .requests()
        .iter()
        .zip(results)
        .map(|(request, receipts)| ToolResult {
            call_id: request.id().to_owned(),
            output: output(scope, receipts, request, host),
        })
        .collect();
    ModelItem::Assistant {
        reply: reply(message, content.text().to_owned(), calls, origin),
        results,
    }
}

/// A call's result from the messages answering it, in order. The call
/// failed when any of them says `ok` is false.
fn output(
    scope: &[&StoredMessage],
    receipts: &[usize],
    request: &ToolRequest,
    host: &dyn Host,
) -> ToolOutput {
    let mut output = ToolOutput::default();
    for receipt in receipts {
        let message = scope[*receipt];
        // The start receipt settles dispatch durably. Only the child's
        // correlated return belongs in the foreground tool result.
        if receipts.len() > 1 && message.result("wait_for_return") == Some(&Value::Bool(true)) {
            continue;
        }
        shown(
            &mut output,
            message,
            host.render(&message.message, Some(request)),
        );
        output.error |= message.result("ok") == Some(&Value::Bool(false));
    }
    output
}

/// Add what the model reads of a message: the host's rendering of it, then
/// the parts it keeps. Text that follows text joins it on a new line, and
/// empty text is left out.
fn shown(output: &mut ToolOutput, message: &StoredMessage, rendered: String) {
    let parts = &mut output.parts;
    let keep = message.result("preserve_parts") == Some(&Value::Bool(true));
    output.preserve_parts |= keep;
    for part in std::iter::once(Part::Text { text: rendered }).chain(message.parts()) {
        match (parts.last_mut(), part) {
            (_, Part::Text { text }) if text.is_empty() => {}
            (Some(Part::Text { text: last }), Part::Text { text }) if !keep => {
                last.push('\n');
                last.push_str(&text);
            }
            (_, part) => parts.push(part),
        }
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
            result.remove("native");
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

/// Everything a request sends, as JSON, and the tokens its images,
/// documents and files count for. Without `bytes`, their bytes are left
/// out.
fn request(history: &[ModelItem], options: &RequestOptions, bytes: bool) -> (String, usize) {
    let mut media = 0;
    let items: Vec<Value> = history
        .iter()
        .map(|item| match item {
            ModelItem::Developer(text) => json!({"developer": text}),
            ModelItem::Reasoning(effort) => json!({"reasoning": effort}),
            ModelItem::Agent {
                author,
                recipient,
                parts,
                ..
            } => {
                let mut parts = json!(parts);
                media += elide(parts.as_array_mut(), bytes);
                json!({"agent_message":{"author":author,"recipient":recipient,"content":parts}})
            }
            ModelItem::User(parts) => {
                let mut parts = json!(parts);
                media += elide(parts.as_array_mut(), bytes);
                json!({"user": parts})
            }
            ModelItem::Assistant { reply, results } => {
                let mut results = json!(results);
                for result in results.as_array_mut().into_iter().flatten() {
                    let parts = result.pointer_mut("/output/parts");
                    media += elide(parts.and_then(Value::as_array_mut), bytes);
                }
                json!({"assistant": reply, "results": results})
            }
        })
        .collect();
    let mut request = json!({
        "items": null,
        "instructions": options.instructions,
        "tools": options.tools,
        "tool_choice": options.tool_choice,
        "max_output_tokens": options.max_output_tokens,
        "output_format": options.output_format.as_ref().map(|format| format!("{format:?}")),
        "reasoning_effort": options.reasoning_effort,
        "provider_tools":options.provider_tools,
        "context_management":options.context_management,
    });
    request["items"] = Value::Array(items);
    if options.fast {
        request["fast"] = true.into();
    }
    (request.to_string(), media)
}

/// The tokens serialized parts' images, documents and files count for,
/// leaving out inline bytes unless `keep`.
fn elide(parts: Option<&mut Vec<Value>>, keep: bool) -> usize {
    let mut tokens = 0;
    for part in parts.into_iter().flatten() {
        let media_type = part["media_type"].as_str().unwrap_or_default().to_owned();
        tokens += match part["type"].as_str() {
            Some("image") => IMAGE_TOKENS,
            Some("document") => {
                let encoded = part["data"].as_str().map_or(0, str::len);
                document_tokens(&media_type, encoded / 4 * 3)
            }
            Some("file") if media_type.starts_with("image/") => IMAGE_TOKENS,
            Some("file") => {
                let size = part["size"].as_u64().unwrap_or_default();
                document_tokens(&media_type, usize::try_from(size).unwrap_or(usize::MAX))
            }
            _ => continue,
        };
        if !keep && let Value::Object(fields) = part {
            fields.remove("data");
        }
    }
    tokens
}

/// Use the same serialized request for the digest and the token estimate.
/// Inline media needs a second encoding with its payloads elided.
pub(crate) struct Measurement {
    pub snapshot: String,
    pub usage: usize,
}
pub(crate) fn measure(
    host: Option<&dyn Host>,
    history: &[ModelItem],
    options: &RequestOptions,
) -> Measurement {
    let (text, media) = request(history, options, true);
    let snapshot = format!("sha256:{:x}", Sha256::digest(text.as_bytes()));
    let usage = host.map_or(0, |host| {
        if media == 0 {
            host.estimate_tokens(&text)
        } else {
            estimate(host, history, options)
        }
    });
    Measurement { snapshot, usage }
}

/// The approximate size of everything a request sends: its instructions,
/// tools, history and native replay evidence, with each image counted by
/// [`IMAGE_TOKENS`] and each document or file by its size, rather than
/// their bytes as text.
pub(crate) fn estimate(host: &dyn Host, history: &[ModelItem], options: &RequestOptions) -> usize {
    let (request, media) = request(history, options, false);
    host.estimate_tokens(&request) + media
}
