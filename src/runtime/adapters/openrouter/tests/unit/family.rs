//! DeepSeek request changes, ported from FCA's DeepSeek family adapter.

use super::*;
use serde_json::json;
use syzygy_provider_projection::schema::explicit_type;

#[test]
fn the_vendor_part_of_the_model_id_names_the_family() {
    assert_eq!(Family::of("deepseek/deepseek-v4.1-flash"), Family::DeepSeek);
    assert_eq!(Family::of("DeepSeek/deepseek-r2"), Family::DeepSeek);
    assert_eq!(Family::of("deepseek-chat"), Family::Generic);
    assert_eq!(Family::of("openai/gpt-5.4"), Family::Generic);
}

#[test]
fn deepseek_schemas_lose_the_blank_pattern_at_every_depth() {
    let schema = json!({
        "type": "object",
        "pattern": r"\S",
        "properties": {
            "name": {"type": "string", "pattern": r"\S"},
            "tags": {"type": "array", "items": {"type": "string", "pattern": r"\S"}},
            "code": {"type": "string", "pattern": "^[A-Z]+$"}
        },
        "$defs": {"note": {"anyOf": [{"type": "string", "pattern": r"\S"}, {"type": "null"}]}}
    });
    assert_eq!(Family::Generic.parameters(&schema).unwrap(), schema);
    let rewritten = Family::DeepSeek.parameters(&schema).unwrap();
    assert_eq!(rewritten["pattern"], NOT_BLANK);
    assert_eq!(rewritten["properties"]["name"]["pattern"], NOT_BLANK);
    assert_eq!(
        rewritten["properties"]["tags"]["items"]["pattern"],
        NOT_BLANK
    );
    assert_eq!(rewritten["properties"]["code"]["pattern"], "^[A-Z]+$");
    assert_eq!(rewritten["$defs"]["note"]["anyOf"][0]["pattern"], NOT_BLANK);
    assert_eq!(
        rewritten["$defs"]["note"]["anyOf"][1],
        json!({"type": "null"})
    );
}

#[test]
fn deepseek_lifts_the_properties_every_object_branch_declares() {
    let schema = json!({
        "oneOf": [
            {"type": "object", "required": ["action", "path"], "properties": {
                "action": {"const": "read"},
                "path": {"type": "string", "pattern": r"\S"}
            }},
            {"type": "object", "required": ["action", "path", "text"], "properties": {
                "path": {"type": "string", "pattern": r"\S"},
                "text": {"type": "string"},
                "action": {"const": "write"}
            }}
        ]
    });
    let lifted = Family::DeepSeek.parameters(&schema).unwrap();
    let path = json!({"type": "string", "pattern": NOT_BLANK});
    let expected = json!({
        "oneOf": [
            {"type": "object", "required": ["action", "path"], "properties": {
                "action": {"const": "read"},
                "path": path
            }},
            {"type": "object", "required": ["action", "path", "text"], "properties": {
                "path": path,
                "text": {"type": "string"},
                "action": {"const": "write"}
            }}
        ],
        "type": "object",
        "properties": {
            "action": {
                "anyOf": [
                    {"const": "read", "type": "string"},
                    {"const": "write", "type": "string"}
                ],
                "type": "string"
            },
            "path": path
        }
    });
    // Key order is part of the request bytes, so compare the encodings.
    assert_eq!(lifted.to_string(), expected.to_string());
}

#[test]
fn declared_properties_stay_and_mixed_branches_are_left_alone() {
    let declared = json!({
        "properties": {"path": {"description": "kept"}},
        "oneOf": [
            {"type": "object", "properties": {"path": {"type": "string"}, "limit": {"const": 3}}},
            {"type": "object", "properties": {"path": {"type": "string"}, "limit": {"const": true}}}
        ]
    });
    let lifted = Family::DeepSeek.parameters(&declared).unwrap();
    assert_eq!(lifted["properties"]["path"], json!({"description": "kept"}));
    assert_eq!(
        lifted["properties"]["limit"],
        json!({"anyOf": [
            {"const": 3, "type": "integer"},
            {"const": true, "type": "boolean"}
        ]})
    );

    let mixed = json!({"oneOf": [
        {"type": "object", "properties": {"path": {"type": "string"}}},
        {"type": "string"}
    ]});
    assert_eq!(Family::DeepSeek.parameters(&mixed).unwrap(), mixed);
}

#[test]
fn const_values_imply_their_json_type() {
    let typed = |constant: Value| {
        let schema = json!({"const": constant});
        explicit_type(schema.as_object().unwrap())
            .get("type")
            .cloned()
    };
    assert_eq!(typed(json!("a")), Some(json!("string")));
    assert_eq!(typed(json!(false)), Some(json!("boolean")));
    assert_eq!(typed(json!(7)), Some(json!("integer")));
    assert_eq!(
        typed(serde_json::from_str("123456789012345678901234567890").unwrap()),
        Some(json!("integer"))
    );
    assert_eq!(typed(json!(null)), Some(json!("null")));
    assert_eq!(typed(json!(1.5)), None);
    assert_eq!(typed(json!([1])), None);
    let declared = json!({"const": 1, "type": "number"});
    assert_eq!(
        explicit_type(declared.as_object().unwrap())["type"],
        "number"
    );
}

#[test]
fn only_deepseek_adds_empty_reasoning_content() {
    let mut message = Map::new();
    Family::Generic.without_reasoning(&mut message);
    assert!(message.is_empty());
    Family::DeepSeek.without_reasoning(&mut message);
    assert_eq!(Value::Object(message), json!({"reasoning_content": ""}));
}

#[test]
fn absurdly_nested_schemas_are_refused() {
    let mut schema = json!({"type": "string"});
    for _ in 0..MAX_DEPTH {
        schema = json!({"type": "array", "items": schema});
    }
    assert!(Family::Generic.parameters(&schema).is_ok());
    let error = Family::DeepSeek.parameters(&schema).unwrap_err();
    assert_eq!(
        error.kind,
        syzygy_runtime_contracts::model::ErrorKind::Invalid
    );
}
