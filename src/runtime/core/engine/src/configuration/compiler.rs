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
    pub blocks: Vec<PositionedBlock>,
    pub tools: Vec<Declaration>,
}
pub struct Prepared {
    pub snapshot: Resolution,
    pub history: Vec<ModelItem>,
    pub handlers: Arc<ToolSet>,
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
}

impl Resolution {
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

impl AgentConfig {
    pub fn compile(
        &self,
        registry: &Registries,
        policy: &dyn HostPolicy,
        events: &[(u64, ContextEvent)],
        history: Vec<ModelItem>,
        phase: bool,
    ) -> Result<Prepared, ConfigError> {
        let resolved = self.resolve(registry, policy)?;
        let provider_model = registry.row(&resolved)?.clone();
        let profile = registry
            .harnesses
            .get(&resolved.harness.profile)
            .ok_or_else(|| Layer::Host.rejects("missing profile"))?;
        let variant = &resolved.harness.variant;
        let needs = profile.needs(variant);
        let mut blocks = vec![];
        let mut add = |position, block| blocks.push(PositionedBlock { position, block });
        let instruction = match &self.spec.instructions {
            Instructions::OnHarness(text) => {
                if let Some(prompt) = profile.prompt(variant) {
                    add(0, prompt)
                }
                text
            }
            Instructions::Own(text) => text,
        };
        if !instruction.is_empty() {
            add(
                0,
                Block {
                    role: Role::Instruction,
                    text: instruction.clone(),
                },
            )
        }
        for name in &resolved.skills {
            add(
                0,
                Block {
                    role: Role::Instruction,
                    text: registry.skills[name].clone(),
                },
            )
        }
        for (position, event) in events {
            match event {
                ContextEvent::Facts(change) => {
                    for block in profile.context(&change.facts, &change.changed) {
                        add(*position, block)
                    }
                }
                ContextEvent::Notice(notice) => add(*position, profile.notice(notice)),
            }
        }
        let support = &provider_model.support;
        let mut native = BTreeMap::<Capability, Vec<RegisteredTool>>::new();
        for tool in profile.tools(variant, &resolved.capabilities, support) {
            if !resolved.capabilities.contains(tool.capability) {
                return Err(Layer::Host.rejects("profile offered ungranted capability"));
            }
            native.entry(tool.capability).or_default().push(tool.into());
        }
        let mut handlers = ToolSet::top_level();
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
                {
                    for key in ["subagent_type", "role"] {
                        if let Some(field) = schema.pointer_mut(&format!("/properties/{key}")) {
                            field["enum"] = json!(self.delegates());
                        }
                    }
                }
                tools.push(tool.install(support, &mut handlers)?)
            }
        }
        let completion = if phase {
            Some(&registry.phase_completion)
        } else if self.spec.completion == Some(CompletionMode::Explicit) {
            Some(&registry.completion)
        } else {
            None
        };
        if let Some(tool) = completion {
            tools.push(
                tool.clone()
                    .ok_or_else(|| Layer::Host.rejects("missing completion handler"))?
                    .install(support, &mut handlers)?,
            )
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
            tools.push(tool.clone().install(support, &mut handlers)?)
        }
        for ability in &resolved.provider_tools {
            let name = match ability {
                ProviderTool::WebSearch { .. } => "web_search",
                ProviderTool::WebFetch => "web_fetch",
                ProviderTool::CodeExecution => "code_execution",
            };
            if tools.iter().any(|tool| tool.name() == name) {
                return Err(Layer::Host.rejects(format!("duplicate provider tool {name}")));
            }
        }
        let mut handlers = Arc::new(handlers);
        if let Some(package) = profile.package(variant, &tools, handlers.clone()) {
            let mut exposed = ToolSet::top_level();
            tools.clear();
            for tool in package {
                tools.push(tool.install(support, &mut exposed)?)
            }
            handlers = Arc::new(exposed)
        }
        let snapshot = Resolution {
            catalog: registry.models[&resolved.model].clone(),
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
            blocks,
            tools,
        };
        Ok(Prepared {
            snapshot,
            history,
            handlers,
        })
    }
}

/// An application can bind a fresh catalog to each assignment. The compiler
/// checks its declarations before the engine admits the request.
pub struct Registration {
    pub config: AgentConfig,
    pub registry: Registries,
    pub policy: Arc<dyn HostPolicy>,
    pub actor: String,
    pub model: crate::Model,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AssignmentSnapshot {
    pub spec: SpecHash,
    pub effective: Resolution,
    pub actor: String,
    pub namespace: String,
    pub description: String,
}

impl Registration {
    pub(crate) fn prepare(
        self,
        catalog: &ToolSet,
    ) -> Result<(crate::Model, AssignmentSnapshot, Arc<ToolSet>), crate::Error> {
        let mut model = self.model;
        let prepared =
            self.config
                .compile(&self.registry, self.policy.as_ref(), &[], vec![], false)?;
        self.policy
            .check_actor(&self.actor)
            .map_err(|s| Layer::Host.rejects(s))?;
        let resolved = &prepared.snapshot.resolved;
        if model.provider.binding(&model.profile) != resolved.binding
            || model.provider.wire() != prepared.snapshot.provider_model.wire
        {
            return Err(crate::Error::Invalid(
                "unexpected application binding".into(),
            ));
        }
        let blocks = prepared
            .snapshot
            .blocks
            .iter()
            .map(|b| b.block.text.as_str())
            .collect::<Vec<_>>();
        model.options.instructions = if blocks.is_empty() {
            None
        } else {
            Some(blocks.join("\n\n"))
        };
        model.options.provider_model = Some(Arc::new(prepared.snapshot.provider_model.clone()));
        model.options.reasoning_effort = resolved.reasoning.clone();
        model.options.provider_tools = resolved.provider_tools.clone();
        model.options.typed_tools = prepared.snapshot.typed_tools();
        let (namespace, description) = catalog.identity();
        let snapshot = AssignmentSnapshot {
            spec: self.config.spec_hash.clone(),
            effective: prepared.snapshot,
            actor: self.actor,
            namespace,
            description,
        };
        let handlers = snapshot.bind(catalog).map_err(crate::Error::host)?;
        Ok((model, snapshot, handlers))
    }
}
impl AssignmentSnapshot {
    /// Rebind only declarations present at admission. Never execute an
    /// expanded or changed catalog after interruption.
    pub(crate) fn bind(&self, catalog: &ToolSet) -> Result<Arc<ToolSet>, crate::HostError> {
        if catalog.identity() != (self.namespace.clone(), self.description.clone()) {
            return Err("application namespace changed".into());
        }
        let mut handlers = catalog.empty_catalog();
        let mut available = catalog
            .registered()
            .map(|t| (t.declaration.name().to_owned(), t))
            .collect::<BTreeMap<_, _>>();
        for declaration in &self.effective.tools {
            let tool = available
                .remove(declaration.name())
                .filter(|t| &t.declaration == declaration)
                .ok_or_else(|| {
                    format!("missing original declaration for {}", declaration.name())
                })?;
            tool.install(&self.effective.provider_model.support, &mut handlers)?;
        }
        Ok(Arc::new(handlers))
    }
}
