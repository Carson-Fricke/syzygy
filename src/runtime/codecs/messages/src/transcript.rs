use super::*;

/// Messages in the order Claude reads them. Consecutive user content joins
/// one message, after any tool results, as the API requires.
#[derive(Default)]
pub(super) struct Transcript {
    pub(super) messages: Vec<Value>,
    notes: Vec<String>,
}

impl Transcript {
    pub(super) fn note(&mut self, text: &str) {
        if !text.trim().is_empty() {
            self.notes.push(text.into());
        }
    }

    // A profile's environment and hook messages follow the user input
    // that caused them, before the next assistant message.
    pub(super) fn flush_notes(&mut self) {
        if self.notes.is_empty() {
            return;
        }
        self.messages
            .push(json!({"role":"system","content":self.notes.join("\n\n")}));
        self.notes.clear();
    }

    /// Add user text. Blank text is not sent: the API refuses it.
    pub(super) fn text(&mut self, text: &str) {
        if !text.trim().is_empty() {
            self.user(json!({"type":"text","text":text}));
        }
    }

    pub(super) fn user(&mut self, block: Value) {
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
    pub(super) fn effort(&mut self, effort: &str) {
        self.messages
            .pop_if(|last| last["role"] == "system" && last.get("output_config").is_some());
        self.messages
            .push(json!({"role":"system","content":[],"output_config":{"effort":effort}}));
    }

    pub(super) fn assistant(&mut self, content: Vec<Value>) {
        self.messages
            .push(json!({"role":"assistant","content":content}));
    }

    /// Claude answers the conversation's last user message or tool results.
    pub(super) fn finish(
        mut self,
        profile: bool,
        summarizing: bool,
    ) -> Result<Vec<Value>, ProviderError> {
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
