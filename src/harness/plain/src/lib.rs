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
            Role::UserNote,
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
        block(Role::UserNote, notice(n))
    }
}

struct ApplicationPolicy {
    actor: String,
    binding: ProviderBinding,
}
impl HostPolicy for ApplicationPolicy {
    fn check_actor(&self, actor: &str) -> Result<(), String> {
        if !actor.is_empty() && actor == self.actor {
            Ok(())
        } else {
            Err("invalid application actor".into())
        }
    }
    fn change(&self, _: &str, _: &AgentConfig, _: &AgentConfig) -> Result<(), String> {
        Err("application settings are fixed".into())
    }
    fn authorize(&self, _: &AgentConfig, r: &Resolved) -> Result<(), String> {
        if r.binding == self.binding {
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
        let actor = conversation
            .metadata
            .get("actor")
            .cloned()
            .unwrap_or_else(|| conversation.id.clone());
        let binding = model.provider.binding(&model.profile);
        let id = binding.model_id.clone();
        let provider = binding.provider.clone();
        let reasoning = model
            .options
            .reasoning_effort
            .clone()
            .into_iter()
            .collect::<Vec<_>>();
        let mut registry = Registries {
            plain: Plain.id(),
            ..Default::default()
        };
        registry.harnesses.register(Arc::new(Plain))?;
        registry.models.insert(
            id.clone(),
            ModelFacts {
                model: id.clone(),
                family: Family::Other(provider.clone()),
                default_harness: Plain.id(),
                context_window: 0,
                output_limit: model.options.max_output_tokens.unwrap_or_default() as u32,
                reasoning: reasoning.clone(),
            },
        );
        registry.accounts.push(Account {
            provider: provider.clone(),
            fingerprint: binding.account.clone(),
        });
        registry.bound.insert(
            (provider.clone(), binding.account.clone()),
            vec![ProviderModel {
                model: id.clone(),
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
            }],
        );
        registry.tool_calling.insert((provider.clone(), id.clone()));
        let mut names = vec![];
        for tool in tools.registered() {
            let name = tool.declaration.name().to_string();
            if matches!(tool.declaration, Declaration::Freeform { .. }) {
                if !model.provider.capabilities().custom_tools {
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
        let relation = syzygy_runtime_engine::AgentBinding::of(conversation);
        let config = Arc::new(AgentSpec {
            name: relation
                .as_ref()
                .map_or_else(|| conversation.id.clone(), |r| r.agent.spec().name.clone()),
            description: String::new(),
            input: relation
                .as_ref()
                .map_or(InputKind::Conversation, |r| r.agent.spec().input),
            completion: None,
            contract: relation
                .as_ref()
                .map(|r| r.agent.spec().contract.clone())
                .unwrap_or_default(),
            instructions: Instructions::Own(model.options.instructions.clone().unwrap_or_default()),
            model: ModelSetting::Fixed {
                model: id,
                config: ModelConfig {
                    provider: ProviderPick::Named(provider).into(),
                    harness: HarnessPick::Plain.into(),
                    reasoning: model
                        .options
                        .reasoning_effort
                        .clone()
                        .unwrap_or_default()
                        .into(),
                    provider_tools: vec![].into(),
                },
            },
            permissions: PermissionMode::ReadOnly.into(),
            compaction: Compaction::None.into(),
            capabilities: CapabilitySet::new(registry.system.keys().copied()).into(),
            application_tools: ToolSelection::new(names).into(),
            skills: SkillSelection::default().into(),
            delegates: vec![].into(),
            delegation_budget: 0.into(),
            hooks: vec![],
            metadata: relation
                .map(|r| r.agent.spec().metadata.clone())
                .unwrap_or_else(|| serde_json::json!({})),
        })
        .default_config();
        Ok(Registration {
            config,
            registry,
            policy: Arc::new(ApplicationPolicy {
                actor: actor.clone(),
                binding,
            }),
            actor,
            model,
        })
    }
}
