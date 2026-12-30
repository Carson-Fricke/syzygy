use super::*;

pub trait HostPolicy: Send + Sync {
    /// Reject an identity that is not entitled to use this host.
    fn check_actor(&self, actor: &str) -> Result<(), String>;
    fn change(&self, actor: &str, previous: &AgentConfig, next: &AgentConfig)
    -> Result<(), String>;
    /// Whether `next` may bring another agent definition into a running
    /// conversation. A host allows it explicitly.
    fn replace(&self, _actor: &str, _: &AgentConfig, _: &AgentConfig) -> Result<(), String> {
        Err("this host keeps the definition a conversation began with".into())
    }
    /// The implementation is bound to a trusted actor by the host.
    fn authorize(&self, config: &AgentConfig, resolved: &Resolved) -> Result<(), String>;
    fn preference(&self, _: &ProviderBinding) -> i32 {
        0
    }
}
impl HarnessRegistry {
    pub fn register(&mut self, profile: Arc<dyn Profile>) -> Result<(), ConfigError> {
        if self.get(&profile.id()).is_some() {
            return Err(Layer::Host.rejects(format!("duplicate harness {}", profile.id())));
        }
        self.profiles.push(profile);
        Ok(())
    }
    pub fn get(&self, id: &str) -> Option<&dyn Profile> {
        self.profiles.iter().find(|p| p.id() == id).map(Arc::as_ref)
    }
}
/// A host may project an existing grant onto its application implementation.
pub type ToolRouting =
    fn(&str, &CapabilitySet, &mut Vec<String>, &mut Vec<ProviderTool>) -> Result<(), String>;

#[derive(Default, Clone)]
pub struct Registries {
    /// Facts belong to one provider, account and logical model.
    pub models: BTreeMap<(ProviderRef, AccountFingerprint, ModelRef), ModelFacts>,
    pub providers: BTreeMap<ProviderRef, ProviderSpec>,
    /// Host tool namespace and compaction action. Only selected handlers are installed.
    pub namespace: Option<Arc<crate::ToolSet>>,
    pub discovered: BTreeMap<(ProviderRef, AccountFingerprint), Vec<ProviderModel>>,
    pub accounts: Vec<Account>,
    pub harnesses: HarnessRegistry,
    pub plain: HarnessRef,
    pub tools: BTreeMap<String, RegisteredTool>,
    pub route_tools: Option<ToolRouting>,
    pub completion: Option<RegisteredTool>,
    pub phase_completion: Option<RegisteredTool>,
    pub system: BTreeMap<Capability, Vec<RegisteredTool>>,
    pub delegates: BTreeMap<AgentRef, AgentConfig>,
    pub hooks: BTreeSet<HookRef>,
    pub skills: BTreeMap<String, String>,
    pub tool_calling: BTreeSet<(ProviderRef, String)>,
}
#[derive(Clone)]
pub struct RegisteredTool {
    pub declaration: Declaration,
    pub handler: Arc<dyn Tool>,
    pub operation: crate::Operation,
}
impl Declaration {
    pub fn name(&self) -> &str {
        match self {
            Self::Function { name, .. }
            | Self::Freeform { name, .. }
            | Self::ProviderTyped { name, .. } => name,
        }
    }
}
impl Registries {
    pub fn register_model(&mut self, provider: &str, account: &str, facts: ModelFacts) {
        self.models.insert(
            (provider.into(), account.into(), facts.model.clone()),
            facts,
        );
    }
    pub fn facts(&self, resolved: &Resolved) -> Result<&ModelFacts, ConfigError> {
        self.models
            .get(&(
                resolved.binding.provider.clone(),
                resolved.binding.account.clone(),
                resolved.model.clone(),
            ))
            .ok_or_else(|| {
                Layer::Provider.rejects("missing facts for the resolved account and model")
            })
    }
    pub fn model_ids(&self) -> BTreeSet<&ModelRef> {
        self.models.keys().map(|(_, _, model)| model).collect()
    }

    pub fn candidates<'a>(
        &'a self,
        model: &'a str,
    ) -> impl Iterator<Item = (ProviderBinding, &'a ProviderModel)> {
        self.accounts.iter().flat_map(move |account| {
            let rows = self
                .providers
                .get(&account.provider)
                .filter(|spec| spec.id == account.provider)
                .and_then(|spec| match &spec.models {
                    ModelSource::Listed(rows) => Some(rows),
                    ModelSource::Discovered { .. } => self
                        .discovered
                        .get(&(account.provider.clone(), account.fingerprint.clone())),
                });
            rows.into_iter()
                .flatten()
                .filter(move |row| row.model == model)
                .map(move |row| {
                    (
                        ProviderBinding {
                            provider: account.provider.clone(),
                            account: account.fingerprint.clone(),
                            model_id: row.id.clone(),
                        },
                        row,
                    )
                })
        })
    }
    pub fn row(&self, resolved: &Resolved) -> Result<&ProviderModel, ConfigError> {
        self.candidates(&self.facts(resolved)?.model)
            .find(|(b, _)| b == &resolved.binding)
            .map(|(_, row)| row)
            .ok_or_else(|| Layer::Provider.rejects("missing account or model"))
    }
}
impl AgentConfig {
    pub fn resolve(
        &self,
        registries: &Registries,
        policy: &dyn HostPolicy,
    ) -> Result<Resolved, ConfigError> {
        self.validate()?;
        let model = self.model();
        if !registries.models.keys().any(|(_, _, id)| id == model) {
            return Err(Layer::Provider.rejects(format!("unknown model {model}")));
        }
        let config = self.settings()?;
        let selected = self.selected();
        let s = &self.selections;
        let spec = &self.spec;
        let pick = config.provider.value(selected.provider.as_ref());
        let effort = config.reasoning.value(selected.reasoning.as_ref());
        let reasoning = if effort.is_empty() {
            None
        } else {
            Some(effort.clone())
        };
        let tools = config
            .provider_tools
            .value(selected.provider_tools.as_ref());
        let speed = *config.speed.value(selected.speed.as_ref());
        let mut choices = registries
            .candidates(model)
            .filter(|(b, _)| match pick {
                ProviderPick::HostPreferred => true,
                ProviderPick::Named(id) => b.provider == *id,
            })
            .collect::<Vec<_>>();
        choices.sort_by_key(|(b, _)| {
            (
                std::cmp::Reverse(policy.preference(b)),
                b.provider.clone(),
                b.account.clone(),
                b.model_id.clone(),
            )
        });
        let mut failures = vec![];
        let mut denials = vec![];
        for (binding, row) in choices {
            let Some(facts) = registries.models.get(&(
                binding.provider.clone(),
                binding.account.clone(),
                model.clone(),
            )) else {
                continue;
            };
            if config
                .wire_contract
                .as_ref()
                .is_some_and(|pin| Some(pin) != row.contract.as_ref())
            {
                failures.push("wire contract");
                continue;
            }
            let harness = match config.harness.value(selected.harness.as_ref()) {
                HarnessPick::ModelDefault => &facts.default_harness,
                HarnessPick::Named(id) => id,
                HarnessPick::Plain => &registries.plain,
            };
            let profile = registries
                .harnesses
                .get(harness)
                .ok_or_else(|| Layer::Provider.rejects(format!("missing harness {harness}")))?;
            let variant = profile.variant(facts);
            let context_window = match config.context.value(selected.context.as_ref()) {
                ContextSize::ModelDefault => None,
                ContextSize::Tokens(size) if *size == facts.context_window => None,
                ContextSize::Tokens(size) => {
                    let most = facts.max_context_window.unwrap_or(facts.context_window);
                    if *size == 0 || *size > most {
                        failures.push("context window");
                        continue;
                    }
                    Some(*size)
                }
            };
            let window = context_window.unwrap_or(facts.context_window);
            let (capabilities, tools, application_tools) =
                self.grants(registries, harness, profile.supports_plan_mode(), tools)?;

            let support = &row.support;
            let mut calls = !application_tools.is_empty()
                || !capabilities.0.is_empty()
                || spec.completion == Some(CompletionMode::Explicit);
            if let ModelSetting::Any { requires, .. } = &spec.model {
                calls |= requires.tool_calling;
                if requires.min_context.is_some_and(|n| n > window)
                    || !requires.media.iter().all(|m| support.media.contains(m))
                    || !requires
                        .provider_tools
                        .iter()
                        .all(|t| support.provider_tools.contains(t))
                {
                    failures.push("model requirements");
                    continue;
                }
            }
            if calls
                && !registries
                    .tool_calling
                    .contains(&(binding.provider.clone(), row.id.clone()))
            {
                failures.push("tool calling");
                continue;
            }
            if reasoning.as_ref().is_some_and(|effort| {
                !support.reasoning.contains(effort) || !facts.reasoning.contains(effort)
            }) {
                failures.push("reasoning");
                continue;
            }
            if !tools
                .iter()
                .all(|t| support.provider_tools.contains(&t.kind()))
            {
                failures.push("provider tools");
                continue;
            }
            if speed == Speed::Fast && !support.fast {
                failures.push("fast mode");
                continue;
            }
            let compaction = match self.compaction() {
                Compaction::None => Compaction::None,
                Compaction::Summary { threshold } => Compaction::Summary {
                    threshold: Setting::Fixed(*threshold.value(self.threshold())),
                },
            };
            let resolved = Resolved {
                model: model.clone(),
                binding,
                harness: HarnessBinding {
                    profile: harness.clone(),
                    version: profile.version().into(),
                    variant: variant.clone(),
                },
                reasoning: reasoning.clone().or_else(|| {
                    profile
                        .preferred_effort(facts)
                        .filter(|e| {
                            support.reasoning.iter().any(|s| s == e)
                                && facts.reasoning.iter().any(|s| s == e)
                        })
                        .map(str::to_owned)
                }),
                fast: speed == Speed::Fast
                    || speed == Speed::ModelDefault && facts.default_fast && support.fast,
                context_window,
                permissions: spec.permissions.value(s.permissions.as_ref()).to_owned(),
                compaction,
                capabilities: capabilities.clone(),
                application_tools: application_tools.clone(),
                provider_tools: tools.to_vec(),
                skills: spec.skills.value(s.skills.as_ref()).0.clone(),
            };
            for (kind, names) in [
                ("tool", resolved.application_tools.as_slice()),
                ("skill", &resolved.skills),
                ("hook", &spec.hooks),
                ("delegate", self.delegates()),
            ] {
                for name in names {
                    let found = match kind {
                        "tool" => registries.tools.contains_key(name),
                        "skill" => registries.skills.contains_key(name),
                        "hook" => registries.hooks.contains(name),
                        _ => registries.delegates.contains_key(name),
                    };
                    if !found {
                        return Err(Layer::Host.rejects(format!("missing {kind} {name}")));
                    }
                }
            }
            if let Err(reason) = policy.authorize(self, &resolved) {
                denials.push(reason);
                continue;
            }
            return Ok(resolved);
        }
        if !denials.is_empty() {
            return Err(Layer::Host.rejects(denials.join(", ")));
        }
        Err(Layer::Provider.rejects(if failures.is_empty() {
            format!("no account for {model} via {pick:?}")
        } else {
            format!("unsupported for {model}: {}", failures.join(", "))
        }))
    }
    pub fn choices(
        &self,
        registries: &Registries,
        policy: &dyn HostPolicy,
    ) -> BTreeMap<ModelRef, Result<Resolved, ConfigError>> {
        registries
            .model_ids()
            .into_iter()
            .map(|id| {
                let choice = if id == self.model() {
                    Ok(self.clone())
                } else {
                    self.with_model(id.clone())
                };
                (
                    id.clone(),
                    choice.and_then(|c| {
                        c.compile(registries, policy, &[], vec![], false)
                            .map(|p| p.snapshot.resolved)
                    }),
                )
            })
            .collect()
    }
}

impl AgentConfig {
    fn grants(
        &self,
        registries: &Registries,
        harness: &str,
        supports_plan: bool,
        tools: &[ProviderTool],
    ) -> Result<(CapabilitySet, Vec<ProviderTool>, Vec<String>), ConfigError> {
        let spec = &self.spec;
        let s = &self.selections;
        let mut capabilities = spec.capabilities.value(s.capabilities.as_ref()).clone();
        if !self.delegates().is_empty() {
            capabilities.0.insert(Capability::SubAgents);
        }
        // Planning is an operator choice. Keep the original grants so
        // leaving the mode restores exactly the previously allowed tools.
        if !supports_plan {
            capabilities.0.remove(&Capability::Plan);
        }
        let planning = capabilities.contains(Capability::Plan);
        let mut tools = if planning { vec![] } else { tools.to_vec() };
        if planning {
            capabilities.0.retain(|c| {
                matches!(
                    c,
                    Capability::Plan
                        | Capability::Search
                        | Capability::ReadFiles
                        | Capability::ViewImages
                        | Capability::OperatorInput
                )
            });
        }
        let mut application_tools = spec
            .application_tools
            .value(s.application_tools.as_ref())
            .0
            .clone();
        if planning {
            application_tools.clear();
        } else if let Some(route) = registries.route_tools {
            route(harness, &capabilities, &mut application_tools, &mut tools)
                .map_err(|e| Layer::Host.rejects(e))?;
        }
        Ok((capabilities, tools, application_tools))
    }
}
