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
