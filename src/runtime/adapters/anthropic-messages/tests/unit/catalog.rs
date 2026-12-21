use super::*;
use serde_json::json;

fn efforts(model: &ServedModel) -> Vec<&str> {
    model.support.reasoning.iter().map(String::as_str).collect()
}

#[test]
fn known_models_have_their_documented_settings() {
    let opus = model("claude-opus-5-6");
    assert_eq!(opus.name, "Claude Opus 5.6");
    assert_eq!(
        (opus.context_window, opus.output_limit),
        (1_000_000, 128_000)
    );
    assert_eq!(opus.default_reasoning.as_deref(), Some("medium"));
    assert_eq!(efforts(&opus), EFFORTS);
    assert!(!opus.support.fast);
    assert_eq!(
        opus.support.incremental,
        [Increment::Reasoning, Increment::Instructions]
    );

    assert!(model("claude-opus-5-5").support.fast);
    let older = model("claude-opus-4-6");
    assert_eq!(efforts(&older), ["low", "medium", "high", "max"]);
    assert_eq!(older.support.incremental, [Increment::Instructions]);
}

#[test]
fn an_accounts_list_decides_limits_and_efforts() {
    let mut row = json!({
        "id": "claude-opus-5-5-20260801",
        "display_name": "Claude Opus 5.5",
        "max_input_tokens": 500_000,
        "max_tokens": 64_000,
        "capabilities": {
            "thinking": {"types": {"adaptive": {"supported": true}}},
            "effort": {
                "low": {"supported": true},
                "high": {"supported": true},
                "max": {"supported": false},
            },
            "image_input": {"supported": true},
            "pdf_input": {"supported": false},
        },
    });
    let listed_model = listed(&row).unwrap();
    assert_eq!(listed_model.name, "Claude Opus 5.5");
    assert_eq!(
        (listed_model.context_window, listed_model.output_limit),
        (500_000, 64_000)
    );
    assert_eq!(efforts(&listed_model), ["low", "high"]);
    assert_eq!(listed_model.support.media, [MediaKind::Image]);

    row["capabilities"]["thinking"]["types"]["adaptive"]["supported"] = false.into();
    assert!(listed(&row).is_none());
}

#[test]
fn a_default_the_account_lacks_is_not_requested() {
    let row = json!({
        "id": "claude-opus-5-6",
        "capabilities": {
            "thinking": {"types": {"adaptive": {"supported": true}}},
            "effort": {"high": {"supported": true}},
        },
    });
    assert_eq!(listed(&row).unwrap().default_reasoning, None);
}

#[test]
fn names_leave_out_the_release_date() {
    assert_eq!(name("claude-haiku-4-5-20251001"), "Claude Haiku 4.5");
}
