//! Decode durable entries and correlate message records with their owners.
use super::*;

/// What `entry` means, for the engine's own folds: `None` for an entry the
/// engine does not write, such as a host's own record. The kinds the engine
/// schedules from must read; any other entry it cannot read is `None`, as
/// one a newer version wrote may be.
pub(crate) fn decode(entry: &Entry) -> Result<Option<Fact>, Error> {
    Ok(Some(match entry.kind.as_str() {
        MESSAGE => message(StoredMessage::read(entry)?),
        crate::configuration::DEFINITION => Fact::Definition(body_of(entry)?),
        crate::configuration::CREATED => Fact::ConfigCreated(body_of(entry)?),
        crate::configuration::CHANGED => Fact::ConfigChanged(body_of(entry)?),
        crate::configuration::RESOLVED => Fact::ConfigResolved(body_of(entry)?),
        crate::configuration::FACT => Fact::Environment(body_of(entry)?),
        MODEL => Fact::RequestStarted(body_of(entry)?),
        MODEL_END => Fact::RequestEnded(body_of(entry)?),
        CALL => Fact::CallStarted(body_of(entry)?),
        PENDING => Fact::Awaiting(body_of(entry)?),
        CHECKPOINT => Fact::Checkpoint(body_of::<CompactionCheckpoint>(entry)?.at(entry.position)),
        _ => return Ok(lenient(entry)),
    }))
}

/// What an entry of a kind the engine schedules nothing from means, if it
/// reads.
fn lenient(entry: &Entry) -> Option<Fact> {
    let body = &entry.body;
    Some(match entry.kind.as_str() {
        CONVERSATION => Fact::Created(Created {
            kind: Kind::from_name(entry.metadata.get("kind")?)?,
            parent: entry.parent().map(str::to_owned),
            metadata: entry.metadata.clone(),
        }),
        SPEC => Fact::Bound(Bound {
            term: match entry.id.strip_prefix("spec:") {
                Some(term) => term.parse().ok()?,
                None => 1,
            },
            spec: body.clone(),
        }),
        LAUNCH => Fact::Launched(body.clone()),
        CHAT => Fact::Attributes(body.as_object()?.clone()),
        OUTPUT => Fact::Output(Output::read(body)?),
        EFFECT => Fact::Effect(StoredEffect::read(entry).ok()?),
        STATUS => Fact::Status(Status::read(&entry.id, body)),
        CONTROL => Fact::Control(ControlRequest::read(entry)),
        ACKNOWLEDGED => Fact::Acknowledged(body.get("through")?.as_u64()?),
        PHASE => Fact::Phase(PhaseEvent::read(body)?),
        FINISHED => Fact::Finished(Finished::read(body)?),
        JOB => Fact::JobSubmitted(serde_json::from_value(body.clone()).ok()?),
        JOB_STARTED => Fact::JobStarted(serde_json::from_value(body.clone()).ok()?),
        JOB_FINISHED => Fact::JobFinished(serde_json::from_value(body.clone()).ok()?),
        DELETED => Fact::Deleted(serde_json::from_value(body.clone()).ok()?),
        _ => return None,
    })
}

/// An entry's body as the type the engine wrote it from.
fn body_of<T: DeserializeOwned>(entry: &Entry) -> Result<T, Error> {
    serde_json::from_value(entry.body.clone())
        .map_err(|error| Error::Invalid(format!("unreadable entry {:?}: {error}", entry.id)))
}

/// What a message entry means: replies are outgoing, call results answer
/// a request, returns answer an awaited handle, and notices include context
/// appended alongside a tool result. Anything else is input.
fn message(message: StoredMessage) -> Fact {
    if message.outgoing() {
        return Fact::Reply(Reply::read(message));
    }
    if let Some(link) = message.message.content().correlation().cloned() {
        return Fact::CallResult(CallResult::read(message, link));
    }
    let handle = message
        .answered()
        .or_else(|| ids::returned_handle(message.id()))
        .map(str::to_owned);
    if let Some(handle) = handle {
        return Fact::Returned(Returned::read(message, handle));
    }
    if message.source == sources::TOOL
        && let Some(task) = message
            .job_wakeup()
            .or_else(|| message.data.get("monitor_event")?.as_str())
    {
        let kind = NoticeKind::BackgroundTask {
            id: task.to_owned(),
            call_id: string(message.data.get("tool_call_id")),
            summary: string(message.data.get("summary")),
        };
        return Fact::Notice(Notice { message, kind });
    }
    match message.source.as_str() {
        sources::RUNTIME | sources::CHILD => Fact::Notice(Notice::read(message)),
        sources::TOOL if message.id().starts_with(ids::TOOL_CONTEXT) => {
            Fact::Notice(Notice::read(message))
        }
        _ => Fact::Input(message),
    }
}
