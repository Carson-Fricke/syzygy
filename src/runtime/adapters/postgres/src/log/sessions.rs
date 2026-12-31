//! Dedicated connections for advisory holds and LISTEN subscriptions.
use super::{PostgresLog, store};
use crate::{lock_key, pool::Connection};
use postgres::fallible_iterator::FallibleIterator;
use std::{collections::HashSet, time::Duration};
use syzygy_runtime_storage::{
    AppendFailure, Appended, Changed, Hold, Holding, Log, LogError, Watch, Write,
    append_log_transaction, validate,
};

impl PostgresLog {
    pub(super) fn acquire(&self, keys: &[String]) -> Result<Option<Vec<Hold>>, LogError> {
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

    pub(super) fn listen(&self) -> Result<Box<dyn Watch>, LogError> {
        let mut client = self.pool.connect()?;
        client
            .batch_execute(&format!("LISTEN {}", self.channel))
            .map_err(store)?;
        Ok(Box::new(Notices { client }))
    }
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
