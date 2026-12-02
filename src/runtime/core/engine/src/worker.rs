//! Workers run turns for every conversation that has work. A worker watches
//! the log, examines each changed conversation, and takes its hold to run a
//! turn when there is work. It scans every conversation when it starts, and
//! again now and then, so turns cut off in other processes get recovered.
//! Retries come back at their time. Any number of workers, in any number of
//! processes, can share a log: holds keep turns exclusive.

use std::{
    collections::{HashMap, HashSet},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use syzygy_runtime_storage::{CONVERSATION, Metadata, Query, Watch};
use syzygy_worker_execution::{Candidate, ReadyQueue};

use crate::{
    Engine, Error, Kind, TurnOutcome, Turned,
    state::{self, Schedule},
};

#[derive(Clone, Debug)]
pub struct WorkerOptions {
    /// Metadata a conversation's first entry must carry for this worker to
    /// run it.
    pub filter: Vec<(String, String)>,
    /// When to look again at a conversation another worker holds.
    pub busy_retry: Duration,
    /// When to look again at a conversation whose turn failed.
    pub error_retry: Duration,
    /// How often to examine every conversation again, so turns cut off in
    /// other processes are recovered. `None` scans only at start.
    pub rescan: Option<Duration>,
}

impl Default for WorkerOptions {
    fn default() -> Self {
        Self {
            filter: Vec::new(),
            busy_retry: Duration::from_secs(1),
            error_retry: Duration::from_secs(5),
            rescan: Some(Duration::from_secs(60)),
        }
    }
}

/// A turn a worker ran.
#[derive(Debug)]
pub struct Ran {
    pub conversation: String,
    pub result: Result<TurnOutcome, Error>,
}

pub struct Worker {
    engine: Engine,
    options: WorkerOptions,
    watch: Box<dyn Watch>,
    /// Conversations to examine, each at the time it is due.
    queue: ReadyQueue<String, String, ()>,
    queued: u64,
    wakes: Vec<u64>,
    /// Whether each conversation passes the filter.
    accepted: HashMap<String, bool>,
    scanned: Instant,
}

impl Worker {
    /// Start watching, then queue every conversation the filter accepts.
    pub fn new(engine: Engine, options: WorkerOptions) -> Result<Self, Error> {
        let watch = engine.log().watch()?;
        let mut worker = Self {
            engine,
            options,
            watch,
            queue: ReadyQueue::default(),
            queued: 0,
            wakes: Vec::new(),
            accepted: HashMap::new(),
            scanned: Instant::now(),
        };
        worker.scan()?;
        Ok(worker)
    }

    /// Run a turn for every conversation with work due now. When none is
    /// due, first wait up to `wait` for a change or a timed wake.
    pub fn step(&mut self, wait: Duration) -> Result<Vec<Ran>, Error> {
        self.collect(Duration::ZERO)?;
        let mut ready = self.ready();
        if ready.is_empty() {
            let until = self.until_wake().map_or(wait, |until| until.min(wait));
            self.collect(until)?;
            ready = self.ready();
        }
        let mut ran = Vec::new();
        for conversation in ready {
            self.examine(conversation, &mut ran);
        }
        Ok(ran)
    }

    /// Run turns until `stop` is set, telling `report` about every turn and
    /// every failure to watch or scan the log. After such a failure the
    /// worker waits, opens a new watch and scans again.
    pub fn run(&mut self, stop: &AtomicBool, mut report: impl FnMut(Result<Ran, Error>)) {
        while !stop.load(Ordering::Relaxed) {
            match self.step(Duration::from_millis(250)) {
                Ok(ran) => ran.into_iter().for_each(|ran| report(Ok(ran))),
                Err(error) => {
                    report(Err(error));
                    let resume = Instant::now() + self.options.error_retry;
                    while Instant::now() < resume && !stop.load(Ordering::Relaxed) {
                        thread::sleep(Duration::from_millis(50));
                    }
                    let reopened = self.engine.log().watch().map(|watch| self.watch = watch);
                    if let Err(error) = reopened.map_err(Error::from).and_then(|()| self.scan()) {
                        report(Err(error));
                    }
                }
            }
        }
    }

    fn collect(&mut self, wait: Duration) -> Result<(), Error> {
        for changed in self.watch.wait(wait)? {
            if changed.workspace == self.engine.workspace()
                && self.accepts(&changed.conversation)?
            {
                self.schedule(changed.conversation, 0);
            }
        }
        if self
            .options
            .rescan
            .is_some_and(|every| self.scanned.elapsed() >= every)
        {
            self.scan()?;
        }
        Ok(())
    }

    fn scan(&mut self) -> Result<(), Error> {
        self.scanned = Instant::now();
        let created = self
            .engine
            .log()
            .read(&Query::workspace(self.engine.workspace()).kinds(&[CONVERSATION]))?;
        for entry in created {
            let accepted = self.matches(&entry.metadata);
            self.accepted.insert(entry.conversation.clone(), accepted);
            if accepted {
                self.schedule(entry.conversation, 0);
            }
        }
        Ok(())
    }

    fn accepts(&mut self, conversation: &str) -> Result<bool, Error> {
        if let Some(accepted) = self.accepted.get(conversation) {
            return Ok(*accepted);
        }
        let here = Query::conversation(self.engine.workspace(), conversation);
        let Some(first) = self.engine.log().read(&here.before(2))?.into_iter().next() else {
            return Ok(false);
        };
        let accepted = first.kind == CONVERSATION && self.matches(&first.metadata);
        self.accepted.insert(conversation.to_owned(), accepted);
        Ok(accepted)
    }

    fn matches(&self, metadata: &Metadata) -> bool {
        metadata
            .get("kind")
            .and_then(|kind| Kind::from_name(kind))
            .is_some()
            && self
                .options
                .filter
                .iter()
                .all(|(key, value)| metadata.get(key) == Some(value))
    }

    /// Examine `conversation` at `at`, in milliseconds on the engine's
    /// clock; zero means now. A later call replaces an earlier one.
    fn schedule(&mut self, conversation: String, at: u64) {
        self.queued += 1;
        if at > 0 {
            self.wakes.push(at);
        }
        let candidate = Candidate {
            key: conversation.clone(),
            resource: conversation,
            created_at: format!("{:020}", self.queued),
            tie_breaker: String::new(),
            payload: (),
        };
        self.queue.retry(candidate, at as f64);
    }

    fn ready(&mut self) -> Vec<String> {
        let now = self.engine.now();
        self.wakes.retain(|at| *at > now);
        let capacity = self.queue.len().max(1);
        self.queue
            .take_ready(now as f64, HashSet::new(), capacity)
            .into_iter()
            .map(|(conversation, ())| conversation)
            .collect()
    }

    fn until_wake(&self) -> Option<Duration> {
        let now = self.engine.now();
        let next = self.wakes.iter().min()?;
        Some(Duration::from_millis(next.saturating_sub(now)))
    }

    fn examine(&mut self, conversation: String, ran: &mut Vec<Ran>) {
        let now = self.engine.now();
        let next = match state::load(&self.engine, &conversation) {
            Ok(state) => state.next(now),
            Err(Error::NotFound(_)) => {
                self.accepted.remove(&conversation);
                return;
            }
            Err(error) => {
                self.failed(conversation, error, ran);
                return;
            }
        };
        match next {
            Schedule::Recover | Schedule::Calls | Schedule::Model => {
                match self.engine.turn(&conversation) {
                    Ok(Turned::Busy) => {
                        let at = self.engine.later(self.options.busy_retry);
                        self.schedule(conversation, at);
                    }
                    Ok(Turned::Ran(outcome)) => {
                        ran.push(Ran {
                            conversation: conversation.clone(),
                            result: Ok(outcome),
                        });
                        // Look again: work may have landed as the hold ended.
                        self.schedule(conversation, 0);
                    }
                    Err(Error::NotFound(_)) => {
                        self.accepted.remove(&conversation);
                    }
                    Err(error) => self.failed(conversation, error, ran),
                }
            }
            Schedule::Wait(at) => self.schedule(conversation, at),
            _ => {}
        }
    }

    fn failed(&mut self, conversation: String, error: Error, ran: &mut Vec<Ran>) {
        let at = self.engine.later(self.options.error_retry);
        ran.push(Ran {
            conversation: conversation.clone(),
            result: Err(error),
        });
        self.schedule(conversation, at);
    }
}
