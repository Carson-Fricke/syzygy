use super::*;
use runtime::engine::configuration::{
    Capability, HarnessPick, Instructions, PermissionMode, ProviderPick,
};
use std::fs;
use syzygy_app_definitions::tools::{self, GRANTS, Grant};
use tempfile::tempdir;

fn options(args: &[&str]) -> ChatOptions {
    let cli = Cli::parse_from(["syzygy", "chat"].into_iter().chain(args.iter().copied()));
    let Action::Chat { options, .. } = cli.command else {
        unreachable!()
    };
    options
}

#[test]
fn without_a_catalog_a_new_chat_uses_the_first_listed_chatgpt_model() {
    let home = tempdir().unwrap();
    let catalog = home.path().join("agents.json");
    let chat = options(&[]);
    let models = ["gpt-6.3-astra", "gpt-6-sol"].map(runtime::responses::catalog::model);
    let app = support::home(home.path());
    let (name, agent) = chat.agent(&app, || Ok(models.into())).unwrap();
    assert_eq!(
        (name, agent),
        (None, Agent::plain("chatgpt", "gpt-6.3-astra"))
    );
    assert!(!catalog.exists());

    let error = chat.agent(&app, || Ok(vec![])).unwrap_err();
    assert!(error.to_string().contains("no models"));
}

#[test]
fn login_and_logout_select_exactly_one_provider() {
    for command in ["login", "logout"] {
        let selected = |args: &[&str]| {
            let cli = Cli::parse_from(["syzygy", command].into_iter().chain(args.iter().copied()));
            match cli.command {
                Action::Login(options) | Action::Logout(options) => options.selected(),
                _ => unreachable!(),
            }
        };
        assert!(matches!(selected(&[]), LoginProvider::ChatGpt));
        assert!(matches!(selected(&["codex"]), LoginProvider::Codex));
        assert!(matches!(
            selected(&["--provider", "codex"]),
            LoginProvider::Codex
        ));
        assert!(matches!(
            selected(&["claude-subscription"]),
            LoginProvider::ClaudeSubscription
        ));
        assert!(matches!(
            selected(&["github-copilot"]),
            LoginProvider::GithubCopilot
        ));
        assert!(
            Cli::try_parse_from(["syzygy", command, "chatgpt", "--provider", "codex"]).is_err()
        );
    }
}

#[test]
fn one_model_can_be_registered_for_both_responses_providers() {
    use runtime::engine::configuration::{AuthKind, ModelSource, WireKind};

    let mut registry = Default::default();
    for (provider, endpoint, auth) in [
        (
            "chatgpt",
            "https://api.openai.com/v1",
            AuthKind::SignIn("chatgpt".into()),
        ),
        (
            "codex",
            "https://chatgpt.com/backend-api/codex",
            AuthKind::SignIn("codex".into()),
        ),
    ] {
        let account = Account {
            provider: provider.into(),
            fingerprint: "same-user".into(),
        };
        providers::add(&mut registry, &account, "gpt-6-sol", None).unwrap();
        let spec = &registry.providers[provider];
        assert_eq!(spec.endpoint.as_str(), endpoint);
        assert_eq!(spec.auth, auth);
        let ModelSource::Listed(rows) = &spec.models else {
            panic!("expected listed model")
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].wire, WireKind::OpenAiResponses);
        assert_eq!(
            rows[0].contract,
            Some(providers::wire_contract(provider).unwrap())
        );
        assert!(registry.accounts.contains(&account));
    }
    assert_ne!(
        providers::wire_contract("codex").unwrap(),
        providers::wire_contract("chatgpt").unwrap()
    );
    assert_eq!(registry.providers.len(), 2);
    assert_eq!(registry.accounts.len(), 2);
}

#[test]
fn workers_keep_the_selected_responses_provider_and_account() {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    for provider in ["chatgpt", "codex"] {
        let mut registry = Default::default();
        let config = Agent::plain(provider, "gpt-6-sol")
            .definition(None)
            .unwrap();
        let account = Account {
            provider: provider.into(),
            fingerprint: "same-user".into(),
        };
        home.supply(&mut registry, &config, &account, PermissionMode::ReadOnly)
            .unwrap();
        let worker = &registry.delegates["worker"];
        assert!(
            !worker
                .application_tools()
                .iter()
                .any(|t| t == "launch_workflow")
        );
        assert_eq!(
            worker.provider_pick().unwrap(),
            ProviderPick::Named(provider.into())
        );
        assert_eq!(registry.accounts, [account]);
        assert_eq!(registry.providers.len(), 1);
        assert!(registry.providers.contains_key(provider));
    }
}

#[test]
fn new_chats_know_how_much_their_model_holds() {
    for (provider, model, window) in [
        ("claude", "claude-opus-5-6", 1_000_000),
        ("claude-subscription", "claude-opus-5-6", 1_000_000),
        ("chatgpt", "gpt-6-sol", 272_000),
        ("deepseek", "deepseek-v4-pro", 1_000_000),
    ] {
        let account = Account {
            provider: provider.into(),
            fingerprint: "account".into(),
        };
        let mut registry = Default::default();
        providers::add(&mut registry, &account, model, None).unwrap();
        assert_eq!(
            registry.models[&(provider.into(), "account".into(), model.into())].context_window,
            window,
            "{model}"
        );
    }
}

#[test]
fn explicit_selections_and_existing_catalogs_never_trigger_model_discovery() {
    let home = tempdir().unwrap();
    let catalog = home.path().join("agents.json");
    let app = support::home(home.path());
    let resolve = |args: &[&str]| {
        let found = options(args).agent(&app, || panic!("unexpected model lookup"));
        found.map(|(_, agent)| agent)
    };
    for args in [
        ["--agent", "primary"],
        ["--config", catalog.to_str().unwrap()],
    ] {
        let error = resolve(&args).unwrap_err();
        assert!(error.to_string().contains("could not read agent catalog"));
    }

    let factory = resolve(&["--agent", "software-factory"]).unwrap();
    assert_eq!(factory.provider, "chatgpt");
    assert_eq!(factory.harness.as_deref(), Some("codex"));
    assert_eq!(factory.reasoning_effort.as_deref(), Some("xhigh"));
    assert!(!catalog.exists());
    assert!(
        factory
            .tools
            .unwrap()
            .contains(&"launch_workflow".to_owned())
    );
    fs::create_dir(&catalog).unwrap();
    let error = resolve(&[]).unwrap_err();
    assert!(error.to_string().contains("could not read agent catalog"));
    fs::remove_dir(&catalog).unwrap();

    fs::write(&catalog, "malformed").unwrap();
    let error = resolve(&[]).unwrap_err();
    assert!(error.to_string().contains("invalid agent catalog"));
    let ad_hoc = resolve(&["--provider", "claude", "--model", "claude-sonnet-5-5"]).unwrap();
    assert_eq!(ad_hoc, Agent::plain("claude", "claude-sonnet-5-5"));
    for provider in ["chatgpt", "codex"] {
        let agent = resolve(&["--provider", provider, "--model", "gpt-6-sol"]).unwrap();
        assert_eq!(agent, Agent::plain(provider, "gpt-6-sol"));
    }

    fs::write(
        &catalog,
        r#"{
        "agents": {"primary": {"provider": "openrouter", "model": "vendor/model"}}
    }"#,
    )
    .unwrap();
    let configured = resolve(&[]).unwrap();
    assert_eq!(configured, Agent::plain("openrouter", "vendor/model"));
    let factory = resolve(&["--agent", "software-factory"]).unwrap();
    assert_eq!(factory.provider, configured.provider);
    assert_eq!(factory.model, configured.model);
    assert!(factory.reasoning_effort.is_none());
}

#[test]
fn agent_selections_are_checked_as_a_whole_and_unknown_roles_are_rejected() {
    let home = tempdir().unwrap();
    let config = home.path().join("agents.json");
    let app = support::home(home.path());
    let resolve = |name: &str| {
        let found = options(&["--agent", name]).agent(&app, || panic!("unexpected lookup"));
        found.map(|(_, agent)| agent)
    };
    let mut data = serde_json::json!({"agents":{"primary":{"provider":"chatgpt","model":"a","reasoning_effort":"medium"},"research":{"provider":"openrouter","model":"b"}}});
    fs::write(&config, data.to_string()).unwrap();
    assert!(
        resolve("other")
            .unwrap_err()
            .to_string()
            .contains("Unknown agent")
    );
    let fallback = resolve("primary").unwrap();
    assert_eq!(fallback.model, "a");
    assert_eq!(fallback.provider, "chatgpt");
    assert_eq!(fallback.reasoning_effort.as_deref(), Some("medium"));
    assert_eq!(resolve("research").unwrap().model, "b");
    for value in ["", "unknown", " chatgpt", "chatgpt\n"] {
        data["agents"]["research"]["provider"] = value.into();
        fs::write(&config, data.to_string()).unwrap();
        assert!(resolve("primary").is_err());
    }
    data["agents"].as_object_mut().unwrap().remove("primary");
    fs::write(&config, data.to_string()).unwrap();
    assert!(resolve("research").is_err());
}

#[test]
fn an_agent_starts_chats_from_its_own_settings() {
    let agent: Agent = serde_json::from_value(serde_json::json!({
        "provider": "claude",
        "model": "claude-opus-5-5",
        "reasoning_effort": "high",
        "fast": true,
        "context_window": 200_000,
        "harness": "codex",
        "compaction": "80%",
        "instructions": "Answer in one line.",
        "replace_prompt": true,
        "permissions": "accept-edits",
        "tools": ["read-files", "search", "web-search"],
        "skills": ["release"],
        "delegates": ["research"],
    }))
    .unwrap();
    let config = agent.definition(Some("coding")).unwrap();
    let values = config.values().unwrap();
    assert_eq!(config.model(), "claude-opus-5-5");
    assert_eq!(
        config.provider_pick().unwrap(),
        ProviderPick::Named("claude".into())
    );
    assert_eq!(values.reasoning, "high");
    assert_eq!(values.speed, Speed::Fast);
    assert_eq!(values.context, ContextSize::Tokens(200_000));
    assert_eq!(values.harness, HarnessPick::Named("codex".into()));
    assert_eq!(values.compaction, Some(0.8));
    assert_eq!(values.permissions, PermissionMode::AcceptEdits);
    assert_eq!(values.skills, ["release"]);
    let granted = GRANTS
        .iter()
        .filter(|(g, ..)| tools::granted(&values, config.application_tools(), *g));
    let granted: Vec<_> = granted.map(|(_, id, _)| *id).collect();
    assert_eq!(granted, ["read-files", "search", "search_web"]);
    assert_eq!(config.delegates(), ["research"]);
    assert_eq!(config.delegation_budget(), 16);
    assert_eq!(
        config.spec().instructions,
        Instructions::Own("Answer in one line.".into())
    );
    // They are defaults, so a chat can change one and return to it.
    assert!(config.inspect().iter().all(|view| !view.explicit));
    let changed = config.with_reasoning("low".into()).unwrap();
    assert_eq!(changed.reset(Field::Reasoning).unwrap(), config);

    // An agent that names only a model is the plain coding definition.
    let plain = Agent::plain("claude", "claude-opus-5-5");
    let values = plain.definition(None).unwrap().values().unwrap();
    assert!(tools::granted(
        &values,
        &[],
        Grant::Local(Capability::Shell)
    ));
    assert_eq!(values.compaction, Some(1.0));
    assert_eq!(values.permissions, PermissionMode::Autonomous);
}

#[test]
fn saved_agents_are_checked_and_written_whole() {
    let home = tempdir().unwrap();
    let path = home.path().join("nested").join("agents.json");
    let mut agents = Agents::default();
    assert!(agents.save(&path).is_err());
    let primary = Agent::plain("claude", "claude-opus-5-5");
    agents.agents.insert("primary".into(), primary.clone());
    agents.save(&path).unwrap();
    assert_eq!(Agents::load(&path).unwrap(), Some(agents.clone()));
    // What an agent leaves out stays out of the file.
    let saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        saved["agents"]["primary"],
        serde_json::json!({"provider": "claude", "model": "claude-opus-5-5"})
    );

    for (field, value, problem) in [
        ("delegates", serde_json::json!(["gone"]), "is not saved"),
        ("tools", serde_json::json!(["fly"]), "unknown tool"),
        ("compaction", "0%".into(), "compaction is on, off"),
        ("permissions", "root".into(), "unknown permissions"),
        ("replace_prompt", true.into(), "replaces the harness prompt"),
    ] {
        let mut entry = serde_json::to_value(&primary).unwrap();
        entry[field] = value;
        let mut refused = agents.clone();
        let agent = serde_json::from_value(entry).unwrap();
        refused.agents.insert("other".into(), agent);
        let error = refused.save(&path).unwrap_err().to_string();
        assert!(error.contains(problem), "{field}: {error}");
        assert_eq!(Agents::load(&path).unwrap(), Some(agents.clone()));
    }
}

#[test]
fn agents_saved_with_model_profiles_still_load() {
    let home = tempdir().unwrap();
    let path = home.path().join("agents.json");
    let saved = r#"{
        "profiles": {"daily": {"provider": "chatgpt", "model": "gpt-6.3-astra", "reasoning_effort": "high"}},
        "agents": {"primary": {"model_profile": "daily"}}
    }"#;
    fs::write(&path, saved).unwrap();
    let agents = Agents::load(&path).unwrap().unwrap();
    let expected = Agent {
        reasoning_effort: Some("high".into()),
        ..Agent::plain("chatgpt", "gpt-6.3-astra")
    };
    assert_eq!(*agents.get("primary").unwrap(), expected);
    // Reading leaves the file alone.
    assert_eq!(fs::read_to_string(&path).unwrap(), saved);

    fs::write(&path, saved.replace(r#": "daily""#, r#": "gone""#)).unwrap();
    let error = Agents::load(&path).unwrap_err().to_string();
    assert!(error.contains("invalid agent catalog"), "{error}");
}

#[test]
fn renaming_an_agent_keeps_its_place_with_others() {
    let mut agents = Agents::default();
    let plain = Agent::plain("claude", "claude-opus-5-5");
    // The first agent saved brings the primary one every catalog needs.
    agents.put(None, "research", plain.clone(), &plain).unwrap();
    assert_eq!(
        agents.agents.keys().collect::<Vec<_>>(),
        ["primary", "research"]
    );
    let lead = Agent {
        delegates: vec!["research".into()],
        ..plain.clone()
    };
    agents
        .put(Some("primary"), "primary", lead, &plain)
        .unwrap();
    agents
        .put(Some("research"), "reader", plain.clone(), &plain)
        .unwrap();
    assert_eq!(agents.agents["primary"].delegates, ["reader"]);
    assert_eq!(agents.agents.len(), 2);

    let taken = agents.clone().put(None, "reader", plain.clone(), &plain);
    assert!(taken.unwrap_err().to_string().contains("already saved"));
    let renamed = agents.put(Some("primary"), "lead", plain.clone(), &plain);
    assert!(renamed.unwrap_err().to_string().contains("named primary"));
}
