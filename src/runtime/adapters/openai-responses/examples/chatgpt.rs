//! Interactive local sign-in and one Responses turn with a sample read tool.

use std::{
    error::Error,
    io::{self, Write},
    sync::Arc,
};

use serde_json::{Map, Value, json};
use syzygy_adapter_openai_responses::{
    AccountStore, ChatGpt, RequestOptions, ResponsesProvider, Settings,
};
use syzygy_runtime_contracts::{
    OutputChannel,
    model::{Capabilities, Frame, FrameStream, ModelItem, Provider, ProviderError},
};
use syzygy_runtime_engine::{
    Conversation, Engine, Host, HostError, Model, Operation, ToolContext, ToolOutcome, ToolSet,
    ToolSpec,
};
use syzygy_runtime_storage::{MemoryLog, Metadata};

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

    let provider = ResponsesProvider::new(client, accounts, &model, Settings::default())?;
    let sample = Sample {
        provider: Arc::new(provider),
        tools: Arc::new(research()?),
    };
    let engine = Engine::new(
        Arc::new(MemoryLog::default()),
        "sample",
        Arc::new(sample),
        Default::default(),
    )?;
    engine.create_chat("sample", Metadata::new(), Map::new())?;
    engine.send("sample", "first", &prompt, Value::Null)?;
    engine.turn("sample")?;
    println!();
    Ok(())
}

/// The sample research tool: it reads one sample trial by ID.
fn research() -> Result<ToolSet, Box<dyn Error + Send + Sync>> {
    let mut tools = ToolSet::new("research", "Read sample trial results");
    let spec = ToolSpec {
        name: "read_trial".into(),
        description: "Read one sample trial by ID".into(),
        parameters: json!({
            "type":"object",
            "properties":{"trial":{"type":"string"}},
            "required":["trial"],
            "additionalProperties":false
        }),
        operation: Operation::Read,
        strict: true,
    };
    let read = |_: &ToolContext, arguments: &Map<String, Value>| {
        let output = if arguments["trial"] == "trial-7" {
            json!({"trial":"trial-7", "passed":true})
        } else {
            json!({"error":"unknown sample trial"})
        };
        Ok(ToolOutcome::ok(output.to_string()))
    };
    tools.add(spec, read)?;
    Ok(tools)
}

/// Serves the sample's model and tool, and prints the answer as it streams.
struct Sample {
    provider: Arc<dyn Provider>,
    tools: Arc<ToolSet>,
}

impl Host for Sample {
    fn register(
        &self,
        conversation: &Conversation,
        tools: &ToolSet,
        _: Option<&syzygy_runtime_engine::configuration::AgentConfig>,
    ) -> Result<syzygy_runtime_engine::configuration::Registration, HostError> {
        syzygy_plain::Plain::register(
            conversation,
            Model {
                provider: Arc::new(Printed(Arc::clone(&self.provider))),
                profile: "sample".into(),
                options: RequestOptions {
                    instructions: Some(
                        "Use the research tool to read sample trial results when needed.".into(),
                    ),
                    ..RequestOptions::default()
                },
            },
            tools,
        )
    }

    fn catalog(&self, _: &Conversation) -> Result<Arc<ToolSet>, HostError> {
        Ok(Arc::clone(&self.tools))
    }
}

/// The provider, printing its streamed text.
struct Printed(Arc<dyn Provider>);

impl Provider for Printed {
    fn binding(&self, key: &str) -> syzygy_runtime_contracts::model::ProviderBinding {
        self.0.binding(key)
    }
    fn wire(&self) -> syzygy_runtime_contracts::model::WireKind {
        self.0.wire()
    }

    fn connection(&self) -> &str {
        self.0.connection()
    }

    fn capabilities(&self) -> Capabilities {
        self.0.capabilities()
    }

    fn stream(
        &self,
        history: &[ModelItem],
        options: &RequestOptions,
    ) -> Result<FrameStream, ProviderError> {
        Ok(Box::new(self.0.stream(history, options)?.inspect(
            |frame| {
                if let Ok(Frame::Delta(delta)) = frame
                    && delta.channel == OutputChannel::Text
                {
                    print!("{}", delta.text);
                    let _ = io::stdout().flush();
                }
            },
        )))
    }
}
