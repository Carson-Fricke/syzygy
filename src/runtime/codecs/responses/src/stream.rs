//! Assemble Responses events independently of WebSocket or HTTP delivery.
use crate::Error;
use serde_json::Value;
use std::collections::BTreeMap;
use syzygy_runtime_contracts::{
    OutputChannel, OutputDelta,
    model::{AssignmentTool, Frame, ModelReply, ProviderBinding},
};

/// Streamed item fields that the terminal output must repeat unchanged.
const ITEM_FIELDS: [&str; 7] = [
    "type",
    "id",
    "call_id",
    "name",
    "namespace",
    "arguments",
    "input",
];

pub enum Step<'a> {
    Pending,
    Frame(Frame),
    /// Normalized event kind. The adapter handles HTTP status and retry policy.
    Failed(&'a str),
}

pub struct Decoder {
    items: BTreeMap<u64, Value>,
    response_id: Option<String>,
    usage: Option<Value>,
    require_created: bool,
    binding: ProviderBinding,
}

impl Decoder {
    pub fn new(binding: ProviderBinding, require_created: bool) -> Self {
        Self {
            items: BTreeMap::new(),
            response_id: None,
            usage: None,
            require_created,
            binding,
        }
    }
    pub fn binding(&self) -> &ProviderBinding {
        &self.binding
    }
    pub fn response_id(&self) -> Option<&str> {
        self.response_id.as_deref()
    }
    pub fn usage(&self) -> Option<&Value> {
        self.usage.as_ref()
    }
    /// Output deltas and the completed reply become frames. Other events only
    /// update the stream's state.
    pub fn push<'a>(
        &mut self,
        event: &'a Value,
        assignments: &[AssignmentTool],
    ) -> Result<Step<'a>, Error> {
        let kind = event["type"]
            .as_str()
            .ok_or(Error::Invalid("Responses event is missing its type"))?;
        self.track_identity(kind, event)?;
        let response = &event["response"];
        if let Some(usage) = response["usage"]
            .as_object()
            .or_else(|| event["usage"].as_object())
        {
            self.usage = Some(Value::Object(usage.clone()));
        }
        // Some streams include an incomplete status in the terminal response
        // itself. Check it before decoding any returned calls.
        let kind = match (kind, response["status"].as_str()) {
            ("response.completed", Some("incomplete")) => "response.incomplete",
            ("response.completed", Some("failed" | "cancelled")) => "response.failed",
            _ => kind,
        };
        Ok(match kind {
            "response.output_text.delta" | "response.refusal.delta" => {
                Step::Frame(output_delta(event, OutputChannel::Text)?)
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                Step::Frame(output_delta(event, OutputChannel::Reasoning)?)
            }
            "response.output_item.done" => {
                self.item_done(event)?;
                Step::Pending
            }
            "response.completed" => {
                Step::Frame(Frame::Completed(self.completed(response, assignments)?))
            }
            "response.failed" | "response.incomplete" | "error" => Step::Failed(kind),
            _ => Step::Pending,
        })
    }

    /// Every event belongs to one response. Without a Content-Type header, the
    /// stream must identify itself before any output can escape the adapter.
    fn track_identity(&mut self, kind: &str, event: &Value) -> Result<(), Error> {
        let id = event["response"]["id"]
            .as_str()
            .or_else(|| event["response_id"].as_str());
        if self.require_created {
            if kind != "response.created" || id.is_none_or(str::is_empty) {
                return Err(Error::Invalid(
                    "Responses stream without a content type must start with response.created and a response ID",
                ));
            }
            self.require_created = false;
        }
        if let Some(id) = id {
            if self.response_id.as_deref().is_some_and(|known| known != id) {
                return Err(Error::Invalid("Responses stream mixed response IDs"));
            }
            self.response_id.get_or_insert_with(|| id.to_owned());
        }
        Ok(())
    }

    fn item_done(&mut self, event: &Value) -> Result<(), Error> {
        let index = event["output_index"].as_u64().ok_or(Error::Invalid(
            "completed Responses item is missing its index",
        ))?;
        if !event["item"].is_object() || self.items.insert(index, event["item"].clone()).is_some() {
            return Err(Error::Invalid(
                "invalid or duplicate completed Responses item",
            ));
        }
        Ok(())
    }

    /// Codex can send all items via output_item.done and finish with output: [].
    /// When the terminal event repeats output, it must agree with the stream.
    fn completed(
        &mut self,
        response: &Value,
        assignments: &[AssignmentTool],
    ) -> Result<ModelReply, Error> {
        let id = string(&response["id"])?;
        let output = match response.get("output") {
            Some(Value::Array(output)) if !output.is_empty() => {
                let agrees = |(index, item): (&u64, &Value)| {
                    let terminal = usize::try_from(*index)
                        .ok()
                        .and_then(|index| output.get(index));
                    terminal.is_some_and(|terminal| {
                        ITEM_FIELDS.iter().all(|field| {
                            item.get(field)
                                .is_none_or(|value| terminal.get(field) == Some(value))
                        })
                    })
                };
                if !self.items.iter().all(agrees) {
                    return Err(Error::Invalid(
                        "terminal Responses output differed from the streamed item",
                    ));
                }
                output.clone()
            }
            Some(Value::Array(_)) | None => {
                if self.items.keys().copied().ne(0..self.items.len() as u64) {
                    return Err(Error::Invalid("Responses stream skipped a completed item"));
                }
                std::mem::take(&mut self.items).into_values().collect()
            }
            Some(_) => return Err(Error::Invalid("invalid terminal Responses output")),
        };
        if id.is_empty() || output.iter().any(|item| !item["type"].is_string()) {
            return Err(Error::Invalid(
                "completed Responses stream has invalid output or identity",
            ));
        }
        crate::reply(
            &self.binding,
            id.to_owned(),
            output,
            self.usage.clone(),
            assignments,
        )
    }
}

fn string(value: &Value) -> Result<&str, Error> {
    value
        .as_str()
        .ok_or(Error::Invalid("Responses event is missing a string field"))
}

fn output_delta(event: &Value, channel: OutputChannel) -> Result<Frame, Error> {
    Ok(Frame::Delta(OutputDelta {
        channel,
        text: string(&event["delta"])?.to_owned(),
    }))
}
