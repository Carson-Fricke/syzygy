//! Holds as locked files, one per key. The operating system releases them
//! when their process ends, so a hold is never lost while its holder lives.
//!
//! Lock files are created and deleted only inside a gate. Without it a
//! process could lock a file that another has just deleted.

use std::{
    collections::BTreeSet,
    fs::{self, File, TryLockError},
    path::PathBuf,
    sync::Arc,
};

use syzygy_runtime_storage::{Hold, Holding, LogError};

use crate::{
    failed,
    gate::{Gate, open},
    paths::file_name,
};

pub(crate) struct Holds {
    folder: PathBuf,
    gate: Gate,
}

impl Holds {
    /// Open the folder and delete what dead processes left in it.
    pub fn open(folder: PathBuf) -> Result<Self, LogError> {
        fs::create_dir_all(&folder).map_err(|error| failed(&folder, &error))?;
        let gate = Gate::open(folder.join("@gate"))?;
        let entered = gate.enter()?;
        let names = fs::read_dir(&folder).map_err(|error| failed(&folder, &error))?;
        for path in names.flatten().map(|name| name.path()) {
            if path.extension().is_some_and(|kind| kind == "lock")
                && let Ok(file) = open(&path)
                && file.try_lock().is_ok()
            {
                let _ = fs::remove_file(&path);
            }
        }
        drop(entered);
        Ok(Self { folder, gate })
    }

    /// One hold on every key, or `None` when someone holds any of them.
    pub fn take(self: &Arc<Self>, keys: &[String]) -> Result<Option<Hold>, LogError> {
        if keys.iter().any(|key| key.trim().is_empty()) {
            return Err(LogError::Invalid("a log hold key is nonblank".into()));
        }
        let mut locks = Locks {
            files: Vec::new(),
            holds: Arc::clone(self),
        };
        let entered = self.gate.enter()?;
        let mut busy = Ok(false);
        for key in keys.iter().collect::<BTreeSet<_>>() {
            let path = self.folder.join(format!("{}.lock", file_name(key)));
            let file = match open(&path) {
                Ok(file) => file,
                Err(error) => {
                    busy = Err(failed(&path, &error));
                    break;
                }
            };
            match file.try_lock() {
                Ok(()) => locks.files.push((path, file)),
                Err(TryLockError::WouldBlock) => {
                    busy = Ok(true);
                    break;
                }
                Err(TryLockError::Error(error)) => {
                    busy = Err(failed(&path, &error));
                    break;
                }
            }
        }
        if matches!(busy, Ok(false)) {
            drop(entered);
            return Ok(Some(Hold::new(locks)));
        }
        // Dropping the locks would enter the gate again.
        release(&mut locks.files);
        drop(entered);
        busy.map(|_| None)
    }
}

/// Locked files, deleted and released together.
struct Locks {
    files: Vec<(PathBuf, File)>,
    holds: Arc<Holds>,
}

impl Holding for Locks {}

impl Drop for Locks {
    fn drop(&mut self) {
        if self.files.is_empty() {
            return;
        }
        // Closing the files releases them even when the gate is unavailable.
        // The next process to open the store deletes them.
        if let Ok(_entered) = self.holds.gate.enter() {
            release(&mut self.files);
        }
    }
}

/// Inside the gate.
fn release(files: &mut Vec<(PathBuf, File)>) {
    for (path, file) in files.drain(..) {
        let _ = fs::remove_file(path);
        drop(file);
    }
}
