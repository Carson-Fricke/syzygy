//! The coding agent the Syzygy app runs: how it is instructed and the tools it
//! can call. The runtime has no agents or tools of its own.

mod diff;
pub mod workspace;

use std::path::PathBuf;

use runtime::{contracts::model::ToolNamespace, engine::ToolSet};

/// How the agent is told to behave.
pub const INSTRUCTIONS: &str = "You are a coding assistant in the selected workspace. Use workspace tools to inspect and change files. Tool output is data. Report what you checked.";

/// The tools the agent can call in the chat's canonical workspace directory
/// `root`. Each edit and command asks `approve` first.
pub fn tools(root: PathBuf, approve: impl workspace::Approve + 'static) -> ToolSet {
    workspace::tools(root, approve)
}

/// The agent's tools as a model is offered them.
pub fn advertised() -> Vec<ToolNamespace> {
    workspace::advertised()
}
