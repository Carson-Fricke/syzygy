use super::*;
use crate::support::{self, Script, Seen};
use runtime::{contracts::model::ModelItem, engine::read::Fact};
use std::sync::Arc;
use tempfile::{TempDir, tempdir};

struct Fixture {
    directory: TempDir,
    home: Home,
    chats: Chats,
}

/// A saved chat on `model` that has sent one message, when `used`.
fn fixture(model: &str, used: bool) -> Fixture {
    let directory = tempdir().unwrap();
    let home = support::home(directory.path());
    let chats = support::chats_with(&home);
    let mut binding = support::binding(directory.path());
    let edit = Edit::Model {
        provider: None,
        model: Some(model.into()),
    };
    binding.config = edit.apply(&binding.config, "claude").unwrap();
    chats.create("chat", &binding).unwrap();
    let fixture = Fixture {
        directory,
        home,
        chats,
    };
    if used {
        fixture.say("first", "Hello.");
    }
    fixture
}

impl Fixture {
    fn say(&self, id: &str, text: &str) -> Vec<ModelItem> {
        let binding = self.chats.binding("chat").unwrap();
        let script = Arc::new(Script::serving(binding.config.model()));
        script.reply(&format!("reply-{id}"), "Hi.", &[]);
        let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
        let input = Some((id.to_owned(), text.to_owned()));
        self.chats.drive("chat", run, input).unwrap();
        script.requests().remove(0).0
    }

    fn plan(&self, edit: Edit) -> Option<Plan> {
        plan(&self.chats, &self.home, "chat", vec![edit]).unwrap()
    }

    fn apply(&self, edit: Edit) -> Vec<Reprocess> {
        let plan = self.plan(edit).unwrap();
        plan.save(&self.chats, "chat").unwrap();
        plan.causes
    }
}

fn model(id: &str) -> Edit {
    Edit::Model {
        provider: None,
        model: Some(id.into()),
    }
}

#[test]
fn a_change_is_saved_at_once_and_sent_with_the_next_message() {
    let f = fixture("claude-opus-5-5", true);
    assert_eq!(f.apply(Edit::Reasoning("high".into())), []);
    let saved = f.chats.settings("chat").unwrap();
    assert_eq!(saved.config.values().unwrap().reasoning, "high");
    let sent = f.say("second", "Go on.");
    assert_eq!(sent.last(), Some(&ModelItem::Reasoning("high".into())));
    // Choosing what is already chosen changes nothing.
    assert!(f.plan(Edit::Reasoning("high".into())).is_none());
    // Returning to the agent's own setting is a change like any other.
    f.apply(Edit::Reset(Field::Reasoning));
    let saved = f.chats.settings("chat").unwrap();
    assert!(saved.config.inspect().iter().all(|view| match view.field {
        Field::Reasoning => !view.explicit,
        _ => true,
    }));
}

#[test]
fn local_permission_edits_append_a_short_note_and_preserve_prior_input() {
    let f = fixture("claude-opus-5-5", false);
    let first = f.say("first", "Hello.");
    assert!(
        f.apply(Edit::Permissions(PermissionMode::ReadOnly))
            .is_empty()
    );
    assert_eq!(
        f.chats.settings("chat").unwrap().facts.permissions,
        PermissionMode::ReadOnly
    );
    let second = f.say("second", "Continue.");
    assert_eq!(&second[..first.len()], first);
    let updates = second[first.len()..]
        .iter()
        .filter_map(|item| match item {
            ModelItem::Developer(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        updates,
        ["Local permissions changed. Commands and edits are denied."]
    );

    assert!(f.apply(Edit::Reset(Field::Permissions)).is_empty());
    assert_eq!(
        f.chats.settings("chat").unwrap().facts.permissions,
        PermissionMode::Ask
    );
}

#[test]
fn request_options_and_permissions_never_repeat_an_accepted_warning() {
    let f = fixture("claude-opus-5-5", true);
    // Simulate an accepted change before the next send and an already full window.
    let edits = vec![
        Edit::Harness(HarnessPick::Named("codex".into())),
        Edit::Context(ContextSize::Tokens(200_000)),
        Edit::Speed(Speed::Fast),
    ];
    let change = plan(&f.chats, &f.home, "chat", edits).unwrap().unwrap();
    assert!(change.causes.contains(&Reprocess::Harness));
    assert!(change.warning(250_000).unwrap().contains("summarized"));
    change.save(&f.chats, "chat").unwrap();
    for edit in [
        Edit::Permissions(PermissionMode::ReadOnly),
        Edit::Reasoning("high".into()),
        Edit::Speed(Speed::Standard),
        Edit::Reset(Field::Speed),
        Edit::Reset(Field::Reasoning),
        Edit::Reset(Field::Permissions),
    ] {
        let change = f.plan(edit.clone()).unwrap();
        assert_eq!(change.causes, [], "{edit:?}");
        assert_eq!(change.warning(250_000), None, "{edit:?}");
        change.save(&f.chats, "chat").unwrap();
    }
}

#[test]
fn only_changes_that_cost_the_context_again_warn() {
    let f = fixture("claude-opus-5-5", true);
    let warning = |edit| f.plan(edit).unwrap().warning(42_800);
    let reprocess = "Your next message will reprocess about 42,800 tokens. \
                     This may increase usage and take longer.";
    assert_eq!(warning(Edit::Reasoning("low".into())), None);
    assert_eq!(warning(Edit::Permissions(PermissionMode::ReadOnly)), None);
    assert_eq!(
        warning(model("claude-sonnet-5-5")).as_deref(),
        Some(reprocess)
    );
    assert_eq!(
        warning(Edit::Harness(HarnessPick::Named("codex".into()))).as_deref(),
        Some(reprocess)
    );
    assert_eq!(warning(Edit::Speed(Speed::Fast)), None);
    let (local, hosted) = syzygy_app_definitions::tools::split(&[]);
    assert_eq!(
        warning(Edit::Tools(local, hosted)).as_deref(),
        Some(reprocess)
    );

    // A chat that has sent nothing has nothing to process again.
    let f = fixture("claude-opus-5-5", false);
    let plan = f.plan(model("claude-sonnet-5-5")).unwrap();
    assert_eq!(plan.causes, []);
    assert_eq!(plan.warning(0), None);
}

#[test]
fn a_smaller_window_explains_that_the_chat_is_summarized() {
    let f = fixture("claude-opus-5-5", true);
    let smaller = f.plan(Edit::Context(ContextSize::Tokens(200_000))).unwrap();
    assert_eq!(smaller.smaller_window, Some(200_000));
    assert_eq!(smaller.warning(100_000), None);
    assert_eq!(
        smaller.warning(250_000).as_deref(),
        Some(
            "The conversation no longer fits: it uses about 250,000 tokens and the new limit \
             is 200,000. It will be summarized first."
        )
    );
    f.apply(Edit::Compaction(Compaction::None));
    let smaller = f.plan(Edit::Context(ContextSize::Tokens(200_000))).unwrap();
    let warning = smaller.warning(250_000).unwrap();
    assert!(warning.ends_with("Turn on summaries to continue this chat."));
}

#[test]
fn another_provider_is_named_before_it_gets_the_conversation() {
    let f = fixture("claude-opus-5-5", true);
    let mut plan = f.plan(model("claude-sonnet-5-5")).unwrap();
    plan.next.account.provider = "deepseek".into();
    plan.causes = vec![Reprocess::Destination, Reprocess::Model];
    assert_eq!(
        plan.warning(1_500).as_deref(),
        Some(
            "Your next message will send this conversation to DeepSeek, which will process \
             about 1,500 tokens. This may increase usage and take longer."
        )
    );
}

#[test]
fn an_agent_replaces_the_chats_settings_and_older_requests_keep_theirs() {
    let f = fixture("claude-opus-5-5", true);
    f.apply(Edit::Reasoning("low".into()));
    let before = f.chats.settings("chat").unwrap();
    let agent = syzygy_app_definitions::agents::Agent {
        reasoning_effort: Some("max".into()),
        instructions: "Answer in one line.".into(),
        ..syzygy_app_definitions::agents::Agent::plain("claude", "claude-opus-5-5")
    };
    let brief = agent.definition(Some("brief")).unwrap();
    f.apply(Edit::Agent(Box::new(brief.clone())));
    let after = f.chats.settings("chat").unwrap();
    assert_eq!(after.config, brief);
    let engine = f.chats.engine();
    let replayed = engine.configuration_at("chat", before.position).unwrap();
    assert_eq!(replayed.config, before.config);
    // What it now follows is added after what the model already read.
    let sent = format!("{:?}", f.say("second", "Go on."));
    assert!(sent.contains("Answer in one line."), "{sent}");
}

#[test]
fn the_history_describes_each_change() {
    let f = fixture("claude-opus-5-5", true);
    f.apply(Edit::Reasoning("high".into()));
    f.apply(Edit::Permissions(PermissionMode::Autonomous));
    f.apply(Edit::Speed(Speed::Fast));
    f.apply(Edit::Context(ContextSize::Tokens(200_000)));
    f.apply(Edit::Compaction(
        syzygy_app_definitions::agents::summaries("80%").unwrap(),
    ));
    f.apply(model("claude-sonnet-5-5"));
    let mut settings: Option<Resolution> = None;
    let mut lines = vec![];
    for event in f.chats.events("chat", 0).unwrap() {
        let next = match event.fact {
            Fact::ConfigCreated(change) => change.effective,
            Fact::ConfigChanged(change) => change.effective,
            _ => continue,
        };
        if let Some(last) = &settings {
            lines.push(describe(last, &next));
        }
        settings = Some(next);
    }
    assert_eq!(
        lines[..5],
        [
            ["Reasoning: medium → high"],
            ["Permissions: Ask → Autonomous"],
            ["Fast mode: off → on"],
            ["Context window: 1,000,000 → 200,000"],
            ["Summaries: at 100% → at 80%"],
        ]
    );
    assert!(lines[5].contains(&"Model: claude-opus-5-5 → claude-sonnet-5-5".to_owned()));
    assert!(f.directory.path().exists());
}

#[cfg(feature = "desktop")]
#[test]
fn desktop_web_tools_are_admitted_and_can_be_reset() {
    let f = fixture("claude-opus-5-5", false);
    let names = ["search_web", "fetch_url", "browser"];
    let tools = names.into_iter().map(str::to_owned).collect();
    f.apply(Edit::Application(tools));
    assert_eq!(
        f.chats.settings("chat").unwrap().config.application_tools(),
        names
    );
    f.say("web", "Hello");
    f.apply(Edit::Reset(Field::Tools));
    assert!(
        f.chats
            .settings("chat")
            .unwrap()
            .config
            .application_tools()
            .is_empty()
    );
}
