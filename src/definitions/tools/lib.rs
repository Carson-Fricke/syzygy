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
pub use shell::Shell;
