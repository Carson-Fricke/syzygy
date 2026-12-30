//! Common bounded instruction and skill readers. Resolve every file within its discovery root.
use super::{Workspace, plain};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

/// The nearest checkout, including worktrees with a .git file. In a
/// non-Git workspace the selected directory is the discovery boundary.
pub fn repository(ws: &Workspace) -> &Path {
    ws.root()
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(ws.root())
}

/// Read the repository's single ownership document. A present but unusable
/// document must be distinguishable from a project without an ontology.
pub fn ontology(ws: &Workspace) -> io::Result<Option<(PathBuf, String)>> {
    let root = Workspace::new(repository(ws))?;
    let path = Path::new("ONTOLOGY.md");
    match root.root().join(path).symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
        Ok(_) => document(&root, path, 32 * 1024).map(Some),
    }
}

fn document(ws: &Workspace, path: &Path, limit: u64) -> io::Result<(PathBuf, String)> {
    let path = ws.resolve(
        path.to_str()
            .ok_or_else(|| io::Error::other("invalid document path"))?,
    )?;
    let meta = path.metadata()?;
    if !meta.is_file() || meta.len() > limit {
        return Err(io::Error::other(format!(
            "expected a file of at most {limit} bytes"
        )));
    }
    let text = fs::read_to_string(&path)?;
    if text.trim().is_empty() {
        return Err(io::Error::other("empty document"));
    }
    Ok((plain(&path), text))
}

pub fn file(ws: &Workspace, path: &Path) -> Option<(PathBuf, String)> {
    document(ws, path, 1_048_576).ok()
}

/// Rules and skills use the same YAML front matter. Keep the body's
/// original line endings because the result is replayed as a text block.
pub fn front_matter(text: &str) -> Option<(Value, &str)> {
    let Some((header, body)) = ["\r\n", "\n"].into_iter().find_map(|nl| {
        text.strip_prefix(&format!("---{nl}"))
            .and_then(|v| v.split_once(&format!("{nl}---{nl}")))
    }) else {
        return Some((Value::Null, text));
    };
    Some((serde_yaml::from_str(header).ok()?, body))
}

pub fn entries(ws: &Workspace, dir: &Path) -> Vec<PathBuf> {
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

/// Deterministic, bounded discovery. Do not follow directory links or permit
/// an unbounded read of even a single very wide directory.
pub fn recursive_files(ws: &Workspace, dir: &Path) -> Vec<PathBuf> {
    let Some(root) = dir.to_str().and_then(|s| ws.resolve(s).ok()) else {
        return Vec::new();
    };
    let mut remaining = 4096usize;
    let mut dirs = vec![(root, 0)];
    let mut files = Vec::new();
    while let Some((path, depth)) = dirs.pop() {
        if remaining == 0 {
            break;
        }
        let Ok(entries) = fs::read_dir(path) else {
            continue;
        };
        for entry in entries.take(remaining) {
            remaining -= 1;
            let Ok(entry) = entry else { continue };
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_file() {
                files.push(entry.path());
            } else if kind.is_dir() && depth < 16 {
                dirs.push((entry.path(), depth + 1));
            }
        }
    }
    files.sort();
    files
}

/// A skill read under a discovery root. Profiles decide how its metadata,
/// directory name, body and original Markdown should be presented.
pub struct SkillFile {
    pub folder: std::ffi::OsString,
    pub path: PathBuf,
    pub metadata: Value,
    text: String,
    body_start: usize,
}

impl SkillFile {
    pub fn into_text(self) -> String {
        self.text
    }

    pub fn body(&self) -> &str {
        &self.text[self.body_start..]
    }

    pub fn disabled(&self) -> bool {
        self.metadata["disable-model-invocation"] == true
    }
}

/// Discover only direct child directories, in deterministic order. Keep disabled
/// entries so they can mask lower-priority skills in the host's search path.
pub fn skill_files<'a>(ws: &'a Workspace, dir: &Path) -> impl Iterator<Item = SkillFile> + 'a {
    entries(ws, dir).into_iter().filter_map(move |entry| {
        let (path, text) = file(ws, &entry.join("SKILL.md"))?;
        let (metadata, body) = front_matter(&text)?;
        let body_start = text.len() - body.len();
        Some(SkillFile {
            folder: entry.file_name()?.to_owned(),
            path,
            metadata,
            text,
            body_start,
        })
    })
}

/// A trusted host catalog can contain flat Markdown files and skill folders.
/// A flat file wins over a folder with the same name, in either read order.
/// Preserve the content verbatim, and report unreadable files to the host.
pub fn saved_skills(directory: &Path) -> io::Result<BTreeMap<String, String>> {
    let mut skills = BTreeMap::new();
    let files = match fs::read_dir(directory) {
        Ok(files) => files,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(skills),
        Err(e) => return Err(e),
    };
    for file in files {
        let entry = file?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            let bundle = path.join("SKILL.md");
            if let Some(name) = path.file_name().and_then(|n| n.to_str())
                && bundle.is_file()
                && !bundle.is_symlink()
                && let std::collections::btree_map::Entry::Vacant(slot) =
                    skills.entry(name.to_owned())
            {
                slot.insert(fs::read_to_string(bundle)?);
            }
            continue;
        }
        let name = path.file_stem().and_then(|name| name.to_str());
        if let Some(name) = name
            && path.extension().is_some_and(|kind| kind == "md")
        {
            skills.insert(name.to_owned(), fs::read_to_string(&path)?);
        }
    }
    Ok(skills)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ontology_respects_checkout_boundaries_and_never_returns_a_partial_map() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        let sub = repo.join("src");
        fs::create_dir(&sub).unwrap();
        let ws = Workspace::new(&sub).unwrap();
        fs::write(repo.join("ONTOLOGY.md"), "outside").unwrap();
        assert!(ontology(&ws).unwrap().is_none());
        fs::write(repo.join(".git"), "gitdir: elsewhere").unwrap();
        assert_eq!(ontology(&ws).unwrap().unwrap().1, "outside");
        fs::create_dir(sub.join(".git")).unwrap();
        assert!(ontology(&ws).unwrap().is_none());
        for bad in [vec![255], vec![b' '], vec![b'x'; 32769]] {
            fs::write(sub.join("ONTOLOGY.md"), bad).unwrap();
            assert!(ontology(&ws).is_err());
        }
        fs::write(sub.join("ONTOLOGY.md"), "inner").unwrap();
        assert_eq!(ontology(&ws).unwrap().unwrap().1, "inner");
    }

    #[test]
    fn skill_discovery_preserves_text_and_disabled_overrides_within_the_root() {
        let root = tempfile::tempdir().unwrap();
        let ws = Workspace::new(root.path()).unwrap();
        let text = "---\r\nname: check\r\ndisable-model-invocation: true\r\n---\r\nbody\r\n";
        for (folder, content) in [
            ("z", "local"),
            ("a", text),
            ("broken", "---\n[\n---\ninvalid"),
        ] {
            let dir = ws.root().join(folder);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), content).unwrap();
        }
        let found: Vec<_> = skill_files(&ws, Path::new(".")).collect();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].folder, "a");
        assert!(found[0].disabled());
        assert_eq!(found[0].metadata["name"], "check");
        assert_eq!(found[0].text, text);
        assert_eq!(found[0].body(), "body\r\n");
        assert_eq!(found[1].body(), "local");
        assert!(!found[1].disabled());
        assert!(skill_files(&ws, Path::new("..")).next().is_none());
    }
}
