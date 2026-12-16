//! A provider need not send another byte before the client can hang up.
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::Arc,
    thread,
    time::Duration,
};
use syzygy_runtime_contracts::model::Cancellation;

#[test]
fn cancellation_closes_a_socket_waiting_for_headers_or_for_a_frame() {
    for headers in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let lifetime = Arc::new(());
        let signal = Cancellation::new(&lifetime);
        let (ready, started) = std::sync::mpsc::channel();
        let reader = thread::spawn(move || {
            let request = reqwest::Client::new().get(url);
            let response = syzygy_provider_http::send(request, Some(&signal));
            if headers {
                let mut response = response.unwrap();
                ready.send(()).unwrap();
                assert!(response.read(&mut [0]).is_err());
            } else {
                assert!(response.is_err());
            }
        });
        let (mut socket, _) = listener.accept().unwrap();
        let deadline = Duration::from_secs(3);
        socket.set_read_timeout(Some(deadline)).unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            socket.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        if headers {
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n")
                .unwrap();
            started.recv_timeout(deadline).unwrap();
        }
        drop(lifetime);
        match socket.read(&mut [0]) {
            Ok(0) => {}
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
            other => panic!("HTTP connection remained open: {other:?}"),
        }
        reader.join().unwrap();
    }
}
