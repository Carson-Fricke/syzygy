//! Recover arguments, dispatch against the registered schema and settle the result.
use super::*;

/// One call's settled outcome.
pub(crate) struct Execution {
    pub ok: bool,
    pub text: String,
    pub parts: Vec<Part>,
    pub result: Map<String, Value>,
    pub failure: Option<Value>,
    /// The violations, when the arguments broke the schema.
    pub invalid: Option<String>,
    pub terminal: bool,
    pub pending: Option<Pending>,
    pub effects: Vec<ToolEffect>,
    pub appends: Vec<Append>,
    pub operation: Option<Operation>,
    pub arguments: Option<Map<String, Value>>,
    /// Why the handler stopped the turn, when it did: nothing is recorded.
    pub stop: Option<String>,
}

impl Execution {
    /// A failure the engine records for a call. Its result carries the
    /// failure; the text the model reads is only what a tool said, so a
    /// call that never reported anything says nothing.
    pub fn failure(
        kind: &str,
        message: String,
        tool: &str,
        settlement: Settlement,
        detail: Map<String, Value>,
    ) -> Self {
        let mut failure = Map::new();
        failure.insert("kind".into(), kind.into());
        failure.insert("message".into(), message.into());
        failure.insert("tool".into(), tool.into());
        failure.insert("certainty".into(), certainty(settlement.certainty).into());
        failure.insert("retry_safe".into(), settlement.retry_safe.into());
        for (key, value) in detail {
            failure.entry(key).or_insert(value);
        }
        Self {
            ok: false,
            text: String::new(),
            parts: Vec::new(),
            result: Map::new(),
            failure: Some(Value::Object(failure)),
            invalid: None,
            terminal: false,
            pending: None,
            effects: Vec::new(),
            appends: Vec::new(),
            operation: None,
            arguments: None,
            stop: None,
        }
    }

    /// A call that never ran.
    pub fn skipped(kind: &str, message: &str, tool: &str) -> Self {
        Self::failure(
            kind,
            message.into(),
            tool,
            Operation::default().raised(false),
            Map::new(),
        )
    }

    /// A call that ran but whose result was never recorded.
    pub fn interrupted(tool: &str, intent: Option<&str>) -> Self {
        let settlement = Settlement {
            certainty: Certainty::UnknownOutcome,
            retry_safe: false,
        };
        let message = "tool execution was interrupted before its result was recorded";
        let message = match intent {
            Some(hint) => format!("{message}. {hint}"),
            None => message.into(),
        };
        Self::failure("interrupted", message, tool, settlement, Map::new())
    }
}

pub(crate) fn certainty(certainty: Certainty) -> &'static str {
    match certainty {
        Certainty::NotStarted => "not_started",
        Certainty::ObservedFailure => "observed_failure",
        Certainty::UnknownOutcome => "unknown_outcome",
    }
}

pub(crate) fn operation_name(operation: Operation) -> &'static str {
    match operation {
        Operation::Read => "read",
        Operation::Write => "write",
        Operation::Execute => "execute",
        Operation::Interact => "interact",
    }
}

/// The JSON object a model meant, even when it wrapped it in prose or a
/// fence. Empty arguments are an empty object.
pub(crate) fn arguments(raw: &str) -> Option<Map<String, Value>> {
    let raw = raw.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c));
    if raw.is_empty() {
        return Some(Map::new());
    }
    let document = match serde_json::from_str::<Value>(raw) {
        Ok(document) => Some(document),
        Err(_) => first_document(raw, |candidate| {
            Ok::<_, Infallible>(serde_json::from_str::<Value>(candidate).ok())
        })
        .unwrap_or(None),
    };
    match document {
        Some(Value::Object(arguments)) => Some(arguments),
        _ => None,
    }
}

/// A free-form tool's arguments: the model's text as `input`. A model
/// offered the tool as a function sends that object itself.
fn freeform_arguments(raw: &str) -> Map<String, Value> {
    if let Ok(Value::Object(object)) = serde_json::from_str::<Value>(raw)
        && object.len() == 1
        && object.get("input").is_some_and(Value::is_string)
    {
        return object;
    }
    syzygy_runtime_contracts::model::freeform_object(raw)
}

/// Run one call: recover its arguments, check them, run the handler and
/// settle what it reports.
pub(crate) fn execute(tools: &ToolSet, request: &ToolRequest, context: &ToolContext) -> Execution {
    let name = request.name();
    let recovered = if tools.freeform(name) {
        Some(freeform_arguments(request.arguments()))
    } else {
        arguments(request.arguments())
    };
    let Some(arguments) = recovered else {
        return Execution::failure(
            "tool",
            "tool arguments were not a JSON object".into(),
            name,
            Operation::default().raised(false),
            Map::from_iter([("invalid_object".into(), Value::Bool(true))]),
        );
    };
    let operation = tools.catalog.get(name).map(|tool| tool.operation);
    let value = Value::Object(arguments.clone());
    let dispatched = tools.catalog.dispatch(
        name,
        &value,
        || true,
        |handler| handler.tool.call(context, &arguments),
    );
    let mut execution = match dispatched {
        Dispatched::Finished(outcome) => settle(outcome, operation.unwrap_or_default(), name),
        Dispatched::Refused(refusal) => refused(&refusal, name),
        Dispatched::Failed { error, settlement } => {
            let stop = error.stop.then(|| error.message.clone());
            let mut failed =
                Execution::failure("tool", error.message, name, settlement, Map::new());
            failed.stop = stop;
            failed
        }
    };
    execution.operation = operation;
    execution.arguments = Some(arguments);
    execution
}

fn refused(refusal: &Refusal, name: &str) -> Execution {
    let mut detail = Map::new();
    let mut invalid = None;
    if let Refusal::InvalidArguments(violations) = refusal {
        let list: Vec<Value> = violations
            .iter()
            .map(|violation| json!({"path": violation.path, "message": violation.message}))
            .collect();
        invalid = Some(canonical_json(&Value::Array(list.clone())));
        detail.insert("violations".into(), Value::Array(list));
    }
    let mut execution = Execution::failure(
        refusal.kind(),
        refusal.message(name),
        name,
        refusal.settlement(),
        detail,
    );
    execution.invalid = invalid;
    execution
}

fn settle(outcome: ToolOutcome, operation: Operation, name: &str) -> Execution {
    if !outcome.ok {
        let failure = outcome
            .failure
            .unwrap_or_else(|| ToolFailure::new("tool", outcome.text.clone()));
        let settlement = operation.reported(failure.certainty);
        let mut execution = Execution::failure(
            &failure.kind,
            failure.message,
            name,
            settlement,
            failure.detail,
        );
        execution.text = outcome.text;
        execution.parts = outcome.parts;
        execution.result = outcome.result;
        execution.effects = outcome.effects;
        execution.appends = outcome.appends;
        return execution;
    }
    Execution {
        ok: true,
        text: outcome.text,
        parts: outcome.parts,
        result: outcome.result,
        failure: None,
        invalid: None,
        terminal: outcome.terminal,
        pending: outcome.pending,
        effects: outcome.effects,
        appends: outcome.appends,
        operation: None,
        arguments: None,
        stop: None,
    }
}

/// The result message's text and structured result for a call. Parts the
/// model reads after the text are the result's `parts`.
pub(crate) fn receipt(name: &str, execution: &Execution) -> (String, Map<String, Value>) {
    let mut result = execution.result.clone();
    let text = if execution.text.chars().count() <= 512 {
        execution.text.clone()
    } else {
        result
            .entry("text")
            .or_insert_with(|| execution.text.clone().into());
        format!("{name} result")
    };
    if !execution.parts.is_empty() {
        let parts = serde_json::to_value(&execution.parts).unwrap_or(Value::Null);
        result.insert(PARTS.into(), parts);
    }
    result.insert("ok".into(), execution.ok.into());
    if let Some(failure) = &execution.failure {
        result.insert("failure".into(), failure.clone());
    }
    if let Some(operation) = execution.operation {
        result.insert("operation".into(), operation_name(operation).into());
    }
    if let Some(arguments) = &execution.arguments {
        result.insert("arguments".into(), Value::Object(arguments.clone()));
    }
    if execution.terminal {
        result.insert("terminal".into(), true.into());
    }
    if let Some(pending) = &execution.pending {
        result.insert(
            "pending".into(),
            json!({"handle": pending.handle, "kind": pending.kind}),
        );
    }
    (text, result)
}
