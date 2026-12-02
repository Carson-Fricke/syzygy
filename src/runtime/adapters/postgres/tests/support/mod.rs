//! A schema per test inside the test database, so tests never share tables.

use std::{env, fs, path::Path};

use postgres::{Client, Config, NoTls};
use syzygy_adapter_postgres::{PostgresLog, Settings};
use uuid::Uuid;

/// The test database from `SYZYGY_TEST_DATABASE_URL`, or from the `.env` file
/// that `scripts/postgres.ps1` writes at the repository root.
pub fn database_url() -> String {
    if let Ok(url) = env::var("SYZYGY_TEST_DATABASE_URL") {
        return url;
    }
    let settings = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../.env");
    fs::read_to_string(settings)
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| {
                line.trim()
                    .strip_prefix("SYZYGY_TEST_DATABASE_URL=")
                    .map(str::to_owned)
            })
        })
        .expect("start the test database with ./scripts/postgres.ps1")
}

/// A log in an existing test schema, such as one a parent test process made.
pub fn log_in(schema: &str) -> PostgresLog {
    let mut config: Config = database_url().parse().unwrap();
    config.options(&format!("-c search_path={schema}"));
    PostgresLog::open(config, Settings::default()).unwrap()
}

/// A schema that exists for one test and is dropped afterwards.
pub struct Schema {
    pub name: String,
    admin: Client,
}

impl Schema {
    pub fn new() -> Self {
        let mut admin = Client::connect(&database_url(), NoTls).unwrap();
        let name = format!("test_{}", Uuid::new_v4().simple());
        admin
            .batch_execute(&format!("CREATE SCHEMA {name}"))
            .unwrap();
        Self { name, admin }
    }

    /// A new connection to this schema's log.
    pub fn log(&self) -> PostgresLog {
        log_in(&self.name)
    }
}

impl Drop for Schema {
    fn drop(&mut self) {
        let _ = self
            .admin
            .batch_execute(&format!("DROP SCHEMA {} CASCADE", self.name));
    }
}
