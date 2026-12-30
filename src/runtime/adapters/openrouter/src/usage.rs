//! Key limits and account balances have independent scopes.
use super::{ChatCompletions, Dialect, ProviderError, endpoint};
use serde_json::Value;
use syzygy_runtime_contracts::model::AccountMetric;

pub(super) fn read(client: &ChatCompletions) -> Result<Vec<AccountMetric>, ProviderError> {
    let lookup = |path| {
        let url = endpoint(&client.settings.base_url, path, "account")?;
        syzygy_provider_http::read_json(client.http.get(url))
    };
    match client.settings.dialect {
        Dialect::DeepSeek => Ok(deepseek(&lookup("user/balance")?)),
        Dialect::OpenRouter => {
            let key = lookup("key")?;
            // Balance can require a different privilege. A denied balance
            // never discards the key's own budget and spending data.
            let credits = lookup("credits").unwrap_or_default();
            Ok(router(&key["data"], &credits["data"]))
        }
        Dialect::Plain => Ok(vec![]),
    }
}

fn amount(label: &str, value: f64, unit: &str) -> AccountMetric {
    AccountMetric::Amount {
        label: label.to_owned(),
        value,
        unit: unit.to_owned(),
    }
}

fn deepseek(body: &Value) -> Vec<AccountMetric> {
    body["balance_infos"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|balance| {
            let currency = balance["currency"].as_str()?;
            let value = balance["total_balance"].as_str()?.parse::<f64>().ok()?;
            value
                .is_finite()
                .then(|| amount("Credit balance", value, currency))
        })
        .collect()
}

fn router(key: &Value, credits: &Value) -> Vec<AccountMetric> {
    let mut metrics = vec![];
    if let (Some(paid), Some(spent)) = (
        credits["total_credits"].as_f64(),
        credits["total_usage"].as_f64(),
    ) {
        metrics.push(amount("Credit balance", paid - spent, "USD"));
    }
    for (key_name, label) in [
        ("limit_remaining", "Key budget left"),
        ("usage_daily", "Key spend today"),
        ("usage_monthly", "Key spend this month"),
    ] {
        if let Some(value) = key[key_name].as_f64() {
            metrics.push(amount(label, value, "USD"));
        }
    }
    metrics
}

#[test]
fn key_and_credit_scopes_and_currencies_are_distinct() {
    use serde_json::json;
    let key = json!({"limit_remaining": 0, "usage_daily":1.5});
    assert_eq!(
        router(&key, &Value::Null),
        [
            amount("Key budget left", 0., "USD"),
            amount("Key spend today", 1.5, "USD")
        ]
    );
    assert_eq!(
        router(&key, &json!({"total_credits":10,"total_usage":2}))[0],
        amount("Credit balance", 8., "USD")
    );
    assert_eq!(
        deepseek(&json!({"balance_infos":[{"currency":"CNY","total_balance":"1.50"}]})),
        [amount("Credit balance", 1.5, "CNY")]
    );
}
