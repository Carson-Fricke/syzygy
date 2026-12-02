//! The interactive terminal chat: prompts, streamed answers and approvals.

use std::{
    io::{self, IsTerminal, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};

use runtime::{
    contracts::{OutputChannel, OutputDelta},
    engine::{StoredMessage, kinds},
    storage::Entry,
};
use syzygy_agent::workspace::Approval;
use uuid::Uuid;

use super::{
    AccountStore, Binding, Result, approval_preview,
    chats::{Chats, Finish, PAUSED, Run, retrying},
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
    fn observe(&self, entry: &Entry) {
        if entry.kind != kinds::MESSAGE {
            return;
        }
        let Some(retry) = StoredMessage::read(entry).ok().as_ref().and_then(retrying) else {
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
    fn run(self: &Arc<Self>, binding: &Binding, accounts: &AccountStore) -> Result<Run> {
        let provider = binding.open(accounts)?;
        let (output, approve, observe) = (Arc::clone(self), Arc::clone(self), Arc::clone(self));
        Ok(Run::new(
            binding,
            provider,
            move |delta| output.output(delta),
            move |action: Approval<'_>| approve.approve(action),
            move |entry: &Entry| observe.observe(entry),
        ))
    }
}

pub(super) fn chat_loop(
    chats: &Chats,
    accounts: &AccountStore,
    chat: &str,
    binding: &Binding,
    mut prompt: Option<String>,
) -> Result<()> {
    let interactive = prompt.is_none() && io::stdin().is_terminal();
    let terminal = Arc::new(Terminal::default());
    if prompt.is_none()
        && let Some(reason) = chats.blocked(chat)?
    {
        let reason = blocked(&reason);
        if !interactive {
            return Err(reason.into());
        }
        eprintln!("Syzygy: {}", printable(&reason));
    }
    loop {
        let input = prompt.take().map(|text| (Uuid::new_v4().to_string(), text));
        if input.is_some() || chats.resumable(chat)? {
            let run = terminal.run(binding, accounts)?;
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
                Finish::Paused => return Err(PAUSED.into()),
                Finish::Blocked(reason) => Some(blocked(&reason)),
                Finish::Failed(reason) => Some(reason),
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
        let mut text = String::new();
        if io::stdin().read_line(&mut text)? == 0 || text.trim() == "/quit" {
            return Ok(());
        }
        if !text.trim().is_empty() {
            prompt = Some(text.trim_end().to_owned());
        }
    }
}

fn blocked(reason: &str) -> String {
    format!("the provider rejected the request: {reason}; send a new message to continue")
}

fn approve(action: Approval<'_>) -> io::Result<bool> {
    if !io::stdin().is_terminal() {
        return Ok(false);
    }
    let preview = approval_preview(action);
    eprint!("{}\nAllow this action? [y/N] ", printable(&preview));
    io::stderr().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}
