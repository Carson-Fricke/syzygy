//! The one place the app names its model providers and how to open them. Any
//! agent can be served; the caller says which.

use runtime::{
    claude_code::ClaudeCode,
    contracts::model::{Provider, ProviderError, ToolNamespace},
    openrouter::OpenRouter,
    responses::{AccountStore, ChatGpt, RequestOptions, ResponsesProvider},
};

/// A provider selection, as an agent profile or a chat binding names it.
pub(crate) struct Profile<'a> {
    pub(crate) provider: &'a str,
    pub(crate) model: &'a str,
    pub(crate) reasoning_effort: Option<&'a str>,
}

/// The agent a provider serves: its instructions and the tools it may call.
pub(crate) struct Agent<'a> {
    pub(crate) instructions: &'a str,
    pub(crate) tools: &'a [ToolNamespace],
}

type Open = fn(&Profile<'_>, &Agent<'_>, &AccountStore) -> Result<Box<dyn Provider>, ProviderError>;

const PROVIDERS: [(&str, Open); 3] = [
    ("chatgpt", chatgpt),
    ("claude-code", claude_code),
    ("openrouter", openrouter),
];

/// The provider names that `--provider` and agent profiles accept.
pub(crate) fn names() -> impl Iterator<Item = &'static str> {
    PROVIDERS.iter().map(|(name, _)| *name)
}

/// Open the selected provider for `agent`, signed in as its current account or key.
pub(crate) fn open(
    profile: &Profile<'_>,
    agent: &Agent<'_>,
    accounts: &AccountStore,
) -> Result<Box<dyn Provider>, ProviderError> {
    let (_, open) = PROVIDERS
        .iter()
        .find(|(name, _)| *name == profile.provider)
        .ok_or_else(|| {
            ProviderError::invalid(format!("no installed adapter for {}", profile.provider))
        })?;
    open(profile, agent, accounts)
}

fn chatgpt(
    profile: &Profile<'_>,
    agent: &Agent<'_>,
    accounts: &AccountStore,
) -> Result<Box<dyn Provider>, ProviderError> {
    let options = RequestOptions {
        tools: agent.tools.to_vec(),
        reasoning_effort: profile.reasoning_effort.map(str::to_owned),
        ..RequestOptions::default()
    };
    let provider =
        ResponsesProvider::new(ChatGpt::new()?, accounts.clone(), profile.model, options)?;
    Ok(Box::new(provider.with_instructions(agent.instructions)))
}

fn claude_code(
    profile: &Profile<'_>,
    agent: &Agent<'_>,
    _: &AccountStore,
) -> Result<Box<dyn Provider>, ProviderError> {
    let provider = ClaudeCode::new(
        profile.model,
        agent.tools,
        agent.instructions,
        profile.reasoning_effort,
    )?;
    Ok(Box::new(provider))
}

fn openrouter(
    profile: &Profile<'_>,
    agent: &Agent<'_>,
    _: &AccountStore,
) -> Result<Box<dyn Provider>, ProviderError> {
    let key = std::env::var("OPENROUTER_API_KEY")
        .ok()
        .filter(|key| !key.trim().is_empty())
        .ok_or_else(|| ProviderError::auth("this agent profile requires OPENROUTER_API_KEY"))?;
    let provider = OpenRouter::new(
        &key,
        profile.model,
        agent.tools,
        agent.instructions,
        profile.reasoning_effort,
    )?;
    Ok(Box::new(provider))
}
