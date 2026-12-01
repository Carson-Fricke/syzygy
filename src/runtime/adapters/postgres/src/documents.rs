//! JSON documents in one PostgreSQL table, for hosts that keep records rather
//! than an append-only log. A document lives at a collection, workspace and
//! id, holds a JSON body, and carries a revision that compare-and-swap writes
//! check. Writes run in short transactions that can first take an advisory
//! lock on a name, so writers to one workspace take turns, and a transaction
//! can notify listeners when it commits.
//!
//! The host owns the table. It names it, supplies the schema that creates it
//! with any generated columns and indexes its queries use, and writes its
//! queries as SQL predicates with typed parameters. The table needs these
//! columns: `collection`, `workspace_id` and `id` (text, together the primary
//! key), `body` (jsonb) and `revision` (bigint, starting at 1).
//!
//! Connections use no TLS, so point the store at a loopback or otherwise
//! trusted server.

mod pool;

use std::{error::Error as StdError, fmt, sync::Arc, time::Duration};

use bytes::BytesMut;
use postgres::{
    Client, Config, Row,
    error::SqlState,
    fallible_iterator::FallibleIterator,
    types::{FromSql, IsNull, ToSql, Type, to_sql_checked},
};
use sha2::{Digest, Sha256};

use self::pool::{Pool, Pooled};

/// How a document store reaches and uses its table.
#[derive(Clone, Debug)]
pub struct Settings {
    /// The table every statement uses: a lowercase SQL identifier.
    pub table: String,
    /// Statements that create the table and its indexes when they are
    /// missing. They run once, under a lock, when the store opens. `None`
    /// leaves the database as it is.
    pub schema: Option<String>,
    /// The channel commit notices go to: a lowercase SQL identifier.
    pub channel: String,
    /// At most this many pooled connections are open at once.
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
            schema: None,
            channel: channel.into(),
            connections: 16,
            checkout: Duration::from_secs(10),
            statement_timeout: Duration::from_secs(10),
        }
    }
}

/// What went wrong, in the terms a caller acts on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    /// Another transaction got in the way: the database failed this one on a
    /// serialization, deadlock or uniqueness check. Retry from fresh reads.
    Conflict,
    /// The database could not be reached, the connection broke, or the
    /// database cancelled the work. A commit that failed this way may or may
    /// not have landed.
    Unavailable,
    /// The database refused the statement, or what came back was unusable.
    /// The same statement fails the same way again.
    Rejected,
}

#[derive(Debug)]
pub struct StoreError {
    kind: ErrorKind,
    source: Box<dyn StdError + Send + Sync>,
}

impl StoreError {
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    fn rejected(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Rejected,
            source: message.into().into(),
        }
    }

    fn unavailable(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Unavailable,
            source: message.into().into(),
        }
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.source.fmt(formatter)
    }
}

impl StdError for StoreError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(self.source.as_ref())
    }
}

impl From<postgres::Error> for StoreError {
    fn from(error: postgres::Error) -> Self {
        let kind = match error.code() {
            Some(code)
                if *code == SqlState::T_R_SERIALIZATION_FAILURE
                    || *code == SqlState::T_R_DEADLOCK_DETECTED
                    || *code == SqlState::UNIQUE_VIOLATION =>
            {
                ErrorKind::Conflict
            }
            // Connection failures, exhausted resources, cancelled statements
            // and shutdowns: the classes drivers report as operational.
            Some(code) if ["08", "53", "54", "55", "57", "58"].contains(&&code.code()[..2]) => {
                ErrorKind::Unavailable
            }
            Some(_) => ErrorKind::Rejected,
            None if error.is_closed()
                || error
                    .source()
                    .is_some_and(|source| source.is::<std::io::Error>()) =>
            {
                ErrorKind::Unavailable
            }
            None => ErrorKind::Rejected,
        };
        Self {
            kind,
            source: Box::new(error),
        }
    }
}

/// Where a document lives.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Key<'a> {
    pub collection: &'a str,
    pub workspace: &'a str,
    pub id: &'a str,
}

/// A stored document: its JSON body as the database renders it, and its
/// revision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Document {
    pub body: String,
    pub revision: i64,
}

/// How a write treats a document that may already be stored.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Write {
    /// Store it only if nothing is stored at its key.
    Create,
    /// Store it, replacing whatever is there and advancing the revision.
    Upsert,
    /// Replace it only if it is still at this revision.
    Replace { revision: i64 },
}

/// A query parameter.
#[derive(Clone, Debug, PartialEq)]
pub enum Param {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    TextList(Vec<String>),
    /// JSON text, for a json or jsonb parameter.
    Json(String),
}

/// One value in a result row. JSON comes back as the text the database
/// renders.
#[derive(Clone, Debug, PartialEq)]
pub enum Cell {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Json(String),
}

/// A query over one collection.
#[derive(Clone, Copy, Debug)]
pub struct Query<'a> {
    pub collection: &'a str,
    /// The host's SQL condition, naming its parameters `$1`, `$2`, ….
    pub predicate: &'a str,
    pub parameters: &'a [Param],
    /// The SQL expressions each row holds, such as `body` or `id,created_at`.
    pub columns: &'a str,
    /// An SQL ordering such as `seq DESC`, or empty for none.
    pub order: &'a str,
    pub limit: Option<i64>,
}

/// Documents in one table, reached through a pool of connections.
pub struct Documents {
    pool: Arc<Pool>,
    table: Arc<str>,
    channel: Arc<str>,
}

impl Documents {
    /// Connect with a `postgresql://` URL, creating the table if the settings
    /// carry a schema.
    pub fn connect(url: &str, settings: Settings) -> Result<Self, StoreError> {
        let config = url
            .parse::<Config>()
            .map_err(|error| StoreError::rejected(error.to_string()))?;
        Self::open(config, settings)
    }

    /// Connect with a prepared configuration, such as one that sets a schema
    /// search path.
    pub fn open(config: Config, settings: Settings) -> Result<Self, StoreError> {
        for name in [&settings.table, &settings.channel] {
            let plain = name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
                && name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
            if !plain {
                return Err(StoreError::rejected(format!(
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
        if let Some(schema) = &settings.schema {
            let mut client = pool.get()?;
            let created = (|| {
                client.batch_execute("BEGIN")?;
                client.execute(
                    "SELECT pg_advisory_xact_lock($1)",
                    &[&lock_key(&format!("schema:{}", settings.table))],
                )?;
                client.batch_execute(schema)?;
                client.batch_execute("COMMIT")
            })();
            if let Err(error) = created {
                if client.batch_execute("ROLLBACK").is_err() {
                    client.discard();
                }
                return Err(error.into());
            }
        }
        Ok(Self {
            pool,
            table: settings.table.into(),
            channel: settings.channel.into(),
        })
    }

    pub fn read(&self, key: Key<'_>) -> Result<Option<Document>, StoreError> {
        let mut client = self.pool.get()?;
        read(&mut client, &self.table, key)
    }

    pub fn query(&self, query: &Query<'_>) -> Result<Vec<Vec<Cell>>, StoreError> {
        let mut client = self.pool.get()?;
        select(&mut client, &self.table, query)
    }

    /// Start a transaction. With a lock name, it first waits for any other
    /// transaction holding the same name to finish.
    pub fn begin(&self, lock: Option<&str>) -> Result<Transaction, StoreError> {
        let mut client = self.pool.get()?;
        client.batch_execute("BEGIN")?;
        let mut transaction = Transaction {
            client,
            table: Arc::clone(&self.table),
            channel: Arc::clone(&self.channel),
            open: true,
        };
        if let Some(name) = lock {
            transaction
                .client
                .execute("SELECT pg_advisory_xact_lock($1)", &[&lock_key(name)])?;
        }
        Ok(transaction)
    }

    /// Run `work` in a transaction and commit what it did, or roll it back
    /// when it fails.
    pub fn transaction<T, E: From<StoreError>>(
        &self,
        lock: Option<&str>,
        work: impl FnOnce(&mut Transaction) -> Result<T, E>,
    ) -> Result<T, E> {
        let mut transaction = self.begin(lock)?;
        let value = work(&mut transaction)?;
        transaction.commit()?;
        Ok(value)
    }

    /// A connection of its own that receives the notices transactions send.
    pub fn listen(&self) -> Result<Listener, StoreError> {
        let mut client = self.pool.connect()?;
        client.batch_execute(&format!("LISTEN {}", self.channel))?;
        Ok(Listener { client })
    }

    /// Close the idle connections and refuse new work. Transactions already
    /// running finish on their own connections.
    pub fn close(&self) {
        self.pool.close();
    }
}

/// Work on the store that commits or rolls back as a whole. Dropping it
/// without committing rolls it back.
pub struct Transaction {
    client: Pooled,
    table: Arc<str>,
    channel: Arc<str>,
    open: bool,
}

impl Transaction {
    pub fn read(&mut self, key: Key<'_>) -> Result<Option<Document>, StoreError> {
        read(&mut self.client, &self.table, key)
    }

    pub fn query(&mut self, query: &Query<'_>) -> Result<Vec<Vec<Cell>>, StoreError> {
        select(&mut self.client, &self.table, query)
    }

    /// Store a JSON body at `key`. Returns false when a create finds a
    /// document already stored, or a replace finds another revision.
    pub fn put(&mut self, key: Key<'_>, body: &str, write: Write) -> Result<bool, StoreError> {
        let table = &self.table;
        let body = Param::Json(body.to_owned());
        let rows = match write {
            Write::Create => self.client.execute(
                &format!(
                    "INSERT INTO {table} (collection,workspace_id,id,body) VALUES ($1,$2,$3,$4)
                     ON CONFLICT DO NOTHING"
                ),
                &[&key.collection, &key.workspace, &key.id, &body],
            )?,
            Write::Upsert => self.client.execute(
                &format!(
                    "INSERT INTO {table} (collection,workspace_id,id,body) VALUES ($1,$2,$3,$4)
                     ON CONFLICT (collection,workspace_id,id)
                     DO UPDATE SET body=excluded.body,revision={table}.revision+1"
                ),
                &[&key.collection, &key.workspace, &key.id, &body],
            )?,
            Write::Replace { revision } => self.client.execute(
                &format!(
                    "UPDATE {table} SET body=$4,revision=revision+1
                     WHERE collection=$1 AND workspace_id=$2 AND id=$3 AND revision=$5"
                ),
                &[&key.collection, &key.workspace, &key.id, &body, &revision],
            )?,
        };
        Ok(rows == 1)
    }

    /// Remove the document at `key`. Returns whether one was stored.
    pub fn delete(&mut self, key: Key<'_>) -> Result<bool, StoreError> {
        let rows = self.client.execute(
            &format!(
                "DELETE FROM {} WHERE collection=$1 AND workspace_id=$2 AND id=$3",
                self.table
            ),
            &[&key.collection, &key.workspace, &key.id],
        )?;
        Ok(rows > 0)
    }

    /// Send `payload` to listeners when this transaction commits.
    pub fn notify(&mut self, payload: &str) -> Result<(), StoreError> {
        self.client
            .execute("SELECT pg_notify($1,$2)", &[&&*self.channel, &payload])?;
        Ok(())
    }

    /// The database's clock, in seconds since the Unix epoch. Every
    /// replica reads the same clock.
    pub fn clock(&mut self) -> Result<f64, StoreError> {
        Ok(self
            .client
            .query_one("SELECT extract(epoch FROM clock_timestamp())::float8", &[])?
            .try_get(0)?)
    }

    /// Make the transaction's work durable. A failure of kind `Unavailable`
    /// leaves the outcome unknown.
    pub fn commit(mut self) -> Result<(), StoreError> {
        self.open = false;
        let committed = self.client.batch_execute("COMMIT");
        if committed.is_err() {
            self.client.discard();
        }
        Ok(committed?)
    }

    pub fn rollback(mut self) -> Result<(), StoreError> {
        self.open = false;
        let rolled_back = self.client.batch_execute("ROLLBACK");
        if rolled_back.is_err() {
            self.client.discard();
        }
        Ok(rolled_back?)
    }
}

impl Drop for Transaction {
    fn drop(&mut self) {
        if self.open && self.client.batch_execute("ROLLBACK").is_err() {
            self.client.discard();
        }
    }
}

/// A connection that receives commit notices.
pub struct Listener {
    client: Client,
}

impl Listener {
    /// Wait up to `timeout` for a notice, then take any others already
    /// received, at most `limit` payloads in all.
    pub fn wait(&mut self, timeout: Duration, limit: usize) -> Result<Vec<String>, StoreError> {
        let mut payloads = Vec::new();
        let mut notices = self.client.notifications();
        if let Some(notice) = notices.timeout_iter(timeout).next()? {
            payloads.push(notice.payload().to_owned());
        }
        let mut waiting = notices.iter();
        while payloads.len() < limit {
            match waiting.next()? {
                Some(notice) => payloads.push(notice.payload().to_owned()),
                None => break,
            }
        }
        Ok(payloads)
    }
}

/// A lock name's key: the first eight bytes of its SHA-256, big-endian, as
/// FCA has always derived workspace locks.
fn lock_key(name: &str) -> i64 {
    let digest = Sha256::digest(name.as_bytes());
    i64::from_be_bytes(digest[..8].try_into().expect("SHA-256 has eight bytes"))
}

fn read(client: &mut Client, table: &str, key: Key<'_>) -> Result<Option<Document>, StoreError> {
    let row = client.query_opt(
        &format!(
            "SELECT body,revision FROM {table} WHERE collection=$1 AND workspace_id=$2 AND id=$3"
        ),
        &[&key.collection, &key.workspace, &key.id],
    )?;
    row.map(|row| {
        Ok(Document {
            body: row.try_get::<_, JsonText>(0)?.0,
            revision: row.try_get(1)?,
        })
    })
    .transpose()
}

fn select(
    client: &mut Client,
    table: &str,
    query: &Query<'_>,
) -> Result<Vec<Vec<Cell>>, StoreError> {
    let count = query.parameters.len();
    let mut sql = format!(
        "SELECT {} FROM {table} WHERE collection=${} AND ({})",
        query.columns,
        count + 1,
        query.predicate
    );
    if !query.order.is_empty() {
        sql.push_str(" ORDER BY ");
        sql.push_str(query.order);
    }
    if query.limit.is_some() {
        sql.push_str(&format!(" LIMIT ${}", count + 2));
    }
    let mut parameters: Vec<&(dyn ToSql + Sync)> = query
        .parameters
        .iter()
        .map(|parameter| parameter as &(dyn ToSql + Sync))
        .collect();
    parameters.push(&query.collection);
    if let Some(limit) = &query.limit {
        parameters.push(limit);
    }
    client.query(&sql, &parameters)?.iter().map(cells).collect()
}

fn cells(row: &Row) -> Result<Vec<Cell>, StoreError> {
    (0..row.len())
        .map(|index| {
            let cell = match *row.columns()[index].type_() {
                Type::BOOL => row.try_get::<_, Option<bool>>(index)?.map(Cell::Bool),
                Type::INT2 => row
                    .try_get::<_, Option<i16>>(index)?
                    .map(|value| Cell::Int(value.into())),
                Type::INT4 => row
                    .try_get::<_, Option<i32>>(index)?
                    .map(|value| Cell::Int(value.into())),
                Type::INT8 => row.try_get::<_, Option<i64>>(index)?.map(Cell::Int),
                Type::FLOAT4 => row
                    .try_get::<_, Option<f32>>(index)?
                    .map(|value| Cell::Float(value.into())),
                Type::FLOAT8 => row.try_get::<_, Option<f64>>(index)?.map(Cell::Float),
                Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME | Type::UNKNOWN => {
                    row.try_get::<_, Option<String>>(index)?.map(Cell::Text)
                }
                Type::JSON | Type::JSONB => row
                    .try_get::<_, Option<JsonText>>(index)?
                    .map(|json| Cell::Json(json.0)),
                ref other => {
                    return Err(StoreError::rejected(format!(
                        "column {index} has unsupported type {other}"
                    )));
                }
            };
            Ok(cell.unwrap_or(Cell::Null))
        })
        .collect()
}

/// JSON text read from a json or jsonb column.
struct JsonText(String);

impl<'a> FromSql<'a> for JsonText {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn StdError + Sync + Send>> {
        let text = match (ty, raw.split_first()) {
            (&Type::JSONB, Some((1, text))) => text,
            (&Type::JSONB, _) => return Err("unsupported jsonb encoding".into()),
            _ => raw,
        };
        Ok(Self(std::str::from_utf8(text)?.to_owned()))
    }

    fn accepts(ty: &Type) -> bool {
        matches!(*ty, Type::JSON | Type::JSONB)
    }
}

impl ToSql for Param {
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn StdError + Sync + Send>> {
        let mismatch = || -> Box<dyn StdError + Sync + Send> {
            format!("{self:?} cannot be sent as {ty}").into()
        };
        match self {
            Self::Null => Ok(IsNull::Yes),
            Self::Bool(value) if <bool as ToSql>::accepts(ty) => value.to_sql(ty, out),
            Self::Int(value) => match *ty {
                Type::INT2 => i16::try_from(*value)?.to_sql(ty, out),
                Type::INT4 => i32::try_from(*value)?.to_sql(ty, out),
                Type::INT8 => value.to_sql(ty, out),
                _ => Err(mismatch()),
            },
            Self::Float(value) if *ty == Type::FLOAT8 => value.to_sql(ty, out),
            Self::Text(value) if <String as ToSql>::accepts(ty) => value.to_sql(ty, out),
            Self::TextList(values) if <Vec<String> as ToSql>::accepts(ty) => values.to_sql(ty, out),
            Self::Json(text) if matches!(*ty, Type::JSON | Type::JSONB) => {
                if *ty == Type::JSONB {
                    out.extend_from_slice(&[1]);
                }
                out.extend_from_slice(text.as_bytes());
                Ok(IsNull::No)
            }
            _ => Err(mismatch()),
        }
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    to_sql_checked!();
}
