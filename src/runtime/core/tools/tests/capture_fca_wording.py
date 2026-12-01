"""Record FCA's tool-argument diagnostics as golden cases for Syzygy.

FCA validated tool arguments with Python `jsonschema` and worded each
violation for the model. Syzygy's `ArgumentSchema` must say exactly the same
thing, so this script runs every case through FCA's own functions and writes
what they returned to `fca_wording.json`.

Run it from the root of an FCA checkout whose native extension still
validates with Python `jsonschema` (FCA before it adopted `ArgumentSchema`):

    uv run --extra dev python <syzygy>/src/runtime/core/tools/tests/capture_fca_wording.py

Schemas and values are kept as JSON text so number spellings such as `1.0`,
`1e+16` and `1e400` reach both implementations unchanged.
"""

import json
import pathlib
import sys

import jsonschema
from referencing.exceptions import Unresolvable
from thesis_runtime.tools import check_schema, render_violations, violations

LONG_ENUM = json.dumps([f"option-{index:03}" for index in range(60)])

# (name, schema, value, base path)
VIOLATIONS = [
    ("type_string", '{"type": "string"}', "5", None),
    ("type_list", '{"type": ["string", "number", "boolean"]}', "{}", None),
    ("type_integer_rejects_bool", '{"type": "integer"}', "true", None),
    ("type_integer_rejects_fraction", '{"type": "integer"}', "1.5", None),
    ("type_integer_accepts_whole_float", '{"type": "integer"}', "2.0", None),
    ("type_null", '{"type": "null"}', "0", None),
    ("type_array_received_null", '{"type": "array"}', "null", None),
    ("type_big_integer", '{"type": "string"}', "123456789012345678901234567890", None),
    (
        "required_nested",
        '{"type": "object", "required": ["model"], "properties": {"model": {"type": "object", "required": ["version", "name"]}}}',
        '{"model": {"name": "x"}}',
        None,
    ),
    ("required_several", '{"required": ["b", "a"]}', "{}", None),
    (
        "required_with_base",
        '{"properties": {"model": {"required": ["version"]}}}',
        '{"model": {}}',
        "hypothesis",
    ),
    (
        "additional_false",
        '{"properties": {"a": {}}, "additionalProperties": false}',
        '{"a": 1, "z": 2, "b": 3}',
        None,
    ),
    (
        "additional_false_with_patterns",
        '{"properties": {"a": {}}, "patternProperties": {"^x_": {}}, "additionalProperties": false}',
        '{"a": 1, "x_ok": 2, "y": 3}',
        None,
    ),
    (
        "additional_schema",
        '{"additionalProperties": {"type": "string"}}',
        '{"a": "x", "b": 2}',
        None,
    ),
    ("enum_strings", '{"enum": ["above", "equal"]}', '"below"', None),
    (
        "enum_mixed",
        '{"enum": [1, "two", null, true, {"k": [1.5]}]}',
        '{"z": 1, "a": [true, null, 2.5]}',
        None,
    ),
    ("enum_long_list", '{"enum": ' + LONG_ENUM + "}", '"nope"', None),
    ("enum_long_actual", '{"enum": ["a"]}', json.dumps("x" * 200), None),
    ("enum_bool_is_not_one", '{"enum": [1]}', "true", None),
    ("const_object_sorted", '{"const": {"b": 1, "a": [1, 2]}}', '{"a": [1, 2]}', None),
    ("const_string", '{"const": "fixed"}', '"other"', None),
    ("const_unicode", '{"const": "caf\\u00e9 \\u2713"}', '"cafe"', None),
    ("const_accepts_equal_float", '{"const": 1}', "1.0", None),
    ("const_received_bool", '{"const": false}', "true", None),
    ("const_received_null", '{"const": 1}', "null", None),
    ("const_received_float", '{"const": 1}', "2.5", None),
    ("const_received_large_float", '{"const": 1}', "1e300", None),
    ("max_length", '{"maxLength": 4000}', json.dumps("x" * 4001), None),
    ("min_length_code_points", '{"minLength": 3}', '"\\ud83d\\ude00\\u00e9"', None),
    (
        "max_length_nested",
        '{"type": "object", "properties": {"completion": {"type": "object", "properties": {"reason": {"maxLength": 4096}}}}}',
        json.dumps({"completion": {"reason": "x" * 5000}}),
        None,
    ),
    ("min_items_one", '{"minItems": 1}', "[]", None),
    ("min_items_two", '{"minItems": 2}', "[1]", None),
    ("max_items", '{"maxItems": 1}', "[1, 2, 3]", None),
    ("unique_items", '{"uniqueItems": true}', "[1, 2, 1]", None),
    (
        "items_through_ref",
        '{"$defs": {"bounded": {"type": "integer", "minimum": 1}}, "type": "object", "properties": {"items": {"type": "array", "items": {"$ref": "#/$defs/bounded"}}}}',
        '{"items": [0, 5, -2]}',
        None,
    ),
    ("prefix_items_then_none", '{"prefixItems": [{"type": "string"}], "items": false}', '["a", 1, 2]', None),
    ("contains_none", '{"contains": {"type": "string"}}', "[1, 2]", None),
    ("min_contains", '{"contains": {"type": "string"}, "minContains": 2}', '["a", 1]', None),
    ("max_contains", '{"contains": {"type": "string"}, "maxContains": 1}', '["a", "b"]', None),
    ("minimum_integer", '{"minimum": 1}', "0", None),
    ("maximum_float", '{"maximum": 0.1}', "0.30000000000000004", None),
    ("exclusive_minimum_exponent", '{"exclusiveMinimum": 1e16}', "1e15", None),
    ("exclusive_maximum", '{"exclusiveMaximum": 3}', "3", None),
    ("multiple_of", '{"multipleOf": 0.5}', "0.75", None),
    ("minimum_tiny", '{"minimum": 1.5e-7}', "1e-8", None),
    ("maximum_big_integer", '{"maximum": 10}', "123456789012345678901234567890", None),
    ("pattern", '{"pattern": "^[a-z]+$"}', '"INVALID"', None),
    ("pattern_escapes", '{"pattern": "^\\\\d+$"}', json.dumps("it's \"quoted\"\n"), None),
    ("pattern_long_value", '{"pattern": "^a$"}', json.dumps("b" * 300), None),
    ("repr_prefers_double_quotes", '{"const": "z"}', json.dumps("it's"), None),
    ("repr_escapes_unprintable", '{"const": "z"}', '"a\\u0001b\\u00a0c\\u200bd\\te\\\\f\\u007f"', None),
    ("repr_keeps_printable_unicode", '{"const": "z"}', '"\\u65e5\\u672c\\u8a9e \\u00e9"', None),
    ("repr_nested_quotes", '{"enum": [1]}', json.dumps({"q": ["it's", 'say "hi"', "both ' and \""]}), None),
    ("received_whole_float", '{"const": 1}', "2.0", None),
    ("schema_whole_float", '{"maximum": 1.0}', "2", None),
    ("min_items_one_as_float", '{"minItems": 1.0}', "[]", None),
    ("const_long_text", '{"const": ' + json.dumps("y" * 400) + "}", '"n"', None),
    ("negative_zero", '{"const": 1}', "-0", None),
    ("exponent_spellings", '{"enum": [1E2, 2.50, -0.0, 1e-5, 123456789.0, 1e22]}', "7", None),
    ("one_of_several_match", '{"oneOf": [{"type": "integer"}, {"minimum": 0}]}', "1", None),
    ("one_of_none_match", '{"oneOf": [{"type": "string"}, {"type": "boolean"}]}', "1", None),
    ("any_of_reports_branches", '{"anyOf": [{"type": "string", "maxLength": 2}, {"type": "integer"}]}', '"long"', None),
    ("any_of_duplicates_merge", '{"anyOf": [{"type": "string"}, {"type": "string", "minLength": 1}]}', "5", None),
    ("all_of", '{"allOf": [{"type": "integer"}, {"maximum": 2}]}', "3", None),
    ("not", '{"not": {"type": "string"}}', '"x"', None),
    (
        "if_then",
        '{"if": {"properties": {"kind": {"const": "a"}}}, "then": {"required": ["a"]}, "else": {"required": ["b"]}}',
        '{"kind": "a"}',
        None,
    ),
    (
        "if_else",
        '{"if": {"properties": {"kind": {"const": "a"}}}, "then": {"required": ["a"]}, "else": {"required": ["b"]}}',
        '{"kind": "z"}',
        None,
    ),
    ("property_names_pattern", '{"propertyNames": {"pattern": "^[a-z]+$"}}', '{"ok": 1, "Bad": 2}', None),
    ("property_names_nested", '{"properties": {"m": {"propertyNames": {"maxLength": 2}}}}', '{"m": {"abc": 1}}', None),
    ("dependent_required", '{"dependentRequired": {"a": ["b", "c"]}}', '{"a": 1}', None),
    ("dependent_schemas", '{"dependentSchemas": {"a": {"required": ["b"]}}}', '{"a": 1}', None),
    ("min_properties", '{"minProperties": 2}', '{"a": 1}', None),
    ("max_properties", '{"maxProperties": 0}', '{"a": 1}', None),
    ("unevaluated_properties", '{"properties": {"a": {}}, "unevaluatedProperties": false}', '{"a": 1, "b": 2}', None),
    ("false_root", "false", "{}", None),
    ("false_property", '{"properties": {"x": false}}', '{"x": 1}', None),
    ("false_nested_property", '{"properties": {"a": {"properties": {"x": false}}}}', '{"a": {"x": 1}}', None),
    ("false_pattern_property", '{"patternProperties": {"^x": false}}', '{"xa": 1}', None),
    ("false_prefix_item", '{"prefixItems": [{"type": "string"}, false]}', '["a", 1]', None),
    ("false_through_reference", '{"$defs": {"never": false}, "properties": {"x": {"$ref": "#/$defs/never"}}}', '{"x": 1}', None),
    ("false_property_names", '{"propertyNames": false}', '{"k": 1}', None),
    ("false_dependent_schema", '{"dependentSchemas": {"a": false}}', '{"a": 1}', None),
    ("false_items_nested", '{"items": {"items": false}}', "[[1]]", None),
    ("false_items_alone", '{"items": false}', "[1, 2]", None),
    ("false_additional_schema", '{"additionalProperties": {"not": {}}}', '{"x": 1}', None),
    ("false_all_of", '{"properties": {"x": {"allOf": [false]}}}', '{"x": 1}', None),
    ("true_schema", "true", "5", None),
    ("numeric_key", '{"properties": {"0": {"type": "string"}}}', '{"0": 1}', None),
    ("numeric_key_nested", '{"properties": {"a": {"properties": {"0": {"type": "string"}}}}}', '{"a": {"0": 1}}', None),
    ("array_index", '{"items": {"type": "string"}}', '["a", 1]', None),
    ("dotted_key", '{"properties": {"a.b": {"type": "string"}}}', '{"a.b": 1}', None),
    ("empty_key", '{"properties": {"": {"type": "string"}}}', '{"": 1}', None),
    ("index_with_base", '{"items": {"type": "string"}}', "[1]", "args"),
    ("not_finite", '{"type": "object"}', '{"a": [1e400]}', None),
    ("not_finite_with_base", '{"type": "object"}', '{"a": [1e400]}', "args"),
    ("received_lists", '{"maxItems": 0}', '[[1], {"a": 2}]', None),
    ("format_is_annotation", '{"format": "email"}', '"nope"', None),
    ("content_is_annotation", '{"contentEncoding": "base64"}', '"!!!"', None),
    (
        "order_keywords",
        '{"type": "object", "properties": {"b": {"type": "string"}, "a": {"type": "string"}}, "required": ["z"], "additionalProperties": false, "maxProperties": 1}',
        '{"b": 1, "a": 2, "x": 3}',
        None,
    ),
    (
        "order_if_then",
        '{"if": {"required": ["k"]}, "then": {"required": ["t"]}, "maxProperties": 0, "else": {"required": ["e"]}, "type": "object"}',
        '{"k": 1}',
        None,
    ),
    ("order_contains", '{"contains": {"type": "string"}, "minContains": 2, "maxItems": 1, "type": "array"}', '["a", 1]', None),
    ("order_numeric_names", '{"properties": {"10": {"type": "string"}, "9": {"type": "string"}}}', '{"9": 1, "10": 2}', None),
    (
        "order_branch_indices",
        '{"allOf": [{}, {}, {"type": "integer"}, {}, {}, {}, {}, {}, {}, {}, {"minLength": 5}]}',
        '"abc"',
        None,
    ),
    ("order_pattern_properties", '{"patternProperties": {"^b": {"type": "string"}, "^a": {"type": "string"}}}', '{"b1": 1, "a1": 2}', None),
    (
        "order_nested_any_of",
        '{"properties": {"v": {"anyOf": [{"type": "string", "maxLength": 1}, {"type": "integer", "minimum": 5}]}}, "required": ["w"]}',
        '{"v": "abc"}',
        None,
    ),
    ("order_dependent", '{"dependentRequired": {"b": ["c"], "a": ["c"]}, "dependentSchemas": {"a": {"maxProperties": 1}}}', '{"a": 1, "b": 2}', None),
    ("ref_with_siblings", '{"$defs": {"s": {"type": "string"}}, "$ref": "#/$defs/s", "maxLength": 2}', '"abcd"', None),
    (
        "anchor_reference",
        '{"$defs": {"s": {"$anchor": "pos", "minimum": 0}}, "properties": {"n": {"$ref": "#pos"}}}',
        '{"n": -1}',
        None,
    ),
]

# (name, schema): what `check_schema` makes of each.
SCHEMAS = [
    ("null", "null"),
    ("unknown_type", '{"type": "not-a-type"}'),
    ("minimum_not_number", '{"minimum": "bad"}'),
    ("remote_reference", '{"$ref": "https://untrusted.invalid/schema"}'),
    ("missing_reference", '{"$ref": "#/$defs/missing"}'),
    ("other_dialect", '{"$schema": "http://json-schema.org/draft-07/schema#"}'),
    ("this_dialect", '{"$schema": "https://json-schema.org/draft/2020-12/schema"}'),
    ("embedded_id", '{"$defs": {"a": {"$id": "https://example.invalid/a"}}}'),
    ("root_id", '{"$id": "https://example.invalid/root"}'),
    ("not_finite", '{"minimum": 1e400}'),
    ("invalid_pattern", '{"pattern": "("}'),
    ("remote_dynamic_reference", '{"$dynamicRef": "other.json#x"}'),
    ("reference_not_text", '{"$ref": 5}'),
    ("object", '{"type": "object"}'),
    ("true", "true"),
    ("anchor", '{"$defs": {"s": {"$anchor": "pos"}}, "$ref": "#pos"}'),
    ("id_inside_const", '{"const": {"$id": "x"}}'),
    ("reference_to_root", '{"properties": {"next": {"$ref": "#"}}}'),
    ("escaped_pointer", '{"$defs": {"a/b": {"type": "string"}}, "$ref": "#/$defs/a~1b"}'),
]


def outcome(schema_text: str) -> dict[str, str] | None:
    try:
        check_schema(json.loads(schema_text))
    except jsonschema.SchemaError:
        return {"error": "meta_schema"}
    except Unresolvable:
        return {"error": "unresolvable"}
    except ValueError as error:
        return {"error": "invalid", "message": str(error)}
    return None


def main() -> None:
    cases = []
    for name, schema, value, base in VIOLATIONS:
        found = violations(json.loads(schema), json.loads(value), base)
        cases.append(
            {
                "name": name,
                "schema": schema,
                "value": value,
                "base": base,
                "violations": [{"path": miss.path, "message": miss.message} for miss in found],
                "rendered": render_violations(found),
            }
        )
    schemas = [{"name": name, "schema": text, "outcome": outcome(text)} for name, text in SCHEMAS]
    target = pathlib.Path(__file__).with_name("fca_wording.json")
    document = {"violations": cases, "schemas": schemas}
    target.write_text(json.dumps(document, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print(f"wrote {len(cases)} violation cases and {len(schemas)} schemas to {target}", file=sys.stderr)


if __name__ == "__main__":
    main()
