//! Delivery metadata shared by the journal, replay and delegated task renderers.
use super::{Assignment, ProviderBinding, WireContract};
use serde_json::{Map, Value, json};

const ROUTE: &str = "agent_route";

/// A borrowed route keeps old journal records intact, including missing fields.
#[derive(Clone, Copy, Debug)]
pub struct AgentRoute<'a>(&'a Value);

impl<'a> AgentRoute<'a> {
    pub fn read(data: &'a Value) -> Option<Self> {
        Self::from_fields(data.as_object()?)
    }
    pub fn from_fields(fields: &'a Map<String, Value>) -> Option<Self> {
        fields.get(ROUTE).map(Self)
    }
    pub fn address(author: &str, recipient: &str) -> Value {
        json!({"author":author,"recipient":recipient})
    }
    pub fn report(data: &mut Value, author: &str, recipient: &str) {
        data[ROUTE] = Self::address(author, recipient);
    }
    pub fn task(
        author: &str,
        recipient: &str,
        header: String,
        origin: Option<(&ProviderBinding, Option<&WireContract>)>,
    ) -> Value {
        let mut route = Self::address(author, recipient);
        route["header"] = header.into();
        route["assignment"] = if let Some((binding, contract)) = origin {
            route["binding"] = json!(binding);
            route["contract"] = json!(contract);
            json!(Assignment::Encrypted)
        } else {
            json!(Assignment::Plaintext)
        };
        json!({(ROUTE):route})
    }
    pub fn metadata(self) -> Value {
        json!({(ROUTE):self.0})
    }
    pub fn copy_to(self, fields: &mut Map<String, Value>) {
        fields.insert(ROUTE.into(), self.0.clone());
    }
    pub fn author(self) -> Option<&'a str> {
        self.0.get("author")?.as_str()
    }
    pub fn recipient(self) -> Option<&'a str> {
        self.0.get("recipient")?.as_str()
    }
    pub fn endpoints(self) -> Option<(&'a str, &'a str)> {
        let (author, recipient) = (self.author()?, self.recipient()?);
        (!author.trim().is_empty() && !recipient.trim().is_empty()).then_some((author, recipient))
    }
    /// Only explicit plaintext and ordinary return addresses may display the body.
    pub fn encrypted(self) -> bool {
        let r = self.0;
        !r.is_object()
            || r.get("binding").is_some()
            || r.get("contract").is_some()
            || (r.get("assignment").is_some()
                || r.get("header").is_some()
                || r.get("payload_start").is_some())
                && r["assignment"] != "plaintext"
    }
    pub fn split(self, text: &'a str) -> Option<(&'a str, &'a str)> {
        if let Some(header) = self.0.get("header") {
            return Some((header.as_str()?, text));
        }
        text.split_at_checked(self.0.get("payload_start")?.as_u64()?.try_into().ok()?)
    }
    pub fn matches(self, binding: &ProviderBinding, contract: Option<&WireContract>) -> bool {
        self.endpoints().is_some() && binding.matches_record(contract, self.0)
    }
    /// Only a trusted delivery may recover a pre-binding route from its journal position.
    pub fn bind_legacy(data: &mut Value, binding: &ProviderBinding) {
        if let Some(route) = data.get_mut(ROUTE).and_then(Value::as_object_mut)
            && (route.contains_key("header") || route.contains_key("payload_start"))
            && !route.contains_key("assignment")
            && !route.contains_key("contract")
            && !route.contains_key("binding")
        {
            route.insert("binding".into(), json!(binding));
        }
    }
}

impl ProviderBinding {
    pub fn matches_record(&self, current: Option<&WireContract>, record: &Value) -> bool {
        record.get("binding") == Some(&json!(self))
            && match record.get("contract") {
                Some(contract) => *contract == json!(current),
                None => WireContract::accepts(current, None),
            }
    }
}
