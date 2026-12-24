//! Each model in the catalog Codex rust-v0.179.0 ships gets the instructions
//! and tools Codex gives it (`fixtures/codex-rust-v0.179.0/models.json`).

mod support;

use runtime::{
    contracts::model::Support,
    engine::configuration::{Capability, CapabilitySet, Declaration, ModelFacts, Profile, Role},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

/// Codex's fallback instructions, for a model it does not know.
const FALLBACK: &str = "You are a coding agent running in the Codex CLI";

fn catalog() -> Value {
    serde_json::from_str(include_str!("fixtures/codex-rust-v0.179.0/models.json")).unwrap()
}

fn sha256(text: &str) -> String {
    format!("{:x}", Sha256::digest(text))
}

fn variant(profile: &dyn Profile, model: &str) -> String {
    let facts: ModelFacts = serde_json::from_value(json!({
        "model": model,
        "family": "Gpt",
        "default_harness": "codex",
        "context_window": 1,
        "output_limit": 1,
        "reasoning": [],
    }))
    .unwrap();
    profile.variant(&facts)
}

fn instructions(profile: &dyn Profile, model: &str) -> String {
    let block = profile.prompt(&variant(profile, model)).unwrap();
    assert_eq!(block.role, Role::BasePrompt);
    block.text
}

#[test]
fn captured_openings_use_the_selected_models_instructions() {
    let dir = tempdir().unwrap();
    let registries = support::registries(dir.path());
    let profile = registries.harnesses.get("codex").unwrap();
    let openings: Value =
        serde_json::from_str(include_str!("fixtures/codex-0.180.0-alpha.5/openings.json")).unwrap();
    for (model, reference) in openings.as_object().unwrap() {
        let prompt = instructions(profile, model).replace("\r\n", "\n");
        assert_eq!(
            sha256(prompt.trim()),
            reference["instructions_sha256"],
            "{model}"
        );
    }
}

#[test]
fn current_app_server_model_and_compaction_prompts() {
    let dir = tempdir().unwrap();
    let registries = support::registries(dir.path());
    let profile = registries.harnesses.get("codex").unwrap();
    assert_eq!(profile.version(), "0.180.0-alpha.5");
    for fixture in [
        include_str!("fixtures/codex-0.180.0-alpha.5/gpt-5.5.json"),
        include_str!("fixtures/codex-0.180.0-alpha.5/gpt-6.3-astra.json"),
    ] {
        let trace: Vec<Value> = serde_json::from_str(fixture).unwrap();
        let model = trace[0]["model"].as_str().unwrap();
        let first = trace[0]["input"].as_array().unwrap();
        let developer = first
            .iter()
            .find(|i| i["type"] == "message" && i["role"] == "developer")
            .unwrap();
        let text = |i: &Value| {
            i["content"][0]["text"]
                .as_str()
                .unwrap()
                .replace("\r\n", "\n")
        };
        assert_eq!(
            sha256(instructions(profile, model).trim()),
            sha256(text(developer).trim()),
            "{model}"
        );
        let summary = trace[trace.len() - 2]["input"]
            .as_array()
            .unwrap()
            .last()
            .unwrap();
        assert_eq!(
            text(summary).trim(),
            include_str!("../src/codex/vendor/summary.md").trim()
        );
        let resumed = trace.last().unwrap()["input"].as_array().unwrap();
        assert_eq!(
            text(&resumed[resumed.len() - 2]),
            format!("{}Done.", include_str!("../src/codex/vendor/handoff.md"))
        );
    }
}

#[test]
fn every_catalog_model_gets_its_own_instructions_and_tool_mode() {
    let dir = tempdir().unwrap();
    let registries = support::registries(dir.path());
    let codex = registries.harnesses.get("codex").unwrap();
    let catalog = catalog();
    let mut checked = Vec::new();
    for model in catalog["models"].as_array().unwrap() {
        let slug = model["slug"].as_str().unwrap();
        let expected = match slug {
            "gpt-6.3-astra" => "code-mode/gpt-6.3-astra",
            "gpt-6.2-sol" | "gpt-6.2-astra" => "code-mode/gpt-6.2",
            "gpt-6-astra" | "gpt-6.1-terra" => "code-mode/gpt-6-astra",
            "gpt-6.1-sol" => "code-mode/gpt-6.1-sol",
            "gpt-6-sol" => "code-mode/gpt-6-sol",
            "gpt-6-luna" => "code-mode/gpt-6-luna",
            "gpt-5.6-sol"
            | "gpt-5.6-terra"
            | "gpt-5.6-luna"
            | "gpt-daybreak-blue-latest"
            | "codex-auto-review" => "code-mode",
            "gpt-5.5" => "tools",
            // Hidden, and its instructions are a file of their own.
            "gpt-daybreak-red-latest" => continue,
            other => panic!("{other} is not covered"),
        };
        for name in [slug.to_owned(), format!("openai/{slug}")] {
            assert_eq!(variant(codex, &name), expected, "{name}");
        }
        let code_only = model["tool_mode"] == "code_mode_only";
        assert_eq!(expected != "tools", code_only, "{slug}");
        if slug != "gpt-5.5" {
            let text = instructions(codex, slug);
            assert_eq!(sha256(&text), model["instructions_sha256"], "{slug}");
        }
        checked.push(slug);
    }
    assert_eq!(checked.len(), 14);
}

/// Codex takes gpt-5.5's checklist line out while its `update_plan` tool is
/// off, which it is by default. The rest is the catalog's text.
#[test]
fn gpt_5_5_reads_the_catalogs_text_less_its_checklist_line() {
    let dir = tempdir().unwrap();
    let registries = support::registries(dir.path());
    let text = instructions(registries.harnesses.get("codex").unwrap(), "gpt-5.5");
    let catalog = catalog();
    let removed = catalog["gpt_5_5_line_removed_by_codex"][0]
        .as_str()
        .unwrap();
    assert!(removed.starts_with("- If you create a checklist or task list,"));
    let model = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["slug"] == "gpt-5.5")
        .unwrap();
    let whole = text.match_indices('\n').any(|(end, _)| {
        let (before, after) = text.split_at(end + 1);
        sha256(&format!("{before}{removed}\n{after}")) == model["instructions_sha256"]
    });
    assert!(whole);
}

#[test]
fn an_unlisted_model_gets_its_familys_shape() {
    let dir = tempdir().unwrap();
    let registries = support::registries(dir.path());
    let codex = registries.harnesses.get("codex").unwrap();
    for (model, expected) in [
        // The longest listed name a longer one starts with.
        ("gpt-6.3-astra-2026-12-01", "code-mode/gpt-6.3-astra"),
        ("gpt-6-luna-preview", "code-mode/gpt-6-luna"),
        ("proxy/openai/gpt-6.2-sol", "code-mode/gpt-6.2"),
        // Families whose member is not listed.
        ("gpt-5.6", "code-mode"),
        ("gpt-5.6-nova", "code-mode"),
        ("gpt-6", "code-mode/gpt-6-sol"),
        ("gpt-6.1", "code-mode/gpt-6-sol"),
        ("gpt-6.4-sol", "code-mode/gpt-6-sol"),
        // Models Codex does not know.
        ("gpt-5.5-pro", "tools"),
        ("gpt-5.4", "tools"),
        ("o9", "tools"),
        ("", "tools"),
    ] {
        assert_eq!(variant(codex, model), expected, "{model}");
        let text = instructions(codex, model);
        assert!(!text.starts_with(FALLBACK), "{model}");
        assert_eq!(
            text.starts_with("You are Codex, an agent based on GPT-6"),
            model.contains("gpt-6"),
            "{model}"
        );
    }
}

/// The capture of a model named `gpt-5.6`, which the catalog lacks, shows
/// Codex's fallback instructions. No model here gets them.
#[test]
fn the_gpt_5_6_capture_holds_codexs_fallback_instructions() {
    let capture: Value =
        serde_json::from_str(include_str!("fixtures/codex-rust-v0.179.0/gpt-5.6.json")).unwrap();
    let text = capture["input"][0]["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with(FALLBACK));
}

#[test]
fn each_variant_offers_the_tools_its_model_calls() {
    let dir = tempdir().unwrap();
    let registries = support::registries(dir.path());
    let codex = registries.harnesses.get("codex").unwrap();
    let granted = CapabilitySet::new([
        Capability::Shell,
        Capability::WriteFiles,
        Capability::ViewImages,
        Capability::OperatorInput,
    ]);
    let support = Support {
        freeform_tools: true,
        ..Support::basic()
    };
    let tools = |variant: &str| {
        let tools = codex.tools(&variant.into(), &granted, &support);
        tools
            .into_iter()
            .map(|tool| tool.declaration)
            .collect::<Vec<_>>()
    };
    let names = |tools: &[Declaration]| {
        tools
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect::<Vec<_>>()
    };
    let direct = tools("tools");
    let nested = tools("code-mode");
    let expected = [
        "exec_command",
        "write_stdin",
        "apply_patch",
        "view_image",
        "request_user_input",
    ];
    assert_eq!(names(&direct), expected);
    assert_eq!(
        names(&nested),
        [
            "exec_command",
            "write_stdin",
            "apply_patch",
            "view_image",
            "list_mcp_resources",
            "list_mcp_resource_templates",
            "read_mcp_resource",
            "clock__curr_time",
            "goals__get_goal",
            "goals__create_goal",
            "goals__update_goal",
            "request_user_input_async",
            "sleep"
        ]
    );
    let latest = tools("code-mode/gpt-6.3-astra");
    assert!(names(&latest).contains(&"send_message_to_user_async".into()));
    assert_eq!(
        nested,
        latest
            .into_iter()
            .filter(|tool| tool.name() != "send_message_to_user_async")
            .collect::<Vec<_>>()
    );

    let schema = |tools: &[Declaration], name: &str| {
        tools
            .iter()
            .find_map(|tool| match tool {
                Declaration::Function {
                    name: own, schema, ..
                } if own == name => Some(schema.clone()),
                _ => None,
            })
            .unwrap()
    };
    // Codex's `ShellToolContext` words the budget by who reads the output.
    for name in ["exec_command", "write_stdin"] {
        let budget =
            |tools| schema(tools, name)["properties"]["max_output_tokens"]["description"].clone();
        assert_eq!(
            budget(&direct),
            "Output token budget. Defaults to 10000 tokens; larger requests may be capped by policy."
        );
        assert_eq!(
            budget(&nested),
            "Output token budget. If omitted, return all captured output up to policy limits."
        );
    }
    // No model in the pinned catalog is offered `detail`.
    for tools in [&direct, &nested] {
        assert!(schema(tools, "view_image")["properties"]["detail"].is_null());
    }
    let Some(Declaration::Function { description, .. }) = nested
        .iter()
        .find(|d| d.name() == "request_user_input_async")
    else {
        panic!("request_user_input is a function");
    };
    assert!(!description.contains("Plan mode"), "{description}");
}
