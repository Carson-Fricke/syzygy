//! Translate session conventions to the shared, authorized Git operations.
use runtime::{
    engine::{ToolContext, ToolError, ToolOutcome, Window, kinds, read::Fact},
    workspace::{Workspace, plain, project},
};
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use syzygy_local_tools::{Approve, worktree};

const DIRECTORY: &str = ".claude/worktrees";
const SESSION: &str = "claude.worktree";

fn setting(ws: &Workspace, key: &str) -> Option<Value> {
    [".claude/settings.local.json", ".claude/settings.json"]
        .into_iter()
        .find_map(|file| {
            let (_, text) = project::file(ws, &ws.root().join(file))?;
            serde_json::from_str::<Value>(&text)
                .ok()?
                .pointer(key)
                .cloned()
        })
}

fn fresh(ws: &Workspace) -> Result<bool, String> {
    match setting(ws, "/worktree/baseRef") {
        None => Ok(true),
        Some(v) if v == "fresh" => Ok(true),
        Some(v) if v == "head" => Ok(false),
        _ => Err("Expected worktree.baseRef to be fresh or head.".into()),
    }
}

fn hook(
    ctx: &ToolContext,
    ws: &Workspace,
    approve: &dyn Approve,
    action: worktree::Hook<'_>,
    name: &str,
) -> Result<PathBuf, String> {
    let event = match action {
        worktree::Hook::Create => "WorktreeCreate",
        worktree::Hook::Remove(_) => "WorktreeRemove",
    };
    let config = setting(ws, &format!("/hooks/{event}"));
    let commands: Vec<_> = config
        .as_ref()
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|group| group["hooks"].as_array())
        .flatten()
        .filter(|h| h["type"] == "command")
        .filter_map(|h| h["command"].as_str())
        .collect();
    let [command] = commands.as_slice() else {
        if commands.is_empty() && event == "WorktreeCreate" {
            return Err("Cannot create a worktree: not in a git repository and no WorktreeCreate hooks are configured. Configure WorktreeCreate/WorktreeRemove hooks in settings.json to use worktree isolation with other VCS systems.".into());
        }
        return Err(format!(
            "Expected one {event} command hook in settings.json."
        ));
    };
    let mut input = json!({"session_id":ctx.conversation,"cwd":plain(ws.root()),"hook_event_name":event,"name":name});
    if let worktree::Hook::Remove(path) = action {
        input["worktree_path"] = json!(path);
    }
    worktree::hook(ctx, approve, ws, action, command, &input)
}

pub(super) fn create(
    ctx: &ToolContext,
    ws: &Workspace,
    approve: &dyn Approve,
    name: &str,
    branch: Option<&str>,
) -> Result<PathBuf, String> {
    if name.len() > 64
        || name.split('/').any(|p| {
            p.is_empty()
                || p.starts_with('.')
                || p.ends_with('.')
                || p.contains("..")
                || !p
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
    {
        return Err("Invalid worktree name.".into());
    }

    if !worktree::repository(ws.root()) {
        return hook(ctx, ws, approve, worktree::Hook::Create, name);
    }
    worktree::checkout(
        ctx,
        ws,
        approve,
        &format!("{DIRECTORY}/{name}"),
        branch,
        fresh(ws)?,
    )
}

pub(super) fn random_name() -> String {
    format!(
        "agent-{}",
        syzygy_local_tools::process::random_id(12, b"0123456789abcdef")
    )
}

fn active(ctx: &ToolContext) -> Result<Option<Value>, ToolError> {
    if let Some(saved) = super::state::latest(ctx, SESSION)? {
        return Ok((!saved.is_null()).then_some(saved));
    }
    // Sessions created before the indexed state entry used only the receipt.
    let events = ctx
        .engine
        .events(
            &ctx.conversation,
            Window {
                newest_first: true,
                kinds: &[kinds::MESSAGE],
                ..Default::default()
            },
        )
        .map_err(|e| e.to_string())?;
    for event in events {
        if let Fact::CallResult(result) = event.fact
            && result.ok
        {
            if result.tool == "ExitWorktree" {
                break;
            }
            if result.tool == "EnterWorktree" {
                return Ok(result
                    .message
                    .message
                    .content()
                    .result()
                    .and_then(|v| v.get("worktree"))
                    .cloned());
            }
        }
    }
    Ok(None)
}

fn origin(state: &Value) -> Result<PathBuf, ToolError> {
    Ok(PathBuf::from(
        state["from"].as_str().ok_or("missing worktree origin")?,
    ))
}

pub(crate) fn switch(
    ctx: &ToolContext,
    args: &Map<String, Value>,
    ws: &Workspace,
    approve: &dyn Approve,
) -> Result<ToolOutcome, ToolError> {
    let root = plain(ws.root());
    let current = active(ctx)?;
    // After a removal was prepared, recovery may have sealed its receipt
    // as interrupted. The persisted workspace is authoritative in that case.
    let current = current.filter(|state| state["from"] != json!(root));
    if let Some(state) = &current
        && state["path"] != json!(root)
    {
        return Err("Worktree location has changed.".into());
    }
    if ctx.tool == "EnterWorktree" {
        let from = current
            .as_ref()
            .map(origin)
            .transpose()?
            .unwrap_or_else(|| root.clone());
        let (path, branch, hook_name) = if let Some(existing) = super::string(args, "path") {
            if args.contains_key("name") {
                return Err("Specify either name or path.".into());
            }
            let launch = Workspace::new(&from).map_err(|e| e.to_string())?;
            let restrict = (current.is_some() || ctx.agent.is_some()).then_some(DIRECTORY);
            (
                worktree::linked(&launch, &root, existing, restrict, approve)?,
                None,
                None,
            )
        } else {
            if current.is_some() {
                return Err("Already in a worktree session.".into());
            }
            let name = super::string(args, "name")
                .map(str::to_owned)
                .unwrap_or_else(random_name);
            let branch = format!("worktree-{name}");
            let git = worktree::repository(ws.root());
            let path = create(ctx, ws, approve, &name, Some(&branch))?;
            (path, git.then_some(branch), (!git).then_some(name))
        };
        let mut state = json!({"from":from,"path":path,"branch":branch});
        let mut fields = Map::new();
        fields.insert("worktree".into(), state.clone());
        if let Some(name) = hook_name {
            state["hook_name"] = name.into();
        }
        let change = ctx
            .change_workspace(path.clone(), worktree::repository(&path))
            .map_err(|e| e.to_string())?;
        let out = ToolOutcome::ok(format!("Entered worktree at {}", path.display()))
            .with_result(fields)
            .with_append(change);
        return Ok(super::state::remember(ctx, SESSION, state, out));
    }
    let Some(state) = current else {
        return Ok(super::deferred::failure("No-op: there is no active EnterWorktree session to exit. This tool only operates on worktrees created by EnterWorktree in the current session — it will not touch worktrees created manually or in a previous session. No filesystem changes were made.".into()));
    };

    let from = origin(&state)?;
    let mut message = format!("Returned to {}", from.display());
    let outcome = match super::string(args, "action") {
        Some("keep") => {
            let launch = Workspace::new(&from).map_err(|e| e.to_string())?;
            let change = ctx
                .change_workspace(from.clone(), worktree::repository(launch.root()))
                .map_err(|e| e.to_string())?;
            ToolOutcome::ok(format!("{message}. Worktree kept at {}", root.display()))
                .with_append(change)
        }
        Some("remove") if state["hook_name"].is_string() => {
            let launch = Workspace::new(&from).map_err(|e| e.to_string())?;
            hook(
                ctx,
                &launch,
                approve,
                worktree::Hook::Remove(&root),
                state["hook_name"].as_str().unwrap(),
            )?;
            ToolOutcome::ok(message)
        }
        Some("remove") => {
            let branch = state["branch"]
                .as_str()
                .ok_or("A pre-existing worktree can only be kept.")?;
            if let Some(e) = worktree::remove(
                ctx,
                approve,
                &root,
                &from,
                branch,
                args.get("discard_changes") == Some(&Value::Bool(true)),
            )? {
                message.push_str(&format!(". Branch {branch} retained: {e}"));
            }
            ToolOutcome::ok(message)
        }
        _ => return Err("Specify keep or remove.".into()),
    };
    Ok(super::state::remember(ctx, SESSION, Value::Null, outcome))
}
