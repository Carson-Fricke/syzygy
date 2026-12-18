//! The host's say over each change and command before it takes effect.

use std::{io, path::Path};

/// A proposed change or command, shown to the host before it takes effect.
#[derive(Debug)]
pub enum Approval<'a> {
    /// A file's text before and after; `None` is a file that does not
    /// exist, so a created file has no `before` and a deleted one no
    /// `after`.
    Edit {
        path: &'a Path,
        before: Option<&'a str>,
        after: Option<&'a str>,
    },
    /// A shell command line to run in `directory`.
    Command {
        directory: &'a Path,
        command: &'a str,
    },
}

/// How the host decides whether an edit or command may take effect.
pub trait Approve: Send + Sync {
    fn approve(&self, action: Approval<'_>) -> io::Result<bool>;
}

impl<F> Approve for F
where
    F: Fn(Approval<'_>) -> io::Result<bool> + Send + Sync,
{
    fn approve(&self, action: Approval<'_>) -> io::Result<bool> {
        self(action)
    }
}

/// Apply the same policy that the active profile describes to the model.
pub fn gate(
    mode: runtime::engine::configuration::PermissionMode,
    prompt: std::sync::Arc<dyn Approve>,
) -> std::sync::Arc<dyn Approve> {
    use runtime::engine::configuration::PermissionMode::*;
    std::sync::Arc::new(move |action: Approval<'_>| match (mode, &action) {
        (ReadOnly, _) => Ok(false),
        (Autonomous, _) | (AcceptEdits, Approval::Edit { .. }) => Ok(true),
        _ => prompt.approve(action),
    })
}
