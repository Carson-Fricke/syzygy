//! The one place the app names its model providers and how to open them. A
//! provider serves any agent: each request carries the agent's instructions
//! and tools.

use runtime::{
    claude_code::ClaudeCode,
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
    ("claude-code", claude_code),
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

fn claude_code(model: &str, _: &AccountStore) -> Result<Box<dyn Provider>, ProviderError> {
    Ok(Box::new(ClaudeCode::new(model)?))
}

fn openrouter(model: &str, _: &AccountStore) -> Result<Box<dyn Provider>, ProviderError> {
    let key = std::env::var("OPENROUTER_API_KEY")
        .ok()
        .filter(|key| !key.trim().is_empty())
        .ok_or_else(|| ProviderError::auth("this agent profile requires OPENROUTER_API_KEY"))?;
    Ok(Box::new(OpenRouter::new(
        &key,
        model,
        OpenRouterSettings::default(),
    )?))
}
