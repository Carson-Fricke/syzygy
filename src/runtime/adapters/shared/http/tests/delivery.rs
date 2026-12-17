//! Only requests that never reached the provider are sent again, and
//! credentials only go to https or a loopback host.
use std::time::Duration;

use syzygy_provider_http::{endpoint, retrying};
use syzygy_runtime_contracts::model::ErrorKind;

#[test]
fn only_requests_that_never_reached_the_provider_are_sent_again() {
    let (mut attempts, mut pauses) = (0, Vec::new());
    let refused: Result<(), &str> = retrying(
        || {
            attempts += 1;
            Err("refused")
        },
        |_| true,
        |pause| pauses.push(pause),
    );
    assert_eq!((refused, attempts), (Err("refused"), 3));
    assert_eq!(
        pauses,
        [Duration::from_millis(250), Duration::from_millis(500)]
    );

    attempts = 0;
    let reset: Result<(), &str> = retrying(
        || {
            attempts += 1;
            Err("reset after sending")
        },
        |_| false,
        |_| panic!("a request that may have arrived is not sent again"),
    );
    assert_eq!((reset, attempts), (Err("reset after sending"), 1));

    attempts = 0;
    let recovered = retrying(
        || {
            attempts += 1;
            if attempts < 2 { Err("refused") } else { Ok(7) }
        },
        |_| true,
        |_| {},
    );
    assert_eq!(recovered, Ok(7));
}

#[test]
fn base_urls_must_keep_credentials_off_the_network_in_clear_text() {
    for (accepted, url) in [
        (
            "https://api.example.com/v1/",
            "https://api.example.com/v1/items",
        ),
        ("http://127.0.0.1:8080/v1", "http://127.0.0.1:8080/v1/items"),
        ("http://localhost:8080", "http://localhost:8080/items"),
        ("http://[::1]:8080/v1", "http://[::1]:8080/v1/items"),
    ] {
        assert_eq!(
            endpoint(accepted, "items", "Example").unwrap().as_str(),
            url
        );
    }
    for refused in ["http://api.example.com/v1", "ftp://127.0.0.1/", "not a url"] {
        let error = endpoint(refused, "items", "Example").unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{refused}");
        assert!(error.message.starts_with("Example needs an https base URL"));
    }
}
