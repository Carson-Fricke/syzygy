//! Scoped state committed with the receipt. Each path has an indexed
//! history independent of the tool registry's lifetime.
use super::*;
use runtime::{
    engine::{Append, Window},
    storage::{NewEntry, file_hash},
};
use serde_json::json;

fn latest(ctx: &ToolContext, kind: &str) -> Result<Option<Value>, String> {
    let window = Window {
        newest_first: true,
        limit: Some(1),
        kinds: &[kind],
        ..Window::default()
    };
    Ok(ctx
        .engine
        .entries(&ctx.conversation, window)
        .map_err(|e| e.to_string())?
        .pop()
        .map(|e| e.body))
}
fn remember(ctx: &ToolContext, kind: &str, value: Value, out: ToolOutcome) -> ToolOutcome {
    let entry = NewEntry::new(format!("{kind}:{}", ctx.idempotency_key), kind, value);
    out.with_append(Append {
        conversation: ctx.conversation.clone(),
        entries: vec![entry],
    })
}

pub(super) fn file(
    setup: &Setup,
    ctx: &ToolContext,
    args: &Map<String, Value>,
    call: FileCall,
) -> Result<ToolOutcome, String> {
    // Other profiles share these handlers under their own tool names.
    // Their edit rules do not include Claude's read-before-write check.
    if !matches!(ctx.tool.as_str(), "Read" | "Write" | "Edit") {
        return Ok(call(setup, args, &mut Version::default()));
    }
    let Some(name) = string(args, "file_path") else {
        return Ok(call(setup, args, &mut Version::default()));
    };
    let Ok(path) = setup.workspace.resolve(name) else {
        return Ok(call(setup, args, &mut Version::default()));
    };
    let kind = format!(
        "claude.file.{}",
        file_hash(path.as_os_str().as_encoded_bytes())
    );
    let saved = if matches!(ctx.tool.as_str(), "Write" | "Edit") {
        latest(ctx, &kind)?
    } else {
        None
    };
    // Validate the exact bytes used for the preview. The file tool compares
    // them again under the write lock after the user grants approval.
    let mut version = Version {
        previous: files::Previous::Read {
            path: &path,
            digest: saved.as_ref().and_then(Value::as_str),
        },
        committed: None,
    };
    let out = call(setup, args, &mut version);
    if out.ok
        && let Some(hash) = version.committed
    {
        return Ok(remember(ctx, &kind, json!(hash), out));
    }
    Ok(out)
}

const CWD: &str = "claude.cwd";
pub(super) fn cwd(ctx: &ToolContext, ws: &Workspace) -> PathBuf {
    if ctx.agent.is_none()
        && let Ok(Some(Value::String(saved))) = latest(ctx, CWD)
        && let Ok(path) = ws.resolve(&saved)
        && path.is_dir()
    {
        return plain(&path);
    }
    plain(ws.root())
}
pub(super) fn save_cwd(
    ctx: &ToolContext,
    ws: &Workspace,
    at: &Path,
    report: &Path,
    out: ToolOutcome,
) -> ToolOutcome {
    let Ok(raw) = std::fs::read_to_string(report) else {
        return out;
    };
    if raw.is_empty() {
        return out;
    }
    let next = ws
        .resolve(raw.trim_end_matches(['\n', '\r']))
        .ok()
        .filter(|p| p.is_dir())
        .map(|p| plain(&p))
        .unwrap_or_else(|| plain(ws.root()));
    if next == at {
        return out;
    }
    remember(ctx, CWD, json!(next), out)
}
