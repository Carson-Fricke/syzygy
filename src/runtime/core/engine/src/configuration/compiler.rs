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
    ) -> Result<Compilation, ConfigError> {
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
        let prompt_version = digest(&blocks);
        let prompt_bytes = blocks.iter().map(|b| b.block.text.len()).sum();
        let mut add = |position, block| blocks.push(PositionedBlock { position, block });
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
                tools.push(tool.clone().install(support, &mut handlers)?)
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
            namespace: handlers.identity(),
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
            tool_versions: tools
                .iter()
                .map(|d| (d.name().to_string(), digest(d)))
                .collect(),
            prompt_version,
            prompt_bytes,
            declaration_bytes: serde_json::to_vec(&tools).expect("tool declarations").len(),
        };
        Ok(Compilation {
            blocks,
            tools,
            snapshot,
            history,
            handlers,
        })
    }
}

impl Resolution {
    pub(crate) fn notice(&self, next: &Self) -> Option<Notice> {
        (self.tool_versions != next.tool_versions || self.resolved.harness != next.resolved.harness)
            .then(|| Notice::ToolsChanged {
                from: self.resolved.harness.profile.clone(),
                to: next.resolved.harness.profile.clone(),
            })
    }
}
