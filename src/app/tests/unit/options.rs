use super::*;
use runtime::contracts::model::ProviderToolKind;
use syzygy_app_definitions::agents::Agent;

fn codex(model: &str) -> ServedModel {
    runtime::responses::catalog::model(model)
}
fn claude(model: &str) -> ServedModel {
    runtime::anthropic::catalog::model(model)
}
fn labels<T>(choices: &[Choice<T>]) -> Vec<&str> {
    choices.iter().map(|choice| choice.label.as_str()).collect()
}
fn selected<T>(choices: &[Choice<T>]) -> Vec<&str> {
    let chosen = choices.iter().filter(|choice| choice.selected);
    chosen.map(|choice| choice.label.as_str()).collect()
}

#[test]
fn a_model_offers_only_the_settings_it_has() {
    let opus = claude("claude-opus-5-5");
    let efforts = efforts(Some(&opus), "");
    assert_eq!(
        labels(&efforts),
        ["Low", "Medium", "High", "Extra high", "Max"]
    );
    // What is in effect is shown, chosen or not.
    assert_eq!(selected(&efforts), ["Medium"]);
    assert_eq!(selected(&super::efforts(Some(&opus), "max")), ["Max"]);
    assert_eq!(fast(Some(&opus), Speed::ModelDefault), Some(false));
    assert_eq!(fast(Some(&opus), Speed::Fast), Some(true));
    assert_eq!(fast(Some(&claude("claude-sonnet-5-5")), Speed::Fast), None);
    // These start fast unless told otherwise.
    let sol = codex("gpt-6-sol");
    assert_eq!(fast(Some(&sol), Speed::ModelDefault), Some(true));
    assert_eq!(fast(Some(&sol), Speed::Standard), Some(false));
    // Nothing is offered for a model nothing is known about.
    assert!(super::efforts(None, "").is_empty());
    assert_eq!(fast(None, Speed::Fast), None);
}

#[test]
fn a_window_is_offered_only_when_there_is_another_to_have() {
    let mut model = codex("gpt-6-sol");
    (model.context_window, model.max_context_window) = (272_000, Some(1_050_000));
    let sizes = windows(Some(&model), ContextSize::ModelDefault);
    assert_eq!(labels(&sizes), ["272K", "1.05M"]);
    assert_eq!(selected(&sizes), ["272K"]);
    assert_eq!(sizes[0].value, ContextSize::ModelDefault);
    assert_eq!(sizes[1].value, ContextSize::Tokens(1_050_000));
    let sizes = windows(Some(&model), ContextSize::Tokens(100_000));
    assert_eq!(selected(&sizes), ["100K"]);
    model.max_context_window = None;
    assert!(windows(Some(&model), ContextSize::ModelDefault).is_empty());
    assert_eq!(size(1_000_000), "1M");
}

#[test]
fn harness_and_summary_choices_name_what_is_in_effect() {
    let opus = claude("claude-opus-5-5");
    let harnesses = harnesses(Some(&opus), &HarnessPick::ModelDefault);
    assert_eq!(
        labels(&harnesses),
        [
            "Automatic (Claude Code)",
            "Claude Code",
            "Codex",
            "DSH",
            "Plain"
        ]
    );
    assert_eq!(selected(&harnesses), ["Automatic (Claude Code)"]);
    assert_eq!(selected(&summaries(Some(1.))), ["Automatic"]);
    assert_eq!(selected(&summaries(None)), ["Off"]);
    let custom = summaries(Some(0.75));
    assert_eq!(selected(&custom), ["At 75%"]);
    // Every choice is one `agents.json` accepts.
    for choice in custom {
        syzygy_app_definitions::agents::summaries(&choice.value).unwrap();
    }
}

#[test]
fn provider_tools_are_offered_where_the_model_has_them() {
    let agent = Agent::plain("claude", "claude-opus-5-5");
    let config = agent.definition(None).unwrap();
    let values = config.values().unwrap();
    let apps = config.application_tools();
    let mut model = claude("claude-opus-5-5");
    model.support.provider_tools = vec![ProviderToolKind::WebSearch];
    let grants = grants(Some(&model), &values, apps);
    let search = grants.iter().position(|c| c.label == "Search web (auto)");
    let search = search.unwrap();
    assert!(!grants[search].selected);
    assert!(!labels(&grants).contains(&"Read web pages"));
    let search = grants[search].value;
    let chosen = regranted(&values, apps, search);
    let defaults = agent.grants(true).unwrap();
    let mut with_search = defaults.clone();
    with_search.push(Grant::Application(syzygy_harness::profiles::web::SEARCH));
    assert_eq!(chosen, with_search);
    let (local, hosted) = syzygy_app_definitions::tools::split(&chosen);
    assert!(local.contains(Capability::Shell));
    assert!(hosted.is_empty());
    let shell = Grant::Local(Capability::Shell);
    let without_shell: Vec<_> = defaults.into_iter().filter(|g| *g != shell).collect();
    assert_eq!(regranted(&values, apps, shell), without_shell);
}

#[test]
fn a_tool_the_model_cannot_use_is_kept_for_the_next_model() {
    let agent = Agent::plain("deepseek", "deepseek-v4-pro");
    let values = agent.definition(None).unwrap().values().unwrap();
    let models = runtime::openrouter::catalog::deepseek();
    let model = models.iter().find(|m| m.id == "deepseek-v4-pro").unwrap();
    let grants = grants(Some(model), &values, &[]);
    assert!(!labels(&grants).contains(&"View images"));
    let without_shell = regranted(&values, &[], Grant::Local(Capability::Shell));
    assert!(without_shell.contains(&Grant::Local(Capability::ViewImages)));
    // DeepSeek doesn't say which effort it uses by itself.
    assert_eq!(selected(&efforts(Some(model), "")), ["Model default"]);
    assert_eq!(labels(&efforts(Some(model), "max")), ["High", "Max"]);
}

#[test]
fn web_tools_round_trip_separately_from_hosted_tools() {
    let mut agent = Agent::plain("chatgpt", "gpt-5.5");
    agent.tools = Some(vec![
        "search_web".into(),
        "fetch_url".into(),
        "browser".into(),
        "shell".into(),
    ]);
    let config = agent.definition(None).unwrap();
    let values = config.values().unwrap();
    let apps = config.application_tools();
    assert_eq!(apps, ["search_web", "fetch_url", "browser"]);
    assert!(values.provider_tools.is_empty());
    let switched = regranted(&values, apps, Grant::Application("browser"));
    assert_eq!(
        syzygy_app_definitions::tools::application_tools(&switched),
        ["search_web".to_owned(), "fetch_url".to_owned()]
            .into_iter()
            .collect()
    );
    assert!(switched.contains(&Grant::Local(Capability::Shell)));
}
