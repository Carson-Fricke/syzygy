//! Request changes some model families need on OpenRouter. A family is named
//! by the vendor part of the model id, as in `deepseek/deepseek-v4.1-flash`.

use serde_json::{Map, Value};
use syzygy_provider_projection::schema::lift_shared_properties;
use syzygy_runtime_contracts::model::ProviderError;

/// The deepest schema nesting a rewrite will walk.
const MAX_DEPTH: usize = 256;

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
            syzygy_runtime_contracts::schema::visit_mut(&mut schema, 0, &mut rewrite_patterns)?;
            if let Value::Object(root) = &mut schema {
                lift_shared_properties(root, "oneOf");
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
fn rewrite_patterns(schema: &mut Map<String, Value>, depth: usize) -> Result<(), ProviderError> {
    if depth >= MAX_DEPTH {
        return Err(ProviderError::invalid("a tool schema nests too deeply"));
    }
    if schema.get("pattern").and_then(Value::as_str) == Some(r"\S") {
        schema.insert("pattern".into(), NOT_BLANK.into());
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/family.rs"]
mod tests;
