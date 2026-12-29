//! Bind a host-supplied profile, verified model grants and an application tool catalog.
use super::*;
use crate::{HostError, Model, ToolSet};

struct ApplicationPolicy {
    actor: String,
    bindings: BTreeMap<String, ProviderBinding>,
}
impl HostPolicy for ApplicationPolicy {
    fn check_actor(&self, actor: &str) -> Result<(), String> {
        if !actor.is_empty() && actor == self.actor {
            Ok(())
        } else {
            Err("invalid application actor".into())
        }
    }
    fn change(&self, actor: &str, _: &AgentConfig, _: &AgentConfig) -> Result<(), String> {
        self.check_actor(actor)
    }
    fn authorize(&self, _: &AgentConfig, r: &Resolved) -> Result<(), String> {
        if self.bindings.get(&r.model) == Some(&r.binding) {
            Ok(())
        } else {
            Err("unregistered account".into())
        }
    }
}

/// An authenticated model grant. The host supplies an explicit identity and
/// deployment limits for every entry in the author’s model list.
pub struct Grant {
    pub binding: ProviderBinding,
    pub key: ModelRef,
    pub model: Model,
    pub summary: Option<crate::Compaction>,
    pub reasoning: Vec<String>,
}

impl Resources {
    /// Bind a host's authenticated models and tool catalog to a supplied profile.
    /// A model's summary override is transferred to the profile once.
    pub fn from_grants(
        actor: String,
        config: AgentConfig,
        facts: Facts,
        tools: Arc<ToolSet>,
        grants: Vec<Grant>,
        profile: impl FnOnce(BTreeMap<ModelRef, crate::Compaction>) -> Arc<dyn Profile>,
    ) -> Result<Self, HostError> {
        let mut registry = Registries {
            namespace: Some(tools.clone()),
            ..Default::default()
        };
        let mut summaries = BTreeMap::new();
        let mut providers = BTreeMap::new();
        let mut bindings = BTreeMap::new();
        for Grant {
            binding,
            key,
            model,
            summary,
            reasoning,
        } in grants
        {
            let selected = config.model() == &key;
            let provider = binding.provider.clone();
            if model
                .provider
                .model_id()
                .is_some_and(|id| id != binding.model_id)
                || model.provider.connection() != binding.account
                || bindings.insert(key.clone(), binding.clone()).is_some()
            {
                return Err("inconsistent model grant".into());
            }
            let support = model.provider.support();
            let row = ProviderModel {
                model: key.clone(),
                id: binding.model_id.clone(),
                wire: model.provider.wire(),
                support: Support {
                    reasoning: reasoning.clone(),
                    ..support
                },
            };
            let context_window = summary
                .as_ref()
                .map_or(0, |s| s.policy.window_tokens as u32);
            if let Some(s) = summary {
                summaries.insert(key.clone(), s);
            }
            registry.register_model(
                &binding.provider,
                &binding.account,
                ModelFacts {
                    model: key,
                    family: Family::Other(provider.clone()),
                    default_harness: Default::default(),
                    context_window,
                    max_context_window: None,
                    output_limit: model.options.max_output_tokens.unwrap_or_default(),
                    reasoning,
                    default_reasoning: None,
                    default_fast: false,
                },
            );
            let account = Account {
                provider: provider.clone(),
                fingerprint: binding.account.clone(),
            };
            if !registry.accounts.contains(&account) {
                registry.accounts.push(account);
            }
            if !registry.providers.contains_key(&provider) {
                registry.providers.insert(
                    provider.clone(),
                    ProviderSpec {
                        id: provider.clone(),
                        endpoint: "session:/".parse()?,
                        auth: AuthKind::Session,
                        models: ModelSource::Listed(vec![]),
                    },
                );
            }
            let ModelSource::Listed(rows) =
                &mut registry.providers.get_mut(&provider).unwrap().models
            else {
                unreachable!()
            };
            rows.push(row);
            registry
                .tool_calling
                .insert((provider, binding.model_id.clone()));
            // Two named profiles can use the same account and wire model with
            // different output limits. Bind the selected profile independent of order.
            if selected {
                providers.insert(binding, model);
            } else {
                providers.entry(binding).or_insert(model);
            }
        }
        let profile = profile(summaries);
        registry.plain = profile.id();
        for model in registry.models.values_mut() {
            model.default_harness.clone_from(&registry.plain);
        }
        registry.harnesses.register(profile)?;
        for tool in tools.registered() {
            let name = tool.declaration.name().to_owned();
            if matches!(tool.declaration, Declaration::Freeform { .. }) {
                let capability = match tool.operation {
                    crate::Operation::Write => Capability::WriteFiles,
                    crate::Operation::Execute => Capability::Shell,
                    _ => return Err("unsupported freeform operation".into()),
                };
                registry.system.entry(capability).or_default().push(tool);
            } else if registry.tools.insert(name, tool).is_some() {
                return Err("duplicate tool".into());
            }
        }
        Ok(Resources {
            actor: actor.clone(),
            registry: Arc::new(registry),
            policy: Arc::new(ApplicationPolicy { actor, bindings }),
            config,
            facts,
            providers,
        })
    }
}
