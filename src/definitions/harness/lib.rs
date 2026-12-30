//! Model-specific prompts, tool catalogs, result formats and context.
//! Each profile uses the same local tool implementations and runtime contracts.
pub mod catalog;
pub mod claude_code;
mod code_mode;
pub mod codex;
mod delegation;
mod dsh;
mod files;
pub mod patch_output;
pub mod presentation;
pub mod profiles;
mod search;
mod shell;
pub mod transcript;
