//! Files beside the PostgreSQL log: bytes by workspace and SHA-256 in the
//! log table's `_files` table, and providers' uploads of them in its
//! `_uploads` table, which forgets a file's uploads with the file.

use std::sync::Arc;

use syzygy_runtime_storage::{FileStore, LogError, Upload, file_hash};

use crate::pool::Pool;

#[derive(Clone)]
pub struct PostgresFiles {
    pool: Arc<Pool>,
    files: Arc<str>,
    uploads: Arc<str>,
}

impl PostgresFiles {
    pub(crate) fn new(pool: Arc<Pool>, table: &str) -> Self {
        Self {
            pool,
            files: format!("{table}_files").into(),
            uploads: format!("{table}_uploads").into(),
        }
    }
}

fn store(error: postgres::Error) -> LogError {
    LogError::Store(Box::new(error))
}

fn expiry(expires: Option<u64>) -> Result<Option<i64>, LogError> {
    expires
        .map(|expires| {
            i64::try_from(expires)
                .map_err(|_| LogError::Invalid("an upload's expiry is out of range".into()))
        })
        .transpose()
}

impl FileStore for PostgresFiles {
    fn put(&self, workspace: &str, sha256: &str, bytes: &[u8]) -> Result<(), LogError> {
        if file_hash(bytes) != sha256 {
            return Err(LogError::Invalid(format!(
                "the bytes of file {sha256} have another SHA-256"
            )));
        }
        self.pool
            .get()?
            .execute(
                &format!(
                    "INSERT INTO {} (workspace, sha256, bytes) VALUES ($1, $2, $3)
                     ON CONFLICT DO NOTHING",
                    self.files
                ),
                &[&workspace, &sha256, &bytes],
            )
            .map_err(store)?;
        Ok(())
    }

    fn get(&self, workspace: &str, sha256: &str) -> Result<Option<Vec<u8>>, LogError> {
        let row = self
            .pool
            .get()?
            .query_opt(
                &format!(
                    "SELECT bytes FROM {} WHERE workspace = $1 AND sha256 = $2",
                    self.files
                ),
                &[&workspace, &sha256],
            )
            .map_err(store)?;
        Ok(row.map(|row| row.get(0)))
    }

    fn record_upload(
        &self,
        workspace: &str,
        sha256: &str,
        account: &str,
        upload: &Upload,
    ) -> Result<(), LogError> {
        let expires = expiry(upload.expires)?;
        let recorded = self
            .pool
            .get()?
            .execute(
                &format!(
                    "INSERT INTO {uploads} (workspace, sha256, account, id, expires)
                     SELECT $1, $2, $3, $4, $5
                     WHERE EXISTS (SELECT 1 FROM {files} WHERE workspace = $1 AND sha256 = $2)
                     ON CONFLICT (workspace, sha256, account)
                     DO UPDATE SET id = excluded.id, expires = excluded.expires",
                    uploads = self.uploads,
                    files = self.files,
                ),
                &[&workspace, &sha256, &account, &upload.id, &expires],
            )
            .map_err(store)?;
        if recorded == 0 {
            return Err(LogError::Invalid(format!("no stored file {sha256}")));
        }
        Ok(())
    }

    fn upload(
        &self,
        workspace: &str,
        sha256: &str,
        account: &str,
    ) -> Result<Option<Upload>, LogError> {
        let row = self
            .pool
            .get()?
            .query_opt(
                &format!(
                    "SELECT id, expires FROM {}
                     WHERE workspace = $1 AND sha256 = $2 AND account = $3",
                    self.uploads
                ),
                &[&workspace, &sha256, &account],
            )
            .map_err(store)?;
        Ok(row.map(|row| Upload {
            id: row.get(0),
            expires: row
                .get::<_, Option<i64>>(1)
                .and_then(|expires| u64::try_from(expires).ok()),
        }))
    }

    fn remove(&self, workspace: &str, files: &[&str]) -> Result<(), LogError> {
        if files.is_empty() {
            return Ok(());
        }
        self.pool
            .get()?
            .execute(
                &format!(
                    "DELETE FROM {} WHERE workspace = $1 AND sha256 = ANY($2)",
                    self.files
                ),
                &[&workspace, &files],
            )
            .map_err(store)?;
        Ok(())
    }
}
