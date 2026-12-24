//! Which instructions and tools Codex gives each model.
//!
//! The rows are the models in the catalog Codex ships
//! (openai/codex rust-v0.179.0, `codex-rs/models-manager/models.json`,
//! Apache-2.0), and the files under `vendor` are their
//! `instructions_template`s. Two rows are Syzygy's own, for names the
//! catalog does not list: `gpt-5.6` and `gpt-6` stand for the rest of
//! their family. `gpt-daybreak-red-latest` is left out: its instructions
//! are gpt-5.6's without the last line break.

/// The instructions a model gets, and how it reaches its tools.
struct Shape {
    /// The profile variant. `tools` offers the tools themselves, and
    /// `code-mode` packages them behind `exec` and `wait`.
    variant: &'static str,
    instructions: &'static str,
}

/// gpt-5.5's instructions are the catalog's less one line about keeping a
/// checklist, which Codex takes out unless its `update_plan` tool is turned
/// on (`codex-rs/prompts/src/update_plan_instructions.rs`).
const GPT_5_5: Shape = Shape {
    variant: "tools",
    instructions: include_str!("vendor/gpt-5.5.md"),
};
const GPT_5_6: Shape = Shape {
    variant: "code-mode",
    instructions: include_str!("vendor/gpt-5.6.md"),
};
const GPT_6_SOL: Shape = Shape {
    variant: "code-mode/gpt-6-sol",
    instructions: include_str!("vendor/gpt-6-sol.md"),
};
const GPT_6_LUNA: Shape = Shape {
    variant: "code-mode/gpt-6-luna",
    instructions: include_str!("vendor/gpt-6-luna.md"),
};
const GPT_6_ASTRA: Shape = Shape {
    variant: "code-mode/gpt-6-astra",
    instructions: include_str!("vendor/gpt-6-astra.md"),
};
const GPT_6_1_SOL: Shape = Shape {
    variant: "code-mode/gpt-6.1-sol",
    instructions: include_str!("vendor/gpt-6.1-sol.md"),
};
const GPT_6_2: Shape = Shape {
    variant: "code-mode/gpt-6.2",
    instructions: include_str!("vendor/gpt-6.2.md"),
};
const GPT_6_3_ASTRA: Shape = Shape {
    variant: "code-mode/gpt-6.3-astra",
    instructions: include_str!("vendor/gpt-6.3-astra.md"),
};

const MODELS: &[(&str, &Shape)] = &[
    ("gpt-6.3-astra", &GPT_6_3_ASTRA),
    ("gpt-6.2-sol", &GPT_6_2),
    ("gpt-6.2-astra", &GPT_6_2),
    ("gpt-6-astra", &GPT_6_ASTRA),
    ("gpt-6.1-sol", &GPT_6_1_SOL),
    ("gpt-6.1-terra", &GPT_6_ASTRA),
    ("gpt-6-sol", &GPT_6_SOL),
    ("gpt-6-luna", &GPT_6_LUNA),
    ("gpt-5.6-sol", &GPT_5_6),
    ("gpt-5.6-terra", &GPT_5_6),
    ("gpt-5.6-luna", &GPT_5_6),
    ("gpt-daybreak-blue-latest", &GPT_5_6),
    ("codex-auto-review", &GPT_5_6),
    ("gpt-5.5", &GPT_5_5),
    // Syzygy's own.
    ("gpt-5.6", &GPT_5_6),
    ("gpt-6", &GPT_6_SOL),
];

/// The longest listed name `model` starts with, as Codex looks a model up:
/// by its whole name, then without its provider's namespace.
fn find(model: &str) -> Option<&'static Shape> {
    let longest = |name: &str| {
        MODELS
            .iter()
            .filter(|(listed, _)| name.starts_with(listed))
            .max_by_key(|(listed, _)| listed.len())
            .map(|(_, shape)| *shape)
    };
    longest(model).or_else(|| longest(model.rsplit('/').next()?))
}

/// The variant for `model`: gpt-5.5's for one Codex does not know.
pub fn variant(model: &str) -> &'static str {
    find(model).unwrap_or(&GPT_5_5).variant
}

/// The instructions of `variant`, sent as the first developer message.
pub fn instructions(variant: &str) -> &'static str {
    MODELS
        .iter()
        .map(|(_, shape)| *shape)
        .find(|shape| shape.variant == variant)
        .unwrap_or(&GPT_5_5)
        .instructions
}

/// The 5.6 family exposes only the two script entry points. Later
/// families place collaboration and operator actions alongside them.
pub(crate) fn script_only(variant: &str) -> bool {
    variant == GPT_5_6.variant
}

pub(crate) fn operator_messages(variant: &str) -> bool {
    variant == GPT_6_2.variant || variant == GPT_6_3_ASTRA.variant
}

/// Whether `variant` reaches its tools through `exec` and `wait`.
pub fn code_mode(variant: &str) -> bool {
    variant == GPT_5_6.variant || variant.starts_with("code-mode/")
}
