//! Personal hooks are shared by the terminal and desktop. The original
//! event-less entries are desktop completion commands only.
use super::{Home, Result, preferences::read};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};

pub(crate) const HOOKS_FILE: &str = "hooks.json";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HookEvent {
    UserInput,
    ModelOutput,
    #[default]
    AfterRun,
}

#[cfg(feature = "desktop")]
impl HookEvent {
    pub fn description(self) -> &'static str {
        match self {
            Self::UserInput => {
                "Before user input · Runs automatically before sending or saving your text."
            }
            Self::ModelOutput => {
                "Before model output · Holds each reply until the command approves it."
            }
            Self::AfterRun => "After a successful desktop run · Requires approval for each run.",
        }
    }
}

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Hook {
    pub disabled: bool,
    pub argv: Vec<String>,
    #[serde(default)]
    pub event: HookEvent,
}

impl Hook {
    pub(super) fn check(&self) -> Result<()> {
        if !self
            .argv
            .first()
            .is_some_and(|p| Path::new(p).is_absolute())
            || self.argv.iter().any(|a| a.chars().any(char::is_control))
        {
            return Err("Use an absolute executable path and one string per argument.".into());
        }
        Ok(())
    }
}

impl Home {
    /// The ordered map defines the execution order within one event.
    pub(crate) fn hooks(&self, event: HookEvent) -> Result<BTreeMap<String, Hook>> {
        let mut hooks: BTreeMap<String, Hook> = read(&self.directory.join(HOOKS_FILE))?;
        hooks.retain(|_, hook| !hook.disabled && hook.event == event);
        for hook in hooks.values() {
            hook.check()?;
        }
        Ok(hooks)
    }
}
