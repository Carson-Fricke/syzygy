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

#[test]
fn sequential_requests_reuse_the_connection() {
    assert_eq!(local_requests(4).0, 1);
}

// A sequential mock that services HTTP/1.1 until the client drops the connection.
fn local_requests(count: usize) -> (usize, Duration) {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        time::Instant,
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/probe", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut remaining, mut connections) = (count, 0);
        while remaining > 0 {
            let mut reader = BufReader::new(listener.accept().unwrap().0);
            reader
                .get_ref()
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            connections += 1;
            while remaining > 0 {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                assert!(line.starts_with("GET /probe "));
                while line != "\r\n" {
                    line.clear();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                }
                reader
                    .get_mut()
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .unwrap();
                remaining -= 1;
            }
        }
        connections
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let mut samples = vec![];
    for _ in 0..count {
        let start = Instant::now();
        let mut response = syzygy_provider_http::send(client.get(&url), None).unwrap();
        let mut data = String::new();
        response.read_to_string(&mut data).unwrap();
        assert_eq!(data, "ok");
        samples.push(start.elapsed());
    }
    samples.sort();
    (server.join().unwrap(), samples[count / 2])
}

#[test]
#[ignore = "loopback only, measures connection reuse"]
fn perf_probe_http() {
    let (connections, median) = local_requests(100);
    println!("100 mock HTTP requests: {connections} connections, median {median:?}");
}
