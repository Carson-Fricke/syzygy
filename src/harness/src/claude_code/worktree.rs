//! A local child checkout stays available for inspection and replay.
use crate::{Approval, Approve, Workspace, workspace::plain};
use std::{fs, path::PathBuf, process::Command};

use runtime::engine::{ToolContext, ToolError, ToolOutcome, Window, read::Fact};
use serde_json::{Map, Value, json};
use std::path::Path;

fn git(root: &Path) -> Command {
    let mut git = Command::new("git");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        git.creation_flags(0x08000000);
    }
    git.current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    git
}

fn run(command: &mut Command) -> Result<String, String> {
    let output = command.output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim_end().into())
}

fn authorize(approve: &dyn Approve, root: &Path, command: &str) -> Result<(), String> {
    if !approve
        .approve(Approval::Command {
            directory: root,
            command,
        })
        .map_err(|e| e.to_string())?
    {
        return Err("Worktree operation was declined.".into());
    }
    Ok(())
}

fn checkout(
    ws: &Workspace,
    approve: &dyn Approve,
    name: &str,
    branch: Option<&str>,
) -> Result<PathBuf, String> {
    let root = plain(ws.root());
    if !root.join(".git").exists() {
        return Err("Cannot create a worktree: not in a git repository and no WorktreeCreate hooks are configured. Configure WorktreeCreate/WorktreeRemove hooks in settings.json to use worktree isolation with other VCS systems.".into());
    }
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
    let relative = format!(".claude/worktrees/{name}");
    let resolve = || {
        ws.resolve(&relative)
            .map(|p| plain(&p))
            .map_err(|e| e.to_string())
    };
    let path = resolve()?;
    if path.symlink_metadata().is_ok() {
        return Err("The worktree path already exists.".into());
    }
    let flags = branch.map_or("--detach".into(), |b| format!("-b {b}"));
    authorize(
        approve,
        &root,
        &format!("git worktree add {flags} -- {relative} HEAD"),
    )?;
    fs::create_dir_all(path.parent().ok_or("invalid worktree path")?).map_err(|e| e.to_string())?;
    let path = resolve()?;
    let mut add = git(&root);
    add.args(["worktree", "add"]);
    match branch {
        Some(branch) => add.args(["-b", branch]),
        None => add.arg("--detach"),
    };
    run(add.arg("--").arg(&path).arg("HEAD"))
        .map_err(|e| format!("Cannot create an isolated worktree: {e}"))?;
    Ok(path)
}

pub(super) fn create(ws: &Workspace, approve: &dyn Approve) -> Result<PathBuf, String> {
    checkout(ws, approve, &random_name(), None)
}

fn random_name() -> String {
    format!(
        "agent-{}",
        crate::process::random_id(12, b"0123456789abcdef")
    )
}

fn active(ctx: &ToolContext) -> Result<Option<Value>, ToolError> {
    let events = ctx
        .engine
        .events(
            &ctx.conversation,
            Window {
                newest_first: true,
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

pub(crate) fn switch(
    ctx: &ToolContext,
    args: &Map<String, Value>,
    ws: &Workspace,
    approve: &dyn Approve,
) -> Result<ToolOutcome, ToolError> {
    let root = plain(ws.root());
    let current = active(ctx)?;
    if ctx.tool == "EnterWorktree" {
        if current.is_some() {
            return Err("Already in a worktree session.".into());
        }
        let (path, branch) = if let Some(existing) = super::string(args, "path") {
            if args.contains_key("name") {
                return Err("Specify either name or path.".into());
            }
            let path = plain(
                &ws.resolve(existing)
                    .and_then(fs::canonicalize)
                    .map_err(|e| e.to_string())?,
            );
            let list = run(git(&root).args(["worktree", "list", "--porcelain", "-z"]))?;
            let registered = list
                .split('\0')
                .filter_map(|s| s.strip_prefix("worktree "))
                .filter_map(|p| fs::canonicalize(p).ok())
                .any(|p| plain(&p) == path);
            if path == root || !registered {
                return Err("Not a linked worktree of this repository.".into());
            }
            authorize(
                approve,
                &root,
                &format!("Switch to worktree {}", path.display()),
            )?;
            (path, None)
        } else {
            let name = super::string(args, "name")
                .map(str::to_owned)
                .unwrap_or_else(random_name);
            let branch = format!("worktree-{name}");
            (checkout(ws, approve, &name, Some(&branch))?, Some(branch))
        };
        let mut fields = Map::new();
        fields.insert(
            "worktree".into(),
            json!({"from":root,"path":path,"branch":branch}),
        );
        let change = ctx
            .change_workspace(path.clone(), true)
            .map_err(|e| e.to_string())?;
        return Ok(
            ToolOutcome::ok(format!("Entered worktree at {}", path.display()))
                .with_result(fields)
                .with_append(change),
        );
    }
    let Some(state) = current else {
        return Ok(super::deferred::failure("No-op: there is no active EnterWorktree session to exit. This tool only operates on worktrees created by EnterWorktree in the current session — it will not touch worktrees created manually or in a previous session. No filesystem changes were made.".into()));
    };
    let from = PathBuf::from(state["from"].as_str().ok_or("missing worktree origin")?);
    if state["path"] != json!(root) || !from.join(".git").exists() {
        return Err("Worktree location has changed.".into());
    }
    let change = ctx
        .change_workspace(from.clone(), true)
        .map_err(|e| e.to_string())?;
    let mut message = format!("Returned to {}", from.display());
    match super::string(args, "action") {
        Some("keep") => message.push_str(&format!(". Worktree kept at {}", root.display())),
        Some("remove") => {
            let branch = state["branch"]
                .as_str()
                .ok_or("A pre-existing worktree can only be kept.")?;
            let current = run(git(&root).args(["branch", "--show-current"]))?;
            if current != branch {
                return Err("The worktree branch changed. Keep the worktree.".into());
            }
            let dirty = !run(git(&root).args(["status", "--porcelain", "--ignored"]))?.is_empty();
            let ahead =
                !run(git(&from).args(["rev-list", "--max-count=1", &format!("HEAD..{branch}")]))?
                    .is_empty();
            if (dirty || ahead) && args.get("discard_changes") != Some(&Value::Bool(true)) {
                return Err("Worktree has changes or unmerged commits. Keep it or explicitly set discard_changes.".into());
            }
            let force = dirty || ahead;
            let flag = if force { "--force" } else { "" };
            let delete = if force { "-D" } else { "-d" };
            authorize(
                approve,
                &from,
                &format!(
                    "git worktree remove {flag} -- \"{}\" && git branch {delete} -- {branch}",
                    root.display()
                ),
            )?;
            let mut remove = git(&from);
            remove.args(["worktree", "remove"]);
            if force {
                remove.arg("--force");
            }
            run(remove.arg("--").arg(&root))?;
            if let Err(e) = run(git(&from).args(["branch", delete, "--", branch])) {
                message.push_str(&format!(". Branch {branch} retained: {e}"));
            }
        }
        _ => return Err("Specify keep or remove.".into()),
    }
    Ok(ToolOutcome::ok(message).with_append(change))
}
