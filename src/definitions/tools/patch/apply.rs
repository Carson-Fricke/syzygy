// Ported from openai/codex at `rust-v0.179.0` (def35dc), Apache License 2.0;
// see `../third_party/codex/LICENSE`. From `codex-rs/apply-patch/src/invocation.rs`
// (`verify_apply_patch_args`), `codex-rs/apply-patch/src/lib.rs`
// (`apply_hunks_to_files`, `write_file_with_missing_parent_retry`) and
// `codex-rs/core/src/safety.rs` (the empty patch). Changed: synchronous;
// paths resolved through `Workspace`, which refuses any outside it; the whole
// patch is planned before a file is written, each hunk seeing the files as
// the hunks before it leave them.

//! Planning a patch's changes without writing anything, then writing them.

use std::{
    collections::{HashMap, HashSet},
    error::Error,
    fmt, io,
    path::{Path, PathBuf},
};

use super::{
    Change, Destination, Kind, PatchError, display_path, file_update, local_fs,
    parser::{self, Hunk, ParseError},
};
use crate::Workspace;

/// The changes `patch` makes in `workspace`, worked out from the files as
/// they are now, without writing anything.
///
/// Each path is resolved in the workspace, which refuses paths outside it.
/// The checks and their messages are Codex's: a patch that names one file
/// twice, a file to delete or update that cannot be read as text, and
/// update lines that are not in the file all fail. A hunk sees the files as
/// the hunks before it leave them, as when Codex applies the patch.
pub fn plan(workspace: &Workspace, patch: &str) -> Result<Vec<Change>, PatchError> {
    let hunks = parser::parse(patch)?.hunks;
    if hunks.is_empty() {
        return Err(PatchError::Empty);
    }
    let mut files = Planned::default();
    let mut sources = HashSet::new();
    let mut changes = Vec::with_capacity(hunks.len());
    for hunk in hunks {
        let path = resolve(workspace, hunk.paths().0)?;
        if !sources.insert(path.clone()) {
            return Err(ParseError::InvalidPatchError(format!(
                "multiple operations target {}",
                display_path(&path)
            ))
            .into());
        }
        let change = match hunk {
            Hunk::AddFile {
                path: written,
                contents,
            } => {
                // Codex writes over a file already there.
                let before = files.read(&path).ok();
                files.set(&path, Some(contents.clone()));
                Change {
                    path,
                    written,
                    kind: Kind::Add,
                    before,
                    after: Some(contents),
                }
            }
            Hunk::DeleteFile { path: written } => {
                let before = files.read(&path).map_err(|source| PatchError::Io {
                    context: format!("Failed to read {}", display_path(&path)),
                    source,
                })?;
                files.set(&path, None);
                Change {
                    path,
                    written,
                    kind: Kind::Delete,
                    before: Some(before),
                    after: None,
                }
            }
            Hunk::UpdateFile {
                path: written,
                move_path,
                chunks,
            } => {
                let before = files.read(&path).map_err(|source| PatchError::Io {
                    context: format!("Failed to read file to update {}", display_path(&path)),
                    source,
                })?;
                let after =
                    file_update::derive_new_contents(&before, &display_path(&path), &chunks)?;
                let move_to = match move_path {
                    Some(written) => {
                        let destination = resolve(workspace, &written)?;
                        let before = files.read(&destination).ok();
                        Some(Destination {
                            before,
                            path: destination,
                            written,
                        })
                    }
                    None => None,
                };
                // A move writes its destination, then removes its source.
                let at = move_to.as_ref().map_or(&path, |to| &to.path);
                files.set(at, Some(after.clone()));
                if move_to.is_some() {
                    files.set(&path, None);
                }
                Change {
                    path,
                    written,
                    kind: Kind::Update { move_to },
                    before: Some(before),
                    after: Some(after),
                }
            }
        };
        changes.push(change);
    }
    Ok(changes)
}

/// Recheck each dependency and undo completed writes if a later operation fails.
/// Never undo a subsequent writer's changes.
pub fn commit(changes: &[Change]) -> io::Result<()> {
    let mut applied = Vec::new();
    for change in changes {
        let result = apply_one(change, &mut applied);
        if let Err(cause) = result {
            let mut errors = Vec::new();
            for (path, old, new) in applied.into_iter().rev() {
                if let Err(e) = replace(path, new, old) {
                    errors.push(format!("{}: {e}", path.display()));
                }
            }
            return if errors.is_empty() {
                Err(cause)
            } else {
                Err(io::Error::other(format!(
                    "{cause}. Undo failed for {}",
                    errors.join(", ")
                )))
            };
        }
    }
    Ok(())
}

type Step<'a> = (&'a Path, Option<&'a str>, Option<&'a str>);

fn apply_one<'a>(change: &'a Change, applied: &mut Vec<Step<'a>>) -> io::Result<()> {
    let mut apply = |step: Step<'a>| {
        replace(step.0, step.1, step.2)?;
        applied.push(step);
        Ok::<_, io::Error>(())
    };
    let old = change.before.as_deref();
    let new = change.after.as_deref();
    if let Kind::Update { move_to: Some(to) } = &change.kind {
        apply((&to.path, to.before.as_deref(), new))?;
        apply((&change.path, old, None))
    } else {
        apply((&change.path, old, new))
    }
}

fn replace(path: &Path, before: Option<&str>, after: Option<&str>) -> io::Result<()> {
    let current = match local_fs::read_file_text(path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(failed("Failed to write file", path, e)),
    };
    if current.as_deref() != before {
        return Err(io::Error::other(format!(
            "{} changed after planning",
            path.display()
        )));
    }
    match after {
        Some(text) => write_file_with_missing_parent_retry(path, text.as_bytes()),
        None => remove(path, "Failed to delete file"),
    }
}

/// The files as the hunks planned so far leave them, `None` for one they
/// delete or move away. Other files are read from disk.
#[derive(Default)]
struct Planned(HashMap<PathBuf, Option<String>>);

impl Planned {
    fn read(&self, path: &Path) -> io::Result<String> {
        match self.0.get(path) {
            Some(Some(text)) => Ok(text.clone()),
            // The error of reading a missing file: "not found" is OS error 2
            // on Windows and Unix alike.
            Some(None) => Err(io::Error::from_raw_os_error(2)),
            None => local_fs::read_file_text(path),
        }
    }

    fn set(&mut self, path: &Path, text: Option<String>) {
        self.0.insert(path.to_path_buf(), text);
    }
}

/// The path a hunk names, inside the workspace.
fn resolve(workspace: &Workspace, path: &str) -> Result<PathBuf, PatchError> {
    workspace
        .resolve(path)
        .map_err(|source| match source.kind() {
            io::ErrorKind::PermissionDenied => PatchError::Outside {
                path: path.to_owned(),
                workspace: display_path(workspace.root()),
            },
            _ => PatchError::Io {
                context: format!("Failed to resolve {path}"),
                source,
            },
        })
}

/// Writes a file, creating its parent directories if they are missing.
fn write_file_with_missing_parent_retry(path: &Path, contents: &[u8]) -> io::Result<()> {
    match local_fs::write_file(path, contents) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|source| {
                    failed("Failed to create parent directories for", path, source)
                })?;
            }
            local_fs::write_file(path, contents)
                .map_err(|source| failed("Failed to write file", path, source))
        }
        Err(err) => Err(failed("Failed to write file", path, err)),
    }
}

/// Removes a file that must not be a directory; `what` names the step in the
/// error.
fn remove(path: &Path, what: &str) -> io::Result<()> {
    local_fs::ensure_not_directory(path)
        .and_then(|()| local_fs::remove(path))
        .map_err(|source| failed(what, path, source))
}

/// A step of a commit that failed, as Codex reports it: what was being done
/// and to which file. The I/O error is its source.
#[derive(Debug)]
struct Failed {
    what: String,
    source: io::Error,
}

impl fmt::Display for Failed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.what)
    }
}

impl Error for Failed {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.source)
    }
}

fn failed(what: &str, path: &Path, source: io::Error) -> io::Error {
    io::Error::new(
        source.kind(),
        Failed {
            what: format!("{what} {}", display_path(path)),
            source,
        },
    )
}
