//! Files kept open between uses.
//!
//! On Windows a virus scanner reads a changed file whenever it is opened,
//! which takes longer than syncing an append. Another program may replace or
//! delete a file meanwhile, so each use first checks that the path still
//! names the open file. That check does not open the file's data.

use std::{
    fs::{File, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use same_file::Handle;

/// How many files stay open.
const KEPT: usize = 32;

/// Open files, the most recently used last.
#[derive(Default)]
pub(crate) struct OpenFiles(Mutex<Vec<(PathBuf, Arc<Handle>)>>);

pub(crate) fn options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    options
}

impl OpenFiles {
    /// The file at `path`, which must exist.
    pub fn existing(&self, path: &Path) -> io::Result<Arc<Handle>> {
        let now = identity(path)?;
        if let Some(file) = self.take(path).filter(|file| **file == now) {
            self.keep(path, &file);
            return Ok(file);
        }
        let file = Arc::new(Handle::from_file(options().open(path)?)?);
        self.keep(path, &file);
        Ok(file)
    }

    /// The file at `path`, created if needed.
    pub fn created(&self, path: &Path) -> io::Result<Arc<Handle>> {
        match self.existing(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let file = options().create(true).truncate(false).open(path)?;
                let file = Arc::new(Handle::from_file(file)?);
                self.keep(path, &file);
                Ok(file)
            }
            found => found,
        }
    }

    /// Close the file at `path` once its last use ends.
    pub fn forget(&self, path: &Path) {
        self.take(path);
    }

    fn take(&self, path: &Path) -> Option<Arc<Handle>> {
        let mut open = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let index = open.iter().rposition(|(name, _)| name == path)?;
        Some(open.remove(index).1)
    }

    fn keep(&self, path: &Path, file: &Arc<Handle>) {
        let mut open = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // Another thread may have opened it too.
        open.retain(|(name, _)| name != path);
        if open.len() == KEPT {
            open.remove(0);
        }
        open.push((path.to_owned(), Arc::clone(file)));
    }
}

#[cfg(windows)]
fn identity(path: &Path) -> io::Result<Handle> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    Handle::from_file(
        OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .open(path)?,
    )
}

#[cfg(not(windows))]
fn identity(path: &Path) -> io::Result<Handle> {
    Handle::from_path(path)
}

/// Read at a position without moving a cursor other threads share.
pub(crate) fn read_at(file: &File, bytes: &mut [u8], at: u64) -> io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::read_exact_at(file, bytes, at);
    #[cfg(windows)]
    {
        let mut done = 0;
        while done < bytes.len() {
            match std::os::windows::fs::FileExt::seek_read(
                file,
                &mut bytes[done..],
                at + done as u64,
            ) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(read) => done += read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

pub(crate) fn write_at(file: &File, bytes: &[u8], at: u64) -> io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::write_all_at(file, bytes, at);
    #[cfg(windows)]
    {
        let mut done = 0;
        while done < bytes.len() {
            match std::os::windows::fs::FileExt::seek_write(file, &bytes[done..], at + done as u64)
            {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => done += written,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}
