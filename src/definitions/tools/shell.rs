//! The shell port: where a harness's command tools run their commands. A
//! command the call's permissions don't allow is refused, and only the
//! conversation that opened a session reaches it. Errors are texts the model
//! reads.
use std::{path::PathBuf, time::Duration};

use runtime::engine::configuration::PermissionMode;

pub use crate::process::{Ended, LocalShell, Notice, Owner, Polled, Ran};

/// A command to run, under the permissions of the call that asks for it.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Command {
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub permissions: PermissionMode,
    pub limit: Limit,
}

/// How long to wait for a command, and how many bytes to keep of its output.
#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct Limit {
    pub duration: Duration,
    pub bytes: usize,
}

/// Where a command that outlives its call reports to.
pub struct Background {
    /// An approved event source in place of a command.
    pub socket: Option<WebSocket>,
    /// The job that records it.
    pub job: String,
    /// The file both output streams are written to.
    pub output: PathBuf,
    /// Optional streaming consumer for stdout. Stderr stays in the log.
    pub on_line: Option<Box<dyn FnMut(String) + Send>>,
    /// What to tell the conversation of how it ended.
    pub ended: Box<dyn FnOnce(&Ended) -> Notice + Send>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSocket {
    pub url: String,
    #[serde(default)]
    pub protocols: Vec<String>,
}

/// A host can supply one runner while each tool depends only on its own port.
pub trait Shell: BatchShell + InteractiveSessions {}
impl<T: BatchShell + InteractiveSessions> Shell for T {}
pub trait BatchShell: CommandRunner + BackgroundJobs {}
impl<T: CommandRunner + BackgroundJobs> BatchShell for T {}

pub trait CommandRunner: Send + Sync {
    /// Lets fixed local helpers honor the same stop signal as shell calls.
    fn cancelled(&self) -> bool {
        false
    }
    /// Run a command until it exits, or stop it at its limit.
    fn run(&self, command: &Command) -> Result<Ran, String>;
}
pub trait BackgroundJobs: Send + Sync {
    /// Start a command and return at once. It is stopped at its limit.
    fn background(&self, command: &Command, owner: Owner, task: Background) -> Result<(), String>;

    fn stop_background(&self, _owner: &Owner, _job: &str) -> bool {
        false
    }
}
pub trait InteractiveSessions: Send + Sync {
    /// Start a command with its input open and wait for it up to its limit.
    /// One still running then stays open as the session whose id this
    /// returns.
    fn open(&self, command: &Command, owner: &Owner) -> Result<(Option<String>, Polled), String>;

    /// PTY sessions require an interactive terminal backend.
    fn open_pty(
        &self,
        _command: &Command,
        _owner: &Owner,
    ) -> Result<(Option<String>, Polled), String> {
        Err("this shell does not support a PTY".into())
    }
    /// Write `input` to a session and read what it prints within `wait`.
    fn poll(
        &self,
        owner: &Owner,
        session: &str,
        input: &str,
        wait: Duration,
    ) -> Result<Polled, String>;
}
