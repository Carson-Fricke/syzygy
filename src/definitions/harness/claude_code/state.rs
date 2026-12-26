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
        return Ok(call(setup, args, &mut None));
    }
    let Some(name) = string(args, "file_path") else {
        return Ok(call(setup, args, &mut None));
    };
    let Ok(path) = setup.workspace.resolve(name) else {
        return Ok(call(setup, args, &mut None));
    };
    let kind = format!(
        "claude.file.{}",
        file_hash(path.as_os_str().as_encoded_bytes())
    );
    let writing = matches!(ctx.tool.as_str(), "Write" | "Edit");
    let digest = || std::fs::read(&path).ok().map(|b| file_hash(&b));
    let before = writing.then(digest).flatten();
    if writing
        && let Some(hash) = &before
        && latest(ctx, &kind)?.as_ref().and_then(Value::as_str) != Some(hash.as_str())
    {
        return Ok(ToolOutcome::failed(ToolFailure::new(
            &ctx.tool,
            "Read the current version of this file before editing or overwriting it.",
        )));
    }
    // Also compare against the exact snapshot the edit was prepared from.
    let mut guarded = setup.clone();
    let approve = setup.approve.clone();
    let expected = before.clone();
    guarded.approve = Arc::new(move |action: syzygy_local_tools::Approval<'_>| {
        if let syzygy_local_tools::Approval::Edit { path, .. } = &action
            && std::fs::read(path).ok().map(|b| file_hash(&b)) != expected
        {
            return Err(std::io::Error::other("File changed. Read it again."));
        }
        approve.approve(action)
    });
    // A later writer must not get credited as if this tool had read its bytes.
    let mut version = None;
    let out = call(&guarded, args, &mut version);
    if out.ok
        && let Some(hash) = version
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
