use super::*;
use std::fs;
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
    let chat = options(&[]);
    let models = serde_json::from_str(
        r#"[{"slug":"first","display_name":"First"},{"slug":"second","display_name":"Second"}]"#,
    )
    .unwrap();
    let profile = chat.profile(home.path(), || Ok(models)).unwrap();
    assert_eq!(profile.provider, "chatgpt");
    assert_eq!(profile.model, "first");
    assert_eq!(profile.reasoning_effort, None);
    assert!(!home.path().join("agents.json").exists());

    let error = chat.profile(home.path(), || Ok(vec![])).unwrap_err();
    assert!(error.to_string().contains("no models"));
}

#[test]
fn explicit_selections_and_existing_catalogs_never_trigger_model_discovery() {
    let home = tempdir().unwrap();
    let catalog = home.path().join("agents.json");
    let resolve =
        |args: &[&str]| options(args).profile(home.path(), || panic!("unexpected model lookup"));
    for args in [
        ["--agent", "primary"],
        ["--config", catalog.to_str().unwrap()],
    ] {
        let error = resolve(&args).unwrap_err();
        assert!(error.to_string().contains("could not read agent catalog"));
    }

    fs::create_dir(&catalog).unwrap();
    let error = resolve(&[]).unwrap_err();
    assert!(error.to_string().contains("could not read agent catalog"));
    fs::remove_dir(&catalog).unwrap();

    fs::write(&catalog, "malformed").unwrap();
    let error = resolve(&[]).unwrap_err();
    assert!(error.to_string().contains("invalid agent catalog"));
    let ad_hoc = resolve(&["--provider", "claude", "--model", "claude-sonnet-5-5"]).unwrap();
    assert_eq!(ad_hoc.provider, "claude");
    assert_eq!(ad_hoc.model, "claude-sonnet-5-5");

    fs::write(
        &catalog,
        r#"{
        "profiles": {"custom": {"provider": "openrouter", "model": "vendor/model"}},
        "agents": {"primary": {"model_profile": "custom"}}
    }"#,
    )
    .unwrap();
    let configured = resolve(&[]).unwrap();
    assert_eq!(configured.provider, "openrouter");
    assert_eq!(configured.model, "vendor/model");
}
