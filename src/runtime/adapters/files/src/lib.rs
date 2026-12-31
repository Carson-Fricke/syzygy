//! Storage in plain files: a log with one JSON Lines file per conversation,
//! and the files beside it under their SHA-256. The README describes the
//! layout.

mod files;
mod gate;
mod holds;
mod log;
mod open;
mod paths;

pub use files::LocalFiles;
pub use log::FileLog;

use std::{io, path::Path};
use syzygy_runtime_storage::LogError;

/// A failure at `path`.
fn failed(path: &Path, error: &io::Error) -> LogError {
    LogError::Store(io::Error::new(error.kind(), format!("{}: {error}", path.display())).into())
}

/// `None` where the path does not exist.
fn existing<T>(path: &Path, result: io::Result<T>) -> Result<Option<T>, LogError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(failed(path, &error)),
    }
}

/// Make a created or removed name in `directory` durable. Windows does this
/// with the file.
fn sync_directory(directory: &Path) -> io::Result<()> {
    if cfg!(unix) {
        std::fs::File::open(directory)?.sync_all()?;
    }
    Ok(())
}
