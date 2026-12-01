use serde_json::json;
use syzygy_agent_config::AgentCatalog;

fn catalog_json() -> serde_json::Value {
    json!({
        "profiles": {
            "interactive":{"provider":"chatgpt","model":"model-a","reasoning_effort":"medium"},
            "research":{"provider":"openrouter","model":"vendor/model-b"}
        },
        "agents":{"primary":{"model_profile":"interactive"},"researcher":{"model_profile":"research"}}
    })
}

#[test]
fn role_and_explicit_profile_select_provider_model_and_settings_together() {
    let config = catalog_json();
    let catalog = AgentCatalog::from_json(&config.to_string(), "primary").unwrap();
    let primary = catalog.profile("primary", None).unwrap();
    assert_eq!(primary.provider, "chatgpt");
    assert_eq!(primary.reasoning_effort.as_deref(), Some("medium"));
    assert_eq!(catalog.profile("unknown-role", None).unwrap(), primary);
    let researcher = catalog.profile("researcher", None).unwrap();
    assert_eq!(researcher.model, "vendor/model-b");
    assert_eq!(researcher.provider, "openrouter");
    assert_eq!(
        catalog.profile("primary", Some("research")).unwrap(),
        researcher
    );
    assert!(catalog.profile("researcher", Some("missing")).is_err());
    for (key, invalid) in [
        ("agents", json!({"secondary":{"model_profile":"missing"}})),
        ("agents", json!({"":{"model_profile":"research"}})),
        (
            "profiles",
            json!({"interactive":{"provider":"  ","model":"model-a"}}),
        ),
        (
            "profiles",
            json!({"interactive":{"provider":"chatgpt","model":""}}),
        ),
        (
            "profiles",
            json!({"":{"provider":"chatgpt","model":"model-a"}}),
        ),
    ] {
        let mut bad = config.clone();
        bad[key] = invalid;
        assert!(AgentCatalog::from_json(&bad.to_string(), "primary").is_err());
    }
}

#[test]
fn the_host_names_the_agent_that_serves_unmapped_roles() {
    let encoded = catalog_json().to_string();
    let research_first = AgentCatalog::from_json(&encoded, "researcher").unwrap();
    assert_eq!(
        research_first.profile_id_for("unknown-role", None).unwrap(),
        "research"
    );
    assert_eq!(
        research_first.profile_id_for("primary", None).unwrap(),
        "interactive"
    );
    let unmapped_default = AgentCatalog::from_json(&encoded, "lead").unwrap();
    assert_eq!(
        unmapped_default.profile_id_for("researcher", None).unwrap(),
        "research"
    );
    assert!(
        unmapped_default
            .profile_id_for("unknown-role", None)
            .is_err()
    );
    assert!(AgentCatalog::from_json(&encoded, " ").is_err());
}
