//! The coding agent the Syzygy app runs. Each model works in the harness it
//! was made for: Claude models in Claude Code's, OpenAI models in Codex's,
//! with that harness's prompt, opening context and native tools. The
//! runtime has no agents or tools of its own; the harness crate holds both
//! harnesses, and this crate picks between them.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use runtime::{
    contracts::model::ToolNamespace,
    engine::{Error, ToolSet},
};
pub use syzygy_harness::{Approval, Approve, process::Processes};
use syzygy_harness::{
    Workspace, claude_code,
    codex::{self, Approvals},
    process::Shell,
};

/// The harness a chat's agent works in.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Harness {
    ClaudeCode,
    Codex,
}

impl Harness {
    /// The harness for `model` served by `provider`: Claude Code's for
    /// Claude models, Codex's for the rest.
    pub fn for_model(provider: &str, model: &str) -> Self {
        let claude = match provider {
            "claude" => true,
            "openrouter" => model.starts_with("anthropic/"),
            _ => model.starts_with("claude") || model.starts_with("anthropic/"),
        };
        if claude {
            Self::ClaudeCode
        } else {
            Self::Codex
        }
    }

    /// How the agent is told to work: the system prompt or first developer
    /// message.
    pub fn instructions(self) -> &'static str {
        match self {
            Self::ClaudeCode => claude_code::INSTRUCTIONS,
            Self::Codex => codex::INSTRUCTIONS,
        }
    }

    /// What a new chat tells the model before its first prompt, as harness
    /// instructions: where it runs, and for Codex what it may do.
    pub fn context(self, workspace: &Path, model: &str) -> Vec<String> {
        let date = chrono::Local::now().format("%Y-%m-%d").to_string();
        match self {
            Self::ClaudeCode => {
                let platform = match std::env::consts::OS {
                    "windows" => "win32",
                    "macos" => "darwin",
                    other => other,
                };
                vec![claude_code::environment(&claude_code::Environment {
                    cwd: workspace,
                    git: workspace.ancestors().any(|dir| dir.join(".git").exists()),
                    platform,
                    os: std::env::consts::OS,
                    model: Some(model),
                    date: &date,
                })]
            }
            Self::Codex => {
                let timezone =
                    iana_time_zone::get_timezone().unwrap_or_else(|_| "Etc/UTC".to_owned());
                vec![
                    codex::permissions(Approvals::Ask),
                    codex::environment_context(&codex::Environment {
                        cwd: workspace,
                        shell: &Shell::user().name(),
                        date: &date,
                        timezone: &timezone,
                    }),
                ]
            }
        }
    }

    /// The chat's tools, offered at the top level as the harness offers
    /// them.
    pub fn tools(self, chat: Chat) -> Result<ToolSet, Error> {
        let workspace =
            Workspace::new(&chat.workspace).map_err(|error| Error::Invalid(error.to_string()))?;
        match self {
            Self::ClaudeCode => claude_code::tools(claude_code::Setup {
                workspace,
                tasks: chat.tasks,
                processes: chat.processes,
                approve: chat.approve,
            }),
            Self::Codex => codex::tools(codex::Setup {
                workspace,
                shell: Shell::user(),
                processes: chat.processes,
                approve: chat.approve,
                custom_tools: chat.custom_tools,
            }),
        }
    }
}

impl Harness {
    /// The harness's tools as a model is offered them, as a provider with
    /// free-form tools takes them.
    pub fn advertised(self) -> Vec<ToolNamespace> {
        let anywhere = std::env::temp_dir();
        let chat = Chat {
            workspace: anywhere.clone(),
            tasks: anywhere,
            processes: Processes::default(),
            approve: Arc::new(|_: Approval<'_>| Ok(false)),
            custom_tools: true,
        };
        self.tools(chat)
            .map(|tools| tools.advertised())
            .unwrap_or_default()
    }
}

/// What a chat's tools work with.
pub struct Chat {
    /// The chat's workspace directory.
    pub workspace: PathBuf,
    /// Where detached commands write their output.
    pub tasks: PathBuf,
    /// The processes this host runs past their calls, shared by its chats.
    pub processes: Processes,
    /// Who approves each edit and command.
    pub approve: Arc<dyn Approve>,
    /// Whether the provider takes free-form tools.
    pub custom_tools: bool,
}
