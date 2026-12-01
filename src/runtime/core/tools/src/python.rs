//! How Python prints JSON values. Tool diagnostics quote values the way FCA's
//! Python implementation did, so models see the same text from either one.
//! Values are read as `json.loads` would build them: a number written with a
//! fraction or exponent is a float, any other number is an int.

use std::{fmt::Write, sync::OnceLock};

use regex::Regex;
use serde_json::{Map, Number, Value};

/// A JSON number as Python holds it.
pub(crate) enum PyNumber {
    /// Decimal digits, however many.
    Int(String),
    Float(f64),
}

pub(crate) fn number(number: &Number) -> PyNumber {
    let text = number.to_string();
    if text.contains(['.', 'e', 'E']) {
        return PyNumber::Float(text.parse().unwrap_or(f64::NAN));
    }
    // JSON integers have no leading zeros, but they can be negative zero.
    if text
        .trim_start_matches('-')
        .bytes()
        .all(|digit| digit == b'0')
    {
        return PyNumber::Int("0".into());
    }
    PyNumber::Int(text)
}

/// Whether Python would read this number as an int.
pub(crate) fn is_int(value: &Number) -> bool {
    matches!(number(value), PyNumber::Int(_))
}

/// The value as a float, for numbers that `json.loads` reads as floats.
pub(crate) fn float(value: &Number) -> Option<f64> {
    match number(value) {
        PyNumber::Float(float) => Some(float),
        PyNumber::Int(_) => None,
    }
}

/// Python's `repr(float)`: the shortest digits that read back as the same
/// float, in fixed notation for exponents from -4 to 15 and scientific
/// notation otherwise.
pub(crate) fn float_repr(value: f64) -> String {
    if value.is_nan() {
        return "nan".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.into();
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0"
        } else {
            "0.0"
        }
        .into();
    }
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("scientific notation has an exponent");
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let exponent: i32 = exponent.parse().expect("an integer exponent");
    let mut text = String::new();
    if value < 0.0 {
        text.push('-');
    }
    if (-4..16).contains(&exponent) {
        if exponent < 0 {
            text.push_str("0.");
            text.extend(std::iter::repeat_n(
                '0',
                exponent.unsigned_abs() as usize - 1,
            ));
            text.push_str(&digits);
        } else {
            let whole = exponent as usize + 1;
            if digits.len() <= whole {
                text.push_str(&digits);
                text.extend(std::iter::repeat_n('0', whole - digits.len()));
                text.push_str(".0");
            } else {
                text.push_str(&digits[..whole]);
                text.push('.');
                text.push_str(&digits[whole..]);
            }
        }
    } else {
        text.push_str(&digits[..1]);
        if digits.len() > 1 {
            text.push('.');
            text.push_str(&digits[1..]);
        }
        let sign = if exponent < 0 { '-' } else { '+' };
        write!(text, "e{sign}{:02}", exponent.unsigned_abs()).expect("writing to a string");
    }
    text
}

fn number_repr(value: &Number) -> String {
    match number(value) {
        PyNumber::Int(digits) => digits,
        PyNumber::Float(float) => float_repr(float),
    }
}

/// Characters Python's `str.isprintable` rejects beyond ASCII: controls,
/// format characters, private use, unassigned code points, and every
/// separator except the ASCII space.
fn unprintable(character: char) -> bool {
    static UNPRINTABLE: OnceLock<Regex> = OnceLock::new();
    let pattern = UNPRINTABLE.get_or_init(|| {
        Regex::new(r"^[\p{Cc}\p{Cf}\p{Co}\p{Cn}\p{Zl}\p{Zp}\p{Zs}]$")
            .expect("a valid Unicode class")
    });
    pattern.is_match(character.encode_utf8(&mut [0; 4]))
}

/// Python's `repr(str)`.
pub(crate) fn string_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut repr = String::with_capacity(text.len() + 2);
    repr.push(quote);
    for character in text.chars() {
        match character {
            '\\' => repr.push_str("\\\\"),
            '\t' => repr.push_str("\\t"),
            '\n' => repr.push_str("\\n"),
            '\r' => repr.push_str("\\r"),
            _ if character == quote => {
                repr.push('\\');
                repr.push(character);
            }
            _ if character < ' ' || character == '\x7f' => {
                write!(repr, "\\x{:02x}", u32::from(character)).expect("writing to a string")
            }
            _ if character.is_ascii() || !unprintable(character) => repr.push(character),
            _ => {
                let code = u32::from(character);
                let escape = if code <= 0xff {
                    format!("\\x{code:02x}")
                } else if code <= 0xffff {
                    format!("\\u{code:04x}")
                } else {
                    format!("\\U{code:08x}")
                };
                repr.push_str(&escape);
            }
        }
    }
    repr.push(quote);
    repr
}

/// Python's `repr` of the value `json.loads` builds.
pub(crate) fn repr(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(number) => number_repr(number),
        Value::String(text) => string_repr(text),
        Value::Array(items) => {
            let items: Vec<_> = items.iter().map(repr).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(fields) => {
            let fields: Vec<_> = fields
                .iter()
                .map(|(key, value)| format!("{}: {}", string_repr(key), repr(value)))
                .collect();
            format!("{{{}}}", fields.join(", "))
        }
    }
}

/// Python's `str`: what `"{}".format(value)` prints.
pub(crate) fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        _ => repr(value),
    }
}

/// Python's `json.dumps(value, ensure_ascii=False)`.
pub(crate) fn dumps(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number_repr(number),
        Value::String(text) => dumps_string(text),
        Value::Array(items) => {
            let items: Vec<_> = items.iter().map(dumps).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(fields) => dumps_object(fields),
    }
}

fn dumps_object(fields: &Map<String, Value>) -> String {
    let fields: Vec<_> = fields
        .iter()
        .map(|(key, value)| format!("{}: {}", dumps_string(key), dumps(value)))
        .collect();
    format!("{{{}}}", fields.join(", "))
}

fn dumps_string(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len() + 2);
    encoded.push('"');
    for character in text.chars() {
        match character {
            '"' => encoded.push_str("\\\""),
            '\\' => encoded.push_str("\\\\"),
            '\n' => encoded.push_str("\\n"),
            '\r' => encoded.push_str("\\r"),
            '\t' => encoded.push_str("\\t"),
            '\u{8}' => encoded.push_str("\\b"),
            '\u{c}' => encoded.push_str("\\f"),
            _ if character < ' ' => {
                write!(encoded, "\\u{:04x}", u32::from(character)).expect("writing to a string")
            }
            _ => encoded.push(character),
        }
    }
    encoded.push('"');
    encoded
}

/// The first `count` characters, as Python slices a string.
pub(crate) fn prefix(text: &str, count: usize) -> &str {
    match text.char_indices().nth(count) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

#[cfg(test)]
#[path = "../tests/unit/python.rs"]
mod tests;
