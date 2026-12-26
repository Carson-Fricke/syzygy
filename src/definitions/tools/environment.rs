//! Local workspace facts supplied by a host running the command tools.
use crate::process::Interpreter;
use runtime::engine::configuration::{Facts, PermissionMode};
use std::path::PathBuf;

pub fn today() -> chrono::NaiveDate {
    chrono::Local::now().date_naive()
}

pub fn facts(workspace: PathBuf, permissions: PermissionMode) -> Facts {
    let workspace = runtime::workspace::plain(&workspace);
    Facts {
        git: workspace.ancestors().any(|dir| dir.join(".git").exists()),
        workspace,
        permissions,
        shell: Interpreter::user().name(),
        platform: std::env::consts::OS.into(),
        date: today(),
        timezone: iana_time_zone::get_timezone().unwrap_or_else(|_| "Etc/UTC".into()),
    }
}
