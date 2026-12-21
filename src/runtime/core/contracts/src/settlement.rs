//! Derive pending tool requests from neutral identities.

use indexmap::IndexSet;
use serde::{Deserialize, Serialize};

/// Links a tool's result to the message and call that requested it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ToolCorrelation {
    pub request_message_id: String,
    pub request_id: String,
    pub tool_name: String,
}

impl ToolCorrelation {
    pub fn key(&self) -> (&str, &str, &str) {
        (&self.request_message_id, &self.request_id, &self.tool_name)
    }
}

#[derive(Default)]
pub struct PendingRequests(IndexSet<ToolCorrelation>);

impl PendingRequests {
    pub fn requested(&mut self, request: ToolCorrelation) {
        self.0.insert(request);
    }

    pub fn delivered(&mut self, result: &ToolCorrelation) {
        self.0.shift_remove(result);
    }

    pub fn outstanding(self) -> impl ExactSizeIterator<Item = ToolCorrelation> {
        self.0.into_iter()
    }
}
