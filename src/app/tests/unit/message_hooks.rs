//! End-to-end through the host, real child processes, the model stream and replay.
use super::*;
use std::path::Path;

fn hook(event: &str, expected: &str, action: &str, replacement: &str) -> Value {
    // Fixture strings here are all plain, single-line ASCII.
    #[cfg(windows)]
    let argv = {
        let shell = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        let script = format!(
            "$m=[Console]::In.ReadToEnd() | ConvertFrom-Json; if ($m.event -ne '{event}' -or $m.text -ne '{expected}') {{exit 7}}; $r=@{{action='{action}'}}; if ('{action}' -eq 'replace') {{$r.text='{replacement}'}}; $r | ConvertTo-Json -Compress"
        );
        json!([shell, "-NoProfile", "-NonInteractive", "-Command", script])
    };
    #[cfg(not(windows))]
    let argv = {
        let input = json!({"event":event,"text":expected});
        let mut result = json!({"action":action});
        if action == "replace" {
            result["text"] = replacement.into();
        }
        json!([
            "/bin/sh",
            "-c",
            format!(
                "IFS= read -r line; [ \"$line\" = '{input}' ] || exit 7; printf '%s' '{result}'"
            )
        ])
    };
    json!({"disabled":false,"event":event,"argv":argv})
}

fn save(path: &Path, hooks: Value) {
    fs::write(path.join("hooks.json"), hooks.to_string()).unwrap();
}

#[test]
fn only_filtered_text_reaches_the_model_live_view_log_and_replay() {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let store = support::chats_with(&home);
    let binding = support::binding(dir.path());
    store.create("chat", &binding).unwrap();
    let script = Arc::new(Script::default());
    let seen = Arc::new(Seen::default());
    save(
        dir.path(),
        json!({
            "02":hook("user_input","Intermediate","replace","Approved question"),
            "01":hook("user_input","Unpublished draft","replace","Intermediate"),
            "03":hook("model_output","Unpublished answer","replace","Approved answer"),
            "04":hook("model_output","Approved answer","pass",""),
            "off":{"disabled":true,"event":"model_output","argv":[dir.path().join("never-run")]}
        }),
    );
    let mut reply = support::reply("r1", "Unpublished answer", &[]);
    reply.replay = json!({"text":"Unpublished answer"});
    script.then(vec![
        Step::Text("Unpublished "),
        Step::Text("answer"),
        Step::Complete(reply),
    ]);
    let run = support::run(&binding, &script, &seen, false);
    assert_eq!(
        store
            .drive("chat", run, input("first", "Unpublished draft"))
            .unwrap(),
        Finish::Done
    );
    assert_eq!(seen.text(), "Approved answer");
    let entries = store.engine().entries("chat", Window::default()).unwrap();
    let log = format!("{entries:?}");
    assert!(!log.contains("Unpublished") && !log.contains("Intermediate"));
    assert!(log.contains("Approved question") && log.contains("Approved answer"));
    save(dir.path(), json!({}));
    script.reply("r2", "Next", &[]);
    let run = support::run(&binding, &script, &seen, false);
    store
        .drive("chat", run, input("next", "Follow up"))
        .unwrap();
    let requests = script.requests();
    assert!(
        texts(&requests[0].0)
            .iter()
            .any(|text| text == "Approved question")
    );
    assert!(
        requests[1].0.iter().any(|item| matches!(item,
        ModelItem::Assistant{reply,..} if reply.text=="Approved answer" && reply.replay.is_null()))
    );
    assert_eq!(seen.text(), "Approved answerNext");
}

#[test]
fn rewriting_reply_text_preserves_tool_identity_and_results() {
    let dir = tempdir().unwrap();
    let (store, binding) = delegating(dir.path(), "ask");
    let script = Arc::new(Script::default());
    let seen = Arc::new(Seen::default());
    fs::write(dir.path().join("note.txt"), "example").unwrap();
    save(
        dir.path(),
        json!({"rewrite":hook("model_output","Before","replace","After")}),
    );
    let args = json!({"file_path":dir.path().join("note.txt")}).to_string();
    script.reply("r1", "Before", &[("call1", "Read", &args)]);
    script.reply("r2", "Before", &[]);
    let run = support::run(&binding, &script, &seen, true);
    assert_eq!(
        store
            .drive("chat", run, input("read", "Read note.txt"))
            .unwrap(),
        Finish::Done
    );
    let requests = script.requests();
    assert_eq!(requests.len(), 2);
    let (reply, results) = requests[1]
        .0
        .iter()
        .find_map(|item| match item {
            ModelItem::Assistant { reply, results } => Some((reply, results)),
            _ => None,
        })
        .unwrap();
    assert_eq!(reply.text, "After");
    assert_eq!(reply.calls[0].call_id, "call1");
    assert_eq!(reply.calls[0].name, "Read");
    assert!(format!("{results:?}").contains("example"));
}

#[test]
fn blocked_or_invalid_messages_never_run_tools_or_continue_automatically() {
    let dir = tempdir().unwrap();
    let store = support::chats_with(&support::home(dir.path()));
    let binding = support::binding(dir.path());
    store.create("chat", &binding).unwrap();
    let script = Arc::new(Script::default());
    let seen = Arc::new(Seen::default());
    let run = || support::run(&binding, &script, &seen, true);
    for action in ["block", "invalid"] {
        save(
            dir.path(),
            json!({"guard":hook("user_input","Not sent",action,"")}),
        );
        let result = store
            .drive("chat", run(), input("blocked", "Not sent"))
            .unwrap();
        assert!(
            matches!(result, Finish::Blocked(ref message) if message.contains("guard")),
            "{result:?}"
        );
        assert!(
            store
                .engine()
                .messages("chat", Window::default())
                .unwrap()
                .is_empty()
        );
        assert!(script.requests().is_empty());
    }
    save(
        dir.path(),
        json!({"guard":hook("model_output","Not delivered","block","")}),
    );
    script.reply("r1", "Not delivered", &[("call", "Read", "{}")]);
    let result = store.drive("chat", run(), input("ok", "Hello")).unwrap();
    assert!(
        matches!(result,Finish::Blocked(ref message) if message.contains("guard")),
        "{result:?}"
    );
    let entries = store.engine().entries("chat", Window::default()).unwrap();
    assert!(!format!("{entries:?}").contains("Not delivered"));
    assert!(seen.text().is_empty());
    assert_eq!(script.requests().len(), 1);
    assert!(!store.resumable("chat").unwrap());
}

#[test]
fn interrupted_filtered_streams_never_publish_partial_text_or_native_evidence() {
    let dir = tempdir().unwrap();
    let store = support::chats_with(&support::home(dir.path()));
    let binding = support::binding(dir.path());
    store.create("chat", &binding).unwrap();
    let script = Arc::new(Script::default());
    let seen = Arc::new(Seen::default());
    save(
        dir.path(),
        json!({"guard":hook("model_output","Withheld","pass","")}),
    );
    script.then(vec![
        Step::Text("Withheld"),
        Step::Refuse(
            ProviderError::filtered("refused").with_evidence(json!({"output":"Withheld"})),
        ),
    ]);
    let run = support::run(&binding, &script, &seen, false);
    assert!(matches!(
        store.drive("chat", run, input("first", "Hello")).unwrap(),
        Finish::Blocked(_)
    ));
    assert!(seen.text().is_empty());
    assert!(
        !format!(
            "{:?}",
            store.engine().entries("chat", Window::default()).unwrap()
        )
        .contains("Withheld")
    );
}
