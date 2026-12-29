//! Project an argument contract onto the object root required by Messages.
//! The original contract remains authoritative for local dispatch.
use serde_json::{Map, Value, json};
use syzygy_provider_projection::schema::lift_shared_properties;
use syzygy_runtime_contracts::{model::ProviderError, schema::children};

/// Moving a root branch changes its JSON pointer. A reference to a definition
/// outside the moved branch is safe. Never send a dangling reference.
fn references_branch(schema: &Value, keyword: &str) -> bool {
    let Some(node) = schema.as_object() else {
        return false;
    };
    ["$ref", "$dynamicRef", "$recursiveRef"].iter().any(|key| {
        node.get(*key)
            .and_then(Value::as_str)
            .is_some_and(|reference| {
                let Some((_, fragment)) = reference.split_once('#') else {
                    return false;
                };
                fragment.contains('%')
                    || fragment.strip_prefix('/').and_then(|p| p.split('/').next()) == Some(keyword)
            })
    }) || children(node).any(|child| references_branch(child, keyword))
}

pub(super) fn input(name: &str, schema: &Value) -> Result<Value, ProviderError> {
    let invalid = |why: &str| ProviderError::invalid(format!("tool {name}: {why}"));
    let mut root = schema
        .as_object()
        .cloned()
        .ok_or_else(|| invalid("expected an argument schema"))?;
    if root.get("type").is_some_and(|t| t != "object") {
        return Err(invalid("arguments must be an object"));
    }
    let mut constraints = Map::new();
    for key in ["oneOf", "anyOf", "allOf"] {
        if !root.contains_key(key) {
            continue;
        }
        if references_branch(schema, key) {
            return Err(invalid("cannot move referenced root argument alternatives"));
        }
        let branches = root[key]
            .as_array()
            .filter(|a| !a.is_empty())
            .ok_or_else(|| invalid("empty or invalid argument alternatives"))?;
        if branches
            .iter()
            .any(|b| b.get("type").is_some_and(|t| t != "object"))
        {
            return Err(invalid("expected object argument alternatives"));
        }
        if root.len() == 1
            && branches.len() == 1
            && branches[0].is_object()
            && !branches[0].as_object().unwrap().keys().any(|k| {
                matches!(
                    k.as_str(),
                    "oneOf" | "anyOf" | "allOf" | "if" | "then" | "else"
                )
            })
        {
            root = branches[0].as_object().unwrap().clone();
        } else {
            if key != "allOf"
                && !root.contains_key("additionalProperties")
                && !root.contains_key("unevaluatedProperties")
            {
                lift_shared_properties(&mut root, key);
            }
            constraints.insert(key.into(), root.remove(key).unwrap());
        }
    }
    if !constraints.is_empty() {
        // Keep the alternatives together, including cross-property requirements.
        if ["if", "then", "else"].iter().any(|k| root.contains_key(*k)) {
            return Err(invalid(
                "cannot combine root alternatives with a root conditional",
            ));
        }
        root.insert("if".into(), json!({}));
        root.insert("then".into(), Value::Object(constraints));
    }
    root.insert("type".into(), "object".into());
    Ok(Value::Object(root))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn references_do_not_silently_change_target() {
        let invalid = json!({"oneOf":[{"type":"object"},{"$ref":"#/oneOf/0"}]});
        assert!(
            input("lookup", &invalid)
                .unwrap_err()
                .message
                .contains("lookup")
        );
        let valid = json!({"$defs":{"args":{"type":"object"}},"anyOf":[{"$ref":"#/$defs/args"}]});
        let wire = input("lookup", &valid).unwrap();
        assert_eq!(wire["$defs"], valid["$defs"]);
        assert_eq!(wire["then"]["anyOf"], valid["anyOf"]);
    }

    #[test]
    fn wire_schema_preserves_object_alternatives() {
        for key in ["oneOf", "anyOf", "allOf"] {
            let schema = json!({(key):[{"type":"object","properties":{"a":{"const":"one"}}},{"type":"object","properties":{"a":{"const":"two"}}}]});
            let wire = input("test", &schema).unwrap();
            assert_eq!(wire["type"], "object");
            assert!(wire.get(key).is_none());
            assert_eq!(wire["then"][key], schema[key]);
        }
        assert!(
            input("nested_tool", &json!({"type":"array"}))
                .unwrap_err()
                .message
                .contains("nested_tool")
        );
    }
}
