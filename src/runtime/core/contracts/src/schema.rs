//! Subschema positions in JSON Schema Draft 2020-12.
use serde_json::{Map, Value};

/// Keywords whose values map names to subschemas.
pub const MAP_KEYWORDS: [&str; 5] = [
    "$defs",
    "definitions",
    "properties",
    "patternProperties",
    "dependentSchemas",
];
/// Keywords whose value is one subschema.
pub const SINGLE_KEYWORDS: [&str; 11] = [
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
/// Keywords whose value lists subschemas.
pub const LIST_KEYWORDS: [&str; 4] = ["allOf", "anyOf", "oneOf", "prefixItems"];

pub fn children(node: &Map<String, Value>) -> impl Iterator<Item = &Value> {
    MAP_KEYWORDS
        .into_iter()
        .filter_map(|key| node.get(key)?.as_object())
        .flat_map(Map::values)
        .chain(SINGLE_KEYWORDS.into_iter().filter_map(|key| node.get(key)))
        .chain(
            LIST_KEYWORDS
                .into_iter()
                .filter_map(|key| node.get(key)?.as_array())
                .flatten(),
        )
}

/// Mutate schema nodes only. Defaults, examples and constants are data.
pub fn visit_mut<E>(
    schema: &mut Value,
    depth: usize,
    visit: &mut impl FnMut(&mut Map<String, Value>, usize) -> Result<(), E>,
) -> Result<(), E> {
    let Some(node) = schema.as_object_mut() else {
        return Ok(());
    };
    visit(node, depth)?;
    for key in MAP_KEYWORDS {
        if let Some(Value::Object(named)) = node.get_mut(key) {
            for sub in named.values_mut() {
                visit_mut(sub, depth + 1, visit)?;
            }
        }
    }
    for key in SINGLE_KEYWORDS {
        if let Some(sub) = node.get_mut(key) {
            visit_mut(sub, depth + 1, visit)?;
        }
    }
    for key in LIST_KEYWORDS {
        if let Some(Value::Array(items)) = node.get_mut(key) {
            for sub in items {
                visit_mut(sub, depth + 1, visit)?;
            }
        }
    }
    Ok(())
}
