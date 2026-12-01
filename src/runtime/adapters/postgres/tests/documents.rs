//! Document tables: conditional writes check revisions, queries take typed
//! parameters and return typed cells, transactions on one lock name take
//! turns, uncommitted work stays invisible, listeners hear committed notices
//! only, and errors say whether to retry. Each test runs in a schema of its
//! own inside the test database.

#[allow(dead_code, reason = "each test binary uses part of the shared support")]
mod support;

use std::{
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use postgres::Config;
use serde_json::{Value, json};
use support::{Schema, database_url};
use syzygy_adapter_postgres::documents::{
    Cell, Documents, ErrorKind, Key, Param, Query, Settings, Write,
};

const TABLE: &str = "
    CREATE TABLE IF NOT EXISTS records (
        collection text NOT NULL,
        workspace_id text NOT NULL,
        id text NOT NULL,
        body jsonb NOT NULL,
        revision bigint NOT NULL DEFAULT 1,
        kind text GENERATED ALWAYS AS (body->>'kind') STORED,
        seq bigint GENERATED ALWAYS AS ((body->>'seq')::bigint) STORED,
        PRIMARY KEY (collection, workspace_id, id)
    );";

fn settings(schema: &Schema) -> Settings {
    // Notices are database-wide, so each test listens on its own channel.
    let mut settings = Settings::new("records", format!("notices_{}", schema.name));
    settings.schema = Some(TABLE.into());
    settings
}

fn config(schema: &Schema) -> Config {
    let mut config: Config = database_url().parse().unwrap();
    config.options(&format!("-c search_path={}", schema.name));
    config
}

fn open(schema: &Schema) -> Documents {
    Documents::open(config(schema), settings(schema)).unwrap()
}

fn key(id: &str) -> Key<'_> {
    Key {
        collection: "catalog",
        workspace: "workspace",
        id,
    }
}

fn body(document: &str) -> Value {
    serde_json::from_str(document).unwrap()
}

#[test]
fn writes_check_existence_and_revisions() {
    let schema = Schema::new();
    let store = open(&schema);
    let mut transaction = store.begin(None).unwrap();
    let first = json!({"kind": "note", "text": "first"}).to_string();
    assert!(transaction.put(key("a"), &first, Write::Create).unwrap());
    assert!(!transaction.put(key("a"), "{}", Write::Create).unwrap());
    transaction.commit().unwrap();
    let stored = store.read(key("a")).unwrap().unwrap();
    assert_eq!(body(&stored.body), json!({"kind": "note", "text": "first"}));
    assert_eq!(stored.revision, 1);

    store
        .transaction(None, |transaction| {
            let second = json!({"text": "second"}).to_string();
            assert!(transaction.put(key("a"), &second, Write::Replace { revision: 1 })?);
            assert!(!transaction.put(key("a"), "{}", Write::Replace { revision: 1 })?);
            assert!(transaction.put(key("a"), r#"{"text":"third"}"#, Write::Upsert)?);
            assert!(transaction.put(key("b"), r#"{"text":"new"}"#, Write::Upsert)?);
            Ok::<_, syzygy_adapter_postgres::documents::StoreError>(())
        })
        .unwrap();
    let stored = store.read(key("a")).unwrap().unwrap();
    assert_eq!(
        (body(&stored.body), stored.revision),
        (json!({"text": "third"}), 3)
    );
    assert_eq!(store.read(key("b")).unwrap().unwrap().revision, 1);

    let mut transaction = store.begin(None).unwrap();
    assert!(transaction.delete(key("a")).unwrap());
    assert!(!transaction.delete(key("a")).unwrap());
    transaction.commit().unwrap();
    assert_eq!(store.read(key("a")).unwrap(), None);
    let elsewhere = Key {
        workspace: "other",
        ..key("b")
    };
    assert_eq!(store.read(elsewhere).unwrap(), None);
}

#[test]
fn queries_take_typed_parameters_and_return_typed_cells() {
    let schema = Schema::new();
    let store = open(&schema);
    store
        .transaction(None, |transaction| {
            for (id, kind, seq) in [
                ("m1", "message", 1),
                ("o2", "output", 2),
                ("m3", "message", 3),
            ] {
                let document = json!({"kind": kind, "seq": seq, "nested": {"n": 1.5}});
                transaction.put(key(id), &document.to_string(), Write::Create)?;
            }
            Ok::<_, syzygy_adapter_postgres::documents::StoreError>(())
        })
        .unwrap();
    let rows = store
        .query(&Query {
            collection: "catalog",
            predicate: "kind=$1 AND seq>$2",
            parameters: &[Param::Text("message".into()), Param::Int(0)],
            columns: "id,seq,body#>'{nested}',kind=$1,body->>'missing'",
            order: "seq DESC",
            limit: Some(1),
        })
        .unwrap();
    assert_eq!(
        rows,
        vec![vec![
            Cell::Text("m3".into()),
            Cell::Int(3),
            Cell::Json(r#"{"n": 1.5}"#.into()),
            Cell::Bool(true),
            Cell::Null,
        ]]
    );
    let kinds = store
        .query(&Query {
            collection: "catalog",
            predicate: "kind = ANY($1)",
            parameters: &[Param::TextList(vec!["output".into(), "none".into()])],
            columns: "id",
            order: "",
            limit: None,
        })
        .unwrap();
    assert_eq!(kinds, vec![vec![Cell::Text("o2".into())]]);
    let other = store
        .query(&Query {
            collection: "elsewhere",
            predicate: "true",
            parameters: &[],
            columns: "id",
            order: "",
            limit: None,
        })
        .unwrap();
    assert!(other.is_empty());
}

#[test]
fn uncommitted_work_stays_invisible() {
    let schema = Schema::new();
    let store = open(&schema);
    let mut transaction = store.begin(None).unwrap();
    transaction.put(key("a"), "{}", Write::Create).unwrap();
    assert!(transaction.read(key("a")).unwrap().is_some());
    assert_eq!(store.read(key("a")).unwrap(), None);
    drop(transaction);
    assert_eq!(store.read(key("a")).unwrap(), None);
    let mut transaction = store.begin(None).unwrap();
    transaction.put(key("a"), "{}", Write::Create).unwrap();
    transaction.rollback().unwrap();
    assert_eq!(store.read(key("a")).unwrap(), None);
    let failed: Result<(), _> = store.transaction(None, |transaction| {
        transaction.put(key("a"), "{}", Write::Create)?;
        Err(transaction
            .query(&Query {
                collection: "catalog",
                predicate: "no_such_column",
                parameters: &[],
                columns: "id",
                order: "",
                limit: None,
            })
            .unwrap_err())
    });
    assert_eq!(failed.unwrap_err().kind(), ErrorKind::Rejected);
    assert_eq!(store.read(key("a")).unwrap(), None);
}

#[test]
fn transactions_on_one_lock_name_take_turns() {
    let schema = Schema::new();
    let store = open(&schema);
    let holder = store.begin(Some("workspace")).unwrap();
    let (entered, waiting) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut transaction = store.begin(Some("workspace")).unwrap();
            entered.send(()).unwrap();
            transaction.clock().unwrap();
            transaction.commit().unwrap();
        });
        let other = store.begin(Some("another workspace")).unwrap();
        assert!(waiting.recv_timeout(Duration::from_millis(300)).is_err());
        other.commit().unwrap();
        holder.commit().unwrap();
        waiting.recv_timeout(Duration::from_secs(10)).unwrap();
    });
}

#[test]
fn listeners_hear_committed_notices_only() {
    let schema = Schema::new();
    let store = open(&schema);
    let mut listener = store.listen().unwrap();
    let mut transaction = store.begin(None).unwrap();
    transaction.notify("rolled back").unwrap();
    transaction.rollback().unwrap();
    store
        .transaction(None, |transaction| {
            transaction.notify("one")?;
            transaction.notify("two")
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut heard = Vec::new();
    while heard.len() < 2 && Instant::now() < deadline {
        heard.extend(listener.wait(Duration::from_millis(500), 8).unwrap());
    }
    assert_eq!(heard, ["one", "two"]);
    assert!(
        listener
            .wait(Duration::from_millis(100), 8)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn errors_say_whether_to_retry() {
    let schema = Schema::new();
    let mut limited = settings(&schema);
    limited.connections = 1;
    limited.checkout = Duration::from_millis(200);
    let store = Documents::open(config(&schema), limited).unwrap();
    let held = store.begin(None).unwrap();
    let busy = store.begin(None).err().unwrap();
    assert_eq!(busy.kind(), ErrorKind::Unavailable);
    drop(held);
    assert_eq!(store.read(key("a")).unwrap(), None);

    let refused = store
        .query(&Query {
            collection: "catalog",
            predicate: "seq > $1",
            parameters: &[Param::Text("not a number".into())],
            columns: "id",
            order: "",
            limit: None,
        })
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Rejected);
    let mut transaction = store.begin(None).unwrap();
    transaction.put(key("a"), "{}", Write::Create).unwrap();
    transaction.commit().unwrap();
    let unusable = store
        .query(&Query {
            collection: "catalog",
            predicate: "true",
            parameters: &[],
            columns: "now()",
            order: "",
            limit: None,
        })
        .unwrap_err();
    assert_eq!(unusable.kind(), ErrorKind::Rejected);

    let closed_port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = closed_port.local_addr().unwrap().port();
    drop(closed_port);
    let mut unreachable = Config::new();
    unreachable
        .host("127.0.0.1")
        .port(port)
        .user("nobody")
        .connect_timeout(Duration::from_secs(2));
    let error = Documents::open(unreachable, settings(&schema))
        .err()
        .unwrap();
    assert_eq!(error.kind(), ErrorKind::Unavailable);
    let error = Documents::open(config(&schema), Settings::new("Records", "notices"))
        .err()
        .unwrap();
    assert_eq!(error.kind(), ErrorKind::Rejected);

    store.close();
    assert_eq!(
        store.read(key("a")).unwrap_err().kind(),
        ErrorKind::Unavailable
    );
}

#[test]
fn stores_opening_together_create_the_table_once() {
    let schema = Schema::new();
    let (config, settings) = (config(&schema), settings(&schema));
    thread::scope(|scope| {
        let openings: Vec<_> = (0..4)
            .map(|_| scope.spawn(|| Documents::open(config.clone(), settings.clone())))
            .collect();
        for opening in openings {
            opening.join().unwrap().unwrap();
        }
    });
    let store = open(&schema);
    let mut transaction = store.begin(None).unwrap();
    let now = transaction.clock().unwrap();
    assert!(now > 1.7e9, "{now}");
}
