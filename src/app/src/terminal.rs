//! The interactive terminal chat: prompts, streamed answers and approvals.

use std::{
    io::{self, IsTerminal, Write},
    sync::{
        Arc, LazyLock, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    time::{Duration, SystemTime},
};

use runtime::{
    contracts::{OutputChannel, OutputDelta},
    engine::read::{Event, Fact},
};
use syzygy_local_tools::Approval;
use uuid::Uuid;

use super::{
    AccountStore, Result, Session, approval_preview,
    chats::{Chats, Finish, Prompt, Run, blocked_message, retrying},
    printable,
};

/// Prints streamed text and retries, and asks before each edit or command.
#[derive(Default)]
struct Terminal {
    printed: AtomicBool,
}

impl Terminal {
    fn end_line(&self) {
        if self.printed.swap(false, Ordering::SeqCst) {
            println!();
        }
    }

    fn output(&self, delta: OutputDelta) {
        if delta.channel == OutputChannel::Text {
            self.printed.store(true, Ordering::SeqCst);
            print!("{}", printable(&delta.text));
            let _ = io::stdout().flush();
        }
    }

    /// Say when a failed model request is retried.
    fn observe(&self, event: &Event) {
        let Fact::Notice(notice) = &event.fact else {
            return;
        };
        let Some(retry) = retrying(notice) else {
            return;
        };
        self.end_line();
        let wait = if retry.later {
            "continuing automatically"
        } else {
            "retrying"
        };
        eprintln!(
            "Syzygy: {}; {wait} in {}s",
            printable(&retry.reason),
            retry.seconds
        );
    }

    fn approve(&self, action: Approval<'_>) -> io::Result<bool> {
        self.end_line();
        approve(action)
    }

    /// A run of the chat's turns in this terminal, with its provider opened
    /// and checked before any work starts.
    fn run(
        self: &Arc<Self>,
        binding: &Session,
        accounts: &AccountStore,
        chat: &str,
    ) -> Result<Run> {
        let provider = binding.open(accounts, chat)?;
        let (output, approve, observe) = (Arc::clone(self), Arc::clone(self), Arc::clone(self));
        Ok(Run::new(
            binding,
            provider,
            move |delta| output.output(delta),
            move |_, action: Approval<'_>| approve.approve(action),
            move |event: &Event| observe.observe(event),
        )?)
    }
}

pub(super) fn chat_loop(
    chats: &Chats,
    accounts: &AccountStore,
    chat: &str,
    binding: &Session,
    mut prompt: Option<String>,
) -> Result<()> {
    let interactive = prompt.is_none() && io::stdin().is_terminal();
    let terminal = Arc::new(Terminal::default());
    if prompt.is_none()
        && let Some(reason) = chats.blocked(chat)?
    {
        let reason = blocked_message(&reason);
        if !interactive {
            return Err(reason.into());
        }
        eprintln!("Syzygy: {}", printable(&reason));
    }
    loop {
        let input = prompt
            .take()
            .map(|text| Prompt::new(Uuid::new_v4().to_string(), text));
        if input.is_some() || chats.resumable(chat)? {
            let run = terminal.run(binding, accounts, chat)?;
            if input.is_none()
                && let Some(at) = chats.continues_at(chat)?
            {
                let wait = at.duration_since(SystemTime::now()).unwrap_or_default();
                let seconds = wait.as_secs_f64().ceil();
                eprintln!("Syzygy: continuing automatically in {seconds}s");
            }
            let finish = chats.drive(chat, run, input);
            terminal.end_line();
            let reason = match finish? {
                Finish::Done => None,
                Finish::Blocked(reason) => Some(blocked_message(&reason)),
            };
            match reason {
                Some(reason) if !interactive => return Err(reason.into()),
                Some(reason) => eprintln!("Syzygy: {}", printable(&reason)),
                None => {}
            }
        }
        if !interactive {
            return Ok(());
        }
        eprint!("You> ");
        io::stderr().flush()?;
        match next(chats, chat)? {
            Next::Line(text) if text.trim() == "/quit" => return Ok(()),
            Next::Line(text) if text.trim().is_empty() => {}
            Next::Line(text) => prompt = Some(text.trim_end().to_owned()),
            Next::Woken => eprintln!("\nSyzygy: continuing with news of a background task"),
            Next::Closed => return Ok(()),
        }
    }
}

/// What ends the wait at the prompt.
enum Next {
    Line(String),
    /// The chat got input nobody typed, such as the end of a background task.
    Woken,
    Closed,
}

fn next(chats: &Chats, chat: &str) -> Result<Next> {
    // Watch first, so nothing that lands during the first check is missed.
    let mut watch = chats.watch()?;
    let mut changed = true;
    loop {
        if changed && chats.wake(chat)? {
            return Ok(Next::Woken);
        }
        match lines().recv_timeout(Duration::from_millis(100)) {
            Ok(line) => return Ok(Next::Line(line)),
            Err(RecvTimeoutError::Disconnected) => return Ok(Next::Closed),
            Err(RecvTimeoutError::Timeout) => {}
        }
        changed = watch
            .wait(Duration::ZERO)?
            .iter()
            .any(|changed| changed.conversation == chat);
    }
}

/// The lines the operator types. One thread reads them, so a prompt can end
/// without one and an approval then gets the next.
fn lines() -> MutexGuard<'static, Receiver<String>> {
    static LINES: LazyLock<Mutex<Receiver<String>>> = LazyLock::new(|| {
        let (send, lines) = mpsc::channel();
        std::thread::spawn(move || {
            loop {
                let mut line = String::new();
                match io::stdin().read_line(&mut line) {
                    Ok(1..) if send.send(line).is_ok() => {}
                    _ => return,
                }
            }
        });
        Mutex::new(lines)
    });
    LINES.lock().unwrap_or_else(PoisonError::into_inner)
}

fn approve(action: Approval<'_>) -> io::Result<bool> {
    if !io::stdin().is_terminal() {
        return Ok(false);
    }
    let preview = approval_preview(action);
    eprint!("{}\nAllow this action? [y/N] ", printable(&preview));
    io::stderr().flush()?;
    let answer = lines().recv().unwrap_or_default();
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}
