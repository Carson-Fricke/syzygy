//! The one place the app names its model providers and how to open them. A
//! provider serves any agent: each request carries the agent's instructions
//! and tools.

use runtime::{
    anthropic::{Claude, Settings as ClaudeSettings},
    contracts::model::{Provider, ProviderError},
    openrouter::{ChatCompletions, Settings as OpenRouterSettings},
    responses::{AccountStore, ChatGpt, ResponsesProvider, Settings},
};

/// A provider selection, as an agent profile or a chat binding names it.
pub(crate) struct Profile<'a> {
    pub(crate) provider: &'a str,
    pub(crate) model: &'a str,
}

type Open = fn(&str, &AccountStore) -> Result<Box<dyn Provider>, ProviderError>;

use runtime::engine::configuration::*;

struct Adapter {
    id: &'static str,
    open: Open,
    endpoint: &'static str,
    auth: AuthKind,
    wire: WireKind,
}
fn adapters() -> Vec<Adapter> {
    vec![
        Adapter {
            id: "chatgpt",
            open: chatgpt,
            endpoint: "https://chatgpt.com/backend-api/codex/",
            auth: AuthKind::ChatGptAccount,
            wire: WireKind::OpenAiResponses,
        },
        Adapter {
            id: "claude",
            open: claude,
            endpoint: "https://api.anthropic.com/v1/",
            auth: AuthKind::ApiKey {
                env: "ANTHROPIC_API_KEY".into(),
            },
            wire: WireKind::AnthropicMessages,
        },
        Adapter {
            id: "deepseek",
            open: deepseek,
            endpoint: "https://api.deepseek.com/",
            auth: AuthKind::ApiKey {
                env: "DEEPSEEK_API_KEY".into(),
            },
            wire: WireKind::ChatCompletions(Dialect::DeepSeek),
        },
        Adapter {
            id: "openrouter",
            open: openrouter,
            endpoint: "https://openrouter.ai/api/v1/",
            auth: AuthKind::ApiKey {
                env: "OPENROUTER_API_KEY".into(),
            },
            wire: WireKind::ChatCompletions(Dialect::OpenRouter),
        },
    ]
}
pub(crate) fn names() -> impl Iterator<Item = &'static str> {
    adapters().into_iter().map(|a| a.id)
}
fn adapter(id: &str) -> Result<Adapter, ProviderError> {
    adapters()
        .into_iter()
        .find(|a| a.id == id)
        .ok_or_else(|| ProviderError::invalid(format!("no installed adapter for {id}")))
}
pub(crate) fn open(
    profile: &Profile<'_>,
    accounts: &AccountStore,
) -> Result<Box<dyn Provider>, ProviderError> {
    (adapter(profile.provider)?.open)(profile.model, accounts)
}
pub fn registry(
    account: &Account,
    model: &str,
    recorded: Option<&Resolution>,
) -> Result<Registries, runtime::engine::Error> {
    use runtime::engine::Error;
    let invalid = |e: ProviderError| Error::Invalid(e.to_string());
    let a = adapter(&account.provider).map_err(invalid)?;
    let mut registry = Registries::default();
    let discovered = matches!(a.wire, WireKind::ChatCompletions(Dialect::OpenRouter));
    let (catalog, row) = if let Some(s) = recorded {
        (s.catalog.clone(), s.provider_model.clone())
    } else {
        let mut support = Support {
            reasoning: vec![],
            provider_tools: vec![],
            provider_typed_tools: vec![],
            media: vec![MediaKind::Image],
            freeform_tools: a.wire == WireKind::OpenAiResponses,
            context_management: a.wire == WireKind::AnthropicMessages,
            prompt: if a.wire == WireKind::OpenAiResponses {
                Placement::FirstMessage
            } else {
                Placement::Instructions
            },
        };
        let (window, limit) = match a.wire {
            WireKind::ChatCompletions(Dialect::OpenRouter) => {
                let key = api_key("OPENROUTER_API_KEY").map_err(invalid)?;
                let provider = ChatCompletions::new(&key, model, OpenRouterSettings::default())
                    .map_err(invalid)?;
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
                (0, 0)
            }
            WireKind::OpenAiResponses => {
                support.reasoning = ["minimal", "low", "medium", "high", "xhigh"]
                    .map(String::from)
                    .to_vec();
                (0, 0)
            }
            WireKind::ChatCompletions(Dialect::Plain) => (0, 0),
        };
        (
            syzygy_agent::catalog(model, window, limit, support.reasoning.clone()),
            ProviderModel {
                model: model.into(),
                id: model.into(),
                wire: a.wire,
                support,
            },
        )
    };
    registry.models.insert(model.into(), catalog);
    let endpoint = a.endpoint.parse().expect("registered endpoint");
    let models = if discovered {
        registry.discovered.insert(
            (account.provider.clone(), account.fingerprint.clone()),
            vec![row],
        );
        ModelSource::Discovered {
            list: format!("{}models/user", a.endpoint)
                .parse()
                .expect("registered path"),
        }
    } else {
        ModelSource::Listed(vec![row])
    };
    registry.providers.insert(
        a.id.into(),
        ProviderSpec {
            id: a.id.into(),
            endpoint,
            auth: a.auth,
            models,
        },
    );
    registry.accounts.push(account.clone());
    registry.tool_calling.insert((a.id.into(), model.into()));
    Ok(registry)
}
fn chatgpt(model: &str, accounts: &AccountStore) -> Result<Box<dyn Provider>, ProviderError> {
    let client = ChatGpt::new()?;
    let provider = ResponsesProvider::new(client, accounts.clone(), model, Settings::default())?;
    Ok(Box::new(provider))
}

fn claude(model: &str, _: &AccountStore) -> Result<Box<dyn Provider>, ProviderError> {
    let key = api_key("ANTHROPIC_API_KEY")?;
    Ok(Box::new(Claude::new(
        &key,
        model,
        ClaudeSettings::default(),
    )?))
}

fn deepseek(model: &str, _: &AccountStore) -> Result<Box<dyn Provider>, ProviderError> {
    let settings = OpenRouterSettings {
        base_url: adapter("deepseek")?.endpoint.into(),
        dialect: runtime::openrouter::Dialect::DeepSeek,
        ..Default::default()
    };
    Ok(Box::new(ChatCompletions::new(
        &api_key("DEEPSEEK_API_KEY")?,
        model,
        settings,
    )?))
}
fn openrouter(model: &str, _: &AccountStore) -> Result<Box<dyn Provider>, ProviderError> {
    let key = api_key("OPENROUTER_API_KEY")?;
    Ok(Box::new(ChatCompletions::new(
        &key,
        model,
        OpenRouterSettings::default(),
    )?))
}

/// The API key in the environment variable `name`.
fn api_key(name: &str) -> Result<String, ProviderError> {
    std::env::var(name)
        .ok()
        .filter(|key| !key.trim().is_empty())
        .ok_or_else(|| ProviderError::auth(format!("this agent profile requires {name}")))
}
