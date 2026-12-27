//! Standalone stdio fixture for perf_probe_account_service. No external crates,
//! provider calls or reads from the user's account directory.
use std::{
    fs::{self, OpenOptions},
    io::{BufRead, Write, stdin, stdout},
};

fn main() {
    assert_eq!(std::env::args().nth(1).as_deref(), Some("app-server"));
    let active = OpenOptions::new().write(true).open("mock.lock").unwrap();
    active.try_lock().unwrap();
    OpenOptions::new()
        .append(true)
        .open("launches")
        .unwrap()
        .write_all(b"+")
        .unwrap();
    for line in stdin().lock().lines() {
        let line = line.unwrap();
        if line.contains("\"initialized\"") {
            continue;
        }
        let id: u64 = line
            .split_once("\"id\":")
            .unwrap()
            .1
            .split([',', '}'])
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let result = if line.contains("\"initialize\"") {
            fs::read_to_string("init.json").unwrap()
        } else if line.contains("\"account/read\"") {
            fs::read_to_string("account.json").unwrap()
        } else {
            assert!(line.contains("\"getAuthStatus\""));
            r#"{"authMethod":"chatgpt","authToken":"mock-token"}"#.into()
        };
        println!(r#"{{"id":{id},"result":{result}}}"#);
        stdout().flush().unwrap();
    }
}
