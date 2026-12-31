//! Select whole groups to retire and retain, preserving outstanding calls.
use super::*;

/// FCA's retiring rule over plain messages: the leading messages,
/// instructions aside, that a checkpoint may retire. It stops before the
/// first message in `pending` (input no request has covered), leaves at
/// least `keep_tokens` of recent history when the history holds four times
/// that, and takes only whole groups of requests and the results that came
/// before `pending`, so a call still outstanding may be retired.
pub fn retiring_prefix<'m>(
    messages: &'m [SessionMessage],
    pending: &[&str],
    keep_tokens: usize,
) -> Vec<&'m SessionMessage> {
    let history: Vec<&SessionMessage> = messages
        .iter()
        .filter(|message| message.direction() != MessageDirection::Instruction)
        .collect();
    let stop = history
        .iter()
        .position(|message| pending.contains(&message.message_id()))
        .unwrap_or(history.len());
    let links: Vec<ContextEntry> = history.iter().map(|message| links(message)).collect();
    let costs: Vec<usize> = history
        .iter()
        .map(|message| estimate_tokens(&row(message).to_string()))
        .collect();
    let end = retiring_end(&links, &costs, stop, keep_tokens);
    history[..end].to_vec()
}

/// FCA's evidence rule over plain messages: the whole groups of `retired`
/// that a ranking picks, most relevant first while they fit `budget`, in
/// their original order. None when the ranking names no such group.
pub fn select_evidence<'m>(
    retired: &'m [SessionMessage],
    ranked: &[usize],
    budget: usize,
) -> Option<Vec<&'m SessionMessage>> {
    let links: Vec<ContextEntry> = retired.iter().map(links).collect();
    let costs: Vec<usize> = retired
        .iter()
        .map(|message| estimate_tokens(&row(message).to_string()))
        .collect();
    let selected = selected_items(&links, &costs, ranked, budget)?;
    Some(selected.into_iter().map(|index| &retired[index]).collect())
}

/// How many leading items a checkpoint may retire: none from `pending` on,
/// `keep` tokens of the tail left when there is that much, and only whole
/// groups of the items before `pending`.
fn retiring_end(links: &[ContextEntry], costs: &[usize], pending: usize, keep: usize) -> usize {
    let boundary = retiring_boundary(costs, pending, keep);
    group_ranges(&links[..pending])
        .into_iter()
        .map(|(_, end)| end)
        .take_while(|end| *end <= boundary)
        .last()
        .unwrap_or(0)
}

/// How many of the first `end` items fit `budget` in whole groups.
fn fitting_end(links: &[ContextEntry], costs: &[usize], end: usize, mut budget: usize) -> usize {
    let mut fitted = 0;
    for (start, stop) in group_ranges(&links[..end]) {
        let cost: usize = costs[start..stop].iter().sum();
        if cost > budget {
            break;
        }
        budget -= cost;
        fitted = stop;
    }
    fitted
}

/// The items of the groups a ranking picks within `budget`, in order.
pub(super) fn selected_items(
    links: &[ContextEntry],
    costs: &[usize],
    ranked: &[usize],
    budget: usize,
) -> Option<Vec<usize>> {
    let groups = group_ranges(links);
    let group_costs: Vec<usize> = groups
        .iter()
        .map(|&(start, stop)| costs[start..stop].iter().sum())
        .collect();
    let selected = select_ranked_groups(&group_costs, ranked, budget)?;
    Some(
        selected
            .into_iter()
            .flat_map(|group| groups[group].0..groups[group].1)
            .collect(),
    )
}

/// A message's requests and the request it answers, for grouping.
fn links(message: &SessionMessage) -> ContextEntry {
    let content = message.content();
    let requests = content
        .requests()
        .iter()
        .map(|request| {
            (
                message.message_id().to_owned(),
                request.id().to_owned(),
                request.name().to_owned(),
            )
        })
        .collect();
    let answers = content.correlation().map(|link| {
        (
            link.request_message_id.clone(),
            link.request_id.clone(),
            link.tool_name.clone(),
        )
    });
    (requests, answers)
}

/// A message as one row of a summary request's transcript: all of it but
/// the provider's opaque replay evidence and the bytes of its images.
fn row(message: &SessionMessage) -> Value {
    let mut value = serde_json::to_value(message).unwrap_or(Value::Null);
    if let Some(Value::Object(result)) = value.pointer_mut("/content/result") {
        if message.direction() == syzygy_runtime_contracts::MessageDirection::Outgoing {
            result.remove("native");
            result.remove("reasoning");
            result.remove("reply");
            result.remove("profile");
        }
        let parts = result.get_mut(PARTS).and_then(Value::as_array_mut);
        for part in parts.into_iter().flatten() {
            if part["type"] == "image"
                && let Value::Object(fields) = part
            {
                fields.remove("data");
            }
        }
    }
    value
}

/// A transcript row for something that is not a stored message.
pub(super) fn synthetic(
    id: &str,
    direction: &str,
    text: &str,
    source: &str,
    result: Value,
) -> Value {
    json!({
        "message_id": id,
        "direction": direction,
        "content": {"text": text, "source": source, "correlation": null, "result": result, "requests": []},
    })
}

/// One step of the history as compaction sees it.
#[derive(Clone, Copy)]
pub(super) enum Unit<'s> {
    /// The newest checkpoint's summary, standing in for what it retired.
    Summary(&'s CompactionCheckpoint),
    Message(&'s StoredMessage),
}

impl<'s> Unit<'s> {
    pub(super) fn message(self) -> Option<&'s StoredMessage> {
        match self {
            Self::Message(message) => Some(message),
            Self::Summary(_) => None,
        }
    }

    pub(super) fn row(self, host: &dyn crate::Host) -> Value {
        match self {
            Self::Message(message) => row(&context::evidence(message, host)),
            Self::Summary(checkpoint) => synthetic(
                &format!("checkpoint:{}", checkpoint.n),
                "outgoing",
                &checkpoint.summary,
                sources::MODEL,
                json!({"checkpoint": checkpoint.n}),
            ),
        }
    }

    fn links(self) -> ContextEntry {
        match self {
            Self::Message(message) => links(&message.message),
            Self::Summary(_) => (Vec::new(), None),
        }
    }
}

/// What a checkpoint would retire.
pub(super) struct Plan<'s> {
    /// The retiring units, in the model's order.
    pub(super) span: Vec<Unit<'s>>,
    pub(super) links: Vec<ContextEntry>,
    pub(super) costs: Vec<usize>,
    /// The newest message retired so far: its anchor, position and id.
    pub(super) boundary: (u64, u64, String),
    /// Messages the previous checkpoint kept that this one leaves in view.
    pub(super) kept: Vec<String>,
}

pub(super) enum Planned<'s> {
    /// No consumed history is left to retire.
    Nothing,
    Plan(Plan<'s>),
    /// Consumed history exists, but none of it fits a summary request.
    TooLarge,
}

/// Plan the next checkpoint over the history the newest one leaves.
pub(super) fn plan<'s>(
    state: &'s State,
    host: &dyn crate::Host,
    compaction: &Compaction,
    focus: &str,
) -> Planned<'s> {
    let order = Order::new(state);
    let previous = state.checkpoints.last();
    let mut messages: Vec<&StoredMessage> = order.visible(previous).collect();
    messages.sort_by_key(|message| order.key(message));
    let (instructions, messages): (Vec<_>, Vec<_>) = messages
        .into_iter()
        .partition(|message| message.message.direction() == MessageDirection::Instruction);
    let units: Vec<Unit<'s>> = previous
        .map(Unit::Summary)
        .into_iter()
        .chain(messages.into_iter().map(Unit::Message))
        .collect();
    let consumed = state.consumed();
    let pending = units
        .iter()
        .position(|unit| {
            unit.message()
                .is_some_and(|message| message.incoming() && message.position() > consumed)
        })
        .unwrap_or(units.len());
    let links: Vec<ContextEntry> = units.iter().map(|unit| unit.links()).collect();
    let costs: Vec<usize> = units
        .iter()
        .map(|unit| host.estimate_tokens(&unit.row(host).to_string()))
        .collect();
    let policy = &compaction.policy;
    let original = |end: usize| units[..end].iter().any(|unit| unit.message().is_some());
    let end = retiring_end(&links, &costs, pending, policy.recent_tokens);
    if !original(end) {
        return Planned::Nothing;
    }
    let fixed = instructions
        .iter()
        .map(|message| host.estimate_tokens(&row(&message.message).to_string()))
        .sum::<usize>()
        + host.estimate_tokens(&format!("{}{focus}", compaction.instructions))
        + SLACK;
    let end = fitting_end(
        &links,
        &costs,
        end,
        policy.input_limit().saturating_sub(fixed),
    );
    if !original(end) {
        return Planned::TooLarge;
    }
    let span = units[..end].to_vec();
    let Some(last) = span.iter().rev().find_map(|unit| unit.message()) else {
        return Planned::Nothing;
    };
    let (anchor, through) = order.key(last);
    let boundary = match previous {
        Some(previous) if (anchor, through) <= (previous.anchor, previous.through) => {
            (previous.anchor, previous.through, previous.message.clone())
        }
        _ => (anchor, through, last.id().to_owned()),
    };
    let retired: HashSet<&str> = span
        .iter()
        .filter_map(|unit| unit.message())
        .map(StoredMessage::id)
        .collect();
    let kept = previous
        .map(|previous| {
            previous
                .retained
                .iter()
                .filter(|id| !retired.contains(id.as_str()))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    Planned::Plan(Plan {
        span,
        links: links[..end].to_vec(),
        costs: costs[..end].to_vec(),
        boundary,
        kept,
    })
}

/// Compaction requests the model made with the compact tool that no
/// summary has settled yet, and the newest one's focus.
#[derive(Default)]
pub(super) struct Requested {
    pub(super) ids: Vec<String>,
    pub(super) focus: String,
}

pub(super) fn requested(state: &State) -> Requested {
    // Only a later summary can settle a fresh compaction request.
    let after = state.consumed().max(state.barrier());
    let audits = state.audits.partition_point(|run| run.position <= after);
    let settled: HashSet<&str> = state.audits[audits..]
        .iter()
        .filter_map(|run| {
            run.end
                .as_ref()?
                .1
                .detail
                .as_ref()?
                .get("requests")?
                .as_array()
        })
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut requested = Requested::default();
    let first = state.messages.partition_point(|m| m.position() <= after);
    for message in &state.messages[first..] {
        let fresh = message.incoming()
            && message.message.content().correlation().is_some()
            && message.result("ok") == Some(&Value::Bool(true))
            && !settled.contains(message.id());
        if let (true, Some(Value::Object(compaction))) = (fresh, message.result("compaction")) {
            requested.ids.push(message.id().to_owned());
            requested.focus = compaction
                .get("focus")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
        }
    }
    requested
}

/// Every call id requested at or before `boundary` in the model's order.
pub(super) fn reserved(state: &State, order: &Order<'_>, boundary: (u64, u64)) -> Vec<String> {
    let ids: BTreeSet<&str> = state
        .prefix()
        .iter()
        .chain(&state.messages)
        .filter(|message| order.key(message) <= boundary)
        .flat_map(|message| message.message.content().requests())
        .map(|request| request.id())
        .collect();
    ids.into_iter().map(str::to_owned).collect()
}
