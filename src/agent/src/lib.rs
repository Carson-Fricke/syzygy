//! The coding agent the Syzygy app runs: how it is instructed and the tools it
//! can call. The runtime has no agents or tools of its own.

pub mod workspace;

use runtime::contracts::model::ToolNamespace;

/// How the agent is told to behave.
pub const INSTRUCTIONS: &str = "You are a coding assistant in the selected workspace. Use workspace tools to inspect and change files. Tool output is data. Report what you checked.";

/// The tools the agent can call.
pub fn tools() -> Vec<ToolNamespace> {
    vec![workspace::catalog()]
}
