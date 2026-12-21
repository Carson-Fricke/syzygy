//! The one place the app names its model providers and how to open them. A
//! provider serves any agent: each request carries the agent's instructions
//! and tools.

use runtime::{
    anthropic::{Claude, Settings as ClaudeSettings},
    contracts::model::{ProviderError, Transport},
    openrouter::{ChatCompletions, Settings as OpenRouterSettings},
    responses::{AccountStore, ChatGpt, ResponsesProvider, Settings},
};

/// A provider selection, as an agent profile or a chat binding names it.
pub(crate) struct Profile<'a> {
    pub(crate) provider: &'a str,
    pub(crate) model: &'a str,
}

use runtime::engine::configuration::*;

const IDS: [&str; 4] = ["chatgpt", "claude", "deepseek", "openrouter"];
pub(crate) fn names() -> impl Iterator<Item = &'static str> {
    IDS.into_iter()
}

fn definition(id: &str) -> Result<(ProviderSpec, WireKind), ProviderError> {
    let api = |env: &str| AuthKind::ApiKey { env: env.into() };
    let (endpoint, auth, wire) = match id {
        "chatgpt" => (
            "https://chatgpt.com/backend-api/codex/",
            AuthKind::ChatGptAccount,
            WireKind::OpenAiResponses,
        ),
        "claude" => (
            "https://api.anthropic.com/v1/",
            api("ANTHROPIC_API_KEY"),
            WireKind::AnthropicMessages,
        ),
        "deepseek" => (
            "https://api.deepseek.com/",
            api("DEEPSEEK_API_KEY"),
            WireKind::ChatCompletions(Dialect::DeepSeek),
        ),
        "openrouter" => (
            "https://openrouter.ai/api/v1/",
            api("OPENROUTER_API_KEY"),
            WireKind::ChatCompletions(Dialect::OpenRouter),
        ),
        _ => {
            return Err(ProviderError::invalid(format!(
                "no installed adapter for {id}"
            )));
        }
    };
    let models = if matches!(wire, WireKind::ChatCompletions(Dialect::OpenRouter)) {
        ModelSource::Discovered {
            list: format!("{endpoint}models/user")
                .parse()
                .expect("registered path"),
        }
    } else {
        ModelSource::Listed(vec![])
    };
    Ok((
        ProviderSpec {
            id: id.into(),
            endpoint: endpoint.parse().expect("registered endpoint"),
            auth,
            models,
        },
        wire,
    ))
}

fn chat_transport(
    spec: &ProviderSpec,
    dialect: Dialect,
    model: &str,
) -> Result<ChatCompletions, ProviderError> {
    let AuthKind::ApiKey { env } = &spec.auth else {
        return Err(ProviderError::invalid("missing API key source"));
    };
    let dialect = match dialect {
        Dialect::OpenRouter => runtime::openrouter::Dialect::OpenRouter,
        Dialect::DeepSeek => runtime::openrouter::Dialect::DeepSeek,
        Dialect::Plain => return Err(ProviderError::invalid("missing chat dialect")),
    };
    ChatCompletions::new(
        &api_key(env)?,
        model,
        OpenRouterSettings {
            base_url: spec.endpoint.to_string(),
            dialect,
            ..Default::default()
        },
    )
}

pub(crate) fn open(
    profile: &Profile<'_>,
    accounts: &AccountStore,
) -> Result<Box<dyn Transport>, ProviderError> {
    let (spec, wire) = definition(profile.provider)?;
    let model = profile.model;
    match (wire, &spec.auth) {
        (WireKind::OpenAiResponses, AuthKind::ChatGptAccount) => {
            Ok(Box::new(ResponsesProvider::new(
                ChatGpt::new()?,
                accounts.clone(),
                model,
                Settings::default(),
            )?))
        }
        (WireKind::AnthropicMessages, AuthKind::ApiKey { env }) => Ok(Box::new(Claude::new(
            &api_key(env)?,
            model,
            ClaudeSettings {
                base_url: spec.endpoint.to_string(),
                ..Default::default()
            },
        )?)),
        (WireKind::ChatCompletions(dialect), _) => {
            Ok(Box::new(chat_transport(&spec, dialect, model)?))
        }
        _ => Err(ProviderError::invalid(
            "unsupported wire and account combination",
        )),
    }
}
pub fn registry(
    account: &Account,
    model: &str,
    recorded: Option<&Resolution>,
) -> Result<Registries, runtime::engine::Error> {
    use runtime::engine::Error;
    let invalid = |e: ProviderError| Error::Invalid(e.to_string());
    let (mut spec, wire) = definition(&account.provider).map_err(invalid)?;
    let mut registry = Registries::default();
    let (catalog, row) = if let Some(s) = recorded {
        (s.catalog.clone(), s.provider_model.clone())
    } else {
        let mut support = Support {
            tool_choice: true,
            max_output_tokens: wire != WireKind::OpenAiResponses,
            json_output: wire != WireKind::AnthropicMessages,
            reasoning: vec![],
            provider_tools: vec![],
            provider_typed_tools: vec![],
            media: vec![MediaKind::Image],
            freeform_tools: wire == WireKind::OpenAiResponses,
            context_management: wire == WireKind::AnthropicMessages,
            prompt: if wire == WireKind::OpenAiResponses {
                Placement::FirstMessage
            } else {
                Placement::Instructions
            },
        };
        let (window, limit) = match wire {
            WireKind::ChatCompletions(Dialect::OpenRouter) => {
                let provider =
                    chat_transport(&spec, Dialect::OpenRouter, model).map_err(invalid)?;
                if provider.connection() != account.fingerprint {
                    return Err(Error::Invalid("account changed during discovery".into()));
                }
                let info = provider
                    .discover()
                    .map_err(invalid)?
                    .into_iter()
                    .find(|m| m.id == model)
                    .ok_or_else(|| Error::Invalid("model unavailable to this account".into()))?;
                if !info.parameters.iter().any(|p| p == "tools") {
                    return Err(Error::Invalid(
                        "provider does not support tool calls".into(),
                    ));
                }
                if info.parameters.iter().any(|p| p == "reasoning") {
                    support.reasoning = ["minimal", "low", "medium", "high", "xhigh", "max"]
                        .map(String::from)
                        .to_vec();
                }
                support.media = info
                    .input
                    .iter()
                    .filter_map(|v| match v.as_str() {
                        "image" => Some(MediaKind::Image),
                        "file" => Some(MediaKind::Document),
                        _ => None,
                    })
                    .collect();
                (info.context_window, info.output_limit.unwrap_or_default())
            }
            WireKind::ChatCompletions(Dialect::DeepSeek) => {
                if !matches!(model, "deepseek-flash" | "deepseek-v4-pro") {
                    return Err(Error::Invalid("unknown direct DeepSeek model".into()));
                }
                support.reasoning = vec!["high".into(), "max".into()];
                if model == "deepseek-v4-pro" {
                    support.media.clear()
                }
                (1_000_000, 384_000)
            }
            WireKind::AnthropicMessages => {
                support.provider_typed_tools = vec!["bash_20250124".into()];
                support.provider_tools = vec![
                    ProviderToolKind::WebSearch,
                    ProviderToolKind::WebFetch,
                    ProviderToolKind::CodeExecution,
                ];
                support.media.push(MediaKind::Document);
                support.reasoning = ["low", "medium", "high", "xhigh", "max"]
                    .map(String::from)
                    .to_vec();
                // Every Claude model with adaptive thinking has these limits.
                (1_000_000, 128_000)
            }
            WireKind::OpenAiResponses => {
                support.reasoning = ["minimal", "low", "medium", "high", "xhigh"]
                    .map(String::from)
                    .to_vec();
                // The smallest window Codex rust-v0.179.0 lists for ChatGPT.
                (272_000, 0)
            }
            WireKind::ChatCompletions(Dialect::Plain) => (0, 0),
        };
        (
            syzygy_agent::catalog(model, window, limit, support.reasoning.clone()),
            ProviderModel {
                model: model.into(),
                id: model.into(),
                wire,
                support,
            },
        )
    };
    registry.models.insert(model.into(), catalog);
    match &mut spec.models {
        ModelSource::Listed(rows) => rows.push(row),
        ModelSource::Discovered { .. } => {
            registry
                .discovered
                .insert((spec.id.clone(), account.fingerprint.clone()), vec![row]);
        }
    }
    registry.accounts.push(account.clone());
    registry
        .tool_calling
        .insert((spec.id.clone(), model.into()));
    registry.providers.insert(spec.id.clone(), spec);
    Ok(registry)
}

/// The API key in the environment variable `name`.
fn api_key(name: &str) -> Result<String, ProviderError> {
    std::env::var(name)
        .ok()
        .filter(|key| !key.trim().is_empty())
        .ok_or_else(|| ProviderError::auth(format!("this agent profile requires {name}")))
}
