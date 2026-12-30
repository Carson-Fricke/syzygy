//! Storage, validation and registration of the operator's saved agents and skills.
pub(crate) mod hooks;
#[cfg(feature = "desktop")]
pub(crate) mod library;
pub(crate) mod preferences;
use runtime::{engine::configuration::*, responses::AccountStore};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};
use syzygy_app_definitions::agents::{
    Agent, DEFAULT_AGENT, builtin, software_factory, uses_builtins,
};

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
    if let Some(pin) = &agent.wire_contract
        && *pin != providers::wire_contract(&agent.provider)?
    {
        return Err(format!("{} does not support {pin}", agent.provider).into());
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

/// Generated defaults are selectable, but only disk-backed agents are editable.
pub(crate) struct AgentChoices {
    saved: Agents,
    defaults: BTreeMap<String, Agent>,
}

impl AgentChoices {
    pub(crate) fn get(&self, name: &str) -> Result<&Agent> {
        self.defaults
            .get(name)
            .map_or_else(|| self.saved.get(name), Ok)
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn entries(&self) -> impl Iterator<Item = (&String, &Agent, bool)> {
        self.saved
            .agents
            .iter()
            .map(|(n, a)| (n, a, true))
            .chain(self.defaults.iter().map(|(n, a)| (n, a, false)))
    }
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

    /// Built-ins are selectable without creating or rewriting agents.json.
    pub(crate) fn available(home: &Home) -> Result<AgentChoices> {
        Ok(Self::load(&home.catalog)?.unwrap_or_default().choices(home))
    }

    pub(crate) fn choices(self, home: &Home) -> AgentChoices {
        let saved = self;
        let mut defaults = BTreeMap::new();
        if !saved.agents.contains_key(software_factory::NAME) {
            defaults.insert(
                software_factory::NAME.into(),
                software_factory::intake(&home.factory_defaults(saved.primary())),
            );
        }
        AgentChoices { saved, defaults }
    }

    pub(crate) fn primary(&self) -> Agent {
        self.agents.get(DEFAULT_AGENT).cloned().unwrap_or_else(|| {
            let first = runtime::responses::catalog::listed()
                .into_iter()
                .next()
                .map(|served| served.id)
                .unwrap_or_default();
            Agent::plain("chatgpt", &first)
        })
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
    pub directory: PathBuf,
    pub accounts: AccountStore,
    pub catalog: PathBuf,
    pub interactive: bool,
    pub session_host: Option<std::sync::Arc<dyn syzygy_local_tools::shell::InteractiveSessions>>,
    pub browser: Option<syzygy_local_tools::web::Browser>,
    #[cfg(test)]
    pub transports: BTreeMap<String, std::sync::Arc<dyn runtime::contracts::model::Transport>>,
}

impl Home {
    pub(crate) fn account(&self, provider: &str) -> Result<Account> {
        #[cfg(test)]
        if let Some(transport) = self.transports.get(provider) {
            return Ok(Account {
                provider: provider.into(),
                fingerprint: transport.connection().into(),
            });
        }
        Ok(providers::account(provider, &self.accounts)?)
    }

    fn factory_defaults(&self, agent: Agent) -> Agent {
        let model = providers::known(&agent.provider, &agent.model, &self.accounts);
        software_factory::defaults(agent, model)
    }

    pub(crate) fn open(catalog: Option<PathBuf>) -> io::Result<Self> {
        let directory = syzygy_local_home::directory()?;
        let accounts = AccountStore::at(&directory)?;
        Ok(Self::new(directory, accounts, catalog))
    }
    pub(crate) fn new(
        directory: PathBuf,
        accounts: AccountStore,
        catalog: Option<PathBuf>,
    ) -> Self {
        let catalog = catalog.unwrap_or_else(|| directory.join("agents.json"));
        Self {
            directory,
            accounts,
            catalog,
            interactive: false,
            session_host: None,
            browser: None,
            #[cfg(test)]
            transports: BTreeMap::new(),
        }
    }

    pub(crate) fn workflows(&self) -> Result<syzygy_app_definitions::workflows::Catalog> {
        use syzygy_app_definitions::workflows::Workflow;
        let path = self.directory.join("workflows.json");
        let data = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::NotFound => "{}".to_owned(),
            Err(e) => return Err(e.into()),
        };
        let specs: BTreeMap<String, Workflow> =
            serde_json::from_str(&data).map_err(|e| format!("{}: {e}", path.display()))?;
        let agents = Agents::load(&self.catalog)?.unwrap_or_default();
        let mut catalog = specs
            .into_iter()
            .map(|(id, w)| {
                let definition = w
                    .compile(&id, &agents.agents)
                    .map_err(|e| format!("workflow {id}: {e}"))?;
                Ok((id, std::sync::Arc::new(definition)))
            })
            .collect::<Result<syzygy_app_definitions::workflows::Catalog>>()?;
        let primary = self.factory_defaults(agents.primary());
        let other = self.factory_defaults(software_factory::counterpart(&primary));
        let ready = self.account(&other.provider).map(|_| ()).map_err(|err| {
            format!(
                "Cross-family review requires {} ({}): {err}",
                other.model, other.provider
            )
        });
        let factory = syzygy_app_definitions::workflows::software_factory::definition(
            &primary, &other, ready,
        )?;
        if catalog
            .insert(factory.id.clone(), std::sync::Arc::new(factory))
            .is_some()
        {
            return Err(format!("{} is a built-in workflow", software_factory::NAME).into());
        }
        Ok(catalog)
    }
    /// Saved skills take precedence over bundled versions of the same name.
    pub(crate) fn skills(&self) -> Result<BTreeMap<String, String>> {
        let mut skills = self.unbundled_skills()?;
        for (name, plugin) in self.plugins()? {
            if !plugin.disabled {
                for (key, contents) in plugin.skills {
                    skills.entry(format!("{name}/{key}")).or_insert(contents);
                }
            }
        }
        Ok(skills)
    }

    fn unbundled_skills(&self) -> Result<BTreeMap<String, String>> {
        let mut skills = runtime::workspace::project::saved_skills(&self.directory.join("skills"))?;
        for &(name, body) in syzygy_app_definitions::skills::BUILTINS {
            skills.entry(name.into()).or_insert_with(|| body.into());
        }
        Ok(skills)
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
        let supply_models =
            |registry: &mut Registries, account: &Account, delegate: &AgentConfig| -> Result<()> {
                use syzygy_harness::catalog::{DelegateModels, selected};
                let harness = selected(&delegate.values()?.harness, delegate.model());
                match harness.delegate_models() {
                    DelegateModels::Listed => {
                        for model in providers::agent_models(account).iter() {
                            providers::add(registry, account, &model.id, None)?;
                        }
                    }
                    DelegateModels::Pinned(models) => {
                        for (_, model) in models {
                            if providers::available_locally(account, model) {
                                providers::add(registry, account, model, None)?;
                            }
                        }
                    }
                    DelegateModels::Inherit => {}
                }
                Ok(())
            };
        while let Some(name) = wanted.pop() {
            if registry.delegates.contains_key(&name) {
                continue;
            }
            if uses_builtins(config) {
                let delegate = builtin(config, &name, most, self.interactive)?;
                supply_models(registry, account, &delegate)?;
                registry.delegates.insert(name, delegate);
                continue;
            }
            let missing = || format!("the agent {name} is not saved");
            let agent = saved.agents.get(&name).ok_or_else(missing)?;
            let account = if agent.provider == account.provider {
                account.clone()
            } else {
                self.account(&agent.provider)
                    .map_err(|error| format!("agent {name}: {error}"))?
            };
            providers::add(registry, &account, &agent.model, None)?;
            let delegate = agent.delegate(&name, most, self.interactive)?;
            supply_models(registry, &account, &delegate)?;
            wanted.extend_from_slice(delegate.delegates());
            registry.delegates.insert(name, delegate);
        }
        Ok(())
    }
}
