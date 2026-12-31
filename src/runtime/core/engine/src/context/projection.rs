//! Project validated deliveries and correlated calls into model items.
use super::*;

fn replayable(message: &StoredMessage, origin: Origin<'_>) -> bool {
    message
        .result("native")
        .is_some_and(|native| origin.0.matches_record(origin.1, native))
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

pub(super) fn ordinary(message: &StoredMessage, origin: Origin<'_>, host: &dyn Host) -> ModelItem {
    let content = message.message.content();
    match message.message.direction() {
        MessageDirection::Instruction => ModelItem::Developer(content.text().to_owned()),
        MessageDirection::Incoming => {
            let mut output = ToolOutput::default();
            if let Some(route) = message.agent_route().filter(|route| route.encrypted()) {
                // Assembly validated the binding, address and payload before projecting any item.
                let (author, recipient) = route.endpoints().expect("validated assignment address");
                let (header, body) = route
                    .split(content.text())
                    .expect("validated assignment body");
                return ModelItem::Agent {
                    author: author.into(),
                    recipient: recipient.into(),
                    parts: vec![
                        Part::Text {
                            text: header.into(),
                        },
                        Part::TaskPayload { text: body.into() },
                    ],
                };
            }
            let rendered = if content.correlation().is_some() {
                host.render(&evidence(message, host), None)
            } else {
                host.render(&message.message, None)
            };
            shown(&mut output, message, rendered);
            // Only trusted deliveries can supply routing. User text is never parsed as an envelope.
            if let Some(route) = message.agent_route()
                && let Some((author, recipient)) = route.endpoints()
            {
                // Old histories combined the header and payload in one string.
                // New deliveries store the header on the route and the body as message text.
                if let [Part::Text { text }] = output.parts.as_slice() {
                    let task = route.split(text);
                    if let Some((header, body)) = task {
                        let payload = Part::Text { text: body.into() };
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

/// Only the destination's codec may replay opaque arguments. A host rendering
/// a receipt gets the same safe request that can appear in plain evidence.
fn redaction(request: &ToolRequest, shape: Option<&Value>, host: &dyn Host) -> Option<ToolRequest> {
    use syzygy_runtime_contracts::model::Assignment;
    let opaque = match request.assignment() {
        Some(Assignment::Encrypted) => true,
        Some(Assignment::Plaintext) => false,
        None => host.legacy_assignment(
            shape.and_then(|s| s.get("namespace")?.as_str()),
            request.name(),
        ),
    };
    opaque.then(|| {
        ToolRequest::new(request.id(), request.name(), "{}")
            .expect("existing request identity")
            .with_assignment(request.assignment())
    })
}

/// Context without a replay destination. Summaries, evidence ranking and
/// incomplete groups must never turn provider state into ordinary text.
pub(crate) fn evidence(message: &StoredMessage, host: &dyn Host) -> SessionMessage {
    use syzygy_runtime_contracts::session::MessageContent;
    let original = &message.message;
    let content = original.content();
    let opaque = message.encrypted_assignment().is_some();
    let receipt = content.correlation().is_some() && message.source == crate::sources::TOOL;
    if !opaque && !message.outgoing() && !receipt {
        return original.clone();
    }
    let result = content.result().filter(|_| !opaque).map(|fields| {
        fields
            .iter()
            .filter(|(key, _)| {
                // Receipts can repeat arguments after the request has been retired.
                if receipt {
                    return key.as_str() != "arguments";
                }
                !matches!(
                    key.as_str(),
                    "native" | "reasoning" | "profile" | "reply" | "calls"
                )
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    });
    let calls = message.result("calls");
    let requests = content
        .requests()
        .iter()
        .enumerate()
        .map(|(i, request)| {
            redaction(request, calls.and_then(|c| c.get(i)), host)
                .unwrap_or_else(|| request.clone())
        })
        .collect();
    let projected = MessageContent::new(
        if opaque { "" } else { content.text() },
        content.source(),
        content.correlation().cloned(),
        result,
        requests,
    )
    .expect("existing source and correlation");
    SessionMessage::new(
        message.id(),
        original.direction(),
        projected.into(),
        original.position(),
    )
    .expect("unchanged direction and correlation")
}

pub(super) fn incomplete(
    message: &StoredMessage,
    reason: IncompleteReason,
    host: &dyn Host,
) -> ModelItem {
    let label = match reason {
        IncompleteReason::ReusedIds => {
            "Incomplete request group (duplicate/reused request IDs) / runtime evidence:\n"
        }
        IncompleteReason::MissingResults => {
            "Incomplete request group (missing results) / runtime evidence:\n"
        }
        IncompleteReason::Interrupted => "Interrupted request / runtime evidence:\n",
    };
    let value = serde_json::to_value(evidence(message, host)).unwrap_or(Value::Null);
    ModelItem::user(format!("{label}{}", canonical_json(&value)))
}

pub(super) fn group(
    scope: &[&StoredMessage],
    index: usize,
    results: &[Vec<usize>],
    origin: Origin<'_>,
    host: &dyn Host,
) -> ModelItem {
    let message = scope[index];
    let content = message.message.content();
    let namespaces = message.result("calls").and_then(Value::as_array);
    let local = replayable(message, origin);
    let (calls, results) = content
        .requests()
        .iter()
        .zip(results)
        .enumerate()
        .map(|(position, (request, receipts))| {
            let shape = namespaces.and_then(|calls| calls.get(position));
            let redacted = redaction(request, shape, host);
            let safe = redacted.as_ref().unwrap_or(request);
            let namespace = shape
                .filter(|_| local)
                .and_then(|shape| shape.get("namespace"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let arguments = if local { request } else { safe }.arguments().to_owned();
            let input = if shape
                .and_then(|shape| shape.get("custom"))
                .and_then(Value::as_bool)
                == Some(true)
            {
                ToolInput::Custom { input: arguments }
            } else {
                ToolInput::Function { arguments }
            };
            let call = ToolCall {
                assignment: request.assignment(),
                call_id: request.id().to_owned(),
                namespace,
                name: request.name().to_owned(),
                input,
            };
            let result = ToolResult {
                call_id: request.id().to_owned(),
                output: output(scope, receipts, safe, host, redacted.is_some()),
            };
            (call, result)
        })
        .unzip();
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
    opaque: bool,
) -> ToolOutput {
    let mut output = ToolOutput::default();
    for receipt in receipts {
        let message = scope[*receipt];
        // The start receipt settles dispatch durably. Only the child's
        // correlated return belongs in the foreground tool result.
        if receipts.len() > 1 && message.result("wait_for_return") == Some(&Value::Bool(true)) {
            continue;
        }
        let rendered = if opaque {
            host.render(&evidence(message, host), Some(request))
        } else {
            host.render(&message.message, Some(request))
        };
        shown(&mut output, message, rendered);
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

#[cfg(test)]
#[path = "../../tests/unit/projection.rs"]
mod tests;
