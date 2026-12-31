//! The one place the app names its model providers and how to open them. A
//! provider serves any agent: each request carries the agent's instructions
//! and tools. What each model can do comes from the provider's adapter.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use runtime::{
    anthropic::{self, Claude},
    contracts::model::{ProviderError, ServedModel, Transport},
    copilot,
    engine::configuration::*,
    openrouter::{self, ChatCompletions},
    responses::{self, AccountStore, Backend, ChatGpt, ResponsesProvider},
};

const PROVIDERS: [(&str, &str); 7] = [
    ("chatgpt", "ChatGPT"),
    ("codex", "Codex"),
    ("claude", "Claude"),
    // IMPORTANT PRODUCTION CODE - do not modify without explicitly asking the user
    ("claude-subscription", "Claude Subscription"),
    ("github-copilot", "GitHub Copilot"),
    ("deepseek", "DeepSeek"),
    ("openrouter", "OpenRouter"),
];
pub(crate) fn names() -> impl Iterator<Item = &'static str> {
    PROVIDERS.into_iter().map(|(id, _)| id)
}
/// The provider's name as people write it.
pub(crate) fn label(id: &str) -> &str {
    let known = PROVIDERS.into_iter().find(|(known, _)| *known == id);
    known.map_or(id, |(_, label)| label)
}

fn anthropic_settings() -> anthropic::Settings {
    let mut settings = anthropic::Settings::default();
    if let Ok(url) = std::env::var("ANTHROPIC_BASE_URL") {
        let url = url.trim().trim_end_matches('/');
        if !url.is_empty() {
            settings.base_url = if url.ends_with("/v1") {
                url.into()
            } else {
                format!("{url}/v1")
            };
        }
    }
    settings
}

fn responses_backend(auth: &AuthKind) -> Result<Backend, ProviderError> {
    match auth {
        AuthKind::SignIn(id) if id == "chatgpt" => Ok(Backend::ChatGpt),
        AuthKind::SignIn(id) if id == "codex" => Ok(Backend::Codex),
        _ => Err(ProviderError::invalid(
            "missing Responses credential source",
        )),
    }
}

pub(crate) fn wire_contract(id: &str) -> Result<WireContract, ProviderError> {
    if id == "github-copilot" {
        return Err(ProviderError::invalid(
            "GitHub Copilot selects its wire contract per model",
        ));
    }
    let (spec, wire) = definition(id)?;
    match wire {
        WireKind::OpenAiResponses => Ok(responses_backend(&spec.auth)?.protocol().contract()),
        WireKind::AnthropicMessages => Ok(anthropic::contract(matches!(
            spec.auth,
            AuthKind::SignIn(_)
        ))),
        WireKind::ChatCompletions(dialect) => Ok(openrouter::contract(dialect)),
        WireKind::Other(id) => Err(ProviderError::invalid(format!("no contract for {id}"))),
    }
}

fn copilot_store(accounts: &AccountStore) -> Result<copilot::Store, ProviderError> {
    copilot::Store::at(accounts.directory())
}

fn definition(id: &str) -> Result<(ProviderSpec, WireKind), ProviderError> {
    let api = |env: &str| AuthKind::ApiKey { env: env.into() };
    let base = || anthropic_settings().base_url;
    let responses = |auth| -> Result<_, ProviderError> {
        let endpoint = responses_backend(&auth)?.api().to_owned();
        Ok((endpoint, auth, WireKind::OpenAiResponses))
    };
    let (endpoint, auth, wire) = match id {
        "chatgpt" => responses(AuthKind::SignIn("chatgpt".into()))?,
        "codex" => responses(AuthKind::SignIn("codex".into()))?,
        "claude" => (
            base(),
            api("ANTHROPIC_API_KEY"),
            WireKind::AnthropicMessages,
        ),
        // IMPORTANT PRODUCTION CODE - do not modify without explicitly asking the user
        "claude-subscription" => (
            base(),
            AuthKind::SignIn("claude-subscription".into()),
            WireKind::AnthropicMessages,
        ),
        "github-copilot" => (
            "https://api.githubcopilot.com".into(),
            AuthKind::SignIn("github-copilot".into()),
            WireKind::Other("github-copilot".into()),
        ),
        "deepseek" => (
            openrouter::Settings::deepseek().base_url,
            api("DEEPSEEK_API_KEY"),
            WireKind::ChatCompletions(Dialect::DeepSeek),
        ),
        "openrouter" => (
            openrouter::Settings::default().base_url,
            api("OPENROUTER_API_KEY"),
            WireKind::ChatCompletions(Dialect::OpenRouter),
        ),
        _ => {
            return Err(ProviderError::invalid(format!(
                "no installed adapter for {id}"
            )));
        }
    };
    let endpoint = endpoint
        .parse()
        .map_err(|_| ProviderError::invalid(format!("invalid endpoint for {id}")))?;
    Ok((
        ProviderSpec {
            id: id.into(),
            endpoint,
            auth,
            models: ModelSource::Listed(vec![]),
        },
        wire,
    ))
}

static SESSION_KEYS: Mutex<std::collections::BTreeMap<String, String>> =
    Mutex::new(std::collections::BTreeMap::new());

pub(crate) fn key_source(id: &str) -> Option<(String, bool)> {
    let AuthKind::ApiKey { env } = definition(id).ok()?.0.auth else {
        return None;
    };
    let temporary = SESSION_KEYS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains_key(&env);
    Some((env, temporary))
}

pub(crate) enum Connection {
    Connect(Option<String>),
    Disconnect,
}

pub(crate) enum Prompt {
    OpenUrl(String),
    Notice(String),
}

/// Use the same grants as the CLI. A key entered in Settings lives only in
/// this process and never replaces an environment variable on disk.
pub(crate) fn change_connection(
    id: &str,
    accounts: &AccountStore,
    action: Connection,
    mut prompt: impl FnMut(Prompt) -> std::io::Result<()>,
) -> crate::Result<()> {
    if let Some((env, _)) = key_source(id) {
        match action {
            Connection::Connect(Some(key)) if !key.trim().is_empty() => {
                // Check the candidate before replacing a working credential.
                // Never hold the selection lock during a network request.
                let key = key.trim();
                let models = match definition(id)?.1 {
                    WireKind::AnthropicMessages => {
                        Claude::new(key, "models", anthropic_settings())?.models()?
                    }
                    WireKind::ChatCompletions(dialect) => {
                        completion_client(key, dialect, "models")?.models()?
                    }
                    _ => return Err("This provider requires sign-in".into()),
                };
                SESSION_KEYS
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(env, key.to_owned());
                remember(account(id, accounts)?, &models);
            }
            Connection::Disconnect => {
                SESSION_KEYS
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&env);
            }
            _ => return Err("Enter an API key".into()),
        }
        return Ok(());
    }
    match (id, action) {
        ("chatgpt", Connection::Connect(_)) => accounts
            .sign_in(&ChatGpt::new()?, |url| {
                prompt(Prompt::OpenUrl(url.as_str().to_owned()))
            })
            .map_err(crate::auth_error)?,
        ("chatgpt", Connection::Disconnect) => accounts.forget()?,
        ("codex", Connection::Connect(_)) => {
            accounts.connect_codex(None).map_err(crate::auth_error)?;
        }
        ("codex", Connection::Disconnect) => accounts.disconnect_codex()?,
        ("claude-subscription", Connection::Connect(_)) => {
            anthropic::claude_subscription::connect()?;
        }
        ("claude-subscription", Connection::Disconnect) => {
            anthropic::claude_subscription::sign_out()?
        }
        ("github-copilot", Connection::Connect(_)) => {
            copilot_store(accounts)?.sign_in(|login| {
                prompt(Prompt::OpenUrl(login.verification_uri.clone()))?;
                prompt(Prompt::Notice(format!("Enter code: {}", login.user_code)))
            })?;
        }
        ("github-copilot", Connection::Disconnect) => {
            copilot_store(accounts)?.sign_out()?;
        }
        _ => return Err("Unknown provider".into()),
    }
    Ok(())
}

/// Resolve the credential without displaying it or passing it into a chat.
fn api_key(spec: &ProviderSpec) -> Result<String, ProviderError> {
    let AuthKind::ApiKey { env } = &spec.auth else {
        return Err(ProviderError::invalid("missing API key source"));
    };
    if let Some(key) = SESSION_KEYS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(env)
    {
        return Ok(key.clone());
    }
    std::env::var(env)
        .ok()
        .filter(|key| !key.trim().is_empty())
        .ok_or_else(|| ProviderError::auth(format!("set {env} to use this provider")))
}

fn claude(spec: &ProviderSpec, model: &str) -> Result<Claude, ProviderError> {
    let settings = anthropic_settings();
    match &spec.auth {
        AuthKind::ApiKey { .. } => Claude::new(&api_key(spec)?, model, settings),
        // IMPORTANT PRODUCTION CODE - do not modify without explicitly asking the user
        AuthKind::SignIn(id) if id == "claude-subscription" => {
            Claude::subscription(model, settings)
        }
        _ => Err(ProviderError::invalid("missing Claude credential source")),
    }
}
fn completions(
    spec: &ProviderSpec,
    dialect: Dialect,
    model: &str,
) -> Result<ChatCompletions, ProviderError> {
    completion_client(&api_key(spec)?, dialect, model)
}
fn completion_client(
    key: &str,
    dialect: Dialect,
    model: &str,
) -> Result<ChatCompletions, ProviderError> {
    let settings = match dialect {
        Dialect::DeepSeek => openrouter::Settings::deepseek(),
        Dialect::OpenRouter | Dialect::Plain => openrouter::Settings::default(),
    };
    ChatCompletions::new(key, model, settings)
}

/// Inference and account inspection must both honor a saved account binding.
pub(crate) fn open_bound(
    account: &Account,
    model: &str,
    chat: &str,
    accounts: &AccountStore,
) -> crate::Result<Arc<dyn Transport>> {
    let name = &account.provider;
    let provider = open(name, model, chat, accounts)?;
    if provider.connection() != account.fingerprint {
        return Err(format!("this chat belongs to a different {name} account or key").into());
    }
    Ok(provider)
}

/// Read the account without borrowing a chat's inference session. As for model
/// discovery, these local transport keys never go into a generation request.
#[cfg(feature = "desktop")]
pub(crate) fn account_usage(
    account: &Account,
    accounts: &AccountStore,
) -> crate::Result<Vec<runtime::contracts::model::AccountMetric>> {
    Ok(open_bound(account, "usage", "usage", accounts)?.account_usage()?)
}

/// Open `provider` for the requests `chat` makes of `model`.
pub(crate) fn open(
    provider: &str,
    model: &str,
    chat: &str,
    accounts: &AccountStore,
) -> Result<Arc<dyn Transport>, ProviderError> {
    if provider == "github-copilot" {
        return Ok(Arc::new(
            copilot_store(accounts)?.transport(model, Some(chat))?,
        ));
    }
    let (spec, wire) = definition(provider)?;
    Ok(match wire {
        WireKind::Other(id) => return Err(ProviderError::invalid(format!("no adapter for {id}"))),
        WireKind::OpenAiResponses => {
            let backend = responses_backend(&spec.auth)?;
            Arc::new(ResponsesProvider::for_chat(
                accounts.clone(),
                backend,
                model,
                chat,
            )?)
        }
        WireKind::AnthropicMessages => Arc::new(claude(&spec, model)?),
        WireKind::ChatCompletions(dialect) => Arc::new(completions(&spec, dialect, model)?),
    })
}

/// How long an account's model list is used before it is asked for again.
const FRESH: Duration = Duration::from_secs(600);
type Lists = HashMap<Account, (Instant, Arc<ModelList>)>;

struct ModelList {
    rows: Arc<[ServedModel]>,
    by_id: HashMap<String, usize>,
}

impl ModelList {
    fn get(&self, id: &str) -> Option<ServedModel> {
        self.by_id.get(id).map(|&index| self.rows[index].clone())
    }
}
/// The model lists this process has read, by the account that sees them.
static LISTS: Mutex<Option<Lists>> = Mutex::new(None);

/// Pinned alternatives must be resolvable on the same transport. Never open another account.
pub(crate) fn available_locally(account: &Account, model: &str) -> bool {
    if account.provider == "github-copilot" {
        return catalog(account, Duration::MAX)
            .and_then(|list| list.get(model))
            .is_some()
            || copilot::cached_model(model).is_some();
    }
    if let Some(list) = catalog(account, Duration::MAX) {
        return list.get(model).is_some();
    }
    match definition(&account.provider) {
        Ok((_, WireKind::AnthropicMessages)) => anthropic::catalog::knows(model),
        Ok((_, WireKind::OpenAiResponses)) => responses::catalog::knows(model),
        Ok((_, wire)) => described(wire, model).is_some(),
        _ => false,
    }
}
/// Listed alternatives are scoped to the same account.
pub(crate) fn agent_models(account: &Account) -> Arc<[ServedModel]> {
    if account.provider == "github-copilot" {
        return catalog(account, Duration::MAX)
            .map(|list| list.rows.clone())
            .unwrap_or_default();
    }
    if let Some(list) = catalog(account, Duration::MAX) {
        return list.rows.clone();
    }
    match definition(&account.provider) {
        Ok((_, WireKind::OpenAiResponses)) => {
            static DEFAULTS: std::sync::LazyLock<Arc<[ServedModel]>> =
                std::sync::LazyLock::new(|| responses::catalog::listed().into());
            DEFAULTS.clone()
        }
        _ => Arc::default(),
    }
}

fn listed(account: &Account, newest: Duration) -> Option<Vec<ServedModel>> {
    catalog(account, newest).map(|list| list.rows.to_vec())
}
fn catalog(account: &Account, newest: Duration) -> Option<Arc<ModelList>> {
    let lists = LISTS.lock().unwrap_or_else(PoisonError::into_inner);
    let (read, models) = lists.as_ref()?.get(account)?;
    (read.elapsed() < newest).then(|| models.clone())
}
fn remember(account: Account, models: &[ServedModel]) {
    let by_id = models
        .iter()
        .enumerate()
        .rev()
        .map(|(i, m)| (m.id.clone(), i))
        .collect();
    let read = (
        Instant::now(),
        Arc::new(ModelList {
            rows: models.into(),
            by_id,
        }),
    );
    let mut lists = LISTS.lock().unwrap_or_else(PoisonError::into_inner);
    lists.get_or_insert_default().insert(account, read);
}

/// Ask the account about a model its adapter does not describe. When that
/// fails, the model runs with the adapter's careful defaults.
pub(crate) fn learn(provider: &str, model: &str, accounts: &AccountStore) {
    if provider == "github-copilot" {
        let _ = models(provider, accounts);
        return;
    }
    let known = match definition(provider) {
        Ok((_, WireKind::OpenAiResponses)) => responses::catalog::knows(model),
        Ok((_, WireKind::AnthropicMessages)) => anthropic::catalog::knows(model),
        _ => true,
    };
    if !known {
        let _ = models(provider, accounts);
    }
}

/// The models the signed-in account or key can use with `provider`.
pub(crate) fn models(
    provider: &str,
    accounts: &AccountStore,
) -> Result<Vec<ServedModel>, ProviderError> {
    if provider == "github-copilot" {
        let account = account(provider, accounts)?;
        if let Some(models) = listed(&account, FRESH) {
            return Ok(models);
        }
        let models: Vec<ServedModel> = copilot_store(accounts)?
            .models()?
            .into_iter()
            .map(|model| model.served)
            .collect();
        remember(account, &models);
        return Ok(models);
    }
    let (spec, wire) = definition(provider)?;
    let account = account(provider, accounts)?;
    if let Some(models) = listed(&account, FRESH) {
        return Ok(models);
    }
    // A client is made for one model. Listing them asks for none.
    let any = "models";
    let models = match wire {
        WireKind::Other(id) => return Err(ProviderError::invalid(format!("no adapter for {id}"))),
        WireKind::OpenAiResponses => {
            let client = ChatGpt::for_backend(responses_backend(&spec.auth)?)?;
            accounts.models(&client)?
        }
        WireKind::AnthropicMessages => claude(&spec, any)?.models()?,
        WireKind::ChatCompletions(dialect) => completions(&spec, dialect, any)?.models()?,
    };
    remember(account, &models);
    Ok(models)
}

/// What the adapter itself says of a model. OpenRouter must be asked.
fn described(wire: WireKind, model: &str) -> Option<ServedModel> {
    match wire {
        WireKind::Other(_) => None,
        WireKind::OpenAiResponses => Some(responses::catalog::model(model)),
        WireKind::AnthropicMessages => Some(anthropic::catalog::model(model)),
        WireKind::ChatCompletions(Dialect::DeepSeek) => {
            let mut models = openrouter::catalog::deepseek().into_iter();
            models.find(|served| served.id == model)
        }
        WireKind::ChatCompletions(_) => None,
    }
}

/// The models `provider` listed when this process last asked. Nobody is
/// asked now.
#[cfg(feature = "desktop")]
pub(crate) fn last_listed(provider: &str, accounts: &AccountStore) -> Vec<ServedModel> {
    let account = account(provider, accounts).ok();
    let listed = account.and_then(|account| listed(&account, Duration::MAX));
    listed.unwrap_or_default()
}

/// What is known of a model without asking.
pub(crate) fn known(provider: &str, model: &str, accounts: &AccountStore) -> Option<ServedModel> {
    if provider == "github-copilot" {
        if let Ok(account) = account(provider, accounts)
            && let Some(served) = catalog(&account, Duration::MAX).and_then(|list| list.get(model))
        {
            return Some(served);
        }
        if let Some(model) = copilot::cached_model(model) {
            return Some(model.served);
        }
        return copilot_store(accounts)
            .ok()?
            .model(model)
            .ok()
            .map(|model| model.served);
    }
    let listed = account(provider, accounts)
        .ok()
        .and_then(|a| catalog(&a, Duration::MAX));
    let (_, wire) = definition(provider).ok()?;
    listed
        .and_then(|list| list.get(model))
        .or_else(|| described(wire, model))
}

/// What a chat recorded about the model it runs.
#[cfg(feature = "desktop")]
pub(crate) fn recorded(saved: &Resolution) -> ServedModel {
    let facts = &saved.catalog;
    let wire = definition(&saved.resolved.binding.provider).ok();
    let known = wire.and_then(|(_, wire)| described(wire, &facts.model));
    let name = known.map(|known| known.name);
    ServedModel {
        id: facts.model.clone(),
        name: name.unwrap_or_else(|| facts.model.clone()),
        context_window: facts.context_window,
        max_context_window: facts.max_context_window,
        output_limit: facts.output_limit,
        default_reasoning: facts.default_reasoning.clone(),
        default_fast: facts.default_fast,
        support: saved.provider_model.support.clone(),
    }
}

/// What is known of one model: from the account's list when this process has
/// read it, or else from the adapter. Only OpenRouter must be asked.
fn served(account: &Account, model: &str) -> Result<ServedModel, ProviderError> {
    let (spec, wire) = definition(&account.provider)?;
    let find = |models: Vec<ServedModel>| models.into_iter().find(|served| served.id == model);
    if let Some(served) = catalog(account, Duration::MAX).and_then(|list| list.get(model)) {
        return Ok(served);
    }
    let unavailable = || ProviderError::invalid(format!("{model} is unavailable to this account"));
    match wire {
        WireKind::ChatCompletions(dialect) if dialect != Dialect::DeepSeek => {
            let client = completions(&spec, dialect, model)?;
            if client.connection() != account.fingerprint {
                return Err(ProviderError::auth(
                    "this chat belongs to a different API key",
                ));
            }
            let models = client.models()?;
            remember(account.clone(), &models);
            find(models).ok_or_else(unavailable)
        }
        _ => described(wire, model).ok_or_else(unavailable),
    }
}

/// The account that `provider` would use now. Nothing is sent.
pub(crate) fn account(provider: &str, accounts: &AccountStore) -> Result<Account, ProviderError> {
    let (spec, wire) = definition(provider)?;
    let fingerprint = match wire {
        WireKind::Other(_) if provider == "github-copilot" => copilot_store(accounts)?.scope()?,
        WireKind::Other(id) => return Err(ProviderError::invalid(format!("no adapter for {id}"))),
        WireKind::OpenAiResponses => accounts
            .scope_for(responses_backend(&spec.auth)?)
            .map_err(|error| ProviderError::auth(error.to_string()))?,
        // IMPORTANT PRODUCTION CODE - do not modify without explicitly asking the user
        WireKind::AnthropicMessages => match &spec.auth {
            AuthKind::SignIn(id) if id == "claude-subscription" => {
                anthropic::claude_subscription::subscription_scope()?
            }
            _ => anthropic::connection(&api_key(&spec)?),
        },
        WireKind::ChatCompletions(_) => openrouter::connection(&api_key(&spec)?),
    };
    Ok(Account {
        provider: provider.into(),
        fingerprint,
    })
}

/// Let `registry` run `model` at `account`. A chat that ran before keeps the
/// facts it recorded.
pub(crate) fn add(
    registry: &mut Registries,
    account: &Account,
    model: &str,
    recorded: Option<&Resolution>,
) -> Result<(), runtime::engine::Error> {
    let invalid = |e: ProviderError| runtime::engine::Error::Invalid(e.to_string());
    let (spec, wire) = definition(&account.provider).map_err(invalid)?;
    let id = spec.id.clone();
    let provider = registry.providers.entry(id.clone()).or_insert(spec);
    let ModelSource::Listed(rows) = &mut provider.models else {
        unreachable!("the app lists every provider's models")
    };
    if registry
        .models
        .contains_key(&(id.clone(), account.fingerprint.clone(), model.to_owned()))
    {
        return Ok(());
    }
    let (facts, mut row) = match recorded {
        Some(recorded) => (recorded.catalog.clone(), recorded.provider_model.clone()),
        None => {
            if id == "github-copilot" {
                let listed = copilot::cached_model(model).ok_or_else(|| {
                    runtime::engine::Error::Invalid(format!(
                        "GitHub Copilot model {model} is unavailable"
                    ))
                })?;
                let row = ProviderModel {
                    model: model.into(),
                    id: model.into(),
                    wire: listed.wire.clone(),
                    contract: None,
                    support: listed.served.support.clone(),
                };
                (syzygy_harness::catalog::model_facts(&listed.served), row)
            } else {
                let served = served(account, model).map_err(invalid)?;
                let row = ProviderModel {
                    model: model.into(),
                    id: model.into(),
                    wire,
                    contract: None,
                    support: served.support.clone(),
                };
                (syzygy_harness::catalog::model_facts(&served), row)
            }
        }
    };
    let contract = if id == "github-copilot" {
        copilot::contract(&row.wire).ok_or_else(|| {
            runtime::engine::Error::Invalid(format!("unsupported GitHub Copilot wire for {model}"))
        })?
    } else {
        wire_contract(&id).map_err(invalid)?
    };
    // Pre-contract snapshots used this provider's original v1 default.
    if recorded.is_some() && !WireContract::accepts(Some(&contract), row.contract.as_ref()) {
        return Err(runtime::engine::Error::Invalid(format!(
            "stored wire contract unavailable for {id}/{model}"
        )));
    }
    row.contract = Some(contract);
    if let Some(existing) = rows.iter().find(|existing| existing.model == row.model) {
        if *existing != row {
            return Err(runtime::engine::Error::Invalid(format!(
                "conflicting listed provider capabilities for {id}/{model}"
            )));
        }
    } else {
        rows.push(row);
    }
    registry.register_model(&account.provider, &account.fingerprint, facts);
    registry.tool_calling.insert((id, model.into()));
    if !registry.accounts.contains(account) {
        registry.accounts.push(account.clone());
    }
    Ok(())
}

pub(crate) mod search;
