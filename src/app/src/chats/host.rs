//! The engine's view of the app: the chats running in this process, and the
//! model, tools and approvals each one's turns use.

use super::*;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
};

use runtime::engine::configuration::{Configuration, Registries, Resolution, Resources};
use runtime::{
    contracts::{
        OutputDelta,
        model::Transport,
        session::{SessionMessage, ToolRequest},
    },
    engine::{Conversation, Engine, Error, Host, HostError, Window, read::Event},
};
use syzygy_app_definitions::Operator;
use syzygy_harness::profiles::Local;
use syzygy_local_tools::{Approval, Approve};

use crate::{
    Session,
    catalog::{Home, hooks::HookEvent},
    providers,
};

#[cfg(feature = "desktop")]
impl Chats {
    /// Execute only the exact completion hook reviewed by the operator.
    pub(crate) fn run_approved_hook(
        &self,
        name: &str,
        argv: &[String],
        workspace: &std::path::Path,
    ) -> std::result::Result<(), String> {
        let current = self
            .home
            .hooks(HookEvent::AfterRun)
            .map_err(|e| e.to_string())?;
        if !current.get(name).is_some_and(|h| h.argv == argv) {
            return Err("The definition changed after approval.".to_string());
        }
        let ran = syzygy_local_tools::process::run(
            argv,
            workspace,
            std::time::Duration::from_secs(60),
            4096,
        )
        .map_err(|e| e.to_string())?;
        if ran.timed_out {
            Err("Timed out".into())
        } else if ran.code == Some(0) {
            Ok(())
        } else {
            Err(format!("Exit status {:?}\n{}", ran.code, ran.stderr))
        }
    }
}

/// What a chat's requests can use: its model, tools, skills and delegates.
pub(super) fn registry(
    home: &Home,
    session: &Session,
    approve: Arc<dyn Approve>,
    recorded: Option<&Resolution>,
) -> Result<Registries, Error> {
    scoped_registry(home, session, approve, recorded, None)
}

fn scoped_registry(
    home: &Home,
    session: &Session,
    approve: Arc<dyn Approve>,
    recorded: Option<&Resolution>,
    run: Option<&Run>,
) -> Result<Registries, Error> {
    let Session {
        config,
        facts,
        account,
    } = session;
    let mut registry = Registries::default();
    let workflows = if syzygy_app_definitions::workflows::can_launch(config) {
        home.workflows()
            .map_err(|e| Error::Invalid(e.to_string()))?
    } else {
        Default::default()
    };
    syzygy_app_definitions::workflows::register(&mut registry, &workflows, config);
    providers::add(&mut registry, account, config.model(), recorded)?;
    let browser = home.browser;
    syzygy_harness::profiles::web::register(
        &mut registry,
        facts,
        syzygy_local_tools::approve::gate(facts.permissions, approve.clone()),
        browser,
        providers::search::configured,
    );
    Local {
        tasks: tasks(),
        shell: Arc::new(
            processes()
                .scoped(run.map(|run| run.cancel.clone()))
                .with_session_host(home.session_host.clone()),
        ),
        approve,
    }
    .register_with_sessions(
        &mut registry,
        facts,
        Some(home.directory.join("mcp.json")),
        run.map(|run| run.mcp.clone()).unwrap_or_default(),
    )?;
    home.supply(&mut registry, config, account, facts.permissions)
        .map_err(|error| Error::Invalid(error.to_string()))?;
    Ok(registry)
}

/// Settings are checked without running a tool, so nothing asks.
pub(super) fn unasked() -> Arc<dyn Approve> {
    Arc::new(|_: Approval<'_>| Ok(false))
}

/// Where detached commands write their output.
pub(super) fn tasks() -> PathBuf {
    runtime::workspace::plain(&std::env::temp_dir())
        .join("syzygy")
        .join("tasks")
}

pub(super) struct OpenProvider {
    account: runtime::engine::configuration::Account,
    model: String,
    pub(super) transport: Arc<dyn Transport>,
}

impl OpenProvider {
    pub(super) fn new(session: &Session, transport: Arc<dyn Transport>) -> Self {
        Self {
            account: session.account.clone(),
            model: session.config.model().clone(),
            transport,
        }
    }

    pub(super) fn matches(&self, session: &Session) -> bool {
        self.account == session.account && &self.model == session.config.model()
    }
}

type Prompt = dyn Fn(&str, Approval<'_>) -> std::io::Result<bool> + Send + Sync;

/// What a chat's turns run with while this process drives it.
#[derive(Clone)]
pub(crate) struct Run {
    pub(super) initial: Session,
    // Also owned by CLI runs, which keep the signal live until the last clone drops.
    pub(super) _lifetime: Arc<Mutex<Option<Arc<()>>>>,
    pub(super) cancel: runtime::contracts::model::Cancellation,
    pub(super) mcp: syzygy_local_tools::mcp::Sessions,
    pub(super) provider: Arc<Mutex<OpenProvider>>,
    pub(super) approve: Arc<Prompt>,
    pub(super) output: Arc<dyn Fn(OutputDelta) + Send + Sync>,
    pub(super) observe: Arc<dyn Fn(&Event) + Send + Sync>,
}

impl Run {
    /// A run with the chat's opened `provider` and its harness's tools,
    /// sending streamed output to `output`, asking `approve` before each
    /// edit and command, and showing `observe` every event this process
    /// lands in the chat.
    pub(crate) fn new(
        binding: &Session,
        provider: Arc<dyn Transport>,
        output: impl Fn(OutputDelta) + Send + Sync + 'static,
        approve: impl Fn(&str, Approval<'_>) -> std::io::Result<bool> + Send + Sync + 'static,
        observe: impl Fn(&Event) + Send + Sync + 'static,
    ) -> Result<Self, Error> {
        if provider.connection() != binding.account.fingerprint {
            return Err(Error::Invalid("account mismatch".into()));
        }
        let lifetime = Arc::new(());
        let cancel = runtime::contracts::model::Cancellation::new(&lifetime);
        let check = cancel.clone();
        Ok(Self {
            initial: binding.clone(),
            _lifetime: Arc::new(Mutex::new(Some(lifetime))),
            cancel,
            mcp: Default::default(),
            provider: Arc::new(Mutex::new(OpenProvider::new(binding, provider))),
            approve: Arc::new(move |owner, a| {
                Ok(!check.cancelled() && approve(owner, a)? && !check.cancelled())
            }),
            output: Arc::new(output),
            observe: Arc::new(observe),
        })
    }
}

/// The chats this process is running, by id.
#[derive(Default)]
pub(super) struct Runs(Mutex<HashMap<String, Arc<Run>>>);

impl Runs {
    #[cfg(any(feature = "desktop", test))]
    pub(super) fn cancel(&self, chat: &str) {
        if let Some(run) = self.get(chat) {
            run._lifetime
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
        }
    }

    pub(super) fn get(&self, chat: &str) -> Option<Arc<Run>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(chat)
            .cloned()
    }
}

/// A chat registered as running here until this is dropped.
pub(super) struct Open<'a> {
    runs: &'a Runs,
    chat: &'a str,
    run: Arc<Run>,
}

impl<'a> Open<'a> {
    pub(super) fn new(runs: &'a Runs, chat: &'a str, run: Run) -> Self {
        let run = Arc::new(run);
        runs.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(chat.to_owned(), Arc::clone(&run));
        Self { runs, chat, run }
    }
}

impl Drop for Open<'_> {
    fn drop(&mut self) {
        let mut runs = self.runs.0.lock().unwrap_or_else(PoisonError::into_inner);
        if runs
            .get(self.chat)
            .is_some_and(|run| Arc::ptr_eq(run, &self.run))
        {
            runs.remove(self.chat);
        }
    }
}

/// The engine's view of the app: each running chat's model and tools.
pub(super) struct AppHost {
    pub(super) runs: Arc<Runs>,
    pub(super) home: Home,
}

impl AppHost {
    fn run(&self, conversation: &Conversation) -> Result<Arc<Run>, HostError> {
        self.runs
            .get(&conversation.id)
            .ok_or_else(|| format!("chat {} is not open in this process", conversation.id).into())
    }
}

impl Host for AppHost {
    fn reply_filter(
        &self,
        conversation: &Conversation,
    ) -> Result<Option<runtime::engine::ReplyFilter>, HostError> {
        let filters = super::hooks::Filters::load(&self.home, HookEvent::ModelOutput)?;
        if filters.is_empty() {
            return Ok(None);
        }
        let cancel = self.run(conversation)?.cancel.clone();
        Ok(Some(Box::new(move |text| {
            filters.apply(text, || cancel.cancelled())
        })))
    }

    fn workflow(&self, id: &str) -> Result<Option<Arc<runtime::engine::Definition>>, HostError> {
        Ok(self.home.workflows().map_err(|e| e.to_string())?.remove(id))
    }
    fn resources(
        &self,
        conversation: &Conversation,
        config: Option<&Configuration>,
    ) -> Result<Resources, HostError> {
        let run = self.run(conversation)?;
        let session = config
            .map(Session::of)
            .unwrap_or_else(|| run.initial.clone());
        let provider = {
            let mut opened = run.provider.lock().unwrap_or_else(PoisonError::into_inner);
            if !opened.matches(&session) {
                let next = session
                    .open(&self.home.accounts, &conversation.id)
                    .map_err(|error| error.to_string())?;
                *opened = OpenProvider::new(&session, next);
            }
            opened.transport.clone()
        };
        let recorded = config.map(|c| &c.effective);
        let owner = conversation.id.clone();
        let approve = run.approve.clone();
        let mut registry = scoped_registry(
            &self.home,
            &session,
            Arc::new(move |action: Approval<'_>| approve(&owner, action)),
            recorded,
            Some(run.as_ref()),
        )?;
        if let Some(agent) = runtime::engine::Agent::assignment(conversation) {
            syzygy_app_definitions::workflows::register_messages(
                &mut registry,
                &agent.message_targets,
            )
        }
        let binding = match recorded {
            Some(resolution) => resolution.resolved.binding.clone(),
            None => session.config.resolve(&registry, &Operator)?.binding,
        };
        Ok(Resources {
            actor: "operator".into(),
            registry: Arc::new(registry),
            policy: Arc::new(Operator),
            config: session.config.clone(),
            facts: session.facts.clone(),
            providers: [(
                binding.clone(),
                runtime::engine::Model {
                    profile: session.config.model().clone(),
                    provider,
                    options: runtime::contracts::model::RequestOptions {
                        cancellation: Some(run.cancel.clone()),
                        ..Default::default()
                    },
                },
            )]
            .into(),
        })
    }

    fn legacy_assignment(&self, namespace: Option<&str>, name: &str) -> bool {
        syzygy_harness::presentation::legacy_assignment(namespace, name)
    }

    fn render(&self, message: &SessionMessage, _: Option<&ToolRequest>) -> String {
        render(message)
    }

    fn checkpoint_transcript(&self, engine: &Engine, chat: &str, through: u64) -> Option<PathBuf> {
        let path = tasks().join(format!("history-{}.jsonl", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(tasks()).ok()?;
        let mut options = std::fs::OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut out = options.create_new(true).write(true).open(&path).ok()?;
        for event in engine
            .events(
                chat,
                Window {
                    before: Some(through.saturating_add(1)),
                    ..Default::default()
                },
            )
            .ok()?
        {
            record_message(&mut out, &event, false).ok()?;
        }
        Some(path)
    }

    fn output(&self, conversation: &Conversation, _: &str, delta: &OutputDelta) {
        if let Some(run) = self.runs.get(&conversation.id) {
            (run.output)(delta.clone());
        }
    }
}
