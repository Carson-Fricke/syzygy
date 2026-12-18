//! The one place the app names its model providers and how to open them. A
//! provider serves any agent: each request carries the agent's instructions
//! and tools.

use runtime::{
    anthropic::{Claude, Settings as ClaudeSettings},
    contracts::model::{Provider, ProviderError},
    openrouter::{OpenRouter, Settings as OpenRouterSettings},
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
pub fn registry(account: &Account, model: &str) -> Result<Registries, runtime::engine::Error> {
    let a =
        adapter(&account.provider).map_err(|e| runtime::engine::Error::Invalid(e.to_string()))?;
    let mut r = Registries::default();
    let reasoning = ["minimal", "low", "medium", "high", "xhigh", "max"]
        .map(String::from)
        .to_vec();
    let support = Support {
        reasoning: reasoning.clone(),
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
    let row = ProviderModel {
        model: model.into(),
        id: model.into(),
        wire: a.wire,
        support,
    };
    r.models
        .insert(model.into(), syzygy_agent::catalog(model, 0, 0, reasoning));
    r.providers.insert(
        a.id.into(),
        ProviderSpec {
            id: a.id.into(),
            endpoint: a.endpoint.parse().expect("registered endpoint"),
            auth: a.auth,
            models: ModelSource::Listed(vec![row]),
        },
    );
    r.accounts.push(account.clone());
    r.tool_calling.insert((a.id.into(), model.into()));
    Ok(r)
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

fn openrouter(model: &str, _: &AccountStore) -> Result<Box<dyn Provider>, ProviderError> {
    let key = api_key("OPENROUTER_API_KEY")?;
    Ok(Box::new(OpenRouter::new(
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
