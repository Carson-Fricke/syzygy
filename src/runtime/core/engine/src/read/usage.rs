//! Incremental, conversation-local accounting. An invocation owns its
//! provider binding even if the next turn has already changed providers.
use super::{Engine, Error, Event, Fact, MODEL, MODEL_END, PAGE, Window};
use crate::configuration::{CHANGED, CREATED, RESOLVED};
use std::collections::HashMap;
use syzygy_runtime_contracts::model::{ProviderBinding, TokenUsage};

/// Coverage is per counter. A partial cost or token count is a subtotal.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct ReportedCount {
    pub value: u64,
    pub reports: u64,
}

impl ReportedCount {
    fn merge(&mut self, other: Self) {
        self.value = self.value.saturating_add(other.value);
        self.reports = self.reports.saturating_add(other.reports);
    }
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct AccountTotals {
    pub requests: u64,
    pub input: ReportedCount,
    pub output: ReportedCount,
    pub total: ReportedCount,
    pub cached: ReportedCount,
    pub cache_written: ReportedCount,
    pub reasoning: ReportedCount,
    pub cost_usd_nanos: ReportedCount,
}

impl AccountTotals {
    fn record(&mut self, usage: Option<TokenUsage>) {
        let u = usage.and_then(TokenUsage::normalized).unwrap_or_default();
        let count = |value: Option<u64>| ReportedCount {
            value: value.unwrap_or_default(),
            reports: u64::from(value.is_some()),
        };
        self.merge(&Self {
            requests: 1,
            input: count(u.input_tokens),
            output: count(u.output_tokens),
            total: count(u.total_tokens),
            cached: count(u.cached_input_tokens),
            cache_written: count(u.cache_creation_input_tokens),
            reasoning: count(u.reasoning_tokens),
            cost_usd_nanos: count(u.cost_usd_nanos),
        });
    }

    /// Combine disjoint conversations for the same account.
    pub fn merge(&mut self, other: &Self) {
        self.requests = self.requests.saturating_add(other.requests);
        self.input.merge(other.input);
        self.output.merge(other.output);
        self.total.merge(other.total);
        self.cached.merge(other.cached);
        self.cache_written.merge(other.cache_written);
        self.reasoning.merge(other.reasoning);
        self.cost_usd_nanos.merge(other.cost_usd_nanos);
    }
}

/// Fold local events only. Inherited history supplies context, never new charges.
#[derive(Default, Clone)]
pub struct RequestUsage {
    position: u64,
    active: Option<ProviderBinding>,
    pending: HashMap<String, ProviderBinding>,
    totals: HashMap<ProviderBinding, AccountTotals>,
}

impl RequestUsage {
    pub fn active(&self) -> Option<&ProviderBinding> {
        self.active.as_ref()
    }

    /// Preserve model identity until the host selects an aggregation scope.
    pub fn by_binding(&self) -> impl Iterator<Item = (&ProviderBinding, &AccountTotals)> {
        self.totals.iter()
    }

    pub fn apply(&mut self, event: &Event) {
        if event.position <= self.position {
            return;
        }
        self.position = event.position;
        if let Some(r) = event.fact.resolution() {
            self.active = Some(r.resolved.binding.clone());
        }
        match &event.fact {
            Fact::RequestStarted(start) => {
                if start.own() {
                    self.active = Some(start.binding.clone());
                }
                self.pending
                    .insert(start.invocation.clone(), start.binding.clone());
            }
            Fact::RequestEnded(end) => {
                if let Some(binding) = self.pending.remove(&end.invocation) {
                    self.totals.entry(binding).or_default().record(end.usage);
                }
            }
            _ => {}
        }
    }

    /// Bring a nonresident conversation up to date without loading messages,
    /// tool results, streamed output or inherited history.
    pub fn refresh(&mut self, engine: &Engine, conversation: &str) -> Result<(), Error> {
        self.read(
            engine,
            conversation,
            &[CREATED, CHANGED, RESOLVED, MODEL, MODEL_END],
        )
    }

    /// Conversations with their own model requests, including agents. Only
    /// the conversation identifiers are needed for history lookup.
    pub fn conversations(engine: &Engine) -> Result<impl Iterator<Item = String>, Error> {
        let query = syzygy_runtime_storage::Query::workspace(engine.workspace())
            .kinds(&[MODEL])
            .omit_bodies(&[MODEL])
            .per_conversation();
        Ok(engine
            .log()
            .read(&query)?
            .into_iter()
            .map(|row| row.conversation))
    }

    /// Completed usage for historical reporting, without configuration payloads.
    pub fn history(engine: &Engine, conversation: &str) -> Result<Self, Error> {
        let mut usage = Self::default();
        usage.read(engine, conversation, &[MODEL, MODEL_END])?;
        Ok(usage)
    }

    fn read(&mut self, engine: &Engine, conversation: &str, kinds: &[&str]) -> Result<(), Error> {
        loop {
            let events = engine.events(
                conversation,
                Window {
                    after: Some(self.position),
                    kinds,
                    limit: Some(PAGE),
                    ..Default::default()
                },
            )?;
            let full = events.len() == PAGE;
            for event in &events {
                self.apply(event);
            }
            if !full {
                return Ok(());
            }
        }
    }
}
