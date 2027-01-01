//! Chats as engine conversations: the app's host for the engine, and the loop
//! that runs a chat's turns while this process has it open.
//!
//! Every chat is a conversation in one workspace of the log, with its configuration
//! and environment recorded as events. A chat runs only while a terminal or window
//! drives it: `Chats::drive` registers what its turns need (the bound
//! provider, already opened and checked, the workspace tools with their
//! approvals, and who hears about streamed output and new entries), then runs
//! turns until nothing is left to do now. The engine's hold keeps one turn of
//! a chat running at a time, across processes.

use std::{
    collections::HashMap,
    error::Error as StdError,
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, mpsc},
    thread,
    time::{Duration, SystemTime},
};

use runtime::engine::configuration::{Authority, Configuration, Reprocess};
use runtime::{
    engine::{
        Activity, Ended, Engine, Error, Settings, Turned, Window,
        read::{Event, Fact, Status},
    },
    storage::{FileStore, Log, Watch},
};
use serde_json::Value;
use syzygy_app_definitions::Operator;
use syzygy_local_tools::process::LocalShell;

use crate::{Session, catalog::Home};

pub(crate) mod context;
mod drive;
mod hooks;
mod host;
mod observed;
#[cfg(any(feature = "desktop", test))]
mod sidebar;
mod text;
#[cfg(feature = "desktop")]
pub(crate) mod usage;

pub(crate) use hooks::PreparedPrompt;
pub(crate) use host::Run;
use host::{AppHost, Open, OpenProvider, Runs, registry, tasks, unasked};
use observed::Observed;
use text::record_message;
#[cfg(test)]
use text::tool_output;
pub(crate) use text::{display_result, failure_reason, render, retrying, visible_notice};

/// The log workspace that holds the app's chats.
pub(crate) const WORKSPACE: &str = "syzygy";

/// A single operator message. Keep draft files in memory until delivery so
/// cancelling a draft never writes to the workspace's file store.
#[derive(Clone)]
pub(crate) struct Attachment {
    pub media_type: &'static str,
    pub bytes: Arc<[u8]>,
}

pub(crate) struct Prompt {
    pub id: String,
    pub text: String,
    pub images: Vec<Attachment>,
}

impl Prompt {
    pub fn new(id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            text: text.into(),
            images: Vec::new(),
        }
    }
}

/// How a run of a chat's turns ended.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Finish {
    /// Nothing is left to do until new input arrives.
    Done,
    /// A new message is needed after a rejection or a filtered response.
    Blocked(String),
}

pub(crate) fn blocked_message(reason: &str) -> String {
    format!(
        "{}. Send a new message to continue.",
        reason.trim_end_matches('.')
    )
}

/// The processes this app runs past their calls, shared by its chats.
pub(crate) fn processes() -> &'static LocalShell {
    static PROCESSES: OnceLock<LocalShell> = OnceLock::new();
    PROCESSES.get_or_init(LocalShell::default)
}

/// The app's chats in one log.
pub(crate) struct Chats {
    engine: Engine,
    runs: Arc<Runs>,
    home: Home,
    /// The chats this process has driven, each with the newest input nobody
    /// typed that it was started for.
    driven: Mutex<HashMap<String, u64>>,
}

impl Chats {
    /// Chats in `log`, with their files in `files`, using the accounts,
    /// agents and skills in `home`.
    pub(crate) fn new(
        log: Arc<dyn Log>,
        files: Arc<dyn FileStore>,
        home: Home,
    ) -> Result<Self, Error> {
        let runs = Arc::new(Runs::default());
        let log = Arc::new(Observed {
            log,
            runs: Arc::clone(&runs),
        });
        let host = Arc::new(AppHost {
            runs: Arc::clone(&runs),
            home: home.clone(),
        });
        let engine = Engine::new(log, WORKSPACE, host, Settings::default())?.with_files(files);
        // Commands a stopped or crashed app left running have no one to
        // record how they end.
        LocalShell::sweep(&engine)?;
        engine.start_scheduler();
        Ok(Self {
            engine,
            runs,
            home,
            driven: Mutex::default(),
        })
    }

    /// The engine, for steering and stopping a chat that runs elsewhere in
    /// this process.
    #[cfg(any(feature = "desktop", test))]
    pub(crate) fn engine(&self) -> &Engine {
        &self.engine
    }

    pub(crate) fn create(&self, chat: &str, binding: &Session) -> Result<(), Box<dyn StdError>> {
        let registry = registry(&self.home, binding, unasked(), None)?;
        self.engine.create_configured(
            chat,
            &binding.config,
            binding.facts.clone(),
            &Authority {
                actor: "operator",
                policy: &Operator,
                registries: &registry,
            },
        )?;
        Ok(())
    }
    pub(crate) fn inherited(&self, id: &str) -> Result<Vec<Vec<Event>>, Error> {
        self.engine.inherited_events(id)
    }

    #[cfg(any(feature = "desktop", test))]
    pub(crate) fn fork(&self, source: &str, through: u64, id: &str) -> Result<(), Error> {
        let at = self.engine.checkpoint(source, through)?;
        // A delegate's private spec, completion policy and return path cannot
        // become the definition of a new operator chat.
        let root = self.engine.execution_root(source)?;
        let config = self
            .engine
            .configuration_at(&root, if source == root { through } else { u64::MAX })?;
        let binding = Session::of(&config);
        let registries = registry(&self.home, &binding, unasked(), Some(&config.effective))?;
        self.engine.fork_configured(
            &at,
            id,
            &config,
            &Authority {
                actor: "operator",
                policy: &Operator,
                registries: &registries,
            },
        )
    }

    pub fn settings(&self, chat: &str) -> Result<Configuration, Error> {
        self.engine.configuration_at(chat, u64::MAX)
    }
    pub fn change(&self, chat: &str, position: u64, next: &Session) -> Result<(), Error> {
        let registry = registry(&self.home, next, unasked(), None)?;
        self.engine.change_config(
            chat,
            position,
            &next.config,
            &Authority {
                registries: &registry,
                policy: &Operator,
                actor: "operator",
            },
        )
    }
    /// Why the next request would process the chat again under `next`, and
    /// the tokens a conversation can fill then. Nothing is saved.
    pub fn review(&self, chat: &str, next: &Session) -> Result<(Vec<Reprocess>, u32), Error> {
        let registry = registry(&self.home, next, unasked(), None)?;
        let authority = Authority {
            registries: &registry,
            policy: &Operator,
            actor: "operator",
        };
        let causes = self.engine.reprocessing(chat, &next.config, &authority)?;
        let resolved = next.config.resolve(&registry, &Operator)?;
        let model = registry.facts(&resolved)?;
        Ok((
            causes,
            resolved.context_window.unwrap_or(model.context_window),
        ))
    }
    pub(crate) fn binding(&self, chat: &str) -> Result<Session, Box<dyn StdError>> {
        self.engine
            .with_configuration_at(chat, u64::MAX, Session::of)
            .map_err(unknown)
    }
    /// Every saved chat and its settings, oldest first, and how many more
    /// there are whose settings this version cannot read. Those stay in the
    /// log as they are.
    pub(crate) fn list(&self) -> Result<(Vec<(String, Session)>, usize), Error> {
        let (mut chats, mut unreadable) = (Vec::new(), 0);
        for chat in self.engine.chats()? {
            match self.settings(&chat.id) {
                Ok(config) => chats.push((chat.id, Session::of(&config))),
                Err(Error::NotFound(_) | Error::Invalid(_) | Error::Conflict(_)) => {
                    unreadable += 1;
                }
                Err(error) => return Err(error),
            }
        }
        Ok((chats, unreadable))
    }

    /// Every event after `position`, oldest first.
    pub(crate) fn events(&self, chat: &str, position: u64) -> Result<Vec<Event>, Error> {
        let mut events = Vec::new();
        let mut after = position;
        loop {
            let page = self.engine.events(
                chat,
                Window {
                    after: Some(after),
                    limit: Some(256),
                    ..Window::default()
                },
            )?;
            let full = page.len() == 256;
            after = page.last().map_or(after, |event| event.position);
            events.extend(page);
            if !full {
                return Ok(events);
            }
        }
    }

    /// Estimate what the next request will carry using the same baseline as the desktop.
    pub(crate) fn input_tokens(&self, chat: &str) -> Result<usize, Error> {
        let mut usage = context::Usage::default();
        for message in self.engine.inherited_view(chat)?.1 {
            usage.message(&message);
        }
        for event in self.events(chat, 0)? {
            usage.record(&event);
        }
        Ok(usage.breakdown(0).iter().sum())
    }

    /// Whether the chat has work a run can do without new input: a turn to
    /// recover, calls or a model request that are due, a continuation, or a
    /// delegate with any of these.
    pub(crate) fn resumable(&self, chat: &str) -> Result<bool, Error> {
        Ok(self.engine.capabilities(chat, 0)?.can_resume)
    }

    /// Chats that change, from now on.
    pub(crate) fn watch(&self) -> Result<Box<dyn Watch>, Error> {
        self.engine.watch()
    }

    /// Whether this process drove the chat, so that its background tasks
    /// and their news are this process's to act on.
    #[cfg(any(feature = "desktop", test))]
    pub(crate) fn drove(&self, chat: &str) -> bool {
        self.driven().contains_key(chat)
    }

    /// Whether to start the idle chat for input nobody typed, such as the end
    /// of a background task. Each arrival counts once, so a start that fails
    /// is not repeated, and never while another process runs the chat.
    pub(crate) fn wake(&self, chat: &str) -> Result<bool, Error> {
        let Some(started) = self.driven().get(chat).copied() else {
            return Ok(false);
        };
        let Some(at) = self.engine.woken(chat)?.filter(|at| *at > started) else {
            return Ok(false);
        };
        if self.claim_driver(chat)?.is_none() {
            return Ok(false);
        }
        self.driven().insert(chat.to_owned(), at);
        Ok(true)
    }

    fn driven(&self) -> MutexGuard<'_, HashMap<String, u64>> {
        self.driven.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Stop the running turn and what it handed to other agents.
    #[cfg(any(feature = "desktop", test))]
    pub(crate) fn stop(&self, chat: &str) -> Result<(), Error> {
        use runtime::engine::{Action, Control};
        self.engine.control(chat, Control::new(Action::Stop))?;
        self.runs.cancel(chat);
        let mut ended = false;
        for child in self.engine.child_ids(chat)? {
            self.runs.cancel(&child);
            ended |= !self.engine.cancel_tree(&child)?.is_empty();
        }
        if ended {
            // Each one's end reached the chat as news to act on. Only what
            // comes after a stop is.
            self.engine.control(chat, Control::new(Action::Stop))?;
        }
        Ok(())
    }

    /// When the engine continues the chat by itself, if it waits to after a
    /// temporary provider failure.
    pub(crate) fn continues_at(&self, chat: &str) -> Result<Option<SystemTime>, Error> {
        Ok(match self.engine.activity(chat)? {
            Activity::Scheduled(at) => Some(at),
            _ => None,
        })
    }

    /// Why the chat needs a new message to continue.
    pub(crate) fn blocked(&self, chat: &str) -> Result<Option<String>, Error> {
        if self.engine.activity(chat)? != Activity::Blocked {
            return Ok(None);
        }
        Ok(Some(self.failure(chat)?))
    }
}

/// What to tell the user of the chats [`Chats::list`] could not read.
pub(crate) fn unreadable(count: usize) -> Option<String> {
    let chats = match count {
        0 => return None,
        1 => "1 chat".to_owned(),
        _ => format!("{count} chats"),
    };
    Some(format!("{chats} from another version can't be opened here"))
}

fn unknown(error: Error) -> Box<dyn StdError> {
    match error {
        Error::NotFound(_) => "unknown chat".into(),
        error => error.into(),
    }
}

#[cfg(test)]
#[path = "../tests/unit/chats.rs"]
mod tests;
