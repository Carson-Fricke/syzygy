//! The Codex quota resource belongs to the Codex grant. Never send
//! the public Responses grant to the ChatGPT backend.
use super::{Access, Backend, ChatGpt, ProviderError, checked, dispatch, read_json};
use serde_json::Value;
use std::time::Duration;
use syzygy_runtime_contracts::model::AccountMetric;

pub(super) fn read(
    client: &ChatGpt,
    authorize: impl FnOnce() -> Result<Access, ProviderError>,
) -> Result<Vec<AccountMetric>, ProviderError> {
    if client.backend != Backend::Codex {
        return Ok(vec![]);
    }
    let mut url = reqwest::Url::parse(&client.api)
        .map_err(|_| ProviderError::invalid("invalid Codex API URL"))?;
    url.set_path("/backend-api/wham/usage");
    let request = client
        .http
        .get(url)
        .headers(authorize()?.headers(client.backend)?)
        .timeout(Duration::from_secs(10));
    Ok(metrics(&read_json(checked(dispatch(request)?)?)?))
}

#[test]
fn only_the_native_backend_reads_subscription_limits() {
    use crate::fixtures::{expect_bearer, loopback_client, next, reply_json};
    use tiny_http::Server;
    let server = Server::http("127.0.0.1:0").unwrap();
    let public = loopback_client(server.server_addr(), Backend::ChatGpt);
    assert!(
        read(&public, || panic!("unrelated grant"))
            .unwrap()
            .is_empty()
    );
    let codex = loopback_client(server.server_addr(), Backend::Codex);
    let worker = std::thread::spawn(move || {
        let mut request = next(&server, "GET", "/backend-api/wham/usage");
        expect_bearer(&mut request, "fixture-access");
        assert_eq!(request.body_length().unwrap_or(0), 0);
        reply_json(
            request,
            &serde_json::json!({"rate_limit":{"primary_window":{"used_percent":30,"limit_window_seconds":18000}}}),
        );
    });
    let metrics = read(&codex, || {
        Ok(Access {
            scope: "fixture".into(),
            token: "fixture-access".into(),
            workspace: Some("workspace".into()),
        })
    })
    .unwrap();
    worker.join().unwrap();
    assert_eq!(
        metrics,
        [AccountMetric::window("5-hour window", 30., None).unwrap()]
    );
}

fn metrics(body: &Value) -> Vec<AccountMetric> {
    let mut result = vec![];
    let mut windows = |limits: &Value, scope: &str| {
        for key in ["primary_window", "secondary_window"] {
            let window = &limits[key];
            let Some(percent) = window["used_percent"].as_f64() else {
                continue;
            };
            let mut label = match window["limit_window_seconds"].as_u64() {
                Some(604800) => "Weekly".to_string(),
                Some(seconds) if seconds > 0 && seconds % 3600 == 0 => {
                    format!("{}-hour window", seconds / 3600)
                }
                Some(seconds) if seconds >= 60 => format!("{} min window", seconds / 60),
                _ if key == "primary_window" => "Primary window".into(),
                _ => "Secondary window".into(),
            };
            if !scope.is_empty() {
                label.push_str(" · ");
                label.push_str(scope);
            }
            if let Some(metric) = AccountMetric::window(label, percent, window["reset_at"].as_u64())
            {
                result.push(metric);
            }
        }
    };
    windows(&body["rate_limit"], "");
    for other in body["additional_rate_limits"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let Some(label) = other["limit_name"].as_str() {
            windows(&other["rate_limit"], label);
        }
    }
    let credits = &body["credits"];
    if credits["unlimited"] != true
        && let Some(value) = credits["balance"]
            .as_f64()
            .or_else(|| credits["balance"].as_str()?.parse::<f64>().ok())
            .filter(|n| n.is_finite())
    {
        result.push(AccountMetric::Amount {
            label: "Credit balance".into(),
            value,
            unit: "credits".into(),
        });
    }
    result
}

#[test]
fn uses_the_returned_windows_and_ignores_missing_counters() {
    let report = metrics(&serde_json::json!({"rate_limit":{
        "primary_window":{"used_percent":0,"limit_window_seconds":18000,"reset_at":101},
        "secondary_window":{"used_percent":88,"limit_window_seconds":604800}},
        "additional_rate_limits":[{"limit_name":"Other","rate_limit":{"primary_window":{}}}],
        "credits":{"balance":"12.50"}}));
    assert_eq!(report.len(), 3);
    assert_eq!(
        report[0],
        AccountMetric::window("5-hour window", 0., Some(101)).unwrap()
    );
    assert_eq!(
        report[1],
        AccountMetric::window("Weekly", 88., None).unwrap()
    );
    assert!(matches!(
        report[2],
        AccountMetric::Amount { value: 12.5, .. }
    ));
}
