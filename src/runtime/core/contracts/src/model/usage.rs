//! Normalized provider outcomes and optional accounting for one invocation.

use serde::{Deserialize, Serialize};

/// Account observations are independent of a model invocation. These never
/// enter the transcript, the provider request, or the context estimate.
#[derive(Clone, Debug, PartialEq)]
pub enum AccountMetric {
    Window {
        label: String,
        used_percent: f64,
        /// Unix seconds. Absence means the provider supplied no reset time.
        resets_at: Option<u64>,
    },
    Amount {
        label: String,
        value: f64,
        unit: String,
    },
}

impl AccountMetric {
    pub fn window(label: impl Into<String>, used: f64, resets_at: Option<u64>) -> Option<Self> {
        (used.is_finite() && used >= 0.).then(|| Self::Window {
            label: label.into(),
            used_percent: used,
            resets_at,
        })
    }
}

/// A provider's terminal outcome. Host cancellation is recorded separately.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderOutcome {
    Completed,
    Filtered,
    Truncated,
    Failed,
}

impl ProviderOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Filtered => "filtered",
            Self::Truncated => "truncated",
            Self::Failed => "failed",
        }
    }
}

/// Input includes cached reads and writes. Output includes reasoning.
/// The breakdowns are subsets and should never be added to the totals.
/// Missing counts are unknown, whereas a reported zero is meaningful.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TokenUsage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u64>,
    /// Reported charge, in billionths of a US dollar. Never inferred from token prices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd_nanos: Option<u64>,
}

impl TokenUsage {
    /// Keep a reported total, or derive it when both counts are known
    /// and their sum fits. No counters means usage is unknown.
    pub fn normalized(mut self) -> Option<Self> {
        self.total_tokens = self
            .total_tokens
            .or_else(|| self.input_tokens?.checked_add(self.output_tokens?));
        (self != Self::default()).then_some(self)
    }
}
