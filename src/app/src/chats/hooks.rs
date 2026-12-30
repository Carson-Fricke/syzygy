//! Message hooks run only for fresh input and generation, never during replay.
use super::{Chats, Error, Home, Prompt};
use crate::catalog::hooks::{Hook, HookEvent};
use serde::Deserialize;
use std::{collections::BTreeMap, time::Duration};

const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BYTES: usize = 1024 * 1024;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Decision {
    Pass {},
    Replace { text: String },
    Block {},
}

/// Only text that passed the submission policy can enter the log.
pub(crate) struct PreparedPrompt(Prompt);

impl std::ops::Deref for PreparedPrompt {
    type Target = Prompt;
    fn deref(&self) -> &Prompt {
        &self.0
    }
}

pub(crate) struct Filters {
    home: Home,
    event: HookEvent,
    hooks: BTreeMap<String, Hook>,
}

impl Chats {
    pub(crate) fn input_filters(&self) -> Result<Filters, Error> {
        Filters::load(&self.home, HookEvent::UserInput)
    }
}

impl Filters {
    pub(super) fn load(home: &Home, event: HookEvent) -> Result<Self, Error> {
        let hooks = home
            .hooks(event)
            .map_err(|e| Error::Invalid(e.to_string()))?;
        Ok(Self {
            home: home.clone(),
            event,
            hooks,
        })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    pub(crate) fn prepare(self, mut prompt: Prompt) -> Result<PreparedPrompt, Error> {
        if !self.is_empty() {
            prompt.text = self.apply(&prompt.text, || false).map_err(Error::Invalid)?;
        }
        Ok(PreparedPrompt(prompt))
    }

    pub(super) fn apply(
        self,
        original: &str,
        cancelled: impl Fn() -> bool,
    ) -> Result<String, String> {
        let mut text = original.to_owned();
        for (name, hook) in &self.hooks {
            // A reply can arrive long after the user disabled or edited a hook.
            // Never run the old command or silently switch to a new policy.
            if self.home.hooks(self.event).ok().as_ref() != Some(&self.hooks) {
                return Err(
                    "Message hooks changed. Send again to apply the current settings".into(),
                );
            }
            let fail = |reason: &str| format!("Hook “{name}” {reason}");
            let mut input = serde_json::to_vec(&serde_json::json!({
                "event": self.event, "text": text,
            }))
            .map_err(|_| fail("could not encode the message"))?;
            input.push(b'\n');
            if input.len() > MAX_BYTES {
                return Err(fail("input exceeds 1 MiB"));
            }
            // Use the operator's directory, never a repository-controlled
            // working directory. No message text travels on the command line.
            let ran = syzygy_local_tools::process::run_with_input(
                &hook.argv,
                &self.home.directory,
                TIMEOUT,
                MAX_BYTES,
                input,
                &cancelled,
            )
            .map_err(|_| fail("could not run or was cancelled"))?;
            if ran.timed_out {
                return Err(fail("timed out after 10 seconds"));
            }
            if ran.code != Some(0) {
                return Err(fail("exited unsuccessfully"));
            }
            if ran.truncated {
                return Err(fail("output exceeds 1 MiB"));
            }
            // Diagnostics and malformed stdout may repeat the original text.
            // Only a successfully decoded replacement is ever published.
            match serde_json::from_str::<Decision>(&ran.stdout)
                .map_err(|_| fail("returned an invalid decision"))?
            {
                Decision::Pass {} => {}
                Decision::Block {} => return Err(fail("blocked this message")),
                Decision::Replace { text: replacement } => {
                    if replacement.trim().is_empty() {
                        return Err(fail("returned a blank replacement"));
                    }
                    text = replacement;
                }
            }
        }
        Ok(text)
    }
}
