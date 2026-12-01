//! One path from a model's tool call to the host's code: the tool must be
//! offered and permitted, its arguments must fit its schema, and only then
//! does the host's handler run. A failure is settled by what the tool does:
//! whether anything may have changed, and whether repeating it is safe.

use std::sync::Arc;

use serde_json::Value;

use crate::{AccessDenied, ArgumentSchema, Catalog, Violation, render_violations};

/// What a tool does to the world.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Operation {
    /// Only looks. A failed read never leaves anything to check.
    Read,
    /// Changes stored state.
    Write,
    /// Has effects the host cannot see, such as running a program.
    #[default]
    Execute,
    /// Asks a person or another agent.
    Interact,
}

/// What is known after a call failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Certainty {
    /// Nothing ran.
    NotStarted,
    /// It ran and failed, and its effects are known.
    ObservedFailure,
    /// It may have changed something, which must be checked before it is
    /// repeated.
    UnknownOutcome,
}

/// How a failed call stands.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Settlement {
    pub certainty: Certainty,
    /// Whether the same call can simply be made again.
    pub retry_safe: bool,
}

impl Operation {
    /// A failure the handler reported, with what it said it knows. A read
    /// is safe to repeat and never leaves its outcome unknown.
    pub fn reported(self, declared: Option<Certainty>) -> Settlement {
        if self == Self::Read {
            let certainty = match declared {
                Some(Certainty::NotStarted) => Certainty::NotStarted,
                _ => Certainty::ObservedFailure,
            };
            return Settlement {
                certainty,
                retry_safe: true,
            };
        }
        Settlement {
            certainty: declared.unwrap_or(Certainty::ObservedFailure),
            retry_safe: false,
        }
    }

    /// A failure the handler raised instead of reporting. Once it started,
    /// only a read's outcome is known.
    pub fn raised(self, started: bool) -> Settlement {
        let read = self == Self::Read;
        let certainty = match (started, read) {
            (false, _) => Certainty::NotStarted,
            (true, true) => Certainty::ObservedFailure,
            (true, false) => Certainty::UnknownOutcome,
        };
        Settlement {
            certainty,
            retry_safe: !started || read,
        }
    }
}

/// A tool a session offers: the schema its arguments must fit, what it does,
/// and the host's code that runs it.
pub struct Registered<H> {
    pub schema: Arc<ArgumentSchema>,
    pub operation: Operation,
    pub handler: H,
}

/// Why a call never ran. Nothing happened, so it is safe to correct and repeat.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Refusal {
    /// No offered tool has the name.
    UnknownTool,
    /// The caller may not use the tool.
    Denied,
    /// The arguments break the tool's schema.
    InvalidArguments(Vec<Violation>),
}

impl Refusal {
    /// The kind of refusal, as hosts and models see it.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::UnknownTool => "unknown_tool",
            Self::Denied => "denied",
            Self::InvalidArguments(_) => "invalid_arguments",
        }
    }

    /// What to tell the model about a refused call to `tool`.
    pub fn message(&self, tool: &str) -> String {
        match self {
            Self::UnknownTool => format!("unknown tool: {tool}"),
            Self::Denied => format!("tool is not permitted by the effective policy: {tool}"),
            Self::InvalidArguments(violations) => {
                format!("invalid arguments: {}", render_violations(violations))
            }
        }
    }

    pub fn settlement(&self) -> Settlement {
        Operation::default().raised(false)
    }
}

/// The result of dispatching one call.
#[derive(Debug, Eq, PartialEq)]
pub enum Dispatched<T, E> {
    /// The handler returned. A failure it reports is settled with
    /// [`Operation::reported`].
    Finished(T),
    /// The handler never ran.
    Refused(Refusal),
    /// The handler failed instead of returning.
    Failed { error: E, settlement: Settlement },
}

impl<H> Registered<H> {
    /// Run this tool, already authorized, with `arguments`. `handle` runs
    /// only for arguments that fit the tool's schema.
    pub fn call<T, E>(
        &self,
        arguments: &Value,
        handle: impl FnOnce(&H) -> Result<T, E>,
    ) -> Dispatched<T, E> {
        let violations = self.schema.violations(arguments, "");
        if !violations.is_empty() {
            return Dispatched::Refused(Refusal::InvalidArguments(violations));
        }
        match handle(&self.handler) {
            Ok(outcome) => Dispatched::Finished(outcome),
            Err(error) => Dispatched::Failed {
                error,
                settlement: self.operation.raised(true),
            },
        }
    }
}

impl<H> Catalog<Registered<H>> {
    /// Run the tool `name` with `arguments`. `allows` is the caller's own
    /// permission check, asked only for a tool the policy permits. `handle`
    /// runs only for arguments that fit the tool's schema.
    pub fn dispatch<T, E>(
        &self,
        name: &str,
        arguments: &Value,
        allows: impl FnOnce() -> bool,
        handle: impl FnOnce(&H) -> Result<T, E>,
    ) -> Dispatched<T, E> {
        match self.authorized(name, allows) {
            Ok(tool) => tool.call(arguments, handle),
            Err(error) => Dispatched::Refused(error.into()),
        }
    }
}

impl From<AccessDenied> for Refusal {
    fn from(denied: AccessDenied) -> Self {
        match denied {
            AccessDenied::UnknownTool => Self::UnknownTool,
            AccessDenied::Denied => Self::Denied,
        }
    }
}
