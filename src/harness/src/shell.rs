//! Shell execution port. Session ownership is checked before input or termination.
pub use crate::process::{Ended, LocalShell, Owner};
use runtime::engine::configuration::PermissionMode;
use std::{path::PathBuf, sync::Arc, time::Duration};

pub struct Limit {
    pub duration: Duration,
    pub bytes: usize,
}
pub struct Command {
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub permissions: PermissionMode,
    pub limit: Limit,
    pub background: Option<Background>,
}
pub struct Background {
    pub job: String,
    pub output: PathBuf,
    pub ended: Arc<dyn Fn(Ended) + Send + Sync>,
}
pub type Ran = std::io::Result<crate::process::Ran>;
pub type Polled = Result<crate::process::Polled, String>;
pub type SessionId = Result<Session, String>;
#[derive(Clone)]
pub struct Session {
    pub workspace: String,
    pub conversation: String,
    pub id: String,
    pub initial: Option<crate::process::Polled>,
}
pub trait Shell: Send + Sync {
    fn run(&self, cmd: &Command, limit: Limit) -> Ran;
    fn start(&self, cmd: &Command, owner: Owner) -> SessionId;
    fn poll(&self, id: SessionId, input: Option<&str>, wait: Duration) -> Polled;
    fn stop(&self, id: SessionId);
}
