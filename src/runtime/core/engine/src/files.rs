//! Files beside the log. A host stores a file's bytes and sends a message
//! with a file part; the log keeps the part, a reference by the file's
//! SHA-256, and the store keeps the bytes. Images and documents a tool
//! returns are stored the same way. A model request reads the files its
//! parts refer to through the engine's store, and remembers the ids a
//! provider gave the files it uploaded.

use std::sync::Arc;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use syzygy_runtime_contracts::model::{FileReader, FileRef, Files, Part, ProviderError, Uploaded};
use syzygy_runtime_storage::{FileStore, Query, Upload, file_hash};

use crate::{Engine, Error};

/// The metadata key prefix that marks an entry referring to a file: one key
/// per file, `file:<sha256>`, valued `1`. A file is kept while any entry in
/// its workspace carries its key: messages and results that carry the file,
/// and a host's own entries that hold it, such as an upload's record.
pub const FILE_KEY: &str = "file:";
pub(crate) const REQUEST_HASH: &str = "request_sha256";
pub(crate) const ARTIFACTS: &str = "artifacts";

impl Engine {
    /// The same engine with a file store, which file parts refer to.
    /// Without one, the engine refuses to store files and tool results keep
    /// their images and documents inline in the log.
    pub fn with_files(self, files: Arc<dyn FileStore>) -> Self {
        let mut inner = Arc::unwrap_or_clone(self.0);
        inner.files = Some(files);
        Self(Arc::new(inner))
    }

    pub(crate) fn file_store(&self) -> Result<&Arc<dyn FileStore>, Error> {
        self.0
            .files
            .as_ref()
            .ok_or_else(|| Error::Invalid("this engine has no file store".into()))
    }

    /// Keep a file's bytes and return the reference a file part carries.
    /// Storing the same bytes again returns the same reference.
    pub fn store_file(
        &self,
        bytes: &[u8],
        media_type: &str,
        name: Option<&str>,
    ) -> Result<FileRef, Error> {
        if media_type.trim().is_empty() || !media_type.contains('/') {
            return Err(Error::Invalid(format!(
                "{media_type:?} is not a media type"
            )));
        }
        let sha256 = file_hash(bytes);
        self.file_store()?.put(self.workspace(), &sha256, bytes)?;
        Ok(FileRef {
            sha256,
            media_type: media_type.to_owned(),
            size: bytes.len() as u64,
            name: name.map(str::to_owned),
        })
    }

    /// Put large audits in the workspace file store. Its reference tracking
    /// already follows deletion and forks. Keep tiny audits inline.
    pub(crate) fn model_entry(
        &self,
        start: &mut crate::read::RequestStart,
    ) -> Result<syzygy_runtime_storage::NewEntry, Error> {
        if self.0.files.is_none() || start.audit.is_none() {
            return Ok(crate::entries::model_start(start));
        }
        let bytes = serde_json::to_vec(&start.audit).map_err(|e| Error::Invalid(e.to_string()))?;
        if bytes.len() < 4096 {
            return Ok(crate::entries::model_start(start));
        }
        let file = self.store_file(&bytes, "application/json", Some("request.json"))?;
        start.audit = None;
        Ok(crate::entries::model_start(start)
            .with(format!("{FILE_KEY}{}", file.sha256), "1")
            .with(REQUEST_HASH, file.sha256))
    }

    /// Fetch the original request on demand, including older inline audits.
    pub fn request_audit(
        &self,
        conversation: &str,
        invocation: &str,
    ) -> Result<Option<serde_json::Value>, Error> {
        let Some(mut entry) = self
            .log()
            .read(
                &Query::conversation(self.workspace(), conversation)
                    .kinds(&[crate::kinds::MODEL])
                    .ids(&[&crate::ids::model(invocation)]),
            )?
            .pop()
        else {
            return Ok(None);
        };
        let Some(hash) = entry.metadata.get(REQUEST_HASH) else {
            return Ok(entry
                .body
                .as_object_mut()
                .and_then(|body| body.remove("request")));
        };
        let bytes = self
            .file(hash)?
            .ok_or_else(|| Error::NotFound(format!("request audit {hash}")))?;
        if &file_hash(&bytes) != hash {
            return Err(Error::Invalid("request audit hash mismatch".into()));
        }
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| Error::Invalid(e.to_string()))
    }

    /// A stored file's bytes.
    pub fn file(&self, sha256: &str) -> Result<Option<Vec<u8>>, Error> {
        Ok(self.file_store()?.get(self.workspace(), sha256)?)
    }

    /// The parts a tool returned, with each image and document stored and
    /// replaced by its file part. Without a file store they stay inline.
    pub(crate) fn store_parts(&self, parts: Vec<Part>) -> Result<Vec<Part>, Error> {
        if self.0.files.is_none() {
            return Ok(parts);
        }
        parts
            .into_iter()
            .map(|part| {
                let (media_type, data, name) = match &part {
                    Part::Image { media_type, data } => (media_type, data, None),
                    Part::Document {
                        media_type,
                        data,
                        name,
                    } => (media_type, data, name.as_deref()),
                    _ => return Ok(part),
                };
                let bytes = STANDARD
                    .decode(data)
                    .map_err(|_| Error::Invalid(format!("a {media_type} part is not base64")))?;
                self.store_file(&bytes, media_type, name).map(Part::File)
            })
            .collect()
    }

    /// The request's access to this workspace's files.
    pub(crate) fn request_files(&self) -> Option<Files> {
        let store = self.0.files.clone()?;
        Some(Files::new(Arc::new(Reader {
            store,
            workspace: self.workspace().to_owned(),
        })))
    }

    /// Forget each of these stored files that no entry in the workspace
    /// refers to, such as a file a host stored and never recorded. Files an
    /// entry still refers to stay.
    pub fn forget_files<'a>(&self, files: impl IntoIterator<Item = &'a str>) -> Result<(), Error> {
        let Some(store) = &self.0.files else {
            return Ok(());
        };
        let mut unused = Vec::new();
        for sha256 in files {
            let key = format!("{FILE_KEY}{sha256}");
            let pairs = [(key.as_str(), "1")];
            let query = Query::workspace(self.workspace()).metadata(&pairs).limit(1);
            if self.log().read(&query)?.is_empty() {
                unused.push(sha256);
            }
        }
        store.remove(self.workspace(), &unused)?;
        Ok(())
    }
}

struct Reader {
    store: Arc<dyn FileStore>,
    workspace: String,
}

impl FileReader for Reader {
    fn read(&self, file: &FileRef) -> Result<Vec<u8>, ProviderError> {
        match self.store.get(&self.workspace, &file.sha256) {
            Ok(Some(bytes)) => Ok(bytes),
            Ok(None) => Err(ProviderError::invalid(format!(
                "file {} is not in the file store",
                file.sha256
            ))),
            Err(error) => Err(ProviderError::transient(format!(
                "could not read file {}: {error}",
                file.sha256
            ))),
        }
    }

    fn uploaded(&self, account: &str, file: &FileRef) -> Option<Uploaded> {
        let upload = self
            .store
            .upload(&self.workspace, &file.sha256, account)
            .ok()??;
        Some(Uploaded {
            id: upload.id,
            expires: upload.expires,
        })
    }

    fn record_upload(&self, account: &str, file: &FileRef, upload: &Uploaded) {
        let upload = Upload {
            id: upload.id.clone(),
            expires: upload.expires,
        };
        let _ = self
            .store
            .record_upload(&self.workspace, &file.sha256, account, &upload);
    }
}

// Keep exact evidence for retrieval without requiring it to fit in one model
// request. Only model-facing text is shortened. Binary parts use store_parts.
impl Engine {
    pub(crate) fn bound_tool_text(
        &self,
        execution: &mut crate::tools::Execution,
    ) -> Result<(), Error> {
        if self.0.files.is_none() {
            return Ok(());
        }
        let mut artifacts = Vec::new();
        let mut bound = |text: &mut String| -> Result<(), Error> {
            if text.len() <= 32 * 1024 {
                return Ok(());
            }
            let file = self.store_file(text.as_bytes(), "text/plain", Some("tool-result.txt"))?;
            let preview = excerpt(text, &file.sha256);
            artifacts.push(file);
            *text = preview;
            Ok(())
        };
        bound(&mut execution.text)?;
        for part in &mut execution.parts {
            if let Part::Text { text } = part {
                bound(text)?;
            }
        }
        if let Some(serde_json::Value::String(text)) = execution.result.get_mut("text") {
            bound(text)?;
        }
        if let Some(serde_json::Value::String(text)) = execution
            .failure
            .as_mut()
            .and_then(|v| v.get_mut("message"))
        {
            bound(text)?;
        }
        if !artifacts.is_empty() {
            artifacts.dedup_by(|a, b| a.sha256 == b.sha256);
            execution
                .result
                .insert(ARTIFACTS.into(), serde_json::json!(artifacts));
        }
        Ok(())
    }
}
fn excerpt(text: &str, key: &str) -> String {
    let head = &text[..text.floor_char_boundary(4096)];
    let tail = &text[text.ceil_char_boundary(text.len() - 4096)..];
    format!(
        "{head}\n[Full tool output stored as sha256:{key}, {} bytes]\n{tail}",
        text.len()
    )
}
