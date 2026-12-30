//! A configurable coding agent for hosts that supply tools and a profile.
use runtime::engine::configuration::*;
use std::sync::Arc;

pub fn capabilities() -> CapabilitySet {
    use Capability::*;
    CapabilitySet::new([
        Capability::Shell,
        ReadFiles,
        WriteFiles,
        Search,
        ViewImages,
        OperatorInput,
    ])
}

pub fn coding(model: String, name: Option<String>) -> AgentConfig {
    Arc::new(spec(model, name)).default_config()
}

/// Compose a coding agent with host defaults before choosing its initial settings.
pub fn spec(model: String, name: Option<String>) -> AgentSpec {
    AgentSpec {
        name: name.clone().unwrap_or_else(|| "coding".into()),
        description: "Work in the operator's workspace".into(),
        instructions: Instructions::OnHarness(String::new()),
        input: InputKind::Conversation,
        completion: None,
        contract: serde_json::Value::Null,
        model: ModelSetting::Any {
            default: model,
            requires: Requirements {
                tool_calling: true,
                ..Default::default()
            },
            overrides: Default::default(),
        },
        compaction: Setting::parameter(summaries()),
        permissions: Setting::parameter(PermissionMode::Ask),
        capabilities: Setting::parameter(capabilities()),
        application_tools: Setting::parameter(Default::default()),
        skills: Setting::parameter(Default::default()),
        delegates: Setting::parameter(vec![]),
        delegation_budget: Setting::parameter(0),
        hooks: vec![],
        metadata: serde_json::json!({"label":name}),
    }
}
/// Summarize a chat once its next request would no longer fit the model.
pub fn summaries() -> Compaction {
    Compaction::Summary {
        threshold: Setting::parameter(1.0),
    }
}

pub mod builtins;
