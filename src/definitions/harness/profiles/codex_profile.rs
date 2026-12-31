use super::*;

fn named_delegates(agent: &AgentConfig) -> bool {
    !agent.delegates().is_empty() && agent.spec().metadata.get("builtin_delegates").is_none()
}

impl Profile for Codex {
    // The pinned model catalog disables token budget reminders by default.
    fn usage_notices(&self) -> bool {
        false
    }
    fn permissions_on_prompt(&self) -> bool {
        true
    }
    fn supports_plan_mode(&self) -> bool {
        crate::catalog::ProfileKind::Codex.supports_plan_mode()
    }
    fn prepare_history(
        &self,
        history: &mut Vec<runtime::contracts::model::ModelItem>,
        checkpoint: Option<(usize, &runtime::engine::CompactionCheckpoint)>,
    ) {
        use runtime::contracts::model::{ModelItem, Part};

        // Checkpoints are assembled before the host context. Codex reads the
        // opening instructions and environment before the user handoff.
        let mut at = 0;
        let mut handoff = None;
        while let Some(item) = history.get(at) {
            match item {
                ModelItem::Developer(_) | ModelItem::Reasoning(_) => at += 1,
                ModelItem::Assistant { reply, .. }
                    if checkpoint.is_some_and(|(index, _)| at == index) =>
                {
                    handoff = Some(ModelItem::user(format!(
                        "{}{}",
                        include_str!("../codex/vendor/handoff.md"),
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
        policy.instructions = include_str!("../codex/vendor/summary.md").into();
        Some(policy)
    }
    fn summary_options(&self) -> SummaryOptions {
        SummaryOptions {
            inline: true,
            export_transcript: false,
        }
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
    fn needs(&self, variant: &Variant) -> WireNeeds {
        let mut needs = WireNeeds::default();
        needs.presentation.assignment_tools = codex::collaboration::ASSIGNMENTS.clone();
        needs.presentation.script_execution = codex::models::code_mode(variant);
        needs
    }
    fn prompt(&self, v: &Variant) -> Option<Block> {
        Some(block(Role::BasePrompt, codex::models::instructions(v)))
    }
    fn tools(
        &self,
        agent: Option<&AgentConfig>,
        v: &Variant,
        c: &CapabilitySet,
        _: &Support,
    ) -> Vec<NativeTool> {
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
                tools.push(function(
                    capability,
                    if matches!(name.as_str(), "list_agents" | "list_agent_models") {
                        Operation::Read
                    } else {
                        Operation::Interact
                    },
                    spec,
                    codex::collaboration::invoke,
                ))
            }
        }
        let Some(agent) = agent else { return tools };
        if c.contains(Capability::SubAgents) && named_delegates(agent) {
            for (name, description, properties, required) in [
                (
                    "delegate_task",
                    "Launch a saved agent by role using its own provider and model. Use this for cross-provider delegation. The agent starts fresh and receives only the task text you supply.",
                    json!({"role":{"type":"string","enum":agent.delegates()},"task_name":{"type":"string","pattern":"^[a-z0-9_]{1,64}$"},"task":{"type":"string"}}),
                    json!(["role", "task_name", "task"]),
                ),
                (
                    "delegate_followup",
                    "Send a plaintext follow-up to an existing named delegate, including one on another provider.",
                    json!({"target":{"type":"string"},"task":{"type":"string"}}),
                    json!(["target", "task"]),
                ),
            ] {
                tools.push(function(Capability::SubAgents,Operation::Interact,
                    &json!({"name":name,"description":description,"parameters":{"type":"object","properties":properties,"required":required,"additionalProperties":false}}),
                    codex::collaboration::portable));
            }
        }
        if agent.spec().completion.is_some() {
            tools.retain(|t| !t.declaration.name().starts_with("goals__"));
        }
        // An explicit completion must be able to wait for an answer. The
        // async Codex tools only notify, so use the engine's blocking question.
        if agent.spec().completion == Some(CompletionMode::Explicit) {
            tools.retain(|t| t.capability != Capability::OperatorInput);
        }
        if !c.contains(Capability::Plan)
            && agent.spec().completion == Some(CompletionMode::Text)
            && c.contains(Capability::Search)
            && !c.contains(Capability::SubAgents)
        {
            tools.push(function(
                Capability::Search,
                Operation::Interact,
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
            // Only captured native declarations belong in the direct namespaces.
            // Saved-role operations are Syzygy tools exposed through exec.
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
    fn context(
        &self,
        f: &Facts,
        changed: &[FactKind],
        agent: &AgentConfig,
        prior_modes: &[PermissionMode],
    ) -> Vec<Block> {
        let mut blocks = vec![];
        let previous = prior_modes.last().copied();
        let permissions_changed = changed.contains(&FactKind::Permissions);
        if permissions_changed
            && previous.is_none_or(|mode| codex::approval(mode) != codex::approval(f.permissions))
        {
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
                        include_str!("../codex/vendor/role.md").to_owned(),
                    ));
                    blocks.push(block(
                        Role::Instruction,
                        include_str!("../codex/vendor/mode.md").to_owned(),
                    ));
                } else if agent.spec().completion == Some(CompletionMode::Text) {
                    blocks.push(block(Role::Instruction, concat!(
                        "<multi_agent_role>You are a delegated agent. Use the recipient of your task as your path and report to its sender. ",
                        "You can send progress with send_message. Your final answer is returned to the parent.",
                        "</multi_agent_role>"
                    ).to_owned()));
                }
            }
            if !allowed.contains(Capability::Plan) && named_delegates(agent) {
                let how = if code {
                    "Use functions.exec to call tools.delegate_task({role, task_name, task}) and tools.delegate_followup({target, task})."
                } else {
                    "Call delegate_task with role, task_name and task. Use delegate_followup for further instructions."
                };
                blocks.push(block(Role::Instruction, format!(
                    "Saved delegate roles are {}. For a saved agent or another provider, use the saved role with a self-contained plaintext task. {how} Only share context intended for that provider. Native history forks and encrypted assignments require the original provider, account, model and contract.",
                    json!(agent.delegates())
                )));
            }
            if let Some(doc) = codex::project::instructions(&self.workspace) {
                blocks.push(block(Role::UserNote, doc))
            }
        }
        let sandbox_changed = permissions_changed
            && previous.is_some_and(|p| {
                (p == PermissionMode::ReadOnly) != (f.permissions == PermissionMode::ReadOnly)
            });
        let environment_changed = changed.iter().any(|c| {
            matches!(
                c,
                FactKind::Workspace | FactKind::Shell | FactKind::Date | FactKind::Timezone
            )
        });
        if environment_changed || sandbox_changed {
            blocks.push(block(
                Role::UserNote,
                codex::environment_context(
                    &codex::Environment {
                        cwd: &f.workspace,
                        shell: &f.shell,
                        date: &f.date.to_string(),
                        timezone: &f.timezone,
                    },
                    f.permissions,
                    environment_changed,
                ),
            ))
        }
        blocks
    }
    fn notice(&self, n: &Notice) -> Block {
        block(Role::UserNote, notice(n))
    }
}

impl Codex {
    pub(super) fn operator_input(codex: &mut Vec<NativeTool>, nested: &mut Vec<NativeTool>) {
        use Capability::OperatorInput;
        static INPUT: std::sync::LazyLock<(Value, Value)> = std::sync::LazyLock::new(|| {
            let mut ask: Value =
                serde_json::from_str(include_str!("../codex/vendor/request_user_input.json"))
                    .expect("pinned request_user_input");
            let mut planning = ask.clone();
            planning["name"] = "message_user__request_user_input".into();
            ask["description"] = ask["description"]
                .as_str()
                .unwrap_or_default()
                .replace(" This tool is only available in Plan mode.", "")
                .into();
            (ask, planning)
        });
        let question = |ctx: &ToolContext, args: &Map<String, Value>| {
            let message = args["questions"].to_string();
            AskTool.call(ctx, json!({"message":message}).as_object().unwrap())
        };
        let (ask, planning) = &*INPUT;
        nested.push(function(
            OperatorInput,
            Operation::Interact,
            planning,
            question,
        ));
        codex.push(function(OperatorInput, Operation::Interact, ask, question));
    }
}
