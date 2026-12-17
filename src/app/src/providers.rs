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

const PROVIDERS: [(&str, Open); 3] = [
    ("chatgpt", chatgpt),
    ("claude", claude),
    ("openrouter", openrouter),
];

/// The provider names that `--provider` and agent profiles accept.
pub(crate) fn names() -> impl Iterator<Item = &'static str> {
    PROVIDERS.iter().map(|(name, _)| *name)
}

/// Open the selected provider, signed in as its current account or key.
pub(crate) fn open(
    profile: &Profile<'_>,
    accounts: &AccountStore,
) -> Result<Box<dyn Provider>, ProviderError> {
    let (_, open) = PROVIDERS
        .iter()
        .find(|(name, _)| *name == profile.provider)
        .ok_or_else(|| {
            ProviderError::invalid(format!("no installed adapter for {}", profile.provider))
        })?;
    open(profile.model, accounts)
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
