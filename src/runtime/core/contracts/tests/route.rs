use serde_json::json;
use syzygy_runtime_contracts::model::{AgentRoute, ProviderBinding, WireContract};

fn destination() -> ProviderBinding {
    ProviderBinding {
        provider: "custom".into(),
        account: "account".into(),
        model_id: "model".into(),
    }
}

#[test]
fn legacy_routes_keep_the_first_binding_and_only_accept_the_original_revision() {
    let binding = destination();
    let first = WireContract::new("test", 1);
    let next = WireContract::new("test", 2);
    let mut other = binding.clone();
    other.account = "different".into();
    for (key, value, text) in [
        ("header", json!("task"), "secret"),
        ("payload_start", json!(4), "tasksecret"),
    ] {
        let mut data = json!({"agent_route":{"author":"a","recipient":"b",(key):value}});
        AgentRoute::bind_legacy(&mut data, &binding);
        AgentRoute::bind_legacy(&mut data, &other);
        let route = AgentRoute::read(&data).unwrap();
        assert!(route.encrypted());
        assert_eq!(route.split(text), Some(("task", "secret")));
        assert!(route.matches(&binding, None));
        assert!(route.matches(&binding, Some(&first)));
        assert!(!route.matches(&binding, Some(&next)));
        assert!(!route.matches(&other, Some(&first)));
    }
}

#[test]
fn explicit_contracts_including_null_are_distinct_from_absent_contracts() {
    let binding = destination();
    let first = WireContract::new("test", 1);
    let data = AgentRoute::task("a", "b", "task".into(), Some((&binding, None)));
    let route = AgentRoute::read(&data).unwrap();
    assert!(route.matches(&binding, None));
    assert!(!route.matches(&binding, Some(&first)));
    let original = AgentRoute::task("a", "b", "task".into(), Some((&binding, Some(&first))));
    let route = AgentRoute::read(&original).unwrap();
    assert!(route.matches(&binding, Some(&first)));
    assert!(!route.matches(&binding, Some(&WireContract::new("different", 1))));
    for field in ["account", "model_id", "provider"] {
        let mut changed = json!(binding);
        changed[field] = "other".into();
        assert!(!route.matches(&serde_json::from_value(changed).unwrap(), Some(&first)));
    }
    let plain = AgentRoute::task("a", "b", "task".into(), None);
    assert!(!AgentRoute::read(&plain).unwrap().encrypted());
}

#[test]
fn incomplete_modern_assignments_cannot_inherit_an_account() {
    for record in [
        json!({"assignment":"encrypted","header":"task"}),
        json!({"assignment":null,"header":"task"}),
        json!({"contract":null,"header":"task"}),
        json!({"binding":null,"assignment":"plaintext"}),
        json!(false),
    ] {
        let mut data = json!({"agent_route":record});
        if let Some(route) = data["agent_route"].as_object_mut() {
            route.insert("author".into(), "a".into());
            route.insert("recipient".into(), "b".into());
        }
        let before = data.clone();
        AgentRoute::bind_legacy(&mut data, &destination());
        let route = AgentRoute::read(&data).unwrap();
        assert_eq!(data, before);
        assert!(route.encrypted());
        assert!(!route.matches(&destination(), None));
    }
    let data = json!({"agent_route":{"payload_start":1}});
    let route = AgentRoute::read(&data).unwrap();
    assert!(route.split("\u{2603}").is_none());
    assert!(route.endpoints().is_none());
}
