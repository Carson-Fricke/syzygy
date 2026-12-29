// Ported from openai/codex at `rust-v0.179.0` (def35dc), Apache License 2.0;
// see `../third_party/codex/LICENSE` and `NOTICE`. The tool's name, description
// and grammar are from `codex-rs/core/src/tools/handlers/apply_patch_spec.rs`
// and `codex-rs/core/assets/tools/apply_patch.lark` (copied unchanged to
// `apply_patch.lark`); the error texts are from `codex-rs/apply-patch/src/`.

//! Codex's `apply_patch`: its patch format, parser, matcher and applier,
//! vendored from Codex so a patch does here exactly what it does there.
//!
//! A patch is applied in two steps. [`plan`] parses it, resolves its paths
//! in the workspace, reads the files and works out each file's text before
//! and after, writing nothing; [`commit`] then writes those changes. Between
//! them a host can show and approve each [`Change`]. The texts Codex returns
//! to the model for each outcome come from [`applied`], [`not_applied`],
//! [`refused`] and [`DECLINED`].
//!
//! Where this differs from Codex:
//! - Paths resolve through [`crate::Workspace`], which refuses any outside
//!   it; Codex leaves those to its sandbox and approvals.
//! - Codex checks each hunk against the files on disk, then applies the
//!   hunks one by one. Here each hunk is planned against the files as the
//!   hunks before it leave them, and nothing is written until all are
//!   planned. The two differ only when a hunk names a file an earlier move
//!   wrote, and then a failing patch fails here before writing anything.
//! - Output is not truncated to the model's budget, and a patch's
//!   `*** Environment ID: ` is parsed but not used.

mod apply;
mod execute;
mod file_update;
mod local_fs;
mod output;
mod parser;
mod seek;
mod streaming;
mod text_file;

use std::{
    fmt, io,
    path::{Path, PathBuf},
};

pub use apply::{commit, plan};
pub use execute::{ApplyError, effects, execute};
pub use output::{DECLINED, applied, exec_output, not_applied, refused, summary, summary_with};
pub use parser::{Hunk, ParseError, Patch, UpdateFileChunk, parse};
pub use streaming::StreamingParser;

/// The tool's name.
pub const NAME: &str = "apply_patch";

/// The freeform tool's description, as Codex offers it.
pub const FREEFORM_DESCRIPTION: &str = "The `apply_patch` tool can be used to edit files. This is a FREEFORM tool, so do not wrap the patch in JSON.";

/// The Lark grammar of the freeform tool's input, as Codex offers it with a
/// single environment. The tool's format is
/// `{"type": "grammar", "syntax": "lark", "definition": GRAMMAR}`.
pub const GRAMMAR: &str = include_str!("apply_patch.lark");

/// One file a patch changes, planned but not yet written.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Change {
    /// The file the hunk names, inside the workspace.
    pub path: PathBuf,
    /// The path as the patch writes it.
    pub written: String,
    pub kind: Kind,
    /// The file's text before the change; `None` for a file that does not
    /// exist yet. An added file that replaces another has the old text when
    /// it was text.
    pub before: Option<String>,
    /// The file's text after the change: at `path`, or for a move at its
    /// destination. `None` for a deleted file.
    pub after: Option<String>,
}

/// What a change does to its file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Kind {
    /// Creates the file, or replaces one already there.
    Add,
    /// Deletes the file.
    Delete,
    /// Changes the file in place, or moves it with its changes.
    Update { move_to: Option<Destination> },
}

/// Where an update moves its file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Destination {
    /// Contents the move would replace.
    pub before: Option<String>,
    /// The destination, inside the workspace.
    pub path: PathBuf,
    /// The destination as the patch writes it.
    pub written: String,
}

/// Why a patch was not planned. Its text is what Codex reports after
/// `apply_patch verification failed: `; see [`refused`].
#[derive(Debug)]
pub enum PatchError {
    /// The patch does not parse, or names one file twice.
    Parse(ParseError),
    /// The patch changes no file.
    Empty,
    /// A path the patch names is outside the workspace.
    Outside { path: String, workspace: String },
    /// A file could not be read or its path resolved; `context` says which.
    Io { context: String, source: io::Error },
    /// An update's lines, or the context line before them, are not in its
    /// file.
    ComputeReplacements(String),
}

impl fmt::Display for PatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(error) => error.fmt(f),
            Self::Empty => f.write_str("empty patch"),
            Self::Outside { path, workspace } => {
                write!(f, "{path} is outside the workspace {workspace}")
            }
            Self::Io { context, source } => write!(f, "{context}: {source}"),
            Self::ComputeReplacements(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for PatchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Parse(error) => Some(error),
            Self::Io { source, .. } => Some(source),
            Self::Empty | Self::Outside { .. } | Self::ComputeReplacements(_) => None,
        }
    }
}

impl From<ParseError> for PatchError {
    fn from(error: ParseError) -> Self {
        Self::Parse(error)
    }
}

/// A path as Codex names it to the model: absolute, in the platform's form,
/// without the `\\?\` prefix of a canonical Windows path.
pub fn display_path(path: &Path) -> String {
    let text = path.display().to_string();
    if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{share}")
    } else if let Some(local) = text.strip_prefix(r"\\?\") {
        local.to_owned()
    } else {
        text
    }
}
