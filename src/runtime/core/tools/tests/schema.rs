//! Argument schemas word every violation as FCA's Python implementation did,
//! and refuse the schemas FCA refused. `fca_wording.json` is FCA's own output;
//! `capture_fca_wording.py` regenerates it from an FCA checkout.

use std::sync::Arc;

use serde_json::{Value, json};
use syzygy_tool_dispatch::{ArgumentSchema, SchemaError, Violation, render_violations};

fn fixture() -> Value {
    serde_json::from_str(include_str!("fca_wording.json")).unwrap()
}

/// Schemas and values are stored as JSON text so number spellings survive.
fn parsed(text: &Value) -> Value {
    serde_json::from_str(text.as_str().unwrap()).unwrap()
}

#[test]
fn violations_are_worded_as_fca_worded_them() {
    let mut mismatches = Vec::new();
    for case in fixture()["violations"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let schema = ArgumentSchema::compile(&parsed(&case["schema"]))
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        let base = case["base"].as_str().unwrap_or_default();
        let found = schema.violations(&parsed(&case["value"]), base);
        let expected: Vec<_> = case["violations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|miss| Violation {
                path: miss["path"].as_str().unwrap().into(),
                message: miss["message"].as_str().unwrap().into(),
            })
            .collect();
        if found != expected {
            mismatches.push(format!(
                "{name}\n  found:    {found:?}\n  expected: {expected:?}"
            ));
        } else {
            assert_eq!(render_violations(&found), case["rendered"], "{name}");
        }
    }
    assert!(mismatches.is_empty(), "\n{}", mismatches.join("\n"));
}

#[test]
fn schemas_are_refused_for_the_reasons_fca_gave() {
    for case in fixture()["schemas"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let outcome = ArgumentSchema::compile(&parsed(&case["schema"]));
        let expected = &case["outcome"];
        let matches = match &outcome {
            Ok(_) => expected.is_null(),
            Err(SchemaError::MetaSchema(_)) => expected["error"] == "meta_schema",
            Err(SchemaError::Unresolvable(_)) => expected["error"] == "unresolvable",
            Err(SchemaError::Refused(message)) => {
                expected["error"] == "invalid" && expected["message"] == message.as_str()
            }
        };
        assert!(matches, "{name}: {:?}, FCA: {expected}", outcome.err());
    }
}

#[test]
fn equal_schemas_share_one_compilation() {
    let first = ArgumentSchema::cached(&json!({"type": "object", "required": ["a"]})).unwrap();
    let reordered = ArgumentSchema::cached(&json!({"required": ["a"], "type": "object"})).unwrap();
    assert!(Arc::ptr_eq(&first, &reordered));
    let other = ArgumentSchema::cached(&json!({"type": "object"})).unwrap();
    assert!(!Arc::ptr_eq(&first, &other));
    assert!(ArgumentSchema::cached(&json!({"$ref": "#/missing"})).is_err());
}

#[test]
fn a_violation_renders_with_its_path() {
    let whole = Violation {
        path: String::new(),
        message: "expected object; received null".into(),
    };
    let field = Violation {
        path: "a[0]".into(),
        message: "required property is missing".into(),
    };
    assert_eq!(
        render_violations(&[whole, field]),
        "expected object; received null; a[0]: required property is missing"
    );
}
