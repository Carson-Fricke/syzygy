//! PostgreSQL storage: conversation logs, and the document tables in
//! `documents` for hosts that keep records. Each log append locks its
//! conversation's counter row, so concurrent appends take turns and the
//! expected-position check sees the true last entry.

pub mod documents;

use std::{cell::RefCell, error::Error as StdError};

use postgres::{Client, Config, GenericClient, NoTls, error::SqlState};
use serde_json::Value;
use syzygy_runtime_storage::{
    AppendFailure, Appended, ConversationLog, Entry, LogError, NewEntry, append_transaction,
};

/// Bodies are stored as JSON text: JSONB cannot hold the `\u0000` escape
/// that tool output may contain.
const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS syzygy_conversations (
        conversation TEXT PRIMARY KEY,
        last_sequence BIGINT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS syzygy_entries (
        conversation TEXT NOT NULL REFERENCES syzygy_conversations (conversation),
        sequence BIGINT NOT NULL CHECK (sequence > 0),
        id TEXT NOT NULL,
        kind TEXT NOT NULL,
        body TEXT NOT NULL,
        committed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
        PRIMARY KEY (conversation, sequence),
        UNIQUE (conversation, id)
    );";

/// Serializes schema creation across processes opening the same database.
const SCHEMA_LOCK: i64 = 0x5359_5A59_4759;

/// Conversation logs in one PostgreSQL database. Connections use no TLS, so
/// point it at a loopback or otherwise trusted server.
pub struct PostgresLog {
    client: RefCell<Client>,
}

impl PostgresLog {
    /// Connect with a `postgresql://` URL and create the tables if missing.
    pub fn connect(url: &str) -> Result<Self, LogError> {
        Self::open(url.parse().map_err(store)?)
    }

    /// Connect with a prepared configuration, such as one that sets a schema
    /// search path, and create the tables if missing.
    pub fn open(config: Config) -> Result<Self, LogError> {
        let mut client = config.connect(NoTls).map_err(store)?;
        let mut transaction = client.transaction().map_err(store)?;
        transaction
            .execute("SELECT pg_advisory_xact_lock($1)", &[&SCHEMA_LOCK])
            .map_err(store)?;
        transaction.batch_execute(SCHEMA).map_err(store)?;
        transaction.commit().map_err(store)?;
        Ok(Self {
            client: RefCell::new(client),
        })
    }

    /// Commit the entry, or report why it did not land.
    fn commit(
        &self,
        conversation: &str,
        after: Option<u64>,
        entry: NewEntry<'_>,
    ) -> Result<Appended, AppendFailure<LogError>> {
        let body = serde_json::to_string(entry.body)
            .map_err(|error| AppendFailure::Rejected(store(error)))?;
        let mut client = self.client.borrow_mut();
        let mut transaction = client.transaction().map_err(before_commit)?;
        transaction
            .execute(
                "INSERT INTO syzygy_conversations (conversation, last_sequence) VALUES ($1, 0)
                 ON CONFLICT (conversation) DO NOTHING",
                &[&conversation],
            )
            .map_err(before_commit)?;
        let last: i64 = transaction
            .query_one(
                "SELECT last_sequence FROM syzygy_conversations
                 WHERE conversation = $1 FOR UPDATE",
                &[&conversation],
            )
            .map_err(before_commit)?
            .get(0);
        if let Some(joined) =
            matching(&mut transaction, conversation, entry).map_err(AppendFailure::Rejected)?
        {
            return Ok(joined);
        }
        if after.is_some_and(|after| i64::try_from(after) != Ok(last)) {
            return Err(AppendFailure::Rejected(LogError::Stale));
        }
        let sequence = last + 1;
        transaction
            .execute(
                "UPDATE syzygy_conversations SET last_sequence = $2 WHERE conversation = $1",
                &[&conversation, &sequence],
            )
            .map_err(before_commit)?;
        transaction
            .execute(
                "INSERT INTO syzygy_entries (conversation, sequence, id, kind, body)
                 VALUES ($1, $2, $3, $4, $5)",
                &[&conversation, &sequence, &entry.id, &entry.kind, &body],
            )
            .map_err(before_commit)?;
        transaction
            .commit()
            .map_err(|error| AppendFailure::Unknown(store(error)))?;
        Ok(Appended {
            sequence: sequence as u64,
            new: true,
        })
    }
}

impl ConversationLog for PostgresLog {
    fn append(
        &mut self,
        conversation: &str,
        after: Option<u64>,
        entry: NewEntry<'_>,
    ) -> Result<Appended, LogError> {
        append_transaction(
            || self.commit(conversation, after, entry),
            || matching(&mut *self.client.borrow_mut(), conversation, entry),
        )
    }

    fn read_after(
        &self,
        conversation: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<Entry>, LogError> {
        let Ok(after) = i64::try_from(after) else {
            return Ok(Vec::new());
        };
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = self
            .client
            .borrow_mut()
            .query(
                "SELECT sequence, id, kind, body FROM syzygy_entries
                 WHERE conversation = $1 AND sequence > $2
                 ORDER BY sequence LIMIT $3",
                &[&conversation, &after, &limit],
            )
            .map_err(store)?;
        rows.into_iter()
            .map(|row| {
                Ok(Entry {
                    sequence: row.get::<_, i64>(0) as u64,
                    id: row.get(1),
                    kind: row.get(2),
                    body: serde_json::from_str(row.get(3)).map_err(store)?,
                })
            })
            .collect()
    }

    fn conversations(&self) -> Result<Vec<String>, LogError> {
        let rows = self
            .client
            .borrow_mut()
            .query(
                "SELECT conversation FROM syzygy_conversations
                 WHERE last_sequence > 0 ORDER BY conversation",
                &[],
            )
            .map_err(store)?;
        Ok(rows.into_iter().map(|row| row.get(0)).collect())
    }
}

/// The committed entry with this id, when it matches the proposal.
fn matching(
    client: &mut impl GenericClient,
    conversation: &str,
    entry: NewEntry<'_>,
) -> Result<Option<Appended>, LogError> {
    let row = client
        .query_opt(
            "SELECT sequence, kind, body FROM syzygy_entries
             WHERE conversation = $1 AND id = $2",
            &[&conversation, &entry.id],
        )
        .map_err(store)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let body: Value = serde_json::from_str(row.get(2)).map_err(store)?;
    if row.get::<_, &str>(1) != entry.kind || body != *entry.body {
        return Err(LogError::Reused);
    }
    Ok(Some(Appended {
        sequence: row.get::<_, i64>(0) as u64,
        new: false,
    }))
}

fn store(error: impl StdError + Send + Sync + 'static) -> LogError {
    LogError::Store(Box::new(error))
}

/// Before COMMIT is sent nothing can have committed. A reused id or a write
/// conflict is reconciled and retried; anything else is final.
fn before_commit(error: postgres::Error) -> AppendFailure<LogError> {
    let retryable = matches!(
        error.code(),
        Some(code) if *code == SqlState::UNIQUE_VIOLATION
            || *code == SqlState::T_R_SERIALIZATION_FAILURE
            || *code == SqlState::T_R_DEADLOCK_DETECTED
    );
    if retryable {
        AppendFailure::Conflict(store(error))
    } else {
        AppendFailure::Rejected(store(error))
    }
}
