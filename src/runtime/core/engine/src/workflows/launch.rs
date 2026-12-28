//! Launching a run: checking what a caller asks for, and landing it.

use serde_json::json;
use syzygy_runtime_storage::{NewEntry, Write};

use super::{
    definitions::{Launch, Launched},
    ledger::LaunchBody,
};
use crate::{
    Append, Conversation, Delivery, Denial, Engine, Error, Kind,
    agents::{ancestors, check_limits, creation, derived, fresh, incoming, lifecycle, valid_id},
    entries::{self, kinds::LAUNCH, sources::OPERATOR},
    read::Awaiting,
};

/// The launch a caller asks for, checked and ready to land.
pub(super) struct LaunchPlan {
    pub id: String,
    pub definition: String,
    pub entry: String,
    pub creation: Append,
}

pub(super) fn prepare_launch(
    engine: &Engine,
    caller: &Conversation,
    id: String,
    mut launch: Launch,
    call: Option<String>,
) -> Result<Result<LaunchPlan, Denial>, Error> {
    if lifecycle(engine, caller)?.terminal() {
        let message = format!("{} has ended and cannot launch a workflow", caller.id);
        return Ok(Err(Denial::new("ended", message)));
    }
    let Some(definition) = engine
        .host()
        .workflow(&launch.definition)
        .map_err(Error::host)?
    else {
        let message = format!("unknown workflow: {}", launch.definition);
        return Ok(Err(Denial::new("unknown_workflow", message)));
    };
    let structure = match super::WorkflowStructure::capture(&definition) {
        Ok(value) => value,
        Err(error) => return Ok(Err(Denial::new("invalid_workflow", error.to_string()))),
    };
    if launch.input.is_null() {
        launch.input = json!({});
    }
    if !launch.input.is_object() {
        return Ok(Err(Denial::new(
            "input",
            "workflow input must be an object",
        )));
    }
    if let Err(reason) = definition.extension.validate_launch(&mut launch) {
        return Ok(Err(Denial::new("rejected", reason)));
    }
    let entry = launch
        .entry
        .clone()
        .unwrap_or_else(|| definition.initial.clone());
    if entry != definition.initial && !definition.entries.contains(&entry) {
        let message = format!("workflow {} cannot start at phase {entry:?}", definition.id);
        return Ok(Err(Denial::new("entry", message)));
    }
    if let Some(denial) = check_limits(engine, caller, launch.budget)? {
        return Ok(Err(denial));
    }
    let body = LaunchBody {
        structure: Some(structure),
        definition: definition.id.clone(),
        version: definition.version.clone(),
        input: launch.input,
        entry: entry.clone(),
        chat: ancestors(engine, caller)?
            .pop()
            .unwrap_or_else(|| caller.id.clone()),
        returns_to: caller.id.clone(),
        budget: launch.budget,
        start: launch.start,
        call,
        data: launch.data,
    };
    let body = serde_json::to_value(&body)
        .map_err(|error| Error::Invalid(format!("unserializable launch: {error}")))?;
    let creation = creation(
        &id,
        caller,
        Kind::Workflow,
        NewEntry::new(LAUNCH, LAUNCH, body),
        Vec::new(),
    );
    Ok(Ok(LaunchPlan {
        id,
        definition: definition.id.clone(),
        entry,
        creation,
    }))
}

impl Engine {
    /// Launch a workflow run under `caller`, which awaits `pending:<run>`
    /// and is woken by its outcome. The definition comes from
    /// `Host::workflow`; its extension checks the launch; the depth,
    /// children and budget limits apply as to a spawn.
    pub fn launch(&self, caller: &str, launch: Launch) -> Result<Launched, Error> {
        self.launch_with_input(caller, launch, None)
    }

    /// Record an operator command and the run it starts atomically. The
    /// command belongs in the transcript but only the result wakes the chat.
    pub fn launch_command(
        &self,
        chat: &str,
        message_id: &str,
        text: &str,
        mut launch: Launch,
    ) -> Result<Launched, Error> {
        let command = Delivery::new(incoming(message_id, text, OPERATOR)?, OPERATOR).quiet();
        launch.id = Some(derived("run", chat, message_id));
        self.launch_with_input(chat, launch, Some(command))
    }

    fn launch_with_input(
        &self,
        caller: &str,
        launch: Launch,
        command: Option<Delivery>,
    ) -> Result<Launched, Error> {
        let caller = self.conversation(caller)?;
        let mut entries = match command {
            None => Vec::new(),
            Some(input) if caller.kind == Kind::Chat => {
                Append::delivery(&caller.id, &input)?.entries
            }
            Some(_) => return Err(Error::Invalid("Workflow commands require a chat.".into())),
        };
        let id = launch.id.clone().unwrap_or_else(|| fresh("run"));
        valid_id(&id)?;
        let prepared = prepare_launch(self, &caller, id, launch, None)?
            .map_err(|denial| Error::Invalid(denial.message))?;
        entries.push(entries::pending(&Awaiting {
            detail: json!({"workflow": prepared.definition, "entry": prepared.entry}),
            ..Awaiting::new(prepared.id.clone(), Kind::Workflow.as_str())
        }));
        let writes = [
            Write {
                conversation: &prepared.id,
                after: None,
                entries: &prepared.creation.entries,
            },
            Write {
                conversation: &caller.id,
                after: None,
                entries: &entries,
            },
        ];
        let appended = self.log().append(self.workspace(), &writes)?;
        Ok(Launched {
            new: appended.first().is_some_and(|appended| appended.new),
            id: prepared.id,
            entry: prepared.entry,
        })
    }
}
