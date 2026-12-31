//! End-to-end selection, request admission and historical replay.
mod support;
use serde_json::{Map, Value, json};
use std::{collections::BTreeMap, sync::Arc};
use syzygy_runtime_contracts::model::{ModelItem, ProviderError, RequestOptions, Transport};
use syzygy_runtime_engine::{
    Conversation, DelegateTool, Engine, Host, HostError, Lifecycle, Operation, Settings,
    ToolContext, ToolOutcome, Turned, Window, configuration::*,
};
use syzygy_runtime_storage::MemoryLog;

struct TestProfile(&'static str);
impl Profile for TestProfile {
    fn summary(&self, m: &ModelFacts) -> Option<syzygy_runtime_engine::Compaction> {
        Some(syzygy_runtime_engine::Compaction {
            policy: syzygy_runtime_engine::ContextPolicy::for_model(m),
            instructions: "Summarize the test conversation.".into(),
        })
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
    fn context(
        &self,
        f: &Facts,
        _: &[FactKind],
        _agent: &AgentConfig,
        _: &[PermissionMode],
    ) -> Vec<Block> {
        vec![Block {
            role: Role::UserNote,
            text: format!("{} {:?}", self.0, f.permissions),
        }]
    }
    fn tools(
        &self,
        _: Option<&AgentConfig>,
        _: &Variant,
        _: &CapabilitySet,
        _: &Support,
    ) -> Vec<NativeTool> {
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
    fn replace(&self, actor: &str, _: &AgentConfig, _: &AgentConfig) -> Result<(), String> {
        self.check_actor(actor)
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
            .model_ids()
            .into_iter()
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
        for fingerprint in ["z", "x"] {
            r.register_model(
                "test",
                fingerprint,
                ModelFacts {
                    model: name.into(),
                    family: Family::Other("test".into()),
                    default_harness: name.into(),
                    context_window: 128_000,
                    max_context_window: Some(400_000),
                    output_limit: 128,
                    reasoning: vec!["high".into(), "low".into()],
                    default_reasoning: None,
                    default_fast: false,
                },
            );
        }
        rows.push(ProviderModel {
            contract: None,
            model: name.into(),
            id: name.into(),
            wire: WireKind::OpenAiResponses,
            support: Support {
                tool_choice: true,
                max_output_tokens: false,
                json_output: true,
                reasoning: vec!["high".into(), "low".into()],
                freeform_tools: true,
                prompt: Placement::FirstMessage,
                ..Support::default()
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
fn sending_and_resolving_current_settings_only_read_the_new_suffix() {
    use std::sync::atomic::Ordering::Relaxed;
    let log = Arc::new(support::InterruptedLog::default());
    let registry = Arc::new(registry());
    let script = Arc::new(support::Script::default());
    let engine = Engine::new(
        log.clone(),
        "ws",
        Arc::new(Local {
            registry: registry.clone(),
            script: script.clone(),
        }),
        Settings::default(),
    )
    .unwrap();
    engine
        .create_configured(
            "chat",
            &config(),
            facts(),
            &Authority {
                actor: "operator",
                registries: &registry,
                policy: &Policy,
            },
        )
        .unwrap();
    let initial = engine.configuration_at("chat", u64::MAX).unwrap();
    let mut counts = vec![];
    for n in 0..64 {
        let id = format!("round-{n}");
        script.reply(&id, "ok", &[]);
        engine.configuration_at("chat", u64::MAX).unwrap();
        log.rows.store(0, Relaxed);
        // The two desktop preflight reads, admission, scheduling and turn.
        for _ in 0..2 {
            engine
                .with_configuration_at("chat", u64::MAX, |c| c.facts.date)
                .unwrap();
        }
        assert_eq!(log.rows.load(Relaxed), 0);
        engine.send("chat", &id, "hello", Value::Null).unwrap();
        engine.activity("chat").unwrap();
        let accepted = log.rows.load(Relaxed);
        engine.turn("chat").unwrap();
        let current = engine.configuration_at("chat", u64::MAX).unwrap();
        assert!(current.last_request.is_some());
        if n > 0 {
            counts.push((accepted, log.rows.load(Relaxed)));
        }
    }
    assert!(counts.iter().all(|count| *count == counts[0]), "{counts:?}");
    eprintln!(
        "log rows returned (submission, through turn): {:?}",
        counts[0]
    );
    let current = engine.configuration_at("chat", u64::MAX).unwrap();
    assert_eq!(
        engine.configuration_at("chat", initial.position).unwrap(),
        initial
    );
    log.rows.store(0, Relaxed);
    assert_eq!(engine.configuration_at("chat", u64::MAX).unwrap(), current);
    assert_eq!(
        log.rows.load(Relaxed),
        0,
        "a historical read evicted live settings"
    );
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
    // The budget says how many tasks may be handed out, so one that has
    // ended still counts.
    assert_eq!(engine.agent(id).unwrap().status, Lifecycle::Completed);
    assert_eq!(
        engine.agent("chat").unwrap().budget_spent,
        1 + delegate.delegation_budget()
    );
}

#[test]
fn model_binding_uses_the_catalog_id_and_rejects_mislabeled_rows() {
    let mut r = registry();
    let mut provider = r.providers.remove("test").unwrap();
    provider.id = "deployment".into();
    r.models = std::mem::take(&mut r.models)
        .into_iter()
        .map(|((_, a, m), f)| ((provider.id.clone(), a, m), f))
        .collect();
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

/// A chat whose provider appends what `incremental` names, one turn in.
struct Changing {
    engine: Engine,
    script: Arc<support::Script>,
    registry: Arc<Registries>,
}
impl Changing {
    fn new(incremental: &[Increment], start: &AgentConfig) -> Self {
        let mut r = registry();
        let ModelSource::Listed(rows) = &mut r.providers.get_mut("test").unwrap().models else {
            unreachable!()
        };
        for row in rows {
            row.support.incremental = incremental.to_vec();
            row.support.fast = row.id == "a";
        }
        for model in r.models.values_mut() {
            model.default_reasoning = Some("low".into());
        }
        let registry = Arc::new(r);
        let script = Arc::new(support::Script::with_capabilities(Support {
            fast: true,
            incremental: incremental.to_vec(),
            reasoning: vec!["high".into(), "low".into()],
            ..support::Script::default().support()
        }));
        let chat = Self {
            engine: engine(&registry, &script),
            script,
            registry,
        };
        let created =
            chat.engine
                .create_configured("chat", start, facts(), &chat.authority(&Policy));
        created.unwrap();
        chat.say("one");
        chat
    }
    fn authority<'a>(&'a self, policy: &'a dyn HostPolicy) -> Authority<'a> {
        Authority {
            actor: "operator",
            registries: &self.registry,
            policy,
        }
    }
    fn say(&self, id: &str) -> Vec<ModelItem> {
        self.script.reply(id, "ok", &[]);
        self.engine.send("chat", id, id, Value::Null).unwrap();
        self.engine.turn("chat").unwrap();
        self.script.requests().pop().unwrap()
    }
    fn effort(&self) -> Option<String> {
        self.script.options().pop().unwrap().reasoning_effort
    }
    fn now(&self) -> Configuration {
        self.engine.configuration_at("chat", u64::MAX).unwrap()
    }
    fn change(&self, next: &AgentConfig) -> Vec<Reprocess> {
        let authority = self.authority(&Policy);
        let causes = self.engine.reprocessing("chat", next, &authority);
        let position = self.now().position;
        self.engine
            .change_config("chat", position, next, &authority)
            .unwrap();
        causes.unwrap()
    }
}
fn with_instructions(config: &AgentConfig, text: &str) -> AgentConfig {
    let mut spec = config.spec().clone();
    spec.instructions = Instructions::Own(text.into());
    Arc::new(spec).default_config()
}

#[test]
fn an_appended_effort_leaves_the_context_as_it_was_sent() {
    let chat = Changing::new(&[Increment::Reasoning], &config());
    let before = chat.script.requests().pop().unwrap();
    assert_eq!(chat.effort().as_deref(), Some("low"));
    let high = chat.now().config.with_reasoning("high".into()).unwrap();
    assert_eq!(chat.change(&high), []);
    for id in ["two", "three"] {
        let request = chat.say(id);
        assert_eq!(request[..before.len()], before[..]);
        let efforts = request
            .iter()
            .filter(|item| matches!(item, ModelItem::Reasoning(effort) if effort == "high"));
        assert_eq!(efforts.count(), 1);
        let new = request.iter().position(|i| *i == ModelItem::user("two"));
        let change = request
            .iter()
            .position(|i| matches!(i, ModelItem::Reasoning(_)));
        assert!(new < change, "the change follows its message");
        assert_eq!(chat.effort().as_deref(), Some("low"));
    }
    // Asking for the default by name is not a change.
    let chat = Changing::new(&[Increment::Reasoning], &config());
    let low = chat.now().config.with_reasoning("low".into()).unwrap();
    assert_eq!(chat.change(&low), []);
    assert!(!format!("{:?}", chat.say("two")).contains("Reasoning("));
}

/// Changes are recorded with the request that first carries them. Each later
/// request must repeat them where they were, before that request's reply.
#[test]
fn every_request_repeats_the_one_before_it() {
    let chat = Changing::new(&[Increment::Reasoning, Increment::Instructions], &config());
    let changed = with_instructions(&config(), "new")
        .with_reasoning("high".into())
        .unwrap()
        .with_permissions(PermissionMode::ReadOnly)
        .unwrap();
    assert_eq!(chat.change(&changed), []);
    let mut before = chat.script.requests().pop().unwrap();
    for id in ["two", "three", "four"] {
        let request = chat.say(id);
        assert_eq!(request[..before.len()], before[..], "{id}");
        before = request;
    }
    let sent = format!("{before:?}");
    assert_eq!(sent.matches("Reasoning(").count(), 1, "{sent}");
}

#[test]
fn request_scoped_effort_preserves_the_input_without_an_extra_request() {
    let chat = Changing::new(&[], &config());
    let before = chat.script.requests().pop().unwrap();
    let high = chat.now().config.with_reasoning("high".into()).unwrap();
    assert_eq!(chat.change(&high), []);
    assert_eq!(chat.script.requests().len(), 1);
    let request = chat.say("two");
    assert!(request.starts_with(&before));
    assert!(!request.iter().any(|i| matches!(i, ModelItem::Reasoning(_))));
    assert_eq!(chat.effort().as_deref(), Some("high"));
    let reset = chat.now().config.reset(Field::Reasoning).unwrap();
    assert_eq!(chat.change(&reset), []);
    assert!(chat.say("three").starts_with(&request));
    assert_eq!(chat.effort().as_deref(), Some("low"));
    assert_eq!(chat.script.requests().len(), 3);
}

#[test]
fn another_model_starts_from_the_settings_in_force() {
    let chat = Changing::new(&[Increment::Reasoning, Increment::Instructions], &config());
    let changed = with_instructions(&config(), "new")
        .with_reasoning("high".into())
        .unwrap();
    assert_eq!(chat.change(&changed), []);
    chat.say("two");
    let other = chat.now().config.with_model("b".into()).unwrap();
    let causes = chat.change(&other);
    assert!(causes.contains(&Reprocess::Model), "{causes:?}");
    let request = chat.say("three");
    assert!(matches!(&request[0], ModelItem::Developer(text) if text == "new"));
    assert!(!request.iter().any(|i| matches!(i, ModelItem::Reasoning(_))));
    assert_eq!(chat.effort().as_deref(), Some("low"));
}

#[test]
fn a_replaced_definition_is_appended_or_starts_the_context_over() {
    for incremental in [&[Increment::Instructions][..], &[]] {
        let chat = Changing::new(incremental, &config());
        let before = chat.script.requests().pop().unwrap();
        let next = with_instructions(&config(), "new");
        let causes = chat.change(&next);
        let request = chat.say("two");
        if incremental.is_empty() {
            assert_eq!(causes, [Reprocess::Instructions]);
            assert!(matches!(&request[0], ModelItem::Developer(text) if text == "new"));
        } else {
            assert_eq!(causes, []);
            assert_eq!(request[..before.len()], before[..]);
            assert!(chat.now().effective.appended.is_some());
        }
        assert_eq!(chat.now().config, next);
        let end = chat.now().position;
        assert_eq!(chat.engine.assignment_config("chat", end).unwrap(), next);
        // The log still says what the conversation ran under before.
        let created = chat.engine.configuration_at("chat", 5).unwrap();
        assert_eq!(created.config, config());
    }
}

#[test]
fn a_definition_is_replaced_only_where_the_host_and_conversation_allow_it() {
    struct Keeps;
    impl HostPolicy for Keeps {
        fn check_actor(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn authorize(&self, _: &AgentConfig, _: &Resolved) -> Result<(), String> {
            Ok(())
        }
        fn change(&self, _: &str, _: &AgentConfig, _: &AgentConfig) -> Result<(), String> {
            Ok(())
        }
    }
    let chat = Changing::new(&[], &config());
    let now = chat.now();
    let next = with_instructions(&config(), "new");
    let refused = |next: &AgentConfig, policy: &dyn HostPolicy| {
        let authority = chat.authority(policy);
        chat.engine
            .change_config("chat", now.position, next, &authority)
            .unwrap_err()
            .to_string()
    };
    assert!(refused(&next, &Keeps).contains("definition a conversation began with"));
    let mut spec = config().spec().clone();
    spec.completion = Some(CompletionMode::Text);
    let one_shot = Arc::new(spec).default_config();
    assert!(refused(&one_shot, &Policy).contains("keeps its input"));
    assert_eq!(chat.now().position, now.position);
}

#[test]
fn speed_and_context_size_follow_what_the_model_offers() {
    let chat = Changing::new(&[], &config());
    assert!(!chat.script.options()[0].fast);
    let first = chat.script.requests().pop().unwrap();
    let fast = chat.now().config.with_speed(Speed::Fast).unwrap();
    assert_eq!(chat.change(&fast), []);
    assert_eq!(chat.script.requests().len(), 1);
    let second = chat.say("two");
    assert!(second.starts_with(&first));
    assert!(chat.script.options()[1].fast);
    let normal = chat.now().config.reset(Field::Speed).unwrap();
    assert_eq!(chat.change(&normal), []);
    assert!(chat.say("three").starts_with(&second));
    assert!(!chat.script.options()[2].fast);
    assert_eq!(chat.script.requests().len(), 3);

    let resolve = |c: &AgentConfig| c.resolve(&chat.registry, &Policy);
    let elsewhere = config()
        .with_model("b".into())
        .and_then(|c| c.with_speed(Speed::Fast))
        .unwrap();
    assert!(
        resolve(&elsewhere)
            .unwrap_err()
            .to_string()
            .contains("fast mode")
    );
    let sized = |tokens| config().with_context(ContextSize::Tokens(tokens)).unwrap();
    assert_eq!(
        resolve(&sized(300_000)).unwrap().context_window,
        Some(300_000)
    );
    assert_eq!(resolve(&sized(128_000)).unwrap().context_window, None);
    assert!(resolve(&sized(400_001)).is_err());
    // A larger window sends nothing different.
    let larger = chat
        .now()
        .config
        .with_context(ContextSize::Tokens(300_000))
        .unwrap();
    assert_eq!(chat.change(&larger), []);
    assert_eq!(chat.now().effective.facts().context_window, 300_000);
}

/// Saved definitions and choices are found by the hash of their JSON, so a
/// new setting must not appear in one that never used it.
#[test]
fn unused_settings_leave_saved_definitions_unchanged() {
    let model = serde_json::to_value(ModelConfig::default()).unwrap();
    let names: Vec<&String> = model.as_object().unwrap().keys().collect();
    assert_eq!(
        names,
        ["reasoning", "provider", "harness", "provider_tools"]
    );
    let read: ModelConfig = serde_json::from_value(model).unwrap();
    assert_eq!(read, ModelConfig::default());

    let resolved = config().resolve(&registry(), &Policy).unwrap();
    let resolved = serde_json::to_value(resolved).unwrap();
    assert!(resolved.get("fast").is_none() && resolved.get("context_window").is_none());
    let support = serde_json::to_value(Support::default()).unwrap();
    assert!(support.get("fast").is_none() && support.get("incremental").is_none());
}

#[test]
fn one_model_can_have_distinct_defaults_and_limits_on_two_connections() {
    let mut r = registry();
    let mut second = r.providers["test"].clone();
    second.id = "other".into();
    let mut facts = r.models[&("test".into(), "x".into(), "a".into())].clone();
    facts.context_window = 42_000;
    facts.default_reasoning = Some("low".into());
    r.register_model("other", "new", facts);
    r.accounts.push(Account {
        provider: "other".into(),
        fingerprint: "new".into(),
    });
    r.providers.insert("other".into(), second);
    r.tool_calling.insert(("other".into(), "a".into()));
    for (name, window) in [("test", 128_000), ("other", 42_000)] {
        let config = config()
            .with_provider(ProviderPick::Named(name.into()))
            .unwrap();
        let resolution = config.resolve(&r, &Policy).unwrap();
        assert_eq!(r.facts(&resolution).unwrap().context_window, window);
    }
}

#[test]
fn family_names_round_trip_old_and_new_catalogs() {
    for legacy in [
        serde_json::json!("Claude"),
        serde_json::json!("Gpt"),
        serde_json::json!("DeepSeek"),
        serde_json::json!({"Other":"custom"}),
        serde_json::json!("new-family"),
    ] {
        let decoded: Family = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), legacy);
    }
}

#[test]
fn contract_revision_is_admitted_independently_of_harness() {
    let mut r = registry();
    let ModelSource::Listed(rows) = &mut r.providers.get_mut("test").unwrap().models else {
        unreachable!()
    };
    for row in rows {
        row.contract = Some(WireContract::new("fixture", 1));
    }
    let mut spec = config().spec().clone();
    let ModelSetting::Any { overrides, .. } = &mut spec.model else {
        unreachable!()
    };
    overrides.entry("a".into()).or_default().wire_contract = Some(WireContract::new("fixture", 2));
    let pinned = Arc::new(spec).default_config();
    assert!(
        pinned
            .resolve(&r, &Policy)
            .unwrap_err()
            .to_string()
            .contains("wire contract")
    );
    assert!(config().resolve(&r, &Policy).is_ok());
}

#[test]
fn only_the_original_revision_can_continue_a_pre_contract_configuration() {
    let chat = Changing::new(&[], &config());
    let now = chat.now();
    let mut previous = now.effective.clone();
    previous.provider_model.contract = None;
    let mut next = previous.clone();
    for revision in [1, 2] {
        next.provider_model.contract = Some(WireContract::new("test", revision));
        assert_eq!(
            previous
                .reprocessing(&now.config, &next, &now.config)
                .contains(&Reprocess::Destination),
            revision != 1
        );
    }
}
