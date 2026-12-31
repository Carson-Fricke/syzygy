//! The log in one PostgreSQL table, one row per entry.
//!
//! An append takes a transaction-scoped advisory lock on each conversation it
//! writes or checks, so positions stay gapless and read-only checks remain
//! valid through commit. Bodies are stored as JSON text, since JSONB cannot
//! hold the `\u0000` escape that tool output may contain. Metadata is JSONB so
//! queries can match it. A commit notifies the log's channel once for each
//! conversation it wrote. A hold is a session advisory lock on a connection
//! of its own, so PostgreSQL releases it when the holder's connection closes.
//!
//! Connections use no TLS, so point the log at a loopback or otherwise trusted
//! server.

use std::{error::Error as StdError, sync::Arc, time::Duration};

use postgres::{Config, Row, types::ToSql};
use serde_json::json;
use syzygy_runtime_storage::{
    Appended, Entry, Hold, Log, LogError, Metadata, Query, Watch, Write, append_log_transaction,
    validate,
};

use crate::{PostgresFiles, lock_key, pool::Pool};

mod append;
mod sessions;

/// How a log reaches and uses its table.
#[derive(Clone, Debug)]
pub struct Settings {
    /// The table every statement uses: a lowercase SQL identifier. Opening
    /// the log creates it and its indexes when they are missing.
    pub table: String,
    /// The channel commit notices go to: a lowercase SQL identifier.
    pub channel: String,
    /// At most this many pooled connections are open at once. Holds and
    /// watches use connections of their own.
    pub connections: usize,
    /// How long a caller waits for a pooled connection to come free.
    pub checkout: Duration,
    /// How long one statement may run before the database cancels it.
    pub statement_timeout: Duration,
}

impl Settings {
    /// Sixteen connections, and ten seconds both to get one and to run a
    /// statement.
    pub fn new(table: impl Into<String>, channel: impl Into<String>) -> Self {
        Self {
            table: table.into(),
            channel: channel.into(),
            connections: 16,
            checkout: Duration::from_secs(10),
            statement_timeout: Duration::from_secs(10),
        }
    }
}

impl Default for Settings {
    /// The table and channel `syzygy_log`.
    fn default() -> Self {
        Self::new("syzygy_log", "syzygy_log")
    }
}

const HEADER: &str = "workspace, conversation, position, id, kind, answers, metadata::text";

#[derive(Clone)]
pub struct PostgresLog {
    pool: Arc<Pool>,
    table: Arc<str>,
    channel: Arc<str>,
    /// The schema and table, which name this log's advisory locks so logs in
    /// different schemas of one database never contend.
    scope: Arc<str>,
}

impl PostgresLog {
    /// The file store beside this log, in its `_files` and `_uploads`
    /// tables, over the same connections.
    pub fn files(&self) -> PostgresFiles {
        PostgresFiles::new(self.pool.clone(), &self.table)
    }

    /// Connect with a `postgresql://` URL and the default settings.
    pub fn connect(url: &str) -> Result<Self, LogError> {
        Self::connect_with(url, Settings::default())
    }

    /// Connect with a `postgresql://` URL and these settings.
    pub fn connect_with(url: &str, settings: Settings) -> Result<Self, LogError> {
        Self::open(url.parse().map_err(store)?, settings)
    }

    /// Connect with a prepared configuration, such as one that sets a schema
    /// search path, and create the table if it is missing.
    pub fn open(config: Config, settings: Settings) -> Result<Self, LogError> {
        for name in [&settings.table, &settings.channel] {
            let plain = name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
                && name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
            if !plain {
                return Err(LogError::Invalid(format!(
                    "{name:?} is not a plain lowercase SQL identifier"
                )));
            }
        }
        let pool = Pool::new(
            config,
            settings.connections,
            settings.checkout,
            settings.statement_timeout,
        );
        let mut client = pool.get()?;
        let schema: String = client
            .query_one("SELECT current_schema()", &[])
            .map_err(store)?
            .get(0);
        let scope = format!("{schema}.{}", settings.table);
        let created = (|| {
            client.batch_execute("BEGIN")?;
            client.execute(
                "SELECT pg_advisory_xact_lock($1)",
                &[&lock_key(&format!("schema\0{scope}"))],
            )?;
            client.batch_execute(&tables(&settings.table))?;
            client.batch_execute("COMMIT")
        })();
        if let Err(error) = created {
            if client.batch_execute("ROLLBACK").is_err() {
                client.discard();
            }
            return Err(store(error));
        }
        drop(client);
        Ok(Self {
            pool,
            table: settings.table.into(),
            channel: settings.channel.into(),
            scope: scope.into(),
        })
    }

    /// Close the idle connections and refuse new work.
    pub fn close(&self) {
        self.pool.close();
    }
}

impl Log for PostgresLog {
    fn append(&self, workspace: &str, writes: &[Write<'_>]) -> Result<Vec<Appended>, LogError> {
        validate(workspace, writes)?;
        if writes.is_empty() {
            return Ok(Vec::new());
        }
        append_log_transaction(
            writes,
            || self.commit(workspace, writes),
            || self.landed(workspace, writes),
        )
    }

    fn revision(
        &self,
        workspace: &str,
        id: &str,
    ) -> Result<Option<syzygy_runtime_storage::Revision>, LogError> {
        // The creation sequence distinguishes a replaced conversation even
        // when both end at the same deterministic position and event ID.
        let sql = format!(
            "SELECT first.seq, last.position, last.id FROM {0} first JOIN {0} last \
            USING (workspace,conversation) WHERE first.workspace=$1 AND first.conversation=$2 \
            AND first.position=1 ORDER BY last.position DESC LIMIT 1",
            self.table
        );
        Ok(self
            .pool
            .get()?
            .query_opt(&sql, &[&workspace, &id])
            .map_err(store)?
            .map(|row| syzygy_runtime_storage::Revision {
                generation: row.get::<_, i64>(0).unsigned_abs(),
                position: row.get::<_, i64>(1).unsigned_abs(),
                id: row.get(2),
            }))
    }

    fn read(&self, query: &Query<'_>) -> Result<Vec<Entry>, LogError> {
        let mut params = Params::default();
        let body = if query.omit_bodies.is_empty() {
            "body".to_owned()
        } else {
            format!(
                "CASE WHEN kind = ANY({}) THEN 'null' ELSE body END",
                params.bind(owned(query.omit_bodies))
            )
        };
        let mut sql = if query.per_conversation {
            format!(
                "SELECT {HEADER},{body} FROM (SELECT DISTINCT ON (workspace,conversation) e.* FROM {} e WHERE true",
                self.table
            )
        } else {
            format!("SELECT {HEADER},{body} FROM {} e WHERE true", self.table)
        };
        if let Some(workspace) = query.workspace {
            sql += &format!(" AND e.workspace = {}", params.bind(workspace.to_owned()));
        }
        if let Some(conversation) = query.conversation {
            sql += &format!(
                " AND e.conversation = {}",
                params.bind(conversation.to_owned())
            );
        }
        if !query.kinds.is_empty() {
            sql += &format!(" AND e.kind = ANY({})", params.bind(owned(query.kinds)));
        }
        if !query.ids.is_empty() {
            sql += &format!(" AND e.id = ANY({})", params.bind(owned(query.ids)));
        }
        if !query.metadata.is_empty() {
            let mut wanted = Metadata::new();
            for (key, value) in query.metadata {
                if let Some(other) = wanted.insert((*key).to_owned(), (*value).to_owned())
                    && other != *value
                {
                    return Ok(Vec::new());
                }
            }
            let wanted = serde_json::to_string(&wanted).map_err(store)?;
            sql += &format!(" AND e.metadata @> {}::text::jsonb", params.bind(wanted));
        }
        if let Some(parent) = query.parent {
            sql += &format!(" AND e.parent = {}", params.bind(parent.to_owned()));
        }
        if let Some(answers) = query.answers {
            sql += &format!(" AND e.answers = {}", params.bind(answers.to_owned()));
        }
        if let Some(by) = query.unanswered {
            sql += &format!(
                " AND NOT EXISTS (SELECT 1 FROM {} a WHERE a.workspace = e.workspace \
                 AND a.conversation = e.conversation AND a.answers = e.id",
                self.table
            );
            if !by.is_empty() {
                sql += &format!(" AND a.kind = ANY({})", params.bind(owned(by)));
            }
            sql.push(')');
        }
        if let Some(after) = query.after {
            let Ok(after) = i64::try_from(after) else {
                return Ok(Vec::new());
            };
            sql += &format!(" AND e.position > {}", params.bind(after));
        }
        if let Some(before) = query.before.and_then(|before| i64::try_from(before).ok()) {
            sql += &format!(" AND e.position < {}", params.bind(before));
        }
        let order = if query.newest_first { " DESC" } else { "" };
        if query.per_conversation {
            sql += &format!(" ORDER BY workspace,conversation,position{order}) e");
        }
        sql += if query.workspace.is_some() && query.conversation.is_some() {
            " ORDER BY e.position"
        } else {
            " ORDER BY e.seq"
        };
        sql += order;
        if let Some(limit) = query.limit {
            let limit = i64::try_from(limit).unwrap_or(i64::MAX);
            sql += &format!(" LIMIT {}", params.bind(limit));
        }
        let mut client = self.pool.get()?;
        client
            .query(&sql, &params.refs())
            .map_err(store)?
            .iter()
            .map(entry)
            .collect()
    }

    fn hold(&self, key: &str) -> Result<Option<Hold>, LogError> {
        Ok(self
            .hold_many_in("", &[key.to_owned()])?
            .and_then(|mut holds| holds.pop()))
    }

    fn hold_many_in(
        &self,
        _workspace: &str,
        keys: &[String],
    ) -> Result<Option<Vec<Hold>>, LogError> {
        self.acquire(keys)
    }

    fn watch(&self) -> Result<Box<dyn Watch>, LogError> {
        self.listen()
    }

    fn remove(&self, workspace: &str, conversations: &[&str]) -> Result<(), LogError> {
        if workspace.trim().is_empty()
            || conversations
                .iter()
                .any(|conversation| conversation.trim().is_empty())
        {
            return Err(LogError::Invalid(
                "a log workspace and conversation are nonblank".into(),
            ));
        }
        if conversations.is_empty() {
            return Ok(());
        }
        let mut client = self.pool.get()?;
        let removed = (|| {
            client.batch_execute("BEGIN")?;
            self.lock(&mut client, workspace, conversations.iter().copied())?;
            client.execute(
                &format!(
                    "DELETE FROM {} WHERE workspace = $1 AND conversation = ANY($2)",
                    self.table
                ),
                &[&workspace, &conversations],
            )?;
            for conversation in conversations {
                client.execute(
                    "SELECT pg_notify($1, $2)",
                    &[&&*self.channel, &notice(workspace, conversation)],
                )?;
            }
            client.batch_execute("COMMIT")
        })();
        if let Err(error) = removed {
            if client.batch_execute("ROLLBACK").is_err() {
                client.discard();
            }
            return Err(store(error));
        }
        Ok(())
    }
}

fn tables(table: &str) -> String {
    format!(
        "CREATE TABLE IF NOT EXISTS {table} (
            seq BIGSERIAL NOT NULL,
            workspace TEXT NOT NULL,
            conversation TEXT NOT NULL,
            position BIGINT NOT NULL CHECK (position > 0),
            id TEXT NOT NULL,
            kind TEXT NOT NULL,
            answers TEXT,
            parent TEXT,
            metadata JSONB NOT NULL,
            body TEXT NOT NULL,
            PRIMARY KEY (workspace, conversation, position),
            UNIQUE (workspace, conversation, id)
        );
        CREATE INDEX IF NOT EXISTS {table}_order ON {table} (seq);
        CREATE INDEX IF NOT EXISTS {table}_kind ON {table} (kind, seq);
        CREATE INDEX IF NOT EXISTS {table}_answers ON {table} (workspace, conversation, answers)
            WHERE answers IS NOT NULL;
        CREATE INDEX IF NOT EXISTS {table}_parent ON {table} (workspace, parent)
            WHERE parent IS NOT NULL;
        CREATE INDEX IF NOT EXISTS {table}_metadata ON {table} USING gin (metadata jsonb_path_ops);
        CREATE TABLE IF NOT EXISTS {table}_files (
            workspace TEXT NOT NULL,
            sha256 TEXT NOT NULL,
            bytes BYTEA NOT NULL,
            PRIMARY KEY (workspace, sha256)
        );
        CREATE TABLE IF NOT EXISTS {table}_uploads (
            workspace TEXT NOT NULL,
            sha256 TEXT NOT NULL,
            account TEXT NOT NULL,
            id TEXT NOT NULL,
            expires BIGINT,
            PRIMARY KEY (workspace, sha256, account),
            FOREIGN KEY (workspace, sha256) REFERENCES {table}_files ON DELETE CASCADE
        );"
    )
}

/// Query parameters, numbered as they are bound.
#[derive(Default)]
struct Params(Vec<Box<dyn ToSql + Sync>>);

impl Params {
    fn bind(&mut self, value: impl ToSql + Sync + 'static) -> String {
        self.0.push(Box::new(value));
        format!("${}", self.0.len())
    }

    fn refs(&self) -> Vec<&(dyn ToSql + Sync)> {
        self.0
            .iter()
            .map(|value| value.as_ref() as &(dyn ToSql + Sync))
            .collect()
    }
}

fn owned(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn entry(row: &Row) -> Result<Entry, LogError> {
    let position: i64 = row.try_get(2).map_err(store)?;
    let metadata: String = row.try_get(6).map_err(store)?;
    let body: String = row.try_get(7).map_err(store)?;
    Ok(Entry {
        workspace: row.try_get(0).map_err(store)?,
        conversation: row.try_get(1).map_err(store)?,
        position: position.unsigned_abs(),
        id: row.try_get(3).map_err(store)?,
        kind: row.try_get(4).map_err(store)?,
        answers: row.try_get(5).map_err(store)?,
        metadata: serde_json::from_str(&metadata).map_err(store)?,
        body: serde_json::from_str(&body).map_err(store)?,
    })
}

fn notice(workspace: &str, conversation: &str) -> String {
    json!({"workspace": workspace, "conversation": conversation}).to_string()
}

fn store(error: impl StdError + Send + Sync + 'static) -> LogError {
    LogError::Store(Box::new(error))
}
