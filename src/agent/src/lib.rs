//! Syzygy's coding agent and local host policy.
use runtime::{contracts::model::ServedModel, engine::configuration::*};
use std::{path::PathBuf, sync::Arc};
use syzygy_harness::process::Interpreter;
pub use syzygy_harness::{
    Approval, Approve,
    process::LocalShell,
    profiles::{Local, Plain},
};

pub struct Operator;
impl HostPolicy for Operator {
    fn change(&self, actor: &str, _: &AgentConfig, _: &AgentConfig) -> Result<(), String> {
        if actor == "operator" {
            Ok(())
        } else {
            Err("only the operator may change coding settings".into())
        }
    }
    fn replace(&self, actor: &str, _: &AgentConfig, _: &AgentConfig) -> Result<(), String> {
        self.check_actor(actor)
    }
    fn check_actor(&self, actor: &str) -> Result<(), String> {
        if actor == "operator" {
            Ok(())
        } else {
            Err("operator identity required".into())
        }
    }
    fn authorize(&self, _: &AgentConfig, _: &Resolved) -> Result<(), String> {
        Ok(())
    }
}
pub fn facts(workspace: PathBuf, permissions: PermissionMode) -> Facts {
    Facts {
        git: workspace.ancestors().any(|dir| dir.join(".git").exists()),
        workspace,
        permissions,
        shell: Interpreter::user().name(),
        platform: std::env::consts::OS.into(),
        date: chrono::Local::now().date_naive(),
        timezone: iana_time_zone::get_timezone().unwrap_or_else(|_| "Etc/UTC".into()),
    }
}
pub fn coding(model: String, name: Option<String>) -> AgentConfig {
    use Capability::*;
    Arc::new(AgentSpec {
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
        capabilities: Setting::parameter(CapabilitySet::new([
            Capability::Shell,
            ReadFiles,
            WriteFiles,
            Search,
            ViewImages,
            OperatorInput,
        ])),
        application_tools: Setting::parameter(Default::default()),
        skills: Setting::parameter(Default::default()),
        delegates: Setting::parameter(vec![]),
        delegation_budget: Setting::parameter(0),
        hooks: vec![],
        metadata: serde_json::json!({"label":name}),
    })
    .default_config()
}
/// Summarize a chat once its next request would no longer fit the model.
pub fn summaries() -> Compaction {
    Compaction::Summary {
        threshold: Setting::parameter(1.0),
    }
}
/// A model's facts and the harness it was made for, whichever provider
/// serves it.
pub fn catalog(served: &ServedModel) -> ModelFacts {
    let id = served
        .id
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let (family, profile) = if id.starts_with("claude-") {
        (Family::Claude, "claude-code")
    } else if id.starts_with("gpt-") || id.starts_with("codex-") {
        (Family::Gpt, "codex")
    } else if id.starts_with("deepseek-") {
        (Family::DeepSeek, "dsh")
    } else {
        (Family::Other(id), "plain")
    };
    ModelFacts {
        model: served.id.clone(),
        family,
        default_harness: profile.into(),
        context_window: served.context_window,
        max_context_window: served.max_context_window,
        output_limit: served.output_limit,
        reasoning: served.support.reasoning.clone(),
        default_reasoning: served.default_reasoning.clone(),
        default_fast: served.default_fast,
    }
}
