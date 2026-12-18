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

use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    hash::{BuildHasher, RandomState},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread,
    time::{Duration, Instant},
};

use runtime::{
    contracts::model::{CommandRun, ToolEffect},
    engine::{Engine, Error, Job, JobEnd, JobStart, JobState},
    storage::Hold,
};
use serde_json::json;

/// The job kinds of processes that outlive their call.
pub const BACKGROUND: &str = "shell.background";
pub const SESSION: &str = "shell.session";

/// How long a finished command's output may still arrive from processes it
/// left running with its pipes open.
const DRAIN: Duration = Duration::from_millis(500);

/// How a command line runs: which shell, and how it is invoked.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Shell {
    /// bash, zsh or sh: `<path> -c <line>`, or `-lc` for a login shell.
    Posix(PathBuf),
    /// Windows PowerShell or pwsh: `<path> [-NoProfile] -Command <line>`;
    /// a login shell loads the user's profile.
    PowerShell(PathBuf),
}

impl Shell {
    /// bash: on Windows Git for Windows' bash, never WSL's; elsewhere
    /// `/bin/bash`. `SYZYGY_GIT_BASH` names another.
    pub fn bash() -> io::Result<Self> {
        if let Some(path) = std::env::var_os("SYZYGY_GIT_BASH") {
            return Ok(Self::Posix(path.into()));
        }
        if !cfg!(windows) {
            return Ok(Self::Posix("/bin/bash".into()));
        }
        let mut candidates: Vec<PathBuf> = ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
            .iter()
            .filter_map(std::env::var_os)
            .flat_map(|base| {
                let base = PathBuf::from(base);
                [base.join("Git"), base.join("Programs").join("Git")]
            })
            .map(|git| git.join("bin").join("bash.exe"))
            .collect();
        // git.exe in PATH lives in <git>\cmd or <git>\bin.
        if let Some(path) = std::env::var_os("PATH") {
            for directory in std::env::split_paths(&path) {
                if directory.join("git.exe").is_file()
                    && let Some(git) = directory.parent()
                {
                    candidates.push(git.join("bin").join("bash.exe"));
                }
            }
        }
        candidates
            .into_iter()
            .find(|path| path.is_file())
            .map(Self::Posix)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "Git Bash was not found; install Git for Windows or set SYZYGY_GIT_BASH",
                )
            })
    }

    /// The user's shell as Codex picks it: PowerShell on Windows (pwsh when
    /// installed), and `$SHELL` or bash elsewhere.
    pub fn user() -> Self {
        if cfg!(windows) {
            let pwsh = std::env::var_os("PATH").and_then(|path| {
                std::env::split_paths(&path)
                    .map(|directory| directory.join("pwsh.exe"))
                    .find(|path| path.is_file())
            });
            return Self::PowerShell(pwsh.unwrap_or_else(|| "powershell.exe".into()));
        }
        let shell = std::env::var_os("SHELL").map_or_else(|| "/bin/bash".into(), PathBuf::from);
        Self::Posix(shell)
    }

    /// The shell's name, such as `bash`, `zsh` or `powershell`.
    pub fn name(&self) -> String {
        let (Self::Posix(path) | Self::PowerShell(path)) = self;
        let stem = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        match self {
            Self::PowerShell(_) if stem != "pwsh" => "powershell".into(),
            _ => stem,
        }
    }

    /// The program and arguments that run `line`.
    pub fn argv(&self, line: &str, login: bool) -> Vec<String> {
        match self {
            Self::Posix(path) => vec![
                path.to_string_lossy().into_owned(),
                if login { "-lc" } else { "-c" }.into(),
                line.into(),
            ],
            Self::PowerShell(path) => {
                let mut argv = vec![path.to_string_lossy().into_owned()];
                if !login {
                    argv.push("-NoProfile".into());
                }
                argv.extend(["-Command".into(), line.into()]);
                argv
            }
        }
    }
}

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
#[derive(Clone, Debug, PartialEq)]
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
fn command(argv: &[String], cwd: &Path) -> io::Result<Command> {
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "an empty command"))?;
    let mut command = Command::new(program);
    command.args(args).current_dir(cwd);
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
    Ok(command)
}

/// Stop a process and everything it started.
fn stop(child: &mut Child) {
    let pid = child.id().to_string();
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
    let _ = child.kill();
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
    let started = Instant::now();
    let mut child = command(argv, cwd)?
        .stdin(Stdio::null())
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

/// How a background process ended.
#[derive(Clone, Debug, PartialEq)]
pub struct Ended {
    pub id: String,
    /// The exit code; none when it was stopped first.
    pub code: Option<i32>,
    /// It ran past its limit and was stopped.
    pub timed_out: bool,
    pub elapsed: Duration,
}

/// What a session's poll saw: the output since the last poll, and the exit
/// code once the process has ended.
#[derive(Clone, Debug, PartialEq)]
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
struct Live {
    scope: (String, String),
    child: Mutex<Child>,
    stdin: Mutex<Option<ChildStdin>>,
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
}

/// The processes this host runs past their calls: background shells and
/// sessions. Share one per host process.
#[derive(Clone, Default)]
pub struct LocalShell {
    live: Arc<Mutex<HashMap<String, Arc<Live>>>>,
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

/// Record a process past its call as a started job of `kind`, held here.
fn start_job(
    owner: &Owner,
    id: &str,
    kind: &str,
    argv: &[String],
    pid: u32,
) -> Result<Hold, Error> {
    let hold = hold(owner, id)?;
    let job = Job::new(id, kind).with_detail(json!({"command": argv}));
    owner.engine.submit(&owner.conversation, job)?;
    owner.engine.start_job(JobStart {
        id: id.into(),
        detail: json!({"pid": pid}),
    })?;
    Ok(hold)
}

fn finish_job(owner: &Owner, id: &str, code: Option<i32>, elapsed: Duration) {
    let detail = json!({"exit_code": code, "seconds": elapsed.as_secs_f64()});
    let end = match code {
        Some(0) => JobEnd::succeeded(id, detail),
        Some(code) => JobEnd::failed(id, format!("exited with code {code}")).with_detail(detail),
        None => JobEnd::failed(id, "stopped before it exited").with_detail(detail),
    };
    // A job the log cannot record now is found running without a runner
    // later, and the sweep records it then.
    let _ = owner.engine.finish_job(end);
}

impl LocalShell {
    /// Start `argv` in `cwd` in the background with both streams written
    /// to `output`, as job `id` of `owner`'s conversation, and stop it if it
    /// runs past `limit`. When it ends the job records how, and `ended`
    /// hears of it.
    pub fn background(
        &self,
        owner: Owner,
        id: &str,
        (argv, cwd): (&[String], &Path),
        output: &Path,
        limit: Duration,
        ended: impl FnOnce(Ended) + Send + 'static,
    ) -> Result<(), Error> {
        let file = File::create(output).map_err(|error| Error::Invalid(error.to_string()))?;
        let err = file
            .try_clone()
            .map_err(|error| Error::Invalid(error.to_string()))?;
        let mut held = hold(&owner, id)?;
        let started = Instant::now();
        let mut child = command(argv, cwd)
            .and_then(|mut command| {
                command
                    .stdin(Stdio::null())
                    .stdout(Stdio::from(file))
                    .stderr(Stdio::from(err))
                    .spawn()
            })
            .map_err(|error| Error::Invalid(error.to_string()))?;
        let job = Job::new(id, BACKGROUND)
            .with_detail(json!({"command": argv, "output": output.to_string_lossy()}));
        let recorded = owner.engine.submit(&owner.conversation, job).and_then(|_| {
            owner.engine.start_job(JobStart {
                id: id.into(),
                detail: json!({"pid": child.id()}),
            })
        });
        if let Err(error) = recorded {
            stop(&mut child);
            return Err(error);
        }
        let id = id.to_owned();
        thread::spawn(move || {
            let deadline = started + limit;
            let (code, timed_out) = loop {
                match child.try_wait() {
                    Ok(Some(status)) => break (status.code(), false),
                    Ok(None) if Instant::now() >= deadline => {
                        stop(&mut child);
                        let _ = child.wait();
                        break (None, true);
                    }
                    Ok(None) => thread::sleep(Duration::from_millis(50)),
                    Err(_) => break (None, false),
                }
            };
            let elapsed = started.elapsed();
            if held.alive() {
                finish_job(&owner, &id, code, elapsed);
            }
            drop(held);
            ended(Ended {
                id,
                code,
                timed_out,
                elapsed,
            });
        });
        Ok(())
    }

    /// Start `argv` in `cwd` with its input open, and wait up to `wait` for
    /// it to end. One that is still running stays open as a session under
    /// a new id, and as a job of `owner`'s conversation held here, for
    /// [`LocalShell::poll`] to read and write.
    pub fn exec(
        &self,
        owner: &Owner,
        argv: &[String],
        cwd: &Path,
        wait: Duration,
        limit: usize,
    ) -> io::Result<(Option<String>, Polled)> {
        let started = Instant::now();
        let mut child = command(argv, cwd)?
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let unread = Arc::new((Mutex::new(Kept::new(limit)), Condvar::new()));
        let stdout = Arc::new((Mutex::new(Kept::new(limit)), Condvar::new()));
        let stderr = Arc::new((Mutex::new(Kept::new(limit)), Condvar::new()));
        let mut readers = Vec::new();
        if let Some(out) = child.stdout.take() {
            readers.push(pump(out, vec![Arc::clone(&unread), Arc::clone(&stdout)]));
        }
        if let Some(err) = child.stderr.take() {
            readers.push(pump(err, vec![Arc::clone(&unread), Arc::clone(&stderr)]));
        }
        let live = Arc::new(Live {
            scope: (owner.engine.workspace().into(), owner.conversation.clone()),
            stdin: Mutex::new(child.stdin.take()),
            child: Mutex::new(child),
            unread,
            stdout,
            stderr,
            readers: Mutex::new(readers),
            ended: Mutex::new(None),
            argv: argv.to_vec(),
            started,
        });
        let polled = settle(&live, started + wait);
        if !polled.running {
            return Ok((None, polled));
        }
        let id = loop {
            // Numbers, as Codex gives its sessions.
            let id = (1_000 + random_number() % 99_000).to_string();
            let mut sessions = lock(&self.live);
            if !sessions.contains_key(&id) {
                sessions.insert(id.clone(), Arc::clone(&live));
                break id;
            }
        };
        let pid = lock(&live.child).id();
        match start_job(owner, &job_id(&owner.conversation, &id), SESSION, argv, pid) {
            Ok(hold) => self.watch(owner.clone(), id.clone(), Arc::clone(&live), hold),
            Err(error) => {
                lock(&self.live).remove(&id);
                let mut child = lock(&live.child);
                stop(&mut child);
                let _ = child.wait();
                return Err(io::Error::other(error.to_string()));
            }
        }
        Ok((Some(id), polled))
    }

    /// Wait in the background for a session to end, then record how.
    fn watch(&self, owner: Owner, id: String, live: Arc<Live>, mut hold: Hold) {
        thread::spawn(move || {
            loop {
                if lock(&live.ended).is_some() {
                    break;
                }
                let status = lock(&live.child).try_wait();
                match status {
                    Ok(Some(status)) => {
                        *lock(&live.ended) = Some(status.code());
                        break;
                    }
                    Ok(None) => thread::sleep(Duration::from_millis(50)),
                    Err(_) => break,
                }
            }
            let code = lock(&live.ended).flatten();
            if hold.alive() {
                finish_job(
                    &owner,
                    &job_id(&owner.conversation, &id),
                    code,
                    live.started.elapsed(),
                );
            }
        });
    }

    /// Write `input` to session `id` and read what it printed by `until`,
    /// or by its end. A session that has ended is closed after this poll.
    pub fn poll(&self, id: &str, input: &str, until: Instant) -> Result<Polled, String> {
        let live = lock(&self.live)
            .get(id)
            .cloned()
            .ok_or_else(|| format!("Unknown process id {id}"))?;
        self.read_session(id, &live, input, until)
    }

    fn read_session(
        &self,
        id: &str,
        live: &Arc<Live>,
        input: &str,
        until: Instant,
    ) -> Result<Polled, String> {
        if !input.is_empty() {
            let mut stdin = lock(&live.stdin);
            let written = stdin
                .as_mut()
                .ok_or_else(|| "stdin is closed for this session".to_owned())
                .and_then(|stdin| {
                    stdin
                        .write_all(input.as_bytes())
                        .and_then(|()| stdin.flush())
                        .map_err(|error| error.to_string())
                });
            written?;
        }
        let polled = settle(live, until);
        if !polled.running {
            lock(&self.live).retain(|key, session| key != id || !Arc::ptr_eq(session, live));
        }
        Ok(polled)
    }

    /// Stop every session this host runs, as when it shuts down.
    pub fn stop_all(&self) {
        let sessions: Vec<_> = lock(&self.live).drain().map(|(_, live)| live).collect();
        for live in sessions {
            stop(&mut lock(&live.child));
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

/// A session's job id: unique to its conversation and session.
fn job_id(conversation: &str, session: &str) -> String {
    format!("{conversation}:session:{session}")
}

/// Wait until `live` ends or `until` passes, then take its unread output.
fn settle(live: &Live, until: Instant) -> Polled {
    loop {
        let status = lock(&live.child).try_wait();
        if let Ok(Some(status)) = status {
            *lock(&live.ended) = Some(status.code());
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

impl crate::shell::Shell for LocalShell {
    fn run(&self, cmd: &crate::shell::Command, limit: crate::shell::Limit) -> crate::shell::Ran {
        if cmd.permissions == runtime::engine::configuration::PermissionMode::ReadOnly {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "read-only"));
        }
        run(&cmd.argv, &cmd.cwd, limit.duration, limit.bytes)
    }
    fn start(&self, cmd: &crate::shell::Command, owner: Owner) -> crate::shell::SessionId {
        if cmd.permissions == runtime::engine::configuration::PermissionMode::ReadOnly {
            return Err("read-only".into());
        }
        let mut session = crate::shell::Session {
            workspace: owner.engine.workspace().into(),
            conversation: owner.conversation.clone(),
            id: String::new(),
            initial: None,
        };
        if let Some(task) = &cmd.background {
            session.id = task.job.clone();
            let ended = task.ended.clone();
            self.background(
                owner,
                &task.job,
                (&cmd.argv, &cmd.cwd),
                &task.output,
                cmd.limit.duration,
                move |end| ended(end),
            )
            .map_err(|e| e.to_string())?;
        } else {
            let (id, first) = self
                .exec(
                    &owner,
                    &cmd.argv,
                    &cmd.cwd,
                    cmd.limit.duration,
                    cmd.limit.bytes,
                )
                .map_err(|e| e.to_string())?;
            session.id = id.unwrap_or_default();
            session.initial = Some(first);
        }
        Ok(session)
    }
    fn poll(
        &self,
        id: crate::shell::SessionId,
        input: Option<&str>,
        wait: Duration,
    ) -> crate::shell::Polled {
        let session = id?;
        let live = lock(&self.live)
            .get(&session.id)
            .filter(|live| live.scope == (session.workspace, session.conversation))
            .cloned()
            .ok_or_else(|| format!("Unknown process id {}", session.id))?;
        self.read_session(
            &session.id,
            &live,
            input.unwrap_or_default(),
            Instant::now() + wait,
        )
    }
    fn stop(&self, id: crate::shell::SessionId) {
        if let Ok(session) = id
            && let Some(live) = lock(&self.live)
                .get(&session.id)
                .filter(|live| live.scope == (session.workspace, session.conversation))
                .cloned()
        {
            let mut child = lock(&live.child);
            if matches!(child.try_wait(), Ok(None)) {
                stop(&mut child)
            }
        }
    }
}
