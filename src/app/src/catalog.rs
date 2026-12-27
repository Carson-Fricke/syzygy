//! Storage, validation and registration of the operator's saved agents and skills.
use runtime::{engine::configuration::*, responses::AccountStore};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};
use syzygy_app_definitions::agents::{Agent, DEFAULT_AGENT, builtin};

use crate::{Result, providers};

fn check_agent(agent: &Agent, name: &str, agents: &BTreeMap<String, Agent>) -> Result<()> {
    let texts = [name, &agent.provider, &agent.model].into_iter();
    for value in texts.chain(agent.reasoning_effort.as_deref()) {
        if value.trim().is_empty() || value.trim() != value || value.chars().any(char::is_control) {
            return Err("invalid agent setting".into());
        }
    }
    if !providers::names().any(|known| known == agent.provider) {
        return Err(format!("unknown provider {}", agent.provider).into());
    }
    if agent.replace_prompt && agent.instructions.trim().is_empty() {
        return Err(format!("{name} replaces the harness prompt but has none").into());
    }
    if let Some(missing) = agent.delegates.iter().find(|id| !agents.contains_key(*id)) {
        return Err(format!("{name} delegates to {missing}, which is not saved").into());
    }
    let checked = agent.definition(Some(name)).map(|_| ());
    checked.map_err(|error| format!("agent {name}: {error}").into())
}

/// Every saved agent.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Agents {
    pub agents: BTreeMap<String, Agent>,
}

impl Agents {
    fn parse(encoded: &str) -> Result<Self> {
        let invalid = |e: serde_json::Error| format!("invalid agent catalog: {e}");
        let mut catalog = serde_json::from_str(encoded).map_err(invalid)?;
        inline_profiles(&mut catalog);
        let agents: Self = serde_json::from_value(catalog).map_err(invalid)?;
        agents.check()?;
        Ok(agents)
    }

    fn check(&self) -> Result<()> {
        if !self.agents.contains_key(DEFAULT_AGENT) {
            return Err("one agent must be named primary".into());
        }
        let mut agents = self.agents.iter();
        agents.try_for_each(|(name, agent)| check_agent(agent, name, &self.agents))
    }

    /// The agents in `path`, or `None` when there is no such file.
    pub(crate) fn load(path: &Path) -> Result<Option<Self>> {
        match fs::read_to_string(path) {
            Ok(encoded) => Ok(Some(Self::parse(&encoded)?)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(unreadable(path, &e)),
        }
    }

    /// Replace the agents in `path`. A failure leaves the old file whole.
    #[cfg(any(feature = "desktop", test))]
    pub(crate) fn save(&self, path: &Path) -> Result<()> {
        self.check()?;
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        runtime::storage::replace_projection(
            path,
            (serde_json::to_string_pretty(self)? + "\n").as_bytes(),
        )?;
        Ok(())
    }

    /// Save `agent` as `name`. One saved before as `from` is renamed, also
    /// where others delegate to it. Without a primary agent, `primary` is it.
    #[cfg(any(feature = "desktop", test))]
    pub(crate) fn put(
        &mut self,
        from: Option<&str>,
        name: &str,
        agent: Agent,
        primary: &Agent,
    ) -> Result<()> {
        if from != Some(name) && self.agents.contains_key(name) {
            return Err(format!("an agent named {name} is already saved").into());
        }
        if let Some(from) = from {
            self.agents.remove(from);
            let delegates = self.agents.values_mut().flat_map(|a| &mut a.delegates);
            for delegate in delegates.filter(|delegate| *delegate == from) {
                name.clone_into(delegate);
            }
        }
        self.agents.insert(name.to_owned(), agent);
        if from != Some(DEFAULT_AGENT) {
            let first = self.agents.entry(DEFAULT_AGENT.into());
            first.or_insert_with(|| primary.clone());
        }
        self.check()
    }

    /// Only an omitted selection may choose the primary agent.
    pub(crate) fn get(&self, name: &str) -> Result<&Agent> {
        self.agents
            .get(name)
            .ok_or_else(|| format!("Unknown agent {name:?}").into())
    }
}

/// Earlier versions kept each model under `profiles`, and an agent named its
/// `model_profile`. Give the agent that profile's settings instead.
fn inline_profiles(catalog: &mut Value) {
    let Some(catalog) = catalog.as_object_mut() else {
        return;
    };
    let Some(profiles) = catalog.remove("profiles") else {
        return;
    };
    let agents = catalog.get_mut("agents").and_then(Value::as_object_mut);
    for agent in agents.into_iter().flat_map(Map::values_mut) {
        let profile = agent["model_profile"].as_str().map(|name| &profiles[name]);
        if let Some(profile) = profile.filter(|profile| profile.is_object()) {
            *agent = profile.clone();
        }
    }
}

pub(crate) fn unreadable(path: &Path, error: &io::Error) -> Box<dyn std::error::Error> {
    let message = format!("could not read agent catalog {}: {error}", path.display());
    io::Error::new(error.kind(), message).into()
}

/// What the operator keeps on this computer: accounts, agents and skills.
#[derive(Clone)]
pub(crate) struct Home {
    pub accounts: AccountStore,
    pub catalog: PathBuf,
    pub interactive: bool,
    pub browser: Option<syzygy_local_tools::web::Browser>,
}

impl Home {
    pub(crate) fn new(accounts: AccountStore, catalog: Option<PathBuf>) -> Self {
        let catalog = catalog.unwrap_or_else(|| accounts.directory().join("agents.json"));
        Self {
            accounts,
            catalog,
            interactive: false,
            browser: None,
        }
    }

    /// The saved skills: the text of each Markdown file in `skills`, by name.
    pub(crate) fn skills(&self) -> io::Result<BTreeMap<String, String>> {
        runtime::workspace::project::saved_skills(&self.accounts.directory().join("skills"))
    }

    /// Give `registry` what `config` names beyond its own model: skills, and
    /// each delegate with its model. A delegate's delegates come along. One
    /// at the same provider shares `account`.
    pub(crate) fn supply(
        &self,
        registry: &mut Registries,
        config: &AgentConfig,
        account: &Account,
        most: PermissionMode,
    ) -> Result<()> {
        let mut wanted = config.delegates().to_vec();
        if !wanted.is_empty() || !config.values()?.skills.is_empty() {
            registry.skills = self.skills()?;
        }
        if wanted.is_empty() {
            return Ok(());
        }
        let saved = Agents::load(&self.catalog)?.unwrap_or_default();
        let add_claude_models = |registry: &mut Registries, account: &Account| -> Result<()> {
            for (_, model) in syzygy_harness::claude_code::delegation::MODELS {
                providers::add(registry, account, model, None)?;
            }
            Ok(())
        };
        while let Some(name) = wanted.pop() {
            if registry.delegates.contains_key(&name) {
                continue;
            }
            if config
                .spec()
                .metadata
                .get("builtin_delegates")
                .and_then(Value::as_array)
                .is_some_and(|names| names.iter().any(|n| n == &name))
            {
                let delegate = builtin(config, &name, most, self.interactive)?;
                if name == "worker" {
                    for model in providers::agent_models(account).iter() {
                        providers::add(registry, account, &model.id, None)?;
                    }
                } else {
                    add_claude_models(registry, account)?;
                }
                registry.delegates.insert(name, delegate);
                continue;
            }
            let missing = || format!("the agent {name} is not saved");
            let agent = saved.agents.get(&name).ok_or_else(missing)?;
            let account = if agent.provider == account.provider {
                account.clone()
            } else {
                providers::account(&agent.provider, &self.accounts)
                    .map_err(|error| format!("agent {name}: {error}"))?
            };
            providers::add(registry, &account, &agent.model, None)?;
            if agent.provider == "claude" {
                add_claude_models(registry, &account)?;
            }
            let delegate = agent.delegate(&name, most, self.interactive)?;
            wanted.extend_from_slice(delegate.delegates());
            registry.delegates.insert(name, delegate);
        }
        Ok(())
    }
}
