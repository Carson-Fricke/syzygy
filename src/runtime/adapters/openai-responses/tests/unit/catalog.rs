use super::*;
use serde_json::json;

fn row(value: serde_json::Value) -> ServedModel {
    let entry: Entry = serde_json::from_value(value).unwrap();
    entry.completed().served()
}

#[test]
fn the_pinned_catalog_describes_each_codex_model() {
    let listed = listed();
    let ids: Vec<&str> = listed.iter().map(|model| model.id.as_str()).collect();
    assert!(ids.contains(&"gpt-6.3-astra"), "{ids:?}");
    assert!(ids.contains(&"gpt-6-sol"), "{ids:?}");
    for model in &listed {
        let efforts = &model.support.reasoning;
        assert!(!efforts.is_empty(), "{}", model.id);
        // Both change how the client works, which this app does not do.
        assert!(!efforts.iter().any(|e| e == "ultra" || e == "persistent"));
        let default = model.default_reasoning.as_ref().unwrap();
        assert!(efforts.contains(default), "{}", model.id);
        assert!(model.support.fast || !model.default_fast);
    }
    assert!(model("gpt-6-sol").default_fast);
    assert!(!model("gpt-5.5").default_fast);
}

#[test]
fn an_accounts_row_is_completed_from_the_pinned_catalog() {
    let pin = model("gpt-6.3-astra");
    let advertised = row(json!({"slug":"gpt-6.3-astra","supports_reasoning_effort_updates":true}));
    assert_eq!(advertised.support.incremental, [Increment::Instructions]);
    assert_eq!(row(json!({"slug": "gpt-6.3-astra"})), pin);
    let changed = row(json!({
        "slug": "gpt-6.3-astra",
        "default_reasoning_level": "medium",
        "service_tiers": [],
    }));
    assert_eq!(changed.default_reasoning.as_deref(), Some("medium"));
    assert!(!changed.support.fast);
    assert_eq!(changed.context_window, pin.context_window);
}

#[test]
fn an_account_that_names_its_tiers_decides_the_default_one() {
    let tiers = json!([{"id": "priority", "name": "Fast"}]);
    let model = row(json!({"slug": "gpt-6-sol", "service_tiers": tiers}));
    assert!(model.support.fast);
    assert!(!model.default_fast);
}

#[test]
fn an_unknown_model_gets_careful_defaults() {
    let model = model("gpt-99");
    assert_eq!(
        (model.id.as_str(), model.name.as_str()),
        ("gpt-99", "gpt-99")
    );
    assert_eq!(model.context_window, 272_000);
    assert_eq!(model.support.reasoning, ["low", "medium", "high"]);
    assert!(!model.support.fast);
    assert_eq!(model.support.incremental, [Increment::Instructions]);
}
