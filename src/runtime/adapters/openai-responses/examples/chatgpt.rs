//! Interactive local sign-in and one Responses turn with a sample read tool.

use std::{
    error::Error,
    io::{self, Write},
};

use serde_json::{Value, json};
use syzygy_adapter_openai_responses::{
    AccountStore, ChatGpt, FunctionTool, RequestOptions, ResponsesProvider, Settings, Tool,
    ToolNamespace,
};
use syzygy_conversation::{MemoryLog, RunOutcome, Timeline, TurnHost};
use syzygy_runtime_contracts::{
    OutputChannel, OutputDelta,
    model::{ToolCall, ToolInput, ToolOutput},
};

fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut args = std::env::args_os().skip(1);
    let usage = "usage: chatgpt ACCOUNT_DIRECTORY (--models | MODEL PROMPT)";
    let directory = args.next().ok_or(usage)?;
    let model = args
        .next()
        .and_then(|arg| arg.into_string().ok())
        .ok_or(usage)?;
    let prompt = args
        .next()
        .map(|arg| arg.into_string().map_err(|_| usage))
        .transpose()?;
    if args.next().is_some() || (model == "--models") == prompt.is_some() {
        return Err(usage.into());
    }
    let accounts = AccountStore::at(directory)?;
    let client = ChatGpt::new()?;
    if accounts.replay_scope().is_err() {
        accounts.sign_in(&client, |url| {
            eprintln!("Continue with ChatGPT in your browser:\n{url}");
            Ok(())
        })?;
    }
    let Some(prompt) = prompt else {
        for model in client.models(&accounts.session(&client)?)? {
            println!("{}\t{}", model.slug, model.display_name);
        }
        return Ok(());
    };

    let options = RequestOptions {
        instructions: Some(
            "Use the research tool to read sample trial results when needed.".into(),
        ),
        tools: vec![ToolNamespace {
            name: "research".into(),
            description: "Read sample trial results".into(),
            tools: vec![Tool::Function(FunctionTool {
                name: "read_trial".into(),
                description: "Read one sample trial by ID".into(),
                strict: true,
                parameters: json!({
                    "type":"object",
                    "properties":{"trial":{"type":"string"}},
                    "required":["trial"],
                    "additionalProperties":false
                }),
            })],
        }],
        ..RequestOptions::default()
    };
    let provider = ResponsesProvider::new(client, accounts, &model, Settings::default())?;
    let mut timeline = Timeline::new(MemoryLog::default());
    timeline.start("sample", "first", &prompt)?;
    match timeline.run("sample", &provider, &options, &mut Sample)? {
        RunOutcome::Complete | RunOutcome::Stopped => {
            println!();
            Ok(())
        }
        RunOutcome::Uncertain { call_id } => {
            Err(format!("tool outcome requires reconciliation: {call_id}").into())
        }
    }
}

/// Prints the answer and serves one sample trial.
struct Sample;

impl TurnHost for Sample {
    fn execute(&mut self, call: &ToolCall) -> Result<ToolOutput, String> {
        let ToolInput::Function { arguments } = &call.input else {
            return Err("unexpected custom tool call".into());
        };
        if call.namespace.as_deref() != Some("research") || call.name != "read_trial" {
            return Err("unexpected tool call".into());
        }
        let arguments: Value =
            serde_json::from_str(arguments).map_err(|error| error.to_string())?;
        let output = if arguments["trial"] == "trial-7" {
            json!({"trial":"trial-7", "passed":true})
        } else {
            json!({"error":"unknown sample trial"})
        };
        Ok(ToolOutput::Text(output.to_string()))
    }

    fn output(&mut self, delta: OutputDelta) {
        if delta.channel == OutputChannel::Text {
            print!("{}", delta.text);
            let _ = io::stdout().flush();
        }
    }
}
