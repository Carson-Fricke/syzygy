//! A desktop command owns its pipes in a separate process. Its only launch
//! request comes through inherited stdin. Later polls use the conversation
//! log, so a replacement desktop needs neither a PID nor a listening port.
use std::{
    io::{BufRead, Write as _},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use runtime::{
    engine::{Engine, Host, Tracked, kinds},
    files::FileLog,
    storage::{Entry, NewEntry, Query, Watch, Write},
};
use syzygy_local_tools::{
    process::{SESSION, session_job_id},
    shell::{self, InteractiveSessions, LocalShell, Owner, Polled},
};
use uuid::Uuid;

type SessionResult<T> = Result<T, Box<dyn std::error::Error>>;
type Opened = Result<(Option<String>, Polled), String>;
type Answer = Result<Polled, String>;
const POLL: &str = "shell.poll";
const ANSWER: &str = "shell.answer";

pub(crate) struct Sessions {
    /// The folder of the conversation log, which each command's process opens.
    chats: PathBuf,
    executable: PathBuf,
}

impl Sessions {
    pub fn new(chats: PathBuf, executable: PathBuf) -> Self {
        Self { chats, executable }
    }

    fn launch(&self, command: &shell::Command, owner: &Owner, tty: bool) -> SessionResult<Opened> {
        let cursor = owner
            .engine
            .log()
            .revision(owner.engine.workspace(), &owner.conversation)?
            .ok_or("Missing shell owner")?
            .position;
        let mut child = Command::new(&self.executable);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            child.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = child
            .arg("shell-session")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let out = child.stdout.take().unwrap();
        let input = child.stdin.take().unwrap();
        thread::spawn(move || {
            let _ = child.wait();
        });
        // Other programs can read process arguments, so the command isn't one.
        let request = (&self.chats, &owner.conversation, command, tty, cursor);
        serde_json::to_writer(input, &request)?;
        let mut line = String::new();
        std::io::BufReader::new(out).read_line(&mut line)?;
        Ok(serde_json::from_str(&line)?)
    }
}

impl InteractiveSessions for Sessions {
    fn open(&self, command: &shell::Command, owner: &Owner) -> Opened {
        self.launch(command, owner, false)
            .map_err(|e| e.to_string())?
    }

    fn open_pty(&self, command: &shell::Command, owner: &Owner) -> Opened {
        self.launch(command, owner, true)
            .map_err(|e| e.to_string())?
    }

    fn poll(&self, owner: &Owner, session: &str, input: &str, wait: Duration) -> Answer {
        poll(owner, session, input, wait).map_err(|e| e.to_string())?
    }
}

fn record(owner: &Owner, entry: NewEntry) -> SessionResult<()> {
    owner.engine.log().append(
        owner.engine.workspace(),
        &[Write {
            conversation: &owner.conversation,
            after: None,
            entries: &[entry],
        }],
    )?;
    Ok(())
}

fn query(owner: &Owner) -> Query<'_> {
    Query::conversation(owner.engine.workspace(), &owner.conversation)
}

// A watch reports every chat. Activity in other chats shouldn't cause a
// session to re-read its inbox or check a hold.
fn wait_for_change(owner: &Owner, watch: &mut dyn Watch, until: Instant) -> SessionResult<()> {
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero()
            || watch.wait(left)?.iter().any(|change| {
                change.workspace == owner.engine.workspace()
                    && change.conversation == owner.conversation
            })
        {
            return Ok(());
        }
    }
}

fn poll(owner: &Owner, session: &str, input: &str, wait: Duration) -> SessionResult<Answer> {
    let engine = &owner.engine;
    let id = session_job_id(&owner.conversation, session);
    let Some(job) = engine
        .job(&id)?
        .filter(|job| job.conversation == owner.conversation && job.job.kind == SESSION)
    else {
        return Ok(Err(format!("Unknown process id {session}")));
    };
    let mut watch = engine.watch()?;
    let request = Uuid::new_v4().to_string();
    let closed = format!("closed:{id}");
    let reply = format!("answer:{request}");
    let ids = [reply.as_str(), closed.as_str()];
    let answers = query(owner).ids(&ids).kinds(&[ANSWER]);
    let guard = format!("session-owner:{id}");
    let deadline = Instant::now() + wait + Duration::from_secs(5);
    let mut sent = false;
    let mut probe = Instant::now();
    loop {
        // Read again after observing the owner go away. It may have committed
        // the terminal answer between the previous read and its exit.
        let gone = if Instant::now() >= probe {
            probe = Instant::now() + Duration::from_secs(2);
            engine.log().hold_in(engine.workspace(), &guard)?.is_some()
        } else {
            false
        };
        let results = engine.log().read(&answers)?;
        if let Some(row) = results
            .iter()
            .find(|r| r.id == reply)
            .or_else(|| results.first())
        {
            if row.id == closed && row.answers.as_deref() != Some(&request) && !input.is_empty() {
                return Ok(Err(format!(
                    "Session {session} already exited. No input was sent."
                )));
            }
            return Ok(serde_json::from_value(row.body.clone())?);
        }
        if gone {
            return Ok(Err(unavailable(session, &engine.job(&id)?.unwrap_or(job))));
        }
        if !sent {
            record(
                owner,
                NewEntry::new(&request, POLL, serde_json::json!((input, wait)))
                    .with("session", &id),
            )?;
            sent = true;
        }
        if Instant::now() >= deadline {
            return Ok(Err("Session poll timed out. Input may have been delivered. Check the session before sending more input.".into()));
        }
        wait_for_change(owner, &mut *watch, deadline.min(probe))?;
    }
}

fn unavailable(session: &str, job: &Tracked) -> String {
    let reason = match &job.end {
        Some(end) if end.ok => "exited with code 0",
        Some(end) => end.failure.as_deref().unwrap_or("failed"),
        None => "lost its owner",
    };
    format!(
        "Session {session} {reason}. No live stdin or retained output is available. Check the workspace before repeating any command."
    )
}

struct ShellHost;
impl Host for ShellHost {}

pub(crate) fn serve() -> SessionResult<()> {
    let (chats, conversation, command, tty, cursor): (PathBuf, String, shell::Command, bool, u64) =
        serde_json::from_reader(std::io::stdin().lock())?;
    let engine = Engine::new(
        Arc::new(FileLog::open(chats, crate::WORKSPACE)?),
        crate::WORKSPACE,
        Arc::new(ShellHost),
        Default::default(),
    )?;
    let owner = Owner {
        engine,
        conversation,
    };
    let shell = LocalShell::default();
    let (sender, inbox) = mpsc::channel();
    let (control, target) = (shell.clone(), owner.clone());
    // Keep receiving Stop even during a blocking open or write_stdin. This
    // process serves just one command and exits with the foreground loop.
    thread::spawn(move || {
        if let Err(error) = listen(&control, &target, cursor, sender) {
            eprintln!("Shell session ended: {error}");
            control.shutdown();
        }
    });
    let result = run(&shell, &owner, &command, tty, inbox, |opened| {
        let mut out = std::io::stdout().lock();
        serde_json::to_writer(&mut out, opened)?;
        writeln!(out)?;
        out.flush()?;
        Ok(())
    });
    shell.shutdown();
    result
}

fn listen(
    shell: &LocalShell,
    owner: &Owner,
    mut cursor: u64,
    sender: mpsc::Sender<Entry>,
) -> SessionResult<()> {
    let engine = &owner.engine;
    let mut watch = engine.watch()?;
    loop {
        let rows = engine.log().read(&query(owner).after(cursor).kinds(&[
            POLL,
            kinds::CONTROL,
            kinds::JOB_FINISHED,
        ]))?;
        for row in rows {
            cursor = row.position;
            if row.kind == kinds::CONTROL {
                use runtime::engine::read::{ControlAction, Event, Fact};
                if let Fact::Control(control) = Event::read(row).fact
                    && matches!(control.action, ControlAction::Cancel | ControlAction::Stop)
                {
                    shell.shutdown();
                }
            } else if sender.send(row).is_err() {
                return Ok(());
            }
        }
        if engine
            .log()
            .revision(engine.workspace(), &owner.conversation)?
            .is_none()
        {
            return Err("Shell owner removed".into());
        }
        wait_for_change(owner, &mut *watch, Instant::now() + Duration::from_secs(2))?;
    }
}

fn run(
    shell: &LocalShell,
    owner: &Owner,
    command: &shell::Command,
    tty: bool,
    inbox: mpsc::Receiver<Entry>,
    ready: impl FnOnce(&Opened) -> SessionResult<()>,
) -> SessionResult<()> {
    let engine = &owner.engine;
    let opened = if tty {
        shell.open_pty(command, owner)
    } else {
        shell.open(command, owner)
    };
    let Ok((Some(session), _)) = &opened else {
        return ready(&opened);
    };
    let id = session_job_id(&owner.conversation, session);
    let mut hold = engine
        .log()
        .hold_in(engine.workspace(), &format!("session-owner:{id}"))?
        .ok_or("Session already served")?;
    // Closing the desktop during the initial wait can break its reply pipe.
    // The job is already committed and still belongs to the conversation.
    if let Err(error) = ready(&opened) {
        eprintln!("Shell launch reply unavailable: {error}");
    }
    let closed = format!("closed:{id}");
    let mut answered = false;
    loop {
        let row = match inbox.recv_timeout(Duration::from_secs(2)) {
            Ok(row) => row,
            Err(mpsc::RecvTimeoutError::Timeout) if hold.alive() => continue,
            Err(_) => return Err("Lost shell session ownership".into()),
        };
        match row.kind.as_str() {
            POLL if !answered && row.metadata.get("session") == Some(&id) => {
                let (input, wait): (String, Duration) = serde_json::from_value(row.body)?;
                let result = shell.poll(owner, session, &input, wait);
                // A desktop may disappear before collecting this reply.
                // Retain terminal output by session, even in that case.
                answered = result.as_ref().is_ok_and(|p| !p.running);
                let key = if answered {
                    closed.clone()
                } else {
                    format!("answer:{}", row.id)
                };
                record(
                    owner,
                    NewEntry::new(key, ANSWER, serde_json::to_value(&result)?).answering(row.id),
                )?;
            }
            kinds::JOB_FINISHED => {
                use runtime::engine::read::{Event, Fact};
                if !matches!(Event::read(row).fact, Fact::JobFinished(end) if end.id == id) {
                    continue;
                }
                if answered {
                    return Ok(());
                }
                let result = shell.poll(owner, session, "", Duration::ZERO);
                record(
                    owner,
                    NewEntry::new(closed, ANSWER, serde_json::to_value(result)?),
                )?;
                return Ok(());
            }
            _ => {}
        }
    }
}
