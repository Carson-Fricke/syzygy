//! Fixed single-model grants for scripted and loopback tests.
use std::sync::Arc;
use syzygy_runtime_engine::{
    Compaction, Conversation, HostError, Model, ToolSet, configuration::Resources,
};

pub fn resources(
    conversation: &Conversation,
    model: Model,
    tools: Arc<ToolSet>,
    summary: Option<Compaction>,
) -> Result<Resources, HostError> {
    resources_with_usage(conversation, model, tools, summary, true)
}

pub fn resources_with_usage(
    conversation: &Conversation,
    model: Model,
    tools: Arc<ToolSet>,
    summary: Option<Compaction>,
    usage_notices: bool,
) -> Result<Resources, HostError> {
    let binding = cfg::ProviderBinding {
        provider: (&model.profile).into(),
        account: model.provider.connection().into(),
        model_id: model.provider.model_id().unwrap_or(&model.profile).into(),
    };
    let key = model.profile.clone();
    let mut names = vec![];
    let mut capabilities = vec![];
    for t in tools.registered() {
        if matches!(t.declaration, cfg::Declaration::Freeform { .. }) {
            capabilities.push(if t.operation == syzygy_runtime_engine::Operation::Write {
                cfg::Capability::WriteFiles
            } else {
                cfg::Capability::Shell
            });
        } else {
            names.push(t.declaration.name().to_owned());
        }
    }
    let effort = model.options.reasoning_effort.clone().unwrap_or_default();
    let mut levels = model.provider.support().reasoning;
    if !effort.is_empty() && !levels.contains(&effort) {
        levels.push(effort.clone());
    }
    let assignment = syzygy_runtime_engine::Agent::assignment(conversation);
    let config = Arc::new(cfg::AgentSpec {
        name: assignment
            .as_ref()
            .map_or_else(|| conversation.id.clone(), |a| a.config.spec().name.clone()),
        description: String::new(),
        input: assignment
            .as_ref()
            .map_or(cfg::InputKind::Conversation, |a| a.config.spec().input),
        contract: Default::default(),
        completion: None,
        metadata: Default::default(),
        model: cfg::ModelSetting::Fixed {
            model: key.clone(),
            config: cfg::ModelConfig {
                provider: cfg::ProviderPick::Named(binding.provider.clone()).into(),
                harness: cfg::HarnessPick::Plain.into(),
                reasoning: cfg::Setting::parameter(effort.clone()),
                provider_tools: vec![].into(),
                ..Default::default()
            },
        },
        instructions: cfg::Instructions::Own(
            model.options.instructions.clone().unwrap_or_default(),
        ),
        application_tools: cfg::Setting::parameter(cfg::ToolSelection::new(names)),
        permissions: cfg::PermissionMode::ReadOnly.into(),
        compaction: cfg::Setting::parameter(if summary.is_some() {
            cfg::Compaction::Summary {
                threshold: 1.0.into(),
            }
        } else {
            cfg::Compaction::None
        }),
        capabilities: cfg::CapabilitySet::new(capabilities).into(),
        skills: cfg::SkillSelection::default().into(),
        delegates: vec![].into(),
        hooks: vec![],
        delegation_budget: 0.into(),
    })
    .default_config();
    let facts = cfg::Facts {
        workspace: Default::default(),
        platform: String::new(),
        shell: String::new(),
        timezone: String::new(),
        date: Default::default(),
        git: false,
        permissions: cfg::PermissionMode::ReadOnly,
    };
    Resources::from_grants(
        conversation.id.clone(),
        config,
        facts,
        tools,
        vec![cfg::grants::Grant {
            binding,
            key,
            model,
            summary,
            reasoning: levels,
        }],
        |summaries| {
            Arc::new(Scripted {
                summaries,
                usage_notices,
            })
        },
    )
}

use syzygy_runtime_engine::configuration as cfg;

/// Scripted requests observe the engine's events without installing any product profile.
struct Scripted {
    summaries: std::collections::BTreeMap<cfg::ModelRef, Compaction>,
    usage_notices: bool,
}
impl cfg::Profile for Scripted {
    fn usage_notices(&self) -> bool {
        self.usage_notices
    }
    fn id(&self) -> String {
        "scripted".into()
    }
    fn version(&self) -> &str {
        "test"
    }
    fn variant(&self, _: &cfg::ModelFacts) -> String {
        self.id()
    }
    fn needs(&self, _: &cfg::Variant) -> cfg::WireNeeds {
        Default::default()
    }
    fn prompt(&self, _: &cfg::Variant) -> Option<cfg::Block> {
        None
    }
    fn context(
        &self,
        _: &cfg::Facts,
        _: &[cfg::FactKind],
        _: &cfg::AgentConfig,
        _: &[cfg::PermissionMode],
    ) -> Vec<cfg::Block> {
        vec![]
    }
    fn tools(
        &self,
        _: Option<&cfg::AgentConfig>,
        _: &cfg::Variant,
        _: &cfg::CapabilitySet,
        _: &cfg::Support,
    ) -> Vec<cfg::NativeTool> {
        vec![]
    }
    fn notice(&self, notice: &cfg::Notice) -> cfg::Block {
        cfg::Block {
            role: cfg::Role::Instruction,
            text: format!("{notice:?}"),
        }
    }
    fn summary(&self, m: &cfg::ModelFacts) -> Option<Compaction> {
        self.summaries.get(&m.model).cloned()
    }
}
