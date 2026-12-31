//! Shared HTTP and error helpers for GitHub Copilot requests.

use std::{io::Read, time::Duration};

use reqwest::header::{self, HeaderMap};
use serde_json::Value;
use syzygy_provider_projection::{http_failure, retry_after};
use syzygy_runtime_contracts::model::{ProviderError, Response};

pub(crate) const LABEL: &str = "GitHub Copilot";
const ERROR_LIMIT: usize = 1024 * 1024;

pub(crate) fn client(
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<reqwest::Client, ProviderError> {
    syzygy_provider_http::client(connect_timeout, read_timeout)
        .user_agent(crate::account::USER_AGENT)
        .build()
        .map_err(|_| ProviderError::invalid("could not build the GitHub Copilot client"))
}

pub(crate) fn read_json(response: Response) -> Result<Value, ProviderError> {
    serde_json::from_reader(response.take(ERROR_LIMIT as u64))
        .map_err(|_| ProviderError::invalid("GitHub Copilot returned an unreadable response"))
}

pub(crate) fn refuse(
    status: u16,
    headers: &HeaderMap,
    response: Response,
    context: &str,
) -> ProviderError {
    let retry = retry_after(
        headers
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok()),
    );
    let mut body = String::new();
    let _ = response.take(ERROR_LIMIT as u64).read_to_string(&mut body);
    let detail = serde_json::from_str::<Value>(&body)
        .map(|value| detail(&value))
        .unwrap_or_else(|_| {
            let text = body.trim();
            if text.is_empty() {
                "no details".into()
            } else {
                text.chars().take(300).collect()
            }
        });
    http_failure(status, retry, format!("{context}: {detail}"))
}

fn detail(value: &Value) -> String {
    for candidate in [
        &value["error"]["message"],
        &value["message"],
        &value["error_description"],
        &value["error"],
    ] {
        if let Some(text) = candidate
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            return text.chars().take(300).collect();
        }
    }
    "no details".into()
}
