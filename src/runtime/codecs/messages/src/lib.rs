//! The Messages wire: tool names, the exact request body, replay of settled
//! replies, and reading a finished message.

mod stream;
pub use stream::{Assembler, Step};

mod continuation;
mod reply;
mod schema;
mod sources;
mod transcript;

pub use sources::Sources;
use syzygy_runtime_contracts::model::ProviderOutcome;

/// Recognized terminal reasons for hosts receiving already-decoded completions.
pub fn finish_outcome(reason: &str) -> Option<ProviderOutcome> {
    match reason {
        "end_turn" | "tool_use" | "stop_sequence" => Some(ProviderOutcome::Completed),
        "max_tokens" | "model_context_window_exceeded" => Some(ProviderOutcome::Truncated),
        "refusal" => Some(ProviderOutcome::Filtered),
        _ => None,
    }
}

pub use continuation::Paused;
use std::collections::HashMap;

use serde_json::{Map, Value, json};
use syzygy_provider_projection::{Kind, Media, ToolNames, kind, media, token_usage};
use syzygy_runtime_contracts::model::{
    Discovery, ErrorKind, FileRef, Files, ModelItem, ModelReply, OutputFormat, Part, Presentation,
    ProviderError, ReplayScope, RequestOptions, Tool, ToolCall, ToolChoice, ToolInput, ToolResult,
    settled_calls,
};

use syzygy_runtime_contracts::model::WireContract;

/// The longest reply a request allows when it sets no limit.
pub const DEFAULT_MAX_TOKENS: u32 = 64_000;

pub const fn contract(subscription: bool) -> WireContract {
    WireContract::new(
        if subscription {
            "Claude Code Messages"
        } else {
            "Anthropic Messages"
        },
        1,
    )
}

/// Resolved defaults and representation supplied by the provider.
pub struct Format<'a> {
    pub replay_provider: &'a str,
    pub tool_names: ToolNames,
    pub output_limit: u32,
    pub default_reasoning: Option<String>,
    pub billing_header: Option<&'a str>,
}

fn invalid(message: &str) -> ProviderError {
    ProviderError::invalid(message)
}

/// What reading a message needs: the model and connection that scope its
/// replay evidence, and the request's tools by wire name.
pub struct Catalog {
    replay_provider: String,
    model: String,
    connection: String,
    naming: ToolNames,
    names: HashMap<String, (String, String)>,
    presentation: Presentation,
}

/// The exact request body for a response to `history`, and the catalogue
/// that reads the response. Options were checked against the adapter's
/// capabilities, so every tool is a function tool.
///
/// The instructions and the developer messages before the conversation are
/// the system prompt. A later developer message is a `<system-reminder>` in
/// the conversation, where Claude's own harness puts its reminders, so the
/// system prompt and every earlier message stay as they were sent: what keeps
/// the prompt cache and the replayed thinking valid.
pub fn prepare(
    model: &str,
    settings: Format<'_>,
    history: &[ModelItem],
    options: &RequestOptions,
    sources: &Sources<'_>,
) -> Result<(Catalog, Value), ProviderError> {
    if model.trim().is_empty() {
        return Err(invalid("Claude needs a model"));
    }
    let mut catalog = Catalog {
        model: model.into(),
        connection: sources.connection.into(),
        replay_provider: settings.replay_provider.into(),
        naming: settings.tool_names,
        names: HashMap::new(),
        presentation: options.presentation.clone(),
    };
    let mut tools = catalog.advertise(options)?;
    if let Some(discovery) = &options.presentation.discovery
        && catalog.names.contains_key(&discovery.search)
    {
        catalog.defer(&mut tools, history, discovery)?;
    }
    use syzygy_runtime_contracts::model::ProviderTool;
    for ability in &options.provider_tools {
        let tool = match ability {
            ProviderTool::WebSearch {
                allowed_domains,
                blocked_domains,
            } => {
                let mut search = json!({"type":"web_search_20250305","name":"web_search"});
                if !blocked_domains.is_empty() {
                    if !allowed_domains.is_empty() {
                        return Err(invalid("both allowed and blocked web domains"));
                    }
                    search["blocked_domains"] = json!(blocked_domains);
                }
                if !allowed_domains.is_empty() {
                    search["allowed_domains"] = json!(allowed_domains)
                }
                search
            }
            ProviderTool::WebFetch => json!({"type":"web_fetch_20250910","name":"web_fetch"}),
            ProviderTool::CodeExecution => {
                json!({"type":"code_execution_20260120","name":"code_execution"})
            }
        };
        if tools.iter().any(|t| t["name"] == tool["name"]) {
            return Err(invalid("duplicate hosted tool"));
        }
        tools.push(tool)
    }
    let mut system: Vec<&str> = options.instructions.as_deref().into_iter().collect();
    let mut transcript = Transcript::default();
    for item in history {
        match item {
            ModelItem::Developer(text) if catalog.presentation.turn_notes => transcript.note(text),
            ModelItem::Developer(text) if transcript.messages.is_empty() => system.push(text),
            ModelItem::Developer(text) => {
                transcript.text(&format!("<system-reminder>\n{text}\n</system-reminder>"))
            }
            ModelItem::Reasoning(effort) => transcript.effort(effort),
            ModelItem::User(parts) | ModelItem::Agent { parts, .. } => {
                for block in sources.blocks(parts)? {
                    transcript.user(block);
                }
            }
            ModelItem::Assistant { reply, results } => {
                transcript.flush_notes();
                catalog.assistant(reply, results, sources, &mut transcript)?
            }
        }
    }
    let messages = transcript.finish(catalog.presentation.cache_last_turn, options.summarizing)?;
    let mut system: Vec<Value> = system
        .into_iter()
        .filter(|text| !text.trim().is_empty())
        .map(|text| json!({"type":"text","text":text}))
        .collect();
    // IMPORTANT PRODUCTION CODE - do not modify without explicitly asking the user
    let billing = settings.billing_header.is_some();
    if let Some(header) = settings.billing_header {
        system.insert(0, json!({"type":"text","text": header}));
    }
    let cache = !(billing && system.len() == 1);
    if let Some(last) = system.last_mut()
        && cache
    {
        last["cache_control"] = json!({"type":"ephemeral"});
    }
    let mut body = json!({
        "model": model,
        "max_tokens": options.max_output_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
        "stream": true,
    });
    if catalog.presentation.use_model_defaults && options.max_output_tokens.is_none() {
        body["max_tokens"] = json!(settings.output_limit);
    }
    if options.context_management {
        body["context_management"] =
            json!({"edits":[{"type":"clear_thinking_20251015","keep":"all"}]});
    }
    if options.fast {
        body["speed"] = "fast".into();
    }
    if !system.is_empty() {
        body["system"] = system.into();
    }
    match (options.tool_choice, tools.is_empty()) {
        (ToolChoice::Required, true) => {
            return Err(invalid("a required tool call needs tools to call"));
        }
        (_, true) => {}
        (choice, false) => {
            body["tools"] = tools.into();
            match choice {
                ToolChoice::Auto => {}
                ToolChoice::None => body["tool_choice"] = json!({"type":"none"}),
                ToolChoice::Required => body["tool_choice"] = json!({"type":"any"}),
            }
        }
    }
    // Subscription requests do not advertise the display-updates and
    // block-binding betas. Hosted tools also use this transport, even
    // though their isolated requests have no Claude Code context.
    if catalog.presentation.omit_thinking || billing {
        body["thinking"] = json!({"type":"adaptive","display":"omitted"});
    } else {
        body["thinking"] = json!({"type":"adaptive","display":"updates",
            "block_binding":{"prefix_mismatch_behavior":"drop_block"}});
        body["cache_control"] = json!({"type":"ephemeral"});
    }
    let mut output = Map::new();
    if let Some(effort) = &options.reasoning_effort {
        output.insert("effort".into(), effort.as_str().into());
    } else if catalog.presentation.use_model_defaults
        && let Some(effort) = settings.default_reasoning
    {
        output.insert("effort".into(), effort.into());
    }
    match &options.output_format {
        None | Some(OutputFormat::Text) => {}
        Some(OutputFormat::JsonSchema { schema, .. }) => {
            output.insert(
                "format".into(),
                json!({"type":"json_schema","schema":schema}),
            );
        }
        Some(OutputFormat::JsonObject) => {
            return Err(invalid(
                "Claude holds a reply to a JSON schema, not to any JSON object",
            ));
        }
    }
    if !output.is_empty() {
        body["output_config"] = output.into();
    }
    body["messages"] = messages.into();
    Ok((catalog, body))
}

use transcript::Transcript;

/// References may only be produced by the registered discovery tool.
fn references<'a>(
    call: &ToolCall,
    result: &'a ToolResult,
    discovery: &Discovery,
) -> Option<Vec<&'a str>> {
    if call.namespace.is_some()
        || call.name != discovery.search
        || result.output.error
        || result.output.parts.is_empty()
    {
        return None;
    }
    result
        .output
        .parts
        .iter()
        .map(|part| match part {
            Part::ToolReference { name } => Some(name.as_str()),
            // Read references in transcripts from versions predating structured parts.
            Part::Json { value } if value["type"] == "tool_reference" => {
                value["tool_name"].as_str()
            }
            _ => None,
        })
        .collect()
}

/// A tool's result as a `tool_result` block: its parts in order as content
/// blocks, and `is_error` when the call failed. A result with no content
/// sends none.
fn tool_result(
    call: &ToolCall,
    result: &ToolResult,
    sources: &Sources<'_>,
    presentation: &Presentation,
) -> Result<Value, ProviderError> {
    let mut block = json!({"type":"tool_result","tool_use_id":call.call_id});
    // Claude Code returns a string for a native tool's single text result.
    // External tools, media and mixed results use ordered content blocks.
    if let Some(discovery) = &presentation.discovery
        && let Some(items) = references(call, result, discovery)
    {
        block["content"] = items
            .into_iter()
            .map(|name| json!({"type":"tool_reference","tool_name":name}))
            .collect();
    } else if presentation.compact_text
        && call.namespace.is_none()
        && (!presentation.block_results.contains(&call.name) || result.output.error)
        && let [Part::Text { text }] = result.output.parts.as_slice()
        && !text.trim().is_empty()
    {
        block["content"] = text.as_str().into();
    } else {
        let content = sources.blocks(&result.output.parts)?;
        if !content.is_empty() {
            block["content"] = content.into();
        }
    }
    if result.output.error {
        block["is_error"] = true.into();
    }
    Ok(block)
}

impl Catalog {
    /// Local control tools have handlers from the start. Their schemas
    /// enter the prompt only after successful discovery in this history.
    fn defer(
        &mut self,
        tools: &mut Vec<Value>,
        history: &[ModelItem],
        discovery: &Discovery,
    ) -> Result<(), ProviderError> {
        if !discovery
            .deferred
            .iter()
            .any(|name| self.names.contains_key(name))
        {
            return Ok(());
        }
        if discovery
            .placeholder
            .as_ref()
            .is_some_and(|p| self.names.contains_key(&p.name))
        {
            return Err(invalid(
                "discovery placeholder conflicts with a registered tool",
            ));
        }
        let mut loaded = std::collections::HashSet::new();
        for item in history {
            if let ModelItem::Assistant { reply, results } = item {
                for (call, result) in settled_calls(reply, results)? {
                    if let Some(items) = references(call, result, discovery) {
                        loaded.extend(items);
                    }
                }
            }
        }
        tools.retain_mut(|declaration| {
            let name = declaration["name"].as_str().unwrap_or_default();
            if !discovery.deferred.iter().any(|n| n == name) {
                return true;
            }
            if loaded.contains(name) {
                declaration["defer_loading"] = true.into();
                true
            } else {
                self.names.remove(name);
                false
            }
        });
        if let Some(placeholder) = &discovery.placeholder {
            let index = tools
                .iter()
                .position(|t| t["name"] == placeholder.before)
                .unwrap_or(tools.len());
            tools.insert(
                index,
                json!({
                    "name":placeholder.name,
                    "description":placeholder.description,
                    "input_schema":{"type":"object","properties":{}},
                    "defer_loading":true
                }),
            );
        }
        Ok(())
    }
    fn wire_name(&self, namespace: &str, name: &str) -> String {
        self.naming
            .prefixed(&self.presentation.namespace_prefix, namespace, name)
    }
    /// Name each function tool for the wire and describe it. Tools go
    /// without `strict`, as Claude's own harness sends them: strict schemas
    /// refuse common keywords, and every call's arguments are checked against
    /// the full schema before its tool runs.
    fn advertise(&mut self, options: &RequestOptions) -> Result<Vec<Value>, ProviderError> {
        let mut tools = Vec::new();
        for namespace in &options.tools {
            let start = tools.len();
            for tool in &namespace.tools {
                let Tool::Function(function) = tool else {
                    continue;
                };
                let wire = self.wire_name(&namespace.name, &function.name);
                let owner = (namespace.name.clone(), function.name.clone());
                if self.names.insert(wire.clone(), owner).is_some() {
                    return Err(invalid("Claude tool names conflict"));
                }
                if let Some(kind) = options.typed_tools.get(&wire) {
                    if !namespace.name.is_empty()
                        || (kind.as_str(), wire.as_str()) != ("bash_20250124", "bash")
                    {
                        return Err(invalid("unsupported Messages native declaration"));
                    }
                    tools.push(json!({"type":kind,"name":wire}));
                    continue;
                }
                let mut descriptor = json!({"name":wire});
                if !function.description.is_empty() {
                    descriptor["description"] = function.description.as_str().into();
                }
                descriptor["input_schema"] = schema::input(&wire, &function.parameters)?;
                tools.push(descriptor);
            }
            // The compiler groups handlers by capability. Claude Code lists
            // its local tools by name in the cached prefix instead.
            if self.presentation.sorted_tools && namespace.top_level() {
                tools[start..].sort_unstable_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
            }
        }
        if options
            .typed_tools
            .keys()
            .any(|name| !self.names.contains_key(name))
        {
            return Err(invalid("native declaration has no handler"));
        }
        Ok(tools)
    }

    /// Render a settled reply, then its tool results. A reply with native
    /// evidence goes back exactly as Claude sent it, thinking included.
    fn assistant(
        &self,
        reply: &ModelReply,
        results: &[ToolResult],
        sources: &Sources<'_>,
        transcript: &mut Transcript,
    ) -> Result<(), ProviderError> {
        let content = if reply.replay.is_null() {
            self.written(reply)?
        } else {
            self.native(reply)?
        };
        if !content.is_empty() {
            transcript.assistant(content);
        }
        for (call, result) in settled_calls(reply, results)? {
            transcript.user(tool_result(call, result, sources, &self.presentation)?);
        }
        Ok(())
    }

    /// The content of a reply with no native evidence, such as one a host
    /// wrote: its text and calls.
    fn written(&self, reply: &ModelReply) -> Result<Vec<Value>, ProviderError> {
        let mut content = Vec::new();
        if !reply.text.trim().is_empty() {
            content.push(json!({"type":"text","text":reply.text}));
        }
        for call in &reply.calls {
            // Another model's free-form input reads as the one string a
            // free-form tool takes when offered as a function.
            let input = match &call.input {
                ToolInput::Function { arguments } => serde_json::from_str::<Value>(arguments)
                    .ok()
                    .filter(Value::is_object)
                    .ok_or_else(|| invalid("a tool call's arguments must be a JSON object"))?,
                ToolInput::Custom { input } => {
                    Value::Object(syzygy_runtime_contracts::model::freeform_object(input))
                }
            };
            // A call to a tool the model was not offered keeps its name.
            let name = match &call.namespace {
                Some(namespace) => self.wire_name(namespace, &call.name),
                None => call.name.clone(),
            };
            content.push(json!({"type":"tool_use","id":call.call_id,"name":name,"input":input}));
        }
        Ok(content)
    }
}
