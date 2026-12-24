//! Plain composition for hosts supplying their own instructions and tool catalog.
use std::sync::Arc;
use syzygy_runtime_engine::{HostError, Model, ToolSet, configuration::*};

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
        Notice::InstructionsChanged { text } if text.is_empty() => {
            "The additional instructions given earlier in this conversation no longer apply.".into()
        }
        Notice::InstructionsChanged { text } => format!(
            "The additional instructions for this conversation changed. Follow these from now on, in place of the earlier ones:\n\n{text}"
        ),
    }
}
/// Append only the new local policy after a permission change. Earlier
/// environment, instructions and tool declarations remain in their places.
pub fn permission_update(facts: &Facts, changed: &[FactKind]) -> Option<Block> {
    (changed == [FactKind::Permissions]).then(|| {
        block(
            Role::Instruction,
            format!(
                "Local permissions changed. {}",
                permissions(facts.permissions)
            ),
        )
    })
}

pub fn permissions(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::ReadOnly => "Commands and edits are denied.",
        PermissionMode::Ask => "Commands and edits require approval.",
        PermissionMode::AcceptEdits => "Commands require approval. File edits are allowed.",
        PermissionMode::Autonomous => "Commands and edits are allowed without approval.",
    }
}

#[derive(Default)]
pub struct Plain {
    pub summaries: std::collections::BTreeMap<ModelRef, syzygy_runtime_engine::Compaction>,
}
/// A profile supplies the entire prompt, including the length guidance.
pub fn summary(model: &ModelFacts) -> syzygy_runtime_engine::Compaction {
    let mut policy = syzygy_runtime_engine::ContextPolicy::default();
    if model.context_window > 0 {
        policy.window_tokens = model.context_window as usize;
    }
    let window = policy.window_tokens;
    if model.output_limit > 0 {
        policy.output_tokens = model.output_limit as usize;
    }
    policy.output_tokens = policy.output_tokens.min(window / 3).max(1);
    policy.reserve_tokens = policy.reserve_tokens.min(window / 16);
    policy.summary_tokens = policy.summary_tokens.min(window / 12).max(1);
    policy.recent_tokens = policy.recent_tokens.min(window / 6);
    policy.evidence_tokens = policy.evidence_tokens.min(window / 16);
    syzygy_runtime_engine::Compaction {
        instructions: format!(
            "Summarize the conversation for continuation. Preserve decisions, constraints, completed actions and open work. Return the summary alone.\n\nKeep the summary under {} tokens.",
            policy.summary_tokens / 2
        ),
        policy,
    }
}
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
    fn context(&self, f: &Facts, changed: &[FactKind], _agent: &AgentConfig) -> Vec<Block> {
        if changed.is_empty() || f.workspace.as_os_str().is_empty() {
            return vec![];
        }
        if let Some(update) = permission_update(f, changed) {
            return vec![update];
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
    fn summary(&self, model: &ModelFacts) -> Option<syzygy_runtime_engine::Compaction> {
        Some(
            self.summaries
                .get(&model.model)
                .cloned()
                .unwrap_or_else(|| summary(model)),
        )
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

/// An authenticated model grant. The host supplies an explicit identity and
/// deployment limits for every entry in the author’s model list.
pub struct Grant {
    pub binding: ProviderBinding,
    pub key: ModelRef,
    pub model: Model,
    pub summary: Option<syzygy_runtime_engine::Compaction>,
    pub reasoning: Vec<String>,
}

pub fn resources(
    actor: String,
    config: AgentConfig,
    facts: Facts,
    tools: Arc<ToolSet>,
    grants: Vec<Grant>,
) -> Result<Resources, HostError> {
    let mut registry = Registries {
        namespace: Some(tools.clone()),
        ..Default::default()
    };
    let mut plain = Plain::default();
    let mut providers = std::collections::BTreeMap::new();
    let mut bindings = std::collections::BTreeMap::new();
    for Grant {
        binding,
        key,
        model,
        summary,
        reasoning,
    } in grants
    {
        let selected = config.model() == &key;
        let provider = binding.provider.clone();
        if model
            .provider
            .model_id()
            .is_some_and(|id| id != binding.model_id)
            || model.provider.connection() != binding.account
            || bindings.insert(key.clone(), binding.clone()).is_some()
        {
            return Err("inconsistent model grant".into());
        }
        let support = model.provider.support();
        let row = ProviderModel {
            model: key.clone(),
            id: binding.model_id.clone(),
            wire: model.provider.wire(),
            support: Support {
                reasoning: reasoning.clone(),
                ..support
            },
        };
        let context_window = summary
            .as_ref()
            .map_or(0, |s| s.policy.window_tokens as u32);
        if let Some(s) = summary {
            plain.summaries.insert(key.clone(), s);
        }
        registry.models.insert(
            key.clone(),
            ModelFacts {
                model: key,
                family: Family::Other(provider.clone()),
                default_harness: plain.id(),
                context_window,
                max_context_window: None,
                output_limit: model.options.max_output_tokens.unwrap_or_default(),
                reasoning,
                default_reasoning: None,
                default_fast: false,
            },
        );
        let account = Account {
            provider: provider.clone(),
            fingerprint: binding.account.clone(),
        };
        if !registry.accounts.contains(&account) {
            registry.accounts.push(account);
        }
        if !registry.providers.contains_key(&provider) {
            registry.providers.insert(
                provider.clone(),
                ProviderSpec {
                    id: provider.clone(),
                    endpoint: "session:/".parse()?,
                    auth: AuthKind::Session,
                    models: ModelSource::Listed(vec![]),
                },
            );
        }
        let ModelSource::Listed(rows) = &mut registry.providers.get_mut(&provider).unwrap().models
        else {
            unreachable!()
        };
        rows.push(row);
        registry
            .tool_calling
            .insert((provider, binding.model_id.clone()));
        // Two named profiles can use the same account and wire model with
        // different output limits. Bind the selected profile independent of order.
        if selected {
            providers.insert(binding, model);
        } else {
            providers.entry(binding).or_insert(model);
        }
    }
    registry.plain = plain.id();
    registry.harnesses.register(Arc::new(plain))?;
    for tool in tools.registered() {
        let name = tool.declaration.name().to_owned();
        if matches!(tool.declaration, Declaration::Freeform { .. }) {
            let capability = match tool.operation {
                syzygy_runtime_engine::Operation::Write => Capability::WriteFiles,
                syzygy_runtime_engine::Operation::Execute => Capability::Shell,
                _ => return Err("unsupported freeform operation".into()),
            };
            registry.system.entry(capability).or_default().push(tool);
        } else if registry.tools.insert(name, tool).is_some() {
            return Err("duplicate tool".into());
        }
    }
    Ok(Resources {
        actor: actor.clone(),
        registry: Arc::new(registry),
        policy: Arc::new(ApplicationPolicy { actor, bindings }),
        config,
        facts,
        providers,
    })
}
