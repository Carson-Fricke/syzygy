//! What the operator can choose for each setting, given what is known of the
//! model. The panel and the agent editor both offer these.

use runtime::{
    contracts::model::{MediaKind, ServedModel},
    engine::configuration::*,
};
use syzygy_app_definitions::{
    agents::{PERMISSIONS, harness_name},
    tools::{GRANTS, Grant, granted},
};

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Choice<T> {
    pub label: String,
    pub value: T,
    pub selected: bool,
}

fn choice<T>(label: impl Into<String>, value: T, selected: bool) -> Choice<T> {
    Choice {
        label: label.into(),
        value,
        selected,
    }
}

pub(super) fn effort_name(effort: &str) -> String {
    if effort == "xhigh" {
        return "Extra high".into();
    }
    let mut letters = effort.chars();
    let first = letters.next().map(|c| c.to_ascii_uppercase());
    first.into_iter().chain(letters).collect()
}

/// The effort a request gets when `chosen` is empty: the model's own.
pub(super) fn effort<'a>(served: Option<&'a ServedModel>, chosen: &'a str) -> &'a str {
    if !chosen.is_empty() {
        return chosen;
    }
    let default = served.and_then(|served| served.default_reasoning.as_deref());
    default.unwrap_or_default()
}

/// The model's effort levels, with the one in effect selected.
pub(super) fn efforts(served: Option<&ServedModel>, chosen: &str) -> Vec<Choice<ReasoningEffort>> {
    let now = effort(served, chosen);
    let levels = served.map_or(&[][..], |served| &served.support.reasoning);
    let levels = levels.iter().map(String::as_str);
    let mut levels: Vec<_> = levels.collect();
    if !now.is_empty() && !levels.contains(&now) {
        levels.push(now);
    }
    let mut offered: Vec<_> = levels
        .into_iter()
        .map(|level| choice(effort_name(level), level.to_owned(), level == now))
        .collect();
    // The provider doesn't say which level it uses by itself.
    if now.is_empty() && !offered.is_empty() {
        offered.insert(0, choice("Model default", String::new(), true));
    }
    offered
}

/// Whether requests are fast, or `None` for a model that has no such service.
pub(super) fn fast(served: Option<&ServedModel>, speed: Speed) -> Option<bool> {
    let served = served.filter(|served| served.support.fast)?;
    Some(match speed {
        Speed::ModelDefault => served.default_fast,
        Speed::Standard => false,
        Speed::Fast => true,
    })
}

/// `tokens` as people say it: 272K, 1M.
pub(super) fn size(tokens: u32) -> String {
    let (value, unit) = if tokens >= 1_000_000 {
        (f64::from(tokens) / 1e6, "M")
    } else {
        (f64::from(tokens) / 1e3, "K")
    };
    let text = format!("{value:.2}");
    format!("{}{unit}", text.trim_end_matches('0').trim_end_matches('.'))
}

/// The tokens a conversation can fill, when known.
pub(super) fn window(served: Option<&ServedModel>, chosen: ContextSize) -> Option<u32> {
    match chosen {
        ContextSize::Tokens(tokens) => Some(tokens),
        ContextSize::ModelDefault => served.map(|served| served.context_window),
    }
    .filter(|tokens| *tokens > 0)
}

/// The model's default window, its largest, and any other that was chosen.
/// Nothing when there is only one to have.
pub(super) fn windows(
    served: Option<&ServedModel>,
    chosen: ContextSize,
) -> Vec<Choice<ContextSize>> {
    let Some(served) = served.filter(|served| served.context_window > 0) else {
        return vec![];
    };
    let own = served.context_window;
    let now = window(Some(served), chosen);
    let mut sizes = vec![own];
    sizes.extend(served.max_context_window.filter(|most| *most > own));
    sizes.extend(now.filter(|now| !sizes.contains(now)));
    if sizes.len() < 2 {
        return vec![];
    }
    sizes.sort_unstable();
    let offered = sizes.into_iter().map(|tokens| {
        let value = if tokens == own {
            ContextSize::ModelDefault
        } else {
            ContextSize::Tokens(tokens)
        };
        choice(size(tokens), value, now == Some(tokens))
    });
    offered.collect()
}

/// The model's own harness, then each by name.
pub(super) fn harnesses(
    served: Option<&ServedModel>,
    chosen: &HarnessPick,
) -> Vec<Choice<HarnessPick>> {
    let own = served.map(|served| syzygy_harness::catalog::model_facts(served).default_harness);
    let automatic = match own {
        Some(id) => format!("Automatic ({})", harness_name(&id)),
        None => "Automatic".into(),
    };
    let mut offered = vec![choice(
        automatic,
        HarnessPick::ModelDefault,
        *chosen == HarnessPick::ModelDefault,
    )];
    offered.extend(syzygy_harness::profiles::names().map(|id| {
        let selected = match chosen {
            HarnessPick::Named(name) => *name == id,
            HarnessPick::Plain => id == "plain",
            HarnessPick::ModelDefault => false,
        };
        choice(
            harness_name(&id).to_owned(),
            HarnessPick::Named(id),
            selected,
        )
    }));
    offered
}

/// When the chat is summarized: once it no longer fits, sooner, or never.
/// The values are what `agents.json` says.
pub(super) fn summaries(chosen: Option<f32>) -> Vec<Choice<String>> {
    let percent = |share: f32| (share * 100.).round() as u32;
    let now = chosen.map(percent);
    let mut shares = vec![100, 80, 60];
    shares.extend(now.filter(|now| !shares.contains(now)));
    let mut offered: Vec<_> = shares
        .into_iter()
        .map(|share| {
            let selected = now == Some(share);
            if share == 100 {
                choice("Automatic", "on".into(), selected)
            } else {
                choice(format!("At {share}%"), format!("{share}%"), selected)
            }
        })
        .collect();
    offered.push(choice("Off", "off".into(), now.is_none()));
    offered
}

pub(super) fn permissions(chosen: PermissionMode) -> Vec<Choice<PermissionMode>> {
    let modes = PERMISSIONS.iter();
    modes
        .map(|(mode, _, label)| choice(*label, *mode, *mode == chosen))
        .collect()
}

/// What the agent may use, as far as the model can.
pub(super) fn grants(
    served: Option<&ServedModel>,
    values: &Values,
    apps: &[String],
) -> Vec<Choice<Grant>> {
    let has = |grant: Grant| match grant {
        Grant::Local(Capability::Plan) => {
            matches!(&values.harness,HarnessPick::Named(name) if name=="codex")
                || matches!(&values.harness, HarnessPick::ModelDefault)
                    && served.is_some_and(|model| {
                        syzygy_harness::catalog::family(&model.id).1 == "codex"
                    })
        }
        Grant::Local(Capability::ViewImages) => {
            served.is_none_or(|served| served.support.media.contains(&MediaKind::Image))
        }
        Grant::Local(_) => true,
        Grant::Application(name) => name != syzygy_local_tools::web::BROWSER || cfg!(windows),
        Grant::Hosted(kind) => {
            served.is_some_and(|served| served.support.provider_tools.contains(&kind))
        }
    };
    let offered = GRANTS.iter().filter(|(grant, ..)| has(*grant));
    offered
        .map(|(grant, _, label)| choice(*label, *grant, granted(values, apps, *grant)))
        .collect()
}

/// The agent's grants after one is switched. Those the model can't use stay,
/// for the next model.
pub(super) fn regranted(values: &Values, apps: &[String], switched: Grant) -> Vec<Grant> {
    let all = GRANTS.iter().map(|(grant, ..)| *grant);
    all.filter(|grant| granted(values, apps, *grant) != (*grant == switched))
        .collect()
}

/// The chosen ones after one is switched.
pub(super) fn toggled<T: Clone>(choices: &[Choice<T>], switched: usize) -> Vec<T> {
    let kept = choices.iter().enumerate();
    kept.filter(|(i, choice)| choice.selected != (*i == switched))
        .map(|(_, choice)| choice.value.clone())
        .collect()
}

#[cfg(test)]
#[path = "../../tests/unit/options.rs"]
mod tests;
