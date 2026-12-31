//! A few engine scenarios on the file log, each in a folder of its own.

mod folder;
#[path = "../../../core/engine/tests/support/mod.rs"]
mod support;

use std::sync::Arc;

use folder::folder;
use syzygy_adapter_files::FileLog;
use tempfile::TempDir;

fn log(folder: &TempDir) -> Arc<FileLog> {
    Arc::new(FileLog::open(folder.path(), "home").unwrap())
}

#[test]
fn a_plain_reply_on_files() {
    let folder = folder();
    support::plain_reply(log(&folder));
}

#[test]
fn tool_calls_on_files() {
    let folder = folder();
    support::tool_calls(log(&folder));
}

#[test]
fn tool_parts_and_effects_on_files() {
    let folder = folder();
    support::tool_parts_and_effects(log(&folder));
}

#[test]
fn an_asynchronous_result_wakes_the_conversation_on_files() {
    let folder = folder();
    support::async_result(log(&folder));
}

#[test]
fn linked_history_survives_reopen_and_cascades_on_files() {
    let folder = folder();
    let f = support::fixture(log(&folder));
    f.chat("source");
    f.engine
        .send("source", "input", "Hello", serde_json::Value::Null)
        .unwrap();
    f.script.reply("answer", "From the source", &[]);
    f.turn("source");
    let at = f
        .engine
        .checkpoint("source", f.engine.transcript("source").unwrap().position)
        .unwrap();
    f.engine.fork(&at, "fork").unwrap();
    drop(f);
    let g = support::fixture(log(&folder));
    assert_eq!(g.engine.tree("source").unwrap(), ["source", "fork"]);
    assert_eq!(g.engine.inherited_events("fork").unwrap().len(), 1);
    g.engine.delete("source").unwrap();
    assert!(g.engine.chat("fork").is_err());
}
