//! Append and reconcile a batch on either a pooled or a held connection.
use super::{HEADER, PostgresLog, entry, notice, store};
use crate::{lock_key, pool::Connection};
use postgres::{Row, error::SqlState};
use serde_json::Value;
use std::collections::HashMap;
use syzygy_runtime_storage::{
    AppendFailure, Appended, CONVERSATION, Entry, Found, LogError, Plan, Write, combine, plan,
};

impl PostgresLog {
    pub(super) fn commit(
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

    pub(super) fn attempt(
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
    pub(super) fn lock<'a>(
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
    pub(super) fn landed(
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

fn matching_entries(rows: &[Row]) -> Result<Vec<Entry>, LogError> {
    rows.iter()
        .filter(|r| r.get::<_, Option<&str>>(3).is_some())
        .map(entry)
        .collect()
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
