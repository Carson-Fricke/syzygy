//! A small pool of PostgreSQL connections, each with the store's statement
//! timeout.

use std::{
    ops::{Deref, DerefMut},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use postgres::{Client, Config, NoTls};

use syzygy_runtime_storage::LogError;

pub(crate) struct Pool {
    config: Config,
    statement_timeout: Duration,
    limit: usize,
    checkout: Duration,
    state: Mutex<State>,
    freed: Condvar,
}

struct State {
    idle: Vec<Client>,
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
    pub(crate) fn connect(&self) -> Result<Client, LogError> {
        let mut client = self.config.connect(NoTls).map_err(store)?;
        client
            .batch_execute(&format!(
                "SET statement_timeout = {}",
                self.statement_timeout.as_millis()
            ))
            .map_err(store)?;
        Ok(client)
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

    fn lend(self: &Arc<Self>, client: Client) -> Pooled {
        Pooled {
            client: Some(client),
            pool: Arc::clone(self),
        }
    }

    /// Take a connection back, or count one that is gone.
    fn release(&self, client: Option<Client>) {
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
    client: Option<Client>,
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
    type Target = Client;

    fn deref(&self) -> &Client {
        self.client
            .as_ref()
            .expect("a pooled connection until it is dropped")
    }
}

impl DerefMut for Pooled {
    fn deref_mut(&mut self) -> &mut Client {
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
