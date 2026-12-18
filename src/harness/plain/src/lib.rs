//! Plain composition for hosts supplying their own instructions and tool catalog.
use std::sync::Arc;
use syzygy_runtime_engine::{Conversation, HostError, Model, ToolSet, configuration::*};

pub fn block(role: Role, text: impl Into<String>) -> Block {
    Block {
        role,
        text: text.into(),
    }
}
pub fn notice(n: &Notice) -> String {
    match n {
        Notice::JobEnded {
            job,
            status,
            output,
        } => format!(
            "Job {job} {}. {}",
            status.as_str(),
            output
                .as_ref()
                .map_or(String::new(), |p| format!("Output: {}", p.display()))
        ),
        Notice::ToolsChanged { from, to } => {
            format!("Available tools changed from {from} to {to}. Use the current declarations.")
        }
    }
}
pub fn permissions(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::ReadOnly => "Commands and edits are denied.",
        PermissionMode::Ask => "Commands and edits require approval.",
        PermissionMode::AcceptEdits => "Commands require approval. File edits are allowed.",
        PermissionMode::Autonomous => "Commands and edits are allowed without approval.",
    }
}

pub struct Plain;
impl Profile for Plain {
    fn id(&self) -> String {
        "plain".into()
    }
    fn version(&self) -> &str {
        "1"
    }
    fn variant(&self, _: &ModelFacts) -> String {
        "plain".into()
    }
    fn needs(&self, _: &Variant) -> WireNeeds {
        WireNeeds::default()
    }
    fn prompt(&self, _: &Variant) -> Option<Block> {
        None
    }
    fn tools(&self, _: &Variant, _: &CapabilitySet, _: &Support) -> Vec<NativeTool> {
        vec![]
    }
    fn context(&self, f: &Facts, changed: &[FactKind]) -> Vec<Block> {
        if changed.is_empty() {
            return vec![];
        }
        vec![block(
            Role::Instruction,
            format!(
                "Workspace: {}\nShell: {}\nPlatform: {}\nDate: {} ({})\nGit: {}\n{}",
                f.workspace.display(),
                f.shell,
                f.platform,
                f.date,
                f.timezone,
                f.git,
                permissions(f.permissions)
            ),
        )]
    }
    fn notice(&self, n: &Notice) -> Block {
        block(Role::Instruction, notice(n))
    }
}

struct ApplicationPolicy {
    actor: String,
    bindings: std::collections::BTreeMap<String, ProviderBinding>,
}
impl HostPolicy for ApplicationPolicy {
    fn check_actor(&self, actor: &str) -> Result<(), String> {
        if !actor.is_empty() && actor == self.actor {
            Ok(())
        } else {
            Err("invalid application actor".into())
        }
    }
    fn change(&self, actor: &str, _: &AgentConfig, _: &AgentConfig) -> Result<(), String> {
        self.check_actor(actor)
    }
    fn authorize(&self, _: &AgentConfig, r: &Resolved) -> Result<(), String> {
        if self.bindings.get(&r.model) == Some(&r.binding) {
            Ok(())
        } else {
            Err("unregistered account".into())
        }
    }
}
impl Plain {
    /// Build a fixed application definition from the host's authorized catalog.
    /// A workflow may supply a different assignment and tool subset each epoch.
    pub fn register(
        conversation: &Conversation,
        model: Model,
        tools: &ToolSet,
    ) -> Result<Registration, HostError> {
        Self::sessions(conversation, vec![(None, model, 0)], tools, None, None)
    }

    /// Register all grants. A declared model is a catalog key, independent of the
    /// provider's wire model id. The engine selects the session after validation.
    pub fn sessions(
        conversation: &Conversation,
        rows: Vec<(Option<AgentConfig>, Model, u32)>,
        tools: &ToolSet,
        facts: Option<Facts>,
        recorded: Option<&AgentConfig>,
    ) -> Result<Registration, HostError> {
        let actor = conversation
            .metadata
            .get("actor")
            .cloned()
            .unwrap_or_else(|| conversation.id.clone());
        let mut registry = Registries {
            plain: Plain.id(),
            ..Default::default()
        };
        registry.harnesses.register(Arc::new(Plain))?;

        let mut bindings = std::collections::BTreeMap::new();
        let mut models = std::collections::BTreeMap::new();
        let mut options = std::collections::BTreeMap::new();
        let mut direct = None;
        let mut instructions = None;
        for (declared, model, window) in rows {
            let binding = model.provider.binding(&model.profile);
            let provider = binding.provider.clone();
            let id = binding.model_id.clone();
            let (key, settings) = if let Some(config) = declared {
                let ModelSetting::Fixed {
                    model: wire,
                    config: settings,
                } = &config.spec().model
                else {
                    return Err("catalog rows must describe one wire model".into());
                };
                if wire != &id
                    || settings.provider.value(None) != &ProviderPick::Named(provider.clone())
                {
                    return Err("declared session does not match the provider model".into());
                }
                (config.spec().name.clone(), settings.clone())
            } else {
                direct = Some(id.clone());
                (
                    id.clone(),
                    ModelConfig {
                        provider: ProviderPick::Named(provider.clone()).into(),
                        harness: HarnessPick::Plain.into(),
                        reasoning: model
                            .options
                            .reasoning_effort
                            .clone()
                            .unwrap_or_default()
                            .into(),
                        provider_tools: vec![].into(),
                    },
                )
            };
            if bindings.insert(key.clone(), binding.clone()).is_some() {
                return Err("duplicate model key".into());
            }
            let reasoning = Some(settings.reasoning.value(None).clone())
                .filter(|v| !v.is_empty())
                .into_iter()
                .collect::<Vec<_>>();
            options.insert(key.clone(), settings);
            let prompt = model.options.instructions.clone().unwrap_or_default();
            if instructions
                .replace(prompt.clone())
                .is_some_and(|s| s != prompt)
            {
                return Err("conflicting session instructions".into());
            }
            registry.models.insert(
                key.clone(),
                ModelFacts {
                    model: key.clone(),
                    family: Family::Other(provider.clone()),
                    default_harness: Plain.id(),
                    context_window: window,
                    output_limit: model.options.max_output_tokens.unwrap_or_default(),
                    reasoning: reasoning.clone(),
                },
            );
            if !registry
                .accounts
                .iter()
                .any(|a| a.provider == provider && a.fingerprint == binding.account)
            {
                registry.accounts.push(Account {
                    provider: provider.clone(),
                    fingerprint: binding.account.clone(),
                });
            }
            registry
                .bound
                .entry((provider.clone(), binding.account.clone()))
                .or_default()
                .push(ProviderModel {
                    model: key.clone(),
                    id: id.clone(),
                    wire: model.provider.wire(),
                    support: Support {
                        reasoning,
                        provider_tools: vec![],
                        freeform_tools: model.provider.capabilities().custom_tools,
                        provider_typed_tools: vec![],
                        media: vec![],
                        prompt: Placement::Instructions,
                        context_management: false,
                    },
                });
            registry.tool_calling.insert((provider.clone(), id.clone()));

            models.insert(key, model);
        }
        let mut names = vec![];
        for tool in tools.registered() {
            let name = tool.declaration.name().to_string();
            if matches!(tool.declaration, Declaration::Freeform { .. }) {
                if models
                    .values()
                    .any(|m| !m.provider.capabilities().custom_tools)
                {
                    return Err("pre-bound freeform tools require native provider support".into());
                }
                let capability = match tool.operation {
                    syzygy_runtime_engine::Operation::Write => Capability::WriteFiles,
                    syzygy_runtime_engine::Operation::Execute => Capability::Shell,
                    _ => return Err("unsupported freeform operation".into()),
                };
                registry.system.entry(capability).or_default().push(tool);
                continue;
            }
            names.push(name.clone());
            if registry.tools.insert(name.clone(), tool).is_some() {
                return Err(format!("duplicate application tool {name}").into());
            }
        }
        let config = if let Some(recorded) = recorded {
            recorded.clone()
        } else {
            let relation = syzygy_runtime_engine::Agent::assignment(conversation);

            let model = if let Some(id) = direct {
                if options.len() != 1 {
                    return Err("direct sessions require one account".into());
                }
                ModelSetting::Fixed {
                    config: options.remove(&id).expect("direct session"),
                    model: id,
                }
            } else {
                let default = relation
                    .as_ref()
                    .map(|r| r.config.model().clone())
                    .unwrap_or_else(|| "primary".to_string());
                if relation
                    .as_ref()
                    .is_some_and(|r| matches!(r.config.spec().model, ModelSetting::Fixed { .. }))
                {
                    let config = options
                        .remove(&default)
                        .ok_or("unregistered explicit model")?;
                    ModelSetting::Fixed {
                        model: default,
                        config,
                    }
                } else {
                    let default = if options.contains_key(&default) {
                        default
                    } else {
                        "primary".to_string()
                    };
                    ModelSetting::Listed { default, options }
                }
            };
            Arc::new(AgentSpec {
                name: relation
                    .as_ref()
                    .map_or_else(|| conversation.id.clone(), |r| r.config.spec().name.clone()),
                description: String::new(),
                input: relation
                    .as_ref()
                    .map_or(InputKind::Conversation, |r| r.config.spec().input),
                completion: None,
                contract: relation
                    .as_ref()
                    .map(|r| r.config.spec().contract.clone())
                    .unwrap_or_default(),
                instructions: Instructions::Own(instructions.unwrap_or_default()),
                model,
                permissions: PermissionMode::ReadOnly.into(),
                compaction: Compaction::None.into(),
                capabilities: CapabilitySet::new(registry.system.keys().copied()).into(),
                application_tools: Setting::parameter(ToolSelection::new(names)),
                skills: SkillSelection::default().into(),
                delegates: vec![].into(),
                delegation_budget: 0.into(),
                hooks: vec![],
                metadata: relation
                    .map(|r| r.config.spec().metadata.clone())
                    .unwrap_or_else(|| serde_json::json!({})),
            })
            .default_config()
        };
        Ok(Registration {
            models,
            facts,
            config,
            registry,
            policy: Arc::new(ApplicationPolicy {
                actor: actor.clone(),
                bindings,
            }),
            actor,
        })
    }
}
