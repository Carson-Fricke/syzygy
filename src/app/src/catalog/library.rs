//! The application library. Loading an item never starts a process or connects
//! to an endpoint. The editor keeps the original value for conflict checks.
use super::{
    Home, Result,
    hooks::{HOOKS_FILE, Hook},
    preferences::{self, Plugin, Preferences, read},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, io, path::Path};
use syzygy_app_definitions::{
    tools::{GRANTS, Grant},
    workflows::Workflow,
};
use syzygy_local_tools::mcp;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Section {
    #[default]
    User,
    Providers,
    Agents,
    Plugins,
    Skills,
    Tools,
    Servers,
    Hooks,
    Workflows,
}
use Section::*;

impl Section {
    pub const ALL: [Self; 9] = [
        User, Providers, Agents, Plugins, Skills, Tools, Servers, Hooks, Workflows,
    ];
    pub fn title(self) -> &'static str {
        match self {
            User => "User settings",
            Providers => "Providers",
            Agents => "Agents",
            Plugins => "Plugins",
            Skills => "Skills",
            Tools => "Tools",
            Servers => "MCP servers",
            Hooks => "Hooks",
            Workflows => "Workflows",
        }
    }
    pub fn file(self) -> &'static str {
        match self {
            Plugins => "plugins.json",
            Servers => "mcp.json",
            Hooks => HOOKS_FILE,
            Workflows => "workflows.json",
            Skills => "skills",
            Agents => "agents.json",
            _ => "settings.json",
        }
    }
}

#[derive(Clone, Default, PartialEq)]
pub(crate) struct Item {
    pub key: String,
    pub title: String,
    pub source: String,
    pub summary: String,
    pub content: String,
    pub enabled: Option<bool>,
    pub hook_event: Option<super::hooks::HookEvent>,
    pub editable: bool,
}
impl Item {
    fn named(key: &str, source: &str) -> Self {
        Self {
            key: key.into(),
            title: key.into(),
            source: source.into(),
            ..Self::default()
        }
    }
}

fn write(path: &Path, value: &impl Serialize) -> Result<()> {
    let text = serde_json::to_string_pretty(value)? + "\n";
    runtime::storage::replace_projection(path, text.as_bytes())?;
    Ok(())
}

fn skills_users(agents: &super::Agents, key: &str) -> String {
    let names = agents
        .agents
        .iter()
        .filter(|(_, a)| a.skills.iter().any(|s| s == key))
        .map(|(name, _)| name.clone())
        .collect::<Vec<_>>();
    if names.is_empty() {
        "No saved agents assigned".into()
    } else {
        format!("Assigned to {}", names.join(", "))
    }
}

impl Home {
    pub fn change_preferences(&self, update: impl FnOnce(&mut Preferences)) -> Result<Preferences> {
        let mut prefs = self.preferences()?;
        update(&mut prefs);
        write(&self.directory.join("settings.json"), &prefs)?;
        Ok(prefs)
    }

    pub fn items(&self, section: Section) -> Result<Vec<Item>> {
        let mut items = Vec::new();
        match section {
            User | Providers => (),
            Section::Agents => {
                let choices = super::Agents::available(self)?;
                for (key, a, saved) in choices.entries() {
                    let source = if saved { "Personal" } else { "Built in" };
                    let grants = a.grants(key == super::DEFAULT_AGENT)?;
                    let summary = format!(
                        "{}  ·  {}  ·  {} tools  ·  {} skills",
                        crate::providers::label(&a.provider),
                        a.model,
                        grants.len(),
                        a.skills.len()
                    );
                    items.push(Item {
                        summary,
                        content: a.instructions.clone(),
                        editable: saved,
                        ..Item::named(key, source)
                    });
                }
            }
            Skills => {
                let prefs = self.preferences()?;
                let agents = super::Agents::load(&self.catalog)?.unwrap_or_default();
                let skills = self.unbundled_skills()?;
                for (name, plugin) in self.plugins()? {
                    for (id, content) in plugin.skills {
                        let key = format!("{name}/{id}");
                        items.push(Item {
                            enabled: (!plugin.disabled)
                                .then(|| !prefs.disabled_skills.contains(&key)),
                            summary: if plugin.disabled {
                                format!("Enable {name} in Plugins to use this skill.")
                            } else {
                                skills_users(&agents, &key)
                            },
                            content,
                            ..Item::named(&key, &name)
                        });
                    }
                }
                for (key, content) in skills {
                    let path = self.skill_path(&key);
                    let editable = path.is_file();
                    let source = if editable { "Personal" } else { "Built in" };
                    items.push(Item {
                        content,
                        editable,
                        enabled: Some(!prefs.disabled_skills.contains(&key)),
                        summary: skills_users(&agents, &key),
                        ..Item::named(&key, source)
                    });
                }
                items.sort_by(|a, b| a.key.cmp(&b.key));
            }
            Tools => {
                let prefs = self.preferences()?;
                let saved = super::Agents::load(&self.catalog)?.unwrap_or_default();
                for (grant, key, title) in GRANTS {
                    let mut names = Vec::new();
                    for (name, a) in &saved.agents {
                        if a.grants(name == super::DEFAULT_AGENT)?.contains(&grant) {
                            names.push(name.clone())
                        }
                    }
                    let summary = if names.is_empty() {
                        "No saved agents assigned".into()
                    } else {
                        format!("In the tool set of {}", names.join(", "))
                    };
                    items.push(Item {
                        title: title.into(),
                        summary,
                        content: grant.description().into(),
                        enabled: Some(!prefs.disabled_tools.contains(key)),
                        ..Item::named(
                            key,
                            match grant {
                                Grant::Hosted(_) => "Provider",
                                Grant::Local(_) => "Local",
                                Grant::Application(_) => "Syzygy",
                            },
                        )
                    });
                }
            }
            Workflows => {
                let specs: BTreeMap<String, Value> = read(&self.directory.join(section.file()))?;
                for (key, w) in self.workflows()? {
                    let saved = specs.get(&key);
                    let content = if let Some(value) = saved {
                        serde_json::to_string_pretty(value)?
                    } else {
                        format!("Starts with {}", w.initial)
                    };
                    items.push(Item {
                        title: w.title.clone(),
                        summary: format!("{} phases  ·  Version {}", w.phases.len(), w.version),
                        content,
                        editable: saved.is_some(),
                        ..Item::named(
                            &key,
                            if saved.is_some() {
                                "Personal"
                            } else {
                                "Built in"
                            },
                        )
                    });
                }
            }
            Plugins | Hooks | Servers => {
                let map: BTreeMap<String, Value> = read(&self.directory.join(section.file()))?;
                for (key, value) in map {
                    items.push(self.entry(section, &key, value)?)
                }
            }
        }
        Ok(items)
    }

    fn entry(&self, section: Section, key: &str, mut value: Value) -> Result<Item> {
        let mut hook_event = None;
        let (summary, enabled) = match section {
            Servers => (mcp::validate_server(&value)?, value["disabled"] != true),
            Hooks => {
                let hook: Hook = serde_json::from_value(value.clone())?;
                hook.check()?;
                hook_event = Some(hook.event);
                (hook.event.description().into(), !hook.disabled)
            }
            Plugins => {
                let plugin: Plugin = serde_json::from_value(value.clone())?;
                plugin.check(key)?;
                (
                    format!("{} bundled skills", plugin.skills.len()),
                    !plugin.disabled,
                )
            }
            _ => return Err("Invalid library section".into()),
        };
        value
            .as_object_mut()
            .ok_or("Expected an object")?
            .remove("disabled");
        let content = serde_json::to_string_pretty(&value)?;
        Ok(Item {
            summary,
            hook_event,
            enabled: Some(enabled),
            content,
            editable: true,
            ..Item::named(key, "Personal")
        })
    }

    pub fn skill_path(&self, name: &str) -> std::path::PathBuf {
        let root = self.directory.join("skills");
        let flat = root.join(format!("{name}.md"));
        if flat.is_file() {
            flat
        } else {
            root.join(name).join("SKILL.md")
        }
    }

    pub fn toggle(&self, section: Section, before: &Item) -> Result<()> {
        let enabled = before.enabled.ok_or("Read-only item")?;
        if matches!(section, Tools | Skills) {
            self.change_preferences(|prefs| {
                let set = if section == Skills {
                    &mut prefs.disabled_skills
                } else {
                    &mut prefs.disabled_tools
                };
                if enabled {
                    set.insert(before.key.clone());
                } else {
                    set.remove(&before.key);
                }
            })?;
            return Ok(());
        }
        let path = self.directory.join(section.file());
        let mut map: BTreeMap<String, Value> = read(&path)?;
        let value = map
            .get_mut(&before.key)
            .ok_or("Item removed. Reload Settings.")?;
        if self.entry(section, &before.key, value.clone())? != *before {
            return Err("Item changed. Reload Settings.".into());
        }
        value["disabled"] = json!(enabled);
        write(&path, &map)
    }

    pub fn save_item(
        &self,
        section: Section,
        before: Option<&Item>,
        key: &str,
        text: &str,
    ) -> Result<()> {
        if text.trim().is_empty()
            || key.trim().is_empty()
            || key.chars().any(char::is_control)
            || before.is_some_and(|b| !b.editable || b.key != key)
        {
            return Err("Provide a name and a definition. Existing names are fixed.".into());
        }
        let conflict =
            "This item already exists or changed on disk. Reload Settings before editing.";
        if section == Skills {
            if !preferences::valid_name(key) {
                return Err(
                    "Use letters, numbers, spaces, periods, hyphens or underscores.".into(),
                );
            }
            let root = self.directory.join("skills");
            let path = self.skill_path(key);
            if root.is_symlink() || root.join(key).is_symlink() || path.is_symlink() {
                return Err("Cannot edit a linked skill here.".into());
            }
            if let Some(before) = before {
                if fs::read_to_string(&path)? != before.content {
                    return Err(conflict.into());
                }
                runtime::storage::replace_projection(&path, text.as_bytes())?;
            } else {
                if self.skills()?.contains_key(key) {
                    return Err(conflict.into());
                }
                fs::create_dir_all(path.parent().ok_or("Invalid skill path")?)?;
                runtime::storage::create_projection(&path, text.as_bytes())?;
            }
            return Ok(());
        }
        let path = self.directory.join(section.file());
        let mut map: BTreeMap<String, Value> = read(&path)?;
        let mut value: Value = serde_json::from_str(text)?;
        let unchanged = match (map.get(key), before) {
            (Some(old), Some(b)) if section == Workflows => {
                serde_json::to_string_pretty(old)? == b.content
            }
            (Some(old), Some(b)) => self.entry(section, key, old.clone())? == *b,
            (None, None) => true,
            _ => false,
        };
        if !unchanged {
            return Err(conflict.into());
        }
        match section {
            Servers | Plugins | Hooks => {
                let object = value.as_object_mut().ok_or("Expected a JSON object")?;
                // A changed destination, hook or package always needs explicit opt-in.
                object.insert("disabled".into(), Value::Bool(true));
                self.entry(section, key, value.clone())?;
            }
            Workflows => {
                if key == syzygy_app_definitions::agents::software_factory::NAME {
                    return Err("Reserved workflow name".into());
                }
                let workflow: Workflow = serde_json::from_value(value.clone())?;
                let agents = super::Agents::load(&self.catalog)?.unwrap_or_default();
                workflow.compile(key, &agents.agents)?;
            }
            _ => return Err(io::Error::other("This entry has its own editor").into()),
        }
        map.insert(key.into(), value);
        write(&path, &map)
    }
}
