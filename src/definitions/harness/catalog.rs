//! Model metadata and the default profile for each supported model family.
use runtime::{
    contracts::model::ServedModel,
    engine::configuration::{Family, ModelFacts},
};

/// A model's facts and the harness it was made for, whichever provider
/// serves it.
pub fn family(model: &str) -> (Family, &'static str) {
    let id = model
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if id.starts_with("claude-") {
        (Family::Claude, "claude-code")
    } else if id.starts_with("gpt-") || id.starts_with("codex-") {
        (Family::Gpt, "codex")
    } else if id.starts_with("deepseek-") {
        (Family::DeepSeek, "dsh")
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
