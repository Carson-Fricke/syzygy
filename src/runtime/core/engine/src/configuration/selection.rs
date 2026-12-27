use super::*;
use serde_json::json;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfigError {
    pub layer: Layer,
    pub reason: String,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Layer {
    Spec,
    Provider,
    Host,
}
impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.layer, self.reason)
    }
}
impl std::error::Error for ConfigError {}
impl Layer {
    pub(super) fn rejects(self, reason: impl Into<String>) -> ConfigError {
        ConfigError {
            layer: self,
            reason: reason.into(),
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Field {
    Model,
    Reasoning,
    Provider,
    Harness,
    ProviderTools,
    Speed,
    Context,
    Compaction,
    Threshold,
    Permissions,
    Capabilities,
    Tools,
    Skills,
    Delegates,
    DelegationBudget,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ParameterView {
    pub field: Field,
    pub fixed: bool,
    pub default: Value,
    pub selected: Value,
    pub explicit: bool,
    pub constraints: Value,
}

impl<T> From<T> for Setting<T> {
    fn from(value: T) -> Self {
        Self::Fixed(value)
    }
}
impl<T> Setting<T> {
    pub fn parameter(default: T) -> Self {
        Self::Parameter {
            default,
            constraints: Constraints::Unconstrained,
        }
    }
    pub fn initial(&self) -> &T {
        match self {
            Self::Fixed(v) | Self::Parameter { default: v, .. } => v,
        }
    }
    pub fn value<'a>(&'a self, selected: Option<&'a T>) -> &'a T {
        selected.unwrap_or_else(|| self.initial())
    }
}
impl<T: Serialize + PartialEq> Setting<T> {
    fn view(&self, field: Field, selected: Option<&T>) -> ParameterView {
        let (fixed, constraints) = match self {
            Self::Fixed(_) => (true, Value::Null),
            Self::Parameter { constraints, .. } => (false, json!(constraints)),
        };
        ParameterView {
            field,
            fixed,
            default: json!(self.initial()),
            selected: json!(self.value(selected)),
            explicit: selected.is_some(),
            constraints,
        }
    }
    fn check(
        &self,
        field: Field,
        selection: Option<&T>,
        range: impl Fn(&T, &T, &T) -> bool,
    ) -> Result<(), ConfigError> {
        let Self::Parameter {
            constraints,
            default,
        } = self
        else {
            return if selection.is_none() {
                Ok(())
            } else {
                Err(Layer::Spec.rejects(format!("{field:?} is fixed")))
            };
        };
        for v in std::iter::once(default).chain(selection) {
            let valid = match constraints {
                Constraints::Unconstrained => true,
                Constraints::OneOf(values) => values.contains(v),
                Constraints::Range { min, max } => range(min, v, max),
            };
            if !valid {
                return Err(Layer::Spec.rejects(format!("{field:?} outside constraints")));
            }
        }
        Ok(())
    }
}
macro_rules! selection {
    ($name:ident,$inner:ty,$item:ty) => {
        impl FromIterator<$item> for $name {
            fn from_iter<I: IntoIterator<Item = $item>>(items: I) -> Self {
                Self(items.into_iter().collect())
            }
        }
        impl AsRef<$inner> for $name {
            fn as_ref(&self) -> &$inner {
                &self.0
            }
        }
        impl $name {
            pub fn new(items: impl IntoIterator<Item = $item>) -> Self {
                items.into_iter().collect()
            }
        }
    };
}
selection!(CapabilitySet, BTreeSet<Capability>, Capability);
selection!(ToolSelection, Vec<String>, String);
selection!(SkillSelection, Vec<String>, String);
impl CapabilitySet {
    pub fn contains(&self, c: Capability) -> bool {
        self.0.contains(&c)
    }
    pub fn iter(&self) -> impl Iterator<Item = Capability> + '_ {
        self.0.iter().copied()
    }
}
impl AgentSpec {
    pub fn default_config(self: &Arc<Self>) -> AgentConfig {
        let digest = Sha256::digest(crate::canonical_json(&json!(self)).as_bytes());
        AgentConfig {
            spec: self.clone(),
            spec_hash: format!("{digest:x}"),
            selections: Default::default(),
        }
    }
}
impl ModelSetting {
    pub fn initial(&self) -> &ModelRef {
        match self {
            Self::Fixed { model, .. } => model,
            Self::Listed { default, .. } | Self::Any { default, .. } => default,
        }
    }
    fn settings(&self, model: &ModelRef) -> Result<ModelConfig, ConfigError> {
        match self {
            Self::Fixed {
                model: fixed,
                config,
            } if fixed == model => Ok(config.clone()),
            Self::Listed { options, .. } => options
                .get(model)
                .cloned()
                .ok_or_else(|| Layer::Spec.rejects(format!("unlisted model {model}"))),
            Self::Any { overrides, .. } => Ok(overrides.get(model).cloned().unwrap_or_default()),
            _ => Err(Layer::Spec.rejects("fixed model")),
        }
    }
}
fn no_range<T>(_: &T, _: &T, _: &T) -> bool {
    false
}
fn numeric<T: PartialOrd>(min: &T, v: &T, max: &T) -> bool {
    min <= v && v <= max
}
pub(super) fn unique<'a>(
    label: &str,
    names: impl IntoIterator<Item = &'a String>,
) -> Result<(), ConfigError> {
    let mut seen = BTreeSet::new();
    for name in names {
        if name.trim().is_empty() || !seen.insert(name) {
            return Err(Layer::Spec.rejects(format!("empty or duplicate {label} {name:?}")));
        }
    }
    Ok(())
}
fn check_model(m: &ModelConfig, s: &ModelSelections) -> Result<(), ConfigError> {
    m.reasoning
        .check(Field::Reasoning, s.reasoning.as_ref(), no_range)?;
    m.provider
        .check(Field::Provider, s.provider.as_ref(), no_range)?;
    m.harness
        .check(Field::Harness, s.harness.as_ref(), no_range)?;
    m.provider_tools
        .check(Field::ProviderTools, s.provider_tools.as_ref(), no_range)?;
    m.speed.check(Field::Speed, s.speed.as_ref(), no_range)?;
    m.context
        .check(Field::Context, s.context.as_ref(), no_range)?;
    let mut seen = vec![];
    for tool in m.provider_tools.value(s.provider_tools.as_ref()) {
        if seen.contains(&tool.kind()) {
            return Err(Layer::Spec.rejects("duplicate provider tool"));
        }
        seen.push(tool.kind());
    }
    Ok(())
}
impl AgentConfig {
    /// Only the approval policy can change without replacing the running request.
    pub fn differs_only_in_permissions(&self, next: &Self) -> bool {
        if self.spec_hash != next.spec_hash
            || self.selections.permissions == next.selections.permissions
        {
            return false;
        }
        let mut selections = self.selections.clone();
        selections.permissions = next.selections.permissions;
        selections == next.selections
    }

    pub fn spec(&self) -> &AgentSpec {
        &self.spec
    }
    pub(crate) fn version(&self) -> String {
        let digest = Sha256::digest(
            crate::canonical_json(&json!([self.spec_hash, self.selections])).as_bytes(),
        );
        format!("{digest:x}")
    }
    pub fn spec_hash(&self) -> &str {
        &self.spec_hash
    }
    pub fn model(&self) -> &ModelRef {
        self.selections
            .model
            .as_ref()
            .unwrap_or_else(|| self.spec.model.initial())
    }
    pub(super) fn selected(&self) -> ModelSelections {
        self.selections
            .per_model
            .get(self.model())
            .cloned()
            .unwrap_or_default()
    }
    fn current(&mut self) -> &mut ModelSelections {
        let model = self.model().clone();
        self.selections.per_model.entry(model).or_default()
    }
    pub fn provider_pick(&self) -> Result<ProviderPick, ConfigError> {
        Ok(self
            .settings()?
            .provider
            .value(self.selected().provider.as_ref())
            .clone())
    }
    pub fn application_tools(&self) -> &[String] {
        &self
            .spec
            .application_tools
            .value(self.selections.application_tools.as_ref())
            .0
    }
    pub fn delegates(&self) -> &[AgentRef] {
        self.spec
            .delegates
            .value(self.selections.delegates.as_ref())
    }
    pub fn delegation_budget(&self) -> u64 {
        *self
            .spec
            .delegation_budget
            .value(self.selections.delegation_budget.as_ref())
    }
    /// Every setting's value: what was chosen, or else the definition's own.
    pub fn values(&self) -> Result<Values, ConfigError> {
        let settings = self.settings()?;
        let (model, s, spec) = (self.selected(), &self.selections, &self.spec);
        Ok(Values {
            reasoning: settings.reasoning.value(model.reasoning.as_ref()).clone(),
            harness: settings.harness.value(model.harness.as_ref()).clone(),
            provider_tools: settings
                .provider_tools
                .value(model.provider_tools.as_ref())
                .clone(),
            speed: *settings.speed.value(model.speed.as_ref()),
            context: *settings.context.value(model.context.as_ref()),
            compaction: match self.compaction() {
                Compaction::None => None,
                Compaction::Summary { threshold } => Some(*threshold.value(self.threshold())),
            },
            permissions: *spec.permissions.value(s.permissions.as_ref()),
            capabilities: spec.capabilities.value(s.capabilities.as_ref()).clone(),
            skills: spec.skills.value(s.skills.as_ref()).0.clone(),
        })
    }
    /// What the author wrote for the model to follow, whatever the harness
    /// adds: the instructions and the names of the selected skills.
    pub(super) fn guidance(&self) -> (&Instructions, &[String]) {
        let skills = self.spec.skills.value(self.selections.skills.as_ref());
        (&self.spec.instructions, &skills.0)
    }
    pub(super) fn settings(&self) -> Result<ModelConfig, ConfigError> {
        self.spec.model.settings(self.model())
    }
    pub(super) fn compaction(&self) -> &Compaction {
        self.spec.compaction.value(
            self.selections
                .compaction
                .as_ref()
                .and_then(|s| s.mode.as_ref()),
        )
    }
    pub(super) fn threshold(&self) -> Option<&f32> {
        self.selections
            .compaction
            .as_ref()
            .and_then(|s| s.threshold.as_ref())
    }
    pub fn validate(&self) -> Result<(), ConfigError> {
        let s = &self.selections;
        let spec = &self.spec;
        if spec.name.trim().is_empty() || self.model().trim().is_empty() {
            return Err(Layer::Spec.rejects("empty agent or model name"));
        }
        if s.model.is_some() && matches!(spec.model, ModelSetting::Fixed { .. }) {
            return Err(Layer::Spec.rejects("model is fixed"));
        }
        let base = spec.model.settings(spec.model.initial())?;
        check_model(&base, &Default::default())?;
        match &spec.model {
            ModelSetting::Listed { options, .. }
            | ModelSetting::Any {
                overrides: options, ..
            } => {
                for (id, m) in options {
                    if id.trim().is_empty() {
                        return Err(Layer::Spec.rejects("empty model name"));
                    }
                    check_model(m, &Default::default())?;
                }
            }
            _ => {}
        }
        for (model, sel) in &s.per_model {
            check_model(&spec.model.settings(model)?, sel)?
        }
        check_model(&self.settings()?, &self.selected())?;
        spec.compaction.check(
            Field::Compaction,
            s.compaction.as_ref().and_then(|c| c.mode.as_ref()),
            no_range,
        )?;
        for (mode, t) in [
            (spec.compaction.initial(), None),
            (self.compaction(), self.threshold()),
        ] {
            match mode {
                Compaction::Summary { threshold } => {
                    threshold.check(Field::Threshold, t, numeric)?;
                    for v in [threshold.initial(), threshold.value(t)] {
                        if !(*v > 0.0 && *v <= 1.0) {
                            return Err(Layer::Spec.rejects("threshold outside (0,1]"));
                        }
                    }
                }
                Compaction::None if t.is_some() => {
                    return Err(Layer::Spec.rejects("no summary threshold"));
                }
                _ => {}
            }
        }
        spec.permissions
            .check(Field::Permissions, s.permissions.as_ref(), no_range)?;
        spec.capabilities
            .check(Field::Capabilities, s.capabilities.as_ref(), no_range)?;
        spec.application_tools
            .check(Field::Tools, s.application_tools.as_ref(), no_range)?;
        spec.skills
            .check(Field::Skills, s.skills.as_ref(), no_range)?;
        spec.delegates
            .check(Field::Delegates, s.delegates.as_ref(), no_range)?;
        spec.delegation_budget.check(
            Field::DelegationBudget,
            s.delegation_budget.as_ref(),
            numeric,
        )?;
        unique(
            "tool",
            &spec.application_tools.value(s.application_tools.as_ref()).0,
        )?;
        unique("skill", &spec.skills.value(s.skills.as_ref()).0)?;
        unique("hook", &spec.hooks)?;
        unique("delegate", self.delegates())?;
        Ok(())
    }
    fn update(&self, apply: impl FnOnce(&mut Self)) -> Result<Self, ConfigError> {
        let mut next = self.clone();
        apply(&mut next);
        next.selections
            .per_model
            .retain(|_, v| v != &ModelSelections::default());
        if next.selections.compaction == Some(Default::default()) {
            next.selections.compaction = None
        }
        next.validate()?;
        Ok(next)
    }
    pub fn with_model(&self, value: ModelRef) -> Result<Self, ConfigError> {
        self.update(|c| c.selections.model = Some(value))
    }
    pub fn with_reasoning(&self, value: ReasoningEffort) -> Result<Self, ConfigError> {
        self.update(|c| c.current().reasoning = Some(value))
    }
    pub fn with_provider(&self, value: ProviderPick) -> Result<Self, ConfigError> {
        self.update(|c| c.current().provider = Some(value))
    }
    pub fn with_harness(&self, value: HarnessPick) -> Result<Self, ConfigError> {
        self.update(|c| c.current().harness = Some(value))
    }
    pub fn with_provider_tools(&self, value: Vec<ProviderTool>) -> Result<Self, ConfigError> {
        self.update(|c| c.current().provider_tools = Some(value))
    }
    pub fn with_speed(&self, value: Speed) -> Result<Self, ConfigError> {
        self.update(|c| c.current().speed = Some(value))
    }
    pub fn with_context(&self, value: ContextSize) -> Result<Self, ConfigError> {
        self.update(|c| c.current().context = Some(value))
    }
    pub fn with_compaction(&self, value: Compaction) -> Result<Self, ConfigError> {
        self.update(|c| {
            c.selections.compaction = Some(CompactionSelections {
                mode: Some(value),
                threshold: None,
            })
        })
    }
    pub fn with_threshold(&self, value: f32) -> Result<Self, ConfigError> {
        self.update(|c| c.selections.compaction.get_or_insert_default().threshold = Some(value))
    }
    pub fn with_permissions(&self, value: PermissionMode) -> Result<Self, ConfigError> {
        self.update(|c| c.selections.permissions = Some(value))
    }
    pub fn with_capabilities(&self, value: CapabilitySet) -> Result<Self, ConfigError> {
        self.update(|c| c.selections.capabilities = Some(value))
    }
    pub fn with_tools(&self, value: ToolSelection) -> Result<Self, ConfigError> {
        self.update(|c| c.selections.application_tools = Some(value))
    }
    pub fn with_skills(&self, value: SkillSelection) -> Result<Self, ConfigError> {
        self.update(|c| c.selections.skills = Some(value))
    }
    pub fn with_delegates(&self, value: Vec<AgentRef>) -> Result<Self, ConfigError> {
        self.update(|c| c.selections.delegates = Some(value))
    }
    pub fn with_delegation_budget(&self, value: u64) -> Result<Self, ConfigError> {
        self.update(|c| c.selections.delegation_budget = Some(value))
    }
    pub fn reset(&self, field: Field) -> Result<Self, ConfigError> {
        self.update(|c| match field {
            Field::Model => c.selections.model = None,
            Field::Reasoning => c.current().reasoning = None,
            Field::Provider => c.current().provider = None,
            Field::Harness => c.current().harness = None,
            Field::ProviderTools => c.current().provider_tools = None,
            Field::Speed => c.current().speed = None,
            Field::Context => c.current().context = None,
            Field::Compaction => c.selections.compaction = None,
            Field::Threshold => c.selections.compaction.get_or_insert_default().threshold = None,
            Field::Permissions => c.selections.permissions = None,
            Field::Capabilities => c.selections.capabilities = None,
            Field::Tools => c.selections.application_tools = None,
            Field::Skills => c.selections.skills = None,
            Field::Delegates => c.selections.delegates = None,
            Field::DelegationBudget => c.selections.delegation_budget = None,
        })
    }
    pub fn inspect(&self) -> Vec<ParameterView> {
        let spec = &self.spec;
        let s = &self.selections;
        let default = spec.model.initial();
        let mut views = vec![ParameterView {
            field: Field::Model,
            fixed: matches!(spec.model, ModelSetting::Fixed { .. }),
            default: json!(default),
            selected: json!(self.model()),
            explicit: s.model.is_some(),
            constraints: match &spec.model {
                ModelSetting::Fixed { model, .. } => json!([model]),
                ModelSetting::Listed { options, .. } => json!(options.keys().collect::<Vec<_>>()),
                ModelSetting::Any { requires, .. } => json!(requires),
            },
        }];
        if let Ok(m) = self.settings() {
            let selected = self.selected();
            views.push(
                m.reasoning
                    .view(Field::Reasoning, selected.reasoning.as_ref()),
            );
            views.push(m.provider.view(Field::Provider, selected.provider.as_ref()));
            views.push(m.harness.view(Field::Harness, selected.harness.as_ref()));
            views.push(
                m.provider_tools
                    .view(Field::ProviderTools, selected.provider_tools.as_ref()),
            );
            views.push(m.speed.view(Field::Speed, selected.speed.as_ref()));
            views.push(m.context.view(Field::Context, selected.context.as_ref()));
        }
        views.push(spec.compaction.view(
            Field::Compaction,
            s.compaction.as_ref().and_then(|v| v.mode.as_ref()),
        ));
        if let Compaction::Summary { threshold } = self.compaction() {
            views.push(threshold.view(Field::Threshold, self.threshold()));
        }
        views.push(
            spec.permissions
                .view(Field::Permissions, s.permissions.as_ref()),
        );
        views.push(
            spec.capabilities
                .view(Field::Capabilities, s.capabilities.as_ref()),
        );
        views.push(
            spec.application_tools
                .view(Field::Tools, s.application_tools.as_ref()),
        );
        views.push(spec.skills.view(Field::Skills, s.skills.as_ref()));
        views.push(spec.delegates.view(Field::Delegates, s.delegates.as_ref()));
        views.push(
            spec.delegation_budget
                .view(Field::DelegationBudget, s.delegation_budget.as_ref()),
        );
        views
    }
}

impl<'de> Deserialize<'de> for AgentConfig {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Stored {
            spec: Arc<AgentSpec>,
            selections: Box<ParameterSelections>,
        }
        let Stored { spec, selections } = Stored::deserialize(d)?;
        let mut config = spec.default_config();
        config.selections = selections;
        config.validate().map_err(serde::de::Error::custom)?;
        Ok(config)
    }
}
impl AgentConfig {
    pub fn tool_allowance(&self) -> Option<Vec<String>> {
        let tools = self.application_tools();
        if matches!(self.spec.application_tools, Setting::Parameter { .. })
            && self.selections.application_tools.is_none()
            && tools.is_empty()
        {
            None
        } else {
            Some(tools.to_vec())
        }
    }
}
