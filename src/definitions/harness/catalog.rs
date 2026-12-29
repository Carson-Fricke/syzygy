//! Model metadata and the default profile for each supported model family.
use runtime::{
    contracts::model::ServedModel,
    engine::configuration::{Family, ModelFacts},
};

pub fn claude_family() -> Family {
    Family::Named("Claude".into())
}

/// A model's facts and the harness it was made for, whichever provider
/// serves it.
pub fn family(model: &str) -> (Family, &'static str) {
    let id = model
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if id.starts_with("claude-") {
        (claude_family(), "claude-code")
    } else if id.starts_with("gpt-") || id.starts_with("codex-") {
        (Family::Named("Gpt".into()), "codex")
    } else if id.starts_with("deepseek-") {
        (Family::Named("DeepSeek".into()), "dsh")
    } else {
        (Family::Other(id), "plain")
    }
}

/// Resolve served model metadata into runtime facts.
pub fn model_facts(served: &ServedModel) -> ModelFacts {
    let (family, profile) = family(&served.id);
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

/// Stable profile policy available before a workspace or provider is opened.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProfileKind {
    Codex,
    ClaudeCode,
    Other,
}

pub fn kind(name: &str) -> ProfileKind {
    match name {
        "codex" => ProfileKind::Codex,
        "claude-code" => ProfileKind::ClaudeCode,
        _ => ProfileKind::Other,
    }
}
pub fn selected(pick: &runtime::engine::configuration::HarnessPick, model: &str) -> ProfileKind {
    use runtime::engine::configuration::HarnessPick;
    match pick {
        HarnessPick::Named(name) => kind(name),
        HarnessPick::ModelDefault => kind(family(model).1),
        HarnessPick::Plain => ProfileKind::Other,
    }
}
pub enum DelegateModels {
    Listed,
    Pinned(&'static [(&'static str, &'static str)]),
    Inherit,
}
pub struct Role {
    pub description: Option<String>,
    pub specialized: bool,
    pub read_only: bool,
    pub files_only: bool,
    pub workers: Option<u64>,
}
impl ProfileKind {
    pub fn supports_plan_mode(self) -> bool {
        self == Self::Codex
    }
    pub fn local_web(self) -> bool {
        self == Self::Codex
    }
    pub fn default_capability(self, cap: runtime::engine::configuration::Capability) -> bool {
        use runtime::engine::configuration::Capability::*;
        self != Self::ClaudeCode || !matches!(cap, OperatorInput | ViewImages)
    }
    pub fn delegate_models(self) -> DelegateModels {
        match self {
            Self::Codex => DelegateModels::Listed,
            Self::ClaudeCode => DelegateModels::Pinned(&crate::claude_code::delegation::MODELS),
            Self::Other => DelegateModels::Inherit,
        }
    }
    pub fn builtins(self, explicit_tools: bool) -> Vec<String> {
        match self {
            Self::Codex => vec!["worker".into()],
            Self::ClaudeCode if !explicit_tools => {
                let roles = crate::claude_code::delegation::builtins();
                let mut names = vec!["general-purpose".into()];
                names.extend(
                    roles
                        .keys()
                        .filter(|name| *name != "general-purpose")
                        .cloned(),
                );
                names.push("fork".into());
                names
            }
            _ => vec![],
        }
    }
    pub fn role(self, name: &str) -> Option<Role> {
        if !self.builtins(false).iter().any(|s| s == name) {
            return None;
        }
        let read_only = matches!(name, "Plan" | "Explore");
        let files_only = name == "statusline-setup";
        Some(Role {
            read_only,
            files_only,
            specialized: read_only || files_only,
            description: if self == Self::ClaudeCode {
                crate::claude_code::delegation::builtins()
                    .get(name)
                    .cloned()
            } else {
                None
            },
            workers: (self == Self::Codex).then_some(crate::codex::MAX_WORKERS as u64),
        })
    }
}
