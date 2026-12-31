use super::*;
use claude_code::usage::Countdown;
use runtime::contracts::model::{ModelItem, ModelReply, TokenUsage, ToolOutput, ToolResult};

impl Profile for Claude {
    fn replay_transport_failures(&self) -> bool {
        // Claude Code retries the same input, even after a partial stream.
        false
    }
    fn summary_options(&self) -> SummaryOptions {
        SummaryOptions {
            inline: true,
            export_transcript: true,
        }
    }
    fn child_prompt(&self, instructions: &Instructions) -> Option<String> {
        let (Instructions::OnHarness(text) | Instructions::Own(text)) = instructions;
        let base = if text.is_empty() {
            claude_code::instructions(self.workspace.root())
        } else {
            text.clone()
        };
        Some(format!(
            "{base}\n\n{}",
            include_str!("../claude_code/delegate.md")
        ))
    }
    fn summary(&self, model: &ModelFacts) -> Option<runtime::engine::Compaction> {
        let mut summary = syzygy_plain::summary(model);
        summary.instructions = include_str!("../claude_code/summary.md").into();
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
            presentation: claude_code::presentation(),
        }
    }
    fn preferred_effort(&self, model: &ModelFacts) -> Option<&str> {
        (model.model.rsplit('/').next() == Some("claude-sonnet-4-6")).then_some("medium")
    }
    fn prompt(&self, _: &Variant) -> Option<Block> {
        Some(block(
            Role::BasePrompt,
            claude_code::instructions(self.workspace.root()),
        ))
    }
    fn skill_tool(
        &self,
        agent: &AgentConfig,
        selected: &std::collections::BTreeMap<String, String>,
    ) -> Option<(String, RegisteredTool)> {
        claude_code::project::skills(
            &self.workspace,
            selected,
            !agent.delegates().is_empty()
                && agent.spec().metadata.get("builtin_delegates").is_some(),
        )
    }
    fn usage_notices(&self) -> bool {
        false
    }
    fn prepare_tool_results(
        &self,
        model: &str,
        reply: &ModelReply,
        usage: Option<TokenUsage>,
        results: &mut [ToolResult],
    ) -> Option<ModelItem> {
        for call in &reply.calls {
            if call.namespace.is_none()
                && matches!(call.name.as_str(), "NotebookEdit" | "ScheduleWakeup")
                && let Some(result) = results
                    .iter_mut()
                    .find(|r| r.call_id == call.call_id && r.output.error)
            {
                result.output = ToolOutput::text(format!(
                    "<tool_use_error>Error: No such tool available: {0}. {0} is disabled for this session, in subagents as well as here.</tool_use_error>",call.name
                )).failed();
            }
        }
        Countdown::for_model(model)?.after_tools(usage, results)
    }
    fn prepare_history(
        &self,
        history: &mut Vec<ModelItem>,
        checkpoint: Option<(usize, &runtime::engine::CompactionCheckpoint)>,
    ) {
        let mut silent = 0;
        let mut i = 0;
        while i < history.len() {
            match &history[i] {
                ModelItem::Assistant { reply, .. } if checkpoint.is_some_and(|(at, _)| i == at) => {
                    let checkpoint = checkpoint.map(|(_, c)| c);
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
                    // Claude Code 2.1.358 counts replies, regardless of how
                    // many parallel calls each reply contains.
                    if matches!(silent, 5 | 10 | 15) {
                        i += 1;
                        history.insert(
                            i,
                            ModelItem::Developer(include_str!("../claude_code/progress.md").into()),
                        );
                    }
                }
                ModelItem::Assistant { .. } | ModelItem::User(_) => silent = 0,
                _ => {}
            }
            i += 1;
        }
    }
    fn tools(
        &self,
        agent: Option<&AgentConfig>,
        _: &Variant,
        c: &CapabilitySet,
        support: &Support,
    ) -> Vec<NativeTool> {
        let mut tools = granted(&self.tools, c);
        // A local fetch returns the page for the current model to interpret.
        // Only the hosted tool can execute a separate prompt.
        if !support.provider_tools.contains(&ProviderToolKind::WebFetch)
            && let Some(fetch) = &self.local_fetch
            && let Some(tool) = tools
                .iter_mut()
                .find(|t| t.declaration.name() == "WebFetch")
        {
            tool.handler = fetch.handler.clone();
            tool.operation = fetch.operation;
            tool.declaration = fetch.declaration.clone();
            if let Declaration::Function { name, .. } = &mut tool.declaration {
                *name = "WebFetch".to_owned();
            }
        }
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
                        &format!("{}\n{marker}", include_str!("../claude_code/dedicated.md")),
                        1,
                    );
                }
            }
        }
        match agent {
            Some(agent) => self.catalog(agent, tools),
            None => tools,
        }
    }
    fn context(
        &self,
        f: &Facts,
        changed: &[FactKind],
        agent: &AgentConfig,
        prior_modes: &[PermissionMode],
    ) -> Vec<Block> {
        // Claude Code introduces bypass guidance once, either in the initial
        // environment or after the input that first uses the new mode.
        let bypass = changed.contains(&FactKind::Permissions)
            && f.permissions == PermissionMode::Autonomous
            && !prior_modes.contains(&PermissionMode::Autonomous);
        let guidance = include_str!("../claude_code/bypass.md").trim_end();
        if changed == [FactKind::Permissions] {
            return if bypass {
                vec![block(Role::Instruction, guidance.to_owned())]
            } else {
                Vec::new()
            };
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
                .tools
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
                    include_str!("../claude_code/deferred.md"),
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
                    syzygy_coding_agent::builtins::CLAUDE_ROLES
                        .get(name)
                        .and_then(|role| role.description.as_ref())
                        .map_or_else(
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
            && let Some(rules) = claude_code::project::instructions(&self.workspace)
        {
            blocks.push(block(Role::UserNote, rules));
        }
        if bypass {
            text.push_str("\n\n");
            text.push_str(guidance);
        }
        let date = format!("Today's date is {}.", f.date);
        if let Some(countdown) = Countdown::for_model(agent.model()) {
            let initial = changed
                .contains(&FactKind::Workspace)
                .then(|| countdown.reminder(0));
            let notes = initial.into_iter().chain([countdown.envelope(date)]);
            if matches!(countdown, Countdown::User) {
                blocks.extend(notes.map(|note| block(Role::UserNote, note)));
            } else {
                for note in notes {
                    text.push_str("\n\n");
                    text.push_str(&note);
                }
            }
        } else {
            text.push_str("\n\n");
            text.push_str(&date);
        }
        blocks.push(block(Role::Instruction, text));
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

impl Local {
    pub(super) fn extend_claude(
        &self,
        r: &mut Registries,
        claude: &mut Vec<NativeTool>,
        monitor: claude_code::Setup,
    ) {
        use Capability::*;
        let workspace = &monitor.workspace;
        let approve = &monitor.approve;
        static AGENT: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
            serde_json::from_str(include_str!("../claude_code/agent.json")).expect("pinned Agent")
        });
        let root = workspace.clone();
        let agent_approval = approve.clone();
        let tasks = self.tasks.clone();
        claude.push(function(
            SubAgents,
            Operation::Interact,
            &AGENT,
            move |ctx: &ToolContext, args: &Map<String, Value>| {
                claude_code::delegation::launch(ctx, args, &root, agent_approval.as_ref(), &tasks)
            },
        ));
        let extra = claude_code::project::extra();
        claude.push(function(
            SubAgents,
            Operation::Read,
            &extra["ListAgents"],
            claude_code::delegation::list,
        ));
        let tasks = self.tasks.clone();
        claude.push(function(
            SubAgents,
            Operation::Interact,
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
            let search = r.tools.get(crate::profiles::web::SEARCH).cloned();
            claude.push(function(
                Shell,
                if matches!(name, "CronCreate" | "CronDelete") {
                    Operation::Write
                } else {
                    Operation::Read
                },
                &extra[name],
                move |ctx: &ToolContext, args: &Map<String, Value>| {
                    if name == "WebSearch"
                        && let Some(tool) = &search
                    {
                        return tool.handler.call(ctx, args);
                    }
                    claude_code::deferred::call(ctx, args, &root, approval.as_ref())
                },
            ));
        }
        if r.tools.contains_key(crate::profiles::web::SEARCH) {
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
                Operation::Write,
                &extra[name],
                move |ctx: &ToolContext, args: &Map<String, Value>| {
                    claude_code::worktree::switch(ctx, args, &root, approval.as_ref())
                },
            ));
        }
        claude.push(function(
            Shell,
            Operation::Execute,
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
            Operation::Interact,
            &extra["TaskStop"],
            move |ctx: &ToolContext, args: &Map<String, Value>| {
                claude_code::delegation::stop(ctx, args, processes.as_ref())
            },
        ));
        claude.push(function(
            Search,
            Operation::Read,
            &extra["ReportFindings"],
            claude_code::project::review,
        ));
        claude.push(function(
            Search,
            Operation::Read,
            &extra["ToolSearch"],
            claude_code::project::search,
        ));
    }
}
