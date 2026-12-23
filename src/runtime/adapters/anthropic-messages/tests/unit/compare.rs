//! Compare sanitized Messages bodies, reporting every field difference.
use serde_json::Value;

pub fn requests(expected: &[Value], actual: &[Value]) {
    assert!(!expected.is_empty(), "empty capture");
    assert_eq!(actual.len(), expected.len(), "number of requests");
    let mut changes = Vec::new();
    for (i, (want, got)) in expected.iter().zip(actual).enumerate() {
        differences(&format!("request {}", i + 1), want, got, &mut changes);
    }
    assert!(
        changes.is_empty(),
        "Messages differences:\n{}",
        changes.join("\n")
    );
}

pub(super) fn differences(path: &str, want: &Value, got: &Value, changes: &mut Vec<String>) {
    match (want, got) {
        (Value::Object(a), Value::Object(b)) => {
            for (key, value) in a {
                let field = format!("{path}/{key}");
                match b.get(key) {
                    Some(other) => differences(&field, value, other, changes),
                    None => changes.push(format!("{field}: missing")),
                }
            }
            for key in b.keys().filter(|key| !a.contains_key(*key)) {
                changes.push(format!("{path}/{key}: unexpected"));
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            if a.len() != b.len() {
                changes.push(format!(
                    "{path}: expected {} entries, got {}",
                    a.len(),
                    b.len()
                ));
            }
            for (i, (left, right)) in a.iter().zip(b).enumerate() {
                differences(&format!("{path}/{i}"), left, right, changes);
            }
        }
        (Value::String(a), Value::String(b)) if a != b && a.len().max(b.len()) > 120 => {
            let prefix = a.bytes().zip(b.bytes()).take_while(|(a, b)| a == b).count();
            changes.push(format!("{path}: text differs at byte {prefix}"));
        }
        _ if want != got => changes.push(format!("{path}: expected {want}, got {got}")),
        _ => {}
    }
}
