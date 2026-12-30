//! A call's context in an engine of its own and profiles over a temporary workspace.
#![allow(dead_code)] // Not every test file uses all of it.

use std::{path::Path, sync::Arc};

use runtime::workspace::Workspace;
use runtime::{
    engine::{
        Engine, Host, Kind, Settings, ToolContext,
        configuration::{Facts, PermissionMode, Registries},
    },
    storage::MemoryLog,
};
use serde_json::Map;
use syzygy_harness::{claude_code::Setup, profiles::Local};
use syzygy_local_tools::{Approval, process::LocalShell};

struct Quiet;

impl Host for Quiet {}

pub fn context() -> ToolContext {
    let engine = Engine::new(
        Arc::new(MemoryLog::default()),
        "tests",
        Arc::new(Quiet),
        Settings::default(),
    )
    .unwrap();
    engine
        .create_chat("chat", Default::default(), Map::new())
        .unwrap();
    ToolContext {
        assignment: None,
        engine,
        workspace: "tests".into(),
        chat: "chat".into(),
        conversation: "chat".into(),
        kind: Kind::Chat,
        agent: None,
        workflow: None,
        actor: None,
        invocation: "request".into(),
        request_message: "message".into(),
        call_id: "call".into(),
        tool: "tool".into(),
        idempotency_key: "key".into(),
    }
}

pub fn claude_setup(root: &Path, tasks: &Path) -> Setup {
    Setup {
        workspace: Workspace::new(root).unwrap(),
        tasks: tasks.to_path_buf(),
        processes: Arc::new(LocalShell::default()),
        permissions: PermissionMode::Ask,
        approve: Arc::new(|_: Approval<'_>| Ok(true)),
    }
}

/// The local profiles over the workspace at `root`, approving everything.
pub fn registries(root: &Path) -> Registries {
    let facts = Facts {
        workspace: root.into(),
        platform: "test".into(),
        shell: "sh".into(),
        date: "2026-01-01".parse().unwrap(),
        timezone: "UTC".into(),
        git: false,
        permissions: PermissionMode::Autonomous,
    };
    let mut registries = Registries::default();
    Local {
        tasks: root.join("tasks"),
        shell: Arc::new(LocalShell::default()),
        approve: Arc::new(|_: Approval<'_>| Ok(true)),
    }
    .register(&mut registries, &facts)
    .unwrap();
    registries
}
