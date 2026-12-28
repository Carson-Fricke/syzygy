//! Pure resolution and composition. The engine journals the snapshot before use.
use super::*;
use crate::{Operation, ToolContext, ToolError, ToolOutcome, ToolSet, ToolSpec};
use serde_json::{Map, json};
use syzygy_runtime_contracts::model::ModelItem;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PositionedBlock {
    pub position: u64,
    pub block: Block,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Resolution {
    pub resolved: Resolved,
    pub catalog: ModelFacts,
    pub provider_model: ProviderModel,
    pub needs: WireNeeds,
    pub delegates: Vec<AgentRef>,
    pub delegation_budget: u64,
    pub delegate_versions: BTreeMap<AgentRef, String>,
    pub tool_versions: Vec<(String, String)>,
    pub namespace: (String, String),
    pub prompt_version: String,
    pub prompt_bytes: usize,
    pub declaration_bytes: usize,
    /// The instructions that apply when they were added after the head, by
    /// content. The head then keeps the ones the conversation began with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appended: Option<String>,
}

fn digest(value: &impl Serialize) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(crate::canonical_json(&json!(value)).as_bytes());
    format!("{digest:x}")
}

/// Rendered material is local to this compilation, never a configuration record.
pub struct Compilation {
    pub blocks: Vec<PositionedBlock>,
    pub tools: Vec<Declaration>,
    pub snapshot: Resolution,
    pub history: Vec<ModelItem>,
    pub handlers: Arc<ToolSet>,
    /// The effort the request names, and the changes the conversation reads
    /// at their positions.
    pub reasoning: Option<ReasoningEffort>,
    pub efforts: Vec<(u64, ReasoningEffort)>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FactChange {
    pub facts: Facts,
    pub changed: Vec<FactKind>,
}
#[derive(Clone, Debug, PartialEq)]
pub enum ContextEvent {
    Facts(FactChange),
    Notice(Notice),
    /// The reasoning effort changed and the provider keeps the context.
    Reasoning {
        from: Option<ReasoningEffort>,
        to: ReasoningEffort,
    },
    /// The author's instructions changed and the provider keeps the context.
    Guidance {
        from: Arc<AgentConfig>,
        to: Arc<AgentConfig>,
    },
}

/// What makes the next request process the conversation again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Reprocess {
    /// Another provider or account receives the conversation.
    Destination,
    Model,
    Harness,
    Instructions,
    Tools,
}

impl Compilation {
    pub(crate) fn typed_tools(&self) -> BTreeMap<String, String> {
        self.tools
            .iter()
            .filter_map(|tool| match tool {
                Declaration::ProviderTyped { name, kind } => Some((name.clone(), kind.clone())),
                _ => None,
            })
            .collect()
    }
}

impl Facts {
    pub fn changes(&self, previous: Option<&Self>) -> Vec<FactKind> {
        let mut changes = vec![];
        macro_rules! check{($($f:ident:$k:ident),+)=>{$(if previous.is_none_or(|old|old.$f!=self.$f){changes.push(FactKind::$k);})+}}
        check!(workspace:Workspace,shell:Shell,platform:Platform,date:Date,timezone:Timezone,git:Git,permissions:Permissions);
        changes
    }
}
impl From<NativeTool> for RegisteredTool {
    fn from(t: NativeTool) -> Self {
        let operation = match t.capability {
            Capability::Shell => Operation::Execute,
            Capability::ReadFiles | Capability::Search | Capability::ViewImages => Operation::Read,
            Capability::WriteFiles | Capability::Plan => Operation::Write,
            Capability::SubAgents | Capability::OperatorInput => Operation::Interact,
        };
        Self {
            declaration: t.declaration,
            handler: t.handler,
            operation,
        }
    }
}

struct BoundTool(Arc<dyn Tool>);
impl Tool for BoundTool {
    fn independent(&self, arguments: &Map<String, Value>) -> bool {
        self.0.independent(arguments)
    }

    fn call(
        &self,
        context: &ToolContext,
        args: &Map<String, Value>,
    ) -> Result<ToolOutcome, ToolError> {
        self.0.call(context, args)
    }
}
impl RegisteredTool {
    fn install(
        self,
        support: &Support,
        handlers: &mut ToolSet,
    ) -> Result<Declaration, ConfigError> {
        let mut d = self.declaration;
        if let Declaration::Freeform {
            name, description, ..
        } = &d
            && !support.freeform_tools
        {
            d = Declaration::Function {
                name: name.clone(),
                description: description.clone(),
                schema: json!({"type":"object","properties":{"input":{"type":"string"}},"required":["input"],"additionalProperties":false}),
                strict: true,
            };
        }
        let operation = self.operation;
        let handler = BoundTool(self.handler);
        match &d {
            Declaration::Function {
                name,
                description,
                schema,
                strict,
            } => handlers.add(
                ToolSpec {
                    name: name.clone(),
                    description: description.clone(),
                    parameters: schema.clone(),
                    strict: *strict,
                    operation,
                },
                handler,
            ),
            Declaration::Freeform {
                name,
                description,
                grammar,
            } => handlers.add_freeform(name, description, grammar.clone(), operation, handler),
            Declaration::ProviderTyped { name, kind } => {
                if !support.provider_typed_tools.contains(kind) {
                    return Err(Layer::Provider.rejects(format!("unsupported native tool {kind}")));
                }
                handlers.add(
                    ToolSpec {
                        name: name.clone(),
                        description: kind.clone(),
                        parameters: json!({"type":"object"}),
                        strict: false,
                        operation,
                    },
                    handler,
                )
            }
        }
        .map_err(|err| Layer::Host.rejects(err.to_string()))?;
        Ok(d)
    }
}

fn skill(registry: &Registries, name: &str) -> Result<String, ConfigError> {
    registry
        .skills
        .get(name)
        .cloned()
        .ok_or_else(|| Layer::Host.rejects(format!("missing skill {name}")))
}

/// The instructions and skills of `config`, in the order the model reads them.
fn guidance(
    config: &AgentConfig,
    registry: &Registries,
    lazy: bool,
) -> Result<Vec<String>, ConfigError> {
    let (instructions, skills) = config.guidance();
    let (Instructions::OnHarness(text) | Instructions::Own(text)) = instructions;
    let mut texts = vec![text.clone()];
    for name in skills.iter().filter(|_| !lazy) {
        texts.push(skill(registry, name)?);
    }
    texts.retain(|text| !text.is_empty());
    Ok(texts)
}

impl AgentConfig {
    pub fn compile(
        &self,
        registry: &Registries,
        policy: &dyn HostPolicy,
        events: &[(u64, ContextEvent)],
        history: Vec<ModelItem>,
        phase: bool,
    ) -> Result<Compilation, ConfigError> {
        let resolved = self.resolve(registry, policy)?;
        let provider_model = registry.row(&resolved)?.clone();
        let profile = registry
            .harnesses
            .get(&resolved.harness.profile)
            .ok_or_else(|| Layer::Host.rejects("missing profile"))?;
        let variant = &resolved.harness.variant;
        let needs = profile.needs(variant);
        let mut selected = BTreeMap::new();
        // A phase's assigned skills are part of its task. Deliver their
        // contents even if the model never calls the profile's skill tool.
        // The profile can still offer other workspace skills on demand.
        if !phase {
            for name in &resolved.skills {
                selected.insert(name.clone(), skill(registry, name)?);
            }
        }
        let skills = profile.skill_tool(self, &selected);
        let lazy = !phase && skills.is_some();
        let mut blocks = vec![];
        let mut add = |position, block| blocks.push(PositionedBlock { position, block });
        if let Instructions::OnHarness(_) = &self.spec.instructions
            && let Some(prompt) = profile.prompt(variant)
        {
            add(0, prompt)
        }
        // Instructions added later leave the head as the model first read it.
        let head = events.iter().find_map(|(_, event)| match event {
            ContextEvent::Guidance { from, .. } => Some(from.as_ref()),
            _ => None,
        });
        for text in guidance(head.unwrap_or(self), registry, lazy)? {
            add(
                0,
                Block {
                    role: Role::Instruction,
                    text,
                },
            )
        }
        let appended = match head {
            Some(_) => Some(digest(&guidance(self, registry, lazy)?)),
            None => None,
        };
        let prompt_version = digest(&blocks);
        let prompt_bytes = blocks.iter().map(|b| b.block.text.len()).sum();
        let mut add = |position, block| blocks.push(PositionedBlock { position, block });
        // A model with a known default is asked for it by name.
        let catalog = registry.models[&resolved.model].clone();
        let mut reasoning = resolved.reasoning.clone();
        reasoning = reasoning.or(catalog.default_reasoning.clone());
        let mut efforts = vec![];
        let mut prior_modes = Vec::new();
        for (position, event) in events {
            match event {
                ContextEvent::Reasoning { from, to } => {
                    if efforts.is_empty() {
                        reasoning = from.clone();
                    }
                    efforts.push((*position, to.clone()))
                }
                ContextEvent::Guidance { to, .. } => add(
                    *position,
                    profile.notice(&Notice::InstructionsChanged {
                        text: guidance(to, registry, lazy)?.join("\n\n"),
                    }),
                ),
                ContextEvent::Facts(change) => {
                    for block in profile.context(&change.facts, &change.changed, self, &prior_modes)
                    {
                        add(*position, block)
                    }
                    if change.changed.contains(&FactKind::Permissions) {
                        prior_modes.push(change.facts.permissions);
                    }
                }
                ContextEvent::Notice(notice) => add(*position, profile.notice(notice)),
            }
        }
        let support = &provider_model.support;
        let mut native = BTreeMap::<Capability, Vec<RegisteredTool>>::new();
        for tool in profile.tools(Some(self), variant, &resolved.capabilities, support) {
            if !resolved.capabilities.contains(tool.capability) {
                return Err(Layer::Host.rejects("profile offered ungranted capability"));
            }
            native.entry(tool.capability).or_default().push(tool.into());
        }
        let mut handlers = registry
            .namespace
            .as_ref()
            .map_or_else(ToolSet::top_level, |t| t.empty_catalog());
        let mut tools = vec![];
        for cap in resolved.capabilities.iter() {
            let family = native
                .remove(&cap)
                .or_else(|| registry.system.get(&cap).cloned())
                .filter(|f| !f.is_empty())
                .ok_or_else(|| Layer::Host.rejects(format!("missing {cap:?} handlers")))?;
            for mut tool in family {
                if cap == Capability::SubAgents
                    && let Declaration::Function { schema, .. } = &mut tool.declaration
                    && let Some(field) = schema.pointer_mut("/properties/role")
                {
                    field["enum"] = json!(self.delegates());
                }
                tools.push(tool.install(support, &mut handlers)?)
            }
        }
        if let Some((text, tool)) = skills {
            let position = events.first().map_or(0, |(p, _)| *p);
            add(
                position,
                Block {
                    role: Role::Instruction,
                    text,
                },
            );
            blocks.sort_by_key(|b| b.position);
            tools.push(tool.install(support, &mut handlers)?);
        }
        self.install_application_tools(
            registry,
            &resolved,
            support,
            phase,
            &mut tools,
            &mut handlers,
        )?;
        let mut handlers = Arc::new(handlers);
        if let Some(package) = profile.package(variant, &tools, handlers.clone()) {
            let mut exposed = ToolSet::top_level();
            tools.clear();
            for tool in package {
                let declaration = tool.install(support, &mut exposed)?;
                if let Some(group) = profile.tool_namespace(variant, declaration.name()) {
                    exposed.group(declaration.name(), group);
                }
                tools.push(declaration)
            }
            handlers = Arc::new(exposed)
        }
        let snapshot = Resolution {
            namespace: handlers.identity(),
            catalog,
            resolved,
            provider_model,
            needs,
            delegates: self.delegates().to_owned(),
            delegation_budget: self.delegation_budget(),
            delegate_versions: self
                .delegates()
                .iter()
                .map(|id| (id.clone(), registry.delegates[id].version()))
                .collect(),
            tool_versions: tools
                .iter()
                .map(|d| (d.name().to_string(), digest(d)))
                .collect(),
            prompt_version,
            prompt_bytes,
            appended,
            declaration_bytes: serde_json::to_vec(&tools).expect("tool declarations").len(),
        };
        Ok(Compilation {
            blocks,
            tools,
            snapshot,
            history,
            handlers,
            reasoning,
            efforts,
        })
    }
}

impl Resolution {
    /// The model's facts with the context window this request chose.
    pub fn facts(&self) -> ModelFacts {
        let mut facts = self.catalog.clone();
        if let Some(window) = self.resolved.context_window {
            facts.context_window = window;
        }
        facts
    }
    /// Whether the same model at the same account reads the conversation
    /// through the same harness.
    fn continues(&self, next: &Self) -> bool {
        let (a, b) = (&self.resolved, &next.resolved);
        a.model == b.model && a.binding == b.binding && a.harness == b.harness
    }
    fn appends(&self, next: &Self, change: Increment) -> bool {
        self.continues(next) && next.provider_model.support.incremental.contains(&change)
    }
    /// The effort requests ask for: the chosen one or the model's default.
    pub fn effort(&self) -> Option<&ReasoningEffort> {
        let chosen = self.resolved.reasoning.as_ref();
        chosen.or(self.catalog.default_reasoning.as_ref())
    }
    /// The effort `next` changes to where the provider can append the change.
    fn appended_effort(&self, next: &Self) -> Option<ReasoningEffort> {
        next.effort()
            .filter(|_| self.appends(next, Increment::Reasoning))
            .cloned()
    }
    /// Whether the provider can append `next`'s instructions. The harness's
    /// own prompt cannot be added or taken away later.
    fn appends_guidance(&self, was: &AgentConfig, next: &Self, now: &AgentConfig) -> bool {
        std::mem::discriminant(was.guidance().0) == std::mem::discriminant(now.guidance().0)
            && self.appends(next, Increment::Instructions)
    }
    fn changes_tools(&self, next: &Self) -> bool {
        self.tool_versions != next.tool_versions
            || self.resolved.provider_tools != next.resolved.provider_tools
    }

    /// Record at `position` what a request under `next` changes after one
    /// under `self`. A change the provider can append leaves the context as
    /// it was sent. Any other starts over from the current settings.
    pub(crate) fn follow(
        &self,
        was: &AgentConfig,
        next: &Self,
        now: &AgentConfig,
        position: u64,
        events: &mut Vec<(u64, ContextEvent)>,
    ) {
        if self.tool_versions != next.tool_versions
            || self.resolved.harness != next.resolved.harness
        {
            events.push((
                position,
                ContextEvent::Notice(Notice::ToolsChanged {
                    from: self.resolved.harness.profile.clone(),
                    to: next.resolved.harness.profile.clone(),
                }),
            ));
        }
        let continues = self.continues(next);
        let changed = self.effort() != next.effort();
        match self.appended_effort(next) {
            Some(to) if changed => events.push((
                position,
                ContextEvent::Reasoning {
                    from: self.effort().cloned(),
                    to,
                },
            )),
            _ if changed || !continues => {
                events.retain(|(_, event)| !matches!(event, ContextEvent::Reasoning { .. }))
            }
            _ => {}
        }
        let changed = was.guidance() != now.guidance();
        if changed && self.appends_guidance(was, next, now) {
            events.push((
                position,
                ContextEvent::Guidance {
                    from: Arc::new(was.clone()),
                    to: Arc::new(now.clone()),
                },
            ))
        } else if changed || !continues {
            events.retain(|(_, event)| !matches!(event, ContextEvent::Guidance { .. }))
        }
    }

    /// Why a request under `next` would process the conversation again after
    /// one under `self`. Speed is a request option. Reasoning is a request
    /// option or an appended effort item. Neither rewrites earlier messages.
    pub fn reprocessing(
        &self,
        was: &AgentConfig,
        next: &Self,
        now: &AgentConfig,
    ) -> Vec<Reprocess> {
        let (a, b) = (&self.resolved, &next.resolved);
        let causes = [
            (
                Reprocess::Destination,
                a.binding.provider != b.binding.provider || a.binding.account != b.binding.account,
            ),
            (Reprocess::Model, a.model != b.model),
            (Reprocess::Harness, a.harness != b.harness),
            (
                Reprocess::Instructions,
                was.guidance() != now.guidance() && !self.appends_guidance(was, next, now),
            ),
            (Reprocess::Tools, self.changes_tools(next)),
        ];
        causes
            .into_iter()
            .filter_map(|(cause, applies)| applies.then_some(cause))
            .collect()
    }
}

impl AgentConfig {
    fn install_application_tools(
        &self,
        registry: &Registries,
        resolved: &Resolved,
        support: &Support,
        phase: bool,
        tools: &mut Vec<Declaration>,
        handlers: &mut ToolSet,
    ) -> Result<(), ConfigError> {
        let completion = if phase {
            Some(&registry.phase_completion)
        } else if self.spec.completion == Some(CompletionMode::Explicit) {
            Some(&registry.completion)
        } else {
            None
        };
        if let Some(handler) = completion {
            let tool = handler
                .as_ref()
                .ok_or_else(|| Layer::Host.rejects("missing completion handler"))?;
            let name = tool.declaration.name();
            // A host can already advertise its completion tool in a specific position.
            if resolved.application_tools.iter().any(|n| n == name) {
                let registered = &registry.tools[name];
                if !std::sync::Arc::ptr_eq(&tool.handler, &registered.handler)
                    || tool.declaration != registered.declaration
                    || tool.operation != registered.operation
                {
                    return Err(Layer::Host.rejects("conflicting completion handler"));
                }
            } else {
                tools.push(tool.clone().install(support, handlers)?)
            }
        }
        for name in &resolved.application_tools {
            let tool = &registry.tools[name];
            if tool.declaration.name() != name
                || !matches!(tool.declaration, Declaration::Function { .. })
            {
                return Err(
                    Layer::Host.rejects(format!("invalid application declaration for {name}"))
                );
            }
            tools.push(tool.clone().install(support, handlers)?)
        }
        for ability in &resolved.provider_tools {
            let Some(name) = registry.provider_tool_name.map(|name| name(ability)) else {
                continue;
            };
            if tools.iter().any(|tool| tool.name() == name) {
                return Err(Layer::Host.rejects(format!("duplicate provider tool {name}")));
            }
        }
        Ok(())
    }
}
