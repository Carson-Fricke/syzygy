//! Tool argument schemas: JSON Schema Draft 2020-12 whose references stay
//! inside the schema. Nothing is fetched. Each violation is worded exactly as
//! FCA's Python implementation worded it, because models read these words and
//! correct their arguments from them.

use std::{
    collections::HashSet,
    error::Error,
    fmt,
    sync::{Arc, Mutex, OnceLock, PoisonError},
};

use indexmap::IndexMap;
use jsonschema::{ValidationError, Validator, error::ValidationErrorKind};
use serde_json::Value;

use crate::python;

const DIALECT: &str = "https://json-schema.org/draft/2020-12/schema";
/// How many compiled schemas `ArgumentSchema::cached` keeps.
const CACHED: usize = 256;
/// The most characters a message quotes of a value, of a schema value, and
/// the longest message.
const VALUE_TEXT: usize = 96;
const SCHEMA_TEXT: usize = 256;
const MESSAGE_TEXT: usize = 512;

/// Keywords whose values map names to subschemas.
const MAP_KEYWORDS: [&str; 5] = [
    "$defs",
    "definitions",
    "properties",
    "patternProperties",
    "dependentSchemas",
];
/// Keywords whose value is one subschema.
const SINGLE_KEYWORDS: [&str; 11] = [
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
const LIST_KEYWORDS: [&str; 4] = ["allOf", "anyOf", "oneOf", "prefixItems"];
/// Keywords whose value maps names to subschemas or requirements, as they
/// appear in an evaluation path.
const NAMED_KEYWORDS: [&str; 6] = [
    "$defs",
    "definitions",
    "properties",
    "patternProperties",
    "dependentSchemas",
    "dependentRequired",
];

/// A compiled tool parameter schema.
pub struct ArgumentSchema {
    /// The schema with every object's keys sorted, as validated.
    schema: Value,
    validator: Validator,
}

/// One way arguments break their schema.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Violation {
    /// Where, as `field.list[2]`; empty for the arguments as a whole.
    pub path: String,
    /// What the schema required there.
    pub message: String,
}

impl Violation {
    /// `path: message`, or the message alone for the arguments as a whole.
    pub fn render(&self) -> String {
        if self.path.is_empty() {
            self.message.clone()
        } else {
            format!("{}: {}", self.path, self.message)
        }
    }
}

/// Every violation, rendered and joined with `; `.
pub fn render_violations(violations: &[Violation]) -> String {
    let rendered: Vec<_> = violations.iter().map(Violation::render).collect();
    rendered.join("; ")
}

/// Why a schema cannot describe tool arguments.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SchemaError {
    /// It is not a valid JSON Schema 2020-12 document.
    MetaSchema(String),
    /// A reference points at nothing in the schema.
    Unresolvable(String),
    /// It is valid JSON Schema, but uses what tool schemas may not.
    Refused(String),
}

impl fmt::Display for SchemaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MetaSchema(reason) => write!(f, "invalid tool schema: {reason}"),
            Self::Unresolvable(reference) => {
                write!(f, "unresolvable tool schema reference: {reference}")
            }
            Self::Refused(reason) => f.write_str(reason),
        }
    }
}

impl Error for SchemaError {}

impl ArgumentSchema {
    /// Compile `schema` as Draft 2020-12. A schema must be finite JSON and
    /// valid against the meta-schema, may name no other dialect, and may only
    /// refer to its own parts.
    pub fn compile(schema: &Value) -> Result<Self, SchemaError> {
        Self::build(sorted(schema))
    }

    /// Compile `schema`, reusing a recent compilation of an equal schema.
    pub fn cached(schema: &Value) -> Result<Arc<Self>, SchemaError> {
        static CACHE: OnceLock<Mutex<IndexMap<String, Arc<ArgumentSchema>>>> = OnceLock::new();
        let cache = CACHE.get_or_init(Mutex::default);
        let schema = sorted(schema);
        let key = schema.to_string();
        {
            let mut entries = cache.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(index) = entries.get_index_of(&key) {
                let last = entries.len() - 1;
                entries.move_index(index, last);
                return Ok(Arc::clone(&entries[last]));
            }
        }
        let compiled = Arc::new(Self::build(schema)?);
        let mut entries = cache.lock().unwrap_or_else(PoisonError::into_inner);
        if entries.len() >= CACHED && !entries.contains_key(&key) {
            entries.shift_remove_index(0);
        }
        entries.insert(key, Arc::clone(&compiled));
        Ok(compiled)
    }

    fn build(schema: Value) -> Result<Self, SchemaError> {
        if not_finite(&schema).is_some() {
            return Err(SchemaError::Refused("value is not finite JSON".into()));
        }
        jsonschema::draft202012::meta::validate(&schema)
            .map_err(|error| SchemaError::MetaSchema(error.to_string()))?;
        if let Some(dialect) = schema.get("$schema").filter(|dialect| !dialect.is_null())
            && dialect != DIALECT
        {
            return Err(SchemaError::Refused(format!(
                "unsupported JSON Schema dialect: {}",
                python::text(dialect)
            )));
        }
        check_references(&schema)?;
        let validator = jsonschema::draft202012::options()
            .build(&schema)
            .map_err(|error| SchemaError::MetaSchema(error.to_string()))?;
        Ok(Self { schema, validator })
    }

    /// Every way `value` breaks the schema, in the order found, without
    /// repeats. Paths start from `base`.
    pub fn violations(&self, value: &Value, base: &str) -> Vec<Violation> {
        if let Some(steps) = not_finite(value) {
            let mut path = base.to_owned();
            for step in steps.iter().rev() {
                path = match step {
                    Step::Key(key) => property(&path, key),
                    Step::Index(index) => item(&path, *index),
                };
            }
            let message = "value is not finite JSON".into();
            return vec![Violation { path, message }];
        }
        let mut found = Vec::new();
        for error in self.validator.iter_errors(value) {
            self.collect(&error, value, base, &mut found);
        }
        // FCA reported violations in the order Python's validator found them.
        found.sort_by(|(left, _), (right, _)| left.cmp(right));
        let mut seen = HashSet::new();
        found
            .into_iter()
            .map(|(_, violation)| violation)
            .filter(|violation| seen.insert(violation.clone()))
            .collect()
    }

    /// Report the failures a combinator gathered from its branches, rather
    /// than the combinator itself.
    fn collect(
        &self,
        error: &ValidationError<'_>,
        root: &Value,
        base: &str,
        found: &mut Vec<Found>,
    ) {
        match error.kind() {
            ValidationErrorKind::AnyOf { context }
            | ValidationErrorKind::OneOfNotValid { context }
                if context.iter().any(|branch| !branch.is_empty()) =>
            {
                for inner in context.iter().flatten() {
                    self.collect(inner, root, base, found);
                }
            }
            ValidationErrorKind::PropertyNames { error } => self.collect(error, root, base, found),
            _ => self.diagnose(error, root, base, found),
        }
    }

    fn diagnose(
        &self,
        error: &ValidationError<'_>,
        root: &Value,
        base: &str,
        found: &mut Vec<Found>,
    ) {
        let actual: &Value = error.instance();
        let at = segments(error.instance_path().as_str());
        let (mut path, container) = locate(root, base, &at);
        // A property name that breaks `propertyNames` is named in the path.
        let names = segments(error.evaluation_path().as_str())
            .iter()
            .any(|segment| segment == "propertyNames");
        if names
            && let (Some(Value::Object(fields)), Value::String(key)) = (container, actual)
            && fields.contains_key(key)
        {
            path = property(&path, key);
        }
        let schema_path = segments(error.schema_path().as_str());
        let rule = schema_path.last().map_or("", String::as_str);
        let place = order(error.evaluation_path().as_str());
        let mut push = |path: String, message: String| {
            found.push((place.clone(), Violation { path, message }))
        };
        if let ValidationErrorKind::FalseSchema = error.kind() {
            let refused = |value: &Value| message("None", &Value::Null, value);
            let owner = schema_path
                .len()
                .checked_sub(2)
                .map(|index| &schema_path[index]);
            if rule == "items"
                && let Some((_, within)) = at.split_last()
                && let (parent, Some(array @ Value::Array(_))) = locate(root, base, within)
            {
                // `items: false` fails the array as a whole, not each extra item.
                push(parent, message("items", &Value::Bool(false), array));
            } else if rule == "propertyNames"
                && let Value::Object(fields) = actual
            {
                // `propertyNames: false` fails each name.
                for name in fields.keys() {
                    push(property(&path, name), refused(&Value::String(name.clone())));
                }
            } else if let Some("properties" | "patternProperties" | "prefixItems") =
                owner.map(String::as_str)
                && let Some((_, within)) = at.split_last()
            {
                // FCA reported a `false` subschema of these keywords at the
                // value that holds the failing one.
                push(locate(root, base, within).0, refused(actual));
            } else {
                push(path, refused(actual));
            }
            return;
        }
        let expected = self
            .schema
            .pointer(error.schema_path().as_str())
            .unwrap_or(&Value::Null);
        match (rule, error.kind()) {
            ("required", ValidationErrorKind::Required { property: name }) => {
                let name = name
                    .as_str()
                    .map_or_else(|| python::text(name), str::to_owned);
                push(
                    property(&path, &name),
                    "required property is missing".into(),
                );
            }
            ("additionalProperties", ValidationErrorKind::AdditionalProperties { unexpected })
                if expected == &Value::Bool(false) =>
            {
                for name in unexpected {
                    let message = "additional property is not allowed".into();
                    push(property(&path, name), message);
                }
            }
            _ => push(path, message(rule, expected, actual)),
        }
    }
}

/// A violation and where Python's validator would have found it.
type Found = (Vec<Place>, Violation);

/// One step of an evaluation path, ordered as Python's validator took it.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Place {
    /// A keyword, a property name or a pattern: in text order, because FCA
    /// validated against a schema whose keys were sorted.
    Name(String),
    /// A member of a list of subschemas, by position.
    Index(usize),
}

/// The order key of a violation found at `evaluation_path`.
fn order(evaluation_path: &str) -> Vec<Place> {
    enum Next {
        Keyword,
        Name,
        Index,
    }
    let mut next = Next::Keyword;
    let mut places = Vec::new();
    for segment in segments(evaluation_path) {
        let (place, following) = match next {
            Next::Index => (
                Place::Index(segment.parse().unwrap_or(usize::MAX)),
                Next::Keyword,
            ),
            Next::Name => (Place::Name(segment), Next::Keyword),
            Next::Keyword => {
                let following = if LIST_KEYWORDS.contains(&segment.as_str()) {
                    Next::Index
                } else if NAMED_KEYWORDS.contains(&segment.as_str()) {
                    Next::Name
                } else {
                    Next::Keyword
                };
                // Python reported `then` and `else` from `if`, and the
                // `contains` bounds from `contains`.
                let keyword = match segment.as_str() {
                    "then" | "else" => "if".to_owned(),
                    "minContains" | "maxContains" => "contains".to_owned(),
                    _ => segment,
                };
                (Place::Name(keyword), following)
            }
        };
        places.push(place);
        next = following;
    }
    places
}

/// FCA's wording for a failed keyword: `rule` is the keyword, `expected` its
/// value in the schema and `actual` the value that failed it.
fn message(rule: &str, expected: &Value, actual: &Value) -> String {
    let text = match rule {
        "type" => format!(
            "expected {}; received {}",
            python::text(expected),
            label(actual)
        ),
        "oneOf" | "anyOf" => format!("arguments must satisfy {rule} constraints"),
        "maxLength" | "minLength" => format!(
            "{rule} is {}; received length {}",
            python::text(expected),
            length(actual)
        ),
        "enum" => format!(
            "{} is not one of {} (enum)",
            python::prefix(&python::repr(actual), VALUE_TEXT),
            python::prefix(&python::dumps(expected), SCHEMA_TEXT)
        ),
        "minItems" => {
            let prelude = if expected.as_f64() == Some(1.0) {
                "array should be non-empty; "
            } else {
                ""
            };
            format!(
                "{prelude}minItems is {}; received length {}",
                python::text(expected),
                length(actual)
            )
        }
        _ => format!(
            "constraint {rule} requires {}; received {}",
            python::prefix(&python::dumps(expected), SCHEMA_TEXT),
            received(actual)
        ),
    };
    python::prefix(&text, MESSAGE_TEXT).to_owned()
}

/// The JSON type of a value, telling integers from other numbers.
fn label(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::String(_) => "string",
        Value::Object(_) => "object",
        Value::Array(_) => "array",
        Value::Number(number) if python::is_int(number) => "integer",
        Value::Number(_) => "number",
    }
}

/// Characters of a string, items of an array or keys of an object.
fn length(value: &Value) -> usize {
    match value {
        Value::String(text) => text.chars().count(),
        Value::Array(items) => items.len(),
        Value::Object(fields) => fields.len(),
        _ => 0,
    }
}

/// A failing value, described without echoing much of it.
fn received(value: &Value) -> String {
    match value {
        Value::String(text) => format!(
            "string of length {}: {}",
            text.chars().count(),
            python::string_repr(python::prefix(text, VALUE_TEXT))
        ),
        Value::Array(items) => format!("list of length {}", items.len()),
        Value::Object(fields) => format!("dict of length {}", fields.len()),
        _ => python::prefix(&python::repr(value), VALUE_TEXT).to_owned(),
    }
}

fn property(path: &str, name: &str) -> String {
    if path.is_empty() {
        name.to_owned()
    } else {
        format!("{path}.{name}")
    }
}

fn item(path: &str, index: usize) -> String {
    format!("{path}[{index}]")
}

/// The segments of a JSON Pointer, unescaped. An empty segment names the
/// property whose name is empty.
fn segments(pointer: &str) -> Vec<String> {
    match pointer.strip_prefix('/') {
        None => Vec::new(),
        Some(rest) => rest
            .split('/')
            .map(|segment| segment.replace("~1", "/").replace("~0", "~"))
            .collect(),
    }
}

/// The path to the value at `segments` below `root`, and that value. A
/// segment is an index only inside an array, so a property named `0` stays a
/// property.
fn locate<'v>(root: &'v Value, base: &str, segments: &[String]) -> (String, Option<&'v Value>) {
    let mut path = base.to_owned();
    let mut container = Some(root);
    for segment in segments {
        let index = match container {
            Some(Value::Array(_)) => segment.parse::<usize>().ok(),
            _ => None,
        };
        path = match index {
            Some(index) => item(&path, index),
            None => property(&path, segment),
        };
        container = match (container, index) {
            (Some(Value::Array(items)), Some(index)) => items.get(index),
            (Some(Value::Object(fields)), None) => fields.get(segment.as_str()),
            _ => None,
        };
    }
    (path, container)
}

/// One step into a JSON value.
enum Step<'v> {
    Key(&'v str),
    Index(usize),
}

/// The steps to the first number that is not finite, innermost first.
fn not_finite(value: &Value) -> Option<Vec<Step<'_>>> {
    match value {
        Value::Number(number) => python::float(number)
            .filter(|float| !float.is_finite())
            .map(|_| Vec::new()),
        Value::Array(items) => items.iter().enumerate().find_map(|(index, item)| {
            let mut steps = not_finite(item)?;
            steps.push(Step::Index(index));
            Some(steps)
        }),
        Value::Object(fields) => fields.iter().find_map(|(key, field)| {
            let mut steps = not_finite(field)?;
            steps.push(Step::Key(key));
            Some(steps)
        }),
        _ => None,
    }
}

/// The schema with every object's keys in sorted order.
fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(fields) => {
            let mut keys: Vec<_> = fields.keys().collect();
            keys.sort();
            let fields = keys
                .into_iter()
                .map(|key| (key.clone(), sorted(&fields[key])))
                .collect();
            Value::Object(fields)
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

/// Every reference must be a fragment that resolves within the schema, and
/// no subschema may start a resource of its own with `$id`.
fn check_references(root: &Value) -> Result<(), SchemaError> {
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        let Value::Object(node) = node else {
            continue;
        };
        for keyword in ["$ref", "$dynamicRef"] {
            let Some(reference) = node.get(keyword) else {
                continue;
            };
            let Some(reference) = reference.as_str().filter(|text| text.starts_with('#')) else {
                return Err(SchemaError::Refused(
                    "tool schema references must be local fragments".into(),
                ));
            };
            if resolve(root, reference).is_none() {
                return Err(SchemaError::Unresolvable(reference.into()));
            }
        }
        if node.contains_key("$id") {
            return Err(SchemaError::Refused(
                "tool schemas use local references without $id resources".into(),
            ));
        }
        let mut children = Vec::new();
        for keyword in MAP_KEYWORDS {
            if let Some(Value::Object(named)) = node.get(keyword) {
                children.extend(named.values());
            }
        }
        for keyword in SINGLE_KEYWORDS {
            children.extend(node.get(keyword));
        }
        for keyword in LIST_KEYWORDS {
            if let Some(Value::Array(listed)) = node.get(keyword) {
                children.extend(listed);
            }
        }
        pending.extend(children.into_iter().rev());
    }
    Ok(())
}

/// The subschema a local reference names: the root, a JSON Pointer, or an
/// anchor.
fn resolve<'v>(root: &'v Value, reference: &str) -> Option<&'v Value> {
    let fragment = percent_decoded(reference.strip_prefix('#')?)?;
    if fragment.is_empty() {
        return Some(root);
    }
    if fragment.starts_with('/') {
        return root.pointer(&fragment);
    }
    anchored(root, &fragment)
}

/// The subschema that declares `$anchor` or `$dynamicAnchor` `name`.
fn anchored<'v>(root: &'v Value, name: &str) -> Option<&'v Value> {
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        let Value::Object(fields) = node else {
            continue;
        };
        if ["$anchor", "$dynamicAnchor"]
            .iter()
            .any(|keyword| fields.get(*keyword).and_then(Value::as_str) == Some(name))
        {
            return Some(node);
        }
        for keyword in MAP_KEYWORDS {
            if let Some(Value::Object(named)) = fields.get(keyword) {
                pending.extend(named.values());
            }
        }
        for keyword in SINGLE_KEYWORDS {
            pending.extend(fields.get(keyword));
        }
        for keyword in LIST_KEYWORDS {
            if let Some(Value::Array(listed)) = fields.get(keyword) {
                pending.extend(listed);
            }
        }
    }
    None
}

/// A URI fragment with its `%XX` escapes decoded.
fn percent_decoded(fragment: &str) -> Option<String> {
    let bytes = fragment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = fragment.get(index + 1..index + 3)?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}
