//! Plain composition for hosts supplying their own instructions and tool catalog.
use std::sync::Arc;
use syzygy_runtime_engine::{HostError, ToolSet, configuration::*};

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
    let policy = syzygy_runtime_engine::ContextPolicy::for_model(model);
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
    fn tools(
        &self,
        _: Option<&AgentConfig>,
        _: &Variant,
        _: &CapabilitySet,
        _: &Support,
    ) -> Vec<NativeTool> {
        vec![]
    }
    fn context(
        &self,
        f: &Facts,
        changed: &[FactKind],
        _agent: &AgentConfig,
        _: &[PermissionMode],
    ) -> Vec<Block> {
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

pub use syzygy_runtime_engine::configuration::grants::Grant;

/// Bind the host's grants to Plain, retaining any per-model summary overrides.
pub fn resources(
    actor: String,
    config: AgentConfig,
    facts: Facts,
    tools: Arc<ToolSet>,
    grants: Vec<Grant>,
) -> Result<Resources, HostError> {
    Resources::from_grants(actor, config, facts, tools, grants, |summaries| {
        Arc::new(Plain { summaries })
    })
}
