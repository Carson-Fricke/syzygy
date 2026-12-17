//! A terminal coding harness backed by the portable conversation runtime.
#![cfg_attr(syzygy_windows_app, windows_subsystem = "windows")]

mod chats;
#[cfg(feature = "desktop")]
mod desktop;
#[cfg(test)]
#[path = "../tests/unit/profiles.rs"]
mod profiles;
mod providers;
#[cfg(test)]
#[path = "../tests/unit/support.rs"]
mod support;
mod terminal;
#[cfg(all(windows, feature = "desktop"))]
mod windows_startup;

use chats::{Chats, tool_output};
use clap::{Args, Parser, Subcommand, builder::PossibleValuesParser};
use providers::Profile;
use runtime::{
    config::{AgentCatalog, ModelProfile},
    contracts::model::{Provider, RequestOptions},
    engine::{
        read::{ControlAction, Event, Fact},
        sources,
    },
    postgres::PostgresLog,
    responses::{AccountStore, ChatGpt, Model},
};
use serde::{Deserialize, Serialize};
use std::{
    error::Error,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};
use syzygy_agent::{Approval, Harness};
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

#[derive(Args, Clone, Default)]
struct ChatOptions {
    /// Ad hoc model. Without a model or catalog, use the first model from `syzygy models`.
    #[arg(long, conflicts_with_all=["agent", "config"])]
    model: Option<String>,
    /// Provider for an ad hoc model (defaults to ChatGPT).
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

/// What every request from the app's coding agent carries besides its
/// tools: its harness's instructions.
fn agent_options(harness: Harness, reasoning_effort: Option<&str>) -> RequestOptions {
    RequestOptions {
        instructions: Some(harness.instructions().into()),
        reasoning_effort: reasoning_effort.map(str::to_owned),
        ..RequestOptions::default()
    }
}

/// Open a provider that can serve every request the agent makes. The
/// harness's tools take the forms the provider supports.
fn open_provider(
    profile: &Profile<'_>,
    reasoning_effort: Option<&str>,
    accounts: &AccountStore,
) -> Result<Arc<dyn Provider>> {
    let provider = providers::open(profile, accounts)?;
    let harness = Harness::for_model(profile.provider, profile.model);
    provider
        .capabilities()
        .check(&agent_options(harness, reasoning_effort))?;
    Ok(provider.into())
}

impl Binding {
    /// The harness the chat's agent works in, chosen by its model.
    fn harness(&self) -> Harness {
        Harness::for_model(&self.provider, &self.model)
    }

    /// What every request in this chat carries besides its tools.
    fn options(&self) -> RequestOptions {
        agent_options(self.harness(), self.reasoning_effort.as_deref())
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
    #[cfg(all(windows, feature = "desktop"))]
    if cfg!(syzygy_windows_app) && std::env::args_os().len() == 1 {
        windows_startup::launch();
        return;
    }
    if let Err(error) = entry(Cli::parse()) {
        eprintln!("Syzygy: {}", printable(&error.to_string()));
        std::process::exit(1);
    }
}

fn auth_error(error: Box<dyn Error + Send + Sync>) -> Box<dyn Error> {
    error
}

fn chatgpt_models(accounts: &AccountStore) -> Result<Vec<Model>> {
    let client = ChatGpt::new()?;
    let session = accounts.session(&client).map_err(auth_error)?;
    Ok(client.models(&session)?)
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
            for model in chatgpt_models(&accounts)? {
                println!(
                    "{}\t{}",
                    printable(&model.slug),
                    printable(&model.display_name)
                );
            }
            Ok(())
        }
        #[cfg(feature = "desktop")]
        Action::Ui { options, chat } => desktop::open(accounts, options, chat, open_chats()?),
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
    for event in chats.events(chat, 0)? {
        show_event(&event)?;
    }
    Ok(())
}

/// Print one recorded event: a message, a call that started, or a stop.
fn show_event(event: &Event) -> Result<()> {
    match &event.fact {
        Fact::CallStarted(call) => println!("Started {}", printable(&call.call_id)),
        Fact::Control(control) if control.action == ControlAction::Stop => println!("Stopped."),
        Fact::Reply(reply) => {
            let label = match (reply.interrupted, reply.stopped) {
                (false, _) => "Assistant",
                (true, true) => "Assistant (stopped)",
                (true, false) => "Assistant (interrupted)",
            };
            let text = printable(reply.text());
            if !text.trim().is_empty() {
                println!("{label}: {text}");
            }
            for call in &reply.calls {
                println!(
                    "Requested {} ({})",
                    printable(&call.name),
                    printable(&call.id)
                );
            }
        }
        Fact::CallResult(result) => println!(
            "Result {}: {}",
            printable(&result.call_id),
            serde_json::to_string(&tool_output(result.message.message.content()))?
        ),
        fact => {
            if let Some(message) = fact.message() {
                let text = printable(message.message.content().text());
                if message.source == sources::OPERATOR {
                    println!("You: {text}");
                } else {
                    println!("Notice: {text}");
                }
            }
        }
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

    /// Look up the account's models only when the default catalog is absent
    /// and the caller didn't select an agent, catalog, or model.
    fn profile(
        &self,
        home: &Path,
        models: impl FnOnce() -> Result<Vec<Model>>,
    ) -> Result<ModelProfile> {
        if let Some(model) = &self.model {
            return Ok(ModelProfile {
                provider: self.provider.clone().unwrap_or_else(|| "chatgpt".into()),
                model: model.clone(),
                reasoning_effort: None,
            });
        }
        if let Some(catalog) = self.catalog(home)? {
            let chosen = self.agent.as_deref().unwrap_or(DEFAULT_AGENT);
            return Ok(catalog.profile(chosen, None)?.clone());
        }
        let model = models()?
            .into_iter()
            .next()
            .ok_or("ChatGPT listed no models for this account. Specify --provider and --model.")?;
        Ok(ModelProfile {
            provider: "chatgpt".into(),
            model: model.slug,
            reasoning_effort: None,
        })
    }

    fn catalog(&self, home: &Path) -> Result<Option<AgentCatalog>> {
        let required = self.config.is_some() || self.agent.is_some();
        let path = self
            .config
            .clone()
            .unwrap_or_else(|| home.join("agents.json"));
        match std::fs::read_to_string(&path) {
            Ok(encoded) => Ok(Some(AgentCatalog::from_json(&encoded, DEFAULT_AGENT)?)),
            Err(e) if !required && e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io::Error::new(
                e.kind(),
                format!("could not read agent catalog {}: {e}", path.display()),
            )
            .into()),
        }
    }

    fn binding(self, accounts: &AccountStore) -> Result<Binding> {
        let path = self.workspace_path()?;
        let profile = self.profile(accounts.directory(), || chatgpt_models(accounts))?;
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
            agent: self.agent,
            connection,
        })
    }
}

/// The chats in the PostgreSQL database `SYZYGY_DATABASE_URL` names.
fn open_chats() -> Result<Chats> {
    let url = std::env::var("SYZYGY_DATABASE_URL").map_err(|_| {
        "set SYZYGY_DATABASE_URL to Syzygy's PostgreSQL database; ./scripts/postgres.ps1 starts one"
    })?;
    connect_chats(&url)
}

fn connect_chats(url: &str) -> Result<Chats> {
    let log = PostgresLog::connect(url)?;
    let files = Arc::new(log.files());
    Ok(Chats::new(Arc::new(log), files)?)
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
            before: None,
            after,
        } => format!(
            "Create {}\n{}",
            path.display(),
            serde_json::json!(after.unwrap_or_default()),
        ),
        Approval::Edit {
            path,
            before: Some(_),
            after: None,
        } => format!("Delete {}", path.display()),
        Approval::Edit {
            path,
            before: Some(before),
            after: Some(after),
        } => format!(
            "Edit {}\n{}",
            path.display(),
            syzygy_harness::diff::unified(&path.display().to_string(), Some(before), Some(after)),
        ),
        Approval::Command { directory, command } => format!(
            "Run in {} with your OS permissions\n{}",
            directory.display(),
            command,
        ),
    }
}
