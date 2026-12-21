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
    model::{Frame, ProviderError, Support, Transport},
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
            println!("{}\t{}", model.id, model.name);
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
    provider: Arc<dyn Transport>,
    tools: Arc<ToolSet>,
}

impl Host for Sample {
    fn resources(
        &self,
        conversation: &Conversation,
        _: Option<&syzygy_runtime_engine::configuration::Configuration>,
    ) -> Result<syzygy_runtime_engine::configuration::Resources, HostError> {
        let model = Model {
            provider: Arc::new(Printed(Arc::clone(&self.provider))),
            profile: "sample".into(),
            options: RequestOptions {
                instructions: Some(
                    "Use the research tool to read sample trial results when needed.".into(),
                ),
                ..RequestOptions::default()
            },
        };
        let tools = Arc::clone(&self.tools);
        let summary = None;
        use syzygy_runtime_engine::configuration as cfg;
        let binding = cfg::ProviderBinding {
            provider: ("chatgpt").into(),
            account: model.provider.connection().into(),
            model_id: model.provider.model_id().unwrap_or(&model.profile).into(),
        };
        let key = model.profile.clone();
        let mut names = vec![];
        let mut capabilities = vec![];
        for t in tools.registered() {
            if matches!(t.declaration, cfg::Declaration::Freeform { .. }) {
                capabilities.push(if t.operation == syzygy_runtime_engine::Operation::Write {
                    cfg::Capability::WriteFiles
                } else {
                    cfg::Capability::Shell
                });
            } else {
                names.push(t.declaration.name().to_owned());
            }
        }
        let effort = model.options.reasoning_effort.clone().unwrap_or_default();
        let config = Arc::new(cfg::AgentSpec {
            name: conversation.id.clone(),
            description: String::new(),
            input: cfg::InputKind::Conversation,
            contract: Default::default(),
            completion: None,
            metadata: Default::default(),
            model: cfg::ModelSetting::Fixed {
                model: key.clone(),
                config: cfg::ModelConfig {
                    provider: cfg::ProviderPick::Named(binding.provider.clone()).into(),
                    harness: cfg::HarnessPick::Plain.into(),
                    reasoning: effort.clone().into(),
                    provider_tools: vec![].into(),
                    ..Default::default()
                },
            },
            instructions: cfg::Instructions::Own(
                model.options.instructions.clone().unwrap_or_default(),
            ),
            application_tools: cfg::Setting::parameter(cfg::ToolSelection::new(names)),
            permissions: cfg::PermissionMode::ReadOnly.into(),
            compaction: if summary.is_some() {
                cfg::Compaction::Summary {
                    threshold: 1.0.into(),
                }
            } else {
                cfg::Compaction::None
            }
            .into(),
            capabilities: cfg::CapabilitySet::new(capabilities).into(),
            skills: cfg::SkillSelection::default().into(),
            delegates: vec![].into(),
            hooks: vec![],
            delegation_budget: 0.into(),
        })
        .default_config();
        let facts = cfg::Facts {
            workspace: Default::default(),
            platform: String::new(),
            shell: String::new(),
            timezone: String::new(),
            date: Default::default(),
            git: false,
            permissions: cfg::PermissionMode::ReadOnly,
        };
        syzygy_plain::resources(
            conversation.id.clone(),
            config,
            facts,
            tools,
            vec![syzygy_plain::Grant {
                binding,
                key,
                model,
                summary,
                reasoning: if effort.is_empty() {
                    vec![]
                } else {
                    vec![effort]
                },
            }],
        )
    }
}

/// The provider, printing its streamed text.
struct Printed(Arc<dyn Transport>);

impl Transport for Printed {
    fn model_id(&self) -> Option<&str> {
        self.0.model_id()
    }
    fn wire(&self) -> syzygy_runtime_contracts::model::WireKind {
        self.0.wire()
    }

    fn connection(&self) -> &str {
        self.0.connection()
    }

    fn support(&self) -> Support {
        self.0.support()
    }

    fn send(
        &self,
        body: syzygy_runtime_contracts::model::Body,
        account: &syzygy_runtime_contracts::model::Account,
    ) -> Result<syzygy_runtime_contracts::model::EventStream, ProviderError> {
        body.frames(account, |history, options| {
            Ok(Box::new(self.0.request(history, options)?.inspect(
                |frame| {
                    if let Ok(Frame::Delta(delta)) = frame
                        && delta.channel == OutputChannel::Text
                    {
                        print!("{}", delta.text);
                        let _ = io::stdout().flush();
                    }
                },
            )))
        })
    }
}
