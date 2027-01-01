//! Running shell commands for the harness tools: to completion within a
//! time limit, in the background with the output in a file, and as
//! sessions the model reads from and writes to while they run.
//!
//! A process that outlives the call that started it is an engine job,
//! held by the runner in this host process: the runner takes the log's
//! hold on `job:<id>` before it records the job's start, keeps it while
//! the process runs, and records how the process ended. A started job whose
//! hold anyone else can take has lost its runner, as when the host stopped
//! or crashed, so [`LocalShell::sweep`] records it as failed.
//!
//! The end of such a process wakes its conversation, unless it was stopped
//! on purpose or its session's reader already has it.

use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    hash::{BuildHasher, RandomState},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc},
    thread,
    time::{Duration, Instant},
};

use runtime::{
    contracts::model::{CommandRun, ToolEffect},
    engine::{Engine, Error, Job, JobEnd, JobStart, JobState, configuration::PermissionMode},
    storage::Hold,
};
use serde_json::json;

use crate::shell::{self, Background};

mod notice;
mod sessions;
mod socket;

pub use notice::{Notice, report};
use sessions::{Live, Sessions};
pub use sessions::{Polled, SESSION, job_id as session_job_id};

/// The job kinds of processes that outlive their call.
pub const BACKGROUND: &str = "shell.background";

/// How long a finished command's output may still arrive from processes it
/// left running with its pipes open.
const DRAIN: Duration = Duration::from_millis(500);

pub use interpreter::Interpreter;
/// Output kept from one stream: its start and its end when there is more
/// than the limit, with how many bytes between them were dropped.
#[derive(Debug, Default)]
struct Kept {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    half: usize,
    dropped: usize,
}

impl Kept {
    fn new(limit: usize) -> Self {
        Self {
            half: limit / 2,
            ..Self::default()
        }
    }

    fn push(&mut self, mut bytes: &[u8]) {
        let room = self.half.saturating_sub(self.head.len());
        let (head, rest) = bytes.split_at(room.min(bytes.len()));
        self.head.extend_from_slice(head);
        bytes = rest;
        self.tail.extend(bytes);
        let over = self.tail.len().saturating_sub(self.half);
        self.tail.drain(..over);
        self.dropped += over;
    }

    /// The kept text, with `marker(dropped)` where bytes were dropped.
    fn text(&self, marker: impl Fn(usize) -> String) -> String {
        let mut bytes = self.head.clone();
        if self.dropped > 0 {
            bytes.extend_from_slice(marker(self.dropped).as_bytes());
        }
        bytes.extend(self.tail.iter());
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn take(&mut self) -> Self {
        std::mem::replace(self, Self::new(self.half * 2))
    }
}

fn dropped_marker(dropped: usize) -> String {
    format!("\n... [{dropped} bytes dropped] ...\n")
}

/// How a command ran: what it printed and how it ended.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Ran {
    pub argv: Vec<String>,
    pub stdout: String,
    pub stderr: String,
    /// The exit code; none when the command was stopped first.
    pub code: Option<i32>,
    /// It ran out of time and was stopped.
    pub timed_out: bool,
    /// Output beyond the limit was dropped from its middle.
    pub truncated: bool,
    pub elapsed: Duration,
}

impl Ran {
    /// The run as the log records it beside the call.
    pub fn effect(&self) -> ToolEffect {
        ToolEffect::Command(CommandRun {
            command: self.argv.clone(),
            exit_code: self.code,
            stdout: self.stdout.clone(),
            stderr: self.stderr.clone(),
            truncated: self.truncated,
        })
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A command ready to spawn: no window on Windows, and on Unix its own
/// process group, so stopping it stops what it started.
pub(crate) fn command(argv: &[String], cwd: &Path) -> io::Result<Command> {
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "an empty command"))?;
    let mut command = program_command(program, cwd);
    command.args(args);
    Ok(command)
}

pub(crate) fn program_command(program: &str, cwd: &Path) -> Command {
    let mut command = Command::new(program);
    command.current_dir(cwd);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
}

/// Stop a process and everything it started.
pub(crate) fn stop(child: &mut Child) {
    stop_tree(child.id());
    let _ = child.kill();
}
fn stop_tree(pid: u32) {
    let pid = pid.to_string();
    let mut tree = if cfg!(windows) {
        let mut taskkill = Command::new("taskkill");
        taskkill.args(["/T", "/F", "/PID", &pid]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            taskkill.creation_flags(0x0800_0000);
        }
        taskkill
    } else {
        let mut kill = Command::new("kill");
        kill.args(["-KILL", "--", &format!("-{pid}")]);
        kill
    };
    let _ = tree
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Read `source` into each of `sinks` until it ends.
fn pump(
    mut source: impl Read + Send + 'static,
    sinks: Vec<Arc<(Mutex<Kept>, Condvar)>>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut buffer = [0u8; 8192];
        loop {
            match source.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    for sink in &sinks {
                        lock(&sink.0).push(&buffer[..read]);
                        sink.1.notify_all();
                    }
                }
            }
        }
    })
}

/// Run `argv` in `cwd` until it exits or `timeout` passes, keeping up to
/// `limit` bytes of each stream. Standard input is empty.
pub fn run(argv: &[String], cwd: &Path, timeout: Duration, limit: usize) -> io::Result<Ran> {
    run_until(argv, cwd, timeout, limit, Stdio::null(), || false)
}

/// Feed a bounded command through a private pipe, without putting its input
/// in a command line or temporary file. Drain both outputs while writing.
pub fn run_with_input(
    argv: &[String],
    cwd: &Path,
    timeout: Duration,
    limit: usize,
    input: Vec<u8>,
    stopped: impl Fn() -> bool,
) -> io::Result<Ran> {
    let (reader, mut writer) = io::pipe()?;
    let (tx, rx) = mpsc::sync_channel(1);
    thread::Builder::new().spawn(move || {
        let result = writer.write_all(&input);
        drop(writer);
        let _ = tx.send(result);
    })?;
    let ran = run_until(argv, cwd, timeout, limit, reader.into(), stopped)?;
    if ran.code == Some(0) && !ran.timed_out {
        rx.recv_timeout(DRAIN)
            .map_err(|_| io::Error::other("Command did not consume input"))??;
    }
    Ok(ran)
}

pub(crate) fn run_until(
    argv: &[String],
    cwd: &Path,
    timeout: Duration,
    limit: usize,
    input: Stdio,
    stopped: impl Fn() -> bool,
) -> io::Result<Ran> {
    if stopped() {
        return Err(io::Error::other("Command cancelled"));
    }
    let started = Instant::now();
    let (started_as, _script) = interpreter::startable(argv)?;
    let mut child = command(&started_as, cwd)?
        .stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = Arc::new((Mutex::new(Kept::new(limit)), Condvar::new()));
    let stderr = Arc::new((Mutex::new(Kept::new(limit)), Condvar::new()));
    let readers = [
        child
            .stdout
            .take()
            .map(|out| pump(out, vec![Arc::clone(&stdout)])),
        child
            .stderr
            .take()
            .map(|err| pump(err, vec![Arc::clone(&stderr)])),
    ];
    let deadline = started + timeout;
    let (code, timed_out) = loop {
        if let Some(status) = child.try_wait()? {
            break (status.code(), false);
        }
        if stopped() {
            stop(&mut child);
            let _ = child.wait();
            return Err(io::Error::other("Command cancelled"));
        }
        if Instant::now() >= deadline {
            stop(&mut child);
            let _ = child.wait();
            break (None, true);
        }
        thread::sleep(Duration::from_millis(10));
    };
    let drained = Instant::now() + DRAIN;
    for reader in readers.into_iter().flatten() {
        while !reader.is_finished() && Instant::now() < drained {
            thread::sleep(Duration::from_millis(5));
        }
    }
    let stdout = lock(&stdout.0);
    let stderr = lock(&stderr.0);
    Ok(Ran {
        argv: argv.to_vec(),
        stdout: stdout.text(dropped_marker),
        stderr: stderr.text(dropped_marker),
        code,
        timed_out,
        truncated: stdout.dropped > 0 || stderr.dropped > 0,
        elapsed: started.elapsed(),
    })
}

/// The conversation a process that outlives its call belongs to.
#[derive(Clone)]
pub struct Owner {
    pub engine: Engine,
    pub conversation: String,
}

impl Owner {
    /// Whether the process `live` belongs to this conversation.
    fn owns(&self, live: &Live) -> bool {
        live.scope.0 == self.engine.workspace() && live.scope.1 == self.conversation
    }
}

/// How a background process ended.
#[derive(Clone, Debug, PartialEq)]
pub struct Ended {
    pub id: String,
    /// The exit code; none when it was stopped first.
    pub code: Option<i32>,
    /// It ran past its limit and was stopped.
    pub timed_out: bool,
    /// Someone asked for it to stop, or the host is closing.
    pub stopped: bool,
    pub elapsed: Duration,
}

/// Why a background process is over.
enum Exit {
    Ended(Option<i32>),
    TimedOut,
    Stopped,
}

/// The processes this host runs past their calls: background shells and
/// sessions. Share one per host process.
#[derive(Clone, Default)]
pub struct LocalShell {
    cancellation: Option<runtime::contracts::model::Cancellation>,
    closing: Arc<std::sync::atomic::AtomicBool>,
    launching: Arc<Mutex<usize>>,
    sessions: Arc<Sessions>,
    session_host: Option<Arc<dyn shell::InteractiveSessions>>,
    stops: Arc<Mutex<HashMap<JobKey, mpsc::Sender<()>>>>,
}

/// Held through the entire foreground run or until a command has registered
/// its long-lived handle. Shutdown can race with either kind of command.
struct Running<'a>(&'a Mutex<usize>);

impl<'a> Running<'a> {
    fn new(count: &'a Mutex<usize>) -> Self {
        *lock(count) += 1;
        Self(count)
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        *lock(self.0) -= 1;
    }
}

type JobKey = (String, String, String);

fn job_key(owner: &Owner, job: &str) -> JobKey {
    (
        owner.engine.workspace().to_owned(),
        owner.conversation.clone(),
        job.to_owned(),
    )
}

fn stream_lines(mut pipe: impl Read, mut file: File, mut send: Box<dyn FnMut(String) + Send>) {
    let mut buf = [0; 8192];
    let mut line = Vec::new();
    while let Ok(n @ 1..) = pipe.read(&mut buf) {
        let _ = file.write_all(&buf[..n]);
        for &byte in &buf[..n] {
            if byte == b'\n' {
                send(
                    String::from_utf8_lossy(&line)
                        .trim_end_matches('\r')
                        .to_owned(),
                );
                line.clear();
            } else if line.len() < 32768 {
                line.push(byte);
            }
        }
    }
    if !line.is_empty() {
        send(String::from_utf8_lossy(&line).into_owned());
    }
}

/// A fresh id of `length` characters drawn from `alphabet`.
pub fn random_id(length: usize, alphabet: &[u8]) -> String {
    let mut seed = random_number();
    (0..length)
        .map(|_| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            alphabet[(seed >> 33) as usize % alphabet.len()] as char
        })
        .collect()
}

fn random_number() -> u64 {
    RandomState::new().hash_one((Instant::now(), thread::current().id()))
}

/// The hold that makes this host the runner of job `id`.
fn hold(owner: &Owner, id: &str) -> Result<Hold, Error> {
    owner
        .engine
        .log()
        .hold_in(owner.engine.workspace(), &format!("job:{id}"))?
        .ok_or_else(|| Error::Conflict(format!("job {id:?} already has a runner")))
}

/// Record a process past its call as a started job, whose hold is taken.
fn start_job(owner: &Owner, job: Job, pid: Option<u32>) -> Result<(), Error> {
    let id = job.id.clone();
    owner.engine.submit(&owner.conversation, job)?;
    let detail = pid.map_or_else(|| json!({"source":"websocket"}), |pid| json!({"pid":pid}));
    owner.engine.start_job(JobStart { id, detail })?;
    Ok(())
}

/// Record how a job ended and, given a notice, tell its conversation.
fn finish_job(owner: &Owner, ended: &Ended, notice: Option<Notice>) {
    let id = &ended.id;
    let detail = json!({"exit_code": ended.code, "seconds": ended.elapsed.as_secs_f64()});
    let end = match ended.code {
        Some(0) => JobEnd::succeeded(id, detail),
        Some(code) => JobEnd::failed(id, format!("exited with code {code}")).with_detail(detail),
        None => JobEnd::failed(id, "stopped before it exited").with_detail(detail),
    };
    // A job the log cannot record now is found running without a runner
    // later, and the sweep records it then.
    let _ = match notice.and_then(|notice| notice.end(ended).ok()) {
        Some(notice) => owner.engine.finish_job_with(end, &notice),
        None => owner.engine.finish_job(end),
    };
}

impl LocalShell {
    /// Hand interactive commands to a longer-lived owner. Foreground batch
    /// commands and background jobs keep their normal runner.
    pub fn with_session_host(mut self, host: Option<Arc<dyn shell::InteractiveSessions>>) -> Self {
        self.session_host = host;
        self
    }

    pub fn scoped(&self, cancellation: Option<runtime::contracts::model::Cancellation>) -> Self {
        Self {
            cancellation,
            ..self.clone()
        }
    }
    fn begin(&self) -> Result<Running<'_>, String> {
        let running = Running::new(&self.launching);
        if self.stopped() {
            return Err("Command cancelled".into());
        }
        Ok(running)
    }
    fn stopped(&self) -> bool {
        self.closing.load(std::sync::atomic::Ordering::Acquire)
            || self.cancellation.as_ref().is_some_and(|c| c.cancelled())
            || !crate::approve::active()
    }

    /// The app owns the runner. Terminate its jobs before the UI thread exits.
    pub fn shutdown(&self) {
        self.closing
            .store(true, std::sync::atomic::Ordering::Release);
        for live in lock(&self.sessions.active).values() {
            live.terminate();
        }
        for stop in lock(&self.stops).values() {
            let _ = stop.send(());
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while (*lock(&self.launching) != 0 || !lock(&self.stops).is_empty())
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Record as failed every started process job of the workspace whose
    /// runner is gone: no host holds its job. Returns their ids.
    pub fn sweep(engine: &Engine) -> Result<Vec<String>, Error> {
        let mut lost = Vec::new();
        for tracked in engine.jobs(None)? {
            let id = &tracked.job.id;
            if tracked.state != JobState::Running
                || !matches!(tracked.job.kind.as_str(), BACKGROUND | SESSION)
            {
                continue;
            }
            let held = engine
                .log()
                .hold_in(engine.workspace(), &format!("job:{id}"))?;
            if held.is_some()
                && engine
                    .job(id)?
                    .is_some_and(|current| current.state == JobState::Running)
            {
                engine.finish_job(JobEnd::failed(
                    id.clone(),
                    "lost: the host that ran it stopped before it ended",
                ))?;
                lost.push(id.clone());
            }
        }
        Ok(lost)
    }
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn permitted(command: &shell::Command) -> Result<(), String> {
    command_access(command.permissions)
}

pub fn command_access(mode: PermissionMode) -> Result<(), String> {
    if crate::approve::ActionKind::Command.decision(mode) == Some(false) {
        return Err("read-only".into());
    }
    Ok(())
}

impl LocalShell {
    fn supervise(
        &self,
        owner: Owner,
        task: Background,
        mut held: Hold,
        started: Instant,
        work: impl FnOnce(mpsc::Receiver<()>) -> Exit + Send + 'static,
    ) {
        let stops = self.stops.clone();
        let key = job_key(&owner, &task.job);
        let (send, cancel) = mpsc::channel();
        {
            let mut jobs = lock(&stops);
            if self.stopped() {
                let _ = send.send(());
            }
            jobs.insert(key.clone(), send);
        }
        thread::spawn(move || {
            let exit = work(cancel);
            let ended = Ended {
                id: task.job,
                code: match exit {
                    Exit::Ended(code) => code,
                    Exit::TimedOut | Exit::Stopped => None,
                },
                timed_out: matches!(exit, Exit::TimedOut),
                stopped: matches!(exit, Exit::Stopped),
                elapsed: started.elapsed(),
            };
            let notice = (task.ended)(&ended);
            if held.alive() {
                finish_job(&owner, &ended, Some(notice));
            }
            // Shutdown waits for the record, so a closing app keeps it.
            lock(&stops).remove(&key);
        });
    }
}

impl shell::CommandRunner for LocalShell {
    fn cancelled(&self) -> bool {
        self.stopped()
    }
    fn run(&self, command: &shell::Command) -> Result<Ran, String> {
        permitted(command)?;
        let _running = self.begin()?;
        let limit = command.limit;
        run_until(
            &command.argv,
            &command.cwd,
            limit.duration,
            limit.bytes,
            Stdio::null(),
            || self.stopped(),
        )
        .map_err(text)
    }
}

mod background;
pub mod output;

mod interpreter;
