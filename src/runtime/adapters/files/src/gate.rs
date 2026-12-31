//! A lock file that one thread of one process passes at a time. The
//! operating system releases it when its process ends.

use std::{
    fs::{File, TryLockError},
    io::{self, Read, Seek},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
    thread,
    time::{Duration, Instant},
};

use syzygy_runtime_storage::LogError;

use crate::{
    failed,
    open::{options, write_at},
};

/// A holder only syncs a few files, so a longer wait means it hangs.
const PATIENCE: Duration = Duration::from_secs(30);

pub(crate) struct Gate {
    path: PathBuf,
    file: Mutex<File>,
}

/// Inside the gate until dropped.
pub(crate) struct Entered<'a>(MutexGuard<'a, File>);

/// Open for reading and writing, creating the file if needed.
pub(crate) fn open(path: &Path) -> io::Result<File> {
    options().create(true).truncate(false).open(path)
}

impl Gate {
    pub fn open(path: PathBuf) -> Result<Self, LogError> {
        let file = open(&path).map_err(|error| failed(&path, &error))?;
        Ok(Self {
            path,
            file: Mutex::new(file),
        })
    }

    pub fn enter(&self) -> Result<Entered<'_>, LogError> {
        let file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        let started = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Entered(file)),
                Err(TryLockError::WouldBlock) if started.elapsed() < PATIENCE => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(TryLockError::WouldBlock) => {
                    let busy = io::Error::new(
                        io::ErrorKind::TimedOut,
                        "another process has kept the store locked for 30 seconds",
                    );
                    return Err(failed(&self.path, &busy));
                }
                Err(TryLockError::Error(error)) => return Err(failed(&self.path, &error)),
            }
        }
    }
}

impl Entered<'_> {
    /// Leave a one-line note that a holder who dies leaves behind.
    pub fn note(&mut self, text: &[u8]) -> io::Result<()> {
        write_at(&self.0, &[text, b"\n"].concat(), 0)
    }

    /// Changing one byte is much cheaper than shortening the file.
    pub fn clear(&mut self) -> io::Result<()> {
        write_at(&self.0, &[0], 0)
    }

    /// The note of a holder that died, if one did.
    pub fn left(&mut self) -> io::Result<Option<Vec<u8>>> {
        let mut text = Vec::new();
        self.0.rewind()?;
        self.0.read_to_end(&mut text)?;
        Ok(text
            .split(|byte| *byte == b'\n')
            .next()
            .filter(|note| note.first().is_some_and(|byte| *byte != 0))
            .map(<[u8]>::to_vec))
    }
}

impl Drop for Entered<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
