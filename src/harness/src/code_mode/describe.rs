//! What code mode tells the model: `exec`'s and `wait`'s descriptions and a
//! declaration per nested tool, composed as openai/codex rust-v0.179.0 does
//! in codex-rs/code-mode-protocol/src/description.rs (Apache-2.0).
//!
//! `vendor/code-mode` holds the texts. They are Codex's, without the helpers
//! that have no counterpart here (`audio` and `generatedImage`). The runtime
//! name and progress behavior describe the local implementation.

use runtime::engine::configuration::Declaration;
use serde_json::{Map, Value};

use super::types::typescript;

const EXEC: &str = include_str!("../codex/vendor/code-mode/exec.md");
const MCP_TYPES: &str = include_str!("../codex/vendor/code-mode/mcp-types.ts");
pub const WAIT: &str = include_str!("../codex/vendor/code-mode/wait.md");

const EMPTY_SOURCE: &str = "exec expects raw JavaScript source text (non-empty). Provide JS only, optionally with first-line `// @exec: {\"yield_time_ms\": 10000, \"max_output_tokens\": 1000}`.";
const PRAGMA: &str = "// @exec:";
const FIELDS: &str = "supported fields `yield_time_ms` and `max_output_tokens`";
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// A tool scripts can call.
#[derive(Clone)]
pub struct Nested {
    pub declaration: Declaration,
    pub returns: Returns,
}

/// What a nested tool's promise resolves to.
#[derive(Clone, Debug, PartialEq)]
pub enum Returns {
    /// What the model would read, as a string.
    Text,
    /// Its structured result, with the schema its declaration gives if any.
    Object(Option<Value>),
}

impl Nested {
    pub fn name(&self) -> &str {
        self.declaration.name()
    }

    fn deferred(&self) -> bool {
        self.name().starts_with("mcp__")
            || self.name().starts_with("goals__")
            || self.name().starts_with("message_user__")
    }
    /// Whether it takes a string rather than an object.
    pub fn freeform(&self) -> bool {
        matches!(self.declaration, Declaration::Freeform { .. })
    }

    /// Its description and how a script calls it, as `ALL_TOOLS` lists it.
    pub fn describe(&self) -> String {
        let (description, input) = match &self.declaration {
            Declaration::Function {
                description,
                schema,
                ..
            } => (
                description.as_str(),
                format!("args: {}", typescript(schema)),
            ),
            Declaration::Freeform { description, .. } => {
                (description.as_str(), "input: string".into())
            }
            Declaration::ProviderTyped { .. } => ("", "args: unknown".into()),
        };
        let output = match &self.returns {
            Returns::Object(Some(schema)) => typescript(schema),
            _ => "unknown".into(),
        };
        format!(
            "{description}\n\nexec tool declaration:\n```ts\ndeclare const tools: {{ {}({input}): Promise<{output}>; }};\n```",
            identifier(self.name())
        )
    }
}

/// `exec`'s description over `tools`, in the order given.
pub fn exec(tools: &[Nested]) -> String {
    let mut sections = vec![
        EXEC.to_owned(),
        format!("Shared MCP Types:\n```ts\n{MCP_TYPES}\n```"),
    ];
    if tools.iter().any(Nested::deferred) {
        sections.push("Some deferred nested tools may be omitted from this description. They are still available on the global `tools` object and listed in `ALL_TOOLS`.\nTo find one, filter `ALL_TOOLS` by `name` and `description`.\n\nTool availability can change between calls.".into());
    }
    sections.extend(tools.iter().filter(|t| !t.deferred()).map(|tool| {
        let (name, global) = (tool.name(), identifier(tool.name()));
        let heading = if name == global {
            format!("### `{global}`")
        } else {
            format!("### `{global}` (`{name}`)")
        };
        format!("{heading}\n{}", tool.describe().trim())
    }));
    sections.join("\n\n")
}

/// The JavaScript name a tool goes by.
pub fn identifier(name: &str) -> String {
    let mut identifier: String = name
        .chars()
        .enumerate()
        .map(|(index, c)| {
            let valid = matches!(c, '_' | '$')
                || c.is_ascii_alphabetic()
                || (index > 0 && c.is_ascii_digit());
            if valid { c } else { '_' }
        })
        .collect();
    if identifier.is_empty() {
        identifier.push('_');
    }
    identifier
}

/// A script and the options on its first line.
#[derive(Debug, PartialEq)]
pub struct Source<'a> {
    pub code: &'a str,
    pub yield_time_ms: Option<u64>,
    pub max_output_tokens: Option<u64>,
}

/// Read `exec`'s input, with Codex's message for one it cannot run.
pub fn source(input: &str) -> Result<Source<'_>, String> {
    if input.trim().is_empty() {
        return Err(EMPTY_SOURCE.into());
    }
    let (first, rest) = input.split_once('\n').unwrap_or((input, ""));
    let Some(pragma) = first.trim_start().strip_prefix(PRAGMA) else {
        return Ok(Source {
            code: input,
            yield_time_ms: None,
            max_output_tokens: None,
        });
    };
    if rest.trim().is_empty() {
        return Err("exec pragma must be followed by JavaScript source on subsequent lines".into());
    }
    let object = || format!("exec pragma must be a JSON object with {FIELDS}");
    let pragma = pragma.trim();
    if pragma.is_empty() {
        return Err(object());
    }
    let options: Value = serde_json::from_str(pragma)
        .map_err(|error| format!("exec pragma must be valid JSON with {FIELDS}: {error}"))?;
    let options = options.as_object().ok_or_else(object)?;
    if let Some(key) = options
        .keys()
        .find(|key| !matches!(key.as_str(), "yield_time_ms" | "max_output_tokens"))
    {
        return Err(format!(
            "exec pragma only supports `yield_time_ms` and `max_output_tokens`; got `{key}`"
        ));
    }
    Ok(Source {
        code: rest,
        yield_time_ms: safe_integer(options, "yield_time_ms")?,
        max_output_tokens: safe_integer(options, "max_output_tokens")?,
    })
}

fn safe_integer(options: &Map<String, Value>, key: &str) -> Result<Option<u64>, String> {
    match options.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .filter(|number| *number <= MAX_SAFE_INTEGER)
            .map(Some)
            .ok_or_else(|| {
                format!("exec pragma field `{key}` must be a non-negative safe integer")
            }),
    }
}
