//! A terminal coding harness backed by the portable conversation runtime.
#![cfg_attr(syzygy_windows_app, windows_subsystem = "windows")]

mod catalog;
mod chats;
#[cfg(feature = "desktop")]
mod desktop;
#[cfg(test)]
#[path = "../tests/unit/profiles.rs"]
mod profiles;
mod providers;
mod sessions;
mod settings;
#[cfg(test)]
#[path = "../tests/unit/support.rs"]
mod support;
mod terminal;
#[cfg(all(windows, feature = "desktop"))]
mod windows_startup;

use catalog::{Agents, Home};
use chats::{Chats, WORKSPACE, display_result, visible_notice};
use clap::{Args, Parser, Subcommand, builder::PossibleValuesParser};
use runtime::engine::configuration::{
    Account, AgentConfig, Configuration, ContextSize, Facts, Field, Speed,
};
use runtime::{
    anthropic,
    contracts::model::{ServedModel, Transport},
    engine::{
        read::{ControlAction, Event, Fact},
        sources,
    },
    postgres::PostgresLog,
    responses::AccountStore,
};
use settings::Edit;
use std::{
    error::Error,
    io::{self, IsTerminal},
    path::PathBuf,
    process::Command,
    sync::Arc,
};
use syzygy_app_definitions::agents::{self, Agent, DEFAULT_AGENT};
use syzygy_local_tools::Approval;
use uuid::Uuid;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Parser)]
#[command(
    version,
    about = "Local coding conversations with agent-selected providers and a durable history"
)]
struct Cli {
    #[command(subcommand)]
    command: Action,
}

#[derive(Args)]
struct AccountOptions {
    #[arg(long, conflicts_with = "target")]
    provider: Option<LoginProvider>,
    #[arg(value_name = "PROVIDER", hide = true)]
    target: Option<LoginProvider>,
}

#[derive(Clone, Copy, clap::ValueEnum, Default)]
enum LoginProvider {
    #[default]
    #[value(name = "chatgpt")]
    ChatGpt,
    Codex,
    // IMPORTANT PRODUCTION CODE - do not modify without explicitly asking the user
    ClaudeSubscription,
    #[value(name = "github-copilot")]
    GithubCopilot,
}

impl AccountOptions {
    fn selected(self) -> LoginProvider {
        self.provider.or(self.target).unwrap_or_default()
    }
}

#[derive(Subcommand)]
enum Action {
    #[command(hide = true)]
    ShellSession,
    /// Sign in with a subscription on this computer.
    Login(AccountOptions),
    /// Disconnect the selected provider locally. Chat history is retained.
    Logout(AccountOptions),
    /// List the models an account or key can use.
    Models {
        #[arg(long, default_value = "chatgpt",
            value_parser=PossibleValuesParser::new(providers::names()))]
        provider: String,
    },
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
    /// Show a chat's settings, or change them for its next message.
    Configure {
        chat: String,
        #[command(flatten)]
        changes: Changes,
    },
}

#[derive(Args, Clone, Default)]
struct ChatOptions {
    /// Ad hoc model. Without a model or catalog, use the first model from `syzygy models`.
    #[arg(long, conflicts_with_all=["agent", "config"])]
    model: Option<String>,
    /// Transport for an ad hoc model (defaults to ChatGPT).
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
    /// Saved or built-in agent such as software-factory (defaults to primary).
    #[arg(long)]
    agent: Option<String>,
    #[arg(short, long, default_value = ".")]
    workspace: PathBuf,
    /// Override the model's default harness.
    #[arg(long)]
    harness: Option<String>,
    /// Local edit and command policy.
    #[arg(long,value_parser=["ask","read-only","accept-edits","autonomous"])]
    permissions: Option<String>,
}

/// Changes to a saved chat. Each stays until it is changed again or reset.
#[derive(Args, Clone, Default)]
struct Changes {
    /// Use a saved agent's definition and settings, as they are now.
    #[arg(long)]
    agent: Option<String>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long,value_parser=PossibleValuesParser::new(providers::names()))]
    provider: Option<String>,
    #[arg(long)]
    reasoning: Option<String>,
    /// Ask for the model's faster service, where it has one.
    #[arg(long,value_parser=["on","off"])]
    fast: Option<String>,
    /// Tokens the conversation may fill, up to the model's limit.
    #[arg(long)]
    context_window: Option<u32>,
    /// A harness name, or "default" for the model's own.
    #[arg(long)]
    harness: Option<String>,
    #[arg(long,value_parser=["ask","accept-edits","autonomous","read-only"])]
    permissions: Option<String>,
    /// Summarize the chat when it no longer fits ("on"), at a share of the
    /// context window ("80%"), or never ("off").
    #[arg(long)]
    compaction: Option<String>,
    /// Return a setting to the agent's own. Can be repeated.
    #[arg(long,value_parser=PossibleValuesParser::new(RESETS.map(|(name, _)| name)))]
    reset: Vec<String>,
}

const RESETS: [(&str, Field); 10] = [
    ("model", Field::Model),
    ("reasoning", Field::Reasoning),
    ("provider", Field::Provider),
    ("harness", Field::Harness),
    ("fast", Field::Speed),
    ("context-window", Field::Context),
    ("permissions", Field::Permissions),
    ("compaction", Field::Compaction),
    ("tools", Field::Capabilities),
    ("provider-tools", Field::ProviderTools),
];

impl Changes {
    fn edits(self, home: &Home) -> Result<Vec<Edit>> {
        let mut edits = vec![];
        if let Some(name) = self.agent {
            let saved = Agents::available(home)?;
            let agent = saved.get(&name)?;
            edits.push(Edit::Agent(Box::new(agent.definition(Some(&name))?)));
        }
        let fields = RESETS
            .iter()
            .filter(|(name, _)| self.reset.iter().any(|r| r == name));
        edits.extend(fields.map(|(_, field)| Edit::Reset(*field)));
        if self.model.is_some() || self.provider.is_some() {
            edits.push(Edit::Model {
                provider: self.provider,
                model: self.model,
            });
        }
        edits.extend(self.reasoning.map(Edit::Reasoning));
        edits.extend(self.fast.map(|fast| {
            Edit::Speed(if fast == "on" {
                Speed::Fast
            } else {
                Speed::Standard
            })
        }));
        let size = self.context_window.map(ContextSize::Tokens);
        edits.extend(size.map(Edit::Context));
        edits.extend(self.harness.map(|id| Edit::Harness(agents::harness(&id))));
        if let Some(mode) = self.permissions {
            edits.push(Edit::Permissions(agents::permission_mode(&mode)?));
        }
        if let Some(when) = self.compaction {
            edits.push(Edit::Compaction(agents::summaries(&when)?));
        }
        Ok(edits)
    }
}

/// A projection of the definition, facts and selected account.
#[derive(Clone, Debug, PartialEq)]
struct Session {
    config: AgentConfig,
    facts: Facts,
    account: Account,
}
impl Session {
    fn of(saved: &Configuration) -> Self {
        let binding = &saved.effective.resolved.binding;
        Self {
            config: saved.config.clone(),
            facts: saved.facts.clone(),
            account: binding.account(),
        }
    }
    /// Open the provider for `chat`, still signed in as the account or key
    /// it was bound to.
    fn open(&self, accounts: &AccountStore, chat: &str) -> Result<Arc<dyn Transport>> {
        providers::open_bound(&self.account, self.config.model(), chat, accounts)
    }
}

/// The agent a definition was saved as, or its model for an ad hoc one.
#[cfg(feature = "desktop")]
fn label(config: &AgentConfig) -> String {
    let saved = config.spec().metadata["label"].as_str();
    saved.unwrap_or(config.model()).into()
}

fn main() {
    // GPUI's topmost DirectComposition layer would cover native browser children.
    // Keep the normal Direct3D renderer and its HWND swapchain.
    #[cfg(all(windows, feature = "desktop"))]
    // SAFETY: Windows, before any application threads or GPUI are started.
    unsafe {
        std::env::set_var("GPUI_DISABLE_DIRECT_COMPOSITION", "1");
    }
    #[cfg(all(windows, feature = "desktop"))]
    if cfg!(syzygy_windows_app) && std::env::args_os().len() == 1 {
        windows_startup::launch();
        chats::processes().shutdown();
        return;
    }
    let outcome = entry(Cli::parse());
    chats::processes().shutdown();
    if let Err(error) = outcome {
        eprintln!("Syzygy: {}", printable(&error.to_string()));
        if error
            .downcast_ref::<runtime::contracts::model::ProviderError>()
            .is_some_and(|e| e.kind == runtime::contracts::model::ErrorKind::Auth)
        {
            eprintln!(
                "For subscription accounts, run `syzygy login --provider <provider>` to reconnect."
            );
        }
        std::process::exit(1);
    }
}

fn auth_error(error: Box<dyn Error + Send + Sync>) -> Box<dyn Error> {
    error
}

fn cli_prompt(prompt: providers::Prompt) -> io::Result<()> {
    match prompt {
        providers::Prompt::OpenUrl(url) => {
            eprintln!("Open this link in your browser:\n{url}");
        }
        providers::Prompt::Notice(text) => eprintln!("{text}"),
    }
    Ok(())
}

// IMPORTANT PRODUCTION CODE - do not modify without explicitly asking the user
fn sign_in_claude_code() -> Result<()> {
    if std::env::var("CLAUDE_CODE_OAUTH_TOKEN")
        .ok()
        .is_some_and(|token| !token.trim().is_empty())
    {
        anthropic::claude_subscription::connect()?;
        println!("Claude Code account connected.");
        return Ok(());
    }
    if anthropic::claude_subscription::connect().is_ok() {
        println!("Claude Code account connected.");
        return Ok(());
    }
    match Command::new("claude").args(["auth", "login"]).status() {
        Ok(status) if status.success() => {
            anthropic::claude_subscription::connect()?;
            println!("Claude Code account connected.");
            return Ok(());
        }
        Ok(_) => return Err("Claude Code sign-in failed".into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("could not start Claude Code: {error}").into()),
    }
    if !io::stdin().is_terminal() {
        return Err(
            "install the Claude Code executable and put `claude` on PATH, or set CLAUDE_CODE_OAUTH_TOKEN"
                .into(),
        );
    }
    anthropic::claude_subscription::sign_in(
        |url| {
            eprintln!("Open this link in your browser to sign in:\n{url}");
            Ok(())
        },
        || {
            eprint!("Paste the code from the page: ");
            io::Write::flush(&mut io::stderr())?;
            let mut line = String::new();
            io::stdin().read_line(&mut line)?;
            Ok(line)
        },
    )?;
    println!("Claude Code account connected.");
    Ok(())
}

fn entry(cli: Cli) -> Result<()> {
    let catalog = match &cli.command {
        Action::Chat { options, .. } => options.config.clone(),
        #[cfg(feature = "desktop")]
        Action::Ui { options, .. } => options.config.clone(),
        _ => None,
    };
    let home = Home::open(catalog)?;
    let accounts = &home.accounts;
    match cli.command {
        Action::ShellSession => sessions::serve(),
        Action::Login(options) => {
            match options.selected() {
                LoginProvider::Codex => {
                    providers::change_connection(
                        "codex",
                        accounts,
                        providers::Connection::Connect(None),
                        cli_prompt,
                    )?;
                    println!("Codex account connected. Use --provider codex.");
                }
                LoginProvider::ChatGpt => {
                    providers::change_connection(
                        "chatgpt",
                        accounts,
                        providers::Connection::Connect(None),
                        cli_prompt,
                    )?;
                    println!("ChatGPT account connected.");
                }
                // IMPORTANT PRODUCTION CODE - do not modify without explicitly asking the user
                LoginProvider::ClaudeSubscription => sign_in_claude_code()?,
                LoginProvider::GithubCopilot => {
                    providers::change_connection(
                        "github-copilot",
                        accounts,
                        providers::Connection::Connect(None),
                        cli_prompt,
                    )?;
                    println!("GitHub Copilot account connected.");
                }
            }
            Ok(())
        }
        Action::Logout(options) => {
            match options.selected() {
                LoginProvider::ChatGpt => providers::change_connection(
                    "chatgpt",
                    accounts,
                    providers::Connection::Disconnect,
                    cli_prompt,
                )?,
                LoginProvider::Codex => providers::change_connection(
                    "codex",
                    accounts,
                    providers::Connection::Disconnect,
                    cli_prompt,
                )?,
                // IMPORTANT PRODUCTION CODE - do not modify without explicitly asking the user
                LoginProvider::ClaudeSubscription => anthropic::claude_subscription::sign_out()?,
                LoginProvider::GithubCopilot => providers::change_connection(
                    "github-copilot",
                    accounts,
                    providers::Connection::Disconnect,
                    cli_prompt,
                )?,
            }
            println!("Provider disconnected locally.");
            Ok(())
        }
        Action::Models { provider } => {
            for model in providers::models(&provider, accounts)? {
                println!("{}\t{}", printable(&model.id), printable(&model.name));
            }
            Ok(())
        }
        #[cfg(feature = "desktop")]
        Action::Ui { options, chat } => {
            let home = desktop::interactive(home);
            let chats = open_chats(&home)?;
            desktop::open(home, options, chat, chats)
        }
        Action::Chat { options, prompt } => {
            let chats = open_chats(&home)?;
            let binding = options.binding(&home)?;
            let chat = Uuid::new_v4().to_string();
            chats.create(&chat, &binding)?;
            eprintln!("Chat {chat}");
            terminal::chat_loop(&chats, &home.accounts, &chat, &binding, prompt)
        }
        Action::Resume { chat, prompt } => {
            let chats = open_chats(&home)?;
            let binding = chats.binding(&chat)?;
            terminal::chat_loop(&chats, &home.accounts, &chat, &binding, prompt)
        }
        Action::List => {
            let (saved, unreadable) = open_chats(&home)?.list()?;
            for (id, binding) in saved {
                println!(
                    "{}\t{}\t{}",
                    printable(&id),
                    printable(binding.config.model()),
                    printable(&binding.facts.workspace.display().to_string())
                );
            }
            if let Some(note) = chats::unreadable(unreadable) {
                eprintln!("{note}.");
            }
            Ok(())
        }
        Action::Show { chat } => show(&open_chats(&home)?, &chat),
        Action::Configure { chat, changes } => {
            let chats = open_chats(&home)?;
            let edits = changes.edits(&home)?;
            if let Some(plan) = settings::plan(&chats, &home, &chat, edits)? {
                let warning = plan.warning(chats.input_tokens(&chat)?);
                plan.save(&chats, &chat)?;
                if let Some(warning) = warning {
                    eprintln!("Syzygy: {warning}");
                }
            }
            let saved = chats.settings(&chat)?;
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &serde_json::json!({"position":saved.position,"settings":saved.config.inspect(),"effective":saved.effective.resolved})
                )?
            );
            Ok(())
        }
    }
}

fn show(chats: &Chats, chat: &str) -> Result<()> {
    chats.binding(chat)?;
    for segment in chats.inherited(chat)? {
        for event in segment {
            show_event(&event)?;
        }
    }
    for event in chats.events(chat, 0)? {
        show_event(&event)?;
    }
    Ok(())
}

/// Print one recorded event: a message, a call that started, or a stop.
fn show_event(event: &Event) -> Result<()> {
    match &event.fact {
        Fact::Notice(notice) if !visible_notice(notice) => {}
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
        Fact::CallResult(result) => {
            println!(
                "Result {}: {}",
                printable(&result.call_id),
                serde_json::to_string(&display_result(&result.message))?
            );
        }
        fact => {
            if let Some(message) = fact.message() {
                let prompt = syzygy_harness::presentation::prompt(message);
                let text = printable(&prompt);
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

    /// The agent the options name, and the name it is saved under. The
    /// account's models are looked up only when there is no catalog and no
    /// agent, catalog or model was named.
    fn agent(
        &self,
        home: &Home,
        models: impl FnOnce() -> Result<Vec<ServedModel>>,
    ) -> Result<(Option<String>, Agent)> {
        let (name, mut agent) = self.selected_agent(home, models)?;
        home.apply_defaults(name.as_deref(), &mut agent)?;
        Ok((name, agent))
    }

    fn selected_agent(
        &self,
        home: &Home,
        models: impl FnOnce() -> Result<Vec<ServedModel>>,
    ) -> Result<(Option<String>, Agent)> {
        if let Some(model) = &self.model {
            let provider = self.provider.as_deref().unwrap_or("chatgpt");
            return Ok((None, Agent::plain(provider, model)));
        }
        if let Some(saved) = Agents::load(&home.catalog)? {
            let chosen = self.agent.as_deref().unwrap_or(DEFAULT_AGENT);
            return Ok((
                Some(chosen.into()),
                saved.choices(home).get(chosen)?.clone(),
            ));
        }
        if self.config.is_none()
            && let Some(name) = &self.agent
            && let Ok(agent) = Agents::default().choices(home).get(name)
        {
            return Ok((Some(name.clone()), agent.clone()));
        }
        if self.config.is_some() || self.agent.is_some() {
            let missing = io::Error::from(io::ErrorKind::NotFound);
            return Err(catalog::unreadable(&home.catalog, &missing));
        }
        let model = models()?
            .into_iter()
            .next()
            .ok_or("ChatGPT listed no models for this account. Specify --provider and --model.")?;
        Ok((None, Agent::plain("chatgpt", &model.id)))
    }

    /// The definition to run, with the settings the options choose.
    fn choose(&self, name: Option<&str>, agent: &Agent) -> Result<AgentConfig> {
        let mut config = agent.definition(name)?;
        if let Some(mode) = &self.permissions {
            config = config.with_permissions(agents::permission_mode(mode)?)?;
        }
        if let Some(id) = &self.harness {
            config = Edit::Harness(agents::harness(id)).apply(&config, &agent.provider)?;
        }
        Ok(config)
    }

    fn binding(&self, home: &Home) -> Result<Session> {
        let workspace = self.workspace_path()?;
        let (name, agent) =
            self.agent(home, || Ok(providers::models("chatgpt", &home.accounts)?))?;
        Session::new(self.choose(name.as_deref(), &agent)?, workspace, home)
    }
}

impl Session {
    /// A new chat with `config` in `workspace`, at the account its provider
    /// uses now.
    fn new(config: AgentConfig, workspace: PathBuf, home: &Home) -> Result<Self> {
        let provider = settings::provider(&config, "chatgpt")?;
        providers::learn(&provider, config.model(), &home.accounts);
        Ok(Self {
            account: providers::account(&provider, &home.accounts)?,
            facts: syzygy_local_tools::environment::facts(workspace, config.values()?.permissions),
            config,
        })
    }
}

/// The chats in the PostgreSQL database `SYZYGY_DATABASE_URL` names.
fn open_chats(home: &Home) -> Result<Chats> {
    let url = std::env::var("SYZYGY_DATABASE_URL").map_err(|_| {
        "set SYZYGY_DATABASE_URL to Syzygy's PostgreSQL database; ./scripts/postgres.ps1 starts one"
    })?;
    connect_chats(&url, home)
}

fn connect_chats(url: &str, home: &Home) -> Result<Chats> {
    let log = PostgresLog::connect(url)?;
    let files = Arc::new(log.files());
    let mut home = home.clone();
    if home.interactive {
        home.session_host = Some(Arc::new(sessions::Sessions::new(
            url,
            std::env::current_exe()?,
        )));
    }
    Ok(Chats::new(Arc::new(log), files, home)?)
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
            syzygy_local_tools::diff::unified(
                &path.display().to_string(),
                Some(before),
                Some(after)
            ),
        ),
        Approval::Command { directory, command } => format!(
            "Run in {} with your OS permissions\n{}",
            directory.display(),
            command,
        ),
    }
}
