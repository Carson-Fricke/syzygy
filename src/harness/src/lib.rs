//! Harnesses: the native tools, prompts and context of the first-party
//! coding harnesses (Claude Code, Codex), so a model works in Syzygy as it
//! does in its own harness.
//!
//! The runtime holds no tools or prompts; this crate does, outside it. It
//! has one implementation per capability (files, search, patches,
//! processes) and a profile per harness that offers those capabilities
//! under that harness's tool names, schemas and result formats, with its
//! prompt and context blocks. Agents choose a profile per model.

pub mod approve;
pub mod claude_code;
mod code_mode;
pub mod codex;
mod delegation;
pub mod diff;
mod dsh;
pub mod files;
mod mcp;
pub mod patch;
pub mod process;
pub mod profiles;
mod project;
pub mod search;
pub mod shell;
pub use shell::Shell;
pub mod web;
pub mod workspace;

pub use approve::{Approval, Approve};
pub use workspace::Workspace;
