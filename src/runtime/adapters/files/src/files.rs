//! The files beside the log, each under its SHA-256, exactly as given.

use std::{collections::BTreeMap, fs, path::Path};

use serde::{Deserialize, Serialize};
use syzygy_runtime_storage::{
    FileStore, LogError, Upload, file_hash, read_projection, replace_projection,
};

use crate::{existing, failed, gate::Gate, paths::Paths};

pub struct LocalFiles {
    paths: Paths,
    /// Uploads are rewritten whole, so one writer at a time.
    gate: Gate,
}

/// An upload as it is stored.
#[derive(Serialize, Deserialize)]
struct Kept {
    id: String,
    expires: Option<u64>,
}

impl LocalFiles {
    /// Open the store in `root`, creating it if needed. Files of the
    /// workspace `home` sit directly in `root`, and every other workspace has
    /// a folder.
    pub fn open(root: impl AsRef<Path>, home: &str) -> Result<Self, LogError> {
        let paths = Paths::new(root.as_ref(), home);
        syzygy_local_home::ensure_private(paths.root())
            .and_then(|()| fs::create_dir_all(paths.private("")))
            .map_err(|error| failed(paths.root(), &error))?;
        let gate = Gate::open(paths.private("write.lock"))?;
        Ok(Self { paths, gate })
    }

    /// The upload records of a stored file, one per account.
    fn uploads(&self, workspace: &str, sha256: &str) -> Result<BTreeMap<String, Kept>, LogError> {
        let path = self.record(workspace, sha256);
        let text = read_projection(&path)
            .map_err(|error| LogError::Store(format!("{}: {error:?}", path.display()).into()))?;
        // Losing a damaged record only repeats an upload.
        Ok(text
            .and_then(|text| serde_json::from_slice(&text).ok())
            .unwrap_or_default())
    }

    fn record(&self, workspace: &str, sha256: &str) -> std::path::PathBuf {
        let folder = self.paths.workspace(workspace);
        let inside = folder.strip_prefix(self.paths.root()).unwrap_or(&folder);
        self.paths
            .private("uploads")
            .join(inside)
            .join(format!("{sha256}.json"))
    }
}

/// Whether this names a file. Nothing else is ever used as a path.
fn hash(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn delete(path: &Path) -> Result<(), LogError> {
    existing(path, fs::remove_file(path)).map(|_| ())
}

impl FileStore for LocalFiles {
    fn put(&self, workspace: &str, sha256: &str, bytes: &[u8]) -> Result<(), LogError> {
        if file_hash(bytes) != sha256 {
            return Err(LogError::Invalid(format!(
                "the bytes of file {sha256} have another SHA-256"
            )));
        }
        let folder = self.paths.workspace(workspace);
        let path = folder.join(sha256);
        // A file appears whole, so one that is here is complete.
        if existing(&path, fs::metadata(&path))?.is_some() {
            return Ok(());
        }
        fs::create_dir_all(&folder)
            .and_then(|()| replace_projection(&path, bytes))
            .map_err(|error| failed(&path, &error))
    }

    fn get(&self, workspace: &str, sha256: &str) -> Result<Option<Vec<u8>>, LogError> {
        if !hash(sha256) {
            return Ok(None);
        }
        let path = self.paths.workspace(workspace).join(sha256);
        existing(&path, fs::read(&path))
    }

    fn record_upload(
        &self,
        workspace: &str,
        sha256: &str,
        account: &str,
        upload: &Upload,
    ) -> Result<(), LogError> {
        let _gate = self.gate.enter()?;
        let file = self.paths.workspace(workspace).join(sha256);
        if !hash(sha256) || existing(&file, fs::metadata(&file))?.is_none() {
            return Err(LogError::Invalid(format!("no stored file {sha256}")));
        }
        let mut uploads = self.uploads(workspace, sha256)?;
        uploads.insert(
            account.to_owned(),
            Kept {
                id: upload.id.clone(),
                expires: upload.expires,
            },
        );
        let path = self.record(workspace, sha256);
        let text = serde_json::to_vec(&uploads).map_err(|error| LogError::Store(error.into()))?;
        path.parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| replace_projection(&path, &text))
            .map_err(|error| failed(&path, &error))
    }

    fn upload(
        &self,
        workspace: &str,
        sha256: &str,
        account: &str,
    ) -> Result<Option<Upload>, LogError> {
        if !hash(sha256) {
            return Ok(None);
        }
        let mut uploads = self.uploads(workspace, sha256)?;
        Ok(uploads.remove(account).map(|kept| Upload {
            id: kept.id,
            expires: kept.expires,
        }))
    }

    fn remove(&self, workspace: &str, files: &[&str]) -> Result<(), LogError> {
        let _gate = self.gate.enter()?;
        for sha256 in files.iter().filter(|name| hash(name)) {
            // Uploads go first, so a file put again never finds old ones.
            delete(&self.record(workspace, sha256))?;
            delete(&self.paths.workspace(workspace).join(sha256))?;
        }
        Ok(())
    }
}
