//! The interactive terminal chat: prompts, streamed answers and approvals.

use std::{
    io::{self, IsTerminal, Write},
    path::Path,
    time::Duration,
};

use runtime::{
    contracts::OutputChannel,
    conversation::{OutputDelta, ProviderError, Status, Timeline, ToolCall, ToolOutput, TurnHost},
    postgres::PostgresLog,
};
use syzygy_agent::workspace::{self, Approval};
use uuid::Uuid;

use super::{AccountStore, Binding, Result, approval_preview, printable};

/// Prints streamed text and asks before each edit or command.
struct Terminal<'a> {
    workspace: &'a Path,
    printed: bool,
}

impl Terminal<'_> {
    fn end_line(&mut self) {
        if std::mem::take(&mut self.printed) {
            println!();
        }
    }
}

impl TurnHost for Terminal<'_> {
    fn execute(&mut self, call: &ToolCall) -> std::result::Result<ToolOutput, String> {
        self.end_line();
        workspace::execute(self.workspace, call, &mut approve)
    }

    fn output(&mut self, delta: OutputDelta) {
        if delta.channel == OutputChannel::Text {
            self.printed = true;
            print!("{}", printable(&delta.text));
            let _ = io::stdout().flush();
        }
    }

    fn retrying(&mut self, delay: Duration, error: &ProviderError) {
        self.end_line();
        let seconds = delay.as_secs_f64().ceil();
        eprintln!(
            "Syzygy: {}; retrying in {seconds}s",
            printable(&error.to_string())
        );
    }
}

pub(super) fn chat_loop(
    timeline: &mut Timeline<PostgresLog>,
    accounts: &AccountStore,
    chat: &str,
    binding: &Binding,
    mut prompt: Option<String>,
) -> Result<()> {
    let interactive = prompt.is_none() && io::stdin().is_terminal();
    loop {
        match timeline.status(chat)? {
            Status::Uncertain { call_id } => {
                return Err(format!("Call {call_id:?} has no recorded outcome. Verify what happened, then use syzygy resolve {chat} CALL_ID --result RESULT.").into());
            }
            Status::Runnable => {
                let provider = binding.provider(accounts)?;
                let mut terminal = Terminal {
                    workspace: &binding.workspace,
                    printed: false,
                };
                timeline.run(chat, provider.as_ref(), &binding.options(), &mut terminal)?;
                terminal.end_line();
            }
            Status::Complete | Status::Empty => {
                let text = if let Some(text) = prompt.take() {
                    text
                } else if interactive {
                    eprint!("You> ");
                    io::stderr().flush()?;
                    let mut text = String::new();
                    if io::stdin().read_line(&mut text)? == 0 || text.trim() == "/quit" {
                        return Ok(());
                    }
                    if text.trim().is_empty() {
                        continue;
                    }
                    text.trim_end().to_owned()
                } else {
                    return Ok(());
                };
                timeline.start(chat, &Uuid::new_v4().to_string(), &text)?;
            }
        }
    }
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
