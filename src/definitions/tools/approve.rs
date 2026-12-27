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

/// The part of a pending approval that determines its permission policy.
#[derive(Clone, Copy, Debug)]
pub enum ActionKind {
    Edit,
    Command,
}

impl Approval<'_> {
    pub fn kind(&self) -> ActionKind {
        match self {
            Self::Edit { .. } => ActionKind::Edit,
            Self::Command { .. } => ActionKind::Command,
        }
    }
}

impl ActionKind {
    /// None leaves the decision with the operator.
    pub fn decision(self, mode: runtime::engine::configuration::PermissionMode) -> Option<bool> {
        use runtime::engine::configuration::PermissionMode::*;
        match (mode, self) {
            (ReadOnly, _) => Some(false),
            (Autonomous, _) | (AcceptEdits, Self::Edit) => Some(true),
            _ => None,
        }
    }
}

/// Apply the same policy that the active profile describes to the model.
pub fn gate(
    mode: runtime::engine::configuration::PermissionMode,
    prompt: std::sync::Arc<dyn Approve>,
) -> std::sync::Arc<dyn Approve> {
    std::sync::Arc::new(
        move |action: Approval<'_>| match action.kind().decision(mode) {
            Some(allow) => Ok(allow),
            None => prompt.approve(action),
        },
    )
}

// A nested script can expire while the operator is reading a prompt.
thread_local! {
    static CHECK: std::cell::RefCell<Option<Box<dyn Fn() -> bool>>> = const { std::cell::RefCell::new(None) };
}
pub fn while_active<T>(active: impl Fn() -> bool + 'static, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<Box<dyn Fn() -> bool>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CHECK.set(self.0.take());
        }
    }
    let _restore = Restore(CHECK.replace(Some(Box::new(active))));
    run()
}

pub(crate) fn active() -> bool {
    CHECK.with_borrow(|check| check.as_ref().is_none_or(|f| f()))
}

pub fn request(host: &dyn Approve, action: Approval<'_>) -> io::Result<bool> {
    Ok(active() && host.approve(action)? && active())
}

pub fn command(host: &dyn Approve, directory: &Path, command: &str) -> io::Result<bool> {
    request(host, Approval::Command { directory, command })
}

pub fn program(
    host: &dyn Approve,
    directory: &Path,
    argv: &[String],
    purpose: &str,
) -> io::Result<bool> {
    command(
        host,
        directory,
        &format!(
            "{purpose}\nProgram and arguments: {}",
            serde_json::json!(argv)
        ),
    )
}

// Serialize the final compare-and-write across agents, never across an operator prompt.
pub fn writing() -> Result<std::sync::MutexGuard<'static, ()>, String> {
    static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let guard = WRITING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    active()
        .then_some(guard)
        .ok_or_else(|| "Operation cancelled".into())
}
