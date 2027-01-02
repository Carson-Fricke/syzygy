//! Interactive sessions: a process the model reads from and writes to across
//! calls, held by this host until it ends and its last output is read.

use super::*;
use std::{
    collections::HashMap,
    io::{self, Write},
    process::{Child, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use runtime::{engine::Job, storage::Hold};
use serde_json::json;
use syzygy_provider_http::idle::Idle;

use crate::shell::{self};

pub const SESSION: &str = "shell.session";

/// What a session printed since it was last read, and its exit code once the
/// process has ended.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Polled {
    pub output: String,
    /// Output beyond the limit was dropped from its middle.
    pub truncated: bool,
    pub code: Option<i32>,
    /// The process is still running; its session stays open.
    pub running: bool,
    pub elapsed: Duration,
    /// The whole run, once the process has ended, for the log.
    pub ran: Option<Ran>,
}

/// A process running past its call.
pub(super) struct Live {
    pub(super) scope: (String, String),
    child: Mutex<SessionChild>,
    stdin: Mutex<Option<Box<dyn Write + Send>>>,
    /// Output a poll has not read yet, and the whole run's streams for the
    /// log.
    unread: Arc<(Mutex<Kept>, Condvar)>,
    stdout: Arc<(Mutex<Kept>, Condvar)>,
    stderr: Arc<(Mutex<Kept>, Condvar)>,
    readers: Mutex<Vec<thread::JoinHandle<()>>>,
    /// Set once the process has ended: its exit code.
    ended: Mutex<Option<Option<i32>>>,
    argv: Vec<String>,
    started: Instant,
    /// The reads waiting for output now.
    reading: Mutex<usize>,
    /// A read returned the end.
    read: AtomicBool,
    /// Told to stop, rather than ending by itself.
    stopped: AtomicBool,
}

/// Retain bounded output long enough to collect the final poll. Running
/// commands are never evicted. Always lock active before accessing completed
/// so a poll cannot miss a session while it moves between them.
pub(super) struct Sessions {
    pub(super) active: Mutex<HashMap<String, Arc<Live>>>,
    completed: Arc<Idle<(String, Arc<Live>)>>,
}

impl Default for Sessions {
    fn default() -> Self {
        Self {
            active: Mutex::default(),
            completed: Idle::new(16, Duration::from_secs(300)),
        }
    }
}

impl LocalShell {
    /// Wait in the background for a session to end, then record how.
    fn watch(
        &self,
        owner: Owner,
        id: String,
        live: Arc<Live>,
        mut hold: Hold,
        script: Option<tempfile::NamedTempFile>,
    ) {
        let (sessions, recording) = (Arc::clone(&self.sessions), Arc::clone(&self.launching));
        thread::spawn(move || {
            loop {
                if lock(&live.ended).is_some() {
                    break;
                }
                let status = lock(&live.child).try_wait();
                match status {
                    Ok(Some(status)) => {
                        *lock(&live.ended) = Some(status);
                        break;
                    }
                    Ok(None) => thread::sleep(Duration::from_millis(50)),
                    Err(_) => {
                        lock(&live.child).stop();
                        *lock(&live.ended) = Some(None);
                        break;
                    }
                }
            }
            drop(script);
            // Shutdown waits for the record, which the last reader of a
            // session's own process may precede.
            let _recording = Running::new(&recording);
            let ended = Ended {
                id: job_id(&owner.conversation, &id),
                code: lock(&live.ended).flatten(),
                timed_out: false,
                stopped: live.stopped.load(Ordering::SeqCst),
                elapsed: live.started.elapsed(),
            };
            // A model that reads the end needs no notice of it.
            let unread = *lock(&live.reading) == 0 && !live.read.load(Ordering::SeqCst);
            let code = ended.code;
            *lock(&live.child) = SessionChild::Exited(code);
            lock(&live.stdin).take();
            live.unread.1.notify_all();
            {
                let mut active = lock(&sessions.active);
                if active.get(&id).is_some_and(|v| Arc::ptr_eq(v, &live)) {
                    active.remove(&id);
                    sessions.completed.put((id.clone(), Arc::clone(&live)));
                }
            }
            if hold.alive() {
                let label = live.argv.last().map_or("command", String::as_str);
                let notice = unread.then(|| Notice::plain(&ended, label));
                finish_job(&owner, &ended, notice);
            }
        });
    }

    fn session(&self, owner: &Owner, id: &str) -> Option<Arc<Live>> {
        let active = lock(&self.sessions.active);
        let live = active.get(id).cloned().or_else(|| {
            self.sessions
                .completed
                .find_map(|(key, live)| (key == id).then(|| Arc::clone(live)))
        })?;
        owner.owns(&live).then_some(live)
    }

    /// A session is a job of `owner`'s conversation, held here.
    fn open_session(
        &self,
        shell: &shell::Command,
        owner: &Owner,
        tty: bool,
    ) -> Result<(Option<String>, Polled), String> {
        permitted(shell)?;
        let _running = self.begin()?;
        let started = Instant::now();
        let kept = || Arc::new((Mutex::new(Kept::new(shell.limit.bytes)), Condvar::new()));
        let (unread, stdout, stderr) = (kept(), kept(), kept());
        let mut readers = Vec::new();

        let (argv, script) = interpreter::startable(&shell.argv).map_err(text)?;
        let (child, stdin) = if tty {
            let (exe, args) = argv.split_first().ok_or("empty command")?;
            let pair = portable_pty::native_pty_system()
                .openpty(portable_pty::PtySize {
                    rows: 30,
                    cols: 120,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(text)?;
            let mut cmd = portable_pty::CommandBuilder::new(exe);
            cmd.args(args);
            cmd.cwd(&shell.cwd);
            let reader = pair.master.try_clone_reader().map_err(text)?;
            let writer = pair.master.take_writer().map_err(text)?;
            // portable-pty enables INHERIT_CURSOR. ConPTY waits for a
            // cursor report before it will start the command.
            #[cfg(windows)]
            let writer = {
                let mut writer = writer;
                writer.write_all(b"\x1b[1;1R").map_err(text)?;
                writer.flush().map_err(text)?;
                writer
            };
            let child = pair.slave.spawn_command(cmd).map_err(text)?;
            readers.push(pump(reader, vec![unread.clone(), stdout.clone()]));
            (
                SessionChild::Terminal {
                    tree: child.process_id().map(Tree::of),
                    child,
                    master: Some(pair.master),
                },
                writer,
            )
        } else {
            let (mut child, tree) = command(&argv, &shell.cwd)
                .and_then(|mut command| {
                    tree::spawn(
                        command
                            .stdin(Stdio::piped())
                            .stdout(Stdio::piped())
                            .stderr(Stdio::piped()),
                    )
                })
                .map_err(text)?;
            if let Some(out) = child.stdout.take() {
                readers.push(pump(out, vec![Arc::clone(&unread), Arc::clone(&stdout)]));
            }
            if let Some(err) = child.stderr.take() {
                readers.push(pump(err, vec![Arc::clone(&unread), Arc::clone(&stderr)]));
            }

            let stdin = child.stdin.take().ok_or("missing stdin")?;
            (
                SessionChild::Pipes(child, tree),
                Box::new(stdin) as Box<dyn Write + Send>,
            )
        };
        let live = Arc::new(Live {
            scope: (owner.engine.workspace().into(), owner.conversation.clone()),
            stdin: Mutex::new(Some(stdin)),
            child: Mutex::new(child),
            unread,
            stdout,
            stderr,
            readers: Mutex::new(readers),
            ended: Mutex::new(None),
            argv: shell.argv.clone(),
            started,
            reading: Mutex::default(),
            read: AtomicBool::default(),
            stopped: AtomicBool::default(),
        });
        let polled = settle(self, &live, started + shell.limit.duration);
        if !polled.running {
            return Ok((None, polled));
        }
        let id = loop {
            // Numbers, as Codex gives its sessions.
            let id = (1_000 + random_number() % 99_000).to_string();
            match owner.engine.job(&job_id(&owner.conversation, &id)) {
                Ok(Some(_)) => continue,
                Ok(None) => {}
                Err(error) => {
                    live.terminate();
                    return Err(text(error));
                }
            }
            let mut sessions = lock(&self.sessions.active);
            if self.stopped() {
                live.terminate();
                return Err("Session cancelled".into());
            }
            if !sessions.contains_key(&id) && !self.sessions.completed.any(|(key, _)| key == &id) {
                sessions.insert(id.clone(), Arc::clone(&live));
                break id;
            }
        };
        let job = job_id(&owner.conversation, &id);
        let pid = lock(&live.child).id();
        let held = hold(owner, &job).and_then(|hold| {
            let job =
                Job::new(job, SESSION).with_detail(json!({"command": shell.argv,"cwd":shell.cwd}));
            start_job(owner, job, pid).map(|()| hold)
        });
        match held {
            Ok(hold) => self.watch(owner.clone(), id.clone(), Arc::clone(&live), hold, script),
            Err(error) => {
                lock(&self.sessions.active).remove(&id);
                let mut child = lock(&live.child);
                child.stop();
                return Err(text(error));
            }
        }
        Ok((Some(id), polled))
    }
}

/// A session's job id: unique to its conversation and session.
pub fn job_id(conversation: &str, session: &str) -> String {
    format!("{conversation}:session:{session}")
}

/// Wait until `live` ends or `until` passes, then take its unread output.
fn settle(shell: &LocalShell, live: &Live, until: Instant) -> Polled {
    loop {
        if shell.stopped() {
            live.terminate();
        }
        let status = lock(&live.child).try_wait();
        if let Ok(Some(status)) = status {
            *lock(&live.ended) = Some(status);
        }
        let ended = *lock(&live.ended);
        if ended.is_some() || Instant::now() >= until {
            if ended.is_some() {
                let drained = Instant::now() + DRAIN;
                for reader in lock(&live.readers).iter() {
                    while !reader.is_finished() && Instant::now() < drained {
                        thread::sleep(Duration::from_millis(5));
                    }
                }
            }
            let taken = lock(&live.unread.0).take();
            return Polled {
                output: taken.text(dropped_marker),
                truncated: taken.dropped > 0,
                code: ended.flatten(),
                running: ended.is_none(),
                elapsed: live.started.elapsed(),
                ran: ended.map(|_| live.ran()),
            };
        }
        let (unread, changed) = &*live.unread;
        let guard = lock(unread);
        let wait = until
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(50));
        drop(changed.wait_timeout(guard, wait));
    }
}

impl Live {
    pub(super) fn terminate(&self) {
        let mut child = lock(&self.child);
        if matches!(child.try_wait(), Ok(None)) {
            self.stopped.store(true, Ordering::SeqCst);
            child.stop();
        }
        self.unread.1.notify_all();
    }
    /// The whole run's streams, for the log.
    fn ran(&self) -> Ran {
        let stdout = lock(&self.stdout.0);
        let stderr = lock(&self.stderr.0);
        Ran {
            argv: self.argv.clone(),
            stdout: stdout.text(dropped_marker),
            stderr: stderr.text(dropped_marker),
            code: lock(&self.ended).flatten(),
            timed_out: false,
            truncated: stdout.dropped > 0 || stderr.dropped > 0,
            elapsed: self.started.elapsed(),
        }
    }
}

impl shell::InteractiveSessions for LocalShell {
    fn open(
        &self,
        shell: &shell::Command,
        owner: &Owner,
    ) -> Result<(Option<String>, Polled), String> {
        if let Some(host) = &self.session_host {
            permitted(shell)?;
            let _running = self.begin()?;
            return host.open(shell, owner);
        }
        self.open_session(shell, owner, false)
    }
    fn open_pty(
        &self,
        shell: &shell::Command,
        owner: &Owner,
    ) -> Result<(Option<String>, Polled), String> {
        if let Some(host) = &self.session_host {
            permitted(shell)?;
            let _running = self.begin()?;
            return host.open_pty(shell, owner);
        }
        self.open_session(shell, owner, true)
    }

    /// A session that has ended is closed after this read.
    fn poll(
        &self,
        owner: &Owner,
        session: &str,
        input: &str,
        wait: Duration,
    ) -> Result<Polled, String> {
        if let Some(host) = &self.session_host {
            return host.poll(owner, session, input, wait);
        }
        let until = Instant::now() + wait;
        let live = self
            .session(owner, session)
            .ok_or_else(|| format!("Unknown process id {session}"))?;
        if self.stopped() {
            live.terminate();
            return Err("Session cancelled".into());
        }
        let _reading = Running::new(&live.reading);
        if !input.is_empty() {
            let mut stdin = lock(&live.stdin);
            let stdin = stdin.as_mut().ok_or("stdin is closed for this session")?;
            stdin.write_all(input.as_bytes()).map_err(text)?;
            stdin.flush().map_err(text)?;
        }
        let polled = settle(self, &live, until);
        if !polled.running {
            live.read.store(true, Ordering::SeqCst);
            let mut active = lock(&self.sessions.active);
            if active
                .get(session)
                .is_some_and(|other| Arc::ptr_eq(other, &live))
            {
                active.remove(session);
            } else {
                self.sessions
                    .completed
                    .take(|(_, other)| Arc::ptr_eq(other, &live));
            }
        }
        Ok(polled)
    }
}

enum SessionChild {
    Exited(Option<i32>),
    Pipes(Child, Tree),
    Terminal {
        tree: Option<Tree>,
        child: Box<dyn portable_pty::Child + Send + Sync>,
        master: Option<Box<dyn portable_pty::MasterPty + Send>>,
    },
}

impl SessionChild {
    fn id(&self) -> Option<u32> {
        match self {
            Self::Exited(_) => None,
            Self::Pipes(child, _) => Some(child.id()),
            Self::Terminal { child, .. } => child.process_id(),
        }
    }
    fn try_wait(&mut self) -> io::Result<Option<Option<i32>>> {
        match self {
            Self::Exited(code) => Ok(Some(*code)),
            Self::Pipes(child, _) => Ok(child.try_wait()?.map(|s| s.code())),
            Self::Terminal { child, master, .. } => {
                let exit = child.try_wait()?;
                if exit.is_some() {
                    master.take();
                }
                Ok(exit.map(|s| Some(s.exit_code() as i32)))
            }
        }
    }
    fn stop(&mut self) {
        match self {
            Self::Exited(_) => {}
            Self::Pipes(child, tree) => {
                tree.stop(child);
                let _ = child.wait();
            }
            Self::Terminal {
                tree,
                child,
                master,
            } => {
                if let Some(tree) = tree {
                    tree.stop_all();
                }
                let _ = child.kill();
                master.take();
                let _ = child.wait();
            }
        }
    }
}
