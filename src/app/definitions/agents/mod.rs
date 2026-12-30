//! Chat defaults, built-in delegates and settings for saved app agents.
pub mod software_factory;

use crate::tools::{GRANTS, Grant, application_tools, split};
use crate::workflows::LAUNCH;
use runtime::engine::configuration::*;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use syzygy_harness::catalog;
use syzygy_harness::profiles::web;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The agent a chat runs when none is named. It also stands in for an agent
/// the catalog does not have.
pub const DEFAULT_AGENT: &str = "primary";
pub const DEFAULT_PERMISSIONS: PermissionMode = PermissionMode::Autonomous;

/// Delegations an agent may make when it has delegates but names no budget.
const DELEGATIONS: u64 = 16;
/// The same for an agent that is itself a delegate. Its share comes out of
/// the budget of the agent that asked.
const PASSED_ON: u64 = 4;

pub const PERMISSIONS: [(PermissionMode, &str, &str); 4] = [
    (PermissionMode::ReadOnly, "read-only", "Read only"),
    (PermissionMode::Ask, "ask", "Ask"),
    (PermissionMode::AcceptEdits, "accept-edits", "Accept edits"),
    (PermissionMode::Autonomous, "autonomous", "Autonomous"),
];

pub fn permission_mode(id: &str) -> Result<PermissionMode> {
    let known = PERMISSIONS.into_iter().find(|(_, known, _)| *known == id);
    Ok(known.ok_or_else(|| format!("unknown permissions {id}"))?.0)
}

/// When a chat is summarized: `on` once it no longer fits, `off` for never,
/// or a share of the context window such as `80%`.
pub fn summaries(text: &str) -> Result<Compaction> {
    match text {
        "on" => return Ok(syzygy_coding_agent::summaries()),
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

pub fn harness(id: &str) -> HarnessPick {
    match id {
        "default" => HarnessPick::ModelDefault,
        id => HarnessPick::Named(id.into()),
    }
}

/// A harness's name as people write it.
pub fn harness_name(id: &str) -> &str {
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
pub struct Agent {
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
    pub wire_contract: Option<WireContract>,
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

fn delegate_input(spec: &mut AgentSpec, interactive: bool) {
    spec.input = if interactive {
        InputKind::Conversation
    } else {
        InputKind::OneShot
    };
    spec.completion = Some(CompletionMode::Text);
}

/// The spec records where delegates came from. Their active names follow
/// the selected harness, which can change independently of the saved agent.
pub fn uses_builtins(config: &AgentConfig) -> bool {
    config.spec().metadata.get("builtin_delegates").is_some()
}

pub fn refresh_delegates(config: AgentConfig) -> Result<AgentConfig> {
    let spec = config.spec();
    if !uses_builtins(&config) || matches!(spec.delegates, Setting::Fixed(_)) {
        return Ok(config);
    }
    let profile = catalog::selected(&config.values()?.harness, config.model());
    let delegates = profile.builtins(spec.metadata["explicit_tools"] == true);
    if delegates == config.delegates() {
        return Ok(config);
    }
    let mut next = if &delegates == spec.delegates.initial() {
        config.reset(Field::Delegates)?
    } else {
        config.with_delegates(delegates)?
    };
    // A primary starting on a harness with no roles has no initial budget.
    // Explicitly disabled delegation never receives the built-in marker.
    if *spec.delegation_budget.initial() == 0 {
        next = if next.delegates().is_empty() {
            next.reset(Field::DelegationBudget)?
        } else {
            next.with_delegation_budget(DELEGATIONS)?
        };
    }
    Ok(next)
}

/// Built-ins inherit the current chat's grants. Codex workers may pass on
/// a decreasing share of the existing delegation budget.
pub fn builtin(
    parent: &AgentConfig,
    name: &str,
    most: PermissionMode,
    interactive: bool,
) -> Result<AgentConfig> {
    use Capability::*;
    let values = parent.values()?;
    let role = catalog::selected(&values.harness, parent.model())
        .role(name)
        .ok_or_else(|| format!("unknown built-in agent {name}"))?;
    let mut spec = parent.spec().clone();
    spec.name = name.into();
    spec.metadata = serde_json::json!({"label":name});
    delegate_input(&mut spec, interactive);
    // Reserve a subtree using the engine's existing delegation accounting.
    let budget = if let Some(workers) = role.workers {
        (parent.delegation_budget().saturating_sub(1) / workers).min(PASSED_ON)
    } else {
        0
    };
    let children = if budget > 0 {
        vec![name.to_string()]
    } else {
        vec![]
    };
    if !children.is_empty() {
        spec.metadata["builtin_delegates"] = serde_json::json!(&children);
    }
    spec.delegates = Setting::Fixed(children);
    spec.delegation_budget = Setting::Fixed(budget);
    let readonly = role.read_only;
    spec.application_tools = Setting::Fixed(if readonly || role.files_only {
        ToolSelection::default()
    } else {
        parent
            .application_tools()
            .iter()
            .filter(|t| *t != LAUNCH)
            .cloned()
            .collect()
    });
    let grants = values.capabilities.iter().filter(|c| match c {
        OperatorInput | SubAgents => false,
        _ if readonly => matches!(c, ReadFiles | Search),
        _ if role.files_only => matches!(c, ReadFiles | WriteFiles),
        _ => true,
    });
    spec.capabilities = Setting::Fixed(CapabilitySet::new(grants));
    spec.permissions = Setting::Fixed(if readonly {
        PermissionMode::ReadOnly
    } else {
        values.permissions.min(most)
    });
    if let Some(desc) = &role.description {
        spec.description = desc.clone();
        if role.specialized() {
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
    pub fn plain(provider: &str, model: &str) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            ..Self::default()
        }
    }

    /// Explicit tools replace the defaults, including the primary chat's workflow launcher.
    pub fn grants(&self, primary: bool) -> Result<Vec<Grant>> {
        let Some(tools) = &self.tools else {
            let defaults = syzygy_coding_agent::capabilities();
            let profile = catalog::kind(self.profile());
            return Ok(GRANTS
                .iter()
                .filter_map(|&(grant, _, _)| match grant {
                    Grant::Local(cap) if !profile.default_capability(cap) => None,
                    Grant::Local(cap) if defaults.contains(cap) => Some(grant),
                    Grant::Application(LAUNCH) if primary => Some(grant),
                    Grant::Application(web::SEARCH | web::FETCH) if profile.local_web() => {
                        Some(grant)
                    }
                    _ => None,
                })
                .collect());
        };
        let find = |name: &String| -> Result<Grant> {
            if name == "web-search" {
                return Ok(Grant::Application(web::SEARCH));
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

    fn profile(&self) -> &str {
        self.harness
            .as_deref()
            .filter(|name| *name != "default")
            .unwrap_or_else(|| syzygy_harness::catalog::family(&self.model).1)
    }

    /// The definition a chat runs. Each setting stays open to a choice in
    /// the chat, starting from the agent's own.
    pub fn definition(&self, name: Option<&str>) -> Result<AgentConfig> {
        configured(self.spec(name, name.is_none_or(|n| n == DEFAULT_AGENT))?)
    }

    pub(crate) fn phase(
        &self,
        name: &str,
        executor: bool,
        can_message: bool,
    ) -> Result<AgentConfig> {
        let mut spec = self.spec(Some(name), false)?;
        spec.completion = executor.then_some(runtime::engine::CompletionMode::Explicit);
        spec.input = runtime::engine::InputKind::Conversation;
        if can_message {
            let mut tools = spec.application_tools.initial().as_ref().clone();
            tools.push(crate::workflows::MESSAGE.into());
            spec.application_tools = Setting::parameter(ToolSelection::new(tools));
        }
        if !spec.metadata.is_object() {
            spec.metadata = serde_json::json!({});
        }
        spec.metadata["workflow_provider"] = self.provider.clone().into();
        configured(spec)
    }

    fn spec(&self, name: Option<&str>, primary: bool) -> Result<AgentSpec> {
        let mut spec = syzygy_coding_agent::spec(self.model.clone(), name.map(str::to_owned));
        let grants = self.grants(primary)?;
        spec.application_tools = Setting::parameter(application_tools(&grants));
        let (capabilities, provider_tools) = split(&grants);
        let model = ModelConfig {
            wire_contract: self.wire_contract.clone(),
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
        spec.permissions = Setting::parameter(
            self.permissions
                .as_deref()
                .map(permission_mode)
                .transpose()?
                .unwrap_or(DEFAULT_PERMISSIONS),
        );
        spec.instructions = if self.replace_prompt {
            Instructions::Own(self.instructions.clone())
        } else {
            Instructions::OnHarness(self.instructions.clone())
        };
        spec.capabilities = Setting::parameter(capabilities);
        spec.skills = Setting::parameter(self.skills.iter().cloned().collect());
        let mut delegates = self.delegates.clone();
        let profile = catalog::kind(self.profile());
        if delegates.is_empty() && self.delegation_budget != Some(0) && primary {
            delegates = profile.builtins(self.tools.is_some());
            spec.metadata["builtin_delegates"] = serde_json::json!(delegates);
            if self.tools.is_some() {
                spec.metadata["explicit_tools"] = true.into();
            }
        }
        spec.delegation_budget = Setting::parameter(match self.delegation_budget {
            Some(budget) => budget,
            None if delegates.is_empty() => 0,
            None => DELEGATIONS,
        });
        spec.delegates = Setting::parameter(delegates);
        Ok(spec)
    }

    /// The definition that runs one task for another agent. It asks the
    /// operator nothing and gets no more permission than `most`.
    pub fn delegate(
        &self,
        name: &str,
        most: PermissionMode,
        interactive: bool,
    ) -> Result<AgentConfig> {
        let mut spec = self.spec(Some(name), false)?;
        delegate_input(&mut spec, interactive);
        spec.permissions = Setting::Fixed((*spec.permissions.initial()).min(most));
        let capabilities = spec
            .capabilities
            .initial()
            .iter()
            .filter(|c| *c != Capability::OperatorInput);
        spec.capabilities = Setting::Fixed(CapabilitySet::new(capabilities));
        if self.delegation_budget.is_none() && !self.delegates.is_empty() {
            spec.delegation_budget = Setting::Fixed(PASSED_ON);
        }
        configured(spec)
    }
}

fn configured(spec: AgentSpec) -> Result<AgentConfig> {
    let config = Arc::new(spec).default_config();
    config.validate()?;
    Ok(config)
}
