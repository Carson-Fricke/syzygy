//! End-to-end selection, request admission and historical replay.
mod support;
use serde_json::{Map, Value, json};
use std::{collections::BTreeMap, sync::Arc};
use syzygy_runtime_contracts::model::{ModelItem, ProviderError, RequestOptions, Transport};
use syzygy_runtime_engine::{
    Conversation, Engine, Host, HostError, Operation, Settings, ToolContext, ToolOutcome, Turned,
    Window, configuration::*,
};
use syzygy_runtime_storage::MemoryLog;

struct TestProfile(&'static str);
impl Profile for TestProfile {
    fn summary(&self, m: &ModelFacts) -> Option<syzygy_runtime_engine::Compaction> {
        Some(syzygy_plain::summary(m))
    }
    fn id(&self) -> String {
        self.0.into()
    }
    fn version(&self) -> &str {
        "1"
    }
    fn variant(&self, _: &ModelFacts) -> Variant {
        "tools".into()
    }
    fn needs(&self, _: &Variant) -> WireNeeds {
        Default::default()
    }
    fn prompt(&self, _: &Variant) -> Option<Block> {
        Some(Block {
            role: Role::BasePrompt,
            text: "base".into(),
        })
    }
    fn context(&self, f: &Facts, _: &[FactKind]) -> Vec<Block> {
        vec![Block {
            role: Role::UserNote,
            text: format!("{} {:?}", self.0, f.permissions),
        }]
    }
    fn tools(&self, _: &Variant, _: &CapabilitySet, _: &Support) -> Vec<NativeTool> {
        vec![]
    }
    fn notice(&self, _: &Notice) -> Block {
        Block {
            role: Role::UserNote,
            text: "tools changed".into(),
        }
    }
}
struct Policy;
impl HostPolicy for Policy {
    fn check_actor(&self, actor: &str) -> Result<(), String> {
        if actor == "operator" {
            Ok(())
        } else {
            Err("operator identity required".into())
        }
    }
    fn authorize(&self, _: &AgentConfig, r: &Resolved) -> Result<(), String> {
        if r.permissions == PermissionMode::Autonomous {
            return Err("approval required".into());
        }
        Ok(())
    }
    fn change(&self, actor: &str, _: &AgentConfig, _: &AgentConfig) -> Result<(), String> {
        if actor != "operator" {
            return Err("not operator".into());
        }
        Ok(())
    }
}
struct Simulated {
    script: Arc<support::Script>,
    binding: ProviderBinding,
}
impl Transport for Simulated {
    fn wire(&self) -> WireKind {
        WireKind::OpenAiResponses
    }
    fn connection(&self) -> &str {
        &self.binding.account
    }
    fn model_id(&self) -> Option<&str> {
        Some(&self.binding.model_id)
    }
    fn support(&self) -> Support {
        self.script.support()
    }
    fn send(
        &self,
        body: syzygy_runtime_contracts::model::Body,
        account: &syzygy_runtime_contracts::model::Account,
    ) -> Result<syzygy_runtime_contracts::model::EventStream, ProviderError> {
        self.script.send(body, account)
    }
    fn audit(&self, h: &[ModelItem], o: &RequestOptions) -> Option<Value> {
        self.script.audit(h, o)
    }
}
struct Local {
    script: Arc<support::Script>,
    registry: Arc<Registries>,
}
impl Host for Local {
    fn resources(
        &self,
        _: &Conversation,
        c: Option<&Configuration>,
    ) -> Result<Resources, HostError> {
        let c = c.unwrap();
        let providers = self
            .registry
            .models
            .keys()
            .flat_map(|m| self.registry.candidates(m))
            .map(|(binding, _)| {
                (
                    binding.clone(),
                    syzygy_runtime_engine::Model {
                        profile: binding.model_id.clone(),
                        provider: Arc::new(Simulated {
                            script: self.script.clone(),
                            binding,
                        }),
                        options: Default::default(),
                    },
                )
            })
            .collect();
        Ok(Resources {
            config: c.config.clone(),
            facts: c.facts.clone(),
            actor: "operator".into(),
            registry: self.registry.clone(),
            policy: Arc::new(Policy),
            providers,
        })
    }
}
fn tool(name: &str) -> RegisteredTool {
    RegisteredTool {
        declaration: Declaration::Function {
            name: name.into(),
            description: "Check".into(),
            schema: json!({"type":"object"}),
            strict: false,
        },
        operation: Operation::Read,
        handler: Arc::new(|ctx: &ToolContext, _: &Map<String, Value>| {
            let config = ctx.configuration().unwrap();
            assert_eq!(config.metadata()["hidden"], "private-collection");
            Ok(ToolOutcome::ok("checked"))
        }),
    }
}
fn registry() -> Registries {
    let mut r = Registries {
        plain: "p".into(),
        ..Default::default()
    };
    let mut rows = vec![];
    for name in ["a", "b"] {
        r.harnesses.register(Arc::new(TestProfile(name))).unwrap();
        r.models.insert(
            name.into(),
            ModelFacts {
                model: name.into(),
                family: Family::Other("test".into()),
                default_harness: name.into(),
                context_window: 128_000,
                output_limit: 128,
                reasoning: vec!["high".into()],
            },
        );
        rows.push(ProviderModel {
            model: name.into(),
            id: name.into(),
            wire: WireKind::OpenAiResponses,
            support: Support {
                tool_choice: true,
                max_output_tokens: false,
                json_output: true,
                reasoning: vec!["high".into()],
                provider_tools: vec![],
                freeform_tools: true,
                provider_typed_tools: vec![],
                media: vec![],
                prompt: Placement::FirstMessage,
                context_management: false,
            },
        });
        r.tool_calling.insert(("test".into(), name.into()));
    }
    r.harnesses.register(Arc::new(TestProfile("p"))).unwrap();
    r.providers.insert(
        "test".into(),
        ProviderSpec {
            id: "test".into(),
            endpoint: "https://example.invalid".parse().unwrap(),
            auth: AuthKind::ApiKey {
                env: "UNUSED".into(),
            },
            models: ModelSource::Listed(rows),
        },
    );
    for fingerprint in ["z", "x"] {
        r.accounts.push(Account {
            provider: "test".into(),
            fingerprint: fingerprint.into(),
        })
    }
    r.tools.insert("check".into(), tool("check"));
    r
}
fn config() -> AgentConfig {
    Arc::new(AgentSpec {
        name: "run".into(),
        description: String::new(),
        instructions: Instructions::Own("own".into()),
        input: InputKind::Conversation,
        completion: None,
        contract: Value::Null,
        model: ModelSetting::Any {
            default: "a".into(),
            requires: Default::default(),
            overrides: BTreeMap::new(),
        },
        compaction: Setting::Fixed(Compaction::Summary {
            threshold: Setting::Parameter {
                default: 0.7,
                constraints: Constraints::Range { min: 0.5, max: 0.9 },
            },
        }),
        permissions: Setting::parameter(PermissionMode::Ask),
        capabilities: Setting::Fixed(CapabilitySet::default()),
        application_tools: Setting::parameter(ToolSelection::new(["check".into()])),
        skills: Setting::Fixed(Default::default()),
        delegates: Setting::parameter(vec![]),
        delegation_budget: Setting::parameter(0),
        hooks: vec![],
        metadata: json!({"hidden":"private-collection"}),
    })
    .default_config()
}
fn facts() -> Facts {
    Facts {
        workspace: ".".into(),
        shell: "sh".into(),
        platform: "test".into(),
        date: "2026-01-01".parse().unwrap(),
        timezone: "UTC".into(),
        git: false,
        permissions: PermissionMode::ReadOnly,
    }
}
fn engine(r: &Arc<Registries>, script: &Arc<support::Script>) -> Engine {
    Engine::new(
        Arc::new(MemoryLog::default()),
        "ws",
        Arc::new(Local {
            script: script.clone(),
            registry: r.clone(),
        }),
        Settings::default(),
    )
    .unwrap()
}
#[test]
fn selection_is_immutable_and_rejections_leave_the_log_unchanged() {
    let r = Arc::new(registry());
    let engine = engine(&r, &Arc::default());
    let a = Authority {
        actor: "operator",
        registries: &r,
        policy: &Policy,
    };
    let base = config();
    assert!(
        engine
            .create_configured(
                "denied",
                &base,
                facts(),
                &Authority {
                    actor: "guest",
                    ..a
                }
            )
            .is_err()
    );
    assert!(
        engine
            .entries("denied", Window::default())
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        base.with_compaction(Compaction::None).unwrap_err().layer,
        Layer::Spec
    );
    assert!(base.with_threshold(0.99).is_err());
    let candidate = base
        .with_threshold(0.6)
        .unwrap()
        .with_delegation_budget(7)
        .unwrap();
    assert_eq!(
        candidate
            .reset(Field::Threshold)
            .unwrap()
            .reset(Field::DelegationBudget)
            .unwrap(),
        base
    );
    assert_eq!(candidate.delegation_budget(), 7);
    for id in ["chat", "second"] {
        engine.create_configured(id, &base, facts(), &a).unwrap()
    }
    assert_eq!(
        engine
            .entries(
                DEFINITIONS,
                Window {
                    kinds: &[DEFINITION],
                    ..Default::default()
                }
            )
            .unwrap()
            .len(),
        1
    );
    let current = engine.configuration_at("chat", u64::MAX).unwrap();
    assert_eq!(current.effective.resolved.binding.account, "x");
    let denied = candidate
        .with_permissions(PermissionMode::Autonomous)
        .unwrap();
    let unavailable = denied
        .with_provider_tools(vec![ProviderTool::WebFetch])
        .unwrap();
    assert_eq!(
        unavailable.resolve(&r, &Policy).unwrap_err().layer,
        Layer::Provider
    );
    assert_eq!(denied.resolve(&r, &Policy).unwrap_err().layer, Layer::Host);
    for config in [
        denied,
        unavailable,
        base.with_delegates(vec!["unknown".into()]).unwrap(),
    ] {
        assert!(engine.change_config("chat", 3, &config, &a).is_err());
    }
    assert!(
        engine
            .change_config(
                "chat",
                3,
                &candidate,
                &Authority {
                    actor: "guest",
                    ..a
                }
            )
            .is_err()
    );
    assert_eq!(engine.configuration_at("chat", u64::MAX).unwrap(), current);
    engine.change_config("chat", 3, &candidate, &a).unwrap();
    assert!(engine.change_config("chat", 3, &base, &a).is_err());
    assert_eq!(engine.configuration_at("chat", 3).unwrap(), current);
    assert_eq!(
        engine.configuration_at("chat", u64::MAX).unwrap().config,
        candidate
    );
}
#[test]
fn forced_turn_survives_an_intervening_resolution_write() {
    let r = Arc::new(registry());
    let script = Arc::new(support::Script::default());
    let engine = engine(&r, &script);
    let a = Authority {
        actor: "operator",
        registries: &r,
        policy: &Policy,
    };
    engine
        .create_configured("chat", &config(), facts(), &a)
        .unwrap();
    script.reply("forced", "ok", &[]);
    let Turned::Ran(outcome) = engine.turn_now("chat").unwrap() else {
        panic!("busy")
    };
    assert_eq!(outcome.requests, 1);
    assert_eq!(script.requests().len(), 1);
}

#[test]
fn context_changes_are_not_new_resolutions_or_persisted_renderings() {
    let r = Arc::new(registry());
    let script = Arc::new(support::Script::default());
    let engine = engine(&r, &script);
    let a = Authority {
        actor: "operator",
        registries: &r,
        policy: &Policy,
    };
    engine
        .create_configured("chat", &config(), facts(), &a)
        .unwrap();
    let creation = engine
        .entries(
            "chat",
            Window {
                kinds: &[CREATED],
                ..Default::default()
            },
        )
        .unwrap()[0]
        .position;
    assert_eq!(
        engine.assignment_config("chat", creation).unwrap(),
        config()
    );
    assert!(engine.assignment_config("chat", creation - 1).is_err());
    for id in ["one", "two"] {
        script.reply(id, "ok", &[]);
        engine.send("chat", id, "hello", Value::Null).unwrap();
        engine.turn("chat").unwrap();
        let c = engine.configuration_at("chat", u64::MAX).unwrap();
        let mut next = c.facts;
        next.workspace = id.into();
        engine.record_facts("chat", c.position, next).unwrap();
    }
    let resolutions = engine
        .entries(
            "chat",
            Window {
                kinds: &[RESOLVED],
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(resolutions.len(), 1);
    assert_eq!(script.requests().len(), 2);
    assert_ne!(script.requests()[0], script.requests()[1]);
    for row in engine
        .entries(
            "chat",
            Window {
                kinds: &[CREATED, RESOLVED],
                ..Default::default()
            },
        )
        .unwrap()
    {
        let body = row.body.to_string();
        for forbidden in ["\"blocks\":", "\"tools\":", "\"schema\":", "\"own\""] {
            assert!(!body.contains(forbidden), "{body}");
        }
    }
}

#[test]
fn switch_replays_ordinary_pairs_and_restores_native_only_at_origin() {
    let r = Arc::new(registry());
    let script = Arc::new(support::Script::default());
    let engine = engine(&r, &script);
    let a = Authority {
        actor: "operator",
        registries: &r,
        policy: &Policy,
    };
    let initial = config().with_reasoning("high".into()).unwrap();
    engine
        .create_configured("chat", &initial, facts(), &a)
        .unwrap();
    script.reply("first", "inspect", &[("call", "check", "{}")]);
    script.reply("second", "done", &[]);
    for (id, model) in [("one", "a"), ("two", "b"), ("three", "a")] {
        if id != "one" {
            let old = engine.configuration_at("chat", u64::MAX).unwrap();
            let next = old.config.with_model(model.into()).unwrap();
            engine
                .change_config("chat", old.position, &next, &a)
                .unwrap();
            script.reply(id, "ok", &[]);
        }
        engine.send("chat", id, "hello", Value::Null).unwrap();
        let Turned::Ran(outcome) = engine.turn("chat").unwrap() else {
            panic!("busy")
        };
        assert_eq!(outcome.ended, syzygy_runtime_engine::Ended::Idle);
    }
    let history = script.requests();
    assert_eq!(history.len(), 4);
    for (i, request) in history.iter().enumerate() {
        assert!(!format!("{request:?}").contains("private-collection"));
        assert!(matches!(&request[0],ModelItem::Developer(text) if text=="own"));
        if i > 0 {
            let (reply, results) = request
                .iter()
                .find_map(|item| match item {
                    ModelItem::Assistant { reply, results } if !reply.calls.is_empty() => {
                        Some((reply, results))
                    }
                    _ => None,
                })
                .unwrap();
            assert_eq!(reply.calls[0].name, "check");
            assert_eq!(results[0].call_id, "call");
            assert_eq!(reply.replay.is_null(), i == 2);
        }
    }
    assert_eq!(
        script.options()[3].reasoning_effort.as_deref(),
        Some("high")
    );
    assert_eq!(
        engine
            .entries(
                "chat",
                Window {
                    kinds: &[RESOLVED],
                    ..Default::default()
                }
            )
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn a_registered_delegate_gets_its_own_definition_assignment_and_budget() {
    let mut r = registry();
    let mut spec = config().spec().clone();
    spec.name = "review".into();
    spec.input = InputKind::OneShot;
    spec.completion = Some(CompletionMode::Text);
    spec.instructions = Instructions::Own("Review findings".into());
    let delegate = Arc::new(spec)
        .default_config()
        .with_model("b".into())
        .unwrap();
    r.delegates.insert("review".into(), delegate.clone());
    r.system.insert(
        Capability::SubAgents,
        vec![RegisteredTool {
            operation: Operation::Interact,
            handler: Arc::new(DelegateTool),
            declaration: Declaration::Function {
                name: "spawn".into(),
                description: "Delegate".into(),
                schema: DelegateTool::parameters(),
                strict: false,
            },
        }],
    );
    let r = Arc::new(r);
    let script = Arc::new(support::Script::default());
    let engine = engine(&r, &script);
    let authority = Authority {
        actor: "operator",
        registries: &r,
        policy: &Policy,
    };
    let parent = config()
        .with_delegates(vec!["review".into()])
        .unwrap()
        .with_delegation_budget(1)
        .unwrap();
    engine
        .create_configured("chat", &parent, facts(), &authority)
        .unwrap();
    engine.send("chat", "ask", "start", Value::Null).unwrap();
    script.reply(
        "one",
        "",
        &[("denied", "spawn", r#"{"role":"intruder","task":"secret"}"#)],
    );
    script.reply(
        "two",
        "",
        &[("allowed", "spawn", r#"{"role":"review","task":"inspect"}"#)],
    );
    script.reply("three", "waiting", &[]);
    engine.turn("chat").unwrap();
    let children = engine.agents("chat").unwrap();
    assert_eq!(
        children.len(),
        1,
        "{:?}",
        engine.messages("chat", Window::default()).unwrap()
    );
    let id = children[0].id();
    let parent = engine.agent("chat").unwrap();
    assert_eq!(parent.id, "chat");
    assert_eq!(parent.budget_spent, 1 + delegate.delegation_budget());
    let child = engine.agent(id).unwrap();
    assert_eq!(child.id, id);
    assert_eq!(child.config, delegate);
    assert_eq!(child.returns_to.as_deref(), Some("chat"));
    assert_eq!(child.budget_spent, 0);
    let saved = engine.configuration_at(id, u64::MAX).unwrap();
    assert_eq!(saved.config, delegate);
    assert_eq!(saved.effective.resolved.model, "b");
    assert_eq!(
        engine.messages(id, Window::default()).unwrap()[0]
            .message
            .content()
            .text(),
        "inspect"
    );
    script.reply("four", "approved", &[]);
    engine.turn(id).unwrap();
    assert!(
        script.requests().iter().any(
            |h| matches!(h.first(),Some(ModelItem::Developer(text)) if text=="Review findings")
        )
    );
}

#[test]
fn model_binding_uses_the_catalog_id_and_rejects_mislabeled_rows() {
    let mut r = registry();
    let mut provider = r.providers.remove("test").unwrap();
    provider.id = "deployment".into();
    for account in &mut r.accounts {
        account.provider = provider.id.clone();
    }
    r.providers.insert(provider.id.clone(), provider);
    r.tool_calling.insert(("deployment".into(), "a".into()));
    let resolved = config().resolve(&r, &Policy).unwrap();
    assert_eq!(resolved.binding.provider, "deployment");
    assert_eq!(resolved.binding.account, "x");
    r.providers.get_mut("deployment").unwrap().id = "unexpected".into();
    assert!(config().resolve(&r, &Policy).is_err());
}

#[test]
fn a_completion_in_the_application_catalog_has_exactly_one_authorized_handler() {
    let mut r = registry();
    let mut spec = config().spec().clone();
    spec.completion = Some(syzygy_runtime_engine::CompletionMode::Explicit);
    let config = Arc::new(spec).default_config();
    let compile = |r: &Registries| config.compile(r, &Policy, &[], vec![], false);
    assert!(compile(&r).is_err());
    r.completion = Some(tool("check"));
    assert!(compile(&r).is_err());
    r.completion = Some(r.tools["check"].clone());
    let result = compile(&r).unwrap();
    assert_eq!(result.handlers.registered().count(), 1);
}
