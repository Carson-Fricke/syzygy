//! The Messages wire: tool names, the exact request body, replay of settled
//! replies, and reading a finished message.

use std::collections::HashMap;

use serde_json::{Map, Value, json};
use syzygy_provider_projection::{Kind, Media, ToolNames, kind, media, token_usage};
use syzygy_runtime_contracts::model::{
    ErrorKind, FileRef, Files, ModelItem, ModelReply, OutputFormat, Part, ProviderError,
    ReplayScope, RequestOptions, Tool, ToolCall, ToolChoice, ToolInput, ToolResult, settled_calls,
};

use crate::{DEFAULT_MAX_TOKENS, PROVIDER, Settings};

fn invalid(message: &str) -> ProviderError {
    ProviderError::invalid(message)
}

/// What reading a message needs: the model and connection that scope its
/// replay evidence, and the request's tools by wire name.
pub(crate) struct Catalog {
    model: String,
    connection: String,
    naming: ToolNames,
    names: HashMap<String, (String, String)>,
    /// The Claude Code profile requests the clear-thinking policy.
    claude_code: bool,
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
pub(crate) fn prepare(
    model: &str,
    connection: &str,
    settings: &Settings,
    history: &[ModelItem],
    options: &RequestOptions,
    sources: &Sources<'_>,
) -> Result<(Catalog, Value), ProviderError> {
    if model.trim().is_empty() {
        return Err(invalid("Claude needs a model"));
    }
    let mut catalog = Catalog {
        model: model.into(),
        connection: connection.into(),
        naming: settings.tool_names,
        names: HashMap::new(),
        claude_code: options.context_management,
    };
    let mut tools = catalog.advertise(options)?;
    if catalog.claude_code && catalog.names.contains_key("ToolSearch") {
        catalog.defer(&mut tools, history)?;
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
            ModelItem::Developer(text) if catalog.claude_code => transcript.note(text),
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
    let messages = transcript.finish(catalog.claude_code, options.summarizing)?;
    let mut system: Vec<Value> = system
        .into_iter()
        .filter(|text| !text.trim().is_empty())
        .map(|text| json!({"type":"text","text":text}))
        .collect();
    if let Some(last) = system.last_mut() {
        last["cache_control"] = json!({"type":"ephemeral"});
    }
    let mut body = json!({
        "model": model,
        "max_tokens": options.max_output_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
        "stream": true,
    });
    if catalog.claude_code {
        if options.max_output_tokens.is_none() {
            body["max_tokens"] = json!(128000);
        }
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
    if catalog.claude_code {
        body["thinking"] = json!({"type":"adaptive","display":"omitted"});
    } else {
        body["thinking"] = json!({"type":"adaptive","display":"updates",
            "block_binding":{"prefix_mismatch_behavior":"drop_block"}});
        body["cache_control"] = json!({"type":"ephemeral"});
    }
    let mut output = Map::new();
    if let Some(effort) = &options.reasoning_effort {
        output.insert("effort".into(), effort.as_str().into());
    } else if catalog.claude_code {
        output.insert("effort".into(), "medium".into());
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

/// Messages in the order Claude reads them. Consecutive user content joins
/// one message, after any tool results, as the API requires.
#[derive(Default)]
struct Transcript {
    messages: Vec<Value>,
    notes: Vec<String>,
}

impl Transcript {
    fn note(&mut self, text: &str) {
        if !text.trim().is_empty() {
            self.notes.push(text.into());
        }
    }

    // A profile's environment and hook messages follow the user input
    // that caused them, before the next assistant message.
    fn flush_notes(&mut self) {
        if self.notes.is_empty() {
            return;
        }
        self.messages
            .push(json!({"role":"system","content":self.notes.join("\n\n")}));
        self.notes.clear();
    }

    /// Add user text. Blank text is not sent: the API refuses it.
    fn text(&mut self, text: &str) {
        if !text.trim().is_empty() {
            self.user(json!({"type":"text","text":text}));
        }
    }

    fn user(&mut self, block: Value) {
        if let Some(message) = self.messages.last_mut()
            && message["role"] == "user"
            && let Value::Array(content) = &mut message["content"]
        {
            content.push(block);
            return;
        }
        self.messages.push(json!({"role":"user","content":[block]}));
    }

    /// Change the effort from here on. Of several changes in a row only the
    /// newest matters.
    fn effort(&mut self, effort: &str) {
        self.messages
            .pop_if(|last| last["role"] == "system" && last.get("output_config").is_some());
        self.messages
            .push(json!({"role":"system","content":[],"output_config":{"effort":effort}}));
    }

    fn assistant(&mut self, content: Vec<Value>) {
        self.messages
            .push(json!({"role":"assistant","content":content}));
    }

    /// Claude answers the conversation's last user message or tool results.
    fn finish(mut self, profile: bool, summarizing: bool) -> Result<Vec<Value>, ProviderError> {
        self.flush_notes();
        if profile {
            for msg in self
                .messages
                .iter_mut()
                .rev()
                .skip(usize::from(summarizing))
            {
                if let Some(text) = msg["content"].as_str() {
                    msg["content"] = json!([{"type":"text","text":text}]);
                }
                if let Some(last) = msg["content"]
                    .as_array_mut()
                    .and_then(|blocks| blocks.last_mut())
                {
                    last["cache_control"] = json!({"type":"ephemeral"});
                    break;
                }
            }
        }
        let mut spoken = self.messages.iter().rev();
        match spoken.find(|message| message["role"] != "system") {
            Some(message) if message["role"] == "user" => Ok(self.messages),
            Some(_) => Err(invalid(
                "Claude needs a user message or tool results to answer",
            )),
            None => Err(invalid("empty conversation")),
        }
    }
}

/// Only a message that ended normally can offer calls. A limit or a refusal
/// may leave text and calls that look complete.
fn judge(message: &Value) -> Result<(), ProviderError> {
    match message["stop_reason"].as_str() {
        Some("end_turn" | "tool_use" | "stop_sequence") => Ok(()),
        Some(reason @ ("max_tokens" | "model_context_window_exceeded")) => Err(
            ProviderError::truncated(format!("Claude stopped at a limit ({reason})")),
        ),
        Some("refusal") => {
            let category = message["stop_details"]["category"].as_str();
            Err(ProviderError::filtered(match category {
                Some(category) => format!("Claude declined the request ({category})"),
                None => "Claude declined the request".to_owned(),
            }))
        }
        Some(reason) => Err(ProviderError::rejected(format!(
            "Claude stopped with {reason}"
        ))),
        None => Err(ProviderError::transient(
            "Claude's message ended without a stop reason",
        )),
    }
}

/// Read a native assistant message: its identity, text and calls. `tool`
/// names the tool behind a wire name; a call to any other name keeps the
/// model's name and no namespace, so the host can tell the model.
fn decode(
    message: &Value,
    tool: impl Fn(&str) -> Option<(String, String)>,
) -> Result<(String, String, Vec<ToolCall>), ProviderError> {
    if message["role"] != "assistant" {
        return Err(invalid("expected a native Claude assistant message"));
    }
    let id = field(message, "id")?.to_owned();
    let mut text = String::new();
    let mut calls = Vec::new();
    for block in message["content"]
        .as_array()
        .ok_or_else(|| invalid("unreadable Claude content"))?
    {
        match block["type"].as_str() {
            Some("text") => text.push_str(
                block["text"]
                    .as_str()
                    .ok_or_else(|| invalid("unreadable Claude text"))?,
            ),
            Some(
                "thinking"
                | "redacted_thinking"
                | "server_tool_use"
                | "web_search_tool_result"
                | "web_fetch_tool_result"
                | "code_execution_tool_result"
                | "bash_code_execution_tool_result"
                | "text_editor_code_execution_tool_result",
            ) => {}
            Some("tool_use") => {
                let wire = field(block, "name")?;
                let (namespace, name) = match tool(wire) {
                    Some((namespace, name)) => (Some(namespace).filter(|n| !n.is_empty()), name),
                    None => (None, wire.to_owned()),
                };
                if !block["input"].is_object() {
                    return Err(invalid("Claude tool input is not an object"));
                }
                calls.push(ToolCall {
                    call_id: field(block, "id")?.to_owned(),
                    namespace,
                    name,
                    input: ToolInput::Function {
                        arguments: block["input"].to_string(),
                    },
                });
            }
            _ => return Err(invalid("unsupported Claude content block")),
        }
    }
    if (message["stop_reason"] == "tool_use") != !calls.is_empty() {
        return Err(invalid("Claude's stop reason differs from its tool calls"));
    }
    Ok((id, text, calls))
}

fn field<'a>(value: &'a Value, name: &str) -> Result<&'a str, ProviderError> {
    value[name]
        .as_str()
        .filter(|text| !text.is_empty())
        .ok_or_else(|| ProviderError::invalid(format!("missing Claude {name}")))
}

/// Whether two calls are the same call: one identity, tool and input.
fn same_call(stored: &ToolCall, native: &ToolCall) -> bool {
    let input = |call: &ToolCall| match &call.input {
        ToolInput::Function { arguments } => serde_json::from_str::<Value>(arguments).ok(),
        ToolInput::Custom { .. } => None,
    };
    stored.call_id == native.call_id
        && stored.namespace == native.namespace
        && stored.name == native.name
        && input(stored).is_some_and(|stored| Some(stored) == input(native))
}

/// Only a successful ToolSearch can add deferred references to the catalog.
fn references<'a>(call: &ToolCall, result: &'a ToolResult) -> Option<Vec<&'a Value>> {
    if call.namespace.is_some()
        || call.name != "ToolSearch"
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
            Part::Json { value }
                if value["type"] == "tool_reference" && value["tool_name"].is_string() =>
            {
                Some(value)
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
    claude_code: bool,
) -> Result<Value, ProviderError> {
    let mut block = json!({"type":"tool_result","tool_use_id":call.call_id});
    // Claude Code returns a string for a native tool's single text result.
    // External tools, media and mixed results use ordered content blocks.
    if claude_code && let Some(items) = references(call, result) {
        block["content"] = json!(items);
    } else if claude_code
        && call.namespace.is_none()
        && (!matches!(call.name.as_str(), "Agent" | "SendMessage") || result.output.error)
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

/// How a request sends parts: text as text blocks, an image as an image
/// block and a PDF or text document as a document block. A stored file goes
/// by the id its upload to the Files API gave it while that upload lasts
/// past `until`, and otherwise inline. An audit names a stored file not
/// uploaded yet by its SHA-256 instead of reading it.
pub(crate) struct Sources<'a> {
    pub files: Option<&'a Files>,
    pub connection: &'a str,
    /// Milliseconds since the Unix epoch.
    pub until: u64,
    pub audit: bool,
}

impl Sources<'_> {
    /// Content blocks for parts. Blank text is not sent: the API refuses it.
    fn blocks(&self, parts: &[Part]) -> Result<Vec<Value>, ProviderError> {
        let mut blocks = Vec::new();
        for part in parts {
            match part {
                Part::Text { text } if text.trim().is_empty() => {}
                Part::Text { text } => blocks.push(json!({"type":"text","text":text})),
                Part::Json { value } => {
                    blocks.push(json!({"type":"text","text":value.to_string()}))
                }
                Part::File(file) => match self.stored(file) {
                    Some(block) => blocks.push(block),
                    None => blocks.extend(media(part, self.files)?.map(inline)),
                },
                _ => blocks.extend(media(part, self.files)?.map(inline)),
            }
        }
        Ok(blocks)
    }

    /// A stored file's block by reference: by its upload's id, or in an
    /// audit by its SHA-256. `None` sends it inline.
    fn stored(&self, file: &FileRef) -> Option<Value> {
        let kind = kind(&file.media_type)?;
        let files = self.files?;
        let source = match files.uploaded(self.connection, file, self.until) {
            Some(id) => json!({"type":"file","file_id":id}),
            None if self.audit => json!({"type":"stored_file","sha256":file.sha256}),
            None => return None,
        };
        Some(block(kind, source, file.name.as_deref()))
    }
}

fn block(kind: Kind, source: Value, name: Option<&str>) -> Value {
    let mut block = match kind {
        Kind::Image => return json!({"type":"image","source":source}),
        Kind::Pdf | Kind::Text => json!({"type":"document","source":source}),
    };
    if let Some(name) = name {
        block["title"] = name.into();
    }
    block
}

/// Inline media as a content block; a note is a text block.
fn inline(media: Media) -> Value {
    match media {
        Media::Image { media_type, data } => block(
            Kind::Image,
            json!({"type":"base64","media_type":media_type,"data":data}),
            None,
        ),
        Media::Pdf { data, name } => block(
            Kind::Pdf,
            json!({"type":"base64","media_type":"application/pdf","data":data}),
            name.as_deref(),
        ),
        Media::Text { text, name } => block(
            Kind::Text,
            json!({"type":"text","media_type":"text/plain","data":text}),
            name.as_deref(),
        ),
        Media::Note(text) => json!({"type":"text","text":text}),
    }
}

impl Catalog {
    /// Local control tools have handlers from the start. Their schemas
    /// enter the prompt only after a successful ToolSearch in this history.
    fn defer(
        &mut self,
        tools: &mut Vec<Value>,
        history: &[ModelItem],
    ) -> Result<(), ProviderError> {
        const CONTROLS: [&str; 10] = [
            "CronCreate",
            "CronDelete",
            "CronList",
            "EnterWorktree",
            "ExitWorktree",
            "Monitor",
            "SendMessage",
            "TaskStop",
            "WebFetch",
            "WebSearch",
        ];
        if !CONTROLS.iter().any(|name| self.names.contains_key(*name)) {
            return Ok(());
        }
        let mut loaded = std::collections::HashSet::new();
        for item in history {
            if let ModelItem::Assistant { reply, results } = item {
                for (call, result) in settled_calls(reply, results)? {
                    if let Some(items) = references(call, result) {
                        for item in items {
                            loaded.insert(
                                item["tool_name"]
                                    .as_str()
                                    .expect("validated reference")
                                    .to_owned(),
                            );
                        }
                    }
                }
            }
        }
        tools.retain_mut(|declaration| {
            let name = declaration["name"].as_str().unwrap_or_default();
            if !CONTROLS.contains(&name) {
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
        let index = tools
            .iter()
            .position(|t| t["name"] == "Write")
            .unwrap_or(tools.len());
        tools.insert(index,json!({"name":"DeferredToolPlaceholder","description":"Reserved placeholder that keeps deferred tool loading active; never call this tool.","input_schema":{"type":"object","properties":{}},"defer_loading":true}));
        Ok(())
    }
    fn wire_name(&self, namespace: &str, name: &str) -> String {
        self.naming
            .prefixed(if self.claude_code { "mcp__" } else { "" }, namespace, name)
    }
    fn scope(&self) -> ReplayScope<'_> {
        ReplayScope {
            provider: PROVIDER,
            model: &self.model,
            connection: &self.connection,
        }
    }

    fn seal(&self, message: Value) -> Value {
        self.scope()
            .seal(Map::from_iter([("message".to_owned(), message)]))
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
                descriptor["input_schema"] = function.parameters.clone();
                tools.push(descriptor);
            }
            // The compiler groups handlers by capability. Claude Code lists
            // its local tools by name in the cached prefix instead.
            if self.claude_code && namespace.top_level() {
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
            transcript.user(tool_result(call, result, sources, self.claude_code)?);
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
                ToolInput::Custom { input } => json!({ "input": input }),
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

    /// The native content of a settled reply, which must still read as that
    /// reply. The settled calls name their tools, so replay does not depend
    /// on which tools the current request offers.
    fn native(&self, reply: &ModelReply) -> Result<Vec<Value>, ProviderError> {
        let message = self
            .scope()
            .open(&reply.replay)?
            .get("message")
            .ok_or_else(|| invalid("Claude replay has no native message"))?;
        let settled: HashMap<String, (String, String)> = reply
            .calls
            .iter()
            .filter_map(|call| {
                let namespace = call.namespace.as_ref()?;
                let wire = self.wire_name(namespace, &call.name);
                Some((wire, (namespace.clone(), call.name.clone())))
            })
            .collect();
        let (id, text, calls) = decode(message, |wire| settled.get(wire).cloned())?;
        let same = id == reply.id
            && text == reply.text
            && calls.len() == reply.calls.len()
            && reply.calls.iter().zip(&calls).all(|(a, b)| same_call(a, b));
        if !same {
            return Err(invalid("Claude replay differs from the settled reply"));
        }
        Ok(message["content"].as_array().cloned().unwrap_or_default())
    }

    /// Read a finished message. A call to a tool this request did not offer
    /// keeps the model's name and no namespace.
    pub(crate) fn reply(&self, message: Value) -> Result<ModelReply, ProviderError> {
        let usage = token_usage(&message["usage"]);
        let read =
            judge(&message).and_then(|()| decode(&message, |wire| self.names.get(wire).cloned()));
        let replay = self.seal(message);
        match read {
            Ok((id, text, calls)) => Ok(ModelReply {
                id,
                text,
                calls,
                usage: usage.map(Box::new),
                replay,
            }),
            Err(error) => Err(error.with_usage(usage).with_evidence(replay)),
        }
    }

    /// Keep what arrived before a stream failed: the message so far, its
    /// usage, and a limit or refusal that stopped it first.
    pub(crate) fn failure(&self, error: ProviderError, partial: Value) -> ProviderError {
        if partial.is_null() {
            return error;
        }
        let error = match judge(&partial) {
            Err(stopped) if matches!(stopped.kind, ErrorKind::Truncated | ErrorKind::Filtered) => {
                stopped
            }
            _ => error,
        };
        error
            .with_usage(token_usage(&partial["usage"]))
            .with_evidence(self.seal(partial))
    }
}
