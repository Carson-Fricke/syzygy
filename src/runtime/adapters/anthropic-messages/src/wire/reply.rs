//! Decode settled and partial replies and verify the evidence before replay.
use super::*;

/// Only a message that ended normally can offer calls. A limit or a refusal
/// may leave text and calls that look complete.
fn judge(message: &Value) -> Result<(), ProviderError> {
    let reason = message["stop_reason"].as_str();
    match (reason, reason.and_then(finish_outcome)) {
        (_, Some(ProviderOutcome::Completed)) => Ok(()),
        (Some(reason), Some(ProviderOutcome::Truncated)) => Err(ProviderError::truncated(format!(
            "Claude stopped at a limit ({reason})"
        ))),
        (_, Some(ProviderOutcome::Filtered)) => {
            let category = message["stop_details"]["category"].as_str();
            Err(ProviderError::filtered(match category {
                Some(category) => format!("Claude declined the request ({category})"),
                None => "Claude declined the request".to_owned(),
            }))
        }
        (Some(reason), _) => Err(ProviderError::rejected(format!(
            "Claude stopped with {reason}"
        ))),
        (None, _) => Err(ProviderError::transient(
            "Claude's message ended without a stop reason",
        )),
    }
}

/// Read a native assistant message: its identity, text and calls. `tool`
/// names the tool behind a wire name; a call to any other name keeps the
/// model's name and no namespace, so the host can tell the model.
fn decode(
    message: &Value,
    tool: impl Fn(&str) -> Option<(String, String)>,
) -> Result<(String, String, Vec<ToolCall>), ProviderError> {
    if message["role"] != "assistant" {
        return Err(invalid("expected a native Claude assistant message"));
    }
    let id = field(message, "id")?.to_owned();
    let mut text = String::new();
    let mut calls = Vec::new();
    for block in message["content"]
        .as_array()
        .ok_or_else(|| invalid("unreadable Claude content"))?
    {
        match block["type"].as_str() {
            Some("text") => text.push_str(
                block["text"]
                    .as_str()
                    .ok_or_else(|| invalid("unreadable Claude text"))?,
            ),
            Some(
                "thinking"
                | "redacted_thinking"
                | "server_tool_use"
                | "web_search_tool_result"
                | "web_fetch_tool_result"
                | "code_execution_tool_result"
                | "bash_code_execution_tool_result"
                | "text_editor_code_execution_tool_result",
            ) => {}
            Some("tool_use") => {
                let wire = field(block, "name")?;
                let (namespace, name) = match tool(wire) {
                    Some((namespace, name)) => (Some(namespace).filter(|n| !n.is_empty()), name),
                    None => (None, wire.to_owned()),
                };
                if !block["input"].is_object() {
                    return Err(invalid("Claude tool input is not an object"));
                }
                calls.push(ToolCall {
                    assignment: None,
                    call_id: field(block, "id")?.to_owned(),
                    namespace,
                    name,
                    input: ToolInput::Function {
                        arguments: block["input"].to_string(),
                    },
                });
            }
            _ => return Err(invalid("unsupported Claude content block")),
        }
    }
    if (message["stop_reason"] == "tool_use") != !calls.is_empty() {
        return Err(invalid("Claude's stop reason differs from its tool calls"));
    }
    Ok((id, text, calls))
}

fn field<'a>(value: &'a Value, name: &str) -> Result<&'a str, ProviderError> {
    value[name]
        .as_str()
        .filter(|text| !text.is_empty())
        .ok_or_else(|| ProviderError::invalid(format!("missing Claude {name}")))
}

/// Whether two calls are the same call: one identity, tool and input.
fn same_call(stored: &ToolCall, native: &ToolCall) -> bool {
    let input = |call: &ToolCall| match &call.input {
        ToolInput::Function { arguments } => serde_json::from_str::<Value>(arguments).ok(),
        ToolInput::Custom { .. } => None,
    };
    stored.call_id == native.call_id
        && stored.namespace == native.namespace
        && stored.name == native.name
        && input(stored).is_some_and(|stored| Some(stored) == input(native))
}

impl Catalog {
    fn scope(&self) -> ReplayScope<'_> {
        ReplayScope {
            provider: PROVIDER,
            model: &self.model,
            connection: &self.connection,
        }
    }

    fn seal(&self, message: Value) -> Value {
        self.scope()
            .seal(Map::from_iter([("message".to_owned(), message)]))
    }

    /// The native content of a settled reply, which must still read as that
    /// reply. The settled calls name their tools, so replay does not depend
    /// on which tools the current request offers.
    pub(super) fn native(&self, reply: &ModelReply) -> Result<Vec<Value>, ProviderError> {
        let message = self
            .scope()
            .open(&reply.replay)?
            .get("message")
            .ok_or_else(|| invalid("Claude replay has no native message"))?;
        let settled: HashMap<String, (String, String)> = reply
            .calls
            .iter()
            .filter_map(|call| {
                let namespace = call.namespace.as_ref()?;
                let wire = self.wire_name(namespace, &call.name);
                Some((wire, (namespace.clone(), call.name.clone())))
            })
            .collect();
        let (id, text, calls) = decode(message, |wire| settled.get(wire).cloned())?;
        let same = id == reply.id
            && text == reply.text
            && calls.len() == reply.calls.len()
            && reply.calls.iter().zip(&calls).all(|(a, b)| same_call(a, b));
        if !same {
            return Err(invalid("Claude replay differs from the settled reply"));
        }
        Ok(message["content"].as_array().cloned().unwrap_or_default())
    }

    /// Read a finished message. A call to a tool this request did not offer
    /// keeps the model's name and no namespace.
    pub(crate) fn reply(&self, message: Value) -> Result<ModelReply, ProviderError> {
        let usage = token_usage(&message["usage"]);
        let read =
            judge(&message).and_then(|()| decode(&message, |wire| self.names.get(wire).cloned()));
        let replay = self.seal(message);
        match read {
            Ok((id, text, calls)) => Ok(ModelReply {
                id,
                text,
                calls,
                usage: usage.map(Box::new),
                replay,
            }),
            Err(error) => Err(error.with_usage(usage).with_evidence(replay)),
        }
    }

    /// Keep what arrived before a stream failed: the message so far, its
    /// usage, and a limit or refusal that stopped it first.
    pub(crate) fn failure(&self, error: ProviderError, partial: Value) -> ProviderError {
        if partial.is_null() {
            return error;
        }
        let error = match judge(&partial) {
            Err(stopped) if matches!(stopped.kind, ErrorKind::Truncated | ErrorKind::Filtered) => {
                stopped
            }
            _ => error,
        };
        error
            .with_usage(token_usage(&partial["usage"]))
            .with_evidence(self.seal(partial))
    }
}
