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

use std::{
    collections::{HashMap, HashSet},
    error::Error as StdError,
    sync::Arc,
    time::Duration,
};

use postgres::{Config, Row, error::SqlState, fallible_iterator::FallibleIterator, types::ToSql};
use serde_json::{Value, json};
use syzygy_runtime_storage::{
    AppendFailure, Appended, CONVERSATION, Changed, Entry, Found, Hold, Holding, Log, LogError,
    Metadata, Plan, Query, Watch, Write, append_log_transaction, combine, plan, validate,
};

use crate::{
    PostgresFiles, lock_key,
    pool::{Connection, Pool},
};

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

    fn commit(
        &self,
        workspace: &str,
        writes: &[Write<'_>],
    ) -> Result<Vec<Appended>, AppendFailure<LogError>> {
        let mut client = self.pool.get().map_err(AppendFailure::Rejected)?;
        let result = self.attempt(&mut client, workspace, writes);
        if result.is_err() && client.batch_execute("ROLLBACK").is_err() {
            client.discard();
        }
        result
    }

    fn attempt(
        &self,
        client: &mut Connection,
        workspace: &str,
        writes: &[Write<'_>],
    ) -> Result<Vec<Appended>, AppendFailure<LogError>> {
        client.batch_execute("BEGIN").map_err(before_commit)?;
        self.lock(
            client,
            workspace,
            writes.iter().map(|write| write.conversation),
        )
        .map_err(before_commit)?;
        let mut plans = Vec::with_capacity(writes.len());
        for write in writes {
            let found = self.found(client, workspace, write)?;
            plans.push(plan(write, &found).map_err(AppendFailure::Rejected)?);
        }
        if let Some(joined) = combine(&plans).map_err(AppendFailure::Rejected)? {
            client.batch_execute("ROLLBACK").map_err(before_commit)?;
            return Ok(joined);
        }
        // A single parameter array per column keeps statement size constant.
        // Body stays text so arbitrary JSON, including escaped NULs, round-trips.
        let insert = format!(
            "WITH added AS (INSERT INTO {} (workspace,conversation,position,id,kind,answers,parent,metadata,body) \
             SELECT $1,$2,$3::bigint+(ordinal-1),id,kind,answers,parent,metadata::jsonb,body \
             FROM unnest($4::text[],$5::text[],$6::text[],$7::text[],$8::text[],$9::text[]) \
             WITH ORDINALITY AS items(id,kind,answers,parent,metadata,body,ordinal) ORDER BY ordinal) \
             SELECT pg_notify($10,$11)",
            self.table
        );
        let mut appended = Vec::new();
        for (write, plan) in writes.iter().zip(&plans) {
            let &Plan::Append(first) = plan else {
                continue;
            };
            let stored = i64::try_from(first).map_err(|_| {
                AppendFailure::Rejected(LogError::Invalid(
                    "a conversation ran out of positions".into(),
                ))
            })?;
            let mut ids = Vec::new();
            let mut kinds = Vec::new();
            let mut answers = Vec::new();
            let mut parents = Vec::new();
            let mut metadata = Vec::new();
            let mut bodies = Vec::new();
            let invalid = |error| AppendFailure::Rejected(store(error));
            for (position, entry) in (first..).zip(write.entries) {
                ids.push(&entry.id);
                kinds.push(&entry.kind);
                answers.push(entry.answers.as_deref());
                parents.push(if entry.kind == CONVERSATION {
                    entry.body.get("parent").and_then(Value::as_str)
                } else {
                    None
                });
                metadata.push(serde_json::to_string(&entry.metadata).map_err(invalid)?);
                bodies.push(serde_json::to_string(&entry.body).map_err(invalid)?);
                appended.push(Appended {
                    position,
                    new: true,
                });
            }
            client
                .execute(
                    &insert,
                    &[
                        &workspace,
                        &write.conversation,
                        &stored,
                        &ids,
                        &kinds,
                        &answers,
                        &parents,
                        &metadata,
                        &bodies,
                        &&*self.channel,
                        &notice(workspace, write.conversation),
                    ],
                )
                .map_err(before_commit)?;
        }
        client
            .batch_execute("COMMIT")
            .map_err(|error| AppendFailure::Unknown(store(error)))?;
        Ok(appended)
    }

    /// Lock all conversations in key order, including those only checked.
    /// This also keeps an absent conversation absent through the commit.
    fn lock<'a>(
        &self,
        client: &mut Connection,
        workspace: &str,
        conversations: impl Iterator<Item = &'a str>,
    ) -> Result<(), postgres::Error> {
        let mut keys: Vec<i64> = conversations
            .map(|conversation| {
                lock_key(&format!(
                    "conversation\0{}\0{workspace}\0{conversation}",
                    self.scope
                ))
            })
            .collect();
        keys.sort_unstable();
        keys.dedup();
        client.execute(
            "SELECT pg_advisory_xact_lock(key) FROM unnest($1::bigint[]) AS locks(key) ORDER BY key",
            &[&keys],
        )?;
        Ok(())
    }

    fn found(
        &self,
        client: &mut Connection,
        workspace: &str,
        write: &Write<'_>,
    ) -> Result<Found, AppendFailure<LogError>> {
        let names: Vec<&str> = write
            .entries
            .iter()
            .flat_map(|entry| std::iter::once(entry.id.as_str()).chain(entry.answers.as_deref()))
            .collect();
        let rows = self
            .named(client, workspace, write.conversation, &names)
            .map_err(before_commit)?;
        Ok(Found {
            newest: rows[0].get::<_, i64>(8).unsigned_abs(),
            entries: matching_entries(&rows).map_err(AppendFailure::Rejected)?,
        })
    }

    /// Get the tip and any matching rows in the same snapshot. The outer join
    /// also returns a tip when every id in the batch is new.
    fn named(
        &self,
        client: &mut Connection,
        workspace: &str,
        conversation: &str,
        ids: &[&str],
    ) -> Result<Vec<Row>, postgres::Error> {
        client.query(
            &format!(
                "SELECT {HEADER},body,tip FROM (SELECT COALESCE(max(position),0) AS tip FROM {0} \
                WHERE workspace=$1 AND conversation=$2) head \
             LEFT JOIN {0} ON workspace=$1 AND conversation=$2 AND id=ANY($3)",
                self.table
            ),
            &[&workspace, &conversation, &ids],
        )
    }

    /// After an append failed, what of it landed: all of it, joined; none of
    /// it; or a mix, which means its ids were used elsewhere.
    fn landed(
        &self,
        workspace: &str,
        writes: &[Write<'_>],
    ) -> Result<Option<Vec<Appended>>, LogError> {
        let mut client = self.pool.get()?;
        let (mut joined, mut missing) = (Vec::new(), 0);
        for write in writes {
            let ids: Vec<&str> = write
                .entries
                .iter()
                .map(|entry| entry.id.as_str())
                .collect();
            let rows = self
                .named(&mut client, workspace, write.conversation, &ids)
                .map_err(store)?;
            let stored: HashMap<String, Entry> = matching_entries(&rows)?
                .into_iter()
                .map(|entry| (entry.id.clone(), entry))
                .collect();
            for proposed in write.entries {
                match stored.get(&proposed.id) {
                    Some(entry) if entry.matches(proposed) => joined.push(Appended {
                        position: entry.position,
                        new: false,
                    }),
                    Some(_) => return Err(LogError::Reused),
                    None => missing += 1,
                }
            }
        }
        match (joined.len(), missing) {
            (_, 0) => Ok(Some(joined)),
            (0, _) => Ok(None),
            _ => Err(LogError::Reused),
        }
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
        if keys.iter().any(|key| key.trim().is_empty()) {
            return Err(LogError::Invalid("a log hold key is nonblank".into()));
        }
        let mut client = self.pool.connect()?;
        // Notice a vanished holder within about half a minute, where the
        // server's platform supports it.
        let _ = client.batch_execute(
            "SET tcp_keepalives_idle = 10; SET tcp_keepalives_interval = 5; \
             SET tcp_keepalives_count = 3",
        );
        let mut session = SessionLock {
            client,
            locks: Vec::new(),
            log: self.clone(),
        };
        for key in keys {
            let lock = lock_key(&format!("hold\0{}\0{key}", self.scope));
            let held: bool = session
                .client
                .query_one("SELECT pg_try_advisory_lock($1)", &[&lock])
                .map_err(store)?
                .get(0);
            if !held {
                return Ok(None);
            }
            session.locks.push(lock);
        }
        Ok(Some(vec![Hold::new(session)]))
    }

    fn watch(&self) -> Result<Box<dyn Watch>, LogError> {
        let mut client = self.pool.connect()?;
        client
            .batch_execute(&format!("LISTEN {}", self.channel))
            .map_err(store)?;
        Ok(Box::new(Notices { client }))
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

fn matching_entries(rows: &[Row]) -> Result<Vec<Entry>, LogError> {
    rows.iter()
        .filter(|r| r.get::<_, Option<&str>>(3).is_some())
        .map(entry)
        .collect()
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

/// A session advisory lock, released when dropped or when its connection
/// closes.
struct SessionLock {
    client: Connection,
    locks: Vec<i64>,
    log: PostgresLog,
}

impl Holding for SessionLock {
    /// The lock lasts as long as its session, so check the connection.
    fn alive(&mut self) -> bool {
        self.client.is_valid(Duration::from_secs(5)).is_ok()
    }

    /// Run the transaction on the session that owns the advisory lock.
    /// Losing that session aborts uncommitted writes as it releases the lock.
    fn append(
        &mut self,
        _log: &dyn Log,
        workspace: &str,
        writes: &[Write<'_>],
    ) -> Result<Vec<Appended>, LogError> {
        validate(workspace, writes)?;
        let log = &self.log;
        let client = &mut self.client;
        append_log_transaction(
            writes,
            || {
                if client.is_closed() {
                    return Err(AppendFailure::Rejected(LogError::Lost));
                }
                let result = log.attempt(client, workspace, writes);
                if result.is_err() && client.batch_execute("ROLLBACK").is_err() {
                    return Err(match result {
                        Err(AppendFailure::Unknown(error)) => AppendFailure::Unknown(error),
                        _ => AppendFailure::Rejected(LogError::Lost),
                    });
                }
                result
            },
            || log.landed(workspace, writes),
        )
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        for lock in &self.locks {
            let _ = self
                .client
                .execute("SELECT pg_advisory_unlock($1)", &[lock]);
        }
    }
}

/// A connection listening on the log's channel.
struct Notices {
    client: Connection,
}

impl Watch for Notices {
    fn wait(&mut self, timeout: Duration) -> Result<Vec<Changed>, LogError> {
        let mut payloads = Vec::new();
        let mut notices = self.client.notifications();
        if let Some(notice) = notices.timeout_iter(timeout).next().map_err(store)? {
            payloads.push(notice.payload().to_owned());
        }
        let mut pending = notices.iter();
        while let Some(notice) = pending.next().map_err(store)? {
            payloads.push(notice.payload().to_owned());
        }
        let mut seen = HashSet::new();
        let mut changes = Vec::new();
        for payload in payloads {
            let changed: Changed = serde_json::from_str(&payload).map_err(store)?;
            if seen.insert(changed.clone()) {
                changes.push(changed);
            }
        }
        Ok(changes)
    }
}

fn store(error: impl StdError + Send + Sync + 'static) -> LogError {
    LogError::Store(Box::new(error))
}

/// Before COMMIT is sent nothing can have landed. A write conflict is checked
/// and retried; anything else is final.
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
