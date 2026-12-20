use crate::deliver;
use syzygy_runtime_contracts::model::{Account, Body, EventStream, ProviderError};

/// An authenticated client with fixed endpoint, headers and credential scope.
pub struct KeyTransport<'a> {
    pub client: &'a reqwest::Client,
    pub endpoint: &'a reqwest::Url,
    pub label: &'a str,
    pub fingerprint: &'a str,
}
impl KeyTransport<'_> {
    pub fn send(&self, body: Body, account: &Account) -> Result<EventStream, ProviderError> {
        if account.fingerprint != self.fingerprint {
            return Err(ProviderError::auth("API key changed"));
        }
        body.deliver(account, |payload, cancel| {
            deliver(
                || {
                    self.client
                        .post(self.endpoint.clone())
                        .body(payload.clone())
                },
                cancel,
                self.label,
            )
        })
    }
}
