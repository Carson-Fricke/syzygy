//! How a provider reads the files a request refers to: their bytes, and the
//! ids a provider's own file store gave them, so a file is uploaded once
//! rather than with every request.

use std::{fmt, sync::Arc};

use super::{FileRef, ProviderError};

/// An upload a provider remembers: the id its file store gave the file, and
/// when the provider forgets it, in milliseconds since the Unix epoch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Uploaded {
    pub id: String,
    pub expires: Option<u64>,
}

/// The host's files as one request's provider reads them.
pub trait FileReader: Send + Sync {
    /// The file's bytes.
    fn read(&self, file: &FileRef) -> Result<Vec<u8>, ProviderError>;

    /// The upload `account`, a provider connection, last recorded for the
    /// file.
    fn uploaded(&self, account: &str, file: &FileRef) -> Option<Uploaded>;

    /// Remember an upload so later requests refer to it. Failing to
    /// remember costs only a later upload, so nothing is returned.
    fn record_upload(&self, account: &str, file: &FileRef, upload: &Uploaded);
}

/// A request's access to the host's files. Requests without it send only
/// the parts they carry, and a file part as a note naming the file.
#[derive(Clone)]
pub struct Files(Arc<dyn FileReader>);

impl Files {
    pub fn new(reader: Arc<dyn FileReader>) -> Self {
        Self(reader)
    }

    pub fn read(&self, file: &FileRef) -> Result<Vec<u8>, ProviderError> {
        let bytes = self.0.read(file)?;
        if u64::try_from(bytes.len()).ok() != Some(file.size) {
            return Err(ProviderError::invalid(format!(
                "stored file {} is not {} bytes",
                file.sha256, file.size
            )));
        }
        Ok(bytes)
    }

    /// The upload `account` recorded for the file while it lasts at least
    /// until `until`, in milliseconds since the Unix epoch.
    pub fn uploaded(&self, account: &str, file: &FileRef, until: u64) -> Option<String> {
        self.0
            .uploaded(account, file)
            .filter(|upload| upload.expires.is_none_or(|expires| expires > until))
            .map(|upload| upload.id)
    }

    pub fn record_upload(&self, account: &str, file: &FileRef, upload: &Uploaded) {
        self.0.record_upload(account, file, upload);
    }
}

impl fmt::Debug for Files {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Files")
    }
}

impl PartialEq for Files {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
