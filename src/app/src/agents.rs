//! The agents the operator saves in `agents.json`, and the definitions chats
//! run from them. A setting an agent leaves out follows its model and harness.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use runtime::{
    contracts::model::ProviderToolKind, engine::configuration::*, responses::AccountStore,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{Result, providers};

/// The agent a chat runs when none is named. It also stands in for an agent
/// the catalog does not have.
pub(crate) const DEFAULT_AGENT: &str = "primary";

/// Delegations an agent may make when it has delegates but names no budget.
const DELEGATIONS: u64 = 16;
/// The same for an agent that is itself a delegate. Its share comes out of
/// the budget of the agent that asked.
const PASSED_ON: u64 = 4;

pub(crate) const PERMISSIONS: [(PermissionMode, &str, &str); 4] = [
    (PermissionMode::ReadOnly, "read-only", "Read only"),
    (PermissionMode::Ask, "ask", "Ask"),
    (PermissionMode::AcceptEdits, "accept-edits", "Accept edits"),
    (PermissionMode::Autonomous, "autonomous", "Autonomous"),
];

/// Something an agent may use: a tool the harness runs here, or one the
/// provider runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Grant {
    Local(Capability),
    Hosted(ProviderToolKind),
    Application(&'static str),
}
pub(crate) const GRANTS: [(Grant, &str, &str); 12] = [
    (
        Grant::Local(Capability::Plan),
        "plan-mode",
        "Plan mode (read only)",
    ),
    (Grant::Local(Capability::Shell), "shell", "Run commands"),
    (
        Grant::Local(Capability::ReadFiles),
        "read-files",
        "Read files",
    ),
    (
        Grant::Local(Capability::WriteFiles),
        "write-files",
        "Edit files",
    ),
    (Grant::Local(Capability::Search), "search", "Search files"),
    (
        Grant::Local(Capability::ViewImages),
        "view-images",
        "View images",
    ),
    (
        Grant::Local(Capability::OperatorInput),
        "ask-operator",
        "Ask questions",
    ),
    (
        Grant::Hosted(ProviderToolKind::WebFetch),
        "web-fetch",
        "Read web pages",
    ),
    (
        Grant::Hosted(ProviderToolKind::CodeExecution),
        "code-execution",
        "Run code at the provider",
    ),
    (
        Grant::Application(syzygy_harness::web::SEARCH),
        syzygy_harness::web::SEARCH,
        "Search web (auto)",
    ),
    (
        Grant::Application(syzygy_harness::web::FETCH),
        syzygy_harness::web::FETCH,
        "Fetch URL as Markdown",
    ),
    (
        Grant::Application(syzygy_harness::web::BROWSER),
        syzygy_harness::web::BROWSER,
        "Control browser",
    ),
];

pub(crate) fn application_tools(grants: &[Grant]) -> ToolSelection {
    grants
        .iter()
        .filter_map(|g| match g {
            Grant::Application(name) => Some((*name).to_owned()),
            _ => None,
        })
        .collect()
}

/// Whether `values` include `grant`.
#[cfg(any(feature = "desktop", test))]
pub(crate) fn granted(values: &Values, apps: &[String], grant: Grant) -> bool {
    match grant {
        Grant::Application(name) => {
            apps.iter().any(|app| app == name)
                || (name == syzygy_harness::web::SEARCH
                    && values
                        .provider_tools
                        .iter()
                        .any(syzygy_harness::web::legacy_search))
        }
        Grant::Local(capability) => values.capabilities.contains(capability),
        Grant::Hosted(kind) => values.provider_tools.iter().any(|tool| tool.kind() == kind),
    }
}

/// The local and provider tools in `grants`.
pub(crate) fn split(grants: &[Grant]) -> (CapabilitySet, Vec<ProviderTool>) {
    let local = grants.iter().filter_map(|grant| match grant {
        Grant::Local(capability) => Some(*capability),
        Grant::Hosted(_) | Grant::Application(_) => None,
    });
    let hosted = grants.iter().filter_map(|grant| match grant {
        Grant::Local(_) | Grant::Application(_) => None,
        Grant::Hosted(ProviderToolKind::WebSearch) => None,
        Grant::Hosted(ProviderToolKind::WebFetch) => Some(ProviderTool::WebFetch),
        Grant::Hosted(ProviderToolKind::CodeExecution) => Some(ProviderTool::CodeExecution),
    });
    (CapabilitySet::new(local), hosted.collect())
}

pub(crate) fn permission_mode(id: &str) -> Result<PermissionMode> {
    let known = PERMISSIONS.into_iter().find(|(_, known, _)| *known == id);
    Ok(known.ok_or_else(|| format!("unknown permissions {id}"))?.0)
}

/// When a chat is summarized: `on` once it no longer fits, `off` for never,
/// or a share of the context window such as `80%`.
pub(crate) fn summaries(text: &str) -> Result<Compaction> {
    match text {
        "on" => return Ok(syzygy_agent::summaries()),
        "off" => return Ok(Compaction::None),
        _ => {}
    }
    let share = text.strip_suffix('%').and_then(|n| n.parse::<u8>().ok());
    let share = share
        .filter(|share| (1..=100).contains(share))
        .ok_or("compaction is on, off, or a share of the context window such as 80%")?;
    Ok(Compaction::Summary {
        threshold: Setting::parameter(f32::from(share) / 100.),
    })
}

pub(crate) fn harness(id: &str) -> HarnessPick {
    match id {
        "default" => HarnessPick::ModelDefault,
        id => HarnessPick::Named(id.into()),
    }
}

/// A harness's name as people write it.
#[cfg(any(feature = "desktop", test))]
pub(crate) fn harness_name(id: &str) -> &str {
    match id {
        "claude-code" => "Claude Code",
        "codex" => "Codex",
        "dsh" => "DSH",
        "plain" => "Plain",
        other => other,
    }
}

fn is_false(value: &bool) -> bool {
    !value
}

/// One saved agent, under the names `agents.json` uses.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Agent {
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<String>,
    /// Added to the harness's prompt, or used alone.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub instructions: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub replace_prompt: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// Files in the `skills` folder, without `.md`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
    /// Saved agents it may hand tasks to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delegates: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation_budget: Option<u64>,
}

/// Built-ins inherit the current chat's grants. Codex workers may pass on
/// a decreasing share of the existing delegation budget.
fn builtin(
    parent: &AgentConfig,
    name: &str,
    most: PermissionMode,
    interactive: bool,
) -> Result<AgentConfig> {
    use Capability::*;
    let values = parent.values()?;
    let mut spec = parent.spec().clone();
    spec.name = name.into();
    spec.metadata = serde_json::json!({"label":name});
    spec.input = if interactive {
        InputKind::Conversation
    } else {
        InputKind::OneShot
    };
    spec.completion = Some(CompletionMode::Text);
    // Reserve a subtree using the engine's existing delegation accounting.
    let budget = if name == "worker" {
        (parent.delegation_budget().saturating_sub(1) / syzygy_harness::codex::MAX_WORKERS as u64)
            .min(PASSED_ON)
    } else {
        0
    };
    let children = if budget > 0 {
        vec!["worker".to_string()]
    } else {
        vec![]
    };
    if !children.is_empty() {
        spec.metadata["builtin_delegates"] = serde_json::json!(&children);
    }
    spec.delegates = Setting::Fixed(children);
    spec.delegation_budget = Setting::Fixed(budget);
    let readonly = matches!(name, "Plan" | "Explore");
    spec.application_tools = Setting::Fixed(if readonly || name == "statusline-setup" {
        ToolSelection::default()
    } else {
        parent.application_tools().iter().cloned().collect()
    });
    let grants = values.capabilities.iter().filter(|c| match c {
        OperatorInput | SubAgents => false,
        _ if readonly => matches!(c, ReadFiles | Search),
        _ if name == "statusline-setup" => matches!(c, ReadFiles | WriteFiles),
        _ => true,
    });
    spec.capabilities = Setting::Fixed(CapabilitySet::new(grants));
    spec.permissions = Setting::Fixed(if readonly {
        PermissionMode::ReadOnly
    } else {
        values.permissions.min(most)
    });
    if let Some(desc) = syzygy_harness::claude_code::delegation::builtins().get(name) {
        spec.description = desc.clone();
        if matches!(name, "Explore" | "Plan" | "statusline-setup") {
            spec.instructions = Instructions::OnHarness(desc.clone());
        }
    }
    Ok(Arc::new(spec)
        .default_config()
        .with_model(parent.model().clone())?
        .with_reasoning(values.reasoning)?
        .with_harness(values.harness)?
        .with_provider(parent.provider_pick()?)?
        .with_skills(values.skills.into_iter().collect())?)
}

impl Agent {
    /// An agent that only names its model.
    pub(crate) fn plain(provider: &str, model: &str) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            ..Self::default()
        }
    }

    /// What the agent may use: its own list, or a coding agent's tools.
    pub(crate) fn grants(&self) -> Result<Vec<Grant>> {
        let Some(tools) = &self.tools else {
            let local = |(grant, _, _): &(Grant, _, _)| match grant {
                Grant::Local(Capability::OperatorInput | Capability::ViewImages) => !self.claude(),
                Grant::Local(Capability::Plan) => false,
                Grant::Local(_) => true,
                _ => false,
            };
            return Ok(GRANTS.iter().filter(|g| local(g)).map(|g| g.0).collect());
        };
        let find = |name: &String| -> Result<Grant> {
            if name == "web-search" {
                return Ok(Grant::Application(syzygy_harness::web::SEARCH));
            }
            let known = GRANTS.iter().find(|(_, id, _)| id == name);
            Ok(known.ok_or_else(|| format!("unknown tool {name}"))?.0)
        };
        let mut grants = Vec::new();
        for name in tools {
            let grant = find(name)?;
            if !grants.contains(&grant) {
                grants.push(grant)
            }
        }
        Ok(grants)
    }

    fn codex(&self) -> bool {
        match self.harness.as_deref() {
            None | Some("default") => {
                self.model.starts_with("gpt-") || self.model.starts_with("codex-")
            }
            Some(harness) => harness == "codex",
        }
    }
    fn claude(&self) -> bool {
        match self.harness.as_deref() {
            None | Some("default") => self.model.starts_with("claude-"),
            Some(harness) => harness == "claude-code",
        }
    }

    /// The definition a chat runs. Each setting stays open to a choice in
    /// the chat, starting from the agent's own.
    pub(crate) fn definition(&self, name: Option<&str>) -> Result<AgentConfig> {
        let base = syzygy_agent::coding(self.model.clone(), name.map(str::to_owned));
        let mut spec = base.spec().clone();
        let grants = self.grants()?;
        spec.application_tools = Setting::parameter(application_tools(&grants));
        let (capabilities, provider_tools) = split(&grants);
        let model = ModelConfig {
            reasoning: Setting::parameter(self.reasoning_effort.clone().unwrap_or_default()),
            provider: Setting::parameter(ProviderPick::Named(self.provider.clone())),
            harness: Setting::parameter(harness(self.harness.as_deref().unwrap_or("default"))),
            provider_tools: Setting::parameter(provider_tools),
            speed: Setting::parameter(match self.fast {
                None => Speed::ModelDefault,
                Some(false) => Speed::Standard,
                Some(true) => Speed::Fast,
            }),
            context: Setting::parameter(
                self.context_window
                    .map_or(ContextSize::ModelDefault, ContextSize::Tokens),
            ),
        };
        if let ModelSetting::Any { overrides, .. } = &mut spec.model {
            overrides.insert(self.model.clone(), model);
        }
        if let Some(text) = &self.compaction {
            spec.compaction = Setting::parameter(summaries(text)?);
        }
        if let Some(mode) = &self.permissions {
            spec.permissions = Setting::parameter(permission_mode(mode)?);
        }
        spec.instructions = if self.replace_prompt {
            Instructions::Own(self.instructions.clone())
        } else {
            Instructions::OnHarness(self.instructions.clone())
        };
        spec.capabilities = Setting::parameter(capabilities);
        spec.skills = Setting::parameter(self.skills.iter().cloned().collect());
        let mut delegates = self.delegates.clone();
        if (self.claude() || self.codex())
            && (self.codex() || self.tools.is_none())
            && delegates.is_empty()
            && self.delegation_budget != Some(0)
            && name.is_none_or(|n| n == DEFAULT_AGENT)
        {
            if self.codex() {
                delegates.push("worker".into());
            } else {
                let roles = syzygy_harness::claude_code::delegation::builtins();
                delegates.push("general-purpose".into());
                delegates.extend(
                    roles
                        .keys()
                        .filter(|name| *name != "general-purpose")
                        .cloned(),
                );
                delegates.push("fork".into());
            }
            spec.metadata["builtin_delegates"] = serde_json::json!(delegates);
        }
        spec.delegation_budget = Setting::parameter(match self.delegation_budget {
            Some(budget) => budget,
            None if delegates.is_empty() => 0,
            None => DELEGATIONS,
        });
        spec.delegates = Setting::parameter(delegates);
        let config = Arc::new(spec).default_config();
        config.validate()?;
        Ok(config)
    }

    /// The definition that runs one task for another agent. It asks the
    /// operator nothing and gets no more permission than `most`.
    fn delegate(&self, name: &str, most: PermissionMode, interactive: bool) -> Result<AgentConfig> {
        let config = self.definition(Some(name))?;
        let values = config.values()?;
        let mut spec = config.spec().clone();
        spec.input = if interactive {
            InputKind::Conversation
        } else {
            InputKind::OneShot
        };
        spec.completion = Some(CompletionMode::Text);
        spec.permissions = Setting::Fixed(values.permissions.min(most));
        let unattended = |capability: &Capability| *capability != Capability::OperatorInput;
        let capabilities = values.capabilities.iter().filter(unattended);
        spec.capabilities = Setting::Fixed(CapabilitySet::new(capabilities));
        if self.delegation_budget.is_none() && !self.delegates.is_empty() {
            spec.delegation_budget = Setting::Fixed(PASSED_ON);
        }
        Ok(Arc::new(spec).default_config())
    }

    fn check(&self, name: &str, agents: &BTreeMap<String, Self>) -> Result<()> {
        let texts = [name, &self.provider, &self.model].into_iter();
        for value in texts.chain(self.reasoning_effort.as_deref()) {
            if value.trim().is_empty()
                || value.trim() != value
                || value.chars().any(char::is_control)
            {
                return Err("invalid agent setting".into());
            }
        }
        if !providers::names().any(|known| known == self.provider) {
            return Err(format!("unknown provider {}", self.provider).into());
        }
        if self.replace_prompt && self.instructions.trim().is_empty() {
            return Err(format!("{name} replaces the harness prompt but has none").into());
        }
        if let Some(missing) = self.delegates.iter().find(|id| !agents.contains_key(*id)) {
            return Err(format!("{name} delegates to {missing}, which is not saved").into());
        }
        let checked = self.definition(Some(name)).map(|_| ());
        checked.map_err(|error| format!("agent {name}: {error}").into())
    }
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
        agents.try_for_each(|(name, agent)| agent.check(name, &self.agents))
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
        let next = path.with_extension("json.new");
        fs::write(&next, serde_json::to_string_pretty(self)? + "\n")?;
        fs::rename(&next, path)?;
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

    /// The named agent, or the primary one for a name that isn't saved.
    pub(crate) fn get(&self, name: &str) -> &Agent {
        self.agents.get(name).unwrap_or(&self.agents[DEFAULT_AGENT])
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
}

impl Home {
    pub(crate) fn new(accounts: AccountStore, catalog: Option<PathBuf>) -> Self {
        let catalog = catalog.unwrap_or_else(|| accounts.directory().join("agents.json"));
        Self {
            accounts,
            catalog,
            interactive: false,
        }
    }

    /// The saved skills: the text of each Markdown file in `skills`, by name.
    pub(crate) fn skills(&self) -> io::Result<BTreeMap<String, String>> {
        let mut skills = BTreeMap::new();
        let files = match fs::read_dir(self.accounts.directory().join("skills")) {
            Ok(files) => files,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(skills),
            Err(e) => return Err(e),
        };
        for file in files {
            let path = file?.path();
            let name = path.file_stem().and_then(|name| name.to_str());
            if let Some(name) = name
                && path.extension().is_some_and(|kind| kind == "md")
            {
                skills.insert(name.to_owned(), fs::read_to_string(&path)?);
            }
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
                    for model in providers::agent_models(account) {
                        providers::add(registry, account, &model.id, None)?;
                    }
                } else {
                    for (_, model) in syzygy_harness::claude_code::delegation::MODELS {
                        providers::add(registry, account, model, None)?;
                    }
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
                for (_, model) in syzygy_harness::claude_code::delegation::MODELS {
                    providers::add(registry, &account, model, None)?;
                }
            }
            let delegate = agent.delegate(&name, most, self.interactive)?;
            wanted.extend_from_slice(delegate.delegates());
            registry.delegates.insert(name, delegate);
        }
        Ok(())
    }
}
