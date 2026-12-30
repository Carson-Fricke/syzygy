//! Synchronous provider readers with cancellable HTTP I/O. The reactor
//! outlives individual requests so each client can reuse its own connections.

use std::{
    future::Future,
    io::{self, Read},
    net::IpAddr,
    sync::OnceLock,
    time::Duration,
};

use bytes::{Buf, Bytes};
use reqwest::{RequestBuilder, Url};
pub use syzygy_runtime_contracts::model::Response;
use syzygy_runtime_contracts::model::{Cancellation, ProviderError};
use tokio::runtime::{Builder, Runtime};

/// Attempts for a request that never reached the provider, and the pause
/// before the second; each later pause doubles.
const ATTEMPTS: u32 = 3;
const BACKOFF: Duration = Duration::from_millis(250);

/// `{base_url}/{path}`. Credentials never cross a network in clear text, so
/// the base URL must be https, or http on a loopback host. `label` names the
/// provider in the error.
pub fn endpoint(base_url: &str, path: &str, label: &str) -> Result<Url, ProviderError> {
    let refused = || {
        ProviderError::invalid(format!(
            "{label} needs an https base URL, or http on a loopback host"
        ))
    };
    let url =
        Url::parse(&format!("{}/{path}", base_url.trim_end_matches('/'))).map_err(|_| refused())?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(refused());
    }
    let loopback = is_loopback(&url);
    match url.scheme() {
        "https" => Ok(url),
        "http" if loopback => Ok(url),
        _ => Err(refused()),
    }
}

/// Pooled connections belong to a single adapter client. Keep credentials
/// off redirects, and apply idle timeouts per read rather than per stream.
pub fn client(connect_timeout: Duration, read_timeout: Duration) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(4)
        .connect_timeout(connect_timeout)
        .read_timeout(read_timeout)
}

/// One bounded JSON lookup outside inference. Keep credentials and error
/// bodies out of diagnostics and never retry a rejected account read.
pub fn read_json(request: RequestBuilder) -> Result<serde_json::Value, ProviderError> {
    let request = request
        .header("accept", "application/json")
        .timeout(Duration::from_secs(10));
    let response =
        send(request, None).map_err(|_| ProviderError::disconnected("provider lookup failed"))?;
    if !response.status().is_success() {
        return Err(ProviderError::rejected("provider lookup declined"));
    }
    serde_json::from_reader(response.take(1024 * 1024))
        .map_err(|_| ProviderError::invalid("invalid provider response"))
}

/// Send the request `build` makes. Only a request known never to have
/// reached the provider is built and sent again. Failures name the provider
/// as `label` and keep the transport's own text out of the message.
pub fn deliver(
    build: impl Fn() -> RequestBuilder,
    cancellation: Option<&Cancellation>,
    label: &str,
) -> Result<Response, ProviderError> {
    let unsent =
        |error: &SendError| matches!(error, SendError::Transport(error) if error.is_connect());
    retrying(|| send(build(), cancellation), unsent, std::thread::sleep).map_err(
        |error| match error {
            SendError::Transport(error) => transport_error(&error, label),
            SendError::Local(error) => ProviderError::disconnected(error.to_string()),
        },
    )
}

/// Run `send` until it succeeds, fails in a way that may have reached the
/// server, or has made `ATTEMPTS` attempts, pausing between attempts.
pub fn retrying<T, E>(
    mut send: impl FnMut() -> Result<T, E>,
    unsent: impl Fn(&E) -> bool,
    mut pause: impl FnMut(Duration),
) -> Result<T, E> {
    let mut attempt = 1;
    loop {
        match send() {
            Err(error) if unsent(&error) && attempt < ATTEMPTS => {
                pause(BACKOFF * 2u32.pow(attempt - 1));
                attempt += 1;
            }
            outcome => return outcome,
        }
    }
}

/// A request that failed below HTTP.
fn transport_error(error: &reqwest::Error, label: &str) -> ProviderError {
    if error.is_builder() {
        return ProviderError::invalid(format!("could not build the {label} request"));
    }
    ProviderError::disconnected(if error.is_connect() {
        format!("{label} is unreachable")
    } else if error.is_timeout() {
        format!("{label} did not respond in time")
    } else {
        format!("the connection to {label} failed")
    })
}

// Keep pooled sockets driven between calls, with a fixed number of I/O
// threads independent of how many chats or agents are reading responses.
fn reactor() -> io::Result<&'static Runtime> {
    static RUNTIME: OnceLock<io::Result<Runtime>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("syzygy-provider-io")
                .enable_all()
                .build()
        })
        .as_ref()
        .map_err(|e| io::Error::new(e.kind(), e.to_string()))
}

struct Request {
    runtime: &'static Runtime,
    cancellation: Option<Cancellation>,
}

impl Request {
    fn wait<T>(&self, operation: impl Future<Output = T>) -> io::Result<T> {
        let Some(signal) = &self.cancellation else {
            return Ok(self.runtime.block_on(operation));
        };
        self.runtime.block_on(async {
            let mut pending = std::pin::pin!(operation);
            while !signal.cancelled() {
                // Keep polling the same future. A quiet provider does not
                // time out or receive a second request.
                if let Ok(value) =
                    tokio::time::timeout(Duration::from_millis(20), &mut pending).await
                {
                    return Ok(value);
                }
            }
            Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "request cancelled",
            ))
        })
    }
}

/// Only connection failures known to precede dispatch can be retried.
#[derive(Debug)]
pub enum SendError {
    Transport(reqwest::Error),
    Local(io::Error),
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(error) => error.fmt(f),
            Self::Local(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for SendError {}
pub fn send(
    request: RequestBuilder,
    cancellation: Option<&Cancellation>,
) -> Result<Response, SendError> {
    let (client, request) = request.build_split();
    let request = request.map_err(SendError::Transport)?;
    check_destination(request.url()).map_err(SendError::Local)?;
    let driver = Request {
        runtime: reactor().map_err(SendError::Local)?,
        cancellation: cancellation.cloned(),
    };
    let response = driver
        .wait(async { client.execute(request).await })
        .map_err(SendError::Local)?
        .map_err(SendError::Transport)?;
    Ok(Response::new(
        response.status(),
        response.headers().clone(),
        Reader {
            response,
            buffer: Bytes::new(),
            driver,
        },
    ))
}

struct Reader {
    response: reqwest::Response,
    buffer: Bytes,
    driver: Request,
}

impl Read for Reader {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        while self.buffer.is_empty() {
            let Some(chunk) = self
                .driver
                .wait(self.response.chunk())?
                .map_err(io::Error::other)?
            else {
                return Ok(0);
            };
            self.buffer = chunk;
        }
        let n = output.len().min(self.buffer.len());
        self.buffer.copy_to_slice(&mut output[..n]);
        Ok(n)
    }
}

pub mod exchange;
pub mod idle;

fn is_loopback(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// Enforce the offline test policy at dispatch, allowing fixture servers and
/// offline construction of requests for real provider URLs.
pub fn check_destination(url: &Url) -> io::Result<()> {
    if std::env::var_os("SYZYGY_TEST_LOOPBACK_ONLY").is_some() && !is_loopback(url) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "External provider requests are disabled for this test run",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_policy_limits_dispatch_without_blocking_projection() {
        for host in ["localhost", "127.0.0.1", "[::1]"] {
            check_destination(&endpoint(&format!("http://{host}:8000"), "test", "mock").unwrap())
                .unwrap();
        }
        let url = endpoint("https://provider.invalid", "models", "fixture").unwrap();
        if std::env::var_os("SYZYGY_TEST_LOOPBACK_ONLY").is_some() {
            assert_eq!(
                check_destination(&url).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            assert!(
                matches!(send(reqwest::Client::new().get(url), None), Err(SendError::Local(err)) if err.kind()==io::ErrorKind::PermissionDenied)
            );
        }
    }
}
