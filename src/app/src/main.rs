//! A terminal coding harness backed by the portable conversation runtime.

mod chats;
#[cfg(feature = "desktop")]
mod desktop;
mod providers;
#[cfg(test)]
#[path = "../tests/unit/support.rs"]
mod support;
mod terminal;

use chats::{Chats, tool_output};
use clap::{Args, Parser, Subcommand, builder::PossibleValuesParser};
use providers::Profile;
use runtime::{
    config::{AgentCatalog, ModelProfile},
    contracts::model::{Provider, RequestOptions},
    engine::{StoredMessage, kinds, sources},
    postgres::PostgresLog,
    responses::{AccountStore, ChatGpt},
    storage::Entry,
};
use serde::{Deserialize, Serialize};
use std::{error::Error, io, path::PathBuf, sync::Arc};
use syzygy_agent::workspace::Approval;
use uuid::Uuid;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// The catalog agent a chat runs when none is named. Its profile also serves
/// any agent the catalog does not map.
const DEFAULT_AGENT: &str = "primary";

#[derive(Parser)]
#[command(
    version,
    about = "Local coding conversations with agent-selected providers and a durable history"
)]
struct Cli {
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Sign in with a ChatGPT subscription on this computer.
    Login,
    /// Forget the local authorization grant. Chat history is retained.
    Logout,
    /// List models available to this ChatGPT account.
    Models,
    /// Start a chat in a workspace; omit the prompt for interactive mode.
    Chat {
        #[command(flatten)]
        options: ChatOptions,
        prompt: Option<String>,
    },
    /// Open the native desktop chat for this workspace.
    #[cfg(feature = "desktop")]
    Ui {
        #[command(flatten)]
        options: ChatOptions,
        /// Open a specific saved chat.
        #[arg(long)]
        chat: Option<String>,
    },
    /// Continue an existing chat, including a turn that was cut off.
    Resume {
        chat: String,
        prompt: Option<String>,
    },
    /// List the saved chat IDs and workspaces.
    List,
    /// Show the recorded messages, calls, and results.
    Show { chat: String },
}

#[derive(Args, Clone)]
struct ChatOptions {
    /// Ad hoc model. Defaults to the ChatGPT provider.
    #[arg(long, conflicts_with_all=["agent", "config"])]
    model: Option<String>,
    /// Provider for an ad hoc model. Named agents use their configured provider.
    #[arg(
        long,
        requires = "model",
        conflicts_with_all = ["agent", "config"],
        value_parser = PossibleValuesParser::new(providers::names())
    )]
    provider: Option<String>,
    /// Trusted agent catalog (defaults to agents.json in SYZYGY_HOME).
    #[arg(long)]
    config: Option<PathBuf>,
    /// Agent description in that catalog (defaults to primary).
    #[arg(long)]
    agent: Option<String>,
    #[arg(short, long, default_value = ".")]
    workspace: PathBuf,
}

/// The credential-free settings a chat is bound to when it starts, kept as
/// the chat's attributes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Binding {
    provider: String,
    model: String,
    workspace: PathBuf,
    connection: String,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    agent: Option<String>,
}

/// What every request from the app's coding agent carries besides its tools.
fn agent_options(reasoning_effort: Option<&str>) -> RequestOptions {
    RequestOptions {
        instructions: Some(syzygy_agent::INSTRUCTIONS.into()),
        reasoning_effort: reasoning_effort.map(str::to_owned),
        ..RequestOptions::default()
    }
}

/// Open a provider that can serve every request the agent makes.
fn open_provider(
    profile: &Profile<'_>,
    reasoning_effort: Option<&str>,
    accounts: &AccountStore,
) -> Result<Arc<dyn Provider>> {
    let provider = providers::open(profile, accounts)?;
    let options = RequestOptions {
        tools: syzygy_agent::advertised(),
        ..agent_options(reasoning_effort)
    };
    provider.capabilities().check(&options)?;
    Ok(provider.into())
}

impl Binding {
    /// What every request in this chat carries besides its tools.
    fn options(&self) -> RequestOptions {
        agent_options(self.reasoning_effort.as_deref())
    }

    /// The name the engine files this chat's replies under, so their native
    /// replay evidence goes back only to the provider and model that made it.
    fn profile(&self) -> String {
        format!("{}:{}", self.provider, self.model)
    }

    /// Open this chat's provider, still signed in as the account or key it was bound to.
    fn open(&self, accounts: &AccountStore) -> Result<Arc<dyn Provider>> {
        let profile = Profile {
            provider: &self.provider,
            model: &self.model,
        };
        let provider = open_provider(&profile, self.reasoning_effort.as_deref(), accounts)?;
        if provider.connection() != self.connection {
            let name = &self.provider;
            return Err(format!("this chat belongs to a different {name} account or key").into());
        }
        Ok(provider)
    }
}

fn main() {
    if let Err(error) = entry(Cli::parse()) {
        eprintln!("Syzygy: {}", printable(&error.to_string()));
        std::process::exit(1);
    }
}

fn auth_error(error: Box<dyn Error + Send + Sync>) -> Box<dyn Error> {
    error
}

fn entry(cli: Cli) -> Result<()> {
    let accounts = AccountStore::default_location()?;
    match cli.command {
        Action::Login => {
            accounts
                .sign_in(&ChatGpt::new()?, |url| {
                    eprintln!("Open this link in your browser to sign in:\n{url}");
                    Ok(())
                })
                .map_err(auth_error)?;
            println!("ChatGPT account connected.");
            Ok(())
        }
        Action::Logout => {
            accounts.forget()?;
            println!("Local grant removed.");
            Ok(())
        }
        Action::Models => {
            let client = ChatGpt::new()?;
            for model in client.models(&accounts.session(&client).map_err(auth_error)?)? {
                println!(
                    "{}\t{}",
                    printable(&model.slug),
                    printable(&model.display_name)
                );
            }
            Ok(())
        }
        #[cfg(feature = "desktop")]
        Action::Ui { options, chat } => desktop::open(accounts, options, chat),
        Action::Chat { options, prompt } => {
            let chats = open_chats()?;
            let binding = options.binding(&accounts)?;
            let chat = Uuid::new_v4().to_string();
            chats.create(&chat, &binding)?;
            eprintln!("Chat {chat}");
            terminal::chat_loop(&chats, &accounts, &chat, &binding, prompt)
        }
        Action::Resume { chat, prompt } => {
            let chats = open_chats()?;
            let binding = chats.binding(&chat)?;
            terminal::chat_loop(&chats, &accounts, &chat, &binding, prompt)
        }
        Action::List => {
            for (id, binding) in open_chats()?.list()? {
                println!(
                    "{}\t{}\t{}",
                    printable(&id),
                    printable(&binding.model),
                    printable(&binding.workspace.display().to_string())
                );
            }
            Ok(())
        }
        Action::Show { chat } => show(&open_chats()?, &chat),
    }
}

fn show(chats: &Chats, chat: &str) -> Result<()> {
    chats.binding(chat)?;
    for entry in chats.entries(chat, 0)? {
        show_entry(&entry)?;
    }
    Ok(())
}

/// Print one recorded entry: a message, a call that started, or a stop.
fn show_entry(entry: &Entry) -> Result<()> {
    match entry.kind.as_str() {
        kinds::CALL => {
            let call = entry.body["call_id"].as_str().unwrap_or_default();
            println!("Started {}", printable(call));
        }
        kinds::CONTROL
            if entry
                .metadata
                .get("action")
                .is_some_and(|action| action == "stop") =>
        {
            println!("Stopped.");
        }
        kinds::MESSAGE => {
            let message = StoredMessage::read(entry)?;
            let content = message.message.content();
            let text = printable(content.text());
            if message.outgoing() {
                let label = match (message.interrupted(), message.result("stopped")) {
                    (false, _) => "Assistant",
                    (true, Some(serde_json::Value::Bool(true))) => "Assistant (stopped)",
                    (true, _) => "Assistant (interrupted)",
                };
                if !text.trim().is_empty() {
                    println!("{label}: {text}");
                }
                for request in content.requests() {
                    println!(
                        "Requested {} ({})",
                        printable(request.name()),
                        printable(request.id())
                    );
                }
            } else if let Some(answers) = content.correlation() {
                println!(
                    "Result {}: {}",
                    printable(&answers.request_id),
                    serde_json::to_string(&tool_output(content))?
                );
            } else if message.source == sources::OPERATOR {
                println!("You: {text}");
            } else {
                println!("Notice: {text}");
            }
        }
        _ => {}
    }
    Ok(())
}

impl ChatOptions {
    fn workspace_path(&self) -> Result<PathBuf> {
        let path = self.workspace.canonicalize()?;
        if !path.is_dir() {
            return Err("workspace must be a directory".into());
        }
        Ok(path)
    }

    fn binding(self, accounts: &AccountStore) -> Result<Binding> {
        let path = self.workspace_path()?;
        let Self {
            model,
            provider,
            config,
            agent,
            ..
        } = self;
        let chosen = agent.as_deref().unwrap_or(DEFAULT_AGENT);
        let profile = if let Some(model) = model {
            ModelProfile {
                provider: provider.unwrap_or_else(|| "chatgpt".into()),
                model,
                reasoning_effort: None,
            }
        } else {
            let path = config.unwrap_or_else(|| accounts.directory().join("agents.json"));
            let encoded = std::fs::read_to_string(&path).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("could not read agent catalog {}: {e}", path.display()),
                )
            })?;
            let catalog = AgentCatalog::from_json(&encoded, DEFAULT_AGENT)?;
            catalog.profile(chosen, None)?.clone()
        };
        let selected = Profile {
            provider: &profile.provider,
            model: &profile.model,
        };
        let connection = open_provider(&selected, profile.reasoning_effort.as_deref(), accounts)?
            .connection()
            .to_owned();
        Ok(Binding {
            provider: profile.provider,
            workspace: path,
            model: profile.model,
            reasoning_effort: profile.reasoning_effort,
            agent,
            connection,
        })
    }
}

/// The chats in the PostgreSQL database `SYZYGY_DATABASE_URL` names.
fn open_chats() -> Result<Chats> {
    let url = std::env::var("SYZYGY_DATABASE_URL").map_err(|_| {
        "set SYZYGY_DATABASE_URL to Syzygy's PostgreSQL database; ./scripts/postgres.ps1 starts one"
    })?;
    Ok(Chats::new(Arc::new(PostgresLog::connect(&url)?))?)
}

fn printable(input: &str) -> String {
    let mut text = String::with_capacity(input.len());
    for c in input.chars() {
        if c.is_control() && c != '\n' && c != '\t' {
            text.extend(c.escape_default());
        } else {
            text.push(c);
        }
    }
    text
}

fn approval_preview(action: Approval<'_>) -> String {
    match action {
        Approval::Edit {
            path,
            before,
            after,
        } => format!(
            "Edit {}\nRemove {}\nInsert {}",
            path.display(),
            serde_json::json!(before),
            serde_json::json!(after),
        ),
        Approval::Command {
            directory,
            program,
            args,
        } => format!(
            "Run in {} with your OS permissions\n{} {}",
            directory.display(),
            serde_json::json!(program),
            serde_json::json!(args),
        ),
    }
}
