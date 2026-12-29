//! Changing a chat's settings. A change is saved at once and goes out with
//! the next message; what that message will cost is known before saving.

use runtime::engine::configuration::*;

use crate::{Result, Session, catalog::Home, chats::Chats, providers};
#[cfg(any(feature = "desktop", test))]
use syzygy_app_definitions::agents::harness_name;

/// One change to a chat's settings.
#[derive(Clone, Debug)]
pub(crate) enum Edit {
    /// Another model, at the chat's provider unless one is named.
    Model {
        provider: Option<String>,
        model: Option<String>,
    },
    Reasoning(String),
    Speed(Speed),
    Context(ContextSize),
    Harness(HarnessPick),
    Permissions(PermissionMode),
    Compaction(Compaction),
    #[cfg(any(feature = "desktop", test))]
    Tools(CapabilitySet, Vec<ProviderTool>),
    #[cfg(feature = "desktop")]
    Application(ToolSelection),
    /// Return one setting to the agent's own.
    Reset(Field),
    /// Another agent, or this one as it is saved now, with its own settings.
    Agent(Box<AgentConfig>),
}

impl Edit {
    /// `config` with this change. `provider` serves the chat now.
    pub(crate) fn apply(self, config: &AgentConfig, provider: &str) -> Result<AgentConfig> {
        let selects_harness = matches!(
            self,
            Self::Model { .. } | Self::Harness(_) | Self::Reset(Field::Model | Field::Harness)
        );
        let next = match self {
            Self::Model {
                provider: to,
                model,
            } => {
                let to = to.unwrap_or_else(|| provider.to_owned());
                let model = model.unwrap_or_else(|| config.model().clone());
                config
                    .with_model(model)?
                    .with_provider(ProviderPick::Named(to))?
            }
            Self::Reasoning(effort) => config.with_reasoning(effort)?,
            Self::Speed(speed) => config.with_speed(speed)?,
            Self::Context(size) => config.with_context(size)?,
            Self::Harness(harness) => config.with_harness(harness)?,
            Self::Permissions(mode) => config.with_permissions(mode)?,
            Self::Compaction(mode) => config.with_compaction(mode)?,
            #[cfg(any(feature = "desktop", test))]
            Self::Tools(local, hosted) => config
                .with_capabilities(local)?
                .with_provider_tools(hosted)?,
            #[cfg(feature = "desktop")]
            Self::Application(tools) => config.with_tools(tools)?,
            Self::Reset(field) => config.reset(field)?,
            Self::Agent(agent) => *agent,
        };
        if selects_harness {
            syzygy_app_definitions::agents::refresh_delegates(next)
        } else {
            Ok(next)
        }
    }
}

/// The provider `config` names, or the one that serves the chat now.
pub(crate) fn provider(config: &AgentConfig, now: &str) -> Result<String> {
    Ok(match config.provider_pick()? {
        ProviderPick::Named(id) => id,
        ProviderPick::HostPreferred => now.to_owned(),
    })
}

/// A change that is ready to save.
pub(crate) struct Plan {
    position: u64,
    base: Session,
    pub next: Session,
    /// Why the next message is processed with the whole conversation again.
    pub causes: Vec<Reprocess>,
    /// A window reduction that this edit would introduce.
    smaller_window: Option<u32>,
}

/// Work out what `edits` would do to a saved chat, or `None` when they leave
/// it as it is. Nothing is saved or sent.
pub(crate) fn plan(
    chats: &Chats,
    home: &Home,
    chat: &str,
    edits: Vec<Edit>,
) -> Result<Option<Plan>> {
    let saved = chats.settings(chat)?;
    let now = &saved.effective.resolved.binding;
    let mut config = saved.config.clone();
    for edit in edits {
        config = edit.apply(&config, &now.provider)?;
    }
    if config == saved.config {
        return Ok(None);
    }
    let provider = provider(&config, &now.provider)?;
    if config.model() != saved.config.model() {
        providers::learn(&provider, config.model(), &home.accounts);
    }
    let account = if provider == now.provider {
        Account {
            provider,
            fingerprint: now.account.clone(),
        }
    } else {
        providers::account(&provider, &home.accounts)?
    };
    let mut facts = saved.facts.clone();
    facts.permissions = config.values()?.permissions;
    let next = Session {
        config,
        facts,
        account,
    };
    let (causes, window) = chats.review(chat, &next)?;
    Ok(Some(Plan {
        position: saved.position,
        base: Session::of(&saved),
        next,
        causes,
        smaller_window: (window < saved.effective.facts().context_window).then_some(window),
    }))
}

impl Plan {
    /// The question a warning answers.
    #[cfg(feature = "desktop")]
    pub(crate) fn title(&self) -> String {
        if self.causes.contains(&Reprocess::Destination) {
            let to = providers::label(&self.next.account.provider);
            format!("Send this conversation to {to}?")
        } else if self.causes.is_empty() {
            "Use a smaller context window?".into()
        } else {
            "Reprocess this conversation?".into()
        }
    }

    /// What to tell the operator before saving, about a conversation of
    /// `tokens` tokens. `None` when the next message costs nothing extra.
    pub(crate) fn warning(&self, tokens: usize) -> Option<String> {
        let mut said = vec![];
        if self.causes.contains(&Reprocess::Destination) {
            let to = providers::label(&self.next.account.provider);
            said.push(format!(
                "Your next message will send this conversation to {to}, which will process \
                 about {} tokens.",
                number(tokens)
            ));
        } else if !self.causes.is_empty() {
            said.push(format!(
                "Your next message will reprocess about {} tokens.",
                number(tokens)
            ));
        }
        if !said.is_empty() {
            said.push("This may increase usage and take longer.".into());
        }
        if let Some(window) = self.smaller_window.and_then(|w| usize::try_from(w).ok())
            && window > 0
            && tokens > window
        {
            let summarized = self
                .next
                .config
                .values()
                .is_ok_and(|v| v.compaction.is_some());
            let fits = format!(
                "The conversation no longer fits: it uses about {} tokens and the new limit is {}.",
                number(tokens),
                number(window)
            );
            said.push(fits);
            said.push(if summarized {
                "It will be summarized first.".into()
            } else {
                "Turn on summaries to continue this chat.".into()
            });
        }
        (!said.is_empty()).then(|| said.join(" "))
    }

    pub(crate) fn save(&self, chats: &Chats, chat: &str) -> Result<()> {
        let mut position = self.position;
        loop {
            match chats.change(chat, position, &self.next) {
                Ok(()) => return Ok(()),
                // Output may have landed while the operator reviewed the change.
                // Retry at the new head only while the reviewed settings still match.
                Err(error @ runtime::engine::Error::Conflict(_)) => {
                    let latest = chats.settings(chat)?;
                    if latest.position <= position || Session::of(&latest) != self.base {
                        return Err(error.into());
                    }
                    position = latest.position;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
}

/// `n` with a comma between thousands.
pub(crate) fn number(n: usize) -> String {
    let digits = n.to_string();
    let mut result = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i != 0 && (digits.len() - i).is_multiple_of(3) {
            result.push(',');
        }
        result.push(digit);
    }
    result
}

/// What changed between two requests' settings, one line each.
#[cfg(any(feature = "desktop", test))]
pub(crate) fn describe(from: &Resolution, to: &Resolution) -> Vec<String> {
    let (a, b) = (&from.resolved, &to.resolved);
    let mut lines = vec![];
    let mut changed = |name: &str, old: String, new: String| {
        if old != new {
            lines.push(format!("{name}: {old} → {new}"));
        }
    };
    let label = |r: &Resolved| providers::label(&r.binding.provider).to_owned();
    changed("Provider", label(a), label(b));
    if a.binding.provider == b.binding.provider && a.binding.account != b.binding.account {
        changed("Account", "previous".into(), "current".into());
    }
    changed("Model", a.model.clone(), b.model.clone());
    let effort = |r: &Resolution| r.effort().cloned().unwrap_or_else(|| "default".into());
    // Another model brings its own effort and window.
    if a.model == b.model {
        changed("Reasoning", effort(from), effort(to));
        let window = |r: &Resolution| number(r.facts().context_window as usize);
        changed("Context window", window(from), window(to));
    }
    let on = |yes: bool| if yes { "on" } else { "off" }.to_owned();
    changed("Fast mode", on(a.fast), on(b.fast));
    changed(
        "Harness",
        harness_name(&a.harness.profile).to_owned(),
        harness_name(&b.harness.profile).to_owned(),
    );
    let mode = |mode: PermissionMode| {
        let known = syzygy_app_definitions::agents::PERMISSIONS
            .into_iter()
            .find(|p| p.0 == mode);
        known.map_or(String::new(), |(_, _, label)| label.to_owned())
    };
    changed("Permissions", mode(a.permissions), mode(b.permissions));
    let summary = |compaction: &Compaction| match compaction {
        Compaction::None => "off".to_owned(),
        Compaction::Summary { threshold } => format!("at {:.0}%", threshold.initial() * 100.),
    };
    changed("Summaries", summary(&a.compaction), summary(&b.compaction));
    if a.capabilities != b.capabilities
        || a.provider_tools != b.provider_tools
        || a.application_tools != b.application_tools
    {
        lines.push("Tools changed".into());
    }
    if from.prompt_version != to.prompt_version || from.appended != to.appended {
        // Another harness or model brings its own prompt.
        if a.harness == b.harness {
            lines.push("Instructions changed".into());
        }
    }
    lines
}

#[cfg(test)]
#[path = "../tests/unit/settings.rs"]
mod tests;
