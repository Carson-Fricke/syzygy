//! Shared schema projections. Adapters select the transformations they need.
use serde_json::{Map, Number, Value};
/// Lift properties that every object branch of a root `oneOf` declares into
/// the root, so DeepSeek sees an object schema with properties. The `oneOf`
/// stays, keeping each branch's own requirements.
pub fn lift_shared_properties(root: &mut Map<String, Value>, keyword: &str) {
    let branches = branch_properties(root.get(keyword));
    let Some(first) = branches.first() else {
        return;
    };
    let mut properties = match root.get("properties") {
        Some(Value::Object(declared)) => declared.clone(),
        _ => Map::new(),
    };
    let mut shared: Vec<&String> = first
        .keys()
        .filter(|name| {
            branches[1..]
                .iter()
                .all(|branch| branch.contains_key(*name))
        })
        .filter(|name| !properties.contains_key(*name))
        .collect();
    shared.sort();
    for name in shared {
        if let Some(property) = merged_property(&branches, name) {
            properties.insert(name.clone(), property);
        }
    }
    root.insert("type".into(), "object".into());
    root.insert("properties".into(), Value::Object(properties));
}

/// Each branch's properties, when every branch is an object schema with
/// properties. Otherwise none.
fn branch_properties(alternatives: Option<&Value>) -> Vec<Map<String, Value>> {
    let Some(Value::Array(alternatives)) = alternatives else {
        return Vec::new();
    };
    let mut branches = Vec::new();
    for branch in alternatives {
        match (branch.get("type"), branch.get("properties")) {
            (Some(Value::String(kind)), Some(Value::Object(properties))) if kind == "object" => {
                branches.push(properties.clone());
            }
            _ => return Vec::new(),
        }
    }
    branches
}

/// One property as all branches declare it: their schema when they agree,
/// otherwise `anyOf` the branch schemas, typed when they share one type.
fn merged_property(branches: &[Map<String, Value>], name: &str) -> Option<Value> {
    let mut schemas = Vec::new();
    for branch in branches {
        let Some(Value::Object(schema)) = branch.get(name) else {
            return None;
        };
        schemas.push(explicit_type(schema));
    }
    let first = &schemas[0];
    if schemas[1..].iter().all(|schema| schema == first) {
        return Some(Value::Object(first.clone()));
    }
    let kind = first.get("type").and_then(Value::as_str).map(str::to_owned);
    let shared_kind = kind.filter(|kind| {
        schemas[1..]
            .iter()
            .all(|schema| schema.get("type").and_then(Value::as_str) == Some(kind))
    });
    let mut combined = Map::new();
    combined.insert(
        "anyOf".into(),
        Value::Array(schemas.into_iter().map(Value::Object).collect()),
    );
    if let Some(kind) = shared_kind {
        combined.insert("type".into(), kind.into());
    }
    Some(Value::Object(combined))
}

/// A property schema with the type its `const` implies, when it names none.
pub fn explicit_type(schema: &Map<String, Value>) -> Map<String, Value> {
    let mut schema = schema.clone();
    if !schema.contains_key("type") {
        let kind = match schema.get("const") {
            Some(Value::String(_)) => Some("string"),
            Some(Value::Bool(_)) => Some("boolean"),
            Some(Value::Number(number)) if is_integer(number) => Some("integer"),
            Some(Value::Null) => Some("null"),
            _ => None,
        };
        if let Some(kind) = kind {
            schema.insert("type".into(), kind.into());
        }
    }
    schema
}

/// Whether a JSON number was written as an integer, however large.
fn is_integer(number: &Number) -> bool {
    number.is_i64() || number.is_u64() || !number.to_string().contains(['.', 'e', 'E'])
}
