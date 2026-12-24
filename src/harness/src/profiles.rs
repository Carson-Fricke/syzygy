//! Workspace-bound profiles over the shared tool implementations.
//! Sources and capture procedure in tests/fixtures/PROVENANCE.md.
use crate::{Approve, Shell, Workspace, approve, claude_code, codex, process};
use runtime::engine::{AskTool, DelegateTool, Error, Tool, ToolContext, configuration::*};
use serde_json::{Map, Value, json};
use std::{path::PathBuf, sync::Arc};

pub struct Local {
    pub tasks: PathBuf,
    pub shell: Arc<dyn Shell>,
    pub approve: Arc<dyn Approve>,
}

pub use syzygy_plain::Plain;
use syzygy_plain::{block, notice, permission_update, permissions};

fn granted(tools: &[NativeTool], caps: &CapabilitySet) -> Vec<NativeTool> {
    tools
        .iter()
        .filter(|t| caps.contains(t.capability))
        .cloned()
        .collect()
}
struct Claude(Vec<NativeTool>, Workspace);
impl Claude {
    fn catalog(&self, agent: &AgentConfig, mut tools: Vec<NativeTool>) -> Vec<NativeTool> {
        let child = agent.spec().completion.is_some();
        let shell = tools.iter().any(|t| t.capability == Capability::Shell);
        let search = tools.iter().any(|t| t.capability == Capability::Search);
        if child {
            tools.retain(|t| {
                !matches!(
                    t.declaration.name(),
                    "CronList" | "CronCreate" | "CronDelete"
                )
            });
        }
        for (name, cap, include) in [
            ("TaskStop", Capability::Shell, shell),
            ("SendMessage", Capability::Search, child && search),
            ("ListAgents", Capability::Search, child && search),
        ] {
            if include
                && !tools.iter().any(|t| t.declaration.name() == name)
                && let Some(t) = self.0.iter().find(|t| t.declaration.name() == name)
            {
                tools.push(NativeTool {
                    capability: cap,
                    ..t.clone()
                });
            }
        }
        tools
    }
}
impl Profile for Claude {
    fn inline_summary(&self) -> bool {
        true
    }
    fn child_prompt(&self, instructions: &Instructions) -> Option<String> {
        let (Instructions::OnHarness(text) | Instructions::Own(text)) = instructions;
        let base = if text.is_empty() {
            claude_code::instructions(self.1.root())
        } else {
            text.clone()
        };
        Some(format!(
            "{base}\n\n{}",
            include_str!("claude_code/delegate.md")
        ))
    }
    fn summary(&self, model: &ModelFacts) -> Option<runtime::engine::Compaction> {
        let mut summary = syzygy_plain::summary(model);
        summary.instructions = include_str!("claude_code/summary.md").into();
        Some(summary)
    }
    fn id(&self) -> String {
        "claude-code".into()
    }
    fn version(&self) -> &str {
        "2.1.347"
    }
    fn variant(&self, _: &ModelFacts) -> String {
        "tools".into()
    }
    fn needs(&self, _: &Variant) -> WireNeeds {
        WireNeeds {
            context_management: true,
            ..Default::default()
        }
    }
    fn prompt(&self, _: &Variant) -> Option<Block> {
        Some(block(
            Role::BasePrompt,
            claude_code::instructions(self.1.root()),
        ))
    }
    fn skill_tool(
        &self,
        agent: &AgentConfig,
        selected: &std::collections::BTreeMap<String, String>,
    ) -> Option<(String, RegisteredTool)> {
        claude_code::project::skills(
            &self.1,
            selected,
            agent.spec().metadata.get("builtin_delegates").is_some(),
        )
    }
    fn tools_for(
        &self,
        agent: &AgentConfig,
        v: &Variant,
        c: &CapabilitySet,
        support: &Support,
    ) -> Vec<NativeTool> {
        self.catalog(agent, self.tools(v, c, support))
    }
    fn prepare_history(
        &self,
        history: &mut Vec<runtime::contracts::model::ModelItem>,
        checkpoint: Option<&runtime::engine::CompactionCheckpoint>,
    ) {
        use runtime::contracts::model::ModelItem;
        let mut silent = 0;
        let mut i = 0;
        while i < history.len() {
            if let ModelItem::Assistant { reply, results } = &mut history[i] {
                for call in &reply.calls {
                    if call.namespace.is_none()
                        && matches!(call.name.as_str(), "NotebookEdit" | "ScheduleWakeup")
                        && let Some(result) = results
                            .iter_mut()
                            .find(|r| r.call_id == call.call_id && r.output.error)
                    {
                        result.output = runtime::contracts::model::ToolOutput::text(format!(
                            "<tool_use_error>Error: No such tool available: {0}. {0} is disabled for this session, in subagents as well as here.</tool_use_error>",call.name
                        )).failed();
                    }
                }
            }
            match &history[i] {
                ModelItem::Assistant { reply, results }
                    if reply.id.starts_with("checkpoint:")
                        && reply.replay.is_null()
                        && results.is_empty() =>
                {
                    let text = reply.text.trim();
                    let summary = text
                        .strip_prefix("<summary>")
                        .and_then(|t| t.strip_suffix("</summary>"))
                        .unwrap_or(text)
                        .trim();
                    let tools=checkpoint.filter(|c|!c.tools_used.is_empty()).map(|c|format!(
                        "<system-reminder>\n<tools-used-before-summary>{}</tools-used-before-summary>\n</system-reminder>\n",c.tools_used.join(", ")
                    )).unwrap_or_default();
                    let reference=checkpoint.and_then(|c|c.transcript.as_ref()).filter(|p|p.is_file()).map(|p|format!(
                        "If you need specific details from before compaction (like exact code snippets, error messages, or content you generated), read the full transcript at: {}\n",p.display()
                    )).unwrap_or_default();
                    let retained = if checkpoint.is_some_and(|c| !c.retained.is_empty()) {
                        "\n\nThe messages after this summary are the most recent messages from before compaction, kept verbatim. The summary was written without seeing them, so something it says has not happened yet may already have happened in them."
                    } else {
                        ""
                    };
                    history[i] = ModelItem::user(format!(
                        "This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation.\n\n{tools}Summary:\n{summary}\n\n{reference}Continue the conversation from where it left off without asking the user any further questions. Resume directly — do not acknowledge the summary, do not recap what was happening, do not preface with \"I'll continue\" or similar. Pick up the last task as if the break never happened.{retained}"
                    ));
                    silent = 0;
                }
                ModelItem::Assistant { reply, results }
                    if !results.is_empty() && reply.text.is_empty() =>
                {
                    silent += 1;
                    if matches!(silent, 5 | 10 | 15) {
                        i += 1;
                        history.insert(
                            i,
                            ModelItem::Developer(include_str!("claude_code/progress.md").into()),
                        );
                    }
                }
                ModelItem::Assistant { .. } | ModelItem::User(_) => silent = 0,
                _ => {}
            }
            i += 1;
        }
    }
    fn tools(&self, _: &Variant, c: &CapabilitySet, _: &Support) -> Vec<NativeTool> {
        let mut tools = granted(&self.0, c);
        if c.contains(Capability::Search) && c.contains(Capability::ReadFiles) {
            for tool in &mut tools {
                if let Declaration::Function {
                    name, description, ..
                } = &mut tool.declaration
                    && name == "Bash"
                {
                    let marker = "- Command output is displayed";
                    *description = description.replacen(
                        marker,
                        &format!("{}\n{marker}", include_str!("claude_code/dedicated.md")),
                        1,
                    );
                }
            }
        }
        tools
    }
    fn context(&self, f: &Facts, changed: &[FactKind], agent: &AgentConfig) -> Vec<Block> {
        if let Some(update) = permission_update(f, changed) {
            return vec![update];
        }
        if changed.is_empty() {
            return vec![];
        }
        let mut text = claude_code::environment(&claude_code::Environment {
            cwd: &f.workspace,
            git: f.git,
            platform: match f.platform.as_str() {
                "windows" => "win32",
                "macos" => "darwin",
                p => p,
            },
            os: &f.platform,
            model: Some(agent.model()),
            date: &f.date.to_string(),
        });
        if let Ok(values) = agent.values()
            && values.capabilities.contains(Capability::Search)
        {
            let candidates = self
                .0
                .iter()
                .filter(|t| {
                    values.capabilities.contains(t.capability)
                        || t.capability == Capability::SubAgents && !agent.delegates().is_empty()
                })
                .cloned()
                .collect();
            let tools = self.catalog(agent, candidates);
            let mut names = tools
                .iter()
                .map(|t| t.declaration.name())
                .filter(|n| claude_code::project::deferred(n))
                .collect::<Vec<_>>();
            names.sort_unstable();
            if !names.is_empty() {
                text.push_str(&format!(
                    "\n\n{}\n{}",
                    include_str!("claude_code/deferred.md"),
                    names.join("\n")
                ));
            }
        }
        if !agent.delegates().is_empty() {
            text.push_str("\n\nAvailable agent types for the Agent tool:\n- ");
            let mut roles: Vec<_> = agent
                .delegates()
                .iter()
                .filter(|name| *name != "fork")
                .map(|name| {
                    claude_code::delegation::builtins().get(name).map_or_else(
                        || name.clone(),
                        |description| format!("{name}: {description}"),
                    )
                })
                .collect();
            roles.sort_by_key(|name| name.to_ascii_lowercase());
            text.push_str(&roles.join("\n- "));
            text.push_str("\n\nWhen you launch multiple agents for independent work, send them in a single message with multiple tool uses so they run concurrently.");
        }
        let mut blocks = vec![];
        if changed.contains(&FactKind::Workspace)
            && let Some(rules) = claude_code::project::instructions(&self.1)
        {
            blocks.push(block(Role::UserNote, rules));
        }
        blocks.push(block(
            Role::Instruction,
            format!(
                "{text}\n\n{}\n\nToday's date is {}.",
                permissions(f.permissions),
                f.date
            ),
        ));
        blocks
    }
    fn notice(&self, n: &Notice) -> Block {
        let text = match n {
            Notice::JobEnded {
                job,
                status,
                output,
            } => format!(
                "<task-notification>\n<task-id>{job}</task-id>\n<output-file>{}</output-file>\n<status>{}</status>\n</task-notification>",
                output
                    .as_ref()
                    .map_or(String::new(), |p| p.display().to_string()),
                status.as_str()
            ),
            _ => format!("<system-reminder>{}</system-reminder>", notice(n)),
        };
        block(Role::UserNote, text)
    }
}
/// Codex, with its tools as the model calls them and as a code mode script
/// does.
struct Codex {
    workspace: Workspace,
    tools: Vec<NativeTool>,
    nested: Vec<NativeTool>,
}
impl Profile for Codex {
    fn supports_plan_mode(&self) -> bool {
        true
    }
    fn prepare_history(
        &self,
        history: &mut Vec<runtime::contracts::model::ModelItem>,
        checkpoint: Option<&runtime::engine::CompactionCheckpoint>,
    ) {
        use runtime::contracts::model::{ModelItem, Part};

        // Checkpoints are assembled before the host context. Codex reads the
        // opening instructions and environment before the user handoff.
        let mut at = 0;
        let mut handoff = None;
        while let Some(item) = history.get(at) {
            match item {
                ModelItem::Developer(_) | ModelItem::Reasoning(_) => at += 1,
                ModelItem::Assistant { reply, results }
                    if results.is_empty()
                        && reply.replay.is_null()
                        && checkpoint
                            .is_some_and(|c| reply.id == format!("checkpoint:{}", c.n)) =>
                {
                    handoff = Some(ModelItem::user(format!(
                        "{}{}",
                        include_str!("codex/vendor/handoff.md"),
                        reply.text
                    )));
                    history.remove(at);
                }
                _ => break,
            }
        }
        let starts = |index: usize, prefix: &str| {
            matches!(history.get(index), Some(ModelItem::User(parts))
                if matches!(parts.as_slice(), [Part::Text{text}] if text.starts_with(prefix)))
        };
        let project = starts(at, "# AGENTS.md instructions for ");
        if starts(at + usize::from(project), "<environment_context>") {
            // These are two input_text blocks in a single user message.
            if project
                && let ModelItem::User(environment) = history.remove(at + 1)
                && let ModelItem::User(parts) = &mut history[at]
            {
                parts.extend(environment);
            }
            at += 1;
        }
        if let Some(handoff) = handoff {
            history.insert(at, handoff);
        }
    }
    fn summary(&self, model: &ModelFacts) -> Option<runtime::engine::Compaction> {
        let mut policy = syzygy_plain::summary(model);
        policy.instructions = include_str!("codex/vendor/summary.md").into();
        Some(policy)
    }
    fn inline_summary(&self) -> bool {
        true
    }
    fn skill_tool(
        &self,
        agent: &AgentConfig,
        saved: &std::collections::BTreeMap<String, String>,
    ) -> Option<(String, RegisteredTool)> {
        let grants = agent.values().ok()?.capabilities;
        if !grants.contains(Capability::ReadFiles) && !grants.contains(Capability::Shell) {
            return None;
        }
        codex::project::skills(&self.workspace, saved)
    }
    fn id(&self) -> String {
        "codex".into()
    }
    fn version(&self) -> &str {
        codex::VERSION
    }
    fn variant(&self, m: &ModelFacts) -> String {
        codex::models::variant(&m.model).into()
    }
    fn needs(&self, _: &Variant) -> WireNeeds {
        WireNeeds {
            freeform_tools: true,
            ..Default::default()
        }
    }
    fn prompt(&self, v: &Variant) -> Option<Block> {
        Some(block(Role::BasePrompt, codex::models::instructions(v)))
    }
    fn tools(&self, v: &Variant, c: &CapabilitySet, _: &Support) -> Vec<NativeTool> {
        let mode = codex::models::code_mode(v);
        let mut tools = granted(if mode { &self.nested } else { &self.tools }, c);
        if !c.contains(Capability::Plan) {
            tools.retain(|t| t.declaration.name() != "message_user__request_user_input");
        }
        for (name, spec) in codex::collaboration::DIRECT.iter() {
            if name == "send_message_to_user_async" && !codex::models::operator_messages(v) {
                continue;
            }
            let capability = match name.as_str() {
                "sleep" => Capability::Shell,
                "request_user_input_async" | "send_message_to_user_async" => {
                    Capability::OperatorInput
                }
                _ => Capability::SubAgents,
            };
            if (mode || capability == Capability::SubAgents) && c.contains(capability) {
                tools.push(function(capability, spec, codex::collaboration::invoke))
            }
        }
        tools
    }
    fn tools_for(
        &self,
        agent: &AgentConfig,
        v: &Variant,
        c: &CapabilitySet,
        support: &Support,
    ) -> Vec<NativeTool> {
        let mut tools = self.tools(v, c, support);
        if agent.spec().completion.is_some() {
            tools.retain(|t| !t.declaration.name().starts_with("goals__"));
        }
        if !c.contains(Capability::Plan)
            && agent.spec().completion.is_some()
            && c.contains(Capability::Search)
            && !c.contains(Capability::SubAgents)
        {
            tools.push(function(
                Capability::Search,
                &codex::collaboration::DIRECT["send_message"],
                codex::collaboration::invoke,
            ));
        }
        tools
    }
    fn tool_namespace(&self, v: &Variant, name: &str) -> Option<(&'static str, &'static str)> {
        codex::models::code_mode(v).then_some(match name {
            "exec"
            | "wait"
            | "request_user_input_async"
            | "send_message_to_user_async"
            | "list_agent_models" => ("functions", ""),
            "sleep" => ("clock", "Tools for reading and waiting on time."),
            _ => (
                "collaboration",
                "Tools for spawning and managing sub-agents.",
            ),
        })
    }
    fn package(
        &self,
        v: &Variant,
        tools: &[Declaration],
        handlers: Arc<runtime::engine::ToolSet>,
    ) -> Option<Vec<RegisteredTool>> {
        (codex::models::code_mode(v) && !tools.is_empty()).then(|| {
            let own = || self.nested.iter().map(|tool| &tool.declaration);
            let direct = |name: &str| {
                !codex::models::script_only(v) && codex::collaboration::DIRECT.contains_key(name)
            };
            let nested = tools
                .iter()
                .filter(|t| !direct(t.name()))
                .map(|t| codex::nested(t, own()))
                .collect();
            let mut exposed = crate::code_mode::package(nested, handlers.clone());
            let mut outside = handlers
                .registered()
                .filter(|t| direct(t.declaration.name()))
                .collect::<Vec<_>>();
            outside.sort_by_key(|t| match t.declaration.name() {
                "request_user_input_async" => 0,
                "send_message_to_user_async" => 1,
                "list_agent_models" => 2,
                "sleep" => 3,
                _ => 4,
            });
            exposed.extend(outside);
            exposed
        })
    }
    fn context(&self, f: &Facts, changed: &[FactKind], agent: &AgentConfig) -> Vec<Block> {
        if let Some(update) = permission_update(f, changed) {
            return vec![update];
        }
        let mut blocks = vec![];
        if changed.contains(&FactKind::Permissions) {
            blocks.push(block(Role::Instruction, codex::permissions(f.permissions)))
        }
        if changed.contains(&FactKind::Workspace) {
            let allowed = agent
                .values()
                .ok()
                .map(|v| v.capabilities)
                .unwrap_or_default();
            let code = codex::models::code_mode(codex::models::variant(agent.model()));
            if allowed.contains(Capability::Plan) {
                blocks.push(block(Role::Instruction, concat!(
                    "<collaboration_mode>Plan mode. Explore the workspace using read-only tools. ",
                    "Resolve ambiguities and return a decision-complete plan for the user. ",
                    "Do not implement changes until the user switches back to Default mode.</collaboration_mode>"
                ).to_owned()));
                if code && allowed.contains(Capability::OperatorInput) {
                    blocks.push(block(Role::Instruction,
                        "<tools>\nDeferred tool namespaces:\n- message_user: Ask the user questions.\n</tools>".to_owned()));
                }
            } else if code {
                if agent.spec().completion.is_none() && allowed.contains(Capability::Shell) {
                    blocks.push(block(Role::Instruction,
                        "<tools>\nDeferred tool namespaces:\n- goals: Tools in the goals namespace.\n</tools>".to_owned()));
                }
                if agent.spec().completion.is_none() && !agent.delegates().is_empty() {
                    blocks.push(block(
                        Role::Instruction,
                        include_str!("codex/vendor/role.md").to_owned(),
                    ));
                    blocks.push(block(
                        Role::Instruction,
                        include_str!("codex/vendor/mode.md").to_owned(),
                    ));
                } else if agent.spec().completion.is_some() {
                    blocks.push(block(Role::Instruction, concat!(
                        "<multi_agent_role>You are a delegated agent. Use the recipient of your task as your path and report to its sender. ",
                        "You can send progress with send_message. Your final answer is returned to the parent.",
                        "</multi_agent_role>"
                    ).to_owned()));
                }
            }
            if let Some(doc) = codex::project::instructions(&self.workspace) {
                blocks.push(block(Role::UserNote, doc))
            }
        }
        if changed.iter().any(|c| {
            matches!(
                c,
                FactKind::Workspace | FactKind::Shell | FactKind::Date | FactKind::Timezone
            )
        }) {
            blocks.push(block(
                Role::UserNote,
                codex::environment_context(&codex::Environment {
                    cwd: &f.workspace,
                    shell: &f.shell,
                    date: &f.date.to_string(),
                    timezone: &f.timezone,
                }),
            ))
        }
        blocks
    }
    fn notice(&self, n: &Notice) -> Block {
        block(Role::UserNote, notice(n))
    }
}

// DeepSeek Harness dsh-v0.3.0-rc.3, MIT. See third_party/dsh.
struct Dsh(Vec<NativeTool>);
impl Profile for Dsh {
    fn summary(&self, model: &ModelFacts) -> Option<runtime::engine::Compaction> {
        Some(syzygy_plain::summary(model))
    }
    fn id(&self) -> String {
        "dsh".into()
    }
    fn version(&self) -> &str {
        "dsh-v0.3.0-rc.3"
    }
    fn variant(&self, _: &ModelFacts) -> String {
        "headless".into()
    }
    fn needs(&self, _: &Variant) -> WireNeeds {
        WireNeeds::default()
    }
    fn prompt(&self, _: &Variant) -> Option<Block> {
        Some(block(Role::BasePrompt, include_str!("dsh/prompt.md")))
    }
    fn tools(&self, _: &Variant, c: &CapabilitySet, _: &Support) -> Vec<NativeTool> {
        granted(&self.0, c)
    }
    fn context(&self, f: &Facts, changed: &[FactKind], _agent: &AgentConfig) -> Vec<Block> {
        if let Some(update) = permission_update(f, changed) {
            return vec![update];
        }
        if changed.is_empty() {
            return vec![];
        }
        let context =
            include_str!("dsh/session.txt").replace("{workspace}", &json!(f.workspace).to_string());
        let mut text = String::new();
        for line in context.lines() {
            if line.starts_with("Current DSH file policy") {
                text.push_str(permissions(f.permissions))
            } else if !line.starts_with("Approval prompts") {
                text.push_str(line)
            }
            text.push('\n')
        }
        vec![block(Role::UserNote, text)]
    }
    fn notice(&self, n: &Notice) -> Block {
        block(Role::UserNote, notice(n))
    }
}
pub(crate) fn spec(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({"name":name,"description":description,
        "parameters":{"type":"object","properties":properties,"required":required,"additionalProperties":false}})
}

fn function(capability: Capability, d: &Value, handler: impl Tool + 'static) -> NativeTool {
    NativeTool {
        capability,
        handler: Arc::new(handler),
        declaration: Declaration::Function {
            name: d["name"].as_str().unwrap().into(),
            description: d["description"].as_str().unwrap().into(),
            schema: d.get("input_schema").unwrap_or(&d["parameters"]).clone(),
            strict: d["strict"] == true,
        },
    }
}
fn renamed(mut tool: NativeTool, name: &str) -> RegisteredTool {
    if let Declaration::Function { name: n, .. } = &mut tool.declaration {
        *n = name.to_owned()
    }
    tool.into()
}
impl Local {
    pub fn register(&self, r: &mut Registries, f: &Facts) -> Result<(), Error> {
        self.register_with_mcp(r, f, None)
    }
    /// A configured host can supply the path to its own trusted server list.
    pub fn register_with_mcp(
        &self,
        r: &mut Registries,
        f: &Facts,
        mcp: Option<PathBuf>,
    ) -> Result<(), Error> {
        use Capability::*;
        let workspace = Workspace::new(&f.workspace).map_err(|e| Error::Invalid(e.to_string()))?;
        let approve = approve::gate(f.permissions, self.approve.clone());
        let setup = claude_code::Setup {
            workspace: workspace.clone(),
            tasks: self.tasks.clone(),
            processes: self.shell.clone(),
            permissions: f.permissions,
            approve: approve.clone(),
        };
        let cs = claude_code::tools(setup.clone())?;
        let monitor = setup;
        let setup = codex::Setup {
            workspace: workspace.clone(),
            processes: self.shell.clone(),
            permissions: f.permissions,
            approve: approve.clone(),
            shell: process::Interpreter::user(),
            custom_tools: true,
        };
        let xs = codex::tools(setup.clone())?;
        let mut claude = vec![];
        let mut codex = vec![];
        for tool in cs.registered().chain(xs.registered()) {
            let (family, capability, generic) = match tool.declaration.name() {
                "Bash" => (&mut claude, Shell, Some("run_command")),
                "Read" => (&mut claude, ReadFiles, Some("read_file")),
                "Edit" => (&mut claude, WriteFiles, Some("edit_file")),
                "Write" => (&mut claude, WriteFiles, Some("write_file")),
                "Grep" => (&mut claude, Search, Some("search_files")),
                "Glob" => (&mut claude, Search, Some("find_files")),
                "exec_command" | "write_stdin" => (&mut codex, Shell, None),
                "apply_patch" => (&mut codex, WriteFiles, None),
                "view_image" => (&mut codex, ViewImages, Some("inspect_image")),
                other => return Err(Error::Invalid(format!("unassigned capability for {other}"))),
            };
            let native = NativeTool {
                capability,
                declaration: tool.declaration,
                handler: tool.handler,
            };
            if let Some(name) = generic {
                r.system
                    .entry(capability)
                    .or_default()
                    .push(renamed(native.clone(), name));
            }
            family.push(native);
        }
        // The same tools, as a code mode script calls them.
        let calls = codex::nested_tools(setup)?;
        let mut nested: Vec<NativeTool> = codex
            .iter()
            .zip(calls.registered())
            .map(|(tool, call)| NativeTool {
                capability: tool.capability,
                declaration: call.declaration,
                handler: call.handler,
            })
            .collect();
        let configured = mcp.as_ref().is_some_and(|p| p.is_file());
        for spec in crate::mcp::specs(configured) {
            let config = mcp.clone();
            let ws = workspace.clone();
            let approval = approve.clone();
            let tool = function(
                Shell,
                &spec,
                move |ctx: &ToolContext, args: &Map<String, Value>| {
                    crate::mcp::call(config.as_deref(), &ws, approval.as_ref(), &ctx.tool, args)
                },
            );
            if configured {
                claude.push(tool.clone());
                codex.push(tool.clone());
            }
            nested.push(tool);
        }
        for spec in codex::tools::specs() {
            let cap = if spec["name"] == "update_plan" {
                Plan
            } else {
                Shell
            };
            let tool = function(cap, &spec, codex::tools::call);
            if cap == Plan {
                codex.push(tool.clone());
            }
            nested.push(tool);
        }
        let mut dsh = vec![];
        let schemas: Vec<Value> =
            serde_json::from_str(include_str!("dsh/tools.json")).expect("pinned DSH declarations");
        for spec in schemas {
            let name = spec["name"].as_str().unwrap().to_owned();
            if name == "pwsh" {
                let command = crate::dsh::PowerShell {
                    workspace: workspace.clone(),
                    tasks: self.tasks.clone(),
                    approve: approve.clone(),
                    shell: self.shell.clone(),
                    permissions: f.permissions,
                };
                dsh.push(function(Shell, &spec, command));
                continue;
            }
            let origin = if name == "read_image" {
                "view_image"
            } else {
                &name
            };
            let shared = claude
                .iter()
                .chain(&codex)
                .find(|t| t.declaration.name().eq_ignore_ascii_case(origin))
                .expect("DSH implementation");
            dsh.push(function(
                shared.capability,
                &spec,
                crate::dsh::FileTool {
                    workspace: workspace.clone(),
                    name,
                    handler: shared.handler.clone(),
                },
            ));
        }
        let mut ask: Value =
            serde_json::from_str(include_str!("codex/vendor/request_user_input.json"))
                .expect("pinned request_user_input");
        let question = |ctx: &ToolContext, args: &Map<String, Value>| {
            let message = args["questions"].to_string();
            AskTool.call(ctx, json!({"message":message}).as_object().unwrap())
        };
        let mut planning = ask.clone();
        planning["name"] = "message_user__request_user_input".into();
        nested.push(function(OperatorInput, &planning, question));
        ask["description"] = ask["description"]
            .as_str()
            .unwrap_or_default()
            .replace(" This tool is only available in Plan mode.", "")
            .into();
        codex.push(function(OperatorInput, &ask, question));
        let agent =
            serde_json::from_str(include_str!("claude_code/agent.json")).expect("pinned Agent");
        let root = workspace.clone();
        let agent_approval = approve.clone();
        let tasks = self.tasks.clone();
        claude.push(function(
            SubAgents,
            &agent,
            move |ctx: &ToolContext, args: &Map<String, Value>| {
                claude_code::delegation::launch(ctx, args, &root, agent_approval.as_ref(), &tasks)
            },
        ));
        let extra = claude_code::project::extra();
        claude.push(function(
            SubAgents,
            &extra["ListAgents"],
            claude_code::delegation::list,
        ));
        let tasks = self.tasks.clone();
        claude.push(function(
            SubAgents,
            &extra["SendMessage"],
            move |ctx: &ToolContext, args: &Map<String, Value>| {
                claude_code::delegation::send(ctx, args, &tasks)
            },
        ));
        let processes = self.shell.clone();
        for name in [
            "CronCreate",
            "CronDelete",
            "CronList",
            "WebFetch",
            "WebSearch",
        ] {
            let root = workspace.clone();
            let approval = approve.clone();
            claude.push(function(
                Shell,
                &extra[name],
                move |ctx: &ToolContext, args: &Map<String, Value>| {
                    claude_code::deferred::call(ctx, args, &root, approval.as_ref())
                },
            ));
        }
        if r.tools.contains_key(crate::web::SEARCH) {
            let search = claude
                .iter()
                .find(|t| t.declaration.name() == "WebSearch")
                .expect("Claude web search");
            r.tools.insert("WebSearch".into(), search.clone().into());
        }
        for name in ["EnterWorktree", "ExitWorktree"] {
            let root = workspace.clone();
            let approval = approve.clone();
            claude.push(function(
                WriteFiles,
                &extra[name],
                move |ctx: &ToolContext, args: &Map<String, Value>| {
                    claude_code::worktree::switch(ctx, args, &root, approval.as_ref())
                },
            ));
        }
        claude.push(function(
            Shell,
            &extra["Monitor"],
            move |ctx: &ToolContext, args: &Map<String, Value>| {
                let mut args = args.clone();
                if let Some(timeout) = args.remove("timeout_ms") {
                    args.insert("timeout".into(), timeout);
                }
                Ok(claude_code::bash(&monitor, ctx, &args))
            },
        ));
        claude.push(function(
            SubAgents,
            &extra["TaskStop"],
            move |ctx: &ToolContext, args: &Map<String, Value>| {
                claude_code::delegation::stop(ctx, args, processes.as_ref())
            },
        ));
        claude.push(function(
            Search,
            &extra["ReportFindings"],
            claude_code::project::review,
        ));
        claude.push(function(
            Search,
            &extra["ToolSearch"],
            claude_code::project::search,
        ));
        for (capability, name, schema, handler) in [
            (
                OperatorInput,
                "ask_operator",
                AskTool::parameters(),
                Arc::new(AskTool) as Arc<dyn Tool>,
            ),
            (
                SubAgents,
                "spawn_agent",
                DelegateTool::parameters(),
                Arc::new(DelegateTool) as Arc<dyn Tool>,
            ),
        ] {
            r.system.entry(capability).or_default().push(
                NativeTool {
                    capability,
                    handler,
                    declaration: Declaration::Function {
                        name: name.into(),
                        description: name.replace('_', " "),
                        schema,
                        strict: false,
                    },
                }
                .into(),
            );
        }
        r.plain = Plain::default().id();
        r.harnesses.register(Arc::new(Plain::default()))?;
        r.harnesses
            .register(Arc::new(Claude(claude, workspace.clone())))?;
        r.harnesses.register(Arc::new(Codex {
            workspace,
            tools: codex,
            nested,
        }))?;
        r.harnesses.register(Arc::new(Dsh(dsh)))?;
        Ok(())
    }
}

/// Profile names for a workspace picker. Constructing labels opens no provider.
pub fn names() -> [String; 4] {
    [
        "claude-code".into(),
        "codex".into(),
        Dsh(vec![]).id(),
        Plain::default().id(),
    ]
}
