//! Personal defaults are applied once when selecting a new chat's agent.
//! They never rewrite a saved agent or an existing conversation.
use super::{Agent, DEFAULT_AGENT, Home, Result};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::Path,
};
use syzygy_app_definitions::{agents, tools::GRANTS};

#[derive(Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Preferences {
    pub permissions: Option<String>,
    pub harness: Option<String>,
    pub disabled_tools: BTreeSet<String>,
    pub disabled_skills: BTreeSet<String>,
    pub grids: BTreeSet<String>,
    /// Model IDs listed first in the model selector, by provider.
    pub favorite_models: BTreeMap<String, BTreeSet<String>>,
    /// Play the system notification sound when a desktop chat finishes.
    pub completion_sound: bool,
}

#[cfg(feature = "desktop")]
impl Preferences {
    pub(crate) fn is_favorite(&self, provider: &str, model: &str) -> bool {
        self.favorite_models
            .get(provider)
            .is_some_and(|models| models.contains(model))
    }

    pub(crate) fn set_favorite(&mut self, provider: &str, model: &str, favorite: bool) {
        if favorite {
            self.favorite_models
                .entry(provider.into())
                .or_default()
                .insert(model.into());
        } else if let Some(models) = self.favorite_models.get_mut(provider) {
            models.remove(model);
            if models.is_empty() {
                self.favorite_models.remove(provider);
            }
        }
    }
}

impl Preferences {
    pub(crate) fn apply(&self, name: Option<&str>, agent: &mut Agent) -> Result<()> {
        if agent.harness.is_none() {
            agent.harness.clone_from(&self.harness);
        }
        if agent.permissions.is_none() {
            agent.permissions.clone_from(&self.permissions);
        }
        agent.skills.retain(|id| !self.disabled_skills.contains(id));
        if !self.disabled_tools.is_empty() {
            let grants = agent.grants(name.is_none_or(|id| id == DEFAULT_AGENT))?;
            agent.tools = Some(
                GRANTS
                    .iter()
                    .filter(|(grant, id, _)| {
                        grants.contains(grant) && !self.disabled_tools.contains(*id)
                    })
                    .map(|(_, id, _)| (*id).to_string())
                    .collect(),
            );
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Plugin {
    #[serde(default = "disabled")]
    pub disabled: bool,
    pub skills: BTreeMap<String, String>,
}

fn disabled() -> bool {
    true
}

pub(super) fn read<T: Default + DeserializeOwned>(path: &Path) -> Result<T> {
    match fs::read(path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()).into())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e.into()),
    }
}

impl Home {
    pub(crate) fn preferences(&self) -> Result<Preferences> {
        let prefs: Preferences = read(&self.directory.join("settings.json"))?;
        if let Some(mode) = &prefs.permissions {
            agents::permission_mode(mode)?;
        }
        Ok(prefs)
    }

    pub(crate) fn plugins(&self) -> Result<BTreeMap<String, Plugin>> {
        let plugins: BTreeMap<String, Plugin> = read(&self.directory.join("plugins.json"))?;
        for (name, plugin) in &plugins {
            plugin.check(name)?;
        }
        Ok(plugins)
    }

    pub(crate) fn apply_defaults(&self, name: Option<&str>, agent: &mut Agent) -> Result<()> {
        self.preferences()?.apply(name, agent)?;
        if agent.skills.iter().any(|s| s.contains('/')) {
            let plugins = self.plugins()?;
            agent.skills.retain(|s| {
                !s.split_once('/')
                    .is_some_and(|(package, _)| plugins.get(package).is_some_and(|p| p.disabled))
            });
        }
        Ok(())
    }
}

impl Plugin {
    pub(super) fn check(&self, name: &str) -> Result<()> {
        if !valid_name(name)
            || self.skills.is_empty()
            || self
                .skills
                .iter()
                .any(|(k, v)| !valid_name(k) || v.trim().is_empty())
        {
            return Err(format!("Invalid skill package {name}").into());
        }
        Ok(())
    }
}

pub(super) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.trim() == name
        && !name.ends_with('.')
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || "-_. ".contains(c))
}
