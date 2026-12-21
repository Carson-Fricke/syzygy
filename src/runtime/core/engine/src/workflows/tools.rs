//! The tools that launch a run and complete a phase of one.

use serde_json::{Map, Value, json};

use super::{
    definitions::{Definition, Launch},
    launch::prepare_launch,
};
use crate::{
    Agent, Kind, Pending, Tool, ToolContext, ToolError, ToolOutcome,
    agents::{
        COMPLETED, completion_argument, completion_parameters, denied, derived, rejected,
        tool_error,
    },
};

/// Launches a registered workflow run under the calling conversation and
/// answers at once with its handle; the run's outcome arrives later.
/// Arguments: `workflow`, the definition id, and `input`, an object.
pub struct LaunchTool;

impl LaunchTool {
    /// The argument schema: one branch per definition, each with its input
    /// schema.
    pub fn parameters(definitions: &[&Definition]) -> Value {
        if definitions.is_empty() {
            return json!({
                "type": "object",
                "properties": {"workflow": {"type": "string"}, "input": {"type": "object"}},
                "required": ["workflow", "input"],
            });
        }
        let branches: Vec<Value> = definitions
            .iter()
            .map(|definition| {
                json!({
                    "type": "object",
                    "properties": {
                        "workflow": {"const": definition.id},
                        "input": definition.input,
                    },
                    "required": ["workflow", "input"],
                    "additionalProperties": false,
                })
            })
            .collect();
        json!({"oneOf": branches})
    }
}

impl Tool for LaunchTool {
    fn call(
        &self,
        context: &ToolContext,
        arguments: &Map<String, Value>,
    ) -> Result<ToolOutcome, ToolError> {
        let Some(workflow) = arguments
            .get("workflow")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|workflow| !workflow.is_empty())
        else {
            return Ok(rejected("workflow must name a registered workflow"));
        };
        let input = arguments.get("input").cloned().unwrap_or_else(|| json!({}));
        if !input.is_object() {
            return Ok(rejected("workflow input must be an object"));
        }
        let engine = &context.engine;
        let caller = engine
            .conversation(&context.conversation)
            .map_err(tool_error)?;
        let id = derived("run", &caller.id, &context.call_id);
        let launch = Launch::new(workflow, input);
        let prepared =
            match prepare_launch(engine, &caller, id, launch, Some(context.call_id.clone()))
                .map_err(tool_error)?
            {
                Ok(prepared) => prepared,
                Err(denial) => return Ok(denied(denial)),
            };
        let mut result = Map::new();
        result.insert("executionId".into(), prepared.id.clone().into());
        result.insert("workflow".into(), prepared.definition.clone().into());
        result.insert("entry".into(), prepared.entry.clone().into());
        let pending = Pending {
            handle: prepared.id,
            kind: Kind::Workflow.as_str().into(),
            detail: json!({"workflow": prepared.definition, "entry": prepared.entry}),
        };
        let text = format!("Workflow '{}' started.", prepared.definition);
        Ok(ToolOutcome::pending(text, pending)
            .with_result(result)
            .with_append(prepared.creation))
    }
}

/// Completes the calling root agent's workflow phase. Only the phase's root
/// agent may: its attempt must be current and its completion derived under
/// the run's current steering epoch. The extension, the phase's required
/// fields and its routes check the completion; a rejection is a failure the
/// agent repairs. Argument: `completion`, an object.
pub struct PhaseCompleteTool;

impl PhaseCompleteTool {
    /// The argument schema: `completion`, shaped by the phase's contract.
    pub fn parameters(contract: Option<&Value>) -> Value {
        completion_parameters(contract)
    }
}

impl Tool for PhaseCompleteTool {
    fn call(
        &self,
        context: &ToolContext,
        arguments: &Map<String, Value>,
    ) -> Result<ToolOutcome, ToolError> {
        let engine = &context.engine;
        let agent = engine
            .conversation(&context.conversation)
            .map_err(tool_error)?;
        let executor = Agent::assignment(&agent)
            .and_then(|spec| spec.workflow)
            .is_some_and(|binding| binding.executor);
        if !executor {
            return Ok(rejected("phase completion requires the phase's root agent"));
        }
        let Some(completion) = completion_argument(arguments) else {
            return Ok(rejected("completion must be a non-empty JSON object"));
        };
        match engine
            .complete_phase(&agent.id, completion, Some(&context.invocation), None)
            .map_err(tool_error)?
        {
            Ok(fields) => Ok(ToolOutcome::ok(COMPLETED).terminal().with_result(fields)),
            Err(reason) => Ok(rejected(reason)),
        }
    }
}
