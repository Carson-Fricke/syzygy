//! Estimate the next input from a measured prefix and subsequent changes.
use runtime::engine::configuration::Resolution;
use runtime::engine::estimate_tokens as tokens;
use runtime::engine::{
    StoredMessage,
    read::{Event, Fact, RequestEnd, RequestStart, RequestUsage},
};

#[derive(Clone, Default)]
pub(crate) struct Usage {
    pub requests: RequestUsage,
    pub(crate) window: Option<u32>,
    pub(crate) model: String,
    pub(crate) contract: Option<String>,
    base: [usize; 2],
    messages: usize,
    calls: usize,
    results: usize,
    pending: Option<(String, [usize; 5])>,
    pub(crate) measured: Option<([usize; 5], usize)>,
}

impl Usage {
    pub fn record(&mut self, event: &Event) {
        self.requests.apply(event);
        let fact = &event.fact;
        if let Some(resolution) = fact.resolution() {
            self.resolve(resolution);
        }
        if let Some(message) = fact.message() {
            self.message(message);
        }
        match fact {
            Fact::RequestStarted(start) => self.begin(start),
            Fact::RequestEnded(end) => self.finish(end),
            _ => {}
        }
    }

    pub fn message(&mut self, message: &StoredMessage) {
        let content = message.message.content();
        if content.correlation().is_some() {
            self.results += tokens(&crate::chats::display_result(message));
        } else {
            self.messages += tokens(content.text());
            for request in content.requests() {
                self.calls += tokens(request.name()) + tokens(request.arguments());
            }
        }
    }

    pub fn resolve(&mut self, snapshot: &Resolution) {
        self.window = snapshot
            .resolved
            .context_window
            .or(Some(snapshot.catalog.context_window))
            .filter(|n| *n > 0);
        let base = [
            // Estimate static overhead until the first measured input is available.
            runtime::engine::estimate_bytes(snapshot.prompt_bytes),
            runtime::engine::estimate_bytes(snapshot.declaration_bytes),
        ];
        let model = &snapshot.resolved.model;
        let contract = snapshot
            .provider_model
            .contract
            .as_ref()
            .map(ToString::to_string);
        // Other settings leave what was measured as it is.
        if base == self.base && *model == self.model && self.contract == contract {
            return;
        }
        self.contract = contract;
        self.base = base;
        self.model.clone_from(model);
        self.measured = None;
        self.pending = None;
    }
    fn counts(&self) -> [usize; 5] {
        let base = self.base;
        [base[0], base[1], self.messages, self.calls, self.results]
    }

    pub fn begin(&mut self, start: &RequestStart) {
        // A reply is logged before its request ends, but wasn't part of
        // that input. Summary and evidence requests read other input.
        self.pending = start
            .own()
            .then(|| (start.invocation.clone(), self.counts()));
    }

    pub fn finish(&mut self, end: &RequestEnd) {
        if let Some((id, before)) = &self.pending
            && end.invocation == *id
        {
            if let Some(input) = end.usage.and_then(|usage| usage.input_tokens) {
                self.measured = Some((*before, input as usize));
            }
            self.pending = None;
        }
    }

    pub fn breakdown(&self, draft: usize) -> [usize; 7] {
        let mut counts = self.counts();
        let mut other = 0;
        if let Some((before, input)) = self.measured {
            let estimate = before.iter().sum::<usize>();
            // Provider framing and native replay can add tokens. If our local
            // estimate overcounts, proportionally fit just the measured prefix.
            if estimate > input {
                let mut sum = 0;
                let mut assigned = 0;
                for (count, previous) in counts.iter_mut().zip(before) {
                    sum += previous;
                    let through = (sum as u128 * input as u128 / estimate as u128) as usize;
                    *count = *count - previous + (through - assigned);
                    assigned = through;
                }
            } else {
                other = input - estimate;
            }
        }
        let [system, tools, messages, calls, results] = counts;
        [system, tools, messages, calls, results, other, draft]
    }
}

#[cfg(test)]
#[path = "../../tests/unit/context_usage.rs"]
mod tests;
