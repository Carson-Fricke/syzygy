//! A small pool of PostgreSQL connections, each with the store's statement
//! timeout.

use std::{
    ops::{Deref, DerefMut},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use postgres::{Client, Config, Error, NoTls, Row, Statement, types::ToSql};

use syzygy_runtime_storage::LogError;

/// Prepared statements are valid only on the session that created them.
/// Reuse the same small set of parameterized log and file operations on
/// pooled connections and on sessions holding an execution lock.
pub(crate) struct Connection {
    client: Client,
    statements: std::collections::HashMap<String, Statement>,
}

impl Connection {
    fn statement(&mut self, sql: &str) -> Result<Statement, Error> {
        if let Some(stmt) = self.statements.get(sql) {
            return Ok(stmt.clone());
        }
        let stmt = self.client.prepare(sql)?;
        // Most queries have a fixed shape. Bound variants of the read filters.
        if self.statements.len() >= 64 {
            self.statements.clear();
        }
        self.statements.insert(sql.to_owned(), stmt.clone());
        Ok(stmt)
    }

    pub fn query(&mut self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>, Error> {
        let stmt = self.statement(sql)?;
        self.client.query(&stmt, params)
    }

    pub fn query_opt(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, Error> {
        let stmt = self.statement(sql)?;
        self.client.query_opt(&stmt, params)
    }

    pub fn execute(&mut self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<u64, Error> {
        let stmt = self.statement(sql)?;
        self.client.execute(&stmt, params)
    }
}

impl Deref for Connection {
    type Target = Client;
    fn deref(&self) -> &Client {
        &self.client
    }
}
impl DerefMut for Connection {
    fn deref_mut(&mut self) -> &mut Client {
        &mut self.client
    }
}

pub(crate) struct Pool {
    config: Config,
    statement_timeout: Duration,
    limit: usize,
    checkout: Duration,
    state: Mutex<State>,
    freed: Condvar,
}

struct State {
    idle: Vec<Connection>,
    open: usize,
    closed: bool,
}

impl Pool {
    pub(crate) fn new(
        mut config: Config,
        limit: usize,
        checkout: Duration,
        statement_timeout: Duration,
    ) -> Arc<Self> {
        if config.get_connect_timeout().is_none() {
            config.connect_timeout(checkout);
        }
        Arc::new(Self {
            config,
            statement_timeout,
            limit: limit.max(1),
            checkout,
            state: Mutex::new(State {
                idle: Vec::new(),
                open: 0,
                closed: false,
            }),
            freed: Condvar::new(),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A connection of its own, outside the pool.
    pub(crate) fn connect(&self) -> Result<Connection, LogError> {
        let mut client = self.config.connect(NoTls).map_err(store)?;
        client
            .batch_execute(&format!(
                "SET statement_timeout = {}",
                self.statement_timeout.as_millis()
            ))
            .map_err(store)?;
        Ok(Connection {
            client,
            statements: Default::default(),
        })
    }

    /// A pooled connection, waiting up to the checkout time for one to come
    /// free when all are in use.
    pub(crate) fn get(self: &Arc<Self>) -> Result<Pooled, LogError> {
        let deadline = Instant::now() + self.checkout;
        let mut state = self.state();
        loop {
            if state.closed {
                return Err(unavailable("the log is closed"));
            }
            while let Some(client) = state.idle.pop() {
                if !client.is_closed() {
                    return Ok(self.lend(client));
                }
                state.open -= 1;
            }
            if state.open < self.limit {
                state.open += 1;
                drop(state);
                return match self.connect() {
                    Ok(client) => Ok(self.lend(client)),
                    Err(error) => {
                        self.release(None);
                        Err(error)
                    }
                };
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(unavailable(
                    "no pooled PostgreSQL connection came free in time",
                ));
            }
            state = self
                .freed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn lend(self: &Arc<Self>, client: Connection) -> Pooled {
        Pooled {
            client: Some(client),
            pool: Arc::clone(self),
        }
    }

    /// Take a connection back, or count one that is gone.
    fn release(&self, client: Option<Connection>) {
        let mut state = self.state();
        match client.filter(|client| !client.is_closed() && !state.closed) {
            Some(client) => state.idle.push(client),
            None => state.open -= 1,
        }
        drop(state);
        self.freed.notify_one();
    }

    /// Close the idle connections and refuse later checkouts. Connections in
    /// use close when they come back.
    pub(crate) fn close(&self) {
        let mut state = self.state();
        state.closed = true;
        state.open -= state.idle.len();
        state.idle.clear();
        drop(state);
        self.freed.notify_all();
    }
}

/// A connection on loan from the pool; it goes back when dropped.
pub(crate) struct Pooled {
    client: Option<Connection>,
    pool: Arc<Pool>,
}

impl Pooled {
    /// Close this connection instead of returning it, after a failure left
    /// its session in an unknown state.
    pub(crate) fn discard(&mut self) {
        self.client.take();
    }
}

impl Deref for Pooled {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.client
            .as_ref()
            .expect("a pooled connection until it is dropped")
    }
}

impl DerefMut for Pooled {
    fn deref_mut(&mut self) -> &mut Connection {
        self.client
            .as_mut()
            .expect("a pooled connection until it is dropped")
    }
}

impl Drop for Pooled {
    fn drop(&mut self) {
        self.pool.release(self.client.take());
    }
}

fn unavailable(message: &str) -> LogError {
    LogError::Store(message.into())
}

fn store(error: postgres::Error) -> LogError {
    LogError::Store(Box::new(error))
}
