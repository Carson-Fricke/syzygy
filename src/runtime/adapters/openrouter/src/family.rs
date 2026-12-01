//! Request changes some model families need on OpenRouter. A family is named
//! by the vendor part of the model id, as in `deepseek/deepseek-v4.1-flash`.

use serde_json::{Map, Number, Value};
use syzygy_runtime_contracts::model::ProviderError;

/// The deepest schema nesting a rewrite will walk.
const MAX_DEPTH: usize = 256;

/// Schema keywords whose values map names to subschemas.
const MAP_FIELDS: [&str; 5] = [
    "$defs",
    "definitions",
    "properties",
    "patternProperties",
    "dependentSchemas",
];
/// Schema keywords whose value is one subschema.
const SINGLE_FIELDS: [&str; 11] = [
    "items",
    "contains",
    "additionalProperties",
    "unevaluatedProperties",
    "unevaluatedItems",
    "propertyNames",
    "not",
    "if",
    "then",
    "else",
    "contentSchema",
];
/// Schema keywords whose value is a list of subschemas.
const LIST_FIELDS: [&str; 4] = ["allOf", "anyOf", "oneOf", "prefixItems"];

/// DeepSeek's validator rejects `\S` as a whole-string pattern. This accepts
/// the same strings: any text with at least one non-space character.
const NOT_BLANK: &str = r"^[\s\S]*\S[\s\S]*$";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Family {
    Generic,
    DeepSeek,
}

impl Family {
    pub(crate) fn of(model: &str) -> Self {
        let vendor = model.split('/').next().unwrap_or_default();
        if vendor.eq_ignore_ascii_case("deepseek") {
            Self::DeepSeek
        } else {
            Self::Generic
        }
    }

    /// A tool's parameter schema in a form this family accepts.
    pub(crate) fn parameters(self, schema: &Value) -> Result<Value, ProviderError> {
        let mut schema = schema.clone();
        if self == Self::DeepSeek {
            rewrite_patterns(&mut schema, 0)?;
            if let Value::Object(root) = &mut schema {
                lift_shared_properties(root);
            }
        }
        Ok(schema)
    }

    /// Complete an assistant message that replays no reasoning. DeepSeek
    /// expects every assistant message to carry `reasoning_content`.
    pub(crate) fn without_reasoning(self, message: &mut Map<String, Value>) {
        if self == Self::DeepSeek {
            message.insert("reasoning_content".into(), "".into());
        }
    }
}

/// Replace the `\S` pattern in this schema and every subschema.
fn rewrite_patterns(schema: &mut Value, depth: usize) -> Result<(), ProviderError> {
    let Value::Object(schema) = schema else {
        return Ok(());
    };
    if depth >= MAX_DEPTH {
        return Err(ProviderError::invalid("a tool schema nests too deeply"));
    }
    if schema.get("pattern").and_then(Value::as_str) == Some(r"\S") {
        schema.insert("pattern".into(), NOT_BLANK.into());
    }
    for field in MAP_FIELDS {
        if let Some(Value::Object(children)) = schema.get_mut(field) {
            for child in children.values_mut() {
                rewrite_patterns(child, depth + 1)?;
            }
        }
    }
    for field in SINGLE_FIELDS {
        if let Some(child) = schema.get_mut(field) {
            rewrite_patterns(child, depth + 1)?;
        }
    }
    for field in LIST_FIELDS {
        if let Some(Value::Array(children)) = schema.get_mut(field) {
            for child in children {
                rewrite_patterns(child, depth + 1)?;
            }
        }
    }
    Ok(())
}

/// Lift properties that every object branch of a root `oneOf` declares into
/// the root, so DeepSeek sees an object schema with properties. The `oneOf`
/// stays, keeping each branch's own requirements.
fn lift_shared_properties(root: &mut Map<String, Value>) {
    let branches = branch_properties(root.get("oneOf"));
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
fn explicit_type(schema: &Map<String, Value>) -> Map<String, Value> {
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

#[cfg(test)]
#[path = "../tests/unit/family.rs"]
mod tests;
