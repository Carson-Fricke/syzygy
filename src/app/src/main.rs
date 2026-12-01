//! A terminal coding harness backed by the portable conversation runtime.

#[cfg(feature = "desktop")]
mod desktop;
mod providers;
mod terminal;

use clap::{Args, Parser, Subcommand, builder::PossibleValuesParser};
use providers::Profile;
use runtime::{
    config::{AgentCatalog, ModelProfile},
    contracts::model::{Provider, RequestOptions, ToolOutput},
    conversation::{
        Body, ConversationLog, Event, Incoming, Item, Message, Outgoing, Source, Timeline,
    },
    postgres::PostgresLog,
    responses::{AccountStore, ChatGpt},
};
use serde::{Deserialize, Serialize};
use std::{
    error::Error,
    fs::{File, OpenOptions},
    io,
    path::{Path, PathBuf},
};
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
    /// Continue an existing chat or recover an interrupted turn.
    Resume {
        chat: String,
        prompt: Option<String>,
    },
    /// List the saved chat IDs and workspaces.
    List,
    /// Show the recorded messages, calls, and results.
    Show { chat: String },
    /// Record the verified outcome of an interrupted tool call.
    Resolve {
        chat: String,
        call_id: String,
        #[arg(long)]
        result: String,
    },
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

/// The credential-free settings a chat is bound to when it starts.
#[derive(Serialize, Deserialize)]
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

/// What every request from the app's coding agent carries.
fn agent_options(reasoning_effort: Option<&str>) -> RequestOptions {
    RequestOptions {
        instructions: Some(syzygy_agent::INSTRUCTIONS.into()),
        tools: syzygy_agent::tools(),
        reasoning_effort: reasoning_effort.map(str::to_owned),
        ..RequestOptions::default()
    }
}

/// Open a provider that can serve every request in `options`.
fn open_provider(
    profile: &Profile<'_>,
    options: &RequestOptions,
    accounts: &AccountStore,
) -> Result<Box<dyn Provider>> {
    let provider = providers::open(profile, accounts)?;
    provider.capabilities().check(options)?;
    Ok(provider)
}

impl Binding {
    /// What every request in this chat carries.
    fn options(&self) -> RequestOptions {
        agent_options(self.reasoning_effort.as_deref())
    }

    /// Open this chat's provider, still signed in as the account or key it was bound to.
    fn provider(&self, accounts: &AccountStore) -> Result<Box<dyn Provider>> {
        let profile = Profile {
            provider: &self.provider,
            model: &self.model,
        };
        let provider = open_provider(&profile, &self.options(), accounts)?;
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

fn chat_lock(home: &Path, chat: &str) -> Result<File> {
    let key = runtime::storage::document_identity("chat-", chat);
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(home.join(format!("{key}.lock")))?;
    file.try_lock().map_err(|e| {
        io::Error::other(format!(
            "chat is open in another process or cannot be locked: {e}"
        ))
    })?;
    Ok(file)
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
            let mut timeline = open_timeline()?;
            let binding = options.binding(&accounts)?;
            let chat = Uuid::new_v4().to_string();
            let _lock = chat_lock(accounts.directory(), &chat)?;
            timeline.bind(&chat, &serde_json::to_value(&binding)?)?;
            eprintln!("Chat {chat}");
            terminal::chat_loop(&mut timeline, &accounts, &chat, &binding, prompt)
        }
        Action::Resume { chat, prompt } => {
            let _lock = chat_lock(accounts.directory(), &chat)?;
            let mut timeline = open_timeline()?;
            let binding = load_binding(&timeline, &chat)?;
            terminal::chat_loop(&mut timeline, &accounts, &chat, &binding, prompt)
        }
        Action::List => {
            let timeline = open_timeline()?;
            for id in timeline.chats()? {
                let binding = load_binding(&timeline, &id)?;
                println!(
                    "{id}\t{}\t{}",
                    printable(&binding.model),
                    printable(&binding.workspace.display().to_string())
                );
            }
            Ok(())
        }
        Action::Show { chat } => show(&open_timeline()?, &chat),
        Action::Resolve {
            chat,
            call_id,
            result,
        } => {
            let _lock = chat_lock(accounts.directory(), &chat)?;
            let mut timeline = open_timeline()?;
            timeline.resolve(&chat, &call_id, ToolOutput::Text(result))?;
            println!("Recorded tool outcome. Resume the chat to continue.");
            Ok(())
        }
    }
}

fn show(timeline: &Timeline<PostgresLog>, chat: &str) -> Result<()> {
    load_binding(timeline, chat)?;
    let mut cursor = 0;
    loop {
        let records = timeline.records(chat, cursor, 100)?;
        if records.is_empty() {
            return Ok(());
        }
        for record in records {
            cursor = record.sequence;
            let Item::Message(Message { body, .. }) = record.item else {
                if let Item::Event(Event::Started { call_id }) = record.item {
                    println!("Started {}", printable(&call_id));
                }
                continue;
            };
            match body {
                Body::Incoming(Incoming {
                    source: Source::Operator,
                    text,
                    ..
                }) => println!("You: {}", printable(&text)),
                Body::Incoming(Incoming {
                    source: Source::Tool,
                    text,
                    answers,
                }) => println!(
                    "Result {}: {}",
                    printable(&answers.map(|call| call.request_id).unwrap_or_default()),
                    serde_json::to_string(&text)?
                ),
                Body::Outgoing(Outgoing::Complete(reply)) => {
                    if !reply.text.is_empty() {
                        println!("Assistant: {}", printable(&reply.text));
                    }
                    for call in reply.calls {
                        println!(
                            "Requested {} ({})",
                            printable(&call.name),
                            printable(&call.call_id)
                        );
                    }
                }
                Body::Outgoing(Outgoing::Interrupted { text }) if text.is_empty() => {
                    println!("Stopped.")
                }
                Body::Outgoing(Outgoing::Interrupted { text }) => {
                    println!("Assistant (stopped): {}", printable(&text))
                }
            }
        }
    }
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
        let options = agent_options(profile.reasoning_effort.as_deref());
        let connection = open_provider(&selected, &options, accounts)?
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

/// The chat history in the PostgreSQL database `SYZYGY_DATABASE_URL` names.
fn database() -> Result<PostgresLog> {
    let url = std::env::var("SYZYGY_DATABASE_URL").map_err(|_| {
        "set SYZYGY_DATABASE_URL to Syzygy's PostgreSQL database; ./scripts/postgres.ps1 starts one"
    })?;
    Ok(PostgresLog::connect(&url)?)
}

fn open_timeline() -> Result<Timeline<PostgresLog>> {
    Ok(Timeline::new(database()?))
}

fn load_binding(timeline: &Timeline<impl ConversationLog>, chat: &str) -> Result<Binding> {
    Ok(serde_json::from_value(
        timeline.binding(chat)?.ok_or("unknown chat")?,
    )?)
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
