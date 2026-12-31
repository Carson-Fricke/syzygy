//! GitHub Copilot model discovery and capability mapping.

use std::{
    collections::{HashMap, HashSet},
    sync::{LazyLock, Mutex, PoisonError},
};

use reqwest::{Client, header};
use serde_json::Value;
use syzygy_provider_http::{deliver, endpoint};
use syzygy_runtime_contracts::model::{
    Dialect, MediaKind, Placement, ProviderError, ServedModel, Support, WireKind,
};

use crate::account::API_VERSION;
use crate::http::{self, LABEL};

/// One GitHub Copilot model as its account lists it, with the wire its
/// `supported_endpoints` selects.
#[derive(Clone, Debug)]
pub struct CopilotModel {
    pub served: ServedModel,
    pub wire: WireKind,
}

pub(crate) fn fetch(
    client: &Client,
    api: &str,
    token: &str,
) -> Result<Vec<CopilotModel>, ProviderError> {
    let url = endpoint(api, "models", LABEL)?;
    let response = deliver(
        || {
            client
                .get(url.clone())
                .bearer_auth(token)
                .header(header::ACCEPT, "application/json")
                .header("x-github-api-version", API_VERSION)
        },
        None,
        LABEL,
    )?;
    let status = response.status();
    let headers = response.headers().clone();
    if !status.is_success() {
        return Err(http::refuse(
            status.as_u16(),
            &headers,
            response,
            "GitHub Copilot model discovery failed",
        ));
    }
    let value = http::read_json(response)?;
    let rows = value["data"]
        .as_array()
        .ok_or_else(|| ProviderError::invalid("GitHub Copilot returned an invalid model list"))?;
    let mut seen = HashSet::new();
    let mut models = Vec::new();
    for row in rows {
        if let Some(model) = listed(row)
            && seen.insert(model.served.id.clone())
        {
            models.push(model);
        }
    }
    remember(&models);
    Ok(models)
}

/// Parse one model row. Rows that cannot call tools, are disabled, have no
/// picker entry, or support no known wire are left out.
pub(crate) fn listed(row: &Value) -> Option<CopilotModel> {
    let id = row["id"]
        .as_str()
        .filter(|id| !id.is_empty() && id.trim() == *id)?;
    if row["model_picker_enabled"].as_bool() != Some(true) {
        return None;
    }
    if row["policy"]["state"].as_str() == Some("disabled") {
        return None;
    }
    let capabilities = &row["capabilities"];
    let limits = &capabilities["limits"];
    let supports = &capabilities["supports"];
    let max_output = limits["max_output_tokens"]
        .as_u64()
        .and_then(|tokens| u32::try_from(tokens).ok())
        .filter(|tokens| *tokens > 0)?;
    let max_prompt = limits["max_prompt_tokens"]
        .as_u64()
        .and_then(|tokens| u32::try_from(tokens).ok())
        .filter(|tokens| *tokens > 0)?;
    if supports["tool_calls"].as_bool() != Some(true) {
        return None;
    }
    let endpoints: Vec<&str> = row["supported_endpoints"]
        .as_array()
        .map(|list| list.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let has = |path: &str| endpoints.contains(&path);
    let wire = if has("/v1/messages") {
        WireKind::AnthropicMessages
    } else if has("/responses") {
        WireKind::OpenAiResponses
    } else if has("/chat/completions") {
        WireKind::ChatCompletions(Dialect::Plain)
    } else {
        return None;
    };
    let reasoning: Vec<String> = supports["reasoning_effort"]
        .as_array()
        .map(|efforts| {
            efforts
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|effort| !effort.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let vision = supports["vision"].as_bool().unwrap_or(false);
    let media_types: Vec<&str> = limits["vision"]["supported_media_types"]
        .as_array()
        .map(|types| types.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let image = vision || media_types.iter().any(|kind| kind.starts_with("image/"));
    let document = vision && media_types.contains(&"application/pdf");
    let mut media = Vec::new();
    if image {
        media.push(MediaKind::Image);
    }
    if document {
        media.push(MediaKind::Document);
    }
    let context_window = limits["max_context_window_tokens"]
        .as_u64()
        .and_then(|tokens| u32::try_from(tokens).ok())
        .unwrap_or(max_prompt);
    let name = row["name"]
        .as_str()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(id);
    let default_reasoning = reasoning
        .iter()
        .find(|effort| effort.eq_ignore_ascii_case("medium"))
        .cloned();
    let mut support = Support::basic();
    support.tool_choice = true;
    support.max_output_tokens = true;
    support.json_output = supports["structured_outputs"].as_bool().unwrap_or(false);
    support.reasoning = reasoning;
    support.media = media;
    support.prompt = Placement::Instructions;
    Some(CopilotModel {
        served: ServedModel {
            id: id.into(),
            name: name.into(),
            context_window,
            max_context_window: None,
            output_limit: max_output,
            default_reasoning,
            default_fast: false,
            support,
        },
        wire,
    })
}

static CACHE: LazyLock<Mutex<HashMap<String, CopilotModel>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn remember(models: &[CopilotModel]) {
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    for model in models {
        cache.insert(model.served.id.clone(), model.clone());
    }
}

/// A model row from the most recent list this process read.
pub fn cached(name: &str) -> Option<CopilotModel> {
    CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(name)
        .cloned()
}
