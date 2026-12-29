//! Reusable local tools. Profiles supply their model-specific presentation.
pub mod approve;
pub mod diff;
pub mod environment;
pub mod files;
pub mod mcp;
pub mod patch;
pub mod pdf;
pub mod process;
pub mod search;
pub mod shell;
pub mod web;
pub mod worktree;

pub use approve::{Approval, Approve};
use runtime::workspace::Workspace;
use serde_json::{Value, json};
pub use shell::Shell;

/// Function declaration shared by native and MCP tools.
pub fn spec(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({"name":name,"description":description,
        "parameters":{"type":"object","properties":properties,"required":required,"additionalProperties":false}})
}
