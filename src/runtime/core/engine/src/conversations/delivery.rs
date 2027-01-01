//! Input admission, delivery receipts and correlated returns.
use super::*;

/// A message to deliver: incoming input, or an instruction.
#[derive(Clone, Debug, PartialEq)]
pub struct Delivery {
    /// Its position is ignored: the log assigns it.
    pub message: SessionMessage,
    /// Opaque host data kept with the message.
    pub data: Value,
    /// Who sent it, such as `operator`, `agent` or `parent`. Only operator
    /// input steers a running model request.
    pub source: String,
    pub actor: Option<String>,
    /// Whether it makes the conversation runnable. Of the instructions only a
    /// tool's report that a background task ended can.
    pub wake: bool,
    /// Phase scope supplied by the producer of this input.
    pub phase: Option<PhaseTarget>,
    /// The term the host authorized, if it checked an agent policy.
    pub term: Option<u64>,
    /// Returns announced by this message, committed together with it.
    pub expected: Vec<Awaiting>,
}

impl Delivery {
    /// Operator input, suitable for binding to the agent term the operator
    /// was viewing before passing it to `Engine::deliver`.
    pub fn operator(message_id: &str, text: &str, parts: Vec<Part>) -> Result<Self, Error> {
        if text.trim().is_empty() {
            return Err(Error::Invalid("operator input is empty".into()));
        }
        let result = (!parts.is_empty())
            .then(|| {
                serde_json::to_value(&parts).map(|parts| Map::from_iter([(PARTS.into(), parts)]))
            })
            .transpose()
            .map_err(|error| Error::Invalid(format!("unserializable parts: {error}")))?;
        let content = MessageContent::new(text, sources::OPERATOR, None, result, Vec::new())?;
        let message =
            SessionMessage::new(message_id, MessageDirection::Incoming, Arc::new(content), 0)?;
        Ok(Self::new(message, sources::OPERATOR))
    }

    pub fn assignment(text: &str) -> Result<Self, Error> {
        Ok(Self::new(
            crate::agents::incoming("assignment", text, sources::PARENT)?,
            sources::PARENT,
        ))
    }
    /// A waking delivery with no host data.
    pub fn new(message: SessionMessage, source: impl Into<String>) -> Self {
        Self {
            message,
            data: Value::Null,
            source: source.into(),
            actor: None,
            wake: true,
            phase: None,
            term: None,
            expected: Vec::new(),
        }
    }

    pub fn data(mut self, data: Value) -> Self {
        self.data = data;
        self
    }

    pub fn actor(mut self, actor: impl Into<String>) -> Self {
        self.actor = Some(actor.into());
        self
    }

    /// Kept in the history without waking the conversation.
    pub fn quiet(mut self) -> Self {
        self.wake = false;
        self
    }
}

/// Where a delivered message landed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Delivered {
    pub position: u64,
    /// False when the same message had already been delivered.
    pub new: bool,
}

impl Engine {
    /// Operator input. Sending the same id and text again joins the first.
    /// An agent takes it only as its input policy allows, and a workflow run
    /// takes steering instead.
    pub fn send(
        &self,
        conversation: &str,
        message_id: &str,
        text: &str,
        data: Value,
    ) -> Result<Delivered, Error> {
        self.send_parts(conversation, message_id, text, Vec::new(), data)
    }

    /// Operator input with parts the model reads after its text, such as
    /// the file parts of files the host stored with `store_file`.
    pub fn send_parts(
        &self,
        conversation: &str,
        message_id: &str,
        text: &str,
        parts: Vec<Part>,
        data: Value,
    ) -> Result<Delivered, Error> {
        self.deliver(
            conversation,
            Delivery::operator(message_id, text, parts)?.data(data),
        )
    }

    /// Deliver any incoming message or instruction. Its id makes it
    /// idempotent: the same message again joins the first delivery, and
    /// different content under the same id is a conflict.
    pub fn deliver(&self, conversation: &str, delivery: Delivery) -> Result<Delivered, Error> {
        let entry = delivery_entry(&delivery, None, None)?;
        let mut term = delivery.term;
        loop {
            let mut admission = Admission::default();
            admission.check(self, conversation, &delivery, &mut term)?;
            match self.commit_delivery(conversation, &delivery, &entry, admission) {
                Err(LogError::Stale) => continue,
                result => return result.map_err(Into::into),
            }
        }
    }

    /// Mark the conversation's input through `position` consumed without a
    /// model request, as when a host imports history a model already saw:
    /// it no longer wakes the conversation and compaction may retire it.
    /// Consumed input never moves back.
    pub fn acknowledge(&self, conversation: &str, position: u64) -> Result<(), Error> {
        self.conversation(conversation)?;
        let here = Query::conversation(self.workspace(), conversation);
        let newest = self
            .log()
            .read(&here.newest_first().limit(1))?
            .first()
            .map_or(0, |entry| entry.position);
        if position == 0 || position > newest {
            return Err(Error::Invalid(format!(
                "position {position} is not in conversation {conversation:?}"
            )));
        }
        let entry = NewEntry::new(
            format!("acknowledged:{position}"),
            ACKNOWLEDGED,
            json!({"through": position}),
        );
        self.append_one(conversation, entry).map(|_| ())
    }

    /// Record asynchronous returns the conversation awaits from outside a
    /// tool call: jobs a delivered message announced, or calls of a reply
    /// that the host runs elsewhere (`call_id` names the request, which the
    /// engine then never runs). Each lands once; a handle already awaited
    /// is left as it is. Returns the handles that landed now.
    pub fn expect(&self, conversation: &str, returns: &[Awaiting]) -> Result<Vec<String>, Error> {
        self.conversation(conversation)?;
        let (entries, handles) = self.new_expectations(conversation, returns)?;
        if !entries.is_empty() {
            self.log().append(
                self.workspace(),
                &[Write {
                    conversation,
                    after: None,
                    entries: &entries,
                }],
            )?;
        }
        Ok(handles)
    }

    fn new_expectations(
        &self,
        conversation: &str,
        returns: &[Awaiting],
    ) -> Result<(Vec<NewEntry>, Vec<String>), LogError> {
        let here = Query::conversation(self.workspace(), conversation);
        let mut entries = Vec::new();
        let mut handles = Vec::new();
        for expected in returns {
            let id = entries::pending_id(&expected.handle);
            if handles.contains(&expected.handle)
                || !self.log().read(&here.ids(&[id.as_str()]))?.is_empty()
            {
                continue;
            }
            handles.push(expected.handle.clone());
            entries.push(entries::pending(expected));
        }
        Ok((entries, handles))
    }

    /// Deliver the result of an asynchronous return, answering its
    /// `pending` entry, which makes the conversation runnable.
    pub fn answer(
        &self,
        conversation: &str,
        handle: &str,
        delivery: Delivery,
    ) -> Result<Delivered, Error> {
        let pending = entries::pending_id(handle);
        delivery_entry(&delivery, Some(pending.clone()), Some(""))?;
        let here = Query::conversation(self.workspace(), conversation);
        // A fast job can answer before the call that started it records its
        // handle; wait for that while a call is running.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut term = delivery.term;
        loop {
            let mut admission = Admission::default();
            let newest = admission.observe(self, conversation)?;
            admission.check(self, conversation, &delivery, &mut term)?;
            let awaited = self.log().read(&here.ids(&[&pending]))?;
            if awaited.is_empty() {
                let running = !self
                    .log()
                    .read(&here.kinds(&[CALL]).unanswered(&[]))?
                    .is_empty();
                if running && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                // The call may have recorded its handle and finished between
                // the two looks; whatever landed since the first is checked.
                let moved = self
                    .log()
                    .read(&here.newest_first().limit(1))?
                    .first()
                    .map(|entry| entry.position)
                    != Some(newest);
                if moved && Instant::now() < deadline {
                    continue;
                }
                return Err(Error::NotFound(format!(
                    "pending return {handle:?} in {conversation:?}"
                )));
            }
            // The result of an awaited call carries the call's correlation;
            // a return no call started may carry any.
            let Some(Fact::Awaiting(awaiting)) = read::decode(&awaited[0])? else {
                return Err(Error::Invalid(format!("unreadable entry {pending:?}")));
            };
            let call = awaiting.call_id.as_deref().unwrap_or_default();
            let entry = delivery_entry(&delivery, Some(pending.clone()), Some(call))?;
            let answered = self.log().read(&here.answering(&pending))?;
            if answered
                .iter()
                .any(|entry| entry.id != delivery.message.message_id())
            {
                return Err(Error::Conflict(format!(
                    "pending return {handle:?} already has a result"
                )));
            }
            match self.commit_delivery(conversation, &delivery, &entry, admission) {
                Err(LogError::Stale) => continue,
                result => return result.map_err(Into::into),
            }
        }
    }

    fn commit_delivery(
        &self,
        conversation: &str,
        delivery: &Delivery,
        message: &NewEntry,
        admission: Admission,
    ) -> Result<Delivered, LogError> {
        if delivery.expected.is_empty() {
            return admission.append(self, conversation, std::slice::from_ref(message));
        }
        let (mut entries, _) = self.new_expectations(conversation, &delivery.expected)?;
        entries.push(message.clone());
        admission.append(self, conversation, &entries)
    }
}

/// The entry for a delivered message, after checking it is one a host may
/// deliver.
/// `call` is the request an answered return awaits, whose result may carry
/// its correlation; `Some("")` checks an answer before that is known.
pub(super) fn delivery_entry(
    delivery: &Delivery,
    answers: Option<String>,
    call: Option<&str>,
) -> Result<NewEntry, Error> {
    let message = &delivery.message;
    if message.direction() == MessageDirection::Outgoing {
        return Err(Error::Invalid(
            "only the engine writes outgoing messages".into(),
        ));
    }
    if let Some(link) = message.content().correlation() {
        let awaited = match call {
            Some("") => true,
            Some(call) => call == link.request_id,
            None => false,
        };
        if !awaited {
            return Err(Error::Invalid("only the engine writes tool results".into()));
        }
    }
    if entries::reserved(message.message_id()) {
        return Err(Error::Invalid(format!(
            "message id {:?} is reserved for the engine",
            message.message_id()
        )));
    }
    entries::message(
        message,
        &delivery.data,
        Meta {
            source: &delivery.source,
            actor: delivery.actor.as_deref(),
            wake: delivery.wake
                && (message.direction() == MessageDirection::Incoming
                    || entries::job_wakeup(&delivery.source, message.direction(), &delivery.data)
                        .is_some()),
            answers,
        },
    )
}

impl Append {
    /// A message delivered to `conversation` in the same append as the
    /// call that makes it, such as a message to another agent.
    pub fn delivery(conversation: impl Into<String>, delivery: &Delivery) -> Result<Self, Error> {
        if delivery.phase.is_some() || delivery.term.is_some() || !delivery.expected.is_empty() {
            return Err(Error::Invalid(
                "conditional input requires Engine::deliver or Engine::answer".into(),
            ));
        }
        Ok(Self {
            conversation: conversation.into(),
            entries: vec![delivery_entry(delivery, None, None)?],
        })
    }

    /// Returns `conversation` awaits, recorded with the call that announces
    /// them, such as the jobs a tool submitted.
    pub fn expect(conversation: impl Into<String>, returns: &[Awaiting]) -> Self {
        Self {
            conversation: conversation.into(),
            entries: returns.iter().map(entries::pending).collect(),
        }
    }
}
