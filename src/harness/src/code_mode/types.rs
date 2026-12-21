//! JSON schemas as the TypeScript types Codex writes in `exec`'s nested tool
//! declarations. Ported from openai/codex rust-v0.179.0,
//! codex-rs/code-mode-protocol/src/json_schema_types.rs (Apache-2.0), with
//! only its default ("legacy") composition of `anyOf`, `oneOf` and `allOf`.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use super::describe::identifier;

/// How often one local reference expands inside itself before it reads as
/// `unknown`.
const REF_EXPANSIONS_PER_PATH: usize = 2;
/// How many references one schema expands in all.
const REF_EXPANSIONS: usize = 32;
/// The longest type written out. A longer one reads as `unknown`.
const MAX_BYTES: usize = 16_000;
/// How much text rendering may build on the way, as a multiple of
/// `MAX_BYTES`, so repeated references cannot grow without bound.
const WORK: usize = 4;

const UNKNOWN: &str = "unknown";

/// `schema` as a TypeScript type.
pub fn typescript(schema: &Value) -> String {
    let mut renderer = Renderer {
        root: schema,
        nested_resources: 0,
        active: BTreeMap::new(),
        expansions: REF_EXPANSIONS,
        work: MAX_BYTES * WORK,
        exhausted: false,
    };
    let rendered = renderer.render(schema);
    if rendered.len() > MAX_BYTES {
        UNKNOWN.into()
    } else {
        rendered
    }
}

struct Renderer<'a> {
    root: &'a Value,
    /// How many schemas with their own `$id` enclose this one. References
    /// inside one are relative to it, not to `root`.
    nested_resources: usize,
    active: BTreeMap<String, usize>,
    expansions: usize,
    work: usize,
    exhausted: bool,
}

impl Renderer<'_> {
    fn render(&mut self, schema: &Value) -> String {
        if self.exhausted {
            return UNKNOWN.into();
        }
        let nested = !std::ptr::eq(schema, self.root)
            && schema
                .as_object()
                .is_some_and(|map| map.contains_key("$id"));
        self.nested_resources += usize::from(nested);
        let rendered = match schema {
            Value::Bool(false) => "never".into(),
            Value::Object(map) => self.render_map(map),
            _ => UNKNOWN.into(),
        };
        self.nested_resources -= usize::from(nested);
        if self.spend(rendered.len()) {
            rendered
        } else {
            UNKNOWN.into()
        }
    }

    fn render_map(&mut self, map: &Map<String, Value>) -> String {
        if self.exhausted {
            return UNKNOWN.into();
        }
        if map.contains_key("$ref") {
            return self.render_ref(map);
        }
        if let Some(value) = map.get("const") {
            return self.literal(value);
        }
        if let Some(values) = map.get("enum").and_then(Value::as_array) {
            let mut rendered = Vec::new();
            for value in values {
                let literal = self.literal(value);
                if self.exhausted || !self.spend(literal.len()) {
                    return UNKNOWN.into();
                }
                rendered.push(literal);
            }
            if !rendered.is_empty() {
                return rendered.join(" | ");
            }
        }
        for key in ["anyOf", "oneOf", "allOf"] {
            let Some(variants) = map.get(key).and_then(Value::as_array) else {
                continue;
            };
            if variants.is_empty() {
                continue;
            }
            let mut parts = Vec::new();
            for variant in variants {
                if self.exhausted {
                    return UNKNOWN.into();
                }
                parts.push(self.render(variant));
            }
            if key != "allOf" {
                return parts.join(" | ");
            }
            let grouped = parts.into_iter().map(|part| {
                if part.contains(" | ") {
                    format!("({part})")
                } else {
                    part
                }
            });
            return grouped.collect::<Vec<_>>().join(" & ");
        }
        self.render_base(map)
    }

    fn render_base(&mut self, map: &Map<String, Value>) -> String {
        match map.get("type") {
            Some(Value::Array(types)) => {
                let mut rendered = Vec::new();
                for name in types.iter().filter_map(Value::as_str) {
                    if self.exhausted {
                        return UNKNOWN.into();
                    }
                    rendered.push(self.render_type(map, name));
                }
                if !rendered.is_empty() {
                    return rendered.join(" | ");
                }
            }
            Some(Value::String(name)) => return self.render_type(map, name),
            _ => {}
        }
        if ["properties", "additionalProperties", "required"]
            .iter()
            .any(|key| map.contains_key(*key))
        {
            return self.render_object(map);
        }
        if map.contains_key("items") || map.contains_key("prefixItems") {
            return self.render_array(map);
        }
        UNKNOWN.into()
    }

    fn render_type(&mut self, map: &Map<String, Value>, name: &str) -> String {
        match name {
            "string" | "boolean" | "null" => name.into(),
            "number" | "integer" => "number".into(),
            "array" => self.render_array(map),
            "object" => self.render_object(map),
            _ => UNKNOWN.into(),
        }
    }

    fn render_ref(&mut self, map: &Map<String, Value>) -> String {
        let target = map
            .get("$ref")
            .and_then(Value::as_str)
            .filter(|_| self.nested_resources == 0)
            .and_then(local_pointer);
        let referenced = target
            .and_then(|pointer| self.expand(pointer))
            .unwrap_or_else(|| UNKNOWN.into());
        if self.exhausted {
            return UNKNOWN.into();
        }
        let siblings: Map<String, Value> = map
            .iter()
            .filter(|(key, _)| !matches!(key.as_str(), "$ref" | "$defs" | "definitions"))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if !renderable(&siblings) {
            return referenced;
        }
        let own = self.render_map(&siblings);
        if referenced == UNKNOWN {
            own
        } else if own == UNKNOWN {
            referenced
        } else {
            format!("({referenced}) & ({own})")
        }
    }

    /// What `pointer` refers to, or `None` when it refers to nothing.
    fn expand(&mut self, pointer: String) -> Option<String> {
        let active = self.active.get(&pointer).copied().unwrap_or_default();
        if active >= REF_EXPANSIONS_PER_PATH || self.expansions == 0 {
            return Some(UNKNOWN.into());
        }
        let root = self.root;
        let target = root.pointer(&pointer)?;
        self.expansions -= 1;
        self.active.insert(pointer.clone(), active + 1);
        let rendered = self.render(target);
        if active == 0 {
            self.active.remove(&pointer);
        } else {
            self.active.insert(pointer, active);
        }
        Some(rendered)
    }

    fn render_array(&mut self, map: &Map<String, Value>) -> String {
        if let Some(items) = map.get("items") {
            let item = self.render(items);
            if self.exhausted {
                return UNKNOWN.into();
            }
            return format!("Array<{item}>");
        }
        let mut items = Vec::new();
        for item in map
            .get("prefixItems")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if self.exhausted {
                return UNKNOWN.into();
            }
            items.push(self.render(item));
        }
        if items.is_empty() {
            "unknown[]".into()
        } else {
            format!("[{}]", items.join(", "))
        }
    }

    fn render_object(&mut self, map: &Map<String, Value>) -> String {
        self.object_body(map).unwrap_or_else(|| UNKNOWN.into())
    }

    /// The object's type, or `None` once the work budget runs out.
    fn object_body(&mut self, map: &Map<String, Value>) -> Option<String> {
        let required: Vec<&str> = map
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let properties: BTreeMap<&str, &Value> = map
            .get("properties")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .map(|(name, value)| (name.as_str(), value))
            .collect();
        // One described property puts each property on its own line, below
        // its description.
        let described = properties
            .values()
            .any(|value| description(value).is_some_and(|text| !text.is_empty()));
        let indent = if described { "  " } else { "" };
        let mut lines = Vec::new();
        if described {
            self.line(&mut lines, "{".into())?;
        }
        for (name, value) in &properties {
            if described {
                let comments = description(value).unwrap_or_default().lines();
                for comment in comments.map(str::trim).filter(|line| !line.is_empty()) {
                    self.line(&mut lines, format!("  // {comment}"))?;
                }
            }
            let property = self.property(name, value, required.contains(name))?;
            self.line(&mut lines, format!("{indent}{property}"))?;
        }
        let rest = match map.get("additionalProperties") {
            Some(Value::Bool(false)) => None,
            Some(Value::Bool(true)) => Some(UNKNOWN.into()),
            Some(schema) => Some(self.render(schema)),
            None => properties.is_empty().then(|| UNKNOWN.into()),
        };
        if let Some(rest) = rest {
            self.line(&mut lines, format!("{indent}[key: string]: {rest};"))?;
        }
        if described {
            self.line(&mut lines, "}".into())?;
            return Some(lines.join("\n"));
        }
        Some(if lines.is_empty() {
            "{}".into()
        } else {
            format!("{{ {} }}", lines.join(" "))
        })
    }

    fn property(&mut self, name: &str, value: &Value, required: bool) -> Option<String> {
        if name.len() > self.work {
            self.exhausted = true;
            return None;
        }
        let key = if identifier(name) == name {
            name.to_owned()
        } else {
            Value::from(name).to_string()
        };
        let optional = if required { "" } else { "?" };
        let kind = self.render(value);
        (!self.exhausted).then(|| format!("{key}{optional}: {kind};"))
    }

    fn literal(&mut self, value: &Value) -> String {
        if literal_bound(value) > self.work {
            self.exhausted = true;
            return UNKNOWN.into();
        }
        value.to_string()
    }

    fn line(&mut self, lines: &mut Vec<String>, line: String) -> Option<()> {
        self.spend(line.len()).then(|| lines.push(line))
    }

    fn spend(&mut self, bytes: usize) -> bool {
        if bytes > self.work {
            self.exhausted = true;
            return false;
        }
        self.work -= bytes;
        true
    }
}

fn description(schema: &Value) -> Option<&str> {
    schema.get("description").and_then(Value::as_str)
}

fn renderable(map: &Map<String, Value>) -> bool {
    [
        "const",
        "enum",
        "anyOf",
        "oneOf",
        "allOf",
        "type",
        "properties",
        "additionalProperties",
        "required",
        "items",
        "prefixItems",
    ]
    .iter()
    .any(|key| map.contains_key(*key))
}

/// The JSON pointer in a reference to this document, such as `#/$defs/Item`.
fn local_pointer(reference: &str) -> Option<String> {
    let mut decoded = Vec::new();
    let mut bytes = reference.strip_prefix('#')?.bytes();
    while let Some(byte) = bytes.next() {
        decoded.push(if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            (high << 4 | low) as u8
        } else {
            byte
        });
    }
    let pointer = String::from_utf8(decoded).ok()?;
    (pointer.is_empty() || pointer.starts_with('/')).then_some(pointer)
}

/// At least as many bytes as `value` takes as JSON.
fn literal_bound(value: &Value) -> usize {
    match value {
        Value::Null => 4,
        Value::Bool(_) => 5,
        Value::Number(number) => number.to_string().len(),
        Value::String(text) => text.len() * 6 + 2,
        Value::Array(items) => {
            2 + items
                .iter()
                .map(|item| 1 + literal_bound(item))
                .sum::<usize>()
        }
        Value::Object(map) => {
            let fields = map
                .iter()
                .map(|(key, value)| 4 + key.len() * 6 + literal_bound(value));
            2 + fields.sum::<usize>()
        }
    }
}
