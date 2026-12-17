//! File bytes kept beside the log. The log refers to a file by the SHA-256
//! of its bytes; the store keeps the bytes once per workspace, and the ids
//! providers gave the file when they uploaded it.

use std::{
    collections::HashMap,
    sync::{Mutex, PoisonError},
};

use sha2::{Digest, Sha256};

use crate::LogError;

/// The id a provider gave a file on upload, and when the provider forgets
/// it, in milliseconds since the Unix epoch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Upload {
    pub id: String,
    pub expires: Option<u64>,
}

/// Files by workspace and SHA-256 (lowercase hex).
pub trait FileStore: Send + Sync {
    /// Keep `bytes`, whose SHA-256 is `sha256`. The same bytes again change
    /// nothing.
    fn put(&self, workspace: &str, sha256: &str, bytes: &[u8]) -> Result<(), LogError>;

    fn get(&self, workspace: &str, sha256: &str) -> Result<Option<Vec<u8>>, LogError>;

    /// Remember the upload `account`, a provider connection, made of a
    /// stored file, in place of any earlier one.
    fn record_upload(
        &self,
        workspace: &str,
        sha256: &str,
        account: &str,
        upload: &Upload,
    ) -> Result<(), LogError>;

    fn upload(
        &self,
        workspace: &str,
        sha256: &str,
        account: &str,
    ) -> Result<Option<Upload>, LogError>;

    /// Forget these files and their uploads.
    fn remove(&self, workspace: &str, files: &[&str]) -> Result<(), LogError>;
}

/// The SHA-256 of `bytes` in lowercase hex, as a file store names them.
pub fn file_hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Files in memory, for tests and hosts whose log is in memory.
#[derive(Default)]
pub struct MemoryFiles {
    files: Mutex<HashMap<(String, String), Stored>>,
}

#[derive(Default)]
struct Stored {
    bytes: Vec<u8>,
    uploads: HashMap<String, Upload>,
}

impl MemoryFiles {
    fn with<T>(&self, run: impl FnOnce(&mut HashMap<(String, String), Stored>) -> T) -> T {
        run(&mut self.files.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

fn key(workspace: &str, sha256: &str) -> (String, String) {
    (workspace.to_owned(), sha256.to_owned())
}

impl FileStore for MemoryFiles {
    fn put(&self, workspace: &str, sha256: &str, bytes: &[u8]) -> Result<(), LogError> {
        if file_hash(bytes) != sha256 {
            return Err(LogError::Invalid(format!(
                "the bytes of file {sha256} have another SHA-256"
            )));
        }
        self.with(|files| {
            files
                .entry(key(workspace, sha256))
                .or_insert_with(|| Stored {
                    bytes: bytes.to_vec(),
                    uploads: HashMap::new(),
                });
        });
        Ok(())
    }

    fn get(&self, workspace: &str, sha256: &str) -> Result<Option<Vec<u8>>, LogError> {
        Ok(self.with(|files| {
            files
                .get(&key(workspace, sha256))
                .map(|stored| stored.bytes.clone())
        }))
    }

    fn record_upload(
        &self,
        workspace: &str,
        sha256: &str,
        account: &str,
        upload: &Upload,
    ) -> Result<(), LogError> {
        self.with(|files| match files.get_mut(&key(workspace, sha256)) {
            Some(stored) => {
                stored.uploads.insert(account.to_owned(), upload.clone());
                Ok(())
            }
            None => Err(LogError::Invalid(format!("no stored file {sha256}"))),
        })
    }

    fn upload(
        &self,
        workspace: &str,
        sha256: &str,
        account: &str,
    ) -> Result<Option<Upload>, LogError> {
        Ok(self.with(|files| {
            files
                .get(&key(workspace, sha256))
                .and_then(|stored| stored.uploads.get(account).cloned())
        }))
    }

    fn remove(&self, workspace: &str, removed: &[&str]) -> Result<(), LogError> {
        self.with(|files| {
            for sha256 in removed {
                files.remove(&key(workspace, sha256));
            }
        });
        Ok(())
    }
}
