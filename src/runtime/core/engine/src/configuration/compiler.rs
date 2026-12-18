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
        let snapshot = Resolution {
            catalog: registry.models[&resolved.model].clone(),
            resolved,
            provider_model,
            needs,
            delegates: self.delegates().to_owned(),
            delegation_budget: self.delegation_budget(),
            blocks,
            tools,
        };
        Ok(Prepared {
            snapshot,
            history,
            handlers: Arc::new(handlers),
        })
    }
}
