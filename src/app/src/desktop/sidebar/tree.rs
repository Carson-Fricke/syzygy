//! Build and flatten workspace trees independently of GPUI rendering.
use super::super::{Chat, ChatOptions, Chats, Result, preview};
use runtime::engine::Kind;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};
#[derive(Default)]
pub(in super::super) struct Workspace {
    pub path: PathBuf,
    pub collapsed: bool,
}

impl Workspace {
    pub fn name(&self) -> String {
        self.path
            .file_name()
            .unwrap_or(self.path.as_os_str())
            .to_string_lossy()
            .into_owned()
    }
}

pub(super) fn workspace(groups: &mut Vec<Workspace>, path: &Path) -> usize {
    let key = runtime::workspace::plain(path);
    if let Some(index) = groups
        .iter()
        .position(|w| runtime::workspace::plain(&w.path) == key)
    {
        return index;
    }
    groups.push(Workspace {
        path: path.into(),
        ..Workspace::default()
    });
    groups.len() - 1
}

/// The workspaces, their chats, and how many chats could not be read.
pub(in super::super) fn load(
    store: &Chats,
    initial: &Path,
) -> Result<(Vec<Workspace>, Vec<Chat>, usize)> {
    let mut groups = vec![];
    workspace(&mut groups, initial);
    let mut chats = vec![];
    let pending = store.engine().resume_deletions()?;
    if !pending.is_empty() {
        eprintln!(
            "Deletion cleanup is pending for {} conversations",
            pending.len()
        );
    }
    let (saved, unreadable) = store.list()?;
    let metadata: HashMap<_, _> = store
        .engine()
        .chats()?
        .into_iter()
        .map(|c| (c.id, c.attributes))
        .collect();
    for (id, binding) in saved {
        let attr = |name: &str| metadata.get(&id).and_then(|a| a.get(name));
        let renamed = attr("title").and_then(|v| v.as_str());
        let title = match renamed {
            Some(title) => title.to_owned(),
            None => store
                .opening(&id)?
                .map_or_else(|| "Untitled chat".into(), |text| preview(&text)),
        };
        chats.push(Chat {
            archived: attr("archived").and_then(|v| v.as_bool()) == Some(true),
            renamed: renamed.is_some(),
            workspace: workspace(&mut groups, &binding.facts.workspace),
            id,
            title,
            ..Chat::default()
        });
    }
    sync_children(store, &mut chats)?;
    Ok((groups, chats, unreadable))
}

/// Creation records arrive parent first. Keep indices stable for running turns,
/// including runs so their agents remain under the right owner.
pub(in super::super) fn sync_children(store: &Chats, chats: &mut Vec<Chat>) -> Result<()> {
    let engine = store.engine();
    let mut known: HashMap<_, _> = chats
        .iter()
        .enumerate()
        .map(|(i, c)| (c.id.clone(), i))
        .collect();
    let mut forks = vec![];
    for (id, created) in engine.hierarchy()? {
        if let Some(runtime::engine::Parent::Fork {
            conversation,
            through,
        }) = created.relationship()?
        {
            forks.push((id, conversation, through));
            continue;
        }
        let Some(&parent) = created.parent.as_ref().and_then(|id| known.get(id)) else {
            continue;
        };
        if known.contains_key(&id) {
            continue;
        }
        let workflow = created.kind == Kind::Workflow;
        let title = if workflow {
            id.clone()
        } else {
            engine.agent(&id)?.config.spec().name.clone()
        };
        let index = chats.len();
        known.insert(id.clone(), index);
        chats[parent].children.push(index);
        chats.push(Chat {
            id,
            title,
            workspace: chats[parent].workspace,
            agent: !workflow,
            workflow: workflow.then(Default::default),
            parent: Some(parent),
            ..Chat::default()
        });
        if workflow && let Err(e) = chats[index].refresh(store) {
            chats[index].error = Some(e.to_string())
        }
    }
    for (id, source, through) in forks {
        if let (Some(&index), Some(&parent)) = (known.get(&id), known.get(&source)) {
            chats[index].fork_at = Some(through);
            chats[index].parent = Some(parent);
            if !chats[index].renamed && chats[index].title == "Untitled chat" {
                chats[index].title = format!("Fork of {}", chats[parent].title);
            }
            if !chats[parent].children.contains(&index) {
                chats[parent].children.push(index);
            }
        }
    }
    Ok(())
}

pub(in super::super) fn draft(
    chats: &mut Vec<Chat>,
    workspace: usize,
    options: ChatOptions,
) -> usize {
    if let Some(index) = chats
        .iter()
        .position(|c| c.workspace == workspace && c.options.is_some() && !c.busy && !c.removed)
    {
        return index;
    }
    chats.push(Chat::draft(workspace, options));
    chats.len() - 1
}

#[cfg(test)]
pub(super) fn visible(chats: &[Chat], group: usize, workspace: &Workspace) -> Vec<(usize, usize)> {
    rows_for(chats, group, workspace, false)
}

pub(super) fn rows_for(
    chats: &[Chat],
    group: usize,
    workspace: &Workspace,
    archived: bool,
) -> Vec<(usize, usize)> {
    if workspace.collapsed {
        return vec![];
    }
    let mut roots: Vec<_> = chats
        .iter()
        .enumerate()
        .filter(|(_, c)| c.workspace == group && c.parent.is_none())
        .map(|(i, _)| (i, 0))
        .collect();
    let mut rows = vec![];
    while let Some((i, depth)) = roots.pop() {
        if chats[i].removed || (chats[i].archived && !archived) {
            continue;
        }
        rows.push((i, depth));
        if chats[i].expanded {
            roots.extend(
                chats[i]
                    .children
                    .iter()
                    .rev()
                    .map(|child| (*child, depth + 1)),
            );
        }
    }
    rows
}
