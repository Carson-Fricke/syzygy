//! The agent's workspace tools: list, read and edit files and run commands
//! inside the chat's workspace. The host approves each edit and command.
//! An edit reports the file it changed, with its diff, and a command what
//! it ran, with its exit code and output: the log keeps both beside the
//! call.

use runtime::{
    contracts::model::{ChangeKind, CommandRun, FileChange, ToolEffect, ToolNamespace},
    engine::{Certainty, Operation, ToolContext, ToolFailure, ToolOutcome, ToolSet, ToolSpec},
};
use serde_json::{Map, Value, json};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    iter::once,
    path::{Component, Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;

use crate::diff;

const FILE_LIMIT: usize = 1024 * 1024;
const OUTPUT_LIMIT: usize = 32 * 1024;

/// The namespace the tools are offered in.
pub const NAMESPACE: &str = "workspace";
const DESCRIPTION: &str = "Local coding tools. All paths are relative to the chat workspace.";

/// A proposed change or command, presented to the host before applying its effects.
#[derive(Debug)]
pub enum Approval<'a> {
    Edit {
        path: &'a Path,
        before: &'a str,
        after: &'a str,
    },
    Command {
        directory: &'a Path,
        program: &'a str,
        args: &'a [&'a str],
    },
}

/// How the host decides whether an edit or command may take effect.
pub trait Approve: Send + Sync {
    fn approve(&self, action: Approval<'_>) -> io::Result<bool>;
}

impl<F> Approve for F
where
    F: Fn(Approval<'_>) -> io::Result<bool> + Send + Sync,
{
    fn approve(&self, action: Approval<'_>) -> io::Result<bool> {
        self(action)
    }
}

enum Failure {
    /// Nothing changed, or what changed is known.
    Known(io::Error),
    /// An effect may have happened and must be checked before repeating it.
    Uncertain(io::Error),
    /// A command was stopped before it finished: what it did is unknown,
    /// and the effect says what ran and what it printed.
    Stopped(io::Error, ToolEffect),
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::Known(error)
    }
}

/// What a tool's code returns: the JSON the model reads, and what the call
/// did, when it did something.
struct Done {
    value: Value,
    effect: Option<ToolEffect>,
}

impl From<Value> for Done {
    fn from(value: Value) -> Self {
        Self {
            value,
            effect: None,
        }
    }
}

/// One workspace tool's code: it runs in the canonical workspace root with
/// arguments that fit the tool's schema.
type Handler = fn(&Path, &Value, &dyn Approve) -> Result<Done, Failure>;

/// The workspace tools for the chat's canonical workspace directory `root`.
/// Each edit and command asks `approve` first. The engine checks every
/// call's arguments against the tool's schema before its code runs.
pub fn tools(root: PathBuf, approve: impl Approve + 'static) -> ToolSet {
    let root: Arc<Path> = root.into();
    let approve: Arc<dyn Approve> = Arc::new(approve);
    let string = json!({"type":"string"});
    let tools: [(&str, &str, Value, Operation, Handler); 4] = [
        (
            "list",
            "List up to 200 entries in a directory.",
            json!({"path":string}),
            Operation::Read,
            list,
        ),
        (
            "read",
            "Read UTF-8 file lines. start_line starts at 1.",
            json!({"path":string, "start_line":{"type":"integer","minimum":1}}),
            Operation::Read,
            read,
        ),
        (
            "edit",
            "Replace one exact, unique occurrence in a UTF-8 file. An empty before creates a new file.",
            json!({"path":string,"before":string,"after":string}),
            Operation::Write,
            edit,
        ),
        (
            "command",
            "Run an approved executable with individual arguments in the workspace. Commands run with the user's OS permissions.",
            json!({"program":string,"args":{"type":"array","items":string}}),
            Operation::Execute,
            command,
        ),
    ];
    let mut set = ToolSet::new(NAMESPACE, DESCRIPTION);
    for (name, description, properties, operation, handler) in tools {
        let required: Vec<&String> = properties
            .as_object()
            .into_iter()
            .flat_map(Map::keys)
            .collect();
        let spec = ToolSpec {
            name: name.into(),
            description: description.into(),
            parameters: json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}),
            operation,
            strict: true,
        };
        let (root, approve) = (Arc::clone(&root), Arc::clone(&approve));
        let run = move |_: &ToolContext, arguments: &Map<String, Value>| {
            let arguments = Value::Object(arguments.clone());
            let ran = within(&root).and_then(|()| handler(&root, &arguments, approve.as_ref()));
            Ok(outcome(ran))
        };
        set.add(spec, run)
            .expect("the workspace tools have valid names and schemas");
    }
    set
}

/// The workspace tools as a model is offered them.
pub fn advertised() -> Vec<ToolNamespace> {
    tools(PathBuf::new(), |_: Approval<'_>| Ok(false)).advertised()
}

/// What the model reads: the tool's JSON output, or what went wrong and
/// whether its effects are known. What the call did goes with it.
fn outcome(ran: Result<Done, Failure>) -> ToolOutcome {
    let uncertain = |error: io::Error| {
        ToolOutcome::failed(ToolFailure {
            certainty: Some(Certainty::UnknownOutcome),
            ..ToolFailure::new("tool", error.to_string())
        })
    };
    let (outcome, effect) = match ran {
        Ok(Done { value, effect }) => (ToolOutcome::ok(value.to_string()), effect),
        Err(Failure::Known(error)) => (
            ToolOutcome::failed(ToolFailure::new("tool", error.to_string())),
            None,
        ),
        Err(Failure::Uncertain(error)) => (uncertain(error), None),
        Err(Failure::Stopped(error, effect)) => (uncertain(error), Some(effect)),
    };
    effect
        .into_iter()
        .fold(outcome, ToolOutcome::with_tool_effect)
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn path_in(root: &Path, value: &str, create: bool) -> io::Result<PathBuf> {
    let relative = Path::new(value);
    if value.is_empty()
        || (cfg!(windows) && value.contains(':'))
        || relative
            .components()
            .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err(invalid("provide a relative path inside the workspace"));
    }
    let path = root.join(relative);
    if create {
        let parent = path
            .parent()
            .ok_or_else(|| invalid("missing parent"))?
            .canonicalize()?;
        if !parent.starts_with(root) {
            return Err(invalid("path leaves workspace"));
        }
        return Ok(parent.join(
            path.file_name()
                .ok_or_else(|| invalid("missing filename"))?,
        ));
    }
    let path = path.canonicalize()?;
    if !path.starts_with(root) {
        return Err(invalid("path leaves workspace"));
    }
    Ok(path)
}

fn read_text(path: &Path) -> io::Result<String> {
    if !fs::metadata(path)?.is_file() {
        return Err(invalid("expected regular file"));
    }
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("expected regular file"));
    }
    let mut text = String::new();
    file.take((FILE_LIMIT + 1) as u64)
        .read_to_string(&mut text)?;
    if text.len() > FILE_LIMIT {
        return Err(invalid("file exceeds one MiB"));
    }
    Ok(text)
}

fn string<'a>(v: &'a Value, key: &str) -> io::Result<&'a str> {
    v[key]
        .as_str()
        .ok_or_else(|| invalid(&format!("expected string for {key}")))
}

/// Tools run only in the canonical workspace directory the host recorded.
fn within(root: &Path) -> Result<(), Failure> {
    if root.canonicalize()? != root || !root.is_dir() {
        return Err(invalid("workspace must be its original canonical directory").into());
    }
    Ok(())
}

/// A path inside the workspace as the log names it: relative to the root,
/// with `/` between its parts.
fn relative(root: &Path, path: &Path) -> String {
    let parts: Vec<_> = path
        .strip_prefix(root)
        .unwrap_or(path)
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect();
    parts.join("/")
}

fn list(root: &Path, args: &Value, _: &dyn Approve) -> Result<Done, Failure> {
    let path = path_in(root, string(args, "path")?, false)?;
    let mut entries = Vec::new();
    for entry in fs::read_dir(path)?.take(201) {
        let entry = entry?;
        entries.push(entry.file_name().to_string_lossy().into_owned());
    }
    let truncated = entries.len() > 200;
    entries.truncate(200);
    entries.sort();
    Ok(json!({"entries":entries, "truncated":truncated}).into())
}

fn read(root: &Path, args: &Value, _: &dyn Approve) -> Result<Done, Failure> {
    let start = args["start_line"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid("invalid start_line"))?;
    let file = read_text(&path_in(root, string(args, "path")?, false)?)?;
    let mut lines = Vec::new();
    let mut size = 0;
    let mut next = None;
    for (i, line) in file.lines().enumerate().skip(start - 1) {
        if line.len() >= OUTPUT_LIMIT {
            return Err(invalid("single line exceeds the output limit").into());
        }
        if size + line.len() + 1 > OUTPUT_LIMIT || lines.len() >= 200 {
            next = Some(i + 1);
            break;
        }
        size += line.len() + 1;
        lines.push(line);
    }
    Ok(json!({"start_line":start,"lines":lines,"next_line":next}).into())
}

/// Replace one exact match, or create a file. A write that changed the
/// file reports the change, with its diff.
fn edit(root: &Path, args: &Value, approve: &dyn Approve) -> Result<Done, Failure> {
    let before = string(args, "before")?;
    let after = string(args, "after")?;
    let target = string(args, "path")?;
    let path = path_in(root, target, before.is_empty())?;
    let prior = if before.is_empty() {
        if path.try_exists()? {
            return Err(invalid("file already exists").into());
        }
        String::new()
    } else {
        let old = read_text(&path)?;
        if old.matches(before).count() != 1 {
            return Err(invalid("expected one exact match").into());
        }
        old
    };
    if !approve.approve(Approval::Edit {
        path: &path,
        before,
        after,
    })? {
        return Ok(json!({"denied":true}).into());
    }
    let content = if before.is_empty() {
        after.into()
    } else {
        prior.replacen(before, after, 1)
    };
    if content.len() > FILE_LIMIT {
        return Err(invalid("edit exceeds one MiB").into());
    }
    if path_in(root, target, before.is_empty())? != path {
        return Err(invalid("file or directory changed since preview").into());
    }
    let mut tmp = NamedTempFile::new_in(path.parent().ok_or_else(|| invalid("missing parent"))?)?;
    tmp.write_all(content.as_bytes())?;
    if !before.is_empty() {
        if read_text(&path)? != prior {
            return Err(invalid("file changed since preview").into());
        }
        tmp.as_file()
            .set_permissions(fs::metadata(&path)?.permissions())?;
    }
    tmp.as_file().sync_all()?;
    if before.is_empty() {
        tmp.persist_noclobber(&path).map_err(io::Error::from)?;
    } else {
        tmp.persist(&path).map_err(io::Error::from)?;
    }
    #[cfg(unix)]
    File::open(path.parent().expect("validated parent directory"))
        .and_then(|directory| directory.sync_all())
        .map_err(Failure::Uncertain)?;
    let name = relative(root, &path);
    let (kind, old) = if before.is_empty() {
        (ChangeKind::Added, None)
    } else {
        (ChangeKind::Modified, Some(prior.as_str()))
    };
    let effect = (old != Some(content.as_str())).then(|| {
        ToolEffect::FileChange(FileChange {
            diff: diff::unified(&name, old, Some(&content)),
            path: name,
            kind,
        })
    });
    Ok(Done {
        value: json!({"written":content.len()}),
        effect,
    })
}

fn command(root: &Path, args: &Value, approve: &dyn Approve) -> Result<Done, Failure> {
    let program = string(args, "program")?;
    let argv = args["args"]
        .as_array()
        .ok_or_else(|| invalid("expected args array"))?
        .iter()
        .map(|s| {
            s.as_str()
                .ok_or_else(|| invalid("expected string argument"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    if !approve.approve(Approval::Command {
        directory: root,
        program,
        args: &argv,
    })? {
        return Ok(json!({"denied":true}).into());
    }
    if root.canonicalize()? != root {
        return Err(invalid("workspace directory changed since preview").into());
    }
    run_command(root, program, &argv)
}

fn captured(mut file: &File) -> io::Result<(String, bool)> {
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    file.take((OUTPUT_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)?;
    let truncated = bytes.len() > OUTPUT_LIMIT;
    bytes.truncate(OUTPUT_LIMIT);
    Ok((String::from_utf8_lossy(&bytes).into_owned(), truncated))
}

/// Run the command and report what ran and what it printed, also when it
/// was stopped at a limit.
fn run_command(root: &Path, program: &str, args: &[&str]) -> Result<Done, Failure> {
    let out = tempfile::tempfile()?;
    let err = tempfile::tempfile()?;
    let mut child = Command::new(program)
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(err.try_clone()?)
        .spawn()?;
    let waited = wait(&mut child, &out, &err);
    if waited.is_err() && !matches!(child.try_wait(), Ok(Some(_))) {
        let _ = child.kill();
        let _ = child.wait();
    }
    let ran = |exit_code| -> io::Result<CommandRun> {
        let (stdout, out_cut) = captured(&out)?;
        let (stderr, err_cut) = captured(&err)?;
        Ok(CommandRun {
            command: once(program)
                .chain(args.iter().copied())
                .map(str::to_owned)
                .collect(),
            exit_code,
            stdout,
            stderr,
            truncated: out_cut || err_cut,
        })
    };
    match waited {
        Ok(status) => {
            let run = ran(status.code()).map_err(Failure::Uncertain)?;
            let value = json!({"exit_code":run.exit_code,"stdout":run.stdout,
                "stderr":run.stderr,"truncated":run.truncated});
            Ok(Done {
                value,
                effect: Some(ToolEffect::Command(run)),
            })
        }
        Err(error) => Err(match ran(None) {
            Ok(run) => Failure::Stopped(error, ToolEffect::Command(run)),
            Err(_) => Failure::Uncertain(error),
        }),
    }
}

/// Wait for the command to exit within its time and output limits.
fn wait(child: &mut Child, out: &File, err: &File) -> io::Result<ExitStatus> {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if start.elapsed() >= Duration::from_secs(120)
            || out.metadata()?.len() + err.metadata()?.len() > 16 * 1024 * 1024
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "command interrupted after its time or output limit; check its effects before running it again",
            ));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
#[path = "../tests/unit/workspace.rs"]
mod tests;
