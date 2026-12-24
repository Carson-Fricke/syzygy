//! Load guidance from Codex home and the Git root through the working directory.
//! Only instruction files and skill descriptors are searched. A link cannot
//! expand the authority of its discovery root.
use crate::{
    Workspace,
    project::{entries, file, front_matter},
    workspace::plain,
};
use runtime::engine::{
    Operation, ToolContext, ToolOutcome,
    configuration::{Declaration, RegisteredTool},
};
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

const DOC_BYTES: usize = 32 * 1024;
fn home() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|p| p.join(".codex")))
}
fn project(ws: &Workspace) -> Vec<Workspace> {
    let mut dirs = vec![ws.clone()];
    if let Some(root) = ws.root().ancestors().find(|p| p.join(".git").exists()) {
        dirs.extend(
            ws.root()
                .ancestors()
                .skip(1)
                .take_while(|p| p.starts_with(root))
                .filter_map(|p| Workspace::new(p).ok()),
        );
    }
    dirs.reverse();
    dirs
}

fn rules(ws: &Workspace) -> Option<String> {
    ["AGENTS.override.md", "AGENTS.md"]
        .iter()
        .find_map(|p| file(ws, Path::new(p)).map(|(_, s)| s.trim().to_owned()))
}

pub fn instructions(ws: &Workspace) -> Option<String> {
    load(ws, home().as_deref())
}

fn load(ws: &Workspace, global: Option<&Path>) -> Option<String> {
    let global = global
        .and_then(|path| Workspace::new(path).ok())
        .and_then(|dir| rules(&dir));
    let mut docs = String::new();
    for rule in project(ws).iter().filter_map(rules) {
        if !docs.is_empty() {
            docs.push_str("\n\n")
        }
        docs.push_str(&rule);
        if docs.len() >= DOC_BYTES {
            docs.truncate(docs.floor_char_boundary(DOC_BYTES));
            break;
        }
    }
    let body = match (global, docs.is_empty()) {
        (None, true) => return None,
        (Some(text), true) => text,
        (Some(text), false) => format!("{text}\n\n--- project-doc ---\n\n{docs}"),
        (None, false) => docs,
    };
    Some(format!(
        "# AGENTS.md instructions for {}\n\n<INSTRUCTIONS>\n{body}\n</INSTRUCTIONS>",
        plain(ws.root()).display()
    ))
}

pub fn skills(
    ws: &Workspace,
    saved: &BTreeMap<String, String>,
) -> Option<(String, RegisteredTool)> {
    let mut roots = project(ws)
        .into_iter()
        .map(|ws| (ws, ".agents/skills"))
        .collect::<Vec<_>>();
    if let Some(h) = std::env::home_dir().and_then(|p| Workspace::new(p).ok()) {
        roots.insert(0, (h, ".agents/skills"));
    }
    if let Some(h) = home().and_then(|p| Workspace::new(p).ok()) {
        roots.insert(0, (h, "skills"));
    }
    let mut skills = BTreeMap::new();
    for (root, folder) in roots {
        for path in entries(&root, Path::new(folder)) {
            let Some((path, text)) = file(&root, &path.join("SKILL.md")) else {
                continue;
            };
            let Some((meta, _)) = front_matter(&text) else {
                continue;
            };
            let Some(name) = meta["name"]
                .as_str()
                .filter(|s| !s.trim().is_empty() && !s.contains(['\n', '\r']))
            else {
                continue;
            };
            let Some(desc) = meta["description"].as_str() else {
                continue;
            };
            if meta["disable-model-invocation"] == true {
                skills.remove(name);
                continue;
            }
            skills.insert(
                name.to_string(),
                (format!("{} (file: {})", desc.trim(), path.display()), text),
            );
        }
    }
    for (name, text) in saved {
        skills.insert(name.clone(), ("Saved workspace skill".into(), text.clone()));
    }
    if skills.is_empty() {
        return None;
    }
    let mut index = String::from(
        "<skills_instructions>\n## Skills\nLoad the applicable SKILL.md with read_skill before following its instructions.\n### Available skills\n",
    );
    skills.retain(|name, (description, _)| {
        let line = format!("- {name}: {description}\n");
        if index.len() + line.len() > DOC_BYTES {
            return false;
        }
        index.push_str(&line);
        true
    });
    index.push_str("</skills_instructions>");
    Some((
        index,
        RegisteredTool {
            operation: Operation::Read,
            declaration: Declaration::Function {
                name: "read_skill".into(),
                description: "Read one available skill by name.".into(),
                schema: json!({"type":"object","properties":{"name":{"type":"string"}},"required":["name"],"additionalProperties":false}),
                strict: false,
            },
            handler: Arc::new(move |_: &ToolContext, args: &Map<String, Value>| {
                let name = args
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or("missing skill name")?;
                Ok(ToolOutcome::ok(
                    skills.get(name).ok_or("unknown skill")?.1.clone(),
                ))
            }),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn project_scope_and_override() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("repo");
        let sub = repo.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir(repo.join(".git")).unwrap();
        fs::write(t.path().join("AGENTS.md"), "global").unwrap();
        fs::write(repo.join("AGENTS.md"), "root").unwrap();
        fs::write(sub.join("AGENTS.md"), "ignored").unwrap();
        fs::write(sub.join("AGENTS.override.md"), "local").unwrap();
        let text = load(&Workspace::new(sub).unwrap(), Some(t.path())).unwrap();
        assert!(text.contains("global\n\n--- project-doc ---\n\nroot\n\nlocal"));
        assert!(!text.contains("ignored"));
    }
}
