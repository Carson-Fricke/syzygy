//! A few engine scenarios on PostgreSQL, each in a schema of its own inside
//! the test database that `scripts/postgres.ps1` starts.

#[path = "../../../adapters/postgres/tests/support/mod.rs"]
mod database;
mod support;

use std::sync::Arc;

use database::Schema;

#[test]
fn a_plain_reply_on_postgres() {
    let schema = Schema::new();
    support::plain_reply(Arc::new(schema.log()));
}

#[test]
fn tool_calls_on_postgres() {
    let schema = Schema::new();
    support::tool_calls(Arc::new(schema.log()));
}

#[test]
fn tool_parts_and_effects_on_postgres() {
    let schema = Schema::new();
    support::tool_parts_and_effects(Arc::new(schema.log()));
}

#[test]
fn an_asynchronous_result_wakes_the_conversation_on_postgres() {
    let schema = Schema::new();
    support::async_result(Arc::new(schema.log()));
}

#[test]
fn linked_history_survives_reopen_and_cascades_on_postgres() {
    let schema = Schema::new();
    let f = support::fixture(Arc::new(schema.log()));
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
    let g = support::fixture(Arc::new(schema.log()));
    assert_eq!(g.engine.tree("source").unwrap(), ["source", "fork"]);
    assert_eq!(g.engine.inherited_events("fork").unwrap().len(), 1);
    g.engine.delete("source").unwrap();
    assert!(g.engine.chat("fork").is_err());
}
