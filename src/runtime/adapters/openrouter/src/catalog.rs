//! The models chat completions providers serve: DeepSeek's own, and what
//! OpenRouter lists for an account.

use serde_json::Value;
use syzygy_runtime_contracts::model::{MediaKind, ServedModel, Support};

use crate::SUPPORT;

/// The models DeepSeek serves directly.
pub fn deepseek() -> Vec<ServedModel> {
    let model = |id: &str, name: &str, media: Vec<MediaKind>| ServedModel {
        id: id.into(),
        name: name.into(),
        context_window: 1_000_000,
        max_context_window: None,
        output_limit: 384_000,
        default_reasoning: None,
        default_fast: false,
        support: Support {
            reasoning: ["high", "max"].map(String::from).to_vec(),
            media,
            ..SUPPORT
        },
    };
    vec![
        model("deepseek-flash", "DeepSeek Flash", vec![MediaKind::Image]),
        model("deepseek-v4-pro", "DeepSeek V4 Pro", vec![]),
    ]
}

/// One row of OpenRouter's list: `None` when the model cannot call tools, and
/// an error when the row is unreadable.
pub(crate) fn listed(row: &Value) -> Result<Option<ServedModel>, &'static str> {
    let id = row["id"]
        .as_str()
        .filter(|id| !id.is_empty() && id.trim() == *id)
        .ok_or("a listed model has no id")?;
    let has = |list: &Value, name: &str| {
        list.as_array()
            .is_some_and(|names| names.iter().any(|listed| listed == name))
    };
    let limit = |value: &Value| {
        value
            .as_u64()
            .and_then(|tokens| u32::try_from(tokens).ok())
            .unwrap_or_default()
    };
    let parameters = &row["supported_parameters"];
    if !has(parameters, "tools") {
        return Ok(None);
    }
    let reasoning: &[&str] = if has(parameters, "reasoning") {
        &["minimal", "low", "medium", "high", "xhigh", "max"]
    } else {
        &[]
    };
    let input = &row["architecture"]["input_modalities"];
    let media = [("image", MediaKind::Image), ("file", MediaKind::Document)];
    Ok(Some(ServedModel {
        id: id.into(),
        name: row["name"].as_str().unwrap_or(id).into(),
        context_window: limit(&row["context_length"]),
        max_context_window: None,
        output_limit: limit(&row["top_provider"]["max_completion_tokens"]),
        default_reasoning: None,
        default_fast: false,
        support: Support {
            reasoning: reasoning.iter().map(|level| (*level).into()).collect(),
            media: media
                .into_iter()
                .filter_map(|(name, kind)| has(input, name).then_some(kind))
                .collect(),
            ..SUPPORT
        },
    }))
}
