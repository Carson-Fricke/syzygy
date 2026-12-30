//! Optional subscription windows. No inference or model discovery.
use super::{Authentication, Claude, ProviderError, Value};
use syzygy_runtime_contracts::model::AccountMetric;

pub(super) fn read(client: &Claude) -> Result<Vec<AccountMetric>, ProviderError> {
    let Authentication::Subscription(grant) = &client.auth else {
        return Ok(vec![]);
    };
    let http = client.subscription_client(&grant.bearer()?, true)?;
    let mut url = client.endpoint.clone();
    url.set_path("/api/oauth/usage");
    url.set_query(None);
    Ok(metrics(&syzygy_provider_http::read_json(http.get(url))?))
}

fn reset(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        chrono::DateTime::parse_from_rfc3339(value.as_str()?)
            .ok()?
            .timestamp()
            .try_into()
            .ok()
    })
}

fn metrics(body: &Value) -> Vec<AccountMetric> {
    let mut rows = Vec::new();
    let mut push = |label: String, window: &Value, field: &str| {
        if let Some(used) = window[field].as_f64()
            && let Some(metric) = AccountMetric::window(&label, used, reset(&window["resets_at"]))
            && !rows.iter().any(
                |m| matches!(m, AccountMetric::Window {label: existing,..} if existing == &label),
            )
        {
            rows.push(metric);
        }
    };
    for item in body["limits"].as_array().into_iter().flatten() {
        let label = match item["type"].as_str().or_else(|| item["kind"].as_str()) {
            Some("session") => "5-hour window".into(),
            Some("weekly_all") => "Weekly".into(),
            Some("weekly_scoped") => {
                let Some(model) = item["scope"]["model"]["display_name"].as_str() else {
                    continue;
                };
                format!("Weekly · {model}")
            }
            _ => continue,
        };
        push(label, item, "percent");
    }
    for (key, label) in [
        ("five_hour", "5-hour window"),
        ("seven_day", "Weekly"),
        ("seven_day_sonnet", "Weekly · Sonnet"),
        ("seven_day_opus", "Weekly · Opus"),
        ("seven_day_oauth_apps", "Weekly · OAuth apps"),
    ] {
        push(label.into(), &body[key], "utilization");
    }
    let extra = &body["extra_usage"];
    if extra["is_enabled"] == true {
        push("Extra usage".into(), extra, "utilization");
    }
    rows
}

#[test]
fn preserves_zero_and_model_windows_without_double_counting() {
    let sample = serde_json::json!({
        "limits":[{"type":"session","percent":82.5,"resets_at":"2026-01-01T00:00:00Z"},
          {"type":"weekly_scoped","percent":0,"scope":{"model":{"display_name":"Sonnet"}}}],
        "five_hour":{"utilization":82.5}, "seven_day":{"utilization":53},
        "seven_day_opus":null
    });
    let rows = metrics(&sample);
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows[0],
        AccountMetric::window("5-hour window", 82.5, Some(1767225600)).unwrap()
    );
    assert_eq!(
        rows[1],
        AccountMetric::window("Weekly · Sonnet", 0., None).unwrap()
    );
    assert_eq!(rows[2], AccountMetric::window("Weekly", 53., None).unwrap());
}
