//! Model-facing conventions used by transcript views and exports.
use runtime::{
    contracts::model::Assignment,
    engine::{StoredMessage, read::CallRequest, sources},
};
use std::borrow::Cow;

pub const ENCRYPTED: &str = "Original assignment encrypted by provider";
pub const ENCRYPTED_MESSAGE: &str = "Message encrypted by provider";

/// The conversation that sent `input` and what it wrote, when the engine
/// recorded another agent as its sender. Text that only looks like an agent's
/// message stays operator input.
pub fn agent_message(input: &StoredMessage) -> Option<(&str, Cow<'_, str>)> {
    if ![sources::AGENT, sources::PARENT].contains(&input.source.as_str()) {
        return None;
    }
    let sender = input.actor.as_deref()?;
    if input.encrypted_assignment().is_some() {
        return Some((sender, ENCRYPTED_MESSAGE.into()));
    }
    let text = input.message.content().text();
    let body = crate::claude_code::delegation::message_body(sender, text);
    Some((sender, body.map_or(Cow::Borrowed(text), Cow::Owned)))
}

pub fn prompt(input: &StoredMessage) -> Cow<'_, str> {
    prompt_with_settings(input, None)
}

pub fn prompt_with_settings<'a>(
    input: &'a StoredMessage,
    settings: Option<&runtime::engine::configuration::Resolution>,
) -> Cow<'a, str> {
    if let Some((author, recipient)) = input.encrypted_assignment() {
        let mut header = format!("{recipient} · Delegated by {author}");
        if let Some(settings) = settings {
            header.push_str(" · ");
            header.push_str(&settings.resolved.model);
            if let Some(effort) = settings.effort() {
                header.push_str(" · ");
                header.push_str(effort);
            }
        }
        Cow::Owned(format!("{header}\n{ENCRYPTED}"))
    } else {
        Cow::Borrowed(input.message.content().text())
    }
}

pub fn legacy_assignment(namespace: Option<&str>, name: &str) -> bool {
    crate::codex::collaboration::ASSIGNMENTS
        .iter()
        .any(|tool| tool.matches(namespace, name))
}

pub fn arguments(call: &CallRequest) -> Cow<'_, str> {
    // Unannotated direct calls from older logs have no plaintext guarantee.
    if call.assignment == Some(Assignment::Encrypted)
        || (call.assignment.is_none() && legacy_assignment(call.namespace.as_deref(), &call.name))
    {
        let Ok(mut args) = serde_json::from_str::<serde_json::Value>(&call.arguments) else {
            return Cow::Borrowed(ENCRYPTED);
        };
        let Some(message) = args.get_mut("message") else {
            return Cow::Borrowed(ENCRYPTED);
        };
        *message = ENCRYPTED.into();
        return Cow::Owned(args.to_string());
    }
    Cow::Borrowed(&call.arguments)
}

pub fn tool_caption(name: String, arguments: &str, preview: impl FnOnce(&str) -> String) -> String {
    let Ok(serde_json::Value::Object(fields)) = serde_json::from_str(arguments) else {
        return name;
    };
    let description = [
        "description",
        "title",
        "summary",
        "purpose",
        "file_path",
        "path",
    ]
    .into_iter()
    .filter_map(|key| fields.get(key)?.as_str())
    .find(|text| !text.trim().is_empty());
    match description {
        Some(text) => format!("{name} · {}", preview(text)),
        None => name,
    }
}

pub fn spawn_summary<'a>(
    pending: &'a runtime::engine::read::Awaiting,
    task: Option<&'a str>,
) -> &'a str {
    pending
        .agent_description()
        .filter(|text| Some(*text) != pending.agent_name())
        .or_else(|| {
            // Legacy Codex launch receipts could contain the original encrypted argument.
            if pending.detail["report_format"] == "codex"
                && pending.detail["assignment"] != "plaintext"
            {
                Some(ENCRYPTED)
            } else {
                task
            }
        })
        .unwrap_or_default()
}
