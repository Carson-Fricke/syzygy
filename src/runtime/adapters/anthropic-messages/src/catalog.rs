//! The Claude models the Messages API serves: what the documentation says of
//! each, and what the account's own model list adds.

use serde_json::Value;
use syzygy_runtime_contracts::model::{
    Increment, MediaKind, Placement, ProviderToolKind, ServedModel, Support,
};

use crate::SUPPORT;

const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// Models whose effort a conversation can change without a new cache.
const EFFORT_PER_MESSAGE: [&str; 10] = [
    "claude-fable-5-2",
    "claude-mythos-5-2",
    "claude-fable-5-1",
    "claude-mythos-5-1",
    "claude-opus-5-6",
    "claude-opus-5-5",
    "claude-opus-5",
    "claude-sonnet-5-6",
    "claude-sonnet-5-5",
    "claude-haiku-5-5",
];
/// Models with a fast mode on the Claude API itself. Claude Opus 5.6 has one
/// only on Google Cloud, and Claude Opus 5 only by arrangement.
const FAST: [&str; 3] = ["claude-fable-5-2", "claude-mythos-5-2", "claude-opus-5-5"];
/// Models that default to `medium`. Claude Sonnet 4.6 defaults to `high` on
/// the API, but Claude Code runs it at `medium`.
const MEDIUM: [&str; 5] = [
    "claude-opus-5-6",
    "claude-opus-5-5",
    "claude-sonnet-5-6",
    "claude-haiku-5-5",
    "claude-sonnet-4-6",
];
/// Every model this file describes.
const KNOWN: [&str; 16] = [
    "claude-fable-5-2",
    "claude-mythos-5-2",
    "claude-fable-5-1",
    "claude-mythos-5-1",
    "claude-fable-5",
    "claude-opus-5-6",
    "claude-opus-5-5",
    "claude-opus-5",
    "claude-opus-4-8",
    "claude-opus-4-7",
    "claude-opus-4-6",
    "claude-sonnet-5-6",
    "claude-sonnet-5-5",
    "claude-sonnet-5",
    "claude-sonnet-4-6",
    "claude-haiku-5-5",
];
/// Models without the `xhigh` level.
const NO_XHIGH: [&str; 2] = ["claude-opus-4-6", "claude-sonnet-4-6"];

/// Whether the documentation describes `id`: later models have more to ask
/// the account about.
pub fn knows(id: &str) -> bool {
    KNOWN.contains(&id)
}

/// What the documentation says about `id`. A model it does not name gets the
/// limits every Claude model with adaptive thinking has.
pub fn model(id: &str) -> ServedModel {
    let mut incremental = vec![Increment::Instructions];
    if EFFORT_PER_MESSAGE.contains(&id) {
        incremental.insert(0, Increment::Reasoning);
    }
    let default = if MEDIUM.contains(&id) {
        "medium"
    } else {
        "high"
    };
    ServedModel {
        id: id.into(),
        name: name(id),
        context_window: 1_000_000,
        max_context_window: None,
        output_limit: 128_000,
        default_reasoning: Some(default.into()),
        default_fast: false,
        support: Support {
            reasoning: EFFORTS
                .into_iter()
                .filter(|effort| *effort != "xhigh" || !NO_XHIGH.contains(&id))
                .map(String::from)
                .collect(),
            provider_tools: vec![
                ProviderToolKind::WebSearch,
                ProviderToolKind::WebFetch,
                ProviderToolKind::CodeExecution,
            ],
            provider_typed_tools: vec!["bash_20250124".into()],
            media: vec![MediaKind::Image, MediaKind::Document],
            prompt: Placement::Instructions,
            context_management: true,
            fast: FAST.contains(&id),
            incremental,
            ..SUPPORT
        },
    }
}

/// A model from the account's list, or `None` if the adapter cannot run it:
/// every request asks for adaptive thinking.
pub(crate) fn listed(row: &Value) -> Option<ServedModel> {
    let supported = |capability: &Value| capability["supported"] == true;
    let limit = |value: &Value| {
        value
            .as_u64()
            .and_then(|tokens| u32::try_from(tokens).ok())
            .filter(|tokens| *tokens > 0)
    };
    let can = &row["capabilities"];
    if !supported(&can["thinking"]["types"]["adaptive"]) {
        return None;
    }
    let mut model = model(row["id"].as_str().filter(|id| !id.is_empty())?);
    if let Some(name) = row["display_name"].as_str() {
        model.name = name.into();
    }
    model.context_window = limit(&row["max_input_tokens"]).unwrap_or(model.context_window);
    model.output_limit = limit(&row["max_tokens"]).unwrap_or(model.output_limit);
    let support = &mut model.support;
    support.reasoning = EFFORTS
        .into_iter()
        .filter(|effort| supported(&can["effort"][effort]))
        .map(String::from)
        .collect();
    support.media.retain(|kind| match kind {
        MediaKind::Image => supported(&can["image_input"]),
        MediaKind::Document => supported(&can["pdf_input"]),
    });
    let default = &mut model.default_reasoning;
    default.take_if(|level| !support.reasoning.contains(level));
    Some(model)
}

/// "claude-opus-5-6" as "Claude Opus 5.6", without a release date.
fn name(id: &str) -> String {
    let (mut words, mut version) = (Vec::new(), Vec::new());
    for part in id.split('-') {
        if !part.bytes().all(|byte| byte.is_ascii_digit()) {
            let mut letters = part.chars();
            let first = letters.next().map(|letter| letter.to_ascii_uppercase());
            words.push(first.into_iter().chain(letters).collect::<String>());
        } else if part.len() < 8 {
            version.push(part);
        }
    }
    if !version.is_empty() {
        words.push(version.join("."));
    }
    words.join(" ")
}

#[cfg(test)]
#[path = "../tests/unit/catalog.rs"]
mod tests;
