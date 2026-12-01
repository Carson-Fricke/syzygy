//! Python's spellings, checked against what CPython 3.12 prints.

use super::*;
use serde_json::json;

fn parsed(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

#[test]
fn floats_read_like_python_repr() {
    for (value, expected) in [
        (0.1, "0.1"),
        (100.0, "100.0"),
        (2.5, "2.5"),
        (-2.5, "-2.5"),
        (0.30000000000000004, "0.30000000000000004"),
        (123456789.0, "123456789.0"),
        (1e15, "1000000000000000.0"),
        (9999999999999998.0, "9999999999999998.0"),
        (1e16, "1e+16"),
        (1e22, "1e+22"),
        (1.2345678901234568e29, "1.2345678901234568e+29"),
        (1e300, "1e+300"),
        (0.0001, "0.0001"),
        (1e-5, "1e-05"),
        (1.5e-7, "1.5e-07"),
        (-1e-100, "-1e-100"),
        (0.0, "0.0"),
        (-0.0, "-0.0"),
        (f64::INFINITY, "inf"),
    ] {
        assert_eq!(float_repr(value), expected, "{value:e}");
    }
}

#[test]
fn numbers_keep_pythons_int_and_float_kinds() {
    assert_eq!(repr(&parsed("10")), "10");
    assert_eq!(repr(&parsed("-0")), "0");
    assert_eq!(repr(&parsed("1E2")), "100.0");
    assert_eq!(repr(&parsed("2.50")), "2.5");
    assert_eq!(repr(&parsed("-0.0")), "-0.0");
    assert_eq!(
        repr(&parsed("123456789012345678901234567890")),
        "123456789012345678901234567890"
    );
    assert!(is_int(parsed("7").as_number().unwrap()));
    assert!(!is_int(parsed("7.0").as_number().unwrap()));
    assert_eq!(
        float(parsed("1e400").as_number().unwrap()),
        Some(f64::INFINITY)
    );
}

#[test]
fn strings_quote_and_escape_like_python() {
    for (text, expected) in [
        ("plain", "'plain'"),
        ("it's", "\"it's\""),
        ("say \"hi\"", "'say \"hi\"'"),
        ("both ' and \"", "'both \\' and \"'"),
        (
            "tab\tline\nreturn\rslash\\",
            "'tab\\tline\\nreturn\\rslash\\\\'",
        ),
        ("\u{1}\u{7f}", "'\\x01\\x7f'"),
        (
            "\u{a0}\u{ad}\u{200b}\u{2028}\u{e000}",
            "'\\xa0\\xad\\u200b\\u2028\\ue000'",
        ),
        ("\u{10ffff}", "'\\U0010ffff'"),
        ("日本語 é ✓ 😀", "'日本語 é ✓ 😀'"),
    ] {
        assert_eq!(string_repr(text), expected, "{text:?}");
    }
}

#[test]
fn containers_print_as_python_reprs_and_json_dumps() {
    let value = json!({"z": 1, "a": [true, null, 2.5, "x"], "s": "café"});
    assert_eq!(
        repr(&value),
        "{'z': 1, 'a': [True, None, 2.5, 'x'], 's': 'café'}"
    );
    assert_eq!(
        dumps(&value),
        "{\"z\": 1, \"a\": [true, null, 2.5, \"x\"], \"s\": \"café\"}"
    );
    assert_eq!(text(&json!("bare")), "bare");
    assert_eq!(text(&json!(["string", "number"])), "['string', 'number']");
    assert_eq!(
        dumps(&json!("quote \" slash \\ \n \u{8} \u{c} \u{1} \u{7f}")),
        "\"quote \\\" slash \\\\ \\n \\b \\f \\u0001 \u{7f}\""
    );
    assert_eq!(dumps(&parsed("[1E2, 1e22, -0]")), "[100.0, 1e+22, 0]");
}

#[test]
fn prefixes_count_characters_not_bytes() {
    assert_eq!(prefix("😀éabc", 2), "😀é");
    assert_eq!(prefix("ab", 5), "ab");
    assert_eq!(prefix("", 3), "");
}
