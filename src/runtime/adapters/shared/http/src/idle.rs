//! Bounded retention for connections, sessions and other resources a later
//! call may claim. Expired values are dropped on time, without another call.
//! A caller that is using a value has taken it or holds its own handle, so
//! expiration never interrupts an in-flight call.
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

pub struct Idle<T> {
    state: Mutex<State<T>>,
    ttl: Duration,
    capacity: usize,
}
struct State<T> {
    items: VecDeque<(Instant, T)>,
    reaping: bool,
}
impl<T: Send + 'static> Idle<T> {
    pub fn new(capacity: usize, ttl: Duration) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                items: VecDeque::new(),
                reaping: false,
            }),
            ttl,
            capacity,
        })
    }

    fn lock(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn any(&self, matches: impl Fn(&T) -> bool) -> bool {
        self.lock().items.iter().any(|(_, value)| matches(value))
    }

    pub fn find_map<R>(&self, f: impl Fn(&T) -> Option<R>) -> Option<R> {
        let now = Instant::now();
        self.lock()
            .items
            .iter()
            .rev()
            .filter(|(expiry, _)| *expiry > now)
            .find_map(|(_, value)| f(value))
    }

    pub fn take(&self, matches: impl Fn(&T) -> bool) -> Option<T> {
        let mut state = self.lock();
        let index = state
            .items
            .iter()
            .rposition(|(expiry, value)| *expiry > Instant::now() && matches(value))?;
        state.items.remove(index).map(|(_, value)| value)
    }

    pub fn discard(&self, matches: impl Fn(&T) -> bool) {
        let discarded: VecDeque<_> = {
            let mut state = self.lock();
            let (gone, kept) = std::mem::take(&mut state.items)
                .into_iter()
                .partition(|(_, value)| matches(value));
            state.items = kept;
            gone
        };
        // As for an eviction, close these with the queue unlocked.
        drop(discarded);
    }

    pub fn put(self: &Arc<Self>, value: T) {
        let mut state = self.lock();
        state.items.push_back((Instant::now() + self.ttl, value));
        let evicted = if state.items.len() > self.capacity {
            state.items.pop_front()
        } else {
            None
        };
        let start = !state.reaping;
        state.reaping = true;
        drop(state);
        // Destructors can close pipes or send an HTTP DELETE. Never run
        // them with the queue locked, even on capacity eviction.
        drop(evicted);
        if !start {
            return;
        }
        let weak = Arc::downgrade(self);
        std::thread::spawn(move || {
            loop {
                let Some(pool) = weak.upgrade() else { return };
                let mut state = pool.lock();
                let Some(&(expiry, _)) = state.items.front() else {
                    state.reaping = false;
                    return;
                };
                let remaining = expiry.saturating_duration_since(Instant::now());
                let expired = remaining.is_zero().then(|| state.items.pop_front());
                drop(state);
                drop(pool);
                drop(expired);
                if !remaining.is_zero() {
                    std::thread::sleep(remaining);
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn evicts_oldest_and_expires_idle_values_without_another_call() {
        let pool = Idle::new(2, Duration::from_secs(60));
        for id in 0..3 {
            pool.put(id)
        }
        assert!(!pool.any(|v| *v == 0));
        assert_eq!(pool.take(|v| *v == 2), Some(2));
        assert!(pool.take(|v| *v == 2).is_none());
        pool.discard(|v| *v == 1);
        assert!(!pool.any(|_| true));
        let pool = Idle::new(1, Duration::from_millis(20));
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        pool.put(tx);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(3)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        );
    }
}
