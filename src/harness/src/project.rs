//! Common bounded instruction and skill readers. Resolve every file within its discovery root.
use crate::{Workspace, workspace::plain};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
};

pub(crate) fn file(ws: &Workspace, path: &Path) -> Option<(PathBuf, String)> {
    let path = ws.resolve(path.to_str()?).ok()?;
    let meta = path.metadata().ok()?;
    if !meta.is_file() || meta.len() > 1_048_576 {
        return None;
    }
    let text = fs::read_to_string(&path).ok()?;
    (!text.trim().is_empty()).then_some((plain(&path), text))
}

/// Rules and skills use the same YAML front matter. Keep the body's
/// original line endings because the result is replayed as a text block.
pub(crate) fn front_matter(text: &str) -> Option<(Value, &str)> {
    let Some((header, body)) = ["\r\n", "\n"].into_iter().find_map(|nl| {
        text.strip_prefix(&format!("---{nl}"))
            .and_then(|v| v.split_once(&format!("{nl}---{nl}")))
    }) else {
        return Some((Value::Null, text));
    };
    Some((serde_yaml::from_str(header).ok()?, body))
}

pub(crate) fn entries(ws: &Workspace, dir: &Path) -> Vec<PathBuf> {
    let mut paths = dir
        .to_str()
        .and_then(|s| ws.resolve(s).ok())
        .and_then(|p| fs::read_dir(p).ok())
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    paths.sort();
    paths
}
