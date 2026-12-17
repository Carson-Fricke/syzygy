// Ported from openai/codex `codex-rs/apply-patch/src/parser.rs` at `rust-v0.179.0`
// (def35dc), Apache License 2.0; see `third_party/codex/LICENSE`. Changed: a
// hunk's paths are kept as the text the patch names, and the parse result is
// called `Patch`.

//! Parses a patch into its hunks. It does not check that the patch can be
//! applied to any file.
//!
//! The format is the one [`super::GRAMMAR`] gives the model:
//!
//! ```text
//! start: begin_patch hunk+ end_patch
//! begin_patch: "*** Begin Patch" LF
//! end_patch: "*** End Patch" LF?
//!
//! hunk: add_hunk | delete_hunk | update_hunk
//! add_hunk: "*** Add File: " filename LF add_line+
//! delete_hunk: "*** Delete File: " filename LF
//! update_hunk: "*** Update File: " filename LF change_move? change?
//! ```
//!
//! The parser is more lenient than the grammar, as Codex's is: it allows
//! whitespace around the markers, a patch wrapped in a heredoc, and an
//! `*** Environment ID: ` line after `*** Begin Patch`.

use std::fmt;

use super::streaming::StreamingParser;

pub(super) const BEGIN_PATCH_MARKER: &str = "*** Begin Patch";
pub(super) const END_PATCH_MARKER: &str = "*** End Patch";
pub(super) const ADD_FILE_MARKER: &str = "*** Add File: ";
pub(super) const DELETE_FILE_MARKER: &str = "*** Delete File: ";
pub(super) const UPDATE_FILE_MARKER: &str = "*** Update File: ";
pub(super) const MOVE_TO_MARKER: &str = "*** Move to: ";
pub(super) const EOF_MARKER: &str = "*** End of File";
pub(super) const CHANGE_CONTEXT_MARKER: &str = "@@ ";
pub(super) const EMPTY_CHANGE_CONTEXT_MARKER: &str = "@@";

/// Whether patches are parsed exactly as written. Codex parses every patch
/// leniently, since some models wrap the patch in a heredoc; see
/// [`ParseMode::Lenient`].
const PARSE_IN_STRICT_MODE: bool = false;

/// Why a patch does not parse. The names are Codex's, so its tests and
/// messages carry over.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ParseError {
    /// The patch as a whole is malformed, such as a missing end marker.
    InvalidPatchError(String),
    /// A line inside the patch is malformed; lines count from 1.
    InvalidHunkError { message: String, line_number: usize },
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPatchError(message) => write!(f, "invalid patch: {message}"),
            Self::InvalidHunkError {
                message,
                line_number,
            } => write!(f, "invalid hunk at line {line_number}, {message}"),
        }
    }
}

impl std::error::Error for ParseError {}

use ParseError::*;

/// One file operation of a patch. Paths are the text the patch names,
/// relative to the workspace or absolute.
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(clippy::enum_variant_names)]
pub enum Hunk {
    /// Create a file with `contents`, replacing any file already there.
    AddFile { path: String, contents: String },
    /// Delete a file.
    DeleteFile { path: String },
    /// Change a file in place, or move it to `move_path` with the changes.
    UpdateFile {
        path: String,
        move_path: Option<String>,
        /// In order: each chunk's lines come after the previous chunk's.
        chunks: Vec<UpdateFileChunk>,
    },
}

impl Hunk {
    /// The source path and, for a move, its destination.
    pub fn paths(&self) -> (&str, Option<&str>) {
        match self {
            Hunk::AddFile { path, .. } | Hunk::DeleteFile { path } => (path, None),
            Hunk::UpdateFile {
                path, move_path, ..
            } => (path, move_path.as_deref()),
        }
    }

    /// The path this hunk leaves a file at: the destination of a move,
    /// otherwise the source. Codex's summary names files by it.
    pub fn path(&self) -> &str {
        let (source, destination) = self.paths();
        destination.unwrap_or(source)
    }
}

/// One `@@` section of an update: lines to find and what replaces them.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UpdateFileChunk {
    /// A single line of context that narrows down where the chunk is, usually
    /// a class, method or function definition.
    pub change_context: Option<String>,

    /// A contiguous block of lines that is replaced with `new_lines`.
    /// `old_lines` must come after `change_context`.
    pub old_lines: Vec<String>,
    pub new_lines: Vec<String>,

    /// Pairs of indices into `old_lines` and `new_lines` of lines written as
    /// context, rather than removed and added again with the same text.
    pub context_line_indices: Vec<(usize, usize)>,

    /// Whether `old_lines` must be at the end of the file.
    pub is_end_of_file: bool,
}

impl UpdateFileChunk {
    /// Adds a context line to both sides and records where it is, so it stays
    /// apart from changed lines with the same text.
    pub(super) fn push_context_line(&mut self, line: String) {
        self.context_line_indices
            .push((self.old_lines.len(), self.new_lines.len()));
        self.old_lines.push(line.clone());
        self.new_lines.push(line);
    }
}

/// A parsed patch: its text without any heredoc around it, and its hunks.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Patch {
    pub patch: String,
    pub hunks: Vec<Hunk>,
    /// The `*** Environment ID: ` the patch names, if any. Codex uses it to
    /// pick one of several attached environments.
    pub environment_id: Option<String>,
}

/// Parses `patch` as Codex's `apply_patch` does, leniently.
pub fn parse(patch: &str) -> Result<Patch, ParseError> {
    let mode = if PARSE_IN_STRICT_MODE {
        ParseMode::Strict
    } else {
        ParseMode::Lenient
    };
    parse_patch_text(patch, mode)
}

enum ParseMode {
    /// Parse the patch text as it is.
    Strict,

    /// Also accept a patch wrapped in a heredoc. GPT-4.1 is known to call
    /// `apply_patch` with an argument like
    /// `"<<'EOF'\n*** Begin Patch\n...\n*** End Patch\nEOF\n"`, which a shell
    /// would have turned into the patch on stdin. If the first line is
    /// `<<EOF` (possibly quoted) and the last ends with `EOF`, those lines
    /// are dropped and the rest is parsed as the patch.
    Lenient,
}

fn parse_patch_text(patch: &str, mode: ParseMode) -> Result<Patch, ParseError> {
    let lines: Vec<&str> = patch.trim().lines().collect();
    let patch_lines = match mode {
        ParseMode::Strict => check_patch_boundaries_strict(&lines)?,
        ParseMode::Lenient => check_patch_boundaries_lenient(&lines)?,
    };

    let patch = patch_lines.join("\n");
    let mut parser = StreamingParser::default();
    parser.push_delta(&patch)?;
    let hunks = parser.finish()?;
    let environment_id = parser.environment_id().map(str::to_owned);
    Ok(Patch {
        hunks,
        patch,
        environment_id,
    })
}

/// Checks the first and last lines of the patch for its markers.
fn check_patch_boundaries_strict<'a>(lines: &'a [&'a str]) -> Result<&'a [&'a str], ParseError> {
    let (first_line, last_line) = match lines {
        [] => (None, None),
        [first] => (Some(first), Some(first)),
        [first, .., last] => (Some(first), Some(last)),
    };
    check_start_and_end_lines_strict(first_line, last_line)?;
    Ok(lines)
}

/// Accepts the patch as it is, or wrapped in a heredoc: a first line of
/// `<<EOF`, `<<'EOF'` or `<<"EOF"` and a last line ending with `EOF`, around
/// at least two lines of patch. Returns the lines of the patch itself.
fn check_patch_boundaries_lenient<'a>(
    original_lines: &'a [&'a str],
) -> Result<&'a [&'a str], ParseError> {
    let original_parse_error = match check_patch_boundaries_strict(original_lines) {
        Ok(lines) => return Ok(lines),
        Err(e) => e,
    };

    match original_lines {
        [first, .., last] => {
            if (first == &"<<EOF" || first == &"<<'EOF'" || first == &"<<\"EOF\"")
                && last.ends_with("EOF")
                && original_lines.len() >= 4
            {
                let inner_lines = &original_lines[1..original_lines.len() - 1];
                check_patch_boundaries_strict(inner_lines)
            } else {
                Err(original_parse_error)
            }
        }
        _ => Err(original_parse_error),
    }
}

fn check_start_and_end_lines_strict(
    first_line: Option<&&str>,
    last_line: Option<&&str>,
) -> Result<(), ParseError> {
    let first_line = first_line.map(|line| line.trim());
    let last_line = last_line.map(|line| line.trim());

    match (first_line, last_line) {
        (Some(first), Some(last)) if first == BEGIN_PATCH_MARKER && last == END_PATCH_MARKER => {
            Ok(())
        }
        (Some(first), _) if first != BEGIN_PATCH_MARKER => Err(InvalidPatchError(String::from(
            "The first line of the patch must be '*** Begin Patch'",
        ))),
        _ => Err(InvalidPatchError(String::from(
            "The last line of the patch must be '*** End Patch'",
        ))),
    }
}

#[cfg(test)]
#[path = "../../tests/unit/patch_parser.rs"]
mod tests;
