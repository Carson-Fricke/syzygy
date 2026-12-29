//! Git operations scoped to a previously authorized workspace. No profile
//! naming, session routing or model-facing declarations live here.
use crate::{Approve, process};
use runtime::{
    engine::{Participant, ToolContext},
    workspace::{Workspace, plain},
};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

fn git(root: &Path) -> Command {
    let mut git = process::program_command("git", root);
    git.env_remove("GIT_DIR")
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
    if !crate::approve::command(approve, root, command).map_err(|e| e.to_string())? {
        return Err("Worktree operation was declined.".into());
    }
    Ok(())
}

pub fn repository(root: &Path) -> bool {
    root.join(".git").exists()
}

/// Only use a remote default that Git has actually recorded. Repositories
/// without a remote tracking HEAD (including offline repos) use local HEAD.
fn base(root: &Path, fresh: bool) -> &'static str {
    if fresh
        && run(git(root).args([
            "rev-parse",
            "--verify",
            "--quiet",
            "refs/remotes/origin/HEAD^{commit}",
        ]))
        .is_ok()
    {
        "refs/remotes/origin/HEAD"
    } else {
        "HEAD"
    }
}

pub fn checkout(
    ctx: &ToolContext,
    ws: &Workspace,
    approve: &dyn Approve,
    relative: &str,
    branch: Option<&str>,
    fresh: bool,
) -> Result<PathBuf, String> {
    let root = plain(ws.root());
    let base = base(&root, fresh);
    let resolve = || {
        ws.resolve(relative)
            .map(|p| plain(&p))
            .map_err(|e| e.to_string())
    };
    let path = resolve()?;
    if path.symlink_metadata().is_ok() {
        return Err("The worktree path already exists.".into());
    }
    let flags = branch.map_or("--detach".into(), |b| format!("-b {b}"));
    let description = format!("git worktree add {flags} -- {relative} {base}");
    authorize(approve, &root, &description)?;
    ctx.record_intent(&format!(
        "Check {} for the result of {description}",
        path.display()
    ))
    .map_err(|e| e.to_string())?;
    fs::create_dir_all(path.parent().ok_or("invalid worktree path")?).map_err(|e| e.to_string())?;
    if resolve()? != path || path.symlink_metadata().is_ok() {
        return Err("The worktree path changed.".into());
    }
    let mut add = git(&root);
    add.args(["worktree", "add"]);
    match branch {
        Some(branch) => add.args(["-b", branch]),
        None => add.arg("--detach"),
    };
    run(add.arg("--").arg(&path).arg(base))
        .map_err(|e| format!("Cannot create an isolated worktree: {e}"))?;
    Ok(path)
}

fn canonical(path: &Path) -> Result<PathBuf, String> {
    path.canonicalize()
        .map(|p| plain(&p))
        .map_err(|e| e.to_string())
}

/// Resolve the primary repository from the administrative records, never
/// accepting a directory just because it contains a .git file.
fn primary(path: &Path) -> Result<PathBuf, String> {
    // Older Git for Windows has no -z support for this command. Decode
    // only unquoted path records and fail closed on ambiguous names.
    let list = run(git(path).args([
        "-c",
        "core.quotePath=false",
        "worktree",
        "list",
        "--porcelain",
    ]))?;
    let mut paths = list
        .lines()
        .filter_map(|s| s.strip_prefix("worktree "))
        .map(Path::new);
    let main = canonical(paths.next().ok_or("No main worktree.")?)?;
    if path != main && !paths.any(|p| canonical(p).is_ok_and(|p| p == path)) {
        return Err("Not a linked worktree of this repository.".into());
    }
    Ok(main)
}

pub fn linked(
    origin: &Workspace,
    current: &Path,
    target: &str,
    restrict_to: Option<&str>,
    approve: &dyn Approve,
) -> Result<PathBuf, String> {
    let root = plain(origin.root());
    let target = if Path::new(target).is_absolute() {
        PathBuf::from(target)
    } else {
        current.join(target)
    };
    let target = canonical(
        &origin
            .resolve(target.to_str().ok_or("Invalid path")?)
            .map_err(|e| e.to_string())?,
    )?;
    let main = primary(&target)?;
    if target == main || target == current || !main.starts_with(&root) {
        return Err("Not a linked worktree of this repository.".into());
    }
    if let Some(folder) = restrict_to
        && (main != primary(current)? || !target.starts_with(main.join(folder)))
    {
        return Err("Expected a worktree of the current repository.".into());
    }
    authorize(
        approve,
        current,
        &format!("Switch to worktree {}", target.display()),
    )?;
    Ok(target)
}

fn idle(ctx: &ToolContext, path: &Path) -> Result<(), String> {
    let busy = "A task may still be running in this worktree. Wait for it or keep the worktree.";
    let agents = ctx
        .engine
        .agents(&ctx.conversation)
        .map_err(|e| e.to_string())?;
    for node in &agents {
        if node.id() == ctx.conversation {
            continue;
        }
        let terminal = match &node.participant {
            Participant::Agent(a) => a.status.terminal(),
            Participant::Workflow { status, .. } => status.terminal(),
        };
        if !terminal {
            return Err(busy.into());
        }
    }
    for tracked in ctx.engine.jobs(None).map_err(|e| e.to_string())? {
        if tracked.state.ended()
            || !matches!(
                tracked.job.kind.as_str(),
                process::BACKGROUND | process::SESSION
            )
        {
            continue;
        }
        if let Some(cwd) = tracked.job.detail.get("cwd").and_then(|v| v.as_str()) {
            if plain(Path::new(cwd)).starts_with(path) {
                return Err(busy.into());
            }
        } else if tracked.conversation == ctx.conversation
            || agents.iter().any(|node| node.id() == tracked.conversation)
        {
            return Err(busy.into());
        }
    }
    Ok(())
}

fn check(root: &Path, from: &Path, branch: &str, discard: bool) -> Result<(bool, String), String> {
    if canonical(root)? != root
        || primary(root)? != primary(from)?
        || root == from
        || run(git(root).args(["branch", "--show-current"]))? != branch
    {
        return Err("The worktree branch changed. Keep the worktree.".into());
    }
    let tip = run(git(root).args(["rev-parse", "HEAD"]))?;
    let dirty = !run(git(root).args(["status", "--porcelain", "--ignored"]))?.is_empty();
    let ahead =
        !run(git(from).args(["rev-list", "--max-count=1", &format!("HEAD..{branch}")]))?.is_empty();
    if (dirty || ahead) && !discard {
        return Err(
            "Worktree has changes or unmerged commits. Keep it or explicitly set discard_changes."
                .into(),
        );
    }
    Ok((dirty || ahead, tip))
}

fn return_before_removal(ctx: &ToolContext, root: &Path, from: &Path) -> Result<(), String> {
    if plain(
        &ctx.configuration()
            .map_err(|e| e.to_string())?
            .facts
            .workspace,
    ) != root
        || canonical(from)? != from
    {
        return Err("Worktree location has changed.".into());
    }
    ctx.leave_workspace(from.to_owned(), repository(from))
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Persist the safe return location before removing the current directory.
/// A failure beyond that point is equivalent to keeping the checkout.
pub fn remove(
    ctx: &ToolContext,
    approve: &dyn Approve,
    root: &Path,
    from: &Path,
    branch: &str,
    discard: bool,
) -> Result<Option<String>, String> {
    idle(ctx, root)?;
    let (force, tip) = check(root, from, branch, discard)?;
    let flag = if force { "--force" } else { "" };
    let delete = if force { "-D" } else { "-d" };
    let description = format!(
        "git worktree remove {flag} -- \"{}\" && git branch {delete} -- {branch}",
        root.display()
    );
    authorize(approve, from, &description)?;
    idle(ctx, root)?;
    if check(root, from, branch, discard)? != (force, tip.clone()) {
        return Err("The worktree changed during approval.".into());
    }
    ctx.record_intent(&format!(
        "Check {branch} and {} before repeating {description}",
        root.display()
    ))
    .map_err(|e| e.to_string())?;
    return_before_removal(ctx, root, from)?;
    let mut remove = git(from);
    remove.args(["worktree", "remove"]);
    if force {
        remove.arg("--force");
    }
    run(remove.arg("--").arg(root))
        .map_err(|e| format!("Returned to {}. Removal failed: {e}", from.display()))?;
    if run(git(from).args(["rev-parse", "--verify", &format!("refs/heads/{branch}")])).as_ref()
        != Ok(&tip)
    {
        return Ok(Some("The branch changed during removal.".into()));
    }
    Ok(run(git(from).args(["branch", delete, "--", branch])).err())
}

/// An approved command can supply an isolated directory for a non-Git VCS.
/// Both operations are confined to the original workspace and reuse the
/// same task guard and durable return protocol as Git.
pub enum Hook<'a> {
    Create,
    Remove(&'a Path),
}

pub fn hook(
    ctx: &ToolContext,
    approve: &dyn Approve,
    ws: &Workspace,
    action: Hook<'_>,
    command: &str,
    input: &serde_json::Value,
) -> Result<PathBuf, String> {
    use runtime::engine::configuration::{Capability, PermissionMode};
    use std::{
        io::{Seek, Write},
        time::Duration,
    };
    let current = ctx
        .engine
        .configuration_at(&ctx.conversation, u64::MAX)
        .map_err(|e| e.to_string())?;
    let caps = &current.effective.resolved.capabilities;
    if current.facts.permissions == PermissionMode::ReadOnly
        || !caps.contains(Capability::Shell)
        || !caps.contains(Capability::WriteFiles)
    {
        return Err("Worktree hooks require shell and write access.".into());
    }
    let root = plain(ws.root());
    if let Hook::Remove(path) = action {
        let target = ws
            .resolve(path.to_str().ok_or("Invalid worktree path")?)
            .map_err(|e| e.to_string())?;
        if path == root || canonical(&target)? != path {
            return Err("Worktree location has changed.".into());
        }
        idle(ctx, path)?;
    }
    let argv = process::Interpreter::bash()
        .map_err(|e| e.to_string())?
        .argv(command, false);
    let description = format!("Run worktree hook in {} with input {input}", root.display());
    if !crate::approve::program(approve, &root, &argv, &description).map_err(|e| e.to_string())? {
        return Err("Worktree operation was declined.".into());
    }
    let mut stdin = tempfile::tempfile().map_err(|e| e.to_string())?;
    writeln!(stdin, "{input}")
        .and_then(|_| stdin.rewind())
        .map_err(|e| e.to_string())?;
    ctx.record_intent(&description).map_err(|e| e.to_string())?;
    if let Hook::Remove(path) = action {
        idle(ctx, path)?;
        return_before_removal(ctx, path, &root)?;
    }
    let output = process::run_until(
        &argv,
        &root,
        Duration::from_secs(60),
        64 * 1024,
        stdin.into(),
        || false,
    )
    .map_err(|e| e.to_string())?;
    if output.code != Some(0) || output.truncated {
        return Err(format!("Worktree hook failed: {}", output.stderr.trim()));
    }
    if matches!(action, Hook::Remove(_)) {
        return Ok(root);
    }
    let target = ws
        .resolve(output.stdout.trim())
        .map_err(|e| e.to_string())?;
    let target = canonical(&target)?;
    if target == root || !target.is_dir() {
        return Err("The hook must return an isolated workspace directory.".into());
    }
    Ok(target)
}
