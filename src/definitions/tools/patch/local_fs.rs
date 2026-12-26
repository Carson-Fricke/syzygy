// Ported from openai/codex at `rust-v0.179.0` (def35dc), Apache License 2.0;
// see `../third_party/codex/LICENSE`. From `codex-rs/file-system/src/lib.rs`
// (`read_file_text`), `codex-rs/exec-server/src/local_file_system.rs` and
// `local_file_system_read.rs` (`read_file`, `write_file`, `remove`),
// `codex-rs/utils/path-utils/src/regular_file.rs` (`open_regular_file`) and
// `codex-rs/apply-patch/src/lib.rs` (`ensure_not_directory`). Changed:
// synchronous, always following links, and without the Windows pipe and
// Unix FIFO guards.

//! The file reads and writes Codex's `apply_patch` makes on the local file
//! system, so they fail as Codex's do and with the same messages.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::Path,
};

use super::display_path;

/// The largest file Codex reads.
const MAX_READ_FILE_BYTES: u64 = 512 * 1024 * 1024;

/// How a file is opened.
#[derive(Clone, Copy)]
enum RegularFileMode {
    Read,
    /// Create or empty the file.
    Replace,
}

/// The text of the file at `path`, which must be a regular file of UTF-8.
pub(super) fn read_file_text(path: &Path) -> io::Result<String> {
    let bytes = read_file(path)?;
    String::from_utf8(bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn read_file(path: &Path) -> io::Result<Vec<u8>> {
    let file = open_regular_file(path, RegularFileMode::Read)?;
    let metadata = file.metadata()?;
    if metadata.len() > MAX_READ_FILE_BYTES {
        return Err(file_too_large_error());
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_READ_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_READ_FILE_BYTES {
        return Err(file_too_large_error());
    }
    Ok(bytes)
}

fn file_too_large_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("file is too large to read: limit is {MAX_READ_FILE_BYTES} bytes"),
    )
}

/// Replaces the contents of the file at `path`, creating it if need be but
/// not its directory.
pub(super) fn write_file(path: &Path, contents: &[u8]) -> io::Result<()> {
    open_regular_file(path, RegularFileMode::Replace)?.write_all(contents)
}

/// Opens a file, and fails unless it is a regular file. A file opened to
/// replace is emptied only once that is known.
fn open_regular_file(path: &Path, mode: RegularFileMode) -> io::Result<File> {
    let mut options = OpenOptions::new();
    match mode {
        RegularFileMode::Read => {
            options.read(true);
        }
        RegularFileMode::Replace => {
            options.write(true).create(true).truncate(false);
        }
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path `{}` is not a file", display_path(path)),
        ));
    }
    if matches!(mode, RegularFileMode::Replace) {
        file.set_len(0)?;
    }
    Ok(file)
}

/// Fails if `path`, with links followed, is a directory or does not exist.
pub(super) fn ensure_not_directory(path: &Path) -> io::Result<()> {
    if fs::metadata(path)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is a directory",
        ));
    }
    Ok(())
}

/// Removes the file, link or empty directory at `path`.
pub(super) fn remove(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.file_type().is_dir() {
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    }
}
