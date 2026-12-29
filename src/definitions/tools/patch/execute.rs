//! Approve the entire patch before acquiring the write lock. Under the lock,
//! recheck every target before committing any of the changes.
use super::{Change, Kind, PatchError, commit, plan};
use crate::{Approval, Approve, Workspace, diff};
use runtime::contracts::model::ToolEffect;
use std::io;

pub enum ApplyError {
    Rejected(PatchError),
    Declined,
    Permission(io::Error),
    Unavailable(String),
    Changed,
    Commit(io::Error),
}

pub fn execute(
    workspace: &Workspace,
    input: &str,
    approve: &dyn Approve,
) -> Result<Vec<Change>, ApplyError> {
    let changes = plan(workspace, input).map_err(ApplyError::Rejected)?;
    for change in &changes {
        let ask = |path: &std::path::Path, before: Option<&str>, after: Option<&str>| {
            crate::approve::request(
                approve,
                Approval::Edit {
                    path,
                    before,
                    after,
                },
            )
        };
        let approved = match &change.kind {
            Kind::Update { move_to: Some(to) } => ask(&change.path, change.before.as_deref(), None)
                .and_then(|ok| {
                    if ok {
                        ask(&to.path, to.before.as_deref(), change.after.as_deref())
                    } else {
                        Ok(false)
                    }
                }),
            _ => ask(
                &change.path,
                change.before.as_deref(),
                change.after.as_deref(),
            ),
        };
        match approved {
            Ok(true) => {}
            Ok(false) => return Err(ApplyError::Declined),
            Err(error) => return Err(ApplyError::Permission(error)),
        }
    }
    let _writing = match crate::approve::writing() {
        Ok(lock) => lock,
        Err(reason) => return Err(ApplyError::Unavailable(reason)),
    };
    if plan(workspace, input).as_ref().ok() != Some(&changes) {
        return Err(ApplyError::Changed);
    }
    if let Err(error) = commit(&changes) {
        return Err(ApplyError::Commit(error));
    }

    Ok(changes)
}

/// The log's record of each file a change touched.
pub fn effects(workspace: &Workspace, change: &Change) -> Vec<ToolEffect> {
    let path = workspace.relative(&change.path);
    match &change.kind {
        Kind::Update {
            move_to: Some(destination),
        } => vec![
            diff::effect(&path, change.before.as_deref(), None),
            diff::effect(
                &workspace.relative(&destination.path),
                destination.before.as_deref(),
                change.after.as_deref(),
            ),
        ],
        _ => vec![diff::effect(
            &path,
            change.before.as_deref(),
            change.after.as_deref(),
        )],
    }
}
