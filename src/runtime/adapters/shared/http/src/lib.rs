//! Synchronous provider readers with cancellable HTTP I/O. The runtime
//! belongs to the response, so closing it also drops pending connection work.

use std::{
    future::Future,
    io::{self, Read},
    time::Duration,
};

use bytes::{Buf, Bytes};
use reqwest::{RequestBuilder, StatusCode, header::HeaderMap};
use syzygy_runtime_contracts::model::Cancellation;
use tokio::runtime::{Builder, Runtime};

struct Request {
    runtime: Runtime,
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
    let driver = Request {
        runtime: Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(SendError::Local)?,
        cancellation: cancellation.cloned(),
    };
    let response = driver
        .wait(async { request.send().await })
        .map_err(SendError::Local)?
        .map_err(SendError::Transport)?;
    Ok(Response {
        response,
        buffer: Bytes::new(),
        driver,
    })
}

pub struct Response {
    response: reqwest::Response,
    buffer: Bytes,
    driver: Request,
}

impl Response {
    pub fn status(&self) -> StatusCode {
        self.response.status()
    }

    pub fn headers(&self) -> &HeaderMap {
        self.response.headers()
    }
}

impl Read for Response {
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
