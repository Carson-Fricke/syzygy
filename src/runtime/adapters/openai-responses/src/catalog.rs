//! The models ChatGPT serves: the catalog Codex rust-v0.179.0 ships, and what
//! the signed-in account's own list says about them.
//!
//! `codex_models.json` holds the facts of `codex-rs/models-manager/models.json`
//! at that tag (Apache-2.0), under Codex's field names. Its prompts belong to
//! the Codex harness and are not here.

use std::sync::LazyLock;

use serde::Deserialize;
use syzygy_runtime_contracts::model::{Increment, MediaKind, Placement, ServedModel, Support};

use crate::SUPPORT;

/// Codex's id for the faster service tier.
pub(crate) const FAST: &str = "priority";
/// Levels that also change how the client works: `ultra` delegates tasks and
/// `persistent` keeps a task running. Neither is a plain effort.
const BEYOND_EFFORT: [&str; 2] = ["ultra", "persistent"];

static PINNED: LazyLock<Vec<Entry>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("codex_models.json")).expect("the pinned catalog is valid")
});

/// One catalog row. An account's list may leave out anything but the slug.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Entry {
    slug: String,
    display_name: Option<String>,
    #[serde(default)]
    visibility: String,
    context_window: Option<u32>,
    max_context_window: Option<u32>,
    default_reasoning_level: Option<String>,
    supported_reasoning_levels: Option<Vec<Level>>,
    supports_reasoning_effort_updates: Option<bool>,
    service_tiers: Option<Vec<Tier>>,
    default_service_tier: Option<String>,
    input_modalities: Option<Vec<String>>,
    default_verbosity: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct Level {
    effort: String,
}

#[derive(Clone, Debug, Deserialize)]
struct Tier {
    id: String,
}

fn pinned(slug: &str) -> Option<&'static Entry> {
    PINNED.iter().find(|entry| entry.slug == slug)
}

/// The models Codex lists by default, for when the account's list is out of
/// reach.
pub fn listed() -> Vec<ServedModel> {
    let entries = PINNED.iter().filter(|entry| entry.listed());
    entries.map(Entry::served).collect()
}

/// What the pinned catalog says about `slug`, or careful defaults for a model
/// it does not know.
pub fn model(slug: &str) -> ServedModel {
    let unknown = || Entry {
        slug: slug.into(),
        display_name: None,
        visibility: String::new(),
        context_window: None,
        max_context_window: None,
        default_reasoning_level: None,
        supported_reasoning_levels: None,
        supports_reasoning_effort_updates: None,
        service_tiers: None,
        default_service_tier: None,
        input_modalities: None,
        default_verbosity: None,
    };
    pinned(slug).cloned().unwrap_or_else(unknown).served()
}

/// Whether the pinned catalog describes `slug`.
pub fn knows(slug: &str) -> bool {
    pinned(slug).is_some()
}

/// The text verbosity Codex asks of `slug`.
pub(crate) fn verbosity(slug: &str) -> Option<String> {
    pinned(slug)?.default_verbosity.clone()
}

/// Whether Codex changes the effort of `slug` within a conversation.
pub(crate) fn updates_effort(slug: &str) -> bool {
    pinned(slug).is_some_and(|entry| entry.supports_reasoning_effort_updates == Some(true))
}

impl Entry {
    pub(crate) fn listed(&self) -> bool {
        self.visibility == "list"
    }

    /// The account's row, with the pinned catalog's facts where it has none.
    pub(crate) fn completed(self) -> Self {
        let Some(pin) = pinned(&self.slug) else {
            return self;
        };
        // A row that names its tiers also decides which one is the default.
        let default_service_tier = match &self.service_tiers {
            Some(_) => self.default_service_tier,
            None => pin.default_service_tier.clone(),
        };
        Self {
            display_name: self.display_name.or_else(|| pin.display_name.clone()),
            context_window: self.context_window.or(pin.context_window),
            max_context_window: self.max_context_window.or(pin.max_context_window),
            default_reasoning_level: self
                .default_reasoning_level
                .or_else(|| pin.default_reasoning_level.clone()),
            supported_reasoning_levels: self
                .supported_reasoning_levels
                .or_else(|| pin.supported_reasoning_levels.clone()),
            supports_reasoning_effort_updates: self
                .supports_reasoning_effort_updates
                .or(pin.supports_reasoning_effort_updates),
            service_tiers: self.service_tiers.or_else(|| pin.service_tiers.clone()),
            default_service_tier,
            input_modalities: self
                .input_modalities
                .or_else(|| pin.input_modalities.clone()),
            default_verbosity: self
                .default_verbosity
                .or_else(|| pin.default_verbosity.clone()),
            ..self
        }
    }

    pub(crate) fn served(&self) -> ServedModel {
        let context_window = self.context_window.unwrap_or(272_000);
        let reasoning: Vec<String> = match &self.supported_reasoning_levels {
            Some(levels) => levels
                .iter()
                .map(|level| level.effort.clone())
                .filter(|effort| !BEYOND_EFFORT.contains(&effort.as_str()))
                .collect(),
            None => ["low", "medium", "high"].map(String::from).to_vec(),
        };
        let mut incremental = vec![Increment::Instructions];
        if self.supports_reasoning_effort_updates == Some(true) {
            incremental.insert(0, Increment::Reasoning);
        }
        let tiers = self.service_tiers.as_deref().unwrap_or_default();
        let fast = tiers.iter().any(|tier| tier.id == FAST);
        let image = match &self.input_modalities {
            Some(kinds) => kinds.iter().any(|kind| kind == "image"),
            None => true,
        };
        ServedModel {
            id: self.slug.clone(),
            name: self.display_name.clone().unwrap_or(self.slug.clone()),
            context_window,
            max_context_window: self.max_context_window.filter(|max| *max > context_window),
            output_limit: 0,
            default_reasoning: self
                .default_reasoning_level
                .clone()
                .filter(|level| reasoning.contains(level)),
            default_fast: fast && self.default_service_tier.as_deref() == Some(FAST),
            support: Support {
                reasoning,
                media: image.then_some(MediaKind::Image).into_iter().collect(),
                prompt: Placement::FirstMessage,
                fast,
                incremental,
                ..SUPPORT
            },
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/catalog.rs"]
mod tests;
