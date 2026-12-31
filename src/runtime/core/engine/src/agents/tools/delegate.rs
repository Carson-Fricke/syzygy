//! Select, admit and steer a registered delegate.
use super::*;

/// Hands a task to one of the caller's delegates: a definition its author
/// selected and its request offered. The host may refuse the task, and it
/// counts against the caller's delegation budget. Arguments: `role`, the
/// delegate's name, and `task`.
pub struct DelegateTool;

/// An admitted model option for one offered role. Account fingerprints
/// stay inside the runtime.
pub struct DelegateModel {
    pub role: String,
    pub provider: String,
    pub is_default: bool,
    pub facts: crate::configuration::ModelFacts,
}

/// Execution choices for a registered delegate. The definition, permissions
/// and delegation budget still come from the recorded offer.
#[derive(Default)]
pub struct Delegation<'a> {
    pub inherit_history: bool,
    /// Optional routing data recorded with the first delivery.
    pub data: Value,
    pub model: Option<String>,
    pub reasoning: Option<String>,
    pub wait: bool,
    pub description: Option<String>,
    /// A host-supplied checkout, created only after authorization and budget checks.
    pub isolate: Option<&'a dyn Fn() -> Result<std::path::PathBuf, String>>,
}

impl DelegateTool {
    /// Every model listing, spawn and reopen is bound to the same actor
    /// and the exact delegate definition offered to this invocation.
    fn admitted(
        ctx: &ToolContext,
        caller: &Conversation,
        saved: &crate::configuration::Configuration,
        roles: &[String],
    ) -> Result<crate::configuration::Resources, ToolError> {
        let resources = ctx
            .engine
            .host()
            .resources(caller, Some(saved))
            .map_err(|e| format!("delegate resources: {e:?}"))?;
        resources.policy.check_actor(&resources.actor)?;
        for role in roles {
            let version = saved
                .last_request
                .as_ref()
                .and_then(|r| r.delegate_versions.get(role))
                .ok_or("unauthorized delegate")?;
            if resources
                .registry
                .delegates
                .get(role)
                .is_none_or(|d| d.version() != *version)
            {
                return Err("the delegate definition has changed".into());
            }
        }
        Ok(resources)
    }
    /// The default role's models for hosts with a single delegate selector.
    pub fn models(ctx: &ToolContext) -> Result<Vec<crate::configuration::ModelFacts>, ToolError> {
        Ok(Self::choices(ctx, true)?
            .into_iter()
            .map(|m| m.facts)
            .collect())
    }
    /// Keep model discovery and launch bound to the same role, provider,
    /// account and authority, including when two roles serve the same model.
    pub fn model_choices(ctx: &ToolContext) -> Result<Vec<DelegateModel>, ToolError> {
        Self::choices(ctx, false)
    }
    fn choices(ctx: &ToolContext, first_only: bool) -> Result<Vec<DelegateModel>, ToolError> {
        let saved = ctx.configuration().map_err(tool_error)?;
        let caller = ctx
            .engine
            .conversation(&ctx.conversation)
            .map_err(tool_error)?;
        let offer = saved
            .last_request
            .as_ref()
            .ok_or("missing delegation offer")?;
        let roles = &offer.delegates;
        if roles.is_empty() {
            return Err("missing delegate".into());
        }
        let roles = if first_only { &roles[..1] } else { roles };
        let resources = Self::admitted(ctx, &caller, &saved, roles)?;
        let registry = &resources.registry;
        let ids = registry.model_ids();
        let mut choices = Vec::new();
        for role in roles {
            let config = &registry.delegates[role];
            for &id in &ids {
                if let Ok((_, resolved)) = Self::select(config, &resources, id.clone())
                    && let Ok(facts) = registry.facts(&resolved)
                {
                    choices.push(DelegateModel {
                        role: role.clone(),
                        provider: resolved.binding.provider,
                        is_default: id == config.model(),
                        facts: facts.clone(),
                    });
                }
            }
        }
        Ok(choices)
    }
    fn select(
        delegate: &crate::configuration::AgentConfig,
        resources: &crate::configuration::Resources,
        model: String,
    ) -> Result<
        (
            crate::configuration::AgentConfig,
            crate::configuration::Resolved,
        ),
        ToolError,
    > {
        let resolve = |config: &crate::configuration::AgentConfig| {
            config
                .resolve(&resources.registry, resources.policy.as_ref())
                .map_err(|e| e.to_string())
        };
        let initial = resolve(delegate)?;
        let binding = &initial.binding;
        if !resources.registry.models.contains_key(&(
            binding.provider.clone(),
            binding.account.clone(),
            model.clone(),
        )) {
            return Err(format!(
                "Model {model} is unavailable to delegate {} on {} in this chat.",
                delegate.spec().name,
                binding.provider
            )
            .into());
        }
        let delegate = delegate.with_model(model).map_err(|e| e.to_string())?;
        let target = resolve(&delegate)?;
        if target.binding.provider != initial.binding.provider
            || target.binding.account != initial.binding.account
            || target.permissions > initial.permissions
        {
            return Err("model override changed the delegate's authority".into());
        }
        Ok((delegate, target))
    }
    /// A parent's correction stays agent input. Term and assignment checks
    /// keep it with the task the caller originally delegated.
    pub fn steer(ctx: &ToolContext, id: &str, text: &str) -> Result<ToolOutcome, ToolError> {
        Self::steer_with(ctx, id, text, Value::Null)
    }

    pub fn steer_with(
        ctx: &ToolContext,
        id: &str,
        text: &str,
        data: Value,
    ) -> Result<ToolOutcome, ToolError> {
        let engine = &ctx.engine;
        let child = engine.conversation(id).map_err(tool_error)?;
        let agent = engine.agent(id).map_err(tool_error)?;
        if child.parent.as_deref() != Some(&ctx.conversation)
            || !agent.task
            || agent.status == Lifecycle::Cancelled
        {
            return Ok(rejected("recipient is not an active delegated task"));
        }
        let previous = engine.configuration_at(id, u64::MAX).map_err(tool_error)?;
        if !previous.effective.accepts_delivery(&data) {
            return Ok(ToolOutcome::destination_mismatch());
        }
        let key = derived("parent", &ctx.conversation, &ctx.idempotency_key);
        let message = crate::agents::incoming(&key, text, sources::PARENT).map_err(tool_error)?;
        let mut delivery = Delivery::new(message, sources::PARENT)
            .actor(&ctx.conversation)
            .data(data);
        delivery.term = Some(child.term);
        if agent.status.terminal() {
            let saved = ctx.configuration().map_err(tool_error)?;
            let offer = saved.last_request.as_ref().ok_or("unrecorded delegation")?;
            let role = &agent.config.spec().name;
            let Some(version) = offer.delegate_versions.get(role) else {
                return Ok(denied(Denial::new("role", "unauthorized delegate")));
            };
            if agent
                .delegate_version
                .clone()
                .unwrap_or_else(|| agent.config.version())
                != *version
            {
                return Ok(rejected("the delegate definition has changed"));
            }
            let caller = engine.conversation(&ctx.conversation).map_err(tool_error)?;
            let resources = Self::admitted(ctx, &caller, &saved, std::slice::from_ref(role))?;
            if previous.facts.permissions > saved.facts.permissions {
                return Ok(rejected("the delegate's permissions exceed its parent's"));
            }
            let mut spec = Agent::assignment(&child).ok_or("missing agent definition")?;
            spec.config = previous.config.clone();
            spec.call = Some(ctx.call_id.clone());
            spec.workflow = helper_binding(&caller);
            // The unique spec:<term> and reopened status guard the term.
            // Conditional deliveries are only valid on the live-input path.
            delivery.term = None;
            // Preserve this child's configuration, workspace, history and checkpoints.
            // A new assignment and its parent wait commit in one transaction.
            let mut next = match prepare_delegate(
                engine,
                &caller,
                id.into(),
                spec,
                || {
                    resources
                        .delegated(
                            &previous.config,
                            &previous.facts,
                            child.term + 1,
                            previous.position + 4,
                        )
                        .map_err(|e| Error::Invalid(e.to_string()))
                },
                &delivery,
                offer.delegation_budget,
            )
            .map_err(tool_error)?
            {
                Ok(next) => next,
                Err(denial) => return Ok(denied(denial)),
            };
            let handle = next.reopen(engine, &child).map_err(tool_error)?;
            let pending = Pending {
                handle,
                kind: Kind::Agent.as_str().into(),
                detail: json!({"role":role,"started_ms":engine.now()}),
            };
            return Ok(membership(
                ToolOutcome::pending("Message delivered.", pending).with_append(next.creation),
                &caller,
                &next.id,
                &next.role,
                child.term + 1,
            ));
        }
        engine.deliver(id, delivery).map_err(tool_error)?;
        Ok(ToolOutcome::ok("Message delivered."))
    }

    pub fn parameters() -> Value {
        json!({
            "type": "object",
            "properties": {
                "role": {"type": "string"},
                "task": {"type": "string", "minLength": 1},
            },
            "required": ["role", "task"],
            "additionalProperties": false,
        })
    }
}

impl Tool for DelegateTool {
    fn specialize(
        &self,
        declaration: &mut crate::configuration::Declaration,
        agent: &crate::configuration::AgentConfig,
    ) {
        if let crate::configuration::Declaration::Function { schema, .. } = declaration {
            schema["properties"]["role"]["enum"] = json!(agent.delegates());
        }
    }
    fn call(
        &self,
        context: &ToolContext,
        arguments: &Map<String, Value>,
    ) -> Result<ToolOutcome, ToolError> {
        let role = text_argument(arguments, "role").ok_or("missing delegate")?;
        let task = arguments
            .get("task")
            .and_then(Value::as_str)
            .ok_or("empty task")?;
        Self::launch(context, Some(role), task, Delegation::default())
    }
}

impl DelegateTool {
    pub fn launch(
        context: &ToolContext,
        role: Option<String>,
        task: &str,
        choices: Delegation<'_>,
    ) -> Result<ToolOutcome, ToolError> {
        if task.trim().is_empty() {
            return Err("empty task".into());
        }
        let saved = context.configuration().map_err(tool_error)?;
        let offered = saved.last_request.as_ref().ok_or("unrecorded delegation")?;
        let role = role
            .or_else(|| offered.delegates.first().cloned())
            .ok_or("missing delegate")?;
        let Some(version) = offered.delegate_versions.get(&role) else {
            return Ok(denied(Denial::new("role", "unauthorized delegate")));
        };
        let engine = &context.engine;
        let caller = engine
            .conversation(&context.conversation)
            .map_err(tool_error)?;
        let resources = Self::admitted(context, &caller, &saved, std::slice::from_ref(&role))?;
        let mut delegate = resources.registry.delegates[&role].clone();
        if let Some(model) = choices.model {
            delegate = match Self::select(&delegate, &resources, model) {
                Ok((selected, _)) => selected,
                Err(error) => {
                    return Ok(refused(
                        crate::read::failures::DELEGATE_MODEL,
                        error.message,
                    ));
                }
            };
        }
        if let Some(effort) = choices.reasoning {
            delegate = delegate.with_reasoning(effort).map_err(|e| e.to_string())?;
        }
        let opaque = AgentRoute::read(&choices.data).is_some_and(AgentRoute::encrypted);
        if opaque || choices.inherit_history {
            let target = delegate
                .resolve(&resources.registry, resources.policy.as_ref())
                .map_err(|e| e.to_string())?;
            let row = resources.registry.row(&target).map_err(|e| e.to_string())?;
            if target.binding != offered.resolved.binding
                || row.contract != offered.provider_model.contract
            {
                return Ok(ToolOutcome::destination_mismatch());
            }
        }
        let mut detail = json!({"role":role});
        let settings = || {
            let mut facts = saved.facts.clone();
            if let Some(create) = choices.isolate {
                facts.workspace = create().map_err(Error::Invalid)?;
                detail["workspace"] = json!(facts.workspace);
            }
            resources
                .delegated(&delegate, &facts, 1, 4)
                .map_err(|error| Error::Invalid(error.to_string()))
        };
        let mut spec = Agent::bind(delegate.clone());
        spec.delegate_version = Some(version.clone());
        spec.call = Some(context.call_id.clone());
        spec.workflow = helper_binding(&caller);
        let id = derived("agent", &caller.id, &context.call_id);
        let mut child = match prepare_delegate(
            engine,
            &caller,
            id,
            spec,
            settings,
            &assignment(task)?.data(choices.data),
            offered.delegation_budget,
        )
        .map_err(tool_error)?
        {
            Ok(child) => child,
            Err(denial) => return Ok(denied(denial)),
        };
        if choices.inherit_history {
            let cut = covered_by(engine, &caller.id, &context.invocation)
                .map_err(tool_error)?
                .ok_or("missing fork boundary")?;
            child.creation.entries[0]
                .metadata
                .insert(crate::branching::INHERIT.into(), cut.to_string());
        }
        let mut result = Map::new();
        result.insert("sub_agent_id".into(), child.id.clone().into());
        result.insert("role".into(), role.clone().into());
        if !opaque {
            result.insert("task".into(), task.into());
        }
        result.insert("status".into(), Lifecycle::Pending.as_str().into());
        if let Some(description) = choices.description {
            detail["description"] = description.into();
            detail["started_ms"] = engine.now().into();
        }
        if choices.wait {
            detail["request_message"] = context.request_message.clone().into();
            result.insert("wait_for_return".into(), true.into());
        }
        let pending = Pending {
            handle: child.id.clone(),
            kind: Kind::Agent.as_str().into(),
            detail,
        };
        Ok(membership(
            ToolOutcome::pending("Agent started", pending)
                .with_result(result)
                .with_append(child.creation),
            &caller,
            &child.id,
            &child.role,
            1,
        ))
    }
}
